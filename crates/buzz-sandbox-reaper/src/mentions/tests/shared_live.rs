//! Full routing witness: a real relay, two offline owners, production manager,
//! shipped harness and CLI, and a deterministic ACP model adapter. Kubernetes
//! admission uses the existing fake API; no cloud resources or model API calls.

use super::*;
use buzz_ws_client::RelayMessage;
use std::path::{Path, PathBuf};
use tokio::process::{Child, Command};

#[path = "workflow_live.rs"]
mod workflow_live;

mod gateway_hint;

const RESTRICTED_ACCOUNT: &str = "agent-deny-only";

fn shared_config(owner: &Keys, peer: &Keys) -> ManagerConfig {
    let store = Arc::new(crate::enroll::test_store::MapStore::default());
    let developer = |id: &str, keys: &Keys| {
        let base = format!(
            "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/{id}"
        );
        let full = format!("{base}/profile-AbCdEf");
        let profile = crate::profile::tests::valid(id, &keys.public_key().to_hex());
        store
            .0
            .lock()
            .unwrap()
            .insert(full.clone(), profile.to_string());
        json!({
            "owner_pubkey": keys.public_key(),
            "namespace": format!("buzz-agent-staging-{id}"),
            "profile_secret_arn": full,
            "deny_only": {
                "service_account": RESTRICTED_ACCOUNT,
                "profile_secret_arn": format!("{base}/deny-only-profile-AbCdEf"),
            }
        })
    };
    ManagerConfig::parse(
        &json!({
            "version": 1,
            "shared_tasks": true,
            "checkpoint_bucket": "fixture-checkpoints",
            "developers": {"dev": developer("dev", owner), "peer": developer("peer", peer)}
        })
        .to_string(),
    )
    .unwrap()
    .with_profile_store(store)
}

fn start_shared_manager(
    relay: &str,
    owner: &Keys,
    config: ManagerConfig,
    cluster: &sandbox_fake::Shared,
    enrollment: crate::enroll::Enrollment,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("buzz_sandbox_reaper=info,buzz_sandbox_reaper::mentions=debug")
        .with_test_writer()
        .try_init();
    let manager = keys("11");
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &manager.public_key(), "").unwrap();
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
    let defaults = json!({
        "image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "pod_options": {"active_deadline_seconds": 3600}
    });
    let manager = Arc::new(
        Manager::new(manager, config, sandbox_fake::client(cluster), enrollment)
            .with_sandbox_defaults(defaults.as_object().unwrap().clone())
            .with_list_relay(relay, Some(tag.clone())),
    );
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let relay = relay.to_owned();
    let server = tokio::spawn(async move {
        crate::serve::run_services(manager, &relay, Some(tag), true, stop.cancelled()).await;
    });
    (cancel, server)
}

enum Action {
    Reply,
    Delegate(nostr::PublicKey),
    Return,
}

#[derive(Debug, PartialEq, Eq)]
enum HarnessProfile {
    Private,
    DenyOnly,
}

fn launch_profile(
    cluster: &sandbox_fake::Shared,
    agent: &Keys,
    expected: HarnessProfile,
) -> HarnessProfile {
    let state = cluster.lock().unwrap();
    assert!(!state.sandboxes.is_empty());
    for sandbox in state.sandboxes.values() {
        let spec = &sandbox["spec"]["podTemplate"]["spec"];

        let secret = spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap();
        let launch: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(state.secrets[secret].clone()).unwrap();
        let env = launch.data.unwrap();
        if env["BUZZ_PRIVATE_KEY"].0 != agent.secret_key().to_bech32().unwrap().as_bytes() {
            continue;
        }
        let profile = if let Some(flag) = env.get(crate::deny_only::ENV) {
            assert_eq!(flag.0, b"1");
            assert_eq!(spec["serviceAccountName"], RESTRICTED_ACCOUNT);
            HarnessProfile::DenyOnly
        } else {
            assert_ne!(spec["serviceAccountName"], RESTRICTED_ACCOUNT);
            HarnessProfile::Private
        };
        assert_eq!(profile, expected);
        return profile;
    }
    panic!("no Sandbox for {}", agent.public_key())
}

#[tokio::test]
#[ignore = "requires isolated local relay and built buzz-acp/buzz binaries"]
async fn shared_mentions_wake_offline_owners_agents_and_handoff_in_the_original_thread() {
    run_route(Route::CrossOwner).await;
}

#[tokio::test]
#[ignore = "requires isolated local relay and built buzz-acp/buzz binaries"]
async fn sibling_handoff_returns_once_to_the_coordinators_model() {
    run_route(Route::Siblings).await;
}

#[derive(Clone, Copy)]
enum Route {
    CrossOwner,
    Siblings,
}

async fn run_route(route: Route) {
    let relay = std::env::var("BUZZ_MENTION_TEST_RELAY").unwrap();
    let url = url::Url::parse(&relay).unwrap();
    assert_eq!(url.scheme(), "ws");
    assert!(matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
    let acp = PathBuf::from(std::env::var("BUZZ_SHARING_TEST_ACP").unwrap());
    let cli = PathBuf::from(std::env::var("BUZZ_SHARING_TEST_CLI").unwrap());
    assert!(acp.is_file() && cli.is_file());
    tokio::time::timeout(
        Duration::from_secs(100),
        exercise(&relay, &acp, &cli, route),
    )
    .await
    .expect("shared-agent workflow timed out");
}

async fn publish(socket: &mut NostrWsConnection, builder: EventBuilder, signer: &Keys) -> Event {
    let event = builder.sign_with_keys(signer).unwrap();
    let reply = socket.send_event(event.clone()).await.unwrap();
    assert!(
        reply.accepted,
        "fixture publication refused: {}",
        reply.message
    );
    event
}

async fn channel_events(socket: &mut NostrWsConnection, channel: uuid::Uuid) -> Vec<Event> {
    socket
        .send_raw(&json!(["REQ","shared-fixture",{"kinds":[9,40002],"#h":[channel],"limit":100}]))
        .await
        .unwrap();
    let mut events = Vec::new();
    for _ in 0..110 {
        match socket.next_event(Duration::from_secs(5)).await.unwrap() {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == "shared-fixture" => events.push(*event),
            RelayMessage::Eose { subscription_id } if subscription_id == "shared-fixture" => {
                socket
                    .send_raw(&json!(["CLOSE", "shared-fixture"]))
                    .await
                    .unwrap();
                return events;
            }
            _ => {}
        }
    }
    panic!("bounded channel query exhausted");
}

async fn wait_message(
    socket: &mut NostrWsConnection,
    channel: uuid::Uuid,
    author: nostr::PublicKey,
    text: &str,
) -> Event {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(event) = channel_events(socket, channel)
                .await
                .into_iter()
                .find(|e| e.pubkey == author && e.content.contains(text))
            {
                return event;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {text} from {author}"))
}

/// Check delivery at the ACP boundary. A relay write alone does not prove
/// that a running agent actually received the event.
fn model_event_text(directory: &Path, event: &Event) -> String {
    let captured = std::fs::read_to_string(directory.join("model-prompts.jsonl")).unwrap();
    let id = format!("Event ID: {}", event.id);
    let mut delivered = None;
    for line in captured.lines() {
        let prompt: Value = serde_json::from_str(line).unwrap();
        let blocks = prompt["params"]["prompt"].as_array().unwrap();
        for text in blocks.iter().filter_map(|block| block["text"].as_str()) {
            for _ in text.lines().filter(|line| *line == id) {
                assert!(delivered.is_none(), "duplicate delivery of {id}");
                delivered = Some(text.to_owned());
            }
        }
    }
    delivered.unwrap_or_else(|| panic!("missing delivery of {id}"))
}

fn harness(
    binaries: (&Path, &Path),
    directory: &Path,
    relay: &str,
    identity: (&Keys, &Keys),
    root: &Event,
    action: Action,
    profile: HarnessProfile,
) -> Child {
    let (acp, cli) = binaries;
    let (owner, agent) = identity;
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    std::fs::write(
        directory.join("adapter.py"),
        include_str!("shared_agent.py"),
    )
    .unwrap();
    let log = std::fs::File::create(directory.join("harness.log")).unwrap();
    let channel = root
        .tags
        .iter()
        .find_map(|tag| tag.as_slice().strip_prefix(&["h".to_owned()]))
        .and_then(|values| values.first())
        .unwrap()
        .parse::<uuid::Uuid>()
        .unwrap();
    let mut command = Command::new(acp);
    for (name, _) in std::env::vars()
        .filter(|(name, _)| name.starts_with("BUZZ_") || name.starts_with("SHARED_FIXTURE_"))
    {
        command.env_remove(name);
    }
    command
        .current_dir(directory)
        .kill_on_drop(true)
        .args([
            "--agent-command",
            "python3",
            "--agent-args",
            "adapter.py",
            "--heartbeat-interval",
            "0",
        ])
        .env("BUZZ_PRIVATE_KEY", agent.secret_key().to_secret_hex())
        .env("BUZZ_RELAY_URL", relay)
        .env("BUZZ_AUTH_TAG", auth)
        .env(
            "BUZZ_ACP_BOUND_SESSION",
            json!({"channel_id":channel,"thread_root":root.id}).to_string(),
        )
        .env(
            "BUZZ_ACP_REPLAY_FLOOR",
            root.created_at.as_secs().to_string(),
        )
        .env("BUZZ_ACP_SESSION_POLICY", "thread")
        .env("BUZZ_ACP_RESPOND_TO", "owner")
        .env("BUZZ_ACP_TRIGGER", "mentions")
        .env("BUZZ_ACP_SHARING_MANAGER", keys("11").public_key().to_hex())
        .env("SHARED_FIXTURE_CLI", cli)
        .env("SHARED_FIXTURE_CHANNEL", channel.to_string())
        .env("SHARED_FIXTURE_FROM", root.id.to_hex())
        .env("RUST_LOG", "warn")
        .stdout(std::process::Stdio::null())
        .stderr(log);
    if matches!(profile, HarnessProfile::DenyOnly) {
        // Match the Sandbox entrypoint in voltage/images/buzz-agent/profile.py.
        command.env(crate::deny_only::ENV, "1").arg("--deny-only");
    }
    match action {
        Action::Reply => {}
        Action::Delegate(target) => {
            command.env("SHARED_FIXTURE_TARGET", target.to_hex());
        }
        Action::Return => {
            command.env("SHARED_FIXTURE_RETURN", "1");
        }
    }
    command.spawn().unwrap()
}

async fn stop(mut child: Child) {
    if let Some(pid) = child.id() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status(),
        )
        .await;
    }
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        child.kill().await.unwrap();
    }
}

async fn exercise(relay: &str, acp: &Path, cli: &Path, route: Route) {
    let (a, b, agent_a, agent_b) = (keys("33"), keys("44"), keys("22"), keys("55"));
    let channel = uuid::Uuid::new_v4();
    let mut phone = NostrWsConnection::connect_authenticated(relay, &a, None)
        .await
        .unwrap();
    for member in [b.public_key(), keys("11").public_key()] {
        publish(
            &mut phone,
            EventBuilder::new(Kind::Custom(9030), "").tag(Tag::public_key(member)),
            &a,
        )
        .await;
    }
    let mut second = NostrWsConnection::connect_authenticated(relay, &b, None)
        .await
        .unwrap();
    for (owner, socket) in [(&a, &mut phone), (&b, &mut second)] {
        publish(socket, EventBuilder::new(Kind::Metadata, "{}"), owner).await;
    }
    publish(
        &mut phone,
        buzz_sdk::build_create_channel(
            channel,
            &format!("shared-{channel}"),
            Some(buzz_sdk::Visibility::Private),
            Some(buzz_sdk::ChannelKind::Stream),
            None,
            None,
            false,
        )
        .unwrap(),
        &a,
    )
    .await;
    publish(
        &mut phone,
        buzz_sdk::build_add_member(channel, &b.public_key().to_hex(), None).unwrap(),
        &a,
    )
    .await;
    let (coordinator_owner, coordinator_ns) = match route {
        Route::CrossOwner => (&b, "buzz-agent-staging-peer"),
        Route::Siblings => {
            second = NostrWsConnection::connect_authenticated(relay, &a, None)
                .await
                .unwrap();
            (&a, NS)
        }
    };
    let cluster = sandbox_fake::Shared::default();
    for (owner, agent, socket, namespace) in [
        (&a, &agent_a, &mut phone, NS),
        (coordinator_owner, &agent_b, &mut second, coordinator_ns),
    ] {
        let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
        let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
        let mut connection = NostrWsConnection::connect_authenticated(relay, agent, Some(&tag))
            .await
            .unwrap();
        publish(
            &mut connection,
            EventBuilder::new(Kind::Metadata, "{}").tag(tag),
            agent,
        )
        .await;
        publish(
            socket,
            buzz_sdk::build_add_member(
                channel,
                &agent.public_key().to_hex(),
                Some(buzz_sdk::MemberRole::Bot),
            )
            .unwrap(),
            owner,
        )
        .await;
        // Only the worker is shared. A deny-only agent may return work
        // but cannot initiate a new delegation.
        if agent.public_key() == agent_a.public_key() {
            publish(
                socket,
                buzz_sdk::sharing::Grant::builder(agent.public_key(), channel, true).unwrap(),
                owner,
            )
            .await;
        }
        publish(
            socket,
            EventBuilder::new(Kind::Custom(30177), "{}").tags([
                Tag::parse(["d", &agent.public_key().to_hex()]).unwrap(),
                Tag::parse(["runtime", "voltage.remote-workspace/sandbox"]).unwrap(),
            ]),
            owner,
        )
        .await;
        Registration::new(owner.public_key(),agent.public_key(),json!({"relay_url":relay,
            "private_key_nsec":agent.secret_key().to_bech32().unwrap(),"auth_tag":auth,
            "launch":{"command":"codex-acp","args":[],"env":{},"policy_env":{"BUZZ_ACP_SESSION_POLICY":"thread"},"owner_pubkey":owner.public_key()}}))
            .unwrap().save(sandbox_fake::client(&cluster),namespace).await.unwrap();
    }
    let (cancel, server) = start_shared_manager(
        relay,
        &a,
        shared_config(&a, &b),
        &cluster,
        crate::enroll::tests::offline(Default::default()),
    );
    wait_for(|| {
        cluster
            .lock()
            .unwrap()
            .secrets
            .values()
            .filter(|secret| secret["data"]["inbox.json"].is_string())
            .count()
            == 2
    })
    .await;
    // Discovery's activation floor is seconds, so a current message is included
    // by both first history and the overlapping live subscription.
    let first = publish(
        &mut second,
        EventBuilder::new(Kind::Custom(9), "shared fixture task").tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent_b.public_key()),
        ]),
        coordinator_owner,
    )
    .await;
    drop(second);
    wait_for(|| cluster.lock().unwrap().sandboxes.len() == 1).await;
    let b_dir = tempfile::Builder::new()
        .prefix("buzz-shared-b-")
        .tempdir()
        .unwrap()
        .keep();
    let a_dir = tempfile::Builder::new()
        .prefix("buzz-shared-a-")
        .tempdir()
        .unwrap()
        .keep();
    eprintln!("Harness evidence: {} {}", a_dir.display(), b_dir.display());
    let b_process = harness(
        (acp, cli),
        &b_dir,
        relay,
        (coordinator_owner, &agent_b),
        &first,
        Action::Delegate(agent_a.public_key()),
        launch_profile(&cluster, &agent_b, HarnessProfile::Private),
    );
    let handoff = wait_message(
        &mut phone,
        channel,
        agent_b.public_key(),
        "shared fixture handoff",
    )
    .await;
    wait_for(|| cluster.lock().unwrap().sandboxes.len() == 2).await;
    let a_process = harness(
        (acp, cli),
        &a_dir,
        relay,
        (&a, &agent_a),
        &first,
        Action::Return,
        launch_profile(&cluster, &agent_a, HarnessProfile::DenyOnly),
    );
    let reply = wait_message(
        &mut phone,
        channel,
        agent_a.public_key(),
        "shared fixture completed",
    )
    .await;
    let scope =
        buzz_sdk::sharing::task::scope(&reply, agent_b.public_key(), Timestamp::now().as_secs())
            .unwrap();
    assert_eq!(
        scope,
        buzz_sdk::sharing::task::Scope {
            channel,
            root: first.id
        }
    );
    let origin = buzz_sdk::sharing::task::origin(&reply).unwrap().unwrap();
    assert_eq!(origin.request, first.id);
    assert_eq!(origin.parent, handoff.id);
    assert_eq!(origin.agent, agent_b.public_key());
    assert_eq!(
        buzz_sdk::sharing::task::completion(&reply).unwrap(),
        Some((buzz_sdk::sharing::task::Completion::Reported, false)),
    );
    assert!(reply
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["e", &handoff.id.to_hex(), "", "reply"]));
    assert_eq!(
        buzz_sdk::sharing::task::origin(&handoff)
            .unwrap()
            .unwrap()
            .request,
        first.id
    );
    assert_eq!(
        std::fs::read_to_string(a_dir.join("model-turns")).unwrap(),
        "1"
    );
    match route {
        Route::Siblings => {
            wait_for(|| {
                std::fs::read_to_string(b_dir.join("model-turns")).is_ok_and(|count| count == "2")
            })
            .await;
            let result = model_event_text(&b_dir, &reply);
            assert!(result
                .lines()
                .any(|line| line == "Content: shared fixture completed"));
            assert!(!result.contains(&format!("buzz agents return --from {}", reply.id)));
        }
        Route::CrossOwner => {
            // A signed result alone cannot wake another owner's private agent.
            wait_message(
                &mut phone,
                channel,
                agent_b.public_key(),
                "agent is private in this channel",
            )
            .await;
            assert_eq!(
                std::fs::read_to_string(b_dir.join("model-turns")).unwrap(),
                "1"
            );
            publish(
                &mut phone,
                buzz_sdk::sharing::Grant::builder(agent_a.public_key(), channel, false)
                    .unwrap()
                    .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 1)),
                &a,
            )
            .await;
            let auth = buzz_sdk::nip_oa::compute_auth_tag(&b, &agent_b.public_key(), "").unwrap();
            let tag = buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap();
            let mut sender = NostrWsConnection::connect_authenticated(relay, &agent_b, Some(&tag))
                .await
                .unwrap();
            publish(
                &mut sender,
                buzz_sdk::sharing::task::handoff(
                    &first,
                    agent_b.public_key(),
                    agent_a.public_key(),
                    "denied after revoke",
                    Timestamp::now().as_secs(),
                )
                .unwrap(),
                &agent_b,
            )
            .await;
            wait_message(
                &mut phone,
                channel,
                agent_a.public_key(),
                "sharing grant is revoked",
            )
            .await;
            assert_eq!(cluster.lock().unwrap().sandboxes.len(), 2);
            assert_eq!(
                std::fs::read_to_string(a_dir.join("model-turns")).unwrap(),
                "1",
                "revocation must stop model access"
            );
        }
    }
    stop(a_process).await;
    stop(b_process).await;
    std::fs::remove_dir_all(a_dir).unwrap();
    std::fs::remove_dir_all(b_dir).unwrap();
    cancel.cancel();
    tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
}
