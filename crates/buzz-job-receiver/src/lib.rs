//! Hosted NIP-JE kind-24211 job-event issuer and durable Order Up receiver.
//!
//! Runs strictly on the controller side (inside the developer's Paseo/Order Up
//! Pod) with its own dedicated controller Nostr keypair—never the human chat
//! owner's key, and never packaged inside worker Sandbox images.

#![deny(unsafe_code)]

pub mod bind;
pub mod order_up;
pub mod relay;
pub mod store;

use std::path::Path;

use anyhow::{Context, Result};
use nostr::Keys;

use crate::order_up::read_private_token;

/// Load the controller's Nostr signing keys from an owner-private (`0600`/`0400`)
/// key file (`nsec1...` or 64-char secret hex). Zeroizes the raw key buffer.
pub fn load_controller_keys(path: &Path) -> Result<Keys> {
    let raw = read_private_token(path)?;
    Keys::parse(raw.as_str()).context("parsing controller Nostr key")
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::{Arc, Mutex};

    use axum::{extract::State, routing::post, Json, Router};
    use buzz_sdk::job_events::{
        build_message, issuance, open_ack, AdmissionOutcome, Body, HeavyGateAdmission,
        RunnerOutcome, RunnerResult, ScopeIds, WorkSplit,
    };
    use futures_util::{SinkExt, StreamExt};
    use nostr::{Event, EventId, Keys, Timestamp};
    use serde_json::{json, Value};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_tungstenite::{accept_async, tungstenite::Message as WsMessage};
    use uuid::Uuid;

    use crate::order_up::{CommitStatus, OrderUpAuth, OrderUpClient};
    use crate::relay::{handle_event, serve, HandleOutcome, RelayConfig};
    use crate::store::GrantStore;

    fn sample_binding(producer: &Keys, chat_owner: &Keys, relay: &str) -> issuance::Binding {
        issuance::Binding {
            producer: producer.public_key(),
            chat_owner: chat_owner.public_key(),
            relay: relay.to_owned(),
            namespace: "agent-ns-dev".to_owned(),
            channel_id: Uuid::new_v4(),
            thread_root: EventId::from_byte_array([0xab; 32]),
            repository: "acme/widgets".to_owned(),
            attempt_number: 1,
            scope: ScopeIds {
                kitchen: "kitchen-1".to_owned(),
                run: "run-1".to_owned(),
                session: "22000000-0000-4000-8000-000000000001".to_owned(),
                attempt: "attempt-1".to_owned(),
                project: "widgets".to_owned(),
            },
        }
    }

    #[derive(Clone, Default)]
    struct MockOrderUp {
        rows: Arc<Mutex<std::collections::BTreeMap<String, Value>>>,
        expected_bearer: Option<String>,
        omit_stored_flag: bool,
    }

    async fn mock_events(
        State(state): State<MockOrderUp>,
        headers: axum::http::HeaderMap,
        Json(batch): Json<Vec<Value>>,
    ) -> (axum::http::StatusCode, Json<Value>) {
        if let Some(expected) = &state.expected_bearer {
            let got = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            if got != Some(&format!("Bearer {expected}")) {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "unauthorized"})),
                );
            }
        }
        let mut rows = state.rows.lock().unwrap();
        let mut events = Vec::new();
        let mut kitchen_id = String::new();
        for row in batch {
            kitchen_id = row["kitchen_id"].as_str().unwrap_or_default().to_owned();
            let sid = row["source_event_id"].as_str().unwrap().to_owned();
            let status = match rows.get(&sid) {
                Some(prev) if *prev == row => "duplicate",
                Some(_) => "conflict",
                None => {
                    rows.insert(sid.clone(), row.clone());
                    "accepted"
                }
            };
            let stored = !state.omit_stored_flag && matches!(status, "accepted" | "duplicate");
            events.push(json!({
                "event_id": "evt-1",
                "observer": row["observer"],
                "source_event_id": sid,
                "status": status,
                "projected": false,
                "job_observation_stored": stored,
            }));
        }
        (
            axum::http::StatusCode::OK,
            Json(json!({
                "kitchen_id": kitchen_id,
                "accepted": 1,
                "duplicates": 0,
                "conflicts": 0,
                "events": events,
            })),
        )
    }

    async fn spawn_mock_order_up(state: MockOrderUp) -> String {
        let app = Router::new()
            .route("/api/v1/events", post(mock_events))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn handle_event_commits_replays_refuses_conflicts_and_bad_permissions() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let controller = Keys::generate();
        let producer = Keys::generate();
        let chat_owner = Keys::generate();
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("issuance");
        let store = GrantStore::open_or_create(&state_dir).unwrap();
        let now = Timestamp::now().as_secs();
        let binding = sample_binding(&producer, &chat_owner, "ws://127.0.0.1:9999");

        let (slot_id, issued) = store.issue(&controller, &binding, now, 3600).unwrap();
        // Re-issuing identical binding returns exact same grant and timestamp.
        let (slot_id_2, issued_2) = store.issue(&controller, &binding, now + 5, 3600).unwrap();
        assert_eq!(slot_id, slot_id_2);
        assert_eq!(issued.grant, issued_2.grant);
        assert_eq!(issued.issued_at, issued_2.issued_at);

        // Write a private scoped observer token file.
        let token_path = dir.path().join("observer.token");
        let mut tf = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&token_path)
            .unwrap();
        tf.write_all(b"gate-secret-token\n").unwrap();
        drop(tf);

        let mock = MockOrderUp {
            expected_bearer: Some("gate-secret-token".to_owned()),
            ..Default::default()
        };
        let url = spawn_mock_order_up(mock.clone()).await;
        let client = OrderUpClient::new(&url, OrderUpAuth::BearerTokenFile(token_path)).unwrap();

        let body = Body::HeavyGateAdmission(HeavyGateAdmission {
            wait_ms: 42,
            outcome: AdmissionOutcome::Admitted,
        });
        let event1 = build_message(
            &producer,
            &issued.grant,
            "widgets",
            0,
            body.clone(),
            Timestamp::from(now),
        )
        .unwrap();

        // First delivery -> accepted + valid signed ack.
        let first = handle_event(&controller, &store, &client, &event1, now).await;
        let HandleOutcome::Ack { ack, seq, status } = first else {
            panic!("expected ack on first delivery");
        };
        assert_eq!(seq, 0);
        assert_eq!(status, CommitStatus::Accepted);
        let (val1, opened_ack) = open_ack(&producer, &controller.public_key(), &ack, now).unwrap();
        assert_eq!(val1.ack_of, Some(event1.id));
        assert_eq!(opened_ack.seq, 0);

        // Retransmission (new event id, same seq & body) -> duplicate + fresh ack for new id.
        let event1_retry = build_message(
            &producer,
            &issued.grant,
            "widgets",
            0,
            body,
            Timestamp::from(now + 1),
        )
        .unwrap();
        assert_ne!(event1.id, event1_retry.id);
        let replay = handle_event(&controller, &store, &client, &event1_retry, now + 1).await;
        let HandleOutcome::Ack {
            ack: ack2,
            status: status2,
            ..
        } = replay
        else {
            panic!("expected ack on duplicate replay");
        };
        assert_eq!(status2, CommitStatus::Duplicate);
        let (val2, _) = open_ack(&producer, &controller.public_key(), &ack2, now + 1).unwrap();
        assert_eq!(val2.ack_of, Some(event1_retry.id));

        // Conflicting body on same seq -> HTTP 200 status=conflict -> NO receipt!
        let conflict_body = Body::HeavyGateAdmission(HeavyGateAdmission {
            wait_ms: 999,
            outcome: AdmissionOutcome::Admitted,
        });
        let conflict_event = build_message(
            &producer,
            &issued.grant,
            "widgets",
            0,
            conflict_body,
            Timestamp::from(now + 2),
        )
        .unwrap();
        let conflict_res =
            handle_event(&controller, &store, &client, &conflict_event, now + 2).await;
        assert!(
            matches!(
                conflict_res,
                HandleOutcome::Ignored {
                    reason: "storage_unconfirmed"
                }
            ),
            "conflict must not produce a receipt"
        );
        assert_eq!(mock.rows.lock().unwrap().len(), 1);

        // Server that omits job_observation_stored -> NO receipt!
        let legacy_url = spawn_mock_order_up(MockOrderUp {
            omit_stored_flag: true,
            ..Default::default()
        })
        .await;
        let legacy_client = OrderUpClient::new(&legacy_url, OrderUpAuth::LoopbackLocal).unwrap();
        let legacy_res = handle_event(&controller, &store, &legacy_client, &event1, now).await;
        assert!(matches!(
            legacy_res,
            HandleOutcome::Ignored {
                reason: "storage_unconfirmed"
            }
        ));

        // Broadened permissions on binding.json -> refused before storage!
        let slot_path = state_dir.join(&slot_id);
        fs::set_permissions(
            slot_path.join("binding.json"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let perm_res = handle_event(&controller, &store, &client, &event1, now).await;
        assert!(matches!(
            perm_res,
            HandleOutcome::Ignored {
                reason: "grant_recovery_failed"
            }
        ));
    }

    #[tokio::test]
    async fn serve_receives_events_over_websocket_and_publishes_signed_acks() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let controller = Keys::generate();
        let producer = Keys::generate();
        let chat_owner = Keys::generate();
        let now = Timestamp::now().as_secs();

        // Start mock Order Up server.
        let mock_ou = MockOrderUp::default();
        let ou_url = spawn_mock_order_up(mock_ou.clone()).await;
        let ou_client = OrderUpClient::new(&ou_url, OrderUpAuth::LoopbackLocal).unwrap();

        // Start mock NIP-42 relay that delivers 4 observations and records acks.
        let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();
        let relay_url = format!("ws://{relay_addr}");

        let dir = tempfile::tempdir().unwrap();
        let store = GrantStore::open_or_create(dir.path().join("issuance")).unwrap();
        let binding = sample_binding(&producer, &chat_owner, &relay_url);
        let (_, issued) = store.issue(&controller, &binding, now, 3600).unwrap();

        let mut usage: Value = serde_json::from_str(include_str!(
            "../../../test-fixtures/job-events/turn-usage.json"
        ))
        .unwrap();
        let events: Vec<Event> = [
            Body::HeavyGateAdmission(buzz_sdk::job_events::HeavyGateAdmission {
                wait_ms: 15,
                outcome: AdmissionOutcome::Admitted,
            }),
            Body::RunnerResult(RunnerResult {
                runner: "heavy".to_owned(),
                outcome: RunnerOutcome::Failed,
                duration_ms: 250,
            }),
            Body::WorkSplit(WorkSplit {
                observed_ms: 0,
                managed_ms: 250,
                idle_ms: 10,
            }),
            serde_json::from_value(usage.clone()).unwrap(),
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, body)| {
            build_message(
                &producer,
                &issued.grant,
                "widgets",
                seq as u64,
                body,
                Timestamp::from(now),
            )
            .unwrap()
        })
        .collect();

        let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<Event>(4);
        let events_to_send = events.clone();
        tokio::spawn(async move {
            let (stream, _) = relay_listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            // NIP-42 AUTH handshake
            ws.send(WsMessage::Text(
                json!(["AUTH", "test-challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
            let auth_frame = ws.next().await.unwrap().unwrap();
            let auth_arr: Vec<Value> = serde_json::from_str(auth_frame.to_text().unwrap()).unwrap();
            assert_eq!(auth_arr[0], "AUTH");
            let auth_id = auth_arr[1]["id"].as_str().unwrap();
            ws.send(WsMessage::Text(
                json!(["OK", auth_id, true, ""]).to_string().into(),
            ))
            .await
            .unwrap();
            // REQ
            let req_frame = ws.next().await.unwrap().unwrap();
            let req_arr: Vec<Value> = serde_json::from_str(req_frame.to_text().unwrap()).unwrap();
            assert_eq!(req_arr[0], "REQ");
            let sub_id = req_arr[1].as_str().unwrap().to_owned();
            ws.send(WsMessage::Text(json!(["EOSE", &sub_id]).to_string().into()))
                .await
                .unwrap();
            // Push all observations and collect their acks
            for ev in &events_to_send {
                ws.send(WsMessage::Text(
                    json!(["EVENT", &sub_id, ev]).to_string().into(),
                ))
                .await
                .unwrap();
                let reply = ws.next().await.unwrap().unwrap();
                let arr: Vec<Value> = serde_json::from_str(reply.to_text().unwrap()).unwrap();
                assert_eq!(arr[0], "EVENT");
                let ack: Event = serde_json::from_value(arr[1].clone()).unwrap();
                ws.send(WsMessage::Text(
                    json!(["OK", ack.id.to_hex(), true, ""]).to_string().into(),
                ))
                .await
                .unwrap();
                ack_tx.send(ack).await.unwrap();
            }
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let serve_task = tokio::spawn(serve(
            controller.clone(),
            store,
            ou_client,
            RelayConfig {
                relay_url: relay_url.clone(),
                relay_addr: Some(relay_addr.to_string()),
            },
            shutdown_rx,
        ));

        for (seq, orig) in events.iter().enumerate() {
            let ack = tokio::time::timeout(std::time::Duration::from_secs(5), ack_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let (val, parsed) = open_ack(&producer, &controller.public_key(), &ack, now).unwrap();
            assert_eq!(val.ack_of, Some(orig.id));
            assert_eq!(parsed.seq, seq as u64);
        }
        {
            let rows = mock_ou.rows.lock().unwrap();
            assert_eq!(rows.len(), 4);
            usage["session"] = json!("22000000-0000-4000-8000-000000000001");
            usage["project"] = json!("widgets");
            assert!(rows
                .values()
                .any(|row| row["payload"]["job_observation"] == usage
                    && row["run_id"] == "run-1"
                    && row["attempt"] == 1));
        }
        let _ = shutdown_tx.send(true);
        serve_task.await.unwrap().unwrap();
    }

    #[test]
    fn rejects_unsafe_urls_credentials_and_symlinked_store_paths() {
        // OrderUpClient URL validation
        for bad in [
            "https://127.0.0.1:8741",
            "http://example.invalid:8741",
            "http://user:pass@127.0.0.1:8741",
            "http://127.0.0.1:8741/subpath",
            "http://127.0.0.1:8741/?q=1",
            "http://127.0.0.1:8741/#frag",
        ] {
            assert!(
                OrderUpClient::new(bad, OrderUpAuth::LoopbackLocal).is_err(),
                "expected URL rejection for {bad}"
            );
        }
        assert!(OrderUpClient::new("http://127.0.0.1:8741", OrderUpAuth::LoopbackLocal).is_ok());

        // read_private_token rejects 0700, 0640, empty, oversized, and symlinks
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.key");
        fs::write(&good, "secret-token\n").unwrap();
        fs::set_permissions(&good, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            crate::order_up::read_private_token(&good).unwrap().as_str(),
            "secret-token"
        );

        fs::set_permissions(&good, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(crate::order_up::read_private_token(&good).is_err());
        fs::set_permissions(&good, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(crate::order_up::read_private_token(&good).is_err());

        fs::set_permissions(&good, fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            crate::order_up::read_private_token(&good).unwrap().as_str(),
            "secret-token"
        );
        fs::set_permissions(&good, fs::Permissions::from_mode(0o440)).unwrap();
        assert_eq!(
            crate::order_up::read_private_token(&good).unwrap().as_str(),
            "secret-token"
        );

        // Absolute symlinks are rejected.
        let link = dir.path().join("link.key");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(crate::order_up::read_private_token(&link).is_err());

        // Kubernetes-style relative `..data/<key>` symlinks inside the mount dir succeed (0440),
        // while relative symlinks escaping the mount directory are rejected.
        let mount = dir.path().join("k8s-secret");
        let data_rev = mount.join("..2026_12_17");
        fs::create_dir_all(&data_rev).unwrap();
        let projected = data_rev.join("controller.key");
        fs::write(&projected, "k8s-secret-token\n").unwrap();
        fs::set_permissions(&projected, fs::Permissions::from_mode(0o440)).unwrap();
        std::os::unix::fs::symlink("..2026_12_17", mount.join("..data")).unwrap();
        let k8s_link = mount.join("controller.key");
        std::os::unix::fs::symlink("..data/controller.key", &k8s_link).unwrap();
        assert_eq!(
            crate::order_up::read_private_token(&k8s_link)
                .unwrap()
                .as_str(),
            "k8s-secret-token"
        );
        let escape_link = mount.join("escape.key");
        std::os::unix::fs::symlink("../good.key", &escape_link).unwrap();
        assert!(crate::order_up::read_private_token(&escape_link).is_err());

        let empty = dir.path().join("empty.key");
        fs::write(&empty, "   \n").unwrap();
        fs::set_permissions(&empty, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(crate::order_up::read_private_token(&empty).is_err());

        // GrantStore rejects symlinked root directory
        let real_root = dir.path().join("real-root");
        fs::create_dir(&real_root).unwrap();
        fs::set_permissions(&real_root, fs::Permissions::from_mode(0o700)).unwrap();
        let link_root = dir.path().join("link-root");
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        assert!(GrantStore::open_or_create(&link_root).is_err());
    }
}
