use super::*;
use futures_util::{SinkExt, StreamExt};
use nostr::{EventBuilder, Kind, Tag};
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::Message;

fn fixture(relay: String, manager: PublicKey, directory: std::path::PathBuf) -> (Client, Event) {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let event = EventBuilder::new(Kind::Custom(9), "team task")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent.public_key()),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let scope =
        buzz_sdk::sharing::task::scope(&event, agent.public_key(), Timestamp::now().as_secs())
            .unwrap();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    (
        Client {
            keys: agent.clone(),
            auth: auth.clone(),
            rest: crate::relay::RestClient {
                http: reqwest::Client::new(),
                base_url: relay.replacen("ws", "http", 1),
                keys: agent.clone(),
                auth_tag_json: Some(auth.clone()),
            },
            relay,
            manager,
            handoff_owner: None,
            scope,
            wake_receipt_path: notices::wake_receipt_path_for(&directory),
            outbox: Arc::new(Mutex::new(notices::Outbox::new(directory))),
            wake_state: Arc::default(),
            attributions: Arc::default(),
            turn_running: Arc::default(),
        },
        event,
    )
}

fn admission_server(
    listener: tokio::net::TcpListener,
    manager: Keys,
    captured: Arc<Mutex<Vec<String>>>,
    connections: usize,
    respond: impl Fn(usize) -> serde_json::Value + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for _ in 0..connections {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket
                .send(Message::Text(json!(["AUTH", "fixture"]).to_string().into()))
                .await
                .unwrap();
            let mut subscribed = None;
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                match message[0].as_str().unwrap() {
                    "AUTH" => socket
                        .send(Message::Text(
                            json!(["OK", message[1]["id"], true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap(),
                    "REQ" => {
                        subscribed = Some(message[2]["#e"][0].as_str().unwrap().to_owned());
                        socket
                            .send(Message::Text(
                                json!(["EOSE", "shared-reply"]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                    }
                    "EVENT" => {
                        let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                        if event.kind.as_u16() == 9 {
                            assert!(!event.tags.iter().any(|t| t
                                .as_slice()
                                .first()
                                .map(String::as_str)
                                == Some("p")));
                            socket
                                .send(Message::Text(
                                    json!(["OK", event.id, true, ""]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            break;
                        }
                        assert_eq!(subscribed.as_deref(), Some(event.id.to_hex().as_str()));
                        assert!(
                            serde_json::from_str::<serde_json::Value>(&event.content).is_err(),
                            "control content must be encrypted"
                        );
                        let opened = buzz_session_control::open_request(&event, &manager).unwrap();
                        assert_eq!(opened.request.op, Op::Admit);
                        let attempt = captured.lock().unwrap().len();
                        captured
                            .lock()
                            .unwrap()
                            .push(opened.request.request_id.clone());
                        socket
                            .send(Message::Text(
                                json!(["OK", event.id, true, ""]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        let response = respond(attempt);
                        let reply =
                            buzz_session_control::Reply::done(opened.request.request_id, response);
                        let event = buzz_session_control::build_reply(
                            &manager,
                            &opened.signer,
                            &event.id,
                            &reply,
                            Timestamp::now(),
                        )
                        .unwrap();
                        socket
                            .send(Message::Text(
                                json!(["EVENT", "shared-reply", event]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        break;
                    }
                    other => panic!("unexpected frame {other}"),
                }
            }
        }
    })
}

mod routed;

#[tokio::test]
async fn encrypted_admission_uses_fresh_ids_and_request_scoped_reply_filters() {
    let directory = tempfile::tempdir().unwrap();
    let manager = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = requests.clone();
    let manager_pub = manager.public_key();
    let human = Keys::generate().public_key();
    let server = admission_server(
        listener,
        manager,
        captured,
        5,
        move |attempt| match attempt {
            0 => json!({"ok":true}),
            3 => json!({"ok":true,"human":human}),
            _ => json!({"ok":false,"code":"shared_task_denied","error":"sharing was revoked"}),
        },
    );
    let (client, event) = fixture(url, manager_pub, directory.path().into());
    assert_eq!(
        client.authorize(&event).await.unwrap(),
        Admission::Allowed(event.pubkey)
    );
    assert_eq!(
        client.authorize(&event).await.unwrap(),
        Admission::Refused("sharing was revoked".into())
    );
    let (rest, rest_server) =
        crate::author_gate_tests::nip11_server(json!({"self":manager_pub})).await;
    let channels = crate::pool::ChannelInfoResolver::new(
        std::collections::HashMap::from([(
            client.scope.channel,
            crate::relay::ChannelInfo {
                name: "shared".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        rest.clone(),
    );
    let owner = buzz_sdk::nip_oa::verify_auth_tag(&client.auth, &client.keys.public_key()).unwrap();
    let owner = crate::OwnerCache::new(Some(owner.to_hex()));
    let mut gate =
        crate::InboundAuthorGate::connect(&rest, &client.keys.public_key().to_hex(), "shared-test")
            .await;
    gate.enable_sharing(Some(Arc::new(client.clone())));
    let inbound = || crate::relay::BuzzEvent {
        channel_id: client.scope.channel,
        connection_generation: 0,
        event: event.clone(),
    };
    assert!(crate::authorize_normal_listener_event(
        &mut gate,
        inbound(),
        &crate::config::RespondTo::Owner,
        &Default::default(),
        &owner,
        &channels,
        &rest
    )
    .await
    .unwrap()
    .is_none());
    let allowed = crate::authorize_normal_listener_event(
        &mut gate,
        inbound(),
        &crate::config::RespondTo::Owner,
        &Default::default(),
        &owner,
        &channels,
        &rest,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        allowed.into_parts().1,
        human.to_hex(),
        "a verified manager response supplies the workflow's authorizing human"
    );
    rest_server.abort();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("expected four admissions and one refusal publication")
        .unwrap();
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    let ids = requests.lock().unwrap();
    assert_eq!(ids.len(), 4);
    assert_ne!(
        ids[0], ids[1],
        "a cached transport approval must not survive revocation"
    );
}

#[test]
fn delegated_author_metadata_cannot_replace_a_handoff_signer_or_accept_malformed_humans() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    let human = Keys::generate().public_key();
    assert_eq!(
        admitted_author(&json!({"human":human}), &root).unwrap(),
        human
    );
    for value in [
        json!(null),
        json!(42),
        json!("invalid"),
        json!(human.to_hex().to_uppercase()),
    ] {
        assert!(admitted_author(&json!({"human":value}), &root).is_err());
    }
    let handoff = buzz_sdk::sharing::task::handoff(
        &root,
        client.keys.public_key(),
        Keys::generate().public_key(),
        "continue",
        Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&client.keys)
    .unwrap();
    assert_eq!(
        admitted_author(&json!({"human":human}), &handoff).unwrap(),
        client.keys.public_key(),
        "a handoff must retain its actual agent signer"
    );
}

#[tokio::test]
async fn failed_refusal_delivery_is_durable_and_does_not_generate_agent_mentions() {
    let directory = tempfile::tempdir().unwrap();
    let (client, event) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().into(),
    );
    client
        .refuse(&event, "authorization unavailable; mention me again")
        .await
        .unwrap();
    let mut outbox = notices::Outbox::new(directory.path().into());
    let due = outbox
        .next(Timestamp::now().as_secs() + 60)
        .unwrap()
        .unwrap();
    let notice = due.record();
    assert_eq!(notice.trigger, event.id);
    assert_eq!(notice.attempts, 1);
    assert!(notice.event.verify().is_ok());
    assert!(!notice
        .event
        .tags
        .iter()
        .any(|t| t.as_slice().first().map(String::as_str) == Some("p")));
    assert!(notice.event.content.contains("authorization unavailable"));
    assert!(notice
        .event
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["buzz-handoff-status", "refused"]));
    let outside = EventBuilder::new(Kind::Custom(9), "different thread")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::public_key(client.keys.public_key()),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    assert!(!client.accepts(&outside));
    assert!(client.refuse(&outside, "no").await.is_err());
}

mod notice_delivery;

#[tokio::test]
async fn queued_shared_task_is_rechecked_before_context_or_acp_session_creation() {
    use crate::pool::{OwnedAgent, PromptOutcome, SessionState};
    let directory = tempfile::tempdir().unwrap();
    let (client, event) = fixture(
        "ws://127.0.0.1:1".into(),
        Keys::generate().public_key(),
        directory.path().join("notices"),
    );
    let capture = directory.path().join("acp-wire.ndjson");
    let quoted = capture.to_string_lossy().replace('\'', "'\\''");
    let script =
        format!("while IFS= read -r line; do printf '%s\\n' \"$line\" >> '{quoted}'; done");
    let acp = crate::acp::AcpClient::spawn("bash", &["-c".into(), script], &[], false)
        .await
        .unwrap();
    let agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "sharing-boundary".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    ctx.agent_owner_pubkey =
        Some(buzz_sdk::nip_oa::verify_auth_tag(&client.auth, &client.keys.public_key()).unwrap());
    ctx.agent_keys = client.keys.clone();
    ctx.sharing = Some(Arc::new(client.clone()));
    ctx.memory_enabled = true;
    ctx.initial_message = Some("private setup context must not be sent".into());
    ctx.dedup_mode = crate::config::DedupMode::Queue;
    let batch = crate::queue::FlushBatch {
        channel_id: client.scope.channel,
        scope: crate::scope::SessionScope::Thread {
            channel_id: client.scope.channel,
            root_event_id: client.scope.root.to_hex(),
        },
        events: vec![crate::queue::BatchEvent {
            event: event.clone(),
            prompt_tag: "shared".into(),
            received_at: std::time::Instant::now(),
            edit: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(3),
        crate::pool::run_prompt_task(
            agent,
            Some(batch),
            None,
            Arc::new(ctx),
            send,
            None,
            "queued-shared-task".into(),
            Default::default(),
        ),
    )
    .await
    .unwrap();
    let mut result = receive.recv().await.unwrap();
    assert!(matches!(
        result.outcome,
        PromptOutcome::Error(crate::acp::AcpError::TaskPermission(_))
    ));
    assert_eq!(
        result.batch.take().unwrap().events[0].event.id,
        event.id,
        "retain the original task for bounded retry"
    );
    result.agent.acp.shutdown().await;
    assert!(
        !capture.exists(),
        "an indeterminate shared task must not reach memory or ACP session setup"
    );
}

/// A signed peer completion addressed to the bound agent, plus a fixture
/// relay that serves its original request created `request_age` seconds ago.
/// Refusals go to an unreachable relay, so they land in the durable outbox.
async fn completion_wake(
    request_age: u64,
    directory: &std::path::Path,
) -> (Client, Event, tokio::task::JoinHandle<()>) {
    let (client, root, completion, server) = completion_wake_on_root(request_age, directory).await;
    drop(root);
    (client, completion, server)
}

/// A completion of a fresh handoff of `root` from the bound agent to `worker`.
/// Each call uses a new handoff, so each completion has its own wake key.
fn peer_completion(client: &Client, root: &Event, worker: &Keys) -> Event {
    use buzz_sdk::sharing::task;

    let now = Timestamp::now().as_secs();
    let work = format!("work {}", uuid::Uuid::new_v4());
    let handoff = task::handoff(
        root,
        client.keys.public_key(),
        worker.public_key(),
        &work,
        now,
    )
    .unwrap()
    .sign_with_keys(&client.keys)
    .unwrap();
    task::complete(
        &handoff,
        worker.public_key(),
        "done",
        task::Completion::Reported,
        false,
        now,
    )
    .unwrap()
    .sign_with_keys(worker)
    .unwrap()
}

/// [`completion_wake`], also returning the original request so a test can
/// build more completions of it with [`peer_completion`].
async fn completion_wake_on_root(
    request_age: u64,
    directory: &std::path::Path,
) -> (Client, Event, Event, tokio::task::JoinHandle<()>) {
    use axum::{routing::post, Json, Router};
    use buzz_sdk::sharing::task;

    let agent = Keys::generate();
    let worker = Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let root = EventBuilder::new(Kind::Custom(9), "team task")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(agent.public_key()),
        ])
        .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - request_age))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let served = root.clone();
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Vec<serde_json::Value>>| {
            let served = served.clone();
            async move {
                let wanted = filters[0]["ids"][0].as_str().unwrap_or_default();
                Json(if wanted == served.id.to_hex() {
                    vec![served]
                } else {
                    vec![]
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client {
        keys: agent.clone(),
        auth: String::new(),
        relay: "ws://127.0.0.1:1".into(),
        manager: Keys::generate().public_key(),
        handoff_owner: None,
        scope: task::Scope {
            channel,
            root: root.id,
        },
        rest: crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{address}"),
            keys: agent,
            auth_tag_json: None,
        },
        wake_receipt_path: notices::wake_receipt_path_for(&directory.join("outbox")),
        outbox: Arc::new(Mutex::new(notices::Outbox::new(directory.join("outbox")))),
        wake_state: Arc::default(),
        attributions: Arc::default(),
        turn_running: Arc::default(),
    };
    let completion = peer_completion(&client, &root, &worker);
    (client, root, completion, server)
}

fn wake_batch(client: &Client, events: Vec<Event>) -> crate::queue::FlushBatch {
    crate::queue::FlushBatch {
        channel_id: client.scope.channel,
        scope: crate::scope::SessionScope::Thread {
            channel_id: client.scope.channel,
            root_event_id: client.scope.root.to_hex(),
        },
        events: events
            .into_iter()
            .map(|event| crate::queue::BatchEvent {
                event,
                prompt_tag: String::new(),
                received_at: std::time::Instant::now(),
                edit: None,
            })
            .collect(),
        cancelled_events: Vec::new(),
        cancel_reason: None,
    }
}

fn refusals(directory: &std::path::Path) -> Vec<String> {
    let mut outbox = notices::Outbox::new(directory.join("outbox"));
    let mut found = Vec::new();
    while let Some(due) = outbox.next(Timestamp::now().as_secs() + 3600).unwrap() {
        found.push(due.record().event.content.clone());
        due.retire().unwrap();
    }
    found
}

#[tokio::test]
async fn a_same_process_replay_reports_an_unknown_outcome_only_after_dispatch_ends() {
    let directory = tempfile::tempdir().unwrap();
    let (client, completion, server) = completion_wake(60, directory.path()).await;
    let mut admitted = BTreeMap::new();
    assert!(client.admit_wake_ingress(&completion, &mut admitted).await);
    assert!(!client.admit_wake_ingress(&completion, &mut admitted).await);
    assert!(
        refusals(directory.path()).is_empty(),
        "queued duplicate is silent"
    );

    let mut batch = wake_batch(&client, vec![completion.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    assert_eq!(wakes.len(), 1);
    let hold = client.reserve_wakes(wakes).await.unwrap().unwrap();
    assert!(!client.admit_wake_ingress(&completion, &mut admitted).await);
    assert!(
        refusals(directory.path()).is_empty(),
        "a replay during the dispatch is still in delivery"
    );

    // The prompt ended without an acknowledgement in this same process.
    drop(hold);
    assert!(!client.admit_wake_ingress(&completion, &mut admitted).await);
    let reported = refusals(directory.path());
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("completion delivery outcome is unknown"));

    let mut requeued = wake_batch(&client, vec![completion]);
    assert!(client
        .prepare_wakes(&mut requeued)
        .await
        .unwrap()
        .is_empty());
    assert!(
        requeued.events.is_empty(),
        "an ambiguous wake is never resent"
    );
    assert_eq!(refusals(directory.path()).len(), 1);
    server.abort();
}

#[tokio::test]
async fn a_flooding_sender_is_bounded_without_starving_other_completions() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, completion, server) = completion_wake_on_root(60, directory.path()).await;
    let flooder = Keys::generate();
    let mut admitted = BTreeMap::new();
    for _ in 0..wake_receipts::MAX_RECEIPTS_PER_SENDER {
        let flood = peer_completion(&client, &root, &flooder);
        assert!(client.admit_wake_ingress(&flood, &mut admitted).await);
    }
    assert!(refusals(directory.path()).is_empty());
    let over = peer_completion(&client, &root, &flooder);
    assert!(!client.admit_wake_ingress(&over, &mut admitted).await);
    let reported = refusals(directory.path());
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("too many completions from this sender"));
    assert!(
        client.admit_wake_ingress(&completion, &mut admitted).await,
        "another sender's completion is still admitted"
    );

    // Durable receipts from an earlier process count toward the same bound,
    // and a key that is both reserved and still remembered counts once.
    let peer = Keys::generate();
    let mut admitted = BTreeMap::new();
    let expires = Timestamp::now().as_secs() + 3600;
    let earlier: Vec<(String, u64)> = (2..wake_receipts::MAX_RECEIPTS_PER_SENDER)
        .map(|n| (format!("{}/earlier/{n}", peer.public_key()), expires))
        .collect();
    let path = client.wake_receipt_path.clone();
    assert!(wake_receipts::reserve(&path, &earlier, Timestamp::now().as_secs()).unwrap());
    let first = peer_completion(&client, &root, &peer);
    assert!(client.admit_wake_ingress(&first, &mut admitted).await);
    let mut batch = wake_batch(&client, vec![first]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    client
        .acknowledge_wakes(client.reserve_wakes(wakes).await.unwrap().unwrap())
        .await
        .unwrap();
    let second = peer_completion(&client, &root, &peer);
    assert!(client.admit_wake_ingress(&second, &mut admitted).await);
    let third = peer_completion(&client, &root, &peer);
    assert!(!client.admit_wake_ingress(&third, &mut admitted).await);
    let reported = refusals(directory.path());
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("too many completions from this sender"));
    server.abort();
}

#[tokio::test]
async fn an_acknowledged_wake_replay_is_silent() {
    let directory = tempfile::tempdir().unwrap();
    let (client, completion, server) = completion_wake(60, directory.path()).await;
    let mut admitted = BTreeMap::new();
    assert!(client.admit_wake_ingress(&completion, &mut admitted).await);
    let mut batch = wake_batch(&client, vec![completion.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    let hold = client.reserve_wakes(wakes).await.unwrap().unwrap();
    client.acknowledge_wakes(hold).await.unwrap();
    assert!(client.wake_state.lock().unwrap().in_flight.is_empty());
    assert!(!client.admit_wake_ingress(&completion, &mut admitted).await);
    assert!(refusals(directory.path()).is_empty());
    server.abort();
}

#[tokio::test]
async fn a_wake_that_expires_while_queued_is_refused_instead_of_dropped() {
    let directory = tempfile::tempdir().unwrap();
    let (client, completion, server) = completion_wake(
        buzz_sdk::sharing::budget::LIFETIME_SECONDS + 1,
        directory.path(),
    )
    .await;
    let mut batch = wake_batch(&client, vec![completion]);
    assert!(client.prepare_wakes(&mut batch).await.unwrap().is_empty());
    assert!(batch.events.is_empty());
    let reported = refusals(directory.path());
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("original task has expired"));
    server.abort();
}

/// The harness's own interrupt of a turn that carries a peer completion
/// re-presents the completion in the merged re-prompt. The sender gets no
/// unknown-outcome notice, and the continuation turn acknowledges the wake.
#[tokio::test]
async fn an_interrupted_completion_turn_carries_its_wake_to_the_re_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let (client, completion, server) = completion_wake(60, directory.path()).await;
    let client = Arc::new(client);
    let wire = directory.path().join("prompts.ndjson");
    // Holds the first prompt until it is cancelled; answers later prompts.
    let script = format!(
        r#"
import json, sys
held, prompts = None, 0
for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if method == "session/prompt":
        prompts += 1
        with open({wire:?}, "a") as log:
            log.write(json.dumps(message["params"]) + "\n")
        if prompts == 1:
            held = message["id"]
            continue
        reply = {{"id": message["id"], "result": {{"stopReason": "end_turn"}}}}
    elif method == "session/cancel" and held is not None:
        reply, held = {{"id": held, "result": {{"stopReason": "cancelled"}}}}, None
    elif "id" in message and method:
        reply = {{"id": message["id"], "result": {{}}}}
    else:
        continue
    print(json.dumps({{"jsonrpc": "2.0", **reply}}), flush=True)
"#,
        wire = wire.display().to_string(),
    );
    let acp = crate::acp::AcpClient::spawn("python3", &["-c".into(), script], &[], false)
        .await
        .unwrap();
    let scope = crate::scope::SessionScope::Thread {
        channel_id: client.scope.channel,
        root_event_id: client.scope.root.to_hex(),
    };
    let mut state = crate::pool::SessionState::default();
    state.sessions.insert(scope.clone(), "test-session".into());
    let agent = crate::pool::OwnedAgent {
        index: 0,
        acp,
        state,
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "carried-wake".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    ctx.agent_keys = client.keys.clone();
    // Dispatch admission is not under test: admit the worker as the owner.
    ctx.agent_owner_pubkey = Some(completion.pubkey);
    ctx.rest_client = client.rest.clone();
    ctx.channel_info =
        crate::pool::ChannelInfoResolver::new(Default::default(), client.rest.clone());
    ctx.sharing = Some(client.clone());
    ctx.dedup_mode = crate::config::DedupMode::Queue;
    let ctx = Arc::new(ctx);
    let prompts = || {
        std::fs::read_to_string(&wire)
            .map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let (control, control_rx) = tokio::sync::oneshot::channel();
    let first = tokio::spawn(crate::pool::run_prompt_task(
        agent,
        Some(wake_batch(&client, vec![completion.clone()])),
        None,
        ctx.clone(),
        send.clone(),
        Some(control_rx),
        "completion-turn".into(),
        Default::default(),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while prompts().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the completion reaches ACP");
    control
        .send(crate::pool::ControlSignal::Interrupt)
        .unwrap_or_else(|_| panic!("the turn is still running"));
    first.await.unwrap();
    let cancelled = receive.recv().await.unwrap();
    assert!(matches!(
        cancelled.outcome,
        crate::pool::PromptOutcome::Cancelled
    ));

    // The main loop requeues the interrupted batch for the merged re-prompt.
    let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
    queue.requeue_as_cancelled(
        cancelled.batch.expect("the interrupted batch is requeued"),
        crate::queue::CancelReason::Interrupt,
    );
    let merged = queue.flush_next().expect("the merged re-prompt");
    let mut agent = cancelled.agent;
    agent.state.sessions.insert(scope, "test-session".into());
    tokio::time::timeout(
        Duration::from_secs(10),
        crate::pool::run_prompt_task(
            agent,
            Some(merged),
            None,
            ctx.clone(),
            send,
            None,
            "continuation-turn".into(),
            Default::default(),
        ),
    )
    .await
    .unwrap();
    let mut continued = receive.recv().await.unwrap();
    assert!(matches!(
        continued.outcome,
        crate::pool::PromptOutcome::Ok(_)
    ));

    let sent = prompts();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1].contains(&completion.id.to_hex()),
        "the re-prompt re-presents the completion"
    );
    assert!(
        refusals(directory.path()).is_empty(),
        "a harness-initiated cancel is not an unknown outcome"
    );
    let (key, _) = client.wake_key(&completion).unwrap();
    assert_eq!(
        client
            .prior_wake(&key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(true),
        "the continuation turn acknowledges the wake"
    );
    assert!(client.wake_state.lock().unwrap().in_flight.is_empty());
    assert!(client.wake_state.lock().unwrap().carried.is_empty());
    continued.agent.acp.shutdown().await;
    server.abort();
}

/// A human reply in the bound thread that the manager admitted with `kind`.
fn attributed_reply(client: &Client, root: &Event, human: &Keys, kind: AttributionKind) -> Event {
    let event = EventBuilder::new(Kind::Custom(9), "please also check the tests")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::public_key(client.keys.public_key()),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(human)
        .unwrap();
    remember(client, &event, human, kind);
    event
}

fn remember(client: &Client, event: &Event, human: &Keys, kind: AttributionKind) {
    client.attributions.lock().unwrap().insert(
        event.id,
        (
            Attribution {
                requester: human.public_key(),
                kind,
            },
            u64::MAX,
        ),
    );
}

/// The same agent after a process restart: durable receipts survive, memory
/// does not.
fn restarted(client: &Client) -> Client {
    Client {
        wake_state: Arc::default(),
        attributions: Arc::default(),
        turn_running: Arc::default(),
        ..client.clone()
    }
}

#[tokio::test]
async fn an_attributed_turn_is_delivered_at_most_once_across_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;
    let human = Keys::generate();
    let reply = attributed_reply(&client, &root, &human, AttributionKind::Correction);

    // Crash before dispatch: nothing was reserved, so the retry delivers.
    let mut batch = wake_batch(&client, vec![reply.clone()]);
    assert_eq!(client.prepare_wakes(&mut batch).await.unwrap().len(), 1);
    let after_crash = restarted(&client);
    remember(&after_crash, &reply, &human, AttributionKind::Correction);
    let mut batch = wake_batch(&after_crash, vec![reply.clone()]);
    let wakes = after_crash.prepare_wakes(&mut batch).await.unwrap();
    assert_eq!(wakes.len(), 1);
    assert_eq!(batch.events.len(), 1);

    // Dispatch happened and was acknowledged; a restart replays the event.
    let hold = after_crash.reserve_wakes(wakes).await.unwrap().unwrap();
    after_crash.acknowledge_wakes(hold).await.unwrap();
    let after_dispatch = restarted(&client);
    remember(&after_dispatch, &reply, &human, AttributionKind::Correction);
    let mut admitted = BTreeMap::new();
    assert!(
        !after_dispatch
            .admit_wake_ingress(&reply, &mut admitted)
            .await
    );
    let mut batch = wake_batch(&after_dispatch, vec![reply]);
    assert!(after_dispatch
        .prepare_wakes(&mut batch)
        .await
        .unwrap()
        .is_empty());
    assert!(
        batch.events.is_empty(),
        "an acknowledged turn is not resent"
    );
    assert!(refusals(directory.path()).is_empty(), "and it is silent");
    server.abort();
}

#[tokio::test]
async fn a_crash_during_attributed_dispatch_is_reported_and_never_resent() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;
    let human = Keys::generate();
    let reply = attributed_reply(&client, &root, &human, AttributionKind::Request);
    let mut batch = wake_batch(&client, vec![reply.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    let hold = client.reserve_wakes(wakes).await.unwrap().unwrap();
    // The process dies after the receipt and before the acknowledgement.
    std::mem::forget(hold);
    let after_crash = restarted(&client);
    remember(&after_crash, &reply, &human, AttributionKind::Request);
    let mut batch = wake_batch(&after_crash, vec![reply]);
    assert!(after_crash
        .prepare_wakes(&mut batch)
        .await
        .unwrap()
        .is_empty());
    assert!(batch.events.is_empty());
    let reported = refusals(directory.path());
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("may have been interrupted"));
    server.abort();
}

#[tokio::test]
async fn two_attributed_turns_have_independent_delivery_keys() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;
    let first = attributed_reply(&client, &root, &Keys::generate(), AttributionKind::Request);
    let second = attributed_reply(&client, &root, &Keys::generate(), AttributionKind::Request);
    let mut batch = wake_batch(&client, vec![first, second]);
    assert_eq!(client.prepare_wakes(&mut batch).await.unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn the_prompt_names_the_requester_for_the_first_reply() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, completion, server) = completion_wake_on_root(60, directory.path()).await;
    let human = Keys::generate();
    let reply = attributed_reply(&client, &root, &human, AttributionKind::Correction);
    let section = client
        .attribution_section(std::slice::from_ref(&reply))
        .expect("an attributed turn has a section");
    assert!(section.contains("For @name"));
    assert!(section.contains(&format!("--mention {}", human.public_key().to_hex())));
    assert!(section.contains("correction"));
    assert!(client.attribution_section(&[root]).is_none());
    assert!(
        client.attribution_section(&[completion]).is_none(),
        "an agent's completion is not attributed to a person"
    );
    server.abort();
}

#[test]
fn only_a_well_formed_committed_attribution_is_trusted() {
    let human = Keys::generate().public_key();
    let committed = committed_attribution(&json!({"ok":true,"requester":human,"kind":"start"}))
        .unwrap()
        .unwrap();
    assert_eq!(committed.requester, human);
    assert_eq!(committed.kind, AttributionKind::Start);
    assert!(committed_attribution(&json!({"ok":true}))
        .unwrap()
        .is_none());
    assert!(committed_attribution(&json!({"requester":human,"kind":"other"})).is_err());
    assert!(committed_attribution(&json!({"requester":"nothex","kind":"start"})).is_err());
}

/// A provider refusal before the turn ran keeps the wake: carrying the hold
/// (what `pool` does for such a failure) lets the requeued batch retry it,
/// where an unclassified failure reports it and never resends.
#[tokio::test]
async fn a_refusal_before_acceptance_retries_and_another_failure_does_not() {
    use crate::acp::AcpError;
    let refusal = |data| AcpError::AgentError {
        code: -32603,
        message: "Internal error".into(),
        data: Some(data),
    };
    assert!(refused_before_acceptance(&refusal(
        json!({"errorKind": "rate_limit"})
    )));
    assert!(refused_before_acceptance(&refusal(
        json!({"codexErrorInfo": "serverOverloaded"})
    )));
    assert!(!refused_before_acceptance(&refusal(
        json!({"errorKind": "billing_error"})
    )));
    assert!(!refused_before_acceptance(&AcpError::AgentExited));
    assert!(!refused_before_acceptance(&AcpError::IdleTimeout(
        Duration::from_secs(1)
    )));

    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;
    let human = Keys::generate();
    let reply = attributed_reply(&client, &root, &human, AttributionKind::Request);
    let mut batch = wake_batch(&client, vec![reply.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    client.reserve_wakes(wakes).await.unwrap().unwrap().carry();
    let mut batch = wake_batch(&client, vec![reply.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    assert_eq!(wakes.len(), 1, "the carried wake is delivered again");
    assert_eq!(batch.events.len(), 1);
    assert!(refusals(directory.path()).is_empty());

    // Dropped without a carry: the next dispatch reports and drops it.
    drop(client.reserve_wakes(wakes).await.unwrap().unwrap());
    let mut batch = wake_batch(&client, vec![reply]);
    assert!(client.prepare_wakes(&mut batch).await.unwrap().is_empty());
    assert_eq!(refusals(directory.path()).len(), 1);
    server.abort();
}

#[tokio::test]
async fn attributions_are_dropped_with_their_budget() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;
    let old = attributed_reply(&client, &root, &Keys::generate(), AttributionKind::Request);
    client
        .attributions
        .lock()
        .unwrap()
        .get_mut(&old.id)
        .unwrap()
        .1 = 0;
    let fresh = attributed_reply(&client, &root, &Keys::generate(), AttributionKind::Request);
    // `remember` is what the admission exchange calls on every commit.
    client.remember(
        &fresh,
        Attribution {
            requester: Keys::generate().public_key(),
            kind: AttributionKind::Request,
        },
    );
    assert!(client.attribution(&old).is_none(), "expired entry pruned");
    assert!(client.attribution(&fresh).is_some());
    server.abort();
}

async fn signed_manager(
    responses: Vec<serde_json::Value>,
) -> (String, PublicKey, tokio::task::JoinHandle<()>) {
    let manager = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let manager_pub = manager.public_key();
    let server = tokio::spawn(async move {
        for response in responses {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket
                .send(Message::Text(json!(["AUTH", "fixture"]).to_string().into()))
                .await
                .unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                match message[0].as_str().unwrap() {
                    "AUTH" => socket
                        .send(Message::Text(
                            json!(["OK", message[1]["id"], true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap(),
                    "REQ" => socket
                        .send(Message::Text(
                            json!(["EOSE", "shared-reply"]).to_string().into(),
                        ))
                        .await
                        .unwrap(),
                    "EVENT" => {
                        let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                        let opened = buzz_session_control::open_request(&event, &manager).unwrap();
                        socket
                            .send(Message::Text(
                                json!(["OK", event.id, true, ""]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        let reply =
                            buzz_session_control::Reply::done(opened.request.request_id, response);
                        let reply = buzz_session_control::build_reply(
                            &manager,
                            &opened.signer,
                            &event.id,
                            &reply,
                            Timestamp::now(),
                        )
                        .unwrap();
                        socket
                            .send(Message::Text(
                                json!(["EVENT", "shared-reply", reply]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        break;
                    }
                    other => panic!("unexpected frame {other}"),
                }
            }
        }
    });
    (url, manager_pub, server)
}

/// A queued turn is admitted again when it starts: after the owner narrows the
/// person allowlist, the manager's answer flips and the turn is refused with
/// the visible reason instead of running.
#[tokio::test]
async fn a_queued_turn_is_refused_after_the_allowlist_changes() {
    const REASON: &str = "the agent's owner has not allowed you to use this agent";
    let directory = tempfile::tempdir().unwrap();
    let (url, manager_pub, server) = signed_manager(vec![
        json!({"ok":true}),
        json!({"ok":false,"code":"shared_task_denied","error":REASON}),
    ])
    .await;
    let (client, event) = fixture(url, manager_pub, directory.path().into());
    let channel = client.scope.channel;
    let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
    ctx.sharing = Some(Arc::new(client));
    let batch = || crate::queue::FlushBatch {
        channel_id: channel,
        scope: crate::scope::SessionScope::Thread {
            channel_id: channel,
            root_event_id: "a".repeat(64),
        },
        events: vec![crate::queue::BatchEvent {
            event: event.clone(),
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            edit: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let mut queued = batch();
    assert!(crate::pool::dispatch_refusal(&ctx, &mut queued)
        .await
        .is_none());
    assert_eq!(queued.events.len(), 1, "listed requester runs");
    let mut queued = batch();
    let refusal = crate::pool::dispatch_refusal(&ctx, &mut queued).await;
    assert_eq!(refusal.as_deref(), Some(REASON));
    assert!(queued.events.is_empty(), "unlisted requester is dropped");
    server.await.unwrap();
}

#[tokio::test]
async fn duplicate_notice_does_not_claim_the_original_was_refused() {
    let directory = tempfile::tempdir().unwrap();
    let (url, manager, server) = signed_manager(vec![json!({
        "ok": false,
        "code": "shared_handoff_duplicate",
        "error": "handoff already admitted; original pickup unknown",
        "retryable": false,
    })])
    .await;
    let (client, root) = fixture(url, manager, directory.path().into());
    let sender = Keys::generate();
    let source = EventBuilder::new(Kind::Custom(9), "delegate this")
        .tags([
            Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
            Tag::public_key(sender.public_key()),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let retry = buzz_sdk::sharing::task::handoff(
        &source,
        sender.public_key(),
        client.keys.public_key(),
        "continue",
        Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&sender)
    .unwrap();
    let Admission::Refused(reason) = client.authorize(&retry).await.unwrap() else {
        panic!("duplicate handoff was admitted");
    };
    // Close the relay so the signed receipt stays in the durable outbox.
    server.await.unwrap();
    client.refuse(&retry, &reason).await.unwrap();
    let mut outbox = notices::Outbox::new(directory.path().into());
    let due = outbox
        .next(Timestamp::now().as_secs() + 60)
        .unwrap()
        .unwrap();
    let notice = due.record();
    assert_eq!(notice.trigger, retry.id);
    assert_eq!(notice.event.pubkey, client.keys.public_key());
    assert!(notice
        .event
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["e", &retry.id.to_hex(), "", "reply"]));
    notice.event.verify().unwrap();
    assert!(notice
        .event
        .tags
        .iter()
        .any(|tag| tag.as_slice() == ["buzz-handoff-status", "unknown"]));
}

#[tokio::test]
async fn wake_receipt_operations_do_not_block_on_outbox_lock() {
    let directory = tempfile::tempdir().unwrap();
    let (client, completion, server) = completion_wake(60, directory.path()).await;
    // Hold the outbox mutex on a dedicated OS thread across all wake receipt
    // operations to verify `wake_receipt_path` never contends on `self.outbox`.
    let outbox = Arc::clone(&client.outbox);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = std::thread::spawn(move || {
        let _guard = outbox.lock().unwrap();
        locked_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    locked_rx.recv().unwrap();

    let (key, _) = client.wake_key(&completion).unwrap();
    let lookup = client
        .prior_wake(&key, Timestamp::now().as_secs())
        .await
        .unwrap();
    assert!(lookup.acknowledged.is_none());

    let mut batch = wake_batch(&client, vec![completion.clone()]);
    let wakes = client.prepare_wakes(&mut batch).await.unwrap();
    assert_eq!(wakes.len(), 1);
    let hold = client.reserve_wakes(wakes).await.unwrap().unwrap();
    client.acknowledge_wakes(hold).await.unwrap();

    let after = client
        .prior_wake(&key, Timestamp::now().as_secs())
        .await
        .unwrap();
    assert_eq!(after.acknowledged, Some(true));
    let _ = release_tx.send(());
    blocker.join().unwrap();
    server.abort();
}

#[tokio::test]
async fn wake_hold_carry_removes_in_flight_entry_and_attributions_are_capped() {
    let directory = tempfile::tempdir().unwrap();
    let (client, root, _completion, server) = completion_wake_on_root(60, directory.path()).await;

    // Carrying a wake must clear it from `in_flight` even if it has expired.
    let expired_key = "expired/key/test".to_string();
    client
        .wake_state
        .lock()
        .unwrap()
        .in_flight
        .insert(expired_key.clone());
    let hold = WakeHold {
        wakes: vec![(expired_key.clone(), 0)],
        state: Arc::clone(&client.wake_state),
    };
    hold.carry();
    {
        let state = client.wake_state.lock().unwrap();
        assert!(!state.in_flight.contains(&expired_key));
        assert!(!state.carried.contains_key(&expired_key));
    }

    // `remember` must cap `attributions` at `MAX_ATTRIBUTIONS`.
    let human = Keys::generate();
    for i in 0..(MAX_ATTRIBUTIONS + 16) {
        let ev = EventBuilder::new(Kind::Custom(9), format!("msg {i}"))
            .tags([
                Tag::parse(["h", &client.scope.channel.to_string()]).unwrap(),
                Tag::public_key(client.keys.public_key()),
                Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            ])
            .sign_with_keys(&human)
            .unwrap();
        client.remember(
            &ev,
            Attribution {
                requester: human.public_key(),
                kind: AttributionKind::Request,
            },
        );
    }
    assert!(client.attributions.lock().unwrap().len() <= MAX_ATTRIBUTIONS);
    server.abort();
}
