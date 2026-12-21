//! A managed daemon key acts for its owner only while the owner delegates it,
//! and never acquires independent human-sharing authority.
use super::*;
use base64::Engine;
use futures_util::StreamExt;
use std::io::{Read, Seek};
use std::sync::Arc;
use std::time::Duration;
use tracing::instrument::WithSubscriber;

type MembershipHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
/// A `kinds` filter value the fake relay refuses with CLOSED, as an outage.
type FailKinds = Arc<Mutex<Option<Value>>>;

struct Relay {
    reader: Arc<Mutex<PublicKey>>,
    url: String,
    events: Arc<Mutex<Vec<Event>>>,
    after_membership: MembershipHook,
    fail_kinds: FailKinds,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Relay {
    async fn start() -> Self {
        let events = Arc::new(Mutex::new(Vec::<Event>::new()));
        let captured = events.clone();
        let reader = Arc::new(Mutex::new(agent().public_key()));
        let expected = reader.clone();
        let after_membership = Arc::new(Mutex::new(None));
        let hook = after_membership.clone();
        let fail_kinds: FailKinds = Arc::new(Mutex::new(None));
        let fail = fail_kinds.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(
                move |upgrade: Result<
                    axum::extract::ws::WebSocketUpgrade,
                    axum::extract::ws::rejection::WebSocketUpgradeRejection,
                >| {
                    let events = captured.clone();
                    let reader = *expected.lock().unwrap();
                    let hook = hook.clone();
                    let fail = fail.clone();
                    async move {
                        use axum::response::IntoResponse;
                        match upgrade {
                            Ok(upgrade) => upgrade
                                .on_upgrade(move |socket| serve(socket, events, hook, fail, reader))
                                .into_response(),
                            Err(_) => axum::Json(json!({"self":manager_keys().public_key()}))
                                .into_response(),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            reader,
            events,
            after_membership,
            fail_kinds,
            task,
        }
    }
}
async fn serve(
    mut socket: axum::extract::ws::WebSocket,
    events: Arc<Mutex<Vec<Event>>>,
    after_membership: MembershipHook,
    fail_kinds: FailKinds,
    reader: PublicKey,
) {
    use axum::extract::ws::Message;
    let frame = |v: Value| Message::Text(v.to_string().into());
    socket
        .send(frame(json!(["AUTH", "fixture"])))
        .await
        .unwrap();
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let input: Value = serde_json::from_str(&text).unwrap();
        match input[0].as_str().unwrap() {
            "AUTH" => {
                let event: Event = serde_json::from_value(input[1].clone()).unwrap();
                event.verify().unwrap();
                assert_eq!(event.pubkey, reader);
                socket
                    .send(frame(json!(["OK", event.id, true, ""])))
                    .await
                    .unwrap();
            }
            "REQ" => {
                let filter = &input[2];
                assert_eq!(
                    filter["consistency"], "strong",
                    "authority must read the writer"
                );
                if fail_kinds.lock().unwrap().as_ref() == Some(&filter["kinds"]) {
                    socket
                        .send(frame(json!([
                            "CLOSED",
                            input[1],
                            "error: unavailable secret-fixture-do-not-log"
                        ])))
                        .await
                        .unwrap();
                    continue;
                }
                let nostr_filter: nostr::Filter = serde_json::from_value(filter.clone()).unwrap();
                let mut matches = events.lock().unwrap().iter().filter(|event| {
                    let expired = event.tags.iter().any(|tag| matches!(tag.as_slice(),[name,value] if name=="expiration" && value.parse::<u64>().is_ok_and(|v|v<=Timestamp::now().as_secs())));
                    !expired && nostr_filter.match_event(event, nostr::filter::MatchEventOptions::default())
                }).cloned().collect::<Vec<_>>();
                matches.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
                matches.truncate(filter["limit"].as_u64().unwrap_or(100) as usize);
                for event in matches {
                    socket
                        .send(frame(json!(["EVENT", input[1], event])))
                        .await
                        .unwrap();
                }
                socket.send(frame(json!(["EOSE", input[1]]))).await.unwrap();
                if filter["kinds"] == json!([13534]) {
                    if let Some(hook) = after_membership.lock().unwrap().take() {
                        hook();
                    }
                }
            }
            "CLOSE" => {}
            other => panic!("unexpected {other}"),
        }
    }
}

fn event(signer: &Keys, kind: u16, tags: Vec<Tag>, text: &str, created: u64) -> Event {
    EventBuilder::new(Kind::Custom(kind), text)
        .tags(tags)
        .custom_created_at(Timestamp::from(created))
        .sign_with_keys(signer)
        .unwrap()
}

/// A manager with shared tasks on, the developer's managed daemon gateway, and
/// the registered `agent()` shared in one channel where the owner, a teammate
/// human, the gateway, `agent()` and `other_agent()` are members. No
/// delegation head exists yet.
struct Setup {
    relay: Relay,
    cluster: buzz_backend_kubernetes::sandbox_fake::Shared,
    manager: Manager,
    developer: crate::manager::Developer,
    gateway: Keys,
    channel: uuid::Uuid,
    initial: Vec<Event>,
}

async fn setup() -> Setup {
    let relay = Relay::start().await;
    let cluster = buzz_backend_kubernetes::sandbox_fake::Shared::default();
    let mut manager = super::manager();
    manager.client = buzz_backend_kubernetes::sandbox_fake::client(&cluster);
    manager.config.shared_tasks = true;
    let developer = manager
        .config
        .developer(&owner().public_key())
        .unwrap()
        .clone();
    let secrets = crate::enroll::tests::daemon_secrets(&cluster);
    secrets.reserve_gateway(&developer, None).await.unwrap();
    secrets
        .write(
            &developer,
            &crate::profile::tests::valid("dev", &developer.owner.to_hex()),
        )
        .await
        .unwrap();
    let encoded = cluster.lock().unwrap().secrets["paseo-daemon-dev"]["data"]["BUZZ_PRIVATE_KEY"]
        .as_str()
        .unwrap()
        .to_owned();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    let gateway = Keys::parse(std::str::from_utf8(&raw).unwrap()).unwrap();
    manager.enrollment = crate::enroll::tests::offline(Default::default()).with_paseo(secrets);
    crate::mobile_launch::Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url":relay.url,"private_key_nsec":agent().secret_key().to_bech32().unwrap(),"auth_tag":tag(&owner(),&agent(),"")}),
    )
    .unwrap()
    .save(manager.client.clone(), NAMESPACE)
    .await
    .unwrap();
    let channel = uuid::Uuid::new_v4();
    let created = Timestamp::now().as_secs() - 100;
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &agent(), "")).unwrap();
    let mut initial = vec![event(&agent(), 0, vec![auth], "{}", created)];
    for key in [&owner(), &stranger(), &gateway] {
        initial.push(event(key, 0, vec![], "{}", created));
    }
    initial.push(
        buzz_sdk::sharing::Grant::builder(agent().public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(created))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    let mut roster = vec![Tag::parse(["d", &channel.to_string()]).unwrap()];
    let mut humans = vec![];
    for (key, role) in [
        (owner().public_key(), "member"),
        (stranger().public_key(), "member"),
        (gateway.public_key(), "member"),
        (agent().public_key(), "bot"),
        (other_agent().public_key(), "bot"),
    ] {
        roster.push(Tag::parse(["p", &key.to_hex(), "", role]).unwrap());
        if role == "member" {
            humans.push(Tag::parse(["member", &key.to_hex(), role]).unwrap());
        }
    }
    initial.push(event(&manager_keys(), 39002, roster, "", created));
    initial.push(event(&manager_keys(), 13534, humans, "", created));
    initial.push(event(
        &manager_keys(),
        39000,
        vec![
            Tag::parse(["d", &channel.to_string()]).unwrap(),
            Tag::parse(["t", "stream"]).unwrap(),
        ],
        "",
        created,
    ));
    Setup {
        relay,
        cluster,
        manager,
        developer,
        gateway,
        channel,
        initial,
    }
}

#[tokio::test]
async fn managed_gateways_never_fall_back_to_human_sharing_after_authority_loss() {
    let Setup {
        relay,
        cluster,
        manager,
        developer,
        gateway,
        channel,
        initial,
    } = setup().await;
    for state in ["revoked", "expired", "displaced"] {
        let now = Timestamp::now().as_secs();
        let mut heads = vec![];
        let count = if state == "displaced" { 33 } else { 1 };
        for index in 0..count {
            let key = if index == 0 {
                gateway.public_key()
            } else {
                Keys::generate().public_key()
            };
            let mut tags = vec![
                Tag::parse(["d", &key.to_hex()]).unwrap(),
                Tag::public_key(key),
            ];
            if state == "expired" {
                tags.push(Tag::expiration(Timestamp::from(now - 1)));
            } else if state == "displaced" && index == 0 {
                tags.push(Tag::expiration(Timestamp::from(now + 3600)));
            }
            heads.push(event(&owner(),30181,tags,&json!({"version":1,"gateway":key,"scope":"remote-agents","enabled":state!="revoked" && index==0}).to_string(),now-40+index));
        }
        for workflow in [false, true] {
            for (signer, expected) in [(&gateway, false), (&stranger(), true)] {
                let mut tags = vec![
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::public_key(agent().public_key()),
                ];
                if workflow {
                    tags.extend([
                        Tag::parse(["buzz:workflow", "true"]).unwrap(),
                        Tag::parse(["buzz:workflow-owner", &signer.public_key().to_hex()]).unwrap(),
                        Tag::parse(["buzz:workflow-mention", &agent().public_key().to_hex()])
                            .unwrap(),
                    ]);
                }
                let relay_keys = manager_keys();
                let trigger = event(
                    if workflow { &relay_keys } else { signer },
                    9,
                    tags,
                    &format!("{state}/{workflow}/{}", signer.public_key()),
                    now,
                );
                *relay.events.lock().unwrap() = initial
                    .iter()
                    .chain(heads.iter())
                    .cloned()
                    .chain(std::iter::once(trigger.clone()))
                    .collect();
                let request = crate::shared_tasks::Request {
                    relay_url: relay.url.clone(),
                    trigger,
                    turn_running: false,
                };
                let stored_before = cluster.lock().unwrap().secrets.len();
                let result = tokio::time::timeout(
                    Duration::from_secs(5),
                    manager.admit_shared(
                        owner().public_key(),
                        agent().public_key(),
                        NAMESPACE,
                        &request,
                    ),
                )
                .await
                .unwrap();
                assert_eq!(result["ok"], expected, "{state}/{workflow}: {result}");
                if !expected {
                    assert_eq!(
                        cluster.lock().unwrap().secrets.len(),
                        stored_before,
                        "denial must precede the shared budget write"
                    );
                    assert!(
                        result["error"].as_str().unwrap().contains("managed Paseo"),
                        "{result}"
                    );
                }
            }
        }
    }
    // Retirement is committed before deleting the identity Secret. A queued
    // event remains visible, but current workspace OR channel retirement must
    // refuse it even after the key no longer appears in managed identities.
    let saved_daemon = cluster
        .lock()
        .unwrap()
        .secrets
        .remove("paseo-daemon-dev")
        .unwrap();
    for retired_kind in [13534, 39002] {
        let mut current = initial.clone();
        let index = current
            .iter()
            .position(|event| event.kind.as_u16() == retired_kind)
            .unwrap();
        let retired = &current[index];
        let tags = retired
            .tags
            .iter()
            .filter(|tag| {
                let tag = tag.as_slice();
                !(matches!(tag.first().map(String::as_str), Some("p" | "member"))
                    && tag.get(1) == Some(&gateway.public_key().to_hex()))
            })
            .cloned()
            .collect();
        current[index] = event(
            &manager_keys(),
            retired_kind,
            tags,
            "",
            Timestamp::now().as_secs(),
        );
        for workflow in [false, true] {
            for (signer, expected) in [(&gateway, false), (&stranger(), true)] {
                let mut tags = vec![
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::public_key(agent().public_key()),
                ];
                if workflow {
                    tags.extend([
                        Tag::parse(["buzz:workflow", "true"]).unwrap(),
                        Tag::parse(["buzz:workflow-owner", &signer.public_key().to_hex()]).unwrap(),
                        Tag::parse(["buzz:workflow-mention", &agent().public_key().to_hex()])
                            .unwrap(),
                    ]);
                }
                let relay_signer = manager_keys();
                let trigger = event(
                    if workflow { &relay_signer } else { signer },
                    9,
                    tags,
                    &format!("queued/{retired_kind}/{workflow}/{}", signer.public_key()),
                    Timestamp::now().as_secs() - 5,
                );
                *relay.events.lock().unwrap() = current
                    .iter()
                    .cloned()
                    .chain(std::iter::once(trigger.clone()))
                    .collect();
                let result = manager
                    .admit_shared(
                        owner().public_key(),
                        agent().public_key(),
                        NAMESPACE,
                        &crate::shared_tasks::Request {
                            relay_url: relay.url.clone(),
                            trigger,
                            turn_running: false,
                        },
                    )
                    .await;
                assert_eq!(
                    result["ok"], expected,
                    "retirement/{retired_kind}/{workflow}: {result}"
                );
            }
        }
    }
    // Commit retirement and remove the Secret immediately after returning the
    // old NIP43 head. Capturing identities after policy reads would miss this
    // key and admit the already-queued prompt through human sharing.
    for workflow in [false, true] {
        cluster
            .lock()
            .unwrap()
            .secrets
            .insert("paseo-daemon-dev".into(), saved_daemon.clone());
        let mut tags = vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent().public_key()),
        ];
        if workflow {
            tags.extend([
                Tag::parse(["buzz:workflow", "true"]).unwrap(),
                Tag::parse(["buzz:workflow-owner", &gateway.public_key().to_hex()]).unwrap(),
                Tag::parse(["buzz:workflow-mention", &agent().public_key().to_hex()]).unwrap(),
            ]);
        }
        let relay_signer = manager_keys();
        let trigger = event(
            if workflow { &relay_signer } else { &gateway },
            9,
            tags,
            "queued during retirement",
            Timestamp::now().as_secs() - 5,
        );
        *relay.events.lock().unwrap() = initial
            .iter()
            .cloned()
            .chain(std::iter::once(trigger.clone()))
            .collect();
        let retired_cluster = cluster.clone();
        let retired_events = relay.events.clone();
        let gateway_key = gateway.public_key().to_hex();
        *relay.after_membership.lock().unwrap() = Some(Box::new(move || {
            let mut events = retired_events.lock().unwrap();
            let old = events
                .iter_mut()
                .find(|event| event.kind.as_u16() == 13534)
                .unwrap();
            let tags = old
                .tags
                .iter()
                .filter(|tag| tag.as_slice().get(1) != Some(&gateway_key))
                .cloned()
                .collect();
            *old = event(&manager_keys(), 13534, tags, "", Timestamp::now().as_secs());
            let mut cluster = retired_cluster.lock().unwrap();
            cluster.secrets.remove("paseo-daemon-dev");
        }));
        let result = manager
            .admit_shared(
                owner().public_key(),
                agent().public_key(),
                NAMESPACE,
                &crate::shared_tasks::Request {
                    relay_url: relay.url.clone(),
                    trigger,
                    turn_running: false,
                },
            )
            .await;
        assert_eq!(result["ok"], false, "retirement race/{workflow}: {result}");
        assert!(
            result["error"].as_str().unwrap().contains("managed Paseo"),
            "{result}"
        );
        assert!(
            relay.after_membership.lock().unwrap().is_none(),
            "the membership response barrier must run"
        );
    }
    cluster.lock().unwrap().fail_secret_reads = 1;
    let bound = (owner().public_key(), developer);
    let failed = manager
        .enrollment
        .shared_daemon_keys(std::slice::from_ref(&bound))
        .await
        .unwrap_err();
    assert_eq!(failed["code"], "shared_task_retry");
    assert!(manager
        .enrollment
        .shared_daemon_keys(&vec![bound; 65])
        .await
        .is_err());
}

#[path = "ended_shared.rs"]
mod ended_shared;
/// Rows through the production admission: a live managed gateway's direct
/// prompt, and a handoff rooted in its prompt to the owner's other agent, admit
/// with the owner as the human and write the owner's budget, even when a
/// stranger's head also names the gateway. A revoked or expired gateway and an
/// owner without a profile are permanent denials; a delegation read failure is
/// a retry. When a bound owner's head names a teammate's key, the teammate's
/// direct prompt and the handoff it roots stay the teammate's own. A gateway
/// key held by two developers' Secrets is refused whichever owner delegates it.
/// Mutations: refuse every managed key in `check_shared_human` again (the old
/// rule) and the live rows fail; drop its owner binding and the two-Secret row
/// fails; trust any bound owner's heads in the policy and the teammate rows
/// fail.
#[tokio::test]
async fn a_live_managed_gateway_acts_as_its_owner_for_shared_tasks() {
    let Setup {
        relay,
        cluster,
        manager,
        gateway,
        channel,
        mut initial,
        ..
    } = setup().await;
    let now = Timestamp::now().as_secs();
    let initial_agent = other_agent();
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &initial_agent, "")).unwrap();
    initial.push(event(&initial_agent, 0, vec![auth], "{}", now - 100));
    let delegate = |owner: &Keys, key: PublicKey, created, expires| {
        buzz_sdk::gateway::Delegation::grant(key, expires, created)
            .unwrap()
            .sign_with_keys(owner)
            .unwrap()
    };
    let grant = |created, expires| delegate(&owner(), gateway.public_key(), created, expires);
    let revoke = buzz_sdk::gateway::Delegation::revoke(gateway.public_key(), now - 10)
        .unwrap()
        .sign_with_keys(&owner())
        .unwrap();
    let daemon = cluster.lock().unwrap().secrets["paseo-daemon-dev"].clone();
    for (state, handoff, refusal) in [
        ("live", false, None),
        ("live", true, None),
        ("private_siblings", true, None),
        ("stranger_names_gateway", false, None),
        ("stranger_names_gateway", true, None),
        ("teammate_names_requester", false, None),
        ("teammate_names_root_author", true, None),
        (
            "gateway_bound_to_two_owners",
            false,
            Some(("shared_task_denied", "managed Paseo")),
        ),
        // Judged as itself, the key needs the initial agent's sharing grant.
        ("revoked", true, Some(("shared_task_denied", "private"))),
        (
            "revoked",
            false,
            Some(("shared_task_denied", "managed Paseo")),
        ),
        ("expired", true, Some(("shared_task_denied", "private"))),
        (
            "expired",
            false,
            Some(("shared_task_denied", "managed Paseo")),
        ),
        (
            "owner_without_profile",
            true,
            Some(("shared_task_denied", "has no profile")),
        ),
        ("relay_failure", true, Some(("shared_task_retry", ""))),
    ] {
        let mut events = initial.clone();
        let mut root_signer = gateway.clone();
        match state {
            "private_siblings" => {
                events.retain(|e| e.kind.as_u16() != 30180);
                events.push(grant(now - 20, now + 3600));
            }
            "revoked" => events.extend([grant(now - 20, now + 3600), revoke.clone()]),
            "expired" => events.push(grant(now - 50, now - 1)),
            "owner_without_profile" => {
                events.retain(|e| !(e.kind == Kind::Metadata && e.pubkey == owner().public_key()));
                events.push(grant(now - 20, now + 3600));
            }
            "stranger_names_gateway" => events.extend([
                grant(now - 20, now + 3600),
                delegate(&stranger(), gateway.public_key(), now - 15, now + 3600),
            ]),
            // The owner is bound to the managed gateway; its head naming the
            // teammate's key must not make the teammate speak for the owner.
            "teammate_names_requester" | "teammate_names_root_author" => {
                root_signer = stranger();
                events.extend([
                    grant(now - 20, now + 3600),
                    delegate(&owner(), stranger().public_key(), now - 15, now + 3600),
                    buzz_sdk::sharing::Grant::builder(initial_agent.public_key(), channel, true)
                        .unwrap()
                        .custom_created_at(Timestamp::from(now - 20))
                        .sign_with_keys(&owner())
                        .unwrap(),
                ]);
            }
            // Both developers' Secrets hold the key and both owners delegate it.
            "gateway_bound_to_two_owners" => {
                let mut copied = daemon.clone();
                copied["metadata"]["name"] = json!("paseo-daemon-another-dev");
                copied["metadata"]["labels"]["voltage.cloud/developer"] = json!("another-dev");
                copied["metadata"]["annotations"]["buzz.voltage.cloud/owner-pubkey"] =
                    json!(stranger().public_key());
                cluster
                    .lock()
                    .unwrap()
                    .secrets
                    .insert("paseo-daemon-another-dev".into(), copied);
                events.extend([
                    grant(now - 20, now + 3600),
                    delegate(&stranger(), gateway.public_key(), now - 15, now + 3600),
                ]);
            }
            _ => events.push(grant(now - 20, now + 3600)),
        }
        *relay.fail_kinds.lock().unwrap() = (state == "relay_failure").then(|| json!([30181]));
        let first = if handoff {
            initial_agent.public_key()
        } else {
            agent().public_key()
        };
        let root = event(
            &root_signer,
            9,
            vec![
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::public_key(first),
            ],
            &format!("{state}/{handoff}"),
            now - 5,
        );
        events.push(root.clone());
        let request = root.id.to_hex();
        let trigger = if handoff {
            let link = buzz_sdk::sharing::task::handoff(
                &root,
                first,
                agent().public_key(),
                "please review",
                now,
            )
            .unwrap()
            .custom_created_at(Timestamp::from(now - 4))
            .sign_with_keys(&initial_agent)
            .unwrap();
            events.push(link.clone());
            link
        } else {
            root
        };
        *relay.events.lock().unwrap() = events;
        let journal_before = journal(&cluster);
        let output = tempfile::tempfile().unwrap();
        let mut reader = output.try_clone().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(Mutex::new(output))
            .finish();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            manager
                .admit_shared(
                    owner().public_key(),
                    agent().public_key(),
                    NAMESPACE,
                    &crate::shared_tasks::Request {
                        relay_url: relay.url.clone(),
                        trigger,
                        turn_running: false,
                    },
                )
                .with_subscriber(subscriber),
        )
        .await
        .unwrap();
        reader.rewind().unwrap();
        let mut logs = String::new();
        reader.read_to_string(&mut logs).unwrap();
        assert!(!logs.contains("secret-fixture-do-not-log"));
        if state == "relay_failure" {
            assert!(logs.contains("subscription_closed"), "{logs}");
            assert!(logs.contains("30181"), "{logs}");
        }
        cluster
            .lock()
            .unwrap()
            .secrets
            .remove("paseo-daemon-another-dev");
        let row = format!("{state}/{handoff}: {result}");
        let journal_after = journal(&cluster);
        match refusal {
            None => {
                let human = if root_signer.public_key() == gateway.public_key() {
                    owner().public_key()
                } else {
                    root_signer.public_key()
                };
                assert_eq!(result["ok"], true, "{row}");
                assert_eq!(result["human"], json!(human), "{row}");
                // The budget is the human's; its receipt keeps the actual signer.
                let budget = &journal_after[format!("{request}:{}", first.to_hex())];
                assert_eq!(budget["human"], json!(human), "{row}");
                assert_eq!(
                    budget["receipts"][0]["requester"],
                    json!(root_signer.public_key()),
                    "{row}"
                );
            }
            Some((code, reason)) => {
                assert_eq!(result["code"], code, "{row}");
                assert_eq!(result["retryable"], code == "shared_task_retry", "{row}");
                if code == "shared_task_retry" {
                    assert!(
                        result["error"]
                            .as_str()
                            .unwrap()
                            .contains("permission has not been determined"),
                        "{row}"
                    );
                }
                assert!(result["error"].as_str().unwrap().contains(reason), "{row}");
                assert_eq!(
                    journal_after, journal_before,
                    "refusal precedes budget: {row}"
                );
            }
        }
    }
}

/// The owner namespace's shared admission journal tasks, empty before the first.
fn journal(cluster: &buzz_backend_kubernetes::sandbox_fake::Shared) -> Value {
    let cluster = cluster.lock().unwrap();
    let Some((_, secret)) = cluster
        .secrets
        .iter()
        .find(|(name, _)| name.starts_with("buzz-shared-admissions-"))
    else {
        return json!({});
    };
    let text = match secret["stringData"].as_object() {
        Some(data) => data.values().next().unwrap().as_str().unwrap().to_owned(),
        None => {
            let encoded = secret["data"].as_object().unwrap().values().next().unwrap();
            let raw = base64::engine::general_purpose::STANDARD
                .decode(encoded.as_str().unwrap())
                .unwrap();
            String::from_utf8(raw).unwrap()
        }
    };
    serde_json::from_str::<Value>(&text).unwrap()["tasks"].clone()
}

/// Deny-only admission (voltage/paseo-public-workspaces.md, Decision 4 step
/// 1) through `admit_shared`: a listed agent's handoff is refused whatever
/// task it cites, and a teammate's task for a live session that started with
/// full credentials is refused until the owner restarts it.
#[tokio::test]
async fn shared_admission_refuses_deny_only_senders_and_full_sessions() {
    let Setup {
        relay,
        cluster,
        mut manager,
        channel,
        mut initial,
        ..
    } = setup().await;
    let deny = Arc::new(super::deny_only::FakeRelay::default());
    manager.deny_relay = deny.clone();
    let now = Timestamp::now().as_secs();
    let sender = other_agent();
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &sender, "")).unwrap();
    initial.push(event(&sender, 0, vec![auth], "{}", now - 100));
    initial.push(
        buzz_sdk::sharing::Grant::builder(sender.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(now - 100))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    let root = event(
        &stranger(),
        9,
        vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(sender.public_key()),
        ],
        "teammate asks the shared agent",
        now - 5,
    );
    let handoff = buzz_sdk::sharing::task::handoff(
        &root,
        sender.public_key(),
        agent().public_key(),
        "push the branch",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 4))
    .sign_with_keys(&sender)
    .unwrap();
    *relay.events.lock().unwrap() = initial
        .iter()
        .cloned()
        .chain([root.clone(), handoff.clone()])
        .collect();
    let admit = |trigger: Event| {
        let manager = &manager;
        let url = relay.url.clone();
        async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                manager.admit_shared(
                    owner().public_key(),
                    agent().public_key(),
                    NAMESPACE,
                    &crate::shared_tasks::Request {
                        relay_url: url,
                        trigger,
                        turn_running: false,
                    },
                ),
            )
            .await
            .unwrap()
        }
    };
    // Unlisted: the fixture admits the handoff.
    let admitted = admit(handoff.clone()).await;
    assert_eq!(admitted["ok"], true, "{admitted}");
    // No pickup receipt reaches the sender. The CLI rebuilds the same
    // assignment seconds later, so the signed trigger ID changes.
    let retry = buzz_sdk::sharing::task::handoff(
        &root,
        sender.public_key(),
        agent().public_key(),
        "push the branch",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 1))
    .sign_with_keys(&sender)
    .unwrap();
    assert_ne!(retry.id, handoff.id);
    relay.events.lock().unwrap().push(retry.clone());
    let prior = journal(&cluster);
    assert_eq!(admit(retry).await["code"], "shared_handoff_duplicate");
    assert_eq!(journal(&cluster), prior);
    // Listed: the same handoff is refused.
    deny.seed_list(&[sender.public_key()]);
    let refused = admit(handoff).await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"],
        crate::deny_only::SENDER_DENIED,
        "{refused}"
    );

    // A teammate's direct task while a full session runs in that thread.
    let direct = event(
        &stranger(),
        9,
        vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent().public_key()),
        ],
        "teammate task",
        now - 3,
    );
    relay.events.lock().unwrap().push(direct.clone());
    let hex = agent().public_key().to_hex();
    cluster.lock().unwrap().sandboxes.insert(
        "full".into(),
        json!({"apiVersion":"agents.x-k8s.io/v1beta1","kind":"Sandbox",
            "metadata":{"name":"full","namespace":NAMESPACE,
                "labels":{"sandbox.voltage.cloud/agent-pubkey":&hex[..32]},
                "annotations":{"sandbox.voltage.cloud/agent-pubkey-full":hex,
                    "sandbox.voltage.cloud/channel-id":channel.to_string(),
                    "sandbox.voltage.cloud/thread-root":direct.id.to_hex()}},
            "spec":{"operatingMode":"Running",
                "podTemplate":{"spec":{"serviceAccountName":"agent-workspace"}}}}),
    );
    let refused = admit(direct).await;
    assert_eq!(refused["code"], "shared_after_start", "{refused}");
}

/// A listed agent's return passes the sender check only when the admission
/// journal classifies it as a return (B2). The same agent's ordinary handoff
/// carrying a completion tag is refused like any other.
#[tokio::test]
async fn a_listed_agents_return_passes_only_when_the_journal_confirms_it() {
    let Setup {
        relay,
        mut manager,
        channel,
        mut initial,
        ..
    } = setup().await;
    let deny = Arc::new(super::deny_only::FakeRelay::default());
    manager.deny_relay = deny.clone();
    deny.seed_list(&[other_agent().public_key()]);
    let now = Timestamp::now().as_secs();
    let sender = other_agent();
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &sender, "")).unwrap();
    initial.push(event(&sender, 0, vec![auth], "{}", now - 100));
    initial.push(
        buzz_sdk::sharing::Grant::builder(sender.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(now - 100))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    let mention = |to: &Keys, text: &str, at: u64| {
        event(
            &stranger(),
            9,
            vec![
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::public_key(to.public_key()),
            ],
            text,
            at,
        )
    };
    // A teammate asks agent(), which hands work to the listed agent.
    let request = mention(&agent(), "teammate asks agent", now - 10);
    let handoff = buzz_sdk::sharing::task::handoff(
        &request,
        agent().public_key(),
        sender.public_key(),
        "review it",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 8))
    .sign_with_keys(&agent())
    .unwrap();
    let completion = |source: &Event, text: &str, at: u64| {
        buzz_sdk::sharing::task::complete(
            source,
            sender.public_key(),
            text,
            buzz_sdk::sharing::task::Completion::Reported,
            false,
            now,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(&sender)
        .unwrap()
    };
    let ret = completion(&handoff, "reviewed", now - 6);
    // An ordinary handoff from the listed agent, tagged as a completion: its
    // parent is a teammate's task for it, not a handoff that agent() sent.
    let own_task = mention(&sender, "teammate asks the shared agent", now - 5);
    let tagged = buzz_sdk::sharing::task::handoff(
        &own_task,
        sender.public_key(),
        agent().public_key(),
        "push the branch",
        now,
    )
    .unwrap()
    .tag(Tag::parse(["buzz-completion", "1", "reported", "urgent"]).unwrap())
    .custom_created_at(Timestamp::from(now - 4))
    .sign_with_keys(&sender)
    .unwrap();
    assert!(matches!(
        buzz_sdk::sharing::task::completion(&tagged),
        Ok(Some(_))
    ));
    *relay.events.lock().unwrap() = initial
        .iter()
        .cloned()
        .chain([
            request.clone(),
            handoff.clone(),
            ret.clone(),
            own_task.clone(),
            tagged.clone(),
        ])
        .collect();
    let admit = |trigger: Event| {
        let manager = &manager;
        let url = relay.url.clone();
        async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                manager.admit_shared(
                    owner().public_key(),
                    agent().public_key(),
                    NAMESPACE,
                    &crate::shared_tasks::Request {
                        relay_url: url,
                        trigger,
                        turn_running: false,
                    },
                ),
            )
            .await
            .unwrap()
        }
    };
    // The tagged ordinary handoff is refused.
    let refused = admit(tagged).await;
    assert_eq!(
        refused["error"],
        crate::deny_only::SENDER_DENIED,
        "{refused}"
    );
    // The teammate's request is admitted for agent(); the handoff to the
    // listed agent is admitted at its own receiver, recorded here directly.
    let admitted = admit(request.clone()).await;
    assert_eq!(admitted["ok"], true, "{admitted}");
    // Before the journal records the handoff, the return is not one.
    let refused = admit(ret.clone()).await;
    assert_eq!(
        refused["error"],
        crate::deny_only::SENDER_DENIED,
        "{refused}"
    );
    let delegated = buzz_sdk::sharing::policy::Task {
        scope: buzz_sdk::sharing::task::Scope {
            channel,
            root: request.id,
        },
        requester: agent().public_key(),
        origin_requester: stranger().public_key(),
        agent: sender.public_key(),
        owner: owner().public_key(),
        origin: buzz_sdk::sharing::task::Origin {
            request: request.id,
            agent: agent().public_key(),
            parent: request.id,
        },
        human: stranger().public_key(),
        gateway: None,
        origin_owner: owner().public_key(),
        trigger: handoff.id,
        handoff: true,
        requester_owner: Some(owner().public_key()),
        requested_at: request.created_at.as_secs(),
    };
    crate::shared_budget::admit(
        manager.client.clone(),
        NAMESPACE,
        &relay.url,
        (&delegated, &handoff.content),
        now,
        false,
        false,
    )
    .await
    .unwrap();
    let admitted = admit(ret).await;
    assert_eq!(admitted["ok"], true, "{admitted}");
    assert_eq!(admitted["owner_handoff"], false, "teammate's return");
}

#[tokio::test]
async fn live_parent_handoff_needs_both_owner_and_session() {
    use buzz_sdk::sharing::task;
    let Setup {
        relay,
        cluster,
        manager,
        channel,
        mut initial,
        ..
    } = setup().await;
    let deny = Arc::new(super::deny_only::FakeRelay::default());
    let manager = manager.with_deny_relay(deny.clone()).with_sandbox_defaults(
        json!({
            "image":format!("example.invalid/agent@sha256:{}","a".repeat(64)),
            "pod_options":{"active_deadline_seconds":3600}
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let sender = other_agent();
    let now = Timestamp::now().as_secs();
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &sender, "")).unwrap();
    initial.push(event(&sender, 0, vec![auth], "{}", now - 100));
    let reviewer = Keys::generate();
    let roster = initial
        .iter_mut()
        .find(|ev| ev.kind.as_u16() == 39002)
        .unwrap();
    let mut members = roster.tags.iter().cloned().collect::<Vec<_>>();
    members.push(Tag::parse(["p", &reviewer.public_key().to_hex(), "", "bot"]).unwrap());
    *roster = event(&manager_keys(), 39002, members, "", now - 90);
    let auth = buzz_sdk::nip_oa::parse_auth_tag(&tag(&owner(), &reviewer, "")).unwrap();
    initial.push(event(&reviewer, 0, vec![auth], "{}", now - 100));
    initial.push(
        buzz_sdk::sharing::Grant::builder(reviewer.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(now - 100))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    for persona in [&sender, &agent(), &reviewer] {
        deny.share(persona.public_key(), channel, true);
        crate::mobile_launch::Registration::new(owner().public_key(),persona.public_key(),
            json!({"relay_url":relay.url,
                "launch":{"command":"codex-acp","args":[],"env":{},"owner_pubkey":owner().public_key()},
                "private_key_nsec":persona.secret_key().to_bech32().unwrap(),
                "auth_tag":tag(&owner(),persona,"")}))
            .unwrap().save(manager.client.clone(),NAMESPACE).await.unwrap();
    }
    let root = event(
        &owner(),
        9,
        vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(sender.public_key()),
        ],
        "delegate",
        now - 2,
    );
    let start = manager
        .start_mention(
            owner().public_key(),
            sender.public_key(),
            &relay.url,
            &root,
            None,
        )
        .await;
    assert_eq!(start["ok"], true, "{start}");
    // The fixture uses no account router. Model the routed launch Secret on
    // the actual fake cluster Pod created above.
    let pod = Keys::generate();
    let secret = {
        let mut state = cluster.lock().unwrap();
        let sb = state.sandboxes.values().next().unwrap();
        let name = sb["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]["secretRef"]
            ["name"]
            .as_str()
            .unwrap()
            .to_owned();
        let data = &mut state.secrets.get_mut(&name).unwrap()["data"];
        let encode = |v: String| json!(base64::engine::general_purpose::STANDARD.encode(v));
        data["BUZZ_CODER_SECRET"] = encode(pod.secret_key().to_secret_hex());
        data["BUZZ_CODER_MANAGER"] = encode(manager.keys().public_key().to_hex());
        name
    };
    deny.seed_list(&[sender.public_key()]);
    let link = task::handoff(
        &root,
        sender.public_key(),
        agent().public_key(),
        "review",
        now,
    )
    .unwrap()
    .sign_with_keys(&sender)
    .unwrap();
    initial.push(
        buzz_sdk::sharing::Grant::builder(sender.public_key(), channel, true)
            .unwrap()
            .custom_created_at(Timestamp::from(now - 100))
            .sign_with_keys(&owner())
            .unwrap(),
    );
    let bound = task::bind_session(link.clone(), &sender, &pod).unwrap();
    let wrong = task::bind_session(link.clone(), &sender, &Keys::generate()).unwrap();
    initial.extend([root.clone(), link.clone(), bound.clone(), wrong.clone()]);
    *relay.events.lock().unwrap() = initial;
    let admit = async |trigger: Event| {
        manager
            .admit_shared(
                owner().public_key(),
                agent().public_key(),
                NAMESPACE,
                &crate::shared_tasks::Request {
                    relay_url: relay.url.clone(),
                    trigger,
                    turn_running: false,
                },
            )
            .await
    };
    assert_eq!(admit(link).await["ok"], false);
    assert_eq!(admit(wrong).await["ok"], false);
    // There is no deny-only profile configured in this fixture. Losing the
    // parent verdict between admission and launch would refuse this start.
    let launched = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            &relay.url,
            &bound,
            None,
        )
        .await;
    assert_eq!(launched["ok"], true, "{launched}");
    assert_eq!(cluster.lock().unwrap().sandboxes.len(), 2);
    let accepted = admit(bound.clone()).await;
    assert_eq!(accepted["owner_handoff"], true, "{accepted}");
    assert_eq!(accepted["ok"], true, "{accepted}");
    let prior = journal(&cluster);
    assert_eq!(admit(bound.clone()).await["ok"], true);
    assert_eq!(journal(&cluster), prior);
    // A provider retry has a fresh valid Pod proof. Neither launch nor
    // the running ACP listener may treat that as another assignment.
    let retry = task::handoff(
        &root,
        sender.public_key(),
        agent().public_key(),
        "review",
        now,
    )
    .unwrap()
    .custom_created_at(Timestamp::from(now - 1))
    .sign_with_keys(&sender)
    .unwrap();
    let retry = task::bind_session(retry, &sender, &pod).unwrap();
    assert_ne!(retry.id, bound.id);
    relay.events.lock().unwrap().push(retry.clone());
    let launch = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            &relay.url,
            &retry,
            None,
        )
        .await;
    assert_eq!(launch["code"], "shared_handoff_duplicate");
    assert_eq!(admit(retry).await["code"], "shared_handoff_duplicate");
    assert_eq!(journal(&cluster), prior);
    // The first delivery is still a valid parent for a third shared
    // persona. Give the second Pod its own synthetic routing key.
    let worker_pod = Keys::generate();
    {
        let mut state = cluster.lock().unwrap();
        let name = state
            .sandboxes
            .values()
            .map(|sb| {
                sb["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]["secretRef"]
                    ["name"]
                    .as_str()
                    .unwrap()
            })
            .find(|name| *name != secret)
            .unwrap()
            .to_owned();
        let data = &mut state.secrets.get_mut(&name).unwrap()["data"];
        let encode = |v: String| json!(base64::engine::general_purpose::STANDARD.encode(v));
        data["BUZZ_CODER_SECRET"] = encode(worker_pod.secret_key().to_secret_hex());
        data["BUZZ_CODER_MANAGER"] = encode(manager.keys().public_key().to_hex());
    }
    let next = task::handoff(
        &bound,
        agent().public_key(),
        reviewer.public_key(),
        "review",
        now,
    )
    .unwrap()
    .sign_with_keys(&agent())
    .unwrap();
    let next = task::bind_session(next, &agent(), &worker_pod).unwrap();
    relay.events.lock().unwrap().push(next.clone());
    *relay.reader.lock().unwrap() = reviewer.public_key();
    let reviewed = manager
        .start_mention(
            owner().public_key(),
            reviewer.public_key(),
            &relay.url,
            &next,
            None,
        )
        .await;
    *relay.reader.lock().unwrap() = agent().public_key();
    assert_eq!(reviewed["ok"], true, "{reviewed}");
    assert_eq!(cluster.lock().unwrap().sandboxes.len(), 3);
    let answer = task::complete(
        &next,
        reviewer.public_key(),
        "reviewed",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(&reviewer)
    .unwrap();
    relay.events.lock().unwrap().push(answer.clone());
    let returned = admit(answer).await;
    assert_eq!(returned["owner_handoff"], true, "{returned}");
    let prior = journal(&cluster);
    let teammate = event(
        &stranger(),
        9,
        vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(sender.public_key()),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
        ],
        "teammate",
        now,
    );
    let attempt = task::handoff(
        &teammate,
        sender.public_key(),
        agent().public_key(),
        "work",
        now,
    )
    .unwrap()
    .sign_with_keys(&sender)
    .unwrap();
    let attempt = task::bind_session(attempt, &sender, &pod).unwrap();
    relay
        .events
        .lock()
        .unwrap()
        .extend([teammate, attempt.clone()]);
    assert_eq!(admit(attempt).await["ok"], false);
    assert_eq!(journal(&cluster), prior);
    let registration = crate::mobile_launch::Registration::name(
        owner().public_key(),
        sender.public_key(),
        &relay.url,
    );
    let saved = cluster
        .lock()
        .unwrap()
        .secrets
        .remove(&registration)
        .unwrap();
    assert_eq!(admit(bound.clone()).await["ok"], false);
    cluster.lock().unwrap().secrets.insert(registration, saved);
    cluster.lock().unwrap().secrets.remove(&secret);
    assert_eq!(admit(bound).await["ok"], false);
}
