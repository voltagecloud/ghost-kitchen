use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{http::StatusCode, routing::post, Json, Router};
use buzz_core::observer::{decrypt_observer_payload, encrypt_observer_payload};
use buzz_sdk::ThreadRef;
use nostr::{Event, EventId, Keys, PublicKey};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::bridge::{run_bridge, BridgeRelay, RelayInbound, Timing};
use super::frames::Scope;
use super::{
    notify_order_up_job_bind, resolve_order_up_checkpoint_thread, strip_order_up_launch_markers,
    OrderUpBindMarker, OrderUpLaunchMarker,
};
use crate::error::CliError;

const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Reservation {
    agent: String,
    channel_id: String,
    /// Present only for direct checkpoint retry reservations.
    checkpoint_root: Option<String>,
    consumed: bool,
    fail_final_bind: bool,
}

#[derive(Default)]
struct BindServerState {
    reservations: HashMap<String, Reservation>,
    events: Vec<String>,
}

async fn spawn_order_up_bind_server(
    state: Arc<Mutex<BindServerState>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/api/v1/job-events/bind-thread",
        post(move |Json(body): Json<Value>| {
            let state = Arc::clone(&state);
            async move {
                let mut guard = state.lock().unwrap();
                let nonce = body["nonce"].as_str().unwrap_or_default().to_owned();
                let agent = body["agent"].as_str().unwrap_or_default().to_owned();
                let channel_id = body["channel_id"].as_str().unwrap_or_default().to_owned();
                if body.get("op").and_then(Value::as_str) == Some("resolve_checkpoint") {
                    guard.events.push(format!("resolve_checkpoint:{nonce}"));
                    let Some(res) = guard.reservations.get(&nonce) else {
                        return (
                            StatusCode::NOT_FOUND,
                            Json(json!({"ok": false, "error": "unknown reservation"})),
                        );
                    };
                    if res.consumed {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({"ok": false, "error": "reservation already consumed"})),
                        );
                    }
                    if res.agent != agent || res.channel_id != channel_id {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({"ok": false, "error": "agent or channel mismatch"})),
                        );
                    }
                    let Some(root) = &res.checkpoint_root else {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({"ok": false, "error": "not a checkpoint reservation"})),
                        );
                    };
                    // Non-consuming lookup: returns thread_root without mutating reservation.
                    return (StatusCode::OK, Json(json!({"thread_root": root})));
                }

                let thread_root = body["thread_root"].as_str().unwrap_or_default().to_owned();
                guard
                    .events
                    .push(format!("bind_job_thread:{nonce}:{thread_root}"));
                let Some(res) = guard.reservations.get_mut(&nonce) else {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(json!({"ok": false, "error": "unknown reservation"})),
                    );
                };
                if res.consumed {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({"ok": false, "error": "nonce already consumed"})),
                    );
                }
                if res.agent != agent || res.channel_id != channel_id {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({"ok": false, "error": "agent or channel mismatch"})),
                    );
                }
                if let Some(expected_root) = &res.checkpoint_root {
                    if expected_root != &thread_root {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({"ok": false, "error": "signed thread_root mismatch"})),
                        );
                    }
                }
                if res.fail_final_bind {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({"ok": false, "error": "direct job start refused"})),
                    );
                }
                res.consumed = true;
                (StatusCode::OK, Json(json!({"ok": true})))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        format!("http://{addr}/api/v1/job-events/bind-thread"),
        handle,
    )
}

struct LoopbackBridgeRelay {
    scope: Scope,
    bind_url: String,
    order_log: Arc<Mutex<Vec<String>>>,
    submitted: mpsc::UnboundedSender<Event>,
    ephemeral: mpsc::UnboundedSender<Event>,
    echo: mpsc::Sender<RelayInbound>,
    submit_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl BridgeRelay for LoopbackBridgeRelay {
    async fn relay_identity(&self) -> Result<PublicKey, CliError> {
        Ok(self.scope.signer.public_key())
    }

    async fn prepare_prompt(
        &self,
        channel: Uuid,
        content: String,
        thread_root: Option<String>,
    ) -> Result<Event, CliError> {
        let thread = thread_root.map(|root| {
            let id = EventId::from_hex(&root).unwrap();
            ThreadRef {
                root_event_id: id,
                parent_event_id: id,
            }
        });
        let mentions: Vec<String> = self.scope.agent.iter().map(PublicKey::to_hex).collect();
        let mention_refs: Vec<&str> = mentions.iter().map(String::as_str).collect();
        buzz_sdk::build_message(
            channel,
            &content,
            thread.as_ref(),
            &mention_refs,
            false,
            &[],
            &[],
        )
        .map_err(|e| CliError::Other(e.to_string()))?
        .sign_with_keys(&self.scope.signer)
        .map_err(|e| CliError::Other(e.to_string()))
    }

    async fn resolve_checkpoint_thread(
        &self,
        channel: Uuid,
        nonce: &str,
    ) -> Result<String, CliError> {
        let agent = self
            .scope
            .agent
            .ok_or_else(|| CliError::Other("single-agent required".into()))?;
        let root =
            resolve_order_up_checkpoint_thread(&self.bind_url, nonce, agent, channel).await?;
        self.order_log
            .lock()
            .unwrap()
            .push(format!("resolve_checkpoint:{root}"));
        Ok(root)
    }

    async fn bind_job_thread(
        &self,
        channel: Uuid,
        thread_root: &str,
        nonce: &str,
    ) -> Result<(), CliError> {
        let agent = self
            .scope
            .agent
            .ok_or_else(|| CliError::Other("single-agent required".into()))?;
        notify_order_up_job_bind(&self.bind_url, nonce, agent, channel, thread_root).await?;
        self.order_log
            .lock()
            .unwrap()
            .push(format!("bind_job_thread:{thread_root}"));
        Ok(())
    }

    async fn submit(&self, event: Event) -> Result<(), CliError> {
        self.submit_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.order_log
            .lock()
            .unwrap()
            .push(format!("relay_submit:{}", event.id.to_hex()));
        let _ = self.submitted.send(event.clone());
        let _ = self.echo.send(RelayInbound::Event(Box::new(event))).await;
        Ok(())
    }

    async fn publish_ephemeral(&self, event: Event) -> Result<(), CliError> {
        let _ = self.ephemeral.send(event);
        Ok(())
    }
}

struct TestClient {
    stdin: DuplexStream,
    stdout: Lines<BufReader<DuplexStream>>,
}

impl TestClient {
    async fn send(&mut self, frame: Value) {
        let mut line = frame.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
    }

    async fn response(&mut self, id: u64) -> (Value, Vec<Value>) {
        let mut notes = Vec::new();
        loop {
            let line = tokio::time::timeout(WAIT, self.stdout.next_line())
                .await
                .expect("bridge answered in time")
                .unwrap()
                .expect("bridge stdout open");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame.get("id") == Some(&json!(id)) {
                return (frame, notes);
            }
            notes.push(frame);
        }
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.response(id).await
    }
}

fn prompt_frame(id: u64, session: &str, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": text}]},
    })
}

fn telemetry_frame(
    agent: &Keys,
    owner: &PublicKey,
    kind: &str,
    channel: Uuid,
    turn: &str,
    payload: Value,
) -> Event {
    let plaintext = json!({
        "seq": 1,
        "timestamp": "2027-01-01T00:00:00Z",
        "kind": kind,
        "agentIndex": 0,
        "channelId": channel.to_string(),
        "sessionId": "adapter-session",
        "turnId": turn,
        "payload": payload,
    });
    let encrypted = encrypt_observer_payload(agent, owner, &plaintext).unwrap();
    buzz_sdk::build_agent_observer_frame(
        &owner.to_hex(),
        &agent.public_key().to_hex(),
        "telemetry",
        &encrypted,
    )
    .unwrap()
    .sign_with_keys(agent)
    .unwrap()
}

#[test]
fn strip_order_up_launch_markers_handles_checkpoint_retry_and_rejects_unanchored_control_lines() {
    let nonce = "0123456789abcdef0123456789abcdef";

    // Both control lines stripped on direct checkpoint retry.
    let (marker, rest) = strip_order_up_launch_markers(&format!(
        "<!-- order-up-bind:{nonce} -->\n<!-- order-up-checkpoint-v1 -->\n[order-up-worker run=r1]\nBody"
    ));
    assert_eq!(
        marker,
        Some(OrderUpLaunchMarker::CheckpointRetry(OrderUpBindMarker {
            nonce: nonce.into()
        }))
    );
    assert_eq!(rest, "[order-up-worker run=r1]\nBody");

    // CRLF line endings also stripped cleanly.
    let (marker, rest) = strip_order_up_launch_markers(&format!(
        "<!-- order-up-bind:{nonce} -->\r\n<!-- order-up-checkpoint-v1 -->\r\nBody"
    ));
    assert_eq!(
        marker,
        Some(OrderUpLaunchMarker::CheckpointRetry(OrderUpBindMarker {
            nonce: nonce.into()
        }))
    );
    assert_eq!(rest, "Body");

    // Ordinary bind without second line stays Bind.
    let (marker, rest) = strip_order_up_launch_markers(&format!(
        "<!-- order-up-bind:{nonce} -->\n[order-up-worker run=r1]"
    ));
    assert_eq!(
        marker,
        Some(OrderUpLaunchMarker::Bind(OrderUpBindMarker {
            nonce: nonce.into()
        }))
    );
    assert_eq!(rest, "[order-up-worker run=r1]");

    // Trailing text on line 2 is not a checkpoint retry marker.
    let (marker, rest) = strip_order_up_launch_markers(&format!(
        "<!-- order-up-bind:{nonce} -->\n<!-- order-up-checkpoint-v1 --> extra\nBody"
    ));
    assert_eq!(
        marker,
        Some(OrderUpLaunchMarker::Bind(OrderUpBindMarker {
            nonce: nonce.into()
        }))
    );
    assert_eq!(rest, "<!-- order-up-checkpoint-v1 --> extra\nBody");

    // Orphan checkpoint marker without valid bind line carries no routing authority.
    let orphan = "<!-- order-up-checkpoint-v1 -->\nHello";
    assert_eq!(
        strip_order_up_launch_markers(orphan),
        (None, orphan.to_owned())
    );
}

#[tokio::test]
async fn resolve_checkpoint_is_non_consuming_and_final_bind_consumes_once() {
    let agent = Keys::generate().public_key();
    let other_agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let prior_root = "f".repeat(64);
    let nonce = "a".repeat(32);

    let state = Arc::new(Mutex::new(BindServerState::default()));
    state.lock().unwrap().reservations.insert(
        nonce.clone(),
        Reservation {
            agent: agent.to_hex(),
            channel_id: channel.to_string(),
            checkpoint_root: Some(prior_root.clone()),
            consumed: false,
            fail_final_bind: false,
        },
    );
    let (url, server) = spawn_order_up_bind_server(Arc::clone(&state)).await;

    // Non-loopback rejected before any request.
    assert!(resolve_order_up_checkpoint_thread(
        "http://example.com:8741/api/v1/job-events/bind-thread",
        &nonce,
        agent,
        channel,
    )
    .await
    .is_err());

    // Mismatched agent or channel rejected.
    assert!(
        resolve_order_up_checkpoint_thread(&url, &nonce, other_agent, channel)
            .await
            .is_err()
    );
    assert!(
        resolve_order_up_checkpoint_thread(&url, &nonce, agent, Uuid::new_v4())
            .await
            .is_err()
    );

    // Matching resolve succeeds without consuming the reservation.
    let resolved1 = resolve_order_up_checkpoint_thread(&url, &nonce, agent, channel)
        .await
        .unwrap();
    let resolved2 = resolve_order_up_checkpoint_thread(&url, &nonce, agent, channel)
        .await
        .unwrap();
    assert_eq!(resolved1, prior_root);
    assert_eq!(resolved2, prior_root);
    assert!(!state.lock().unwrap().reservations[&nonce].consumed);

    // Final bind with wrong root fails without consuming.
    assert!(
        notify_order_up_job_bind(&url, &nonce, agent, channel, &"0".repeat(64))
            .await
            .is_err()
    );
    assert!(!state.lock().unwrap().reservations[&nonce].consumed);

    // Final bind with matching root succeeds and consumes once.
    notify_order_up_job_bind(&url, &nonce, agent, channel, &prior_root)
        .await
        .unwrap();
    assert!(state.lock().unwrap().reservations[&nonce].consumed);

    // Replay fails on both resolve_checkpoint and final bind.
    assert!(
        resolve_order_up_checkpoint_thread(&url, &nonce, agent, channel)
            .await
            .is_err()
    );
    assert!(
        notify_order_up_job_bind(&url, &nonce, agent, channel, &prior_root)
            .await
            .is_err()
    );

    server.abort();
}

#[tokio::test]
async fn hosted_checkpoint_retry_resolves_root_signs_reply_binds_before_submit_and_routes_followup_and_cancel(
) {
    let signer = Keys::generate();
    let agent = Keys::generate();
    let channel = Uuid::new_v4();
    let prior_root = "c".repeat(64);
    let nonce = "1234567890abcdef1234567890abcdef";
    let home = tempfile::tempdir().unwrap();

    let bind_state = Arc::new(Mutex::new(BindServerState::default()));
    bind_state.lock().unwrap().reservations.insert(
        nonce.into(),
        Reservation {
            agent: agent.public_key().to_hex(),
            channel_id: channel.to_string(),
            checkpoint_root: Some(prior_root.clone()),
            consumed: false,
            fail_final_bind: false,
        },
    );
    let (bind_url, server) = spawn_order_up_bind_server(Arc::clone(&bind_state)).await;

    let scope = Scope {
        signer: signer.clone(),
        owner: signer.public_key(),
        agent: Some(agent.public_key()),
        channel: Some(channel),
        home: home.path().to_path_buf(),
        paseo_code: home.path().join("bin/paseo-code"),
    };
    let (relay_tx, relay_rx) = mpsc::channel(64);
    let (submitted_tx, mut submitted_rx) = mpsc::unbounded_channel();
    let (ephemeral_tx, mut ephemeral_rx) = mpsc::unbounded_channel();
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let submit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let relay = Arc::new(LoopbackBridgeRelay {
        scope: scope.clone(),
        bind_url,
        order_log: Arc::clone(&order_log),
        submitted: submitted_tx,
        ephemeral: ephemeral_tx,
        echo: relay_tx.clone(),
        submit_count: Arc::clone(&submit_count),
    });

    let (client_in, bridge_in) = tokio::io::duplex(64 * 1024);
    let (bridge_out, client_out) = tokio::io::duplex(64 * 1024);
    let bridge = tokio::spawn(run_bridge(
        scope,
        relay,
        relay_rx,
        BufReader::new(bridge_in),
        bridge_out,
        Timing::default(),
    ));
    let mut client = TestClient {
        stdin: client_in,
        stdout: BufReader::new(client_out).lines(),
    };

    relay_tx.send(RelayInbound::Live).await.unwrap();
    let (new, _) = client
        .request(1, "session/new", json!({"cwd": "/", "mcpServers": []}))
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();

    // 1. Send direct checkpoint retry launch prompt on a brand new hosted session.
    let retry_prompt = format!(
        "<!-- order-up-bind:{nonce} -->\n<!-- order-up-checkpoint-v1 -->\n[order-up-worker run=r1 role=implement]\nContinue from checkpoint"
    );
    client.send(prompt_frame(2, &session, &retry_prompt)).await;
    let posted = tokio::time::timeout(WAIT, submitted_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Verify signed reply targets prior_root and stripped both control lines.
    assert_ne!(posted.id.to_hex(), prior_root);
    let (nip10_root, _) = buzz_core::nip10::parse_thread_markers(&posted.tags)
        .resolve()
        .expect("reply must carry NIP-10 root");
    assert_eq!(nip10_root, prior_root);
    assert_eq!(
        posted.content,
        "[order-up-worker run=r1 role=implement]\nContinue from checkpoint"
    );
    assert!(!posted.content.contains("order-up-bind"));
    assert!(!posted.content.contains("order-up-checkpoint-v1"));

    // Verify strict ordering: resolve_checkpoint -> bind_job_thread -> relay_submit.
    {
        let log = order_log.lock().unwrap();
        assert_eq!(
            log.as_slice(),
            &[
                format!("resolve_checkpoint:{prior_root}"),
                format!("bind_job_thread:{prior_root}"),
                format!("relay_submit:{}", posted.id.to_hex()),
            ]
        );
    }
    assert!(bind_state.lock().unwrap().reservations[nonce].consumed);

    // Complete turn 1 via agent telemetry.
    relay_tx
        .send(RelayInbound::Event(Box::new(telemetry_frame(
            &agent,
            &signer.public_key(),
            "turn_started",
            channel,
            "turn-1",
            json!({"triggeringEventIds": [posted.id.to_hex()]}),
        ))))
        .await
        .unwrap();
    relay_tx
        .send(RelayInbound::Event(Box::new(telemetry_frame(
            &agent,
            &signer.public_key(),
            "turn_completed",
            channel,
            "turn-1",
            json!({"outcome": "ok"}),
        ))))
        .await
        .unwrap();
    let (done1, _) = client.response(2).await;
    assert_eq!(done1["result"]["stopReason"], "end_turn");

    // 2. Normal follow-up prompt in this hosted session replies on prior_root.
    client
        .send(prompt_frame(3, &session, "Normal follow-up"))
        .await;
    let followup = tokio::time::timeout(WAIT, submitted_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (followup_root, _) = buzz_core::nip10::parse_thread_markers(&followup.tags)
        .resolve()
        .expect("follow-up must reply in resolved thread");
    assert_eq!(followup_root, prior_root);
    assert_eq!(followup.content, "Normal follow-up");

    // 3. Cancellation targets (channel, prior_root).
    client
        .send(json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session},
        }))
        .await;
    let cancel_event = tokio::time::timeout(WAIT, ephemeral_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let decrypted: Value =
        decrypt_observer_payload(&agent, &cancel_event).expect("decrypt cancel frame");
    assert_eq!(decrypted["type"], "cancel_turn");
    assert_eq!(decrypted["target"]["channelId"], channel.to_string());
    assert_eq!(decrypted["target"]["threadRootEventId"], prior_root);

    bridge.abort();
    server.abort();
}

#[tokio::test]
async fn hosted_checkpoint_retry_fails_closed_without_publishing_on_missing_proof_bind_failure_or_conflict(
) {
    let signer = Keys::generate();
    let agent = Keys::generate();
    let channel = Uuid::new_v4();
    let prior_root = "d".repeat(64);
    let home = tempfile::tempdir().unwrap();

    let bind_state = Arc::new(Mutex::new(BindServerState::default()));
    // Nonce whose final bind fails after resolve_checkpoint succeeds.
    let fail_bind_nonce = "b".repeat(32);
    bind_state.lock().unwrap().reservations.insert(
        fail_bind_nonce.clone(),
        Reservation {
            agent: agent.public_key().to_hex(),
            channel_id: channel.to_string(),
            checkpoint_root: Some(prior_root.clone()),
            consumed: false,
            fail_final_bind: true,
        },
    );
    // Ordinary non-checkpoint bind nonce.
    let ordinary_nonce = "c".repeat(32);
    bind_state.lock().unwrap().reservations.insert(
        ordinary_nonce.clone(),
        Reservation {
            agent: agent.public_key().to_hex(),
            channel_id: channel.to_string(),
            checkpoint_root: None,
            consumed: false,
            fail_final_bind: false,
        },
    );
    let (bind_url, server) = spawn_order_up_bind_server(Arc::clone(&bind_state)).await;

    let scope = Scope {
        signer: signer.clone(),
        owner: signer.public_key(),
        agent: Some(agent.public_key()),
        channel: Some(channel),
        home: home.path().to_path_buf(),
        paseo_code: home.path().join("bin/paseo-code"),
    };
    let (relay_tx, relay_rx) = mpsc::channel(64);
    let (submitted_tx, mut submitted_rx) = mpsc::unbounded_channel();
    let (ephemeral_tx, _ephemeral_rx) = mpsc::unbounded_channel();
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let submit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let relay = Arc::new(LoopbackBridgeRelay {
        scope: scope.clone(),
        bind_url: bind_url.clone(),
        order_log: Arc::clone(&order_log),
        submitted: submitted_tx,
        ephemeral: ephemeral_tx,
        echo: relay_tx.clone(),
        submit_count: Arc::clone(&submit_count),
    });

    let (client_in, bridge_in) = tokio::io::duplex(64 * 1024);
    let (bridge_out, client_out) = tokio::io::duplex(64 * 1024);
    let bridge = tokio::spawn(run_bridge(
        scope,
        relay,
        relay_rx,
        BufReader::new(bridge_in),
        bridge_out,
        Timing::default(),
    ));
    let mut client = TestClient {
        stdin: client_in,
        stdout: BufReader::new(client_out).lines(),
    };

    relay_tx.send(RelayInbound::Live).await.unwrap();
    let (new, _) = client
        .request(1, "session/new", json!({"cwd": "/", "mcpServers": []}))
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();

    // 1. Missing reservation fails before signing or submitting.
    let missing_nonce = "9".repeat(32);
    let (err1, _) = client
        .request(
            2,
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": format!("<!-- order-up-bind:{missing_nonce} -->\n<!-- order-up-checkpoint-v1 -->\nTask")}]
            }),
        )
        .await;
    assert_eq!(err1["error"]["code"], -32603, "err1={err1}");
    assert_eq!(submit_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 2. Final bind failure fails before submitting to relay (no unintended publish or fresh root).
    let (err2, _) = client
        .request(
            3,
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": format!("<!-- order-up-bind:{fail_bind_nonce} -->\n<!-- order-up-checkpoint-v1 -->\nTask")}]
            }),
        )
        .await;
    assert_eq!(err2["error"]["code"], -32603, "err2={err2}");
    assert_eq!(submit_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 3. Ordinary bind (no second line) still works unchanged on the clean session.
    client
        .send(prompt_frame(
            4,
            &session,
            &format!("<!-- order-up-bind:{ordinary_nonce} -->\nOrdinary first attempt"),
        ))
        .await;
    let ordinary = tokio::time::timeout(WAIT, submitted_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ordinary.content, "Ordinary first attempt");
    assert!(buzz_core::nip10::parse_thread_markers(&ordinary.tags)
        .resolve()
        .is_none());
    relay_tx
        .send(RelayInbound::Event(Box::new(telemetry_frame(
            &agent,
            &signer.public_key(),
            "turn_started",
            channel,
            "turn-ord",
            json!({"triggeringEventIds": [ordinary.id.to_hex()]}),
        ))))
        .await
        .unwrap();
    relay_tx
        .send(RelayInbound::Event(Box::new(telemetry_frame(
            &agent,
            &signer.public_key(),
            "turn_completed",
            channel,
            "turn-ord",
            json!({"outcome": "ok"}),
        ))))
        .await
        .unwrap();
    let (done_ord, _) = client.response(4).await;
    assert_eq!(done_ord["result"]["stopReason"], "end_turn");

    // 4. Conflicting route: checkpoint retry marker on an already-bound session is refused.
    let (err3, _) = client
        .request(
            5,
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": format!("<!-- order-up-bind:{fail_bind_nonce} -->\n<!-- order-up-checkpoint-v1 -->\nConflict")}]
            }),
        )
        .await;
    assert_eq!(err3["error"]["code"], -32603, "err3={err3}");
    assert!(err3["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("conflicts with an existing session thread"));
    assert_eq!(submit_count.load(std::sync::atomic::Ordering::SeqCst), 1);

    bridge.abort();
    server.abort();
}

#[tokio::test]
async fn hosted_checkpoint_retry_rejects_thread_mode_without_signing_or_publishing() {
    let signer = Keys::generate();
    let channel = Uuid::new_v4();
    let home = tempfile::tempdir().unwrap();
    let bind_state = Arc::new(Mutex::new(BindServerState::default()));
    let (bind_url, server) = spawn_order_up_bind_server(Arc::clone(&bind_state)).await;

    let scope = Scope {
        signer: signer.clone(),
        owner: signer.public_key(),
        agent: None,
        channel: Some(channel),
        home: home.path().to_path_buf(),
        paseo_code: home.path().join("bin/paseo-code"),
    };
    let (relay_tx, relay_rx) = mpsc::channel(64);
    let (submitted_tx, _submitted_rx) = mpsc::unbounded_channel();
    let (ephemeral_tx, _ephemeral_rx) = mpsc::unbounded_channel();
    let order_log = Arc::new(Mutex::new(Vec::new()));
    let submit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let relay = Arc::new(LoopbackBridgeRelay {
        scope: scope.clone(),
        bind_url,
        order_log,
        submitted: submitted_tx,
        ephemeral: ephemeral_tx,
        echo: relay_tx.clone(),
        submit_count: Arc::clone(&submit_count),
    });

    let (client_in, bridge_in) = tokio::io::duplex(64 * 1024);
    let (bridge_out, client_out) = tokio::io::duplex(64 * 1024);
    let bridge = tokio::spawn(run_bridge(
        scope,
        relay,
        relay_rx,
        BufReader::new(bridge_in),
        bridge_out,
        Timing::default(),
    ));
    let mut client = TestClient {
        stdin: client_in,
        stdout: BufReader::new(client_out).lines(),
    };

    relay_tx.send(RelayInbound::Live).await.unwrap();
    let (new, _) = client
        .request(1, "session/new", json!({"cwd": "/", "mcpServers": []}))
        .await;
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();

    let nonce = "e".repeat(32);
    let (err, _) = client
        .request(
            2,
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": format!("<!-- order-up-bind:{nonce} -->\n<!-- order-up-checkpoint-v1 -->\nThread mode attempt")}]
            }),
        )
        .await;
    assert_eq!(err["error"]["code"], -32603, "err={err}");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .contains("single-agent"));
    assert_eq!(submit_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(bind_state.lock().unwrap().events.is_empty());

    bridge.abort();
    server.abort();
}
