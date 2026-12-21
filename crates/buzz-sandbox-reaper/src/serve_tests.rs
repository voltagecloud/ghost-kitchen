//! The relay loop end to end: a fake relay that speaks NIP-01 and NIP-42 over
//! a real WebSocket and fans events out to matching subscriptions, the real
//! [`NostrWsConnection`] on both sides, and the provider's in-memory
//! apiserver behind the manager.

use super::*;
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::{open_reply, Request as Envelope, Status};
use futures_util::{SinkExt, StreamExt};
use nostr::nips::nip19::ToBech32;
use nostr::PublicKey;
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite::Message;

/// The longest any exchange in these tests may take.
const BOUND: Duration = Duration::from_secs(20);

#[test]
fn connector_rollout_expands_only_configured_owners() {
    let select = |setting| connector_namespaces(setting, ["one", "two"].into_iter());
    assert_eq!(select(" * ").unwrap(), ["one".into(), "two".into()].into());
    assert_eq!(select("one, one").unwrap(), ["one".into()].into());
    assert!(select("").unwrap().is_empty());
    assert!(select("two, *").is_err());
    assert!(select("three").is_err());
    assert!(connector_namespaces("*", std::iter::empty())
        .unwrap()
        .is_empty());
}

/// An in-memory relay: every accepted EVENT is recorded and delivered to the
/// connections whose subscription matches its kind and `p` tag.
pub(super) struct FakeRelay {
    pub(super) url: String,
    published: Arc<std::sync::Mutex<Vec<Event>>>,
    /// Pubkeys with a `#p` subscription.
    subscribed: watch::Receiver<Vec<String>>,
}

impl FakeRelay {
    pub(super) async fn start() -> Self {
        Self::start_with(true).await
    }

    /// A relay that accepts AUTH only when `admit` is set; otherwise it
    /// refuses with a message no client should repeat.
    pub(super) async fn start_with(admit: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (hub, _) = broadcast::channel::<Event>(64);
        let published = Arc::default();
        let (subscribe, subscribed) = watch::channel(Vec::new());
        let relay = (Arc::clone(&published), Arc::new(subscribe));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                tokio::spawn(connection(ws, hub.clone(), relay.clone(), admit));
            }
        });
        Self {
            url,
            published,
            subscribed,
        }
    }

    pub(super) async fn wait_for_subscriber(&mut self, pubkey: &PublicKey) {
        let hex = pubkey.to_hex();
        tokio::time::timeout(BOUND, self.subscribed.wait_for(|keys| keys.contains(&hex)))
            .await
            .unwrap()
            .unwrap();
    }

    pub(super) fn published_by(&self, pubkey: &PublicKey) -> Vec<Event> {
        let published = self.published.lock().unwrap();
        published
            .iter()
            .filter(|event| event.pubkey == *pubkey)
            .cloned()
            .collect()
    }
}

type Relay = (
    Arc<std::sync::Mutex<Vec<Event>>>,
    Arc<watch::Sender<Vec<String>>>,
);

async fn connection(
    mut ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    hub: broadcast::Sender<Event>,
    (published, subscribed): Relay,
    admit: bool,
) {
    let send = |frame: Value| Message::Text(frame.to_string().into());
    ws.send(send(json!(["AUTH", "challenge"]))).await.unwrap();
    let mut events = hub.subscribe();
    let mut authed: Option<PublicKey> = None;
    let mut subscription: Option<(String, Value)> = None;
    loop {
        tokio::select! {
            frame = ws.next() => {
                let Some(Ok(Message::Text(text))) = frame else { return };
                let frame: Value = serde_json::from_str(&text).unwrap();
                match frame[0].as_str().unwrap() {
                    "AUTH" => {
                        let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                        event.verify().unwrap();
                        if !admit {
                            let refusal = "restricted: relay-detail-not-for-clients";
                            ws.send(send(json!(["OK", event.id, false, refusal]))).await.unwrap();
                            continue;
                        }
                        authed = Some(event.pubkey);
                        ws.send(send(json!(["OK", event.id, true, ""]))).await.unwrap();
                    }
                    "REQ" => {
                        let id = frame[1].as_str().unwrap().to_string();
                        subscribed.send_modify(|keys| {
                            keys.extend(frame[2]["#p"].as_array().unwrap().iter()
                                .map(|key| key.as_str().unwrap().to_string()));
                        });
                        ws.send(send(json!(["EOSE", id]))).await.unwrap();
                        subscription = Some((id, frame[2].clone()));
                    }
                    "EVENT" => {
                        let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                        let accepted = authed == Some(event.pubkey) && event.verify().is_ok();
                        if accepted {
                            published.lock().unwrap().push(event.clone());
                            let _ = hub.send(event.clone());
                        }
                        ws.send(send(json!(["OK", event.id, accepted, ""]))).await.unwrap();
                    }
                    other => panic!("unexpected frame {other}"),
                }
            }
            Ok(event) = events.recv() => {
                let Some((id, filter)) = &subscription else { continue };
                let kind_matches = filter["kinds"][0] == json!(event.kind.as_u16());
                let p_matches = event.tags.iter().any(|tag| {
                    let tag = tag.as_slice();
                    tag[0] == "p" && filter["#p"].as_array().unwrap().contains(&json!(tag[1]))
                });
                if kind_matches && p_matches {
                    ws.send(send(json!(["EVENT", id, event]))).await.unwrap();
                }
            }
        }
    }
}

pub(super) fn keys(byte: &str) -> Keys {
    Keys::parse(&byte.repeat(32)).unwrap()
}

/// A client acting as one agent: connected, authenticated and subscribed to
/// its replies.
struct Agent {
    keys: Keys,
    manager: PublicKey,
    connection: NostrWsConnection,
}

impl Agent {
    async fn connect(relay: &mut FakeRelay, keys: Keys, manager: PublicKey) -> Self {
        let mut connection = NostrWsConnection::connect_authenticated(&relay.url, &keys, None)
            .await
            .unwrap();
        let filter = json!({"kinds": [KIND], "#p": [keys.public_key().to_hex()]});
        connection
            .send_raw(&json!(["REQ", "replies", filter]))
            .await
            .unwrap();
        relay.wait_for_subscriber(&keys.public_key()).await;
        Self {
            keys,
            manager,
            connection,
        }
    }

    /// Send one request and collect its replies through `done`.
    async fn request(&mut self, request: &Envelope, auth: Option<&str>) -> Vec<Reply> {
        let event = buzz_session_control::build_request(
            &self.keys,
            &self.manager,
            auth,
            request,
            Timestamp::now(),
        )
        .unwrap();
        let id = event.id;
        assert!(self.connection.send_event(event).await.unwrap().accepted);
        let mut replies = Vec::new();
        while replies.last().map(|reply: &Reply| reply.status) != Some(Status::Done) {
            let message = self.connection.next_event(BOUND).await.unwrap();
            if let RelayMessage::Event { event, .. } = message {
                replies.push(open_reply(&event, &self.keys, &self.manager, &id).unwrap());
            }
        }
        replies
    }
}

/// The deploy (or stop) payload the desktop would send for `agent`.
fn payload(op: &str, agent: &Keys, owner: &Keys, auth: &str) -> Value {
    json!({
        "op": op,
        "agent": {"relay_url": "wss://relay.example.invalid",
            "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
            "auth_tag": auth,
            "launch": {"command":"codex-acp", "args":[], "owner_pubkey": owner.public_key().to_hex(),
                "env": {"BUZZ_CHECKPOINT_BUCKET": "bucket", "BUZZ_CHECKPOINT_PREFIX": "dev/",
                    "ANTHROPIC_API_KEY": "sk-ant-fixture-do-not-leak"}}},
        "provider_config": {"namespace": "buzz-agent-staging-victim",
            "image": format!("example.invalid/sprig@sha256:{}", "a".repeat(64)),
            "pod_options": {"active_deadline_seconds": 3600},
            "sandbox": {"channel_id": "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
                "thread_root": "b".repeat(64)}}
    })
}

/// One deploy and one stop through the relay, against the fake apiserver,
/// confined to the owner's namespace; every manager event is opaque,
/// refusals included.
#[tokio::test]
async fn deploy_and_stop_run_end_to_end_over_the_relay() {
    use clap::Parser;

    // Exercise the real startup ordering: an unsupported daemon count must
    // fail before key loading, AWS setup, Kubernetes, or relay connections.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    for (count, enabled, refused) in [(64, true, false), (65, false, false), (65, true, true)] {
        let developers = (0..count).map(|index| {
            let id = format!("d{index}");
            let key = Keys::parse(&format!("{:064x}", index + 1)).unwrap();
            (id.clone(), json!({"owner_pubkey":key.public_key(),
                "namespace":format!("buzz-agent-staging-{id}"),
                "profile_secret_arn":format!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/{id}/profile-AbCdEf")}))
        }).collect::<serde_json::Map<String, Value>>();
        std::fs::write(&path, json!({"version":1,"checkpoint_bucket":"fixture-checkpoints", "paseo_daemons":enabled,"developers":developers}).to_string()).unwrap();
        let crate::Command::Serve(args) = crate::Cli::try_parse_from([
            "buzz-sandbox-reaper",
            "serve",
            "--config",
            path.to_str().unwrap(),
            "--relay-url",
            "wss://relay.example.invalid",
            "--private-key-file",
            directory
                .path()
                .join("missing-private-key")
                .to_str()
                .unwrap(),
        ])
        .unwrap()
        .command
        else {
            panic!("serve command expected")
        };
        let error = serve(*args).await.unwrap_err().to_string();
        assert_eq!(
            error.contains("at most 64 configured developers"),
            refused,
            "{count}/{enabled}: {error}"
        );
        if !refused {
            assert!(error.contains("read private key file"), "{error}");
        }
    }
    let (manager_keys, agent_keys, owner) = (keys("11"), keys("22"), keys("33"));
    let config = ManagerConfig::parse(
        &json!({"version": 1, "checkpoint_bucket": "fixture-checkpoints", "developers": {"dev": {
            "owner_pubkey": owner.public_key().to_hex(),
            "namespace": "buzz-agent-staging-dev",
            "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"}}})
        .to_string(),
    )
    .unwrap();
    let cluster = sandbox_fake::Shared::default();
    let manager = Arc::new(
        Manager::new(
            manager_keys.clone(),
            config,
            sandbox_fake::client(&cluster),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(
            json!({
                "image": format!("example.invalid/sprig@sha256:{}", "a".repeat(64)),
                "pod_options": {"active_deadline_seconds": 3600}
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    );
    let mut relay = FakeRelay::start().await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let url = relay.url.clone();
    let server = tokio::spawn(async move {
        run(manager, &url, None, async {
            let _ = stopped.await;
        })
        .await;
    });
    relay.wait_for_subscriber(&manager_keys.public_key()).await;
    let mut agent = Agent::connect(&mut relay, agent_keys.clone(), manager_keys.public_key()).await;
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent_keys.public_key(), "").unwrap();

    let trigger = nostr::EventBuilder::new(nostr::Kind::Custom(9), "@agent investigate")
        .tags([
            Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
            Tag::public_key(agent_keys.public_key()),
        ])
        .sign_with_keys(&owner)
        .unwrap();
    let before_setup = Envelope::new(
        Op::Start,
        "phone-before-setup",
        json!({"agent_pubkey":agent_keys.public_key(),
            "relay_url":"wss://relay.example.invalid", "trigger":trigger}),
    );
    let mut setup_phone =
        Agent::connect(&mut relay, owner.clone(), manager_keys.public_key()).await;
    let refused = setup_phone.request(&before_setup, None).await;
    assert_eq!(
        refused.last().unwrap().response.as_ref().unwrap()["code"],
        "launch_not_registered"
    );
    drop(setup_phone);

    let deploy = Envelope::new(
        Op::Deploy,
        "deploy-1",
        payload("deploy", &agent_keys, &owner, &auth),
    );
    let replies = agent.request(&deploy, Some(&auth)).await;
    let statuses: Vec<Status> = replies.iter().map(|reply| reply.status).collect();
    assert_eq!(statuses, [Status::Accepted, Status::Done]);
    let response = replies[1].response.clone().unwrap();
    assert_eq!(response["ok"], true, "{response}");
    let agent_id = response["agent_id"].as_str().unwrap().to_string();
    {
        let cluster = cluster.lock().unwrap();
        assert!(cluster.sandboxes.contains_key(&agent_id));
        let secrets: Vec<&Value> = cluster.secrets.values().collect();
        assert!(!secrets.is_empty());
        for secret in secrets {
            assert_eq!(secret["metadata"]["namespace"], "buzz-agent-staging-dev");
        }
    }

    // The owner can start a new thread after the desktop/agent connection
    // closes: only the saved registration and owner's key are needed.
    drop(agent);
    let mut phone = Agent::connect(&mut relay, owner.clone(), manager_keys.public_key()).await;
    // Completed failures stay cached even after desktop setup fixes their cause.
    // Explicit Retry needs a new operation ID; the signed trigger stays intact.
    let cached = phone.request(&before_setup, None).await;
    assert_eq!(
        cached.last().unwrap().response.as_ref().unwrap()["code"],
        "launch_not_registered"
    );
    // Discovery needs no local journal: the owner lists the registration
    // that the agent-signed desktop deploy created, then reads it.
    let listed = phone
        .request(
            &Envelope::new(
                Op::AgentConfig,
                "config-list",
                json!({"action":"list", "relay":"wss://relay.example.invalid"}),
            ),
            None,
        )
        .await;
    let listed = listed.last().unwrap().response.as_ref().unwrap();
    assert_eq!(
        listed["agents"],
        json!([{"agent": agent_keys.public_key().to_hex(),
            "name": format!("Agent {}", &agent_keys.public_key().to_hex()[..8])}]),
        "{listed}"
    );
    assert_eq!(listed["truncated"], false);
    let config = json!({"action":"read", "agent":agent_keys.public_key(), "relay":"wss://relay.example.invalid"});
    let config_read = config.clone();
    let read = phone
        .request(
            &Envelope::new(Op::AgentConfig, "config-read", config.clone()),
            None,
        )
        .await;
    let summary = read.last().unwrap().response.as_ref().unwrap();
    assert_eq!(summary["ok"], true, "{summary}");
    assert!(!summary.to_string().contains("sk-ant-fixture"));
    let settings = json!({"runtime":"codex","model":"synthetic-codex-model","effort":"high","instructions":"Synthetic instructions"});
    let edit = Envelope::new(
        Op::AgentConfig,
        "config-apply",
        json!({"action":"apply","agent":agent_keys.public_key(),"relay":"wss://relay.example.invalid","revision":summary["revision"],"settings":settings}),
    );
    let applied = phone.request(&edit, None).await;
    assert_eq!(
        applied.last().unwrap().response.as_ref().unwrap()["ok"],
        true
    );
    // A fresh request ID exercises the durable receipt, not only the manager cache.
    let retry_edit = Envelope::new(Op::AgentConfig, "config-retry", edit.payload.clone());
    let retried_edit = phone.request(&retry_edit, None).await;
    assert_eq!(
        retried_edit.last().unwrap().response,
        applied.last().unwrap().response
    );
    let start = Envelope::new(Op::Start, "phone-1", before_setup.payload.clone());
    let mobile = phone.request(&start, None).await;
    let mobile_response = mobile.last().unwrap().response.as_ref().unwrap();
    assert_eq!(mobile_response["ok"], true, "{mobile_response}");
    assert_ne!(mobile_response["agent_id"], agent_id);
    {
        let state = cluster.lock().unwrap();
        let envs: Vec<k8s_openapi::api::core::v1::Secret> = state
            .secrets
            .values()
            .map(|s| serde_json::from_value(s.clone()).unwrap())
            .collect();
        assert!(
            envs.iter().any(|s| s.data.as_ref().is_some_and(|data| data
                .get("BUZZ_ACP_MODEL")
                .is_some_and(|v| v.0 == b"synthetic-codex-model"))),
            "next-thread provider must receive the selected model"
        );
    }
    assert_eq!(cluster.lock().unwrap().sandboxes.len(), 2);
    let duplicate = phone.request(&start, None).await;
    assert_eq!(
        duplicate.last().unwrap().response.as_ref().unwrap(),
        mobile_response
    );
    assert_eq!(cluster.lock().unwrap().sandboxes.len(), 2);
    // Even a new operation ID converges to the existing thread Sandbox;
    // correctness does not depend only on the manager's short-lived cache.
    let retry = Envelope::new(Op::Start, "phone-2", start.payload.clone());
    let retried = phone.request(&retry, None).await;
    assert_eq!(
        retried.last().unwrap().response.as_ref().unwrap(),
        mobile_response
    );
    assert_eq!(cluster.lock().unwrap().sandboxes.len(), 2);

    let mut agent = Agent::connect(&mut relay, agent_keys.clone(), manager_keys.public_key()).await;
    let stop_request = Envelope::new(
        Op::Stop,
        "stop-1",
        payload("stop", &agent_keys, &owner, &auth),
    );
    let replies = agent.request(&stop_request, Some(&auth)).await;
    let response = replies.last().unwrap().response.clone().unwrap();
    assert_eq!(
        response,
        json!({"ok": true, "agent_id": agent_id, "state": "ending"})
    );
    let lifecycle = cluster.lock().unwrap().sandboxes[&agent_id]["metadata"]["annotations"]
        [buzz_backend_kubernetes::lifecycle::LIFECYCLE]
        .clone();
    assert_eq!(
        lifecycle,
        buzz_backend_kubernetes::lifecycle::LIFECYCLE_ENDING
    );

    // An unattested request is refused with a reply as opaque as the others.
    let refused = agent
        .request(
            &Envelope::new(
                Op::Stop,
                "stop-2",
                payload("stop", &agent_keys, &owner, &auth),
            ),
            None,
        )
        .await;
    assert_eq!(refused.len(), 1);
    assert_eq!(
        refused[0].response.as_ref().unwrap()["code"],
        "unauthorized_owner"
    );

    let sent = relay.published_by(&manager_keys.public_key());
    assert_eq!(sent.len(), 21);
    for event in sent {
        let json = serde_json::to_string(&event).unwrap();
        for needle in [
            "unauthorized_owner",
            "launch_not_registered",
            "phone-before-setup",
            "ending",
            "agent_id",
            "deploy-1",
            &agent_id,
        ] {
            assert!(!json.contains(needle), "{needle} visible in {json}");
        }
        let tags: Vec<&str> = event
            .tags
            .iter()
            .map(|tag| tag.as_slice()[0].as_str())
            .collect();
        assert_eq!(tags, ["p", "e", "expiration"]);
    }
    let nsec = agent_keys.secret_key().to_bech32().unwrap();
    for event in relay.published_by(&agent_keys.public_key()) {
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains(&nsec) && !json.contains("sk-ant-fixture"));
    }

    // Clearing the model reaches a genuinely new manager/provider session.
    let latest = phone
        .request(
            &Envelope::new(Op::AgentConfig, "config-latest", config),
            None,
        )
        .await;
    let revision = latest.last().unwrap().response.as_ref().unwrap()["revision"].clone();
    let cleared = phone.request(&Envelope::new(Op::AgentConfig, "config-clear", json!({"action":"apply","agent":agent_keys.public_key(),"relay":"wss://relay.example.invalid","revision":revision,"settings":{"runtime":"codex","model":null,"effort":null,"instructions":""}})), None).await;
    assert_eq!(
        cleared.last().unwrap().response.as_ref().unwrap()["ok"],
        true
    );
    let fresh_trigger =
        nostr::EventBuilder::new(nostr::Kind::Custom(9), "@agent synthetic cleared model")
            .tags([
                Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
                Tag::public_key(agent_keys.public_key()),
            ])
            .sign_with_keys(&owner)
            .unwrap();
    let fresh = phone.request(&Envelope::new(Op::Start,"phone-cleared",json!({"agent_pubkey":agent_keys.public_key(),"relay_url":"wss://relay.example.invalid","trigger":fresh_trigger})),None).await;
    let result = fresh.last().unwrap().response.as_ref().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    {
        let cluster = cluster.lock().unwrap();
        let sandbox = &cluster.sandboxes[result["agent_id"].as_str().unwrap()];
        let secret_name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .unwrap();
        let secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(cluster.secrets[secret_name].clone()).unwrap();
        let env = secret.data.unwrap();
        for key in ["BUZZ_ACP_MODEL", "ANTHROPIC_MODEL", "BUZZ_AGENT_MODEL"] {
            assert!(!env.contains_key(key));
        }
        assert!(
            env.contains_key("ANTHROPIC_API_KEY"),
            "credentials remain preserved"
        );
    }

    // A desktop prompt too large to travel stays readable as a recovery
    // state, and only the owner's explicit replacement reaches a new session.
    let oversized = "\u{1}".repeat(6_000);
    {
        let mut cluster = cluster.lock().unwrap();
        let name = crate::mobile_launch::Registration::name(
            owner.public_key(),
            agent_keys.public_key(),
            "wss://relay.example.invalid",
        );
        let mut secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(cluster.secrets[&name].clone()).unwrap();
        let data = secret.data.as_mut().unwrap();
        let key = crate::mobile_launch::DATA_KEY;
        let mut saved: Value = serde_json::from_slice(&data[key].0).unwrap();
        saved["payload"]["launch"]["env"]["BUZZ_ACP_SYSTEM_PROMPT"] = oversized.clone().into();
        data.insert(
            key.into(),
            k8s_openapi::ByteString(serde_json::to_vec(&saved).unwrap()),
        );
        cluster.rv += 1;
        secret.metadata.resource_version = Some(cluster.rv.to_string());
        cluster
            .secrets
            .insert(name, serde_json::to_value(secret).unwrap());
    }
    let withheld = phone
        .request(
            &Envelope::new(Op::AgentConfig, "config-oversized", config_read.clone()),
            None,
        )
        .await;
    let withheld = withheld.last().unwrap().response.as_ref().unwrap();
    assert!(withheld["settings"]["instructions"].is_null(), "{withheld}");
    assert_eq!(withheld["recovery"]["stored_bytes"], oversized.len());
    let replace = json!({"action":"apply","agent":agent_keys.public_key(),
        "relay":"wss://relay.example.invalid","revision":withheld["revision"],
        "settings":{"runtime":"codex","model":null,"effort":null,"instructions":"Synthetic replacement"}});
    let replaced = phone
        .request(
            &Envelope::new(Op::AgentConfig, "config-replace", replace),
            None,
        )
        .await;
    let replaced = replaced.last().unwrap().response.as_ref().unwrap();
    assert!(replaced["recovery"].is_null(), "{replaced}");
    let next_trigger =
        nostr::EventBuilder::new(nostr::Kind::Custom(9), "@agent synthetic replaced prompt")
            .tags([
                Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
                Tag::public_key(agent_keys.public_key()),
            ])
            .sign_with_keys(&owner)
            .unwrap();
    let next = phone.request(&Envelope::new(Op::Start,"phone-replaced",json!({"agent_pubkey":agent_keys.public_key(),"relay_url":"wss://relay.example.invalid","trigger":next_trigger})),None).await;
    let result = next.last().unwrap().response.as_ref().unwrap();
    assert_eq!(result["ok"], true, "{result}");
    {
        let cluster = cluster.lock().unwrap();
        let sandbox = &cluster.sandboxes[result["agent_id"].as_str().unwrap()];
        let secret_name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .unwrap();
        let secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(cluster.secrets[secret_name].clone()).unwrap();
        assert_eq!(
            secret.data.unwrap()["BUZZ_ACP_SYSTEM_PROMPT"].0,
            b"Synthetic replacement"
        );
    }
    stop.send(()).unwrap();
    tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
}

/// Every string in `value`, recursively.
fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// `enroll` over the relay: the owner key's request is written to its
/// developer's secret and answered with the version; a refusal is a `done`
/// too. No event, in either direction, carries a profile value or a code.
#[tokio::test]
async fn enroll_runs_end_to_end_and_its_events_carry_no_profile_value() {
    use crate::enroll::{tests::FakeStore, Enrollment, GitHub};
    let (manager_keys, owner) = (keys("11"), keys("33"));
    let arn = "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf";
    let config = ManagerConfig::parse(
        &json!({"version": 1, "checkpoint_bucket": "fixture-checkpoints", "developers": {"dev": {"owner_pubkey": owner.public_key().to_hex(),
            "namespace": "buzz-agent-staging-dev", "profile_secret_arn": arn}}})
        .to_string(),
    )
    .unwrap();
    let github =
        crate::enroll::tests::fake_github(&[("ghp_fixtureGitHubTokenDoNotLeak", "ada-l")]).await;
    let written = crate::enroll::tests::Written::default();
    let enrollment = Enrollment::new(
        GitHub::new(&github).unwrap(),
        Arc::new(FakeStore {
            written: written.clone(),
            fail: None,
        }),
    );
    let client = sandbox_fake::client(&Default::default());
    let manager = Arc::new(Manager::new(
        manager_keys.clone(),
        config,
        client,
        enrollment,
    ));
    let mut relay = FakeRelay::start().await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let url = relay.url.clone();
    let server = tokio::spawn(async move {
        run(manager, &url, None, async {
            let _ = stopped.await;
        })
        .await;
    });
    relay.wait_for_subscriber(&manager_keys.public_key()).await;
    let mut client = Agent::connect(&mut relay, owner.clone(), manager_keys.public_key()).await;

    let profile = crate::profile::tests::valid("dev", &owner.public_key().to_hex());
    let request = Envelope::new(Op::Enroll, "enroll-1", json!({"profile": profile}));
    let replies = client.request(&request, None).await;
    let statuses: Vec<Status> = replies.iter().map(|reply| reply.status).collect();
    assert_eq!(statuses, [Status::Accepted, Status::Done]);
    let response = replies[1].response.as_ref().unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["version_id"], "version-1");
    assert_eq!(response["profile"]["github"]["login"], "ada-l");
    {
        let written = written.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].0, arn);
        assert_eq!(
            serde_json::from_str::<Value>(&written[0].2).unwrap(),
            profile
        );
    }

    let mut foreign = profile.clone();
    foreign["developer"] = json!("someone-else");
    let request = Envelope::new(Op::Enroll, "enroll-2", json!({"profile": foreign}));
    let refused = client.request(&request, None).await;
    assert_eq!(refused.len(), 1);
    assert_eq!(
        refused[0].response.as_ref().unwrap()["code"],
        "profile_developer_mismatch"
    );
    assert_eq!(written.lock().unwrap().len(), 1);

    let mut secrets = Vec::new();
    strings(&profile, &mut secrets);
    secrets.retain(|value| value.len() >= 5 && *value != owner.public_key().to_hex());
    secrets.extend(
        [
            "version-1",
            "profile_developer_mismatch",
            "enroll-1",
            "enroll",
        ]
        .map(String::from),
    );
    let mut events = relay.published_by(&owner.public_key());
    events.extend(relay.published_by(&manager_keys.public_key()));
    assert_eq!(events.len(), 5);
    for event in events {
        let json = serde_json::to_string(&event).unwrap();
        for secret in &secrets {
            assert!(
                !json.contains(secret.as_str()),
                "{secret} visible in {json}"
            );
        }
    }

    stop.send(()).unwrap();
    tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
}

/// A manager that admits shared tasks fails at startup without
/// `BUZZ_AUTH_TAG`, naming the setting, instead of refusing every handoff
/// at runtime. It fails before it reaches AWS or the cluster.
#[tokio::test]
async fn a_shared_task_manager_without_an_auth_tag_does_not_start() {
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        serve: ServeArgs,
    }
    let directory = tempfile::tempdir().unwrap();
    let owner = nostr::Keys::generate();
    let config = json!({"version": 1, "checkpoint_bucket": "fixture-checkpoints",
        "shared_tasks": true,
        "developers": {"dev": {"owner_pubkey": owner.public_key().to_hex(),
            "namespace": "buzz-agent-staging-dev",
            "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"}}});
    let config_path = directory.path().join("config.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    let key_path = directory.path().join("key");
    std::fs::write(
        &key_path,
        nostr::Keys::generate().secret_key().to_secret_hex(),
    )
    .unwrap();
    let cli = <Cli as clap::Parser>::try_parse_from([
        "serve",
        "--config",
        config_path.to_str().unwrap(),
        "--relay-url",
        "wss://relay.example.invalid",
        "--private-key-file",
        key_path.to_str().unwrap(),
    ])
    .unwrap();
    assert!(
        cli.serve.auth_tag.is_none(),
        "BUZZ_AUTH_TAG leaked from the environment"
    );
    let error = tokio::time::timeout(BOUND, serve(cli.serve))
        .await
        .expect("startup did not fail")
        .unwrap_err()
        .to_string();
    assert!(error.contains("BUZZ_AUTH_TAG is not set"), "{error}");
    // Without shared tasks the list is never read, so no attestation is needed.
    assert!(check_list_auth(false, None).is_ok());
}
