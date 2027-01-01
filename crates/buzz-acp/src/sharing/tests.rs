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

#[tokio::test]
async fn direct_cancelled_and_downgraded_turns_preserve_wake_hold_job_ack_notice_count_and_next_clean_turn(
) {
    let downgrade = r#""modelVersion":"3.1-flash-lite-05-2026""#;
    let echoed = r#""_meta":{"model":"gemini-4-neon-high"}"#;
    let null = r#""_meta":{"modelVersion":null}"#;
    for mode in [
        crate::config::DedupMode::Queue,
        crate::config::DedupMode::Drop,
    ] {
        assert_direct_model_failure(mode, &format!("{echoed},{downgrade}"), null, false).await;
        assert_direct_model_failure(mode, echoed, &format!("{null},{downgrade}"), false).await;
    }
}

// Re-enter this test in the ACP subprocess. Only the guard's clock advances:
// the parent's prompt, cancellation and queue deadlines stay real.
#[cfg(unix)]
#[tokio::test]
async fn guard_renewal_after_tool_effect_does_not_replay_queue_turn() {
    use tokio::io::AsyncWriteExt;

    if let Ok(script) = std::env::var("BUZZ_TEST_GUARD_RENEWAL_SCRIPT") {
        let clock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = clock.local_addr().unwrap().port().to_string();
        let guard = buzz_cli::run_from_args([
            "ghost-kitchen",
            "gemini-guard",
            "--",
            "bash",
            &script,
            &port,
        ]);
        let cross_deadline = async {
            let (mut barrier, _) = clock.accept().await.unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
            tokio::time::resume();
            tokio::task::yield_now().await;
            barrier.write_all(b"continue\n").await.unwrap();
        };
        let (code, ()) = tokio::join!(guard, cross_deadline);
        assert_eq!(code, 0);
        return;
    }

    assert_direct_model_failure(
        crate::config::DedupMode::Queue,
        r#""modelVersion":"3.1-flash-lite-05-2026""#,
        r#""_meta":{"modelVersion":null}"#,
        true,
    )
    .await;
}

async fn assert_direct_model_failure(
    mode: crate::config::DedupMode,
    update: &str,
    terminal: &str,
    renew_guard: bool,
) {
    use axum::{routing::post, Json, Router};

    let directory = tempfile::tempdir().unwrap();
    let (client, root, _unused_completion, server) =
        completion_wake_on_root(60, directory.path()).await;
    let peer = Keys::generate();
    let completion_cancel = peer_completion(&client, &root, &peer);
    let completion_downgrade = peer_completion(&client, &root, &peer);
    let completion_clean = peer_completion(&client, &root, &peer);

    let channel_id = client.scope.channel;
    let scope = crate::scope::SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };

    // Authorized trigger reply in the bound thread (signed by `peer`, our test owner).
    let source_trigger = EventBuilder::new(Kind::Custom(9), "run job")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .sign_with_keys(&peer)
        .unwrap();

    let callback_dir = tempfile::tempdir().unwrap();
    let callback_scope = crate::job_notifications::CallbackScope::for_test(
        callback_dir.path().to_owned(),
        channel_id,
        root.id,
    );

    // Synthetic local job-wake events backed by real `<job_id>.enqueued` disk receipts.
    let make_job_event = |job_id: &str| {
        let ev = EventBuilder::new(Kind::Custom(9), format!("job {job_id} finished"))
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
                Tag::parse(["buzz-job-wake", job_id]).unwrap(),
                Tag::parse(["buzz-job-source", &source_trigger.id.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&client.keys)
            .unwrap();
        std::fs::write(
            callback_dir.path().join(format!("{job_id}.enqueued")),
            format!("{}\n", ev.id.to_hex()),
        )
        .unwrap();
        crate::queue::BatchEvent {
            edit: None,
            event: ev,
            prompt_tag: crate::job_notifications::PROMPT_TAG.into(),
            received_at: std::time::Instant::now(),
        }
    };

    // Local mock relay serving `[root, source_trigger]` for `/query` and recording kind-9 failure notices.
    let query_events = vec![root.clone(), source_trigger.clone()];
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    let notices_c = Arc::clone(&notices);
    let notice_app = Router::new()
        .route(
            "/query",
            post(move |Json(_filters): Json<Vec<serde_json::Value>>| {
                let evs = query_events.clone();
                async move { Json(evs) }
            }),
        )
        .route(
            "/events",
            post(move |Json(val): Json<serde_json::Value>| {
                let log = Arc::clone(&notices_c);
                async move {
                    if val.get("kind").and_then(|k| k.as_u64()) == Some(9) {
                        if let Some(content) = val.get("content").and_then(|c| c.as_str()) {
                            log.lock().unwrap().push(content.to_owned());
                        }
                    }
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        );
    let notice_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let notice_addr = notice_listener.local_addr().unwrap();
    let notice_server =
        tokio::spawn(async move { axum::serve(notice_listener, notice_app).await.unwrap() });

    // Turn 1: direct Ok(Cancelled) with partial "Needs you:" output.
    // Turn 2: max_tokens with downgrade mismatch + partial "Needs you:" output.
    // Turn 3: clean end_turn on preserved healthy agent.
    let script = r#"
turn=0
sess=0
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      sess=$((sess + 1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s-%s","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high","options":[{"value":"gemini-4-neon-high"}]}]}}\n' "$id" "$sess"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high"}]}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      turn=$((turn + 1))
      if [ "$turn" -eq 1 ]; then
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Needs you: cancelled partial"}}}}\n' "$sess"
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$id"
      elif [ "$turn" -eq 2 ]; then
        EFFECT_BARRIER
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Needs you: downgraded partial"},UPDATE_FIELDS}}}\n' "$sess"
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"max_tokens",TERMINAL_FIELDS}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Needs you: clean follow-up decision"},"_meta":{"modelVersion":"gemini-4-neon"}}}}\n' "$sess"
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      fi
      ;;
  esac
done
"#;
    let script = script
        .replace("UPDATE_FIELDS", update)
        .replace("TERMINAL_FIELDS", terminal);
    let effects = directory.path().join("effects");
    let args = if renew_guard {
        // Preserve the ACP pipe on fd 3 and divert libtest chatter to stderr.
        // Only the wrapped mock writes JSON-RPC to that descriptor.
        let mock = directory.path().join("agent.sh");
        let barrier = r#"
        echo effect >> "$TMPDIR/effects"
        exec 5<>"/dev/tcp/127.0.0.1/$1"
        read -r -t 10 reply <&5
        [[ $reply == continue && -f $SSL_CERT_FILE && $HTTPS_PROXY == http://127.0.0.1:* ]]
        exec 6<>"/dev/tcp/127.0.0.1/${HTTPS_PROXY##*:}"
        printf 'CONNECT daily-cloudcode-pa.googleapis.com:443 HTTP/1.1\r\n\r\n' >&6
        read -r -t 10 status <&6
        [[ $status == 'HTTP/1.1 200 '* ]]
        exec 6>&-
        "#;
        std::fs::write(
            &mock,
            format!(
                "set -e\nexec >&3\n{}",
                script.replace("EFFECT_BARRIER", barrier)
            ),
        )
        .unwrap();
        vec![
            "-c".into(),
            r#"export TMPDIR="$1" BUZZ_TEST_GUARD_RENEWAL_SCRIPT="$2"
               exec "$3" --exact sharing::tests::guard_renewal_after_tool_effect_does_not_replay_queue_turn --nocapture 3>&1 1>&2"#.into(),
            "guard-fixture".into(),
            directory.path().display().to_string(),
            mock.display().to_string(),
            std::env::current_exe().unwrap().display().to_string(),
        ]
    } else {
        vec!["-c".into(), script.replace("EFFECT_BARRIER", ":")]
    };
    let acp = crate::acp::AcpClient::spawn("bash", &args, &[], false)
        .await
        .expect("spawn ACP script");
    let mut agent = crate::pool::OwnedAgent {
        index: 0,
        acp,
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "real-accounting-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };

    let make_ctx = |progress: Arc<crate::progress::Reporter>| {
        let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
        ctx.agent_keys = client.keys.clone();
        ctx.agent_owner_pubkey = Some(peer.public_key());
        ctx.rest_client = crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{notice_addr}"),
            keys: client.keys.clone(),
            auth_tag_json: None,
        };
        ctx.channel_info = crate::pool::ChannelInfoResolver::new(
            std::collections::HashMap::from([(
                channel_id,
                crate::relay::ChannelInfo {
                    name: "team".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            ctx.rest_client.clone(),
        );
        ctx.sharing = Some(Arc::new(client.clone()));
        ctx.callback_scope = Some(callback_scope.clone());
        ctx.progress = Some(progress);
        ctx.dedup_mode = mode;
        Arc::new(ctx)
    };

    let job_cancel = format!("job-{}", "1".repeat(32));
    let job_downgrade = format!("job-{}", "2".repeat(32));
    let job_clean = format!("job-{}", "3".repeat(32));

    // ── Turn 1: Direct Ok(StopReason::Cancelled) ──
    let mut prog1 = crate::progress::tests::Fixture::new(Ok(true));
    prog1.channel = channel_id;
    prog1.root = root.id;
    let mut batch1 = wake_batch(&client, vec![completion_cancel.clone()]);
    batch1.scope = scope.clone();
    batch1.events.push(make_job_event(&job_cancel));
    let cancel_wake_key = client.wake_key(&completion_cancel).unwrap().0;
    let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent,
        Some(batch1),
        None,
        make_ctx(Arc::clone(&prog1.reporter)),
        tx1,
        None,
        "direct-cancel".into(),
        Default::default(),
    )
    .await;
    let res1 = rx1.recv().await.unwrap();
    assert!(matches!(
        res1.outcome,
        crate::pool::PromptOutcome::Cancelled
    ));
    assert!(res1.batch.is_none(), "direct cancel must not replay batch");
    assert!(!res1.agent.state.sessions.contains_key(&scope));
    assert!(
        !res1.agent.state.deliveries.get(&scope).is_some_and(|d| d
            .delivered_event_ids
            .contains(&completion_cancel.id.to_hex())),
        "direct cancel must not record delivery"
    );
    assert!(
        !callback_dir
            .path()
            .join(format!("{job_cancel}.acknowledged"))
            .exists(),
        "direct cancel must not acknowledge job_notifications"
    );
    assert_eq!(
        client
            .prior_wake(&cancel_wake_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(false),
        "direct cancel must drop WakeHold without acknowledging completion"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        prog1.posted(),
        vec![
            (
                buzz_sdk::progress::State::Working,
                "Started a turn.".to_string()
            ),
            (
                buzz_sdk::progress::State::Stopped,
                "Turn ended.".to_string()
            ),
        ],
        "direct cancel must not publish partial NeedsYou text"
    );
    agent = res1.agent;

    // ── Turn 2: ModelDowngrade on max_tokens + handle_prompt_result notice/no-replay ──
    let mut prog2 = crate::progress::tests::Fixture::new(Ok(true));
    prog2.channel = channel_id;
    prog2.root = root.id;
    let mut batch2 = wake_batch(&client, vec![completion_downgrade.clone()]);
    batch2.scope = scope.clone();
    batch2.events.push(make_job_event(&job_downgrade));
    let downgrade_wake_key = client.wake_key(&completion_downgrade).unwrap().0;
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
    let ctx2 = make_ctx(Arc::clone(&prog2.reporter));
    crate::pool::run_prompt_task(
        agent,
        Some(batch2),
        None,
        Arc::clone(&ctx2),
        tx2,
        None,
        "downgrade-max-tokens".into(),
        Default::default(),
    )
    .await;
    let res2 = rx2.recv().await.unwrap();
    assert!(matches!(
        res2.outcome,
        crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade { .. })
    ));
    assert!(
        !callback_dir
            .path()
            .join(format!("{job_downgrade}.acknowledged"))
            .exists(),
        "downgrade must not acknowledge job_notifications"
    );
    assert_eq!(
        client
            .prior_wake(&downgrade_wake_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(false),
        "downgrade must drop WakeHold without acknowledging completion"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        prog2.posted(),
        vec![
            (
                buzz_sdk::progress::State::Working,
                "Started a turn.".to_string()
            ),
            (
                buzz_sdk::progress::State::Stopped,
                "Turn ended.".to_string()
            ),
        ]
    );

    // Feed Turn 2 result into handle_prompt_result: exactly 1 failure notice, zero replay.
    let mut pool = crate::pool::AgentPool::from_slots(vec![None]);
    let task_id = pool.join_set.spawn(async {}).id();
    pool.task_map_mut().insert(
        task_id,
        crate::pool::TaskMeta {
            dispatched: std::time::Instant::now(),
            agent_index: 0,
            channel_id: Some(channel_id),
            scope: Some(scope.clone()),
            turn_id: "downgrade-max-tokens".into(),
            recoverable_batch: None,
            handoff_completion: Default::default(),
            control_tx: None,
            steer_tx: None,
            successful_steer_deliveries: std::collections::HashSet::new(),
            in_flight_lease: None,
        },
    );
    let mut queue = crate::queue::EventQueue::new(mode);
    let mut cfg = crate::error_outcome_emission_tests::test_config();
    cfg.exit_after_inactivity_secs = 900;
    let mut crash_history = vec![crate::SlotCircuit {
        crash_times: Vec::new(),
        open_until: None,
        respawn_in_flight: false,
    }];
    let (respawn_tx, _respawn_rx) = tokio::sync::mpsc::channel(8);
    let mut respawn_tasks = tokio::task::JoinSet::new();
    let action = crate::handle_prompt_result(
        &mut pool,
        &mut queue,
        &cfg,
        res2,
        &mut false,
        &std::collections::HashSet::new(),
        &mut crash_history,
        &respawn_tx,
        &mut respawn_tasks,
        None,
        Some(&ctx2.rest_client),
        &mut tokio::time::Instant::now(),
    );
    assert!(matches!(action, crate::LoopAction::Continue));
    assert_eq!(
        queue.pending_channels(),
        0,
        "no unintended replay after downgrade"
    );
    for _ in 0..100 {
        if !notices.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let sent = notices.lock().unwrap();
        assert_eq!(
            sent.len(),
            1,
            "expected exactly 1 failure notice, got: {sent:?}"
        );
        assert!(
            sent[0].contains("gemini-4-neon-high") && sent[0].contains("3.1-flash-lite-05-2026"),
            "notice must name requested and served models: {}",
            sent[0]
        );
    }

    assert!(
        !directory
            .path()
            .join("outbox")
            .join(format!("{}.json", completion_downgrade.id))
            .exists(),
        "the same wake must not also get an unknown-outcome notice"
    );

    // ── Turn 3: Next clean turn on the returned healthy agent succeeds & acknowledges everything ──
    let returned_agent = pool.agents_mut()[0]
        .take()
        .expect("healthy agent returned to pool");
    let mut prog3 = crate::progress::tests::Fixture::new(Ok(true));
    prog3.channel = channel_id;
    prog3.root = root.id;
    let mut batch3 = wake_batch(&client, vec![completion_clean.clone()]);
    batch3.scope = scope.clone();
    batch3.events.push(make_job_event(&job_clean));
    let clean_wake_key = client.wake_key(&completion_clean).unwrap().0;
    let (tx3, mut rx3) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        returned_agent,
        Some(batch3),
        None,
        make_ctx(Arc::clone(&prog3.reporter)),
        tx3,
        None,
        "clean-next-turn".into(),
        Default::default(),
    )
    .await;
    let mut res3 = rx3.recv().await.unwrap();
    assert!(matches!(
        res3.outcome,
        crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
    ));
    assert!(
        callback_dir
            .path()
            .join(format!("{job_clean}.acknowledged"))
            .exists(),
        "next clean turn must acknowledge job_notifications"
    );
    assert_eq!(
        client
            .prior_wake(&clean_wake_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(true),
        "next clean turn must acknowledge WakeHold"
    );
    assert!(
        res3.agent.state.deliveries.get(&scope).is_some_and(|d| d
            .delivered_event_ids
            .contains(&completion_clean.id.to_hex())),
        "next clean turn must record delivery"
    );
    for _ in 0..100 {
        if prog3.posted().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        prog3.posted(),
        vec![
            (
                buzz_sdk::progress::State::Working,
                "Started a turn.".to_string()
            ),
            (
                buzz_sdk::progress::State::NeedsYou,
                "clean follow-up decision".to_string()
            ),
        ]
    );
    if renew_guard {
        assert_eq!(std::fs::read_to_string(effects).unwrap(), "effect\n");
        assert_eq!(queue.pending_channels(), 0);
        assert_eq!(notices.lock().unwrap().len(), 1);
    }
    res3.agent.acp.shutdown().await;
    notice_server.abort();
    server.abort();
}

#[tokio::test]
async fn contradictory_switches_and_idle_rpc_error_downgrade_fail_closed_through_real_callers_with_zero_replay_and_next_clean_turn(
) {
    assert_switch_and_idle_failure(crate::config::DedupMode::Queue).await;
    assert_switch_and_idle_failure(crate::config::DedupMode::Drop).await;
}

async fn assert_switch_and_idle_failure(mode: crate::config::DedupMode) {
    use axum::{routing::post, Json, Router};

    let directory = tempfile::tempdir().unwrap();
    let (client, root, _unused, server) = completion_wake_on_root(60, directory.path()).await;
    let peer = Keys::generate();
    let channel_id = client.scope.channel;
    let scope = crate::scope::SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };

    let source_trigger = EventBuilder::new(Kind::Custom(9), "run job")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .sign_with_keys(&peer)
        .unwrap();

    let callback_dir = tempfile::tempdir().unwrap();
    let callback_scope = crate::job_notifications::CallbackScope::for_test(
        callback_dir.path().to_owned(),
        channel_id,
        root.id,
    );

    let make_job_event = |job_id: &str| {
        let ev = EventBuilder::new(Kind::Custom(9), format!("job {job_id} finished"))
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
                Tag::parse(["buzz-job-wake", job_id]).unwrap(),
                Tag::parse(["buzz-job-source", &source_trigger.id.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&client.keys)
            .unwrap();
        std::fs::write(
            callback_dir.path().join(format!("{job_id}.enqueued")),
            format!("{}\n", ev.id.to_hex()),
        )
        .unwrap();
        crate::queue::BatchEvent {
            edit: None,
            event: ev,
            prompt_tag: crate::job_notifications::PROMPT_TAG.into(),
            received_at: std::time::Instant::now(),
        }
    };

    let query_events = vec![root.clone(), source_trigger.clone()];
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    let notices_c = Arc::clone(&notices);
    let notice_app = Router::new()
        .route(
            "/query",
            post(move |Json(_filters): Json<Vec<serde_json::Value>>| {
                let evs = query_events.clone();
                async move { Json(evs) }
            }),
        )
        .route(
            "/events",
            post(move |Json(val): Json<serde_json::Value>| {
                let log = Arc::clone(&notices_c);
                async move {
                    if val.get("kind").and_then(|k| k.as_u64()) == Some(9) {
                        if let Some(content) = val.get("content").and_then(|c| c.as_str()) {
                            log.lock().unwrap().push(content.to_owned());
                        }
                    }
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        );
    let notice_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let notice_addr = notice_listener.local_addr().unwrap();
    let notice_server =
        tokio::spawn(async move { axum::serve(notice_listener, notice_app).await.unwrap() });

    let make_ctx = |progress: Option<Arc<crate::progress::Reporter>>, idle_ms: u64| {
        let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
        ctx.idle_timeout = Duration::from_millis(idle_ms);
        ctx.max_turn_duration = Duration::from_secs(5);
        ctx.agent_keys = client.keys.clone();
        ctx.agent_owner_pubkey = Some(peer.public_key());
        ctx.rest_client = crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{notice_addr}"),
            keys: client.keys.clone(),
            auth_tag_json: None,
        };
        ctx.channel_info = crate::pool::ChannelInfoResolver::new(
            std::collections::HashMap::from([(
                channel_id,
                crate::relay::ChannelInfo {
                    name: "team".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            ctx.rest_client.clone(),
        );
        ctx.sharing = Some(Arc::new(client.clone()));
        ctx.callback_scope = Some(callback_scope.clone());
        ctx.progress = progress;
        ctx.dedup_mode = mode;
        Arc::new(ctx)
    };

    let run_handle_result =
        |res: crate::pool::PromptResult, rest: &crate::relay::RestClient, turn_id: &str| {
            let mut pool = crate::pool::AgentPool::from_slots(vec![None]);
            let task_id = pool.join_set.spawn(async {}).id();
            pool.task_map_mut().insert(
                task_id,
                crate::pool::TaskMeta {
                    dispatched: std::time::Instant::now(),
                    agent_index: 0,
                    channel_id: Some(channel_id),
                    scope: Some(scope.clone()),
                    turn_id: turn_id.into(),
                    recoverable_batch: None,
                    handoff_completion: Default::default(),
                    control_tx: None,
                    steer_tx: None,
                    successful_steer_deliveries: std::collections::HashSet::new(),
                    in_flight_lease: None,
                },
            );
            let mut queue = crate::queue::EventQueue::new(mode);
            let mut cfg = crate::error_outcome_emission_tests::test_config();
            cfg.exit_after_inactivity_secs = 900;
            let mut crash_history = vec![crate::SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            }];
            let (respawn_tx, _respawn_rx) = tokio::sync::mpsc::channel(8);
            let mut respawn_tasks = tokio::task::JoinSet::new();
            let action = crate::handle_prompt_result(
                &mut pool,
                &mut queue,
                &cfg,
                res,
                &mut false,
                &std::collections::HashSet::new(),
                &mut crash_history,
                &respawn_tx,
                &mut respawn_tasks,
                None,
                Some(rest),
                &mut tokio::time::Instant::now(),
            );
            (action, queue, pool)
        };

    // ── 1. Contradictory Ok switch via session/set_config_option -> ModelDowngrade, ZERO session/prompt ──
    let wire_cfg = directory.path().join("wire-cfg.log");
    let script_cfg = format!(
        r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-cfg","configOptions":[{{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{{"value":"gemini-3.1-pro"}},{{"value":"gemini-4-neon-high"}}]}}]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"configId":"primary-model","category":"model","currentValue":"3.1-flash-lite-05-2026"}}]}}}}\n' "$id"
      ;;
  esac
done"#,
        wire_cfg.display()
    );
    let agent_cfg = crate::pool::OwnedAgent {
        index: 0,
        acp: crate::acp::AcpClient::spawn("bash", &["-c".to_string(), script_cfg], &[], false)
            .await
            .unwrap(),
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "switch-cfg-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let comp_cfg = peer_completion(&client, &root, &peer);
    let wake_cfg_key = client.wake_key(&comp_cfg).unwrap().0;
    let job_cfg = format!("job-{}", "a".repeat(32));
    let mut batch_cfg = wake_batch(&client, vec![comp_cfg]);
    batch_cfg.scope = scope.clone();
    batch_cfg.events.push(make_job_event(&job_cfg));
    let ctx_cfg = make_ctx(None, 5000);
    let (tx_cfg, mut rx_cfg) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent_cfg,
        Some(batch_cfg),
        None,
        Arc::clone(&ctx_cfg),
        tx_cfg,
        None,
        "switch-cfg".into(),
        Default::default(),
    )
    .await;
    let res_cfg = rx_cfg.recv().await.unwrap();
    assert_eq!(res_cfg.agent.acp.tracked_model_count(), 0, "setup failed");
    assert!(matches!(
        res_cfg.outcome,
        crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade {
            ref requested,
            ref served
        }) if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
    ));
    let wire_cfg_log = std::fs::read_to_string(&wire_cfg).unwrap();
    assert!(
        !wire_cfg_log.contains("\"session/prompt\""),
        "must NEVER prompt after contradictory set_config_option switch: {wire_cfg_log}"
    );
    assert!(!res_cfg.agent.state.sessions.contains_key(&scope));
    assert!(!callback_dir
        .path()
        .join(format!("{job_cfg}.acknowledged"))
        .exists());
    assert_eq!(
        client
            .prior_wake(&wake_cfg_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        None,
        "wake receipts must remain unchanged when session creation rejects downgrade"
    );
    let (act_cfg, q_cfg, mut pool_cfg) =
        run_handle_result(res_cfg, &ctx_cfg.rest_client, "switch-cfg");
    assert!(matches!(act_cfg, crate::LoopAction::Continue));
    assert_eq!(
        q_cfg.pending_channels(),
        0,
        "zero replay on switch downgrade"
    );
    for _ in 0..100 {
        if !notices.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(notices.lock().unwrap().len(), 1);
    pool_cfg.agents_mut()[0]
        .take()
        .unwrap()
        .acp
        .shutdown()
        .await;

    // ── 2. Contradictory Ok switch via session/set_model (both run_isolated_prompt & run_prompt_task) ──
    let wire_set = directory.path().join("wire-set-model.log");
    let script_set = format!(
        r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-set","models":{{"currentModelId":"gemini-3.1-pro","availableModels":[{{"modelId":"gemini-3.1-pro"}},{{"modelId":"gemini-4-neon-high"}}]}} }}}}\n' "$id"
      ;;
    *'"method":"session/set_model"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"models":{{"currentModelId":"3.1-flash-lite-05-2026"}}}}}}\n' "$id"
      ;;
  esac
done"#,
        wire_set.display()
    );
    let mut agent_iso = crate::pool::OwnedAgent {
        index: 0,
        acp: crate::acp::AcpClient::spawn("bash", &["-c".to_string(), script_set], &[], false)
            .await
            .unwrap(),
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "switch-set-model-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let mut active_iso = None;
    let iso_err = crate::pool::run_isolated_prompt(
        &mut agent_iso,
        &ctx_cfg,
        "isolated prompt",
        Duration::from_secs(5),
        &mut active_iso,
    )
    .await
    .expect_err("run_isolated_prompt must fail closed on contradictory set_model switch");
    assert!(matches!(
        iso_err,
        crate::acp::AcpError::ModelDowngrade {
            ref requested,
            ref served
        } if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
    ));
    assert!(active_iso.is_none());
    let wire_set_log = std::fs::read_to_string(&wire_set).unwrap();
    assert!(
        !wire_set_log.contains("\"session/prompt\""),
        "must NEVER prompt after contradictory set_model switch: {wire_set_log}"
    );
    agent_iso.acp.shutdown().await;

    // ── 3. Ordinary rejected/unsupported switch preserves fallback-to-default behavior ──
    let script_rej = r#"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s-rej","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"},{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"unsupported option value"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"modelVersion":"gemini-3.1-pro"}}}\n' "$id"
      ;;
  esac
done"#;
    let agent_rej = crate::pool::OwnedAgent {
        index: 0,
        acp: crate::acp::AcpClient::spawn(
            "bash",
            &["-c".to_string(), script_rej.to_string()],
            &[],
            false,
        )
        .await
        .unwrap(),
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "ordinary-reject-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let comp_rej = peer_completion(&client, &root, &peer);
    let mut batch_rej = wake_batch(&client, vec![comp_rej]);
    batch_rej.scope = scope.clone();
    let (tx_rej, mut rx_rej) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent_rej,
        Some(batch_rej),
        None,
        make_ctx(None, 5000),
        tx_rej,
        None,
        "ordinary-reject".into(),
        Default::default(),
    )
    .await;
    let mut res_rej = rx_rej.recv().await.unwrap();
    assert!(matches!(
        res_rej.outcome,
        crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
    ));
    res_rej.agent.acp.shutdown().await;

    // ── 4. Idle-timeout drain generic JSON-RPC error after observed downgrade + next clean turn ──
    let script_idle = r#"
turn=0
sess=0
prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      sess=$((sess + 1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s-idle-%s","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high","options":[{"value":"gemini-4-neon-high"}]}]}}\n' "$id" "$sess"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high"}]}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      turn=$((turn + 1))
      prompt_id="$id"
      if [ "$turn" -eq 1 ]; then
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-idle-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Needs you: idle rpc downgraded"},"_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}}\n' "$sess"
      else
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-idle-%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Needs you: clean post-idle decision"},"_meta":{"modelVersion":"gemini-4-neon"}}}}\n' "$sess"
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      fi
      ;;
    *'"method":"session/cancel"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"Internal error"}}\n' "$prompt_id"
      ;;
  esac
done"#;
    let agent_idle = crate::pool::OwnedAgent {
        index: 0,
        acp: crate::acp::AcpClient::spawn(
            "bash",
            &["-c".to_string(), script_idle.to_string()],
            &[],
            false,
        )
        .await
        .unwrap(),
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "idle-rpc-err-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let mut prog_idle = crate::progress::tests::Fixture::new(Ok(true));
    prog_idle.channel = channel_id;
    prog_idle.root = root.id;
    let comp_idle = peer_completion(&client, &root, &peer);
    let wake_idle_key = client.wake_key(&comp_idle).unwrap().0;
    let job_idle = format!("job-{}", "b".repeat(32));
    let idle_notice = directory
        .path()
        .join("outbox")
        .join(format!("{}.json", comp_idle.id));
    let mut batch_idle = wake_batch(&client, vec![comp_idle]);
    batch_idle.scope = scope.clone();
    batch_idle.events.push(make_job_event(&job_idle));
    let ctx_idle = make_ctx(Some(Arc::clone(&prog_idle.reporter)), 80);
    let (tx_idle, mut rx_idle) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent_idle,
        Some(batch_idle),
        None,
        Arc::clone(&ctx_idle),
        tx_idle,
        None,
        "idle-rpc-err".into(),
        Default::default(),
    )
    .await;
    let res_idle = rx_idle.recv().await.unwrap();
    assert!(matches!(
        res_idle.outcome,
        crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade {
            ref requested,
            ref served
        }) if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
    ));
    assert!(!res_idle.agent.state.sessions.contains_key(&scope));
    assert_eq!(res_idle.agent.acp.tracked_model_count(), 0);
    assert!(!callback_dir
        .path()
        .join(format!("{job_idle}.acknowledged"))
        .exists());
    assert_eq!(
        client
            .prior_wake(&wake_idle_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(false)
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        prog_idle.posted(),
        vec![
            (
                buzz_sdk::progress::State::Working,
                "Started a turn.".to_string()
            ),
            (
                buzz_sdk::progress::State::Stopped,
                "Turn ended.".to_string()
            ),
        ]
    );
    let (act_idle, q_idle, mut pool_idle) =
        run_handle_result(res_idle, &ctx_idle.rest_client, "idle-rpc-err");
    assert!(matches!(act_idle, crate::LoopAction::Continue));
    assert_eq!(
        q_idle.pending_channels(),
        0,
        "zero replay on idle rpc downgrade"
    );
    for _ in 0..100 {
        if notices.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        notices.lock().unwrap().len(),
        2,
        "expected exactly 1 new notice (total 2)"
    );

    assert!(
        !idle_notice.exists(),
        "idle drain must not also post an unknown-outcome notice"
    );

    // Next clean turn on returned agent succeeds and acknowledges both WakeHold & job_notifications.
    let returned = pool_idle.agents_mut()[0].take().unwrap();
    let mut prog_next = crate::progress::tests::Fixture::new(Ok(true));
    prog_next.channel = channel_id;
    prog_next.root = root.id;
    let comp_next = peer_completion(&client, &root, &peer);
    let wake_next_key = client.wake_key(&comp_next).unwrap().0;
    let job_next = format!("job-{}", "c".repeat(32));
    let mut batch_next = wake_batch(&client, vec![comp_next.clone()]);
    batch_next.scope = scope.clone();
    batch_next.events.push(make_job_event(&job_next));
    let (tx_next, mut rx_next) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        returned,
        Some(batch_next),
        None,
        make_ctx(Some(Arc::clone(&prog_next.reporter)), 5000),
        tx_next,
        None,
        "clean-after-idle-rpc".into(),
        Default::default(),
    )
    .await;
    let mut res_next = rx_next.recv().await.unwrap();
    assert!(matches!(
        res_next.outcome,
        crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
    ));
    assert!(callback_dir
        .path()
        .join(format!("{job_next}.acknowledged"))
        .exists());
    assert_eq!(
        client
            .prior_wake(&wake_next_key, Timestamp::now().as_secs())
            .await
            .unwrap()
            .acknowledged,
        Some(true)
    );
    assert!(res_next
        .agent
        .state
        .deliveries
        .get(&scope)
        .is_some_and(|d| d.delivered_event_ids.contains(&comp_next.id.to_hex())));
    for _ in 0..100 {
        if prog_next.posted().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        prog_next.posted(),
        vec![
            (
                buzz_sdk::progress::State::Working,
                "Started a turn.".to_string()
            ),
            (
                buzz_sdk::progress::State::NeedsYou,
                "clean post-idle decision".to_string()
            ),
        ]
    );
    res_next.agent.acp.shutdown().await;
    notice_server.abort();
    server.abort();
}

#[tokio::test]
async fn busy_desktop_switch_downgrade_emits_sent_then_single_failure_for_both_switch_apis_with_no_prompt_replay_or_stale_ack(
) {
    use axum::{routing::post, Json, Router};

    let directory = tempfile::tempdir().unwrap();
    let (client, root, _unused, server) = completion_wake_on_root(60, directory.path()).await;
    let peer = Keys::generate();
    let channel_id = client.scope.channel;
    let scope = crate::scope::SessionScope::Thread {
        channel_id,
        root_event_id: root.id.to_hex(),
    };

    let source_trigger = EventBuilder::new(Kind::Custom(9), "run job")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .sign_with_keys(&peer)
        .unwrap();

    let callback_dir = tempfile::tempdir().unwrap();
    let callback_scope = crate::job_notifications::CallbackScope::for_test(
        callback_dir.path().to_owned(),
        channel_id,
        root.id,
    );

    let make_job_event = |job_id: &str| {
        let ev = EventBuilder::new(Kind::Custom(9), format!("job {job_id} finished"))
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
                Tag::parse(["buzz-job-wake", job_id]).unwrap(),
                Tag::parse(["buzz-job-source", &source_trigger.id.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&client.keys)
            .unwrap();
        std::fs::write(
            callback_dir.path().join(format!("{job_id}.enqueued")),
            format!("{}\n", ev.id.to_hex()),
        )
        .unwrap();
        crate::queue::BatchEvent {
            edit: None,
            event: ev,
            prompt_tag: crate::job_notifications::PROMPT_TAG.into(),
            received_at: std::time::Instant::now(),
        }
    };

    let query_events = vec![root.clone(), source_trigger.clone()];
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    let notices_c = Arc::clone(&notices);
    let notice_app = Router::new()
        .route(
            "/query",
            post(move |Json(_filters): Json<Vec<serde_json::Value>>| {
                let evs = query_events.clone();
                async move { Json(evs) }
            }),
        )
        .route(
            "/events",
            post(move |Json(val): Json<serde_json::Value>| {
                let log = Arc::clone(&notices_c);
                async move {
                    if val.get("kind").and_then(|k| k.as_u64()) == Some(9) {
                        if let Some(content) = val.get("content").and_then(|c| c.as_str()) {
                            log.lock().unwrap().push(content.to_owned());
                        }
                    }
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        );
    let notice_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let notice_addr = notice_listener.local_addr().unwrap();
    let notice_server =
        tokio::spawn(async move { axum::serve(notice_listener, notice_app).await.unwrap() });

    let make_ctx = || {
        let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
        ctx.idle_timeout = Duration::from_secs(5);
        ctx.max_turn_duration = Duration::from_secs(10);
        ctx.agent_keys = client.keys.clone();
        ctx.agent_owner_pubkey = Some(peer.public_key());
        ctx.rest_client = crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{notice_addr}"),
            keys: client.keys.clone(),
            auth_tag_json: None,
        };
        ctx.channel_info = crate::pool::ChannelInfoResolver::new(
            std::collections::HashMap::from([(
                channel_id,
                crate::relay::ChannelInfo {
                    name: "team".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            ctx.rest_client.clone(),
        );
        ctx.sharing = Some(Arc::new(client.clone()));
        ctx.callback_scope = Some(callback_scope.clone());
        ctx.dedup_mode = crate::config::DedupMode::Queue;
        Arc::new(ctx)
    };

    let control_results = |obs: &crate::observer::ObserverHandle| -> Vec<serde_json::Value> {
        obs.snapshot()
            .into_iter()
            .filter(|ev| ev.kind == "control_result")
            .map(|ev| ev.payload.clone())
            .collect()
    };

    for (idx, api) in ["config_option", "set_model"].into_iter().enumerate() {
        let wire = directory.path().join(format!("busy-wire-{api}.log"));
        let script = if api == "config_option" {
            format!(
                r#"sess=0
sw=0
pr=0
prompt_id=""
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      sess=$((sess + 1))
      if [ "$sess" -eq 4 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-cfg-%s","configOptions":[{{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{{"value":"gemini-3.1-pro"}}]}}]}}}}\n' "$id" "$sess"
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-cfg-%s","configOptions":[{{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{{"value":"gemini-3.1-pro"}},{{"value":"gemini-4-neon-high"}},{{"value":"gemini-4-neon-max"}}]}}]}}}}\n' "$id" "$sess"
      fi
      ;;
    *'"method":"session/set_config_option"'*)
      sw=$((sw + 1))
      if [ "$sw" -eq 1 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"configId":"primary-model","category":"model","currentValue":"3.1-flash-lite-05-2026"}}]}}}}\n' "$id"
      elif [ "$sw" -eq 2 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32602,"message":"temporarily rejected"}}}}\n' "$id"
      elif [ "$sw" -eq 3 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high"}}]}}}}\n' "$id"
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-max"}}]}}}}\n' "$id"
      fi
      ;;
    *'"method":"session/prompt"'*)
      pr=$((pr + 1))
      prompt_id="$id"
      if [ "$pr" -eq 2 ] || [ "$pr" -eq 3 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","_meta":{{"modelVersion":"gemini-3.1-pro"}}}}}}\n' "$id"
      elif [ "$pr" -eq 4 ] || [ "$pr" -eq 6 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","_meta":{{"modelVersion":"gemini-4-neon"}}}}}}\n' "$id"
      fi
      ;;
    *'"method":"session/cancel"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$prompt_id"
      ;;
  esac
done"#,
                wire.display()
            )
        } else {
            format!(
                r#"sess=0
sw=0
pr=0
prompt_id=""
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      sess=$((sess + 1))
      if [ "$sess" -eq 4 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-set-%s","models":{{"currentModelId":"gemini-3.1-pro","availableModels":[{{"modelId":"gemini-3.1-pro"}}]}} }}}}\n' "$id" "$sess"
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-set-%s","models":{{"currentModelId":"gemini-3.1-pro","availableModels":[{{"modelId":"gemini-3.1-pro"}},{{"modelId":"gemini-4-neon-high"}},{{"modelId":"gemini-4-neon-max"}}]}} }}}}\n' "$id" "$sess"
      fi
      ;;
    *'"method":"session/set_model"'*)
      sw=$((sw + 1))
      if [ "$sw" -eq 1 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"models":{{"currentModelId":"3.1-flash-lite-05-2026"}}}}}}\n' "$id"
      elif [ "$sw" -eq 2 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32602,"message":"temporarily rejected"}}}}\n' "$id"
      elif [ "$sw" -eq 3 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"models":{{"currentModelId":"gemini-4-neon-high"}}}}}}\n' "$id"
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"models":{{"currentModelId":"gemini-4-neon-max"}}}}}}\n' "$id"
      fi
      ;;
    *'"method":"session/prompt"'*)
      pr=$((pr + 1))
      prompt_id="$id"
      if [ "$pr" -eq 2 ] || [ "$pr" -eq 3 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","_meta":{{"modelVersion":"gemini-3.1-pro"}}}}}}\n' "$id"
      elif [ "$pr" -eq 4 ] || [ "$pr" -eq 6 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","_meta":{{"modelVersion":"gemini-4-neon"}}}}}}\n' "$id"
      fi
      ;;
    *'"method":"session/cancel"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$prompt_id"
      ;;
  esac
done"#,
                wire.display()
            )
        };

        let obs = crate::observer::ObserverHandle::in_process();
        let mut acp = crate::acp::AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
            .await
            .unwrap();
        acp.set_observer(Some(obs.clone()), 0);
        let agent = crate::pool::OwnedAgent {
            index: 0,
            acp,
            state: crate::pool::SessionState::default(),
            model_capabilities: None,
            desired_model: None,
            model_overridden: false,
            desired_model_request_id: None,
            desired_model_pending_ack: false,
            startup_effort: None,
            agent_name: format!("busy-switch-{api}"),
            goose_system_prompt_supported: None,
            protocol_version: 2,
        };

        let ctx = make_ctx();
        let comp_busy = peer_completion(&client, &root, &peer);
        let mut batch1 = wake_batch(&client, vec![comp_busy]);
        batch1.scope = scope.clone();

        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = tokio::sync::oneshot::channel();
        let t1 = tokio::spawn(crate::pool::run_prompt_task(
            agent,
            Some(batch1),
            None,
            Arc::clone(&ctx),
            tx1,
            Some(ctrl_rx),
            format!("busy-t1-{api}"),
            Default::default(),
        ));

        // Wait for Turn 1 session/prompt to hit ACP stdin.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if std::fs::read_to_string(&wire)
                    .unwrap_or_default()
                    .contains("\"session/prompt\"")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("turn 1 prompt reaches ACP");

        // Fire REAL Desktop busy switch via handle_switch_model_control.
        let mut ctrl_pool = crate::pool::AgentPool::from_slots(vec![None]);
        let task_id = ctrl_pool.join_set.spawn(async {}).id();
        ctrl_pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: format!("busy-t1-{api}"),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(ctrl_tx),
                steer_tx: None,
                successful_steer_deliveries: std::collections::HashSet::new(),
                in_flight_lease: None,
            },
        );
        let req_id = format!("req-busy-downgrade-{api}");
        crate::handle_switch_model_control(
            &serde_json::json!({
                "type": "switch_model",
                "channelId": channel_id.to_string(),
                "modelId": "gemini-4-neon-high",
                "requestId": req_id,
            }),
            &mut ctrl_pool,
            Some(&obs),
            None,
        );
        t1.await.unwrap();
        let res1 = rx1.recv().await.unwrap();
        assert!(matches!(
            res1.outcome,
            crate::pool::PromptOutcome::Cancelled
        ));
        assert!(res1.agent.desired_model_pending_ack);
        assert_eq!(
            res1.agent.desired_model_request_id.as_deref(),
            Some(req_id.as_str())
        );

        // Turn 2: requeued batch attempts deferred switch -> contradictory Ok -> ModelDowngrade + correlated failure.
        let comp_sw = peer_completion(&client, &root, &peer);
        let wake_sw_key = client.wake_key(&comp_sw).unwrap().0;
        let job_sw = format!("job-{}{}", idx, "d".repeat(31));
        let mut batch2 = wake_batch(&client, vec![comp_sw]);
        batch2.scope = scope.clone();
        batch2.events.push(make_job_event(&job_sw));
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        crate::pool::run_prompt_task(
            res1.agent,
            Some(batch2),
            None,
            Arc::clone(&ctx),
            tx2,
            None,
            format!("busy-t2-{api}"),
            Default::default(),
        )
        .await;
        let res2 = rx2.recv().await.unwrap();
        assert!(
            matches!(
                res2.outcome,
                crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade {
                    ref requested,
                    ref served
                }) if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
            ),
            "{api}: expected ModelDowngrade"
        );
        assert!(
            !res2.agent.desired_model_pending_ack,
            "{api}: pending_ack must be consumed"
        );
        assert_eq!(
            res2.agent.desired_model_request_id, None,
            "{api}: desired_model_request_id must be consumed on downgrade"
        );
        let wire_after_t2 = std::fs::read_to_string(&wire).unwrap();
        assert_eq!(
            wire_after_t2.matches("\"session/prompt\"").count(),
            1,
            "{api}: must NOT prompt on Turn 2 after contradictory switch: {wire_after_t2}"
        );
        assert!(!res2.agent.state.sessions.contains_key(&scope));
        assert!(!callback_dir
            .path()
            .join(format!("{job_sw}.acknowledged"))
            .exists());
        assert_eq!(
            client
                .prior_wake(&wake_sw_key, Timestamp::now().as_secs())
                .await
                .unwrap()
                .acknowledged,
            None,
            "{api}: wake receipts unchanged when switch downgrade aborts session creation"
        );

        let frames_after_t2 = control_results(&obs);
        assert_eq!(
            frames_after_t2.len(),
            2,
            "{api}: expected exactly [sent, failure], got {frames_after_t2:?}"
        );
        assert_eq!(frames_after_t2[0]["status"], "sent");
        assert_eq!(frames_after_t2[0]["requestId"], req_id);
        assert_eq!(frames_after_t2[1]["status"], "failure");
        assert_eq!(frames_after_t2[1]["modelId"], "gemini-4-neon-high");
        assert_eq!(frames_after_t2[1]["requestId"], req_id);

        // Route res2 through handle_prompt_result: zero replay, exact 1 new notice.
        let notices_before = notices.lock().unwrap().len();
        let mut hpool = crate::pool::AgentPool::from_slots(vec![None]);
        let htid = hpool.join_set.spawn(async {}).id();
        hpool.task_map_mut().insert(
            htid,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: format!("busy-t2-{api}"),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: std::collections::HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
        let mut cfg = crate::error_outcome_emission_tests::test_config();
        cfg.exit_after_inactivity_secs = 900;
        let mut crash_history = vec![crate::SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (rtx, _rrx) = tokio::sync::mpsc::channel(8);
        let mut rtasks = tokio::task::JoinSet::new();
        let action = crate::handle_prompt_result(
            &mut hpool,
            &mut queue,
            &cfg,
            res2,
            &mut false,
            &std::collections::HashSet::new(),
            &mut crash_history,
            &rtx,
            &mut rtasks,
            None,
            Some(&ctx.rest_client),
            &mut tokio::time::Instant::now(),
        );
        assert!(matches!(action, crate::LoopAction::Continue));
        assert_eq!(queue.pending_channels(), 0, "{api}: zero replay");
        for _ in 0..100 {
            if notices.lock().unwrap().len() > notices_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            notices.lock().unwrap().len(),
            notices_before + 1,
            "{api}: expected exactly 1 kind-9 notice"
        );

        // Turn 3: subsequent ordinary `-32602` rejection on the returned pooled
        // agent preserves fallback completion and emits `failure` with null
        // requestId (NEVER duplicating `req_id`).
        let returned = hpool.agents_mut()[0].take().unwrap();
        assert_eq!(returned.desired_model_request_id, None);
        let comp_rej = peer_completion(&client, &root, &peer);
        let wake_rej_key = client.wake_key(&comp_rej).unwrap().0;
        let job_rej = format!("job-{}{}", idx, "e".repeat(31));
        let mut batch3 = wake_batch(&client, vec![comp_rej]);
        batch3.scope = scope.clone();
        batch3.events.push(make_job_event(&job_rej));
        let (tx3, mut rx3) = tokio::sync::mpsc::unbounded_channel();
        crate::pool::run_prompt_task(
            returned,
            Some(batch3),
            None,
            Arc::clone(&ctx),
            tx3,
            None,
            format!("busy-t3-rej-{api}"),
            Default::default(),
        )
        .await;
        let mut res3 = rx3.recv().await.unwrap();
        assert!(matches!(
            res3.outcome,
            crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
        ));
        assert!(callback_dir
            .path()
            .join(format!("{job_rej}.acknowledged"))
            .exists());
        assert_eq!(
            client
                .prior_wake(&wake_rej_key, Timestamp::now().as_secs())
                .await
                .unwrap()
                .acknowledged,
            Some(true)
        );
        let frames_after_t3 = control_results(&obs);
        assert_eq!(frames_after_t3.len(), 3, "{api}: t3 rejection adds 1 frame");
        assert_eq!(frames_after_t3[2]["status"], "failure");
        assert_eq!(frames_after_t3[2]["modelId"], "gemini-4-neon-high");
        assert!(
            frames_after_t3[2]["requestId"].is_null(),
            "{api}: subsequent ordinary rejection must not reuse completed requestId: {:?}",
            frames_after_t3[2]
        );

        // Turn 4: subsequent unsupported-model session on the same pooled agent
        // preserves fallback completion and emits `unsupported_model` with null
        // requestId (NEVER duplicating `req_id`).
        res3.agent.state.invalidate_scope(&scope);
        let comp_unsup = peer_completion(&client, &root, &peer);
        let wake_unsup_key = client.wake_key(&comp_unsup).unwrap().0;
        let job_unsup = format!("job-{}{}", idx, "f".repeat(31));
        let mut batch4 = wake_batch(&client, vec![comp_unsup]);
        batch4.scope = scope.clone();
        batch4.events.push(make_job_event(&job_unsup));
        let (tx4, mut rx4) = tokio::sync::mpsc::unbounded_channel();
        crate::pool::run_prompt_task(
            res3.agent,
            Some(batch4),
            None,
            Arc::clone(&ctx),
            tx4,
            None,
            format!("busy-t4-unsup-{api}"),
            Default::default(),
        )
        .await;
        let mut res4 = rx4.recv().await.unwrap();
        assert!(matches!(
            res4.outcome,
            crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
        ));
        assert!(callback_dir
            .path()
            .join(format!("{job_unsup}.acknowledged"))
            .exists());
        assert_eq!(
            client
                .prior_wake(&wake_unsup_key, Timestamp::now().as_secs())
                .await
                .unwrap()
                .acknowledged,
            Some(true)
        );
        let frames_after_t4 = control_results(&obs);
        assert_eq!(
            frames_after_t4.len(),
            4,
            "{api}: t4 unsupported adds 1 frame"
        );
        assert_eq!(frames_after_t4[3]["status"], "unsupported_model");
        assert_eq!(frames_after_t4[3]["modelId"], "gemini-4-neon-high");
        assert!(
            frames_after_t4[3]["requestId"].is_null(),
            "{api}: subsequent unsupported switch must not reuse completed requestId: {:?}",
            frames_after_t4[3]
        );

        // Turn 5: clean matching switch success on the same pooled agent
        // completes cleanly and emits NO stale `switched` frame.
        res4.agent.state.invalidate_scope(&scope);
        let comp_ok = peer_completion(&client, &root, &peer);
        let wake_ok_key = client.wake_key(&comp_ok).unwrap().0;
        let job_ok = format!("job-{}{}", idx, "a".repeat(31));
        let mut batch5 = wake_batch(&client, vec![comp_ok]);
        batch5.scope = scope.clone();
        batch5.events.push(make_job_event(&job_ok));
        let (tx5, mut rx5) = tokio::sync::mpsc::unbounded_channel();
        crate::pool::run_prompt_task(
            res4.agent,
            Some(batch5),
            None,
            Arc::clone(&ctx),
            tx5,
            None,
            format!("busy-t5-ok-{api}"),
            Default::default(),
        )
        .await;
        let res5 = rx5.recv().await.unwrap();
        assert!(matches!(
            res5.outcome,
            crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
        ));
        assert!(callback_dir
            .path()
            .join(format!("{job_ok}.acknowledged"))
            .exists());
        assert_eq!(
            client
                .prior_wake(&wake_ok_key, Timestamp::now().as_secs())
                .await
                .unwrap()
                .acknowledged,
            Some(true)
        );
        let frames_after_t5 = control_results(&obs);
        assert_eq!(
            frames_after_t5, frames_after_t4,
            "{api}: clean switch without pending_ack must emit no stale switched frame"
        );

        // Turn 6 + Turn 7: a NEW busy switch request with a distinct requestId
        // on the same pooled agent correlates cleanly (`sent` -> `switched`)
        // and consumes its own correlator.
        let comp_t6 = peer_completion(&client, &root, &peer);
        let mut batch6 = wake_batch(&client, vec![comp_t6]);
        batch6.scope = scope.clone();
        let (tx6, mut rx6) = tokio::sync::mpsc::unbounded_channel();
        let (ctrl_tx2, ctrl_rx2) = tokio::sync::oneshot::channel();
        let t6 = tokio::spawn(crate::pool::run_prompt_task(
            res5.agent,
            Some(batch6),
            None,
            Arc::clone(&ctx),
            tx6,
            Some(ctrl_rx2),
            format!("busy-t6-{api}"),
            Default::default(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if std::fs::read_to_string(&wire)
                    .unwrap_or_default()
                    .matches("\"session/prompt\"")
                    .count()
                    >= 5
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("turn 6 prompt reaches ACP");

        let mut ctrl_pool2 = crate::pool::AgentPool::from_slots(vec![None]);
        let task_id2 = ctrl_pool2.join_set.spawn(async {}).id();
        ctrl_pool2.task_map_mut().insert(
            task_id2,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: format!("busy-t6-{api}"),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(ctrl_tx2),
                steer_tx: None,
                successful_steer_deliveries: std::collections::HashSet::new(),
                in_flight_lease: None,
            },
        );
        let req_id_2 = format!("req-busy-followup-{api}");
        crate::handle_switch_model_control(
            &serde_json::json!({
                "type": "switch_model",
                "channelId": channel_id.to_string(),
                "modelId": "gemini-4-neon-max",
                "requestId": req_id_2,
            }),
            &mut ctrl_pool2,
            Some(&obs),
            None,
        );
        t6.await.unwrap();
        let res6 = rx6.recv().await.unwrap();
        assert!(matches!(
            res6.outcome,
            crate::pool::PromptOutcome::Cancelled
        ));
        assert!(res6.agent.desired_model_pending_ack);
        assert_eq!(
            res6.agent.desired_model_request_id.as_deref(),
            Some(req_id_2.as_str())
        );

        let comp_t7 = peer_completion(&client, &root, &peer);
        let wake_t7_key = client.wake_key(&comp_t7).unwrap().0;
        let job_t7 = format!("job-{}{}", idx, "b".repeat(31));
        let mut batch7 = wake_batch(&client, vec![comp_t7]);
        batch7.scope = scope.clone();
        batch7.events.push(make_job_event(&job_t7));
        let (tx7, mut rx7) = tokio::sync::mpsc::unbounded_channel();
        crate::pool::run_prompt_task(
            res6.agent,
            Some(batch7),
            None,
            Arc::clone(&ctx),
            tx7,
            None,
            format!("busy-t7-{api}"),
            Default::default(),
        )
        .await;
        let mut res7 = rx7.recv().await.unwrap();
        assert!(matches!(
            res7.outcome,
            crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
        ));
        assert!(!res7.agent.desired_model_pending_ack);
        assert_eq!(res7.agent.desired_model_request_id, None);
        assert!(callback_dir
            .path()
            .join(format!("{job_t7}.acknowledged"))
            .exists());
        assert_eq!(
            client
                .prior_wake(&wake_t7_key, Timestamp::now().as_secs())
                .await
                .unwrap()
                .acknowledged,
            Some(true)
        );

        let all_frames = control_results(&obs);
        let orig_frames: Vec<&serde_json::Value> = all_frames
            .iter()
            .filter(|f| f["requestId"] == req_id)
            .collect();
        assert_eq!(
            orig_frames.len(),
            2,
            "{api}: original requestId must have strictly [sent, failure], got {orig_frames:?}"
        );
        assert_eq!(orig_frames[0]["status"], "sent");
        assert_eq!(orig_frames[1]["status"], "failure");

        let followup_frames: Vec<&serde_json::Value> = all_frames
            .iter()
            .filter(|f| f["requestId"] == req_id_2)
            .collect();
        assert_eq!(
            followup_frames.len(),
            2,
            "{api}: distinct follow-up requestId must correlate [sent, switched], got {followup_frames:?}"
        );
        assert_eq!(followup_frames[0]["status"], "sent");
        assert_eq!(followup_frames[1]["status"], "switched");
        assert_eq!(followup_frames[1]["modelId"], "gemini-4-neon-max");
        res7.agent.acp.shutdown().await;
    }

    // Absent-observer control: pending downgrade MUST consume BOTH pending_ack
    // and desired_model_request_id before lazy observer emission so attaching
    // an observer on a subsequent rejection never leaks the completed ID.
    let script_no_obs = r#"sw=0
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s-noobs","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"},{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      sw=$((sw + 1))
      if [ "$sw" -eq 1 ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"3.1-flash-lite-05-2026"}]}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"rejected later"}}\n' "$id"
      fi
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"modelVersion":"gemini-3.1-pro"}}}\n' "$id"
      ;;
  esac
done"#;
    let acp_no_obs = crate::acp::AcpClient::spawn(
        "bash",
        &["-c".to_string(), script_no_obs.to_string()],
        &[],
        false,
    )
    .await
    .unwrap();
    let agent_no_obs = crate::pool::OwnedAgent {
        index: 0,
        acp: acp_no_obs,
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: true,
        desired_model_request_id: Some("req-absent-observer".into()),
        desired_model_pending_ack: true,
        startup_effort: None,
        agent_name: "absent-obs-switch".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let comp_no_obs1 = peer_completion(&client, &root, &peer);
    let mut batch_no_obs1 = wake_batch(&client, vec![comp_no_obs1]);
    batch_no_obs1.scope = scope.clone();
    let (tx_no1, mut rx_no1) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent_no_obs,
        Some(batch_no_obs1),
        None,
        make_ctx(),
        tx_no1,
        None,
        "noobs-t1".into(),
        Default::default(),
    )
    .await;
    let mut res_no1 = rx_no1.recv().await.unwrap();
    assert!(matches!(
        res_no1.outcome,
        crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade { .. })
    ));
    assert!(!res_no1.agent.desired_model_pending_ack);
    assert_eq!(
        res_no1.agent.desired_model_request_id, None,
        "correlator must be consumed even when observer is absent"
    );
    let obs_late = crate::observer::ObserverHandle::in_process();
    res_no1.agent.acp.set_observer(Some(obs_late.clone()), 0);
    let comp_no_obs2 = peer_completion(&client, &root, &peer);
    let mut batch_no_obs2 = wake_batch(&client, vec![comp_no_obs2]);
    batch_no_obs2.scope = scope.clone();
    let (tx_no2, mut rx_no2) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        res_no1.agent,
        Some(batch_no_obs2),
        None,
        make_ctx(),
        tx_no2,
        None,
        "noobs-t2".into(),
        Default::default(),
    )
    .await;
    let mut res_no2 = rx_no2.recv().await.unwrap();
    assert!(matches!(
        res_no2.outcome,
        crate::pool::PromptOutcome::Ok(crate::acp::StopReason::EndTurn)
    ));
    let late_frames = control_results(&obs_late);
    assert_eq!(late_frames.len(), 1);
    assert_eq!(late_frames[0]["status"], "failure");
    assert!(
        late_frames[0]["requestId"].is_null(),
        "late observer must never receive stale requestId after absent-observer downgrade: {late_frames:?}"
    );
    res_no2.agent.acp.shutdown().await;

    // Non-pending control (`desired_model_pending_ack == false`) on contradictory switch emits ZERO control_result frames.
    let obs_np = crate::observer::ObserverHandle::in_process();
    let script_np = r#"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s-np","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"},{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"3.1-flash-lite-05-2026"}]}}\n' "$id"
      ;;
  esac
done"#;
    let mut acp_np = crate::acp::AcpClient::spawn(
        "bash",
        &["-c".to_string(), script_np.to_string()],
        &[],
        false,
    )
    .await
    .unwrap();
    acp_np.set_observer(Some(obs_np.clone()), 0);
    let agent_np = crate::pool::OwnedAgent {
        index: 0,
        acp: acp_np,
        state: crate::pool::SessionState::default(),
        model_capabilities: None,
        desired_model: Some("gemini-4-neon-high".into()),
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "nonpending-switch".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    let comp_np = peer_completion(&client, &root, &peer);
    let mut batch_np = wake_batch(&client, vec![comp_np]);
    batch_np.scope = scope.clone();
    let (tx_np, mut rx_np) = tokio::sync::mpsc::unbounded_channel();
    crate::pool::run_prompt_task(
        agent_np,
        Some(batch_np),
        None,
        make_ctx(),
        tx_np,
        None,
        "nonpending-t".into(),
        Default::default(),
    )
    .await;
    let mut res_np = rx_np.recv().await.unwrap();
    assert!(matches!(
        res_np.outcome,
        crate::pool::PromptOutcome::Error(crate::acp::AcpError::ModelDowngrade { .. })
    ));
    assert!(
        control_results(&obs_np).is_empty(),
        "non-pending switch downgrade must not emit spurious control_result"
    );
    res_np.agent.acp.shutdown().await;

    notice_server.abort();
    server.abort();
}
