use std::sync::{Arc, Mutex};

use axum::{
    extract::{ws::Message, State, WebSocketUpgrade},
    routing::{get, post},
    Router,
};
use nostr::Keys;
use serde_json::{json, Value};

use super::*;

#[derive(Default)]
struct Relay {
    attempts: Vec<Event>,
    ambiguous: bool,
    current: Option<Event>,
    drop_commit_reply: bool,
    stall: Option<nostr::EventId>,
}

#[tokio::test]
async fn lost_ack_requires_unique_locked_authority_even_with_hidden_expired_competitor() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("journal.json");
    let journal = Journal {
        path: path.clone(),
        _lock: File::create(scratch.path().join("lock")).unwrap(),
    };
    let state = Arc::new(Mutex::new(Relay::default()));
    let wire_state = state.clone();
    let routes = Router::new()
        .route(
            "/query",
            post(|| async {
                panic!("HTTP queries cannot confirm authority");
                #[allow(unreachable_code)]
                ""
            }),
        )
        .route(
            "/",
            get(
                move |State(path): State<PathBuf>, upgrade: WebSocketUpgrade| {
                    let state = wire_state.clone();
                    async move {
                        upgrade.on_upgrade(move |mut socket| async move {
                            socket
                                .send(Message::Text(
                                    json!(["AUTH", "challenge"]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            let Message::Text(raw) = socket.recv().await.unwrap().unwrap() else {
                                panic!("AUTH required")
                            };
                            let auth: Value = serde_json::from_str(&raw).unwrap();
                            assert_eq!(auth[0], "AUTH");
                            socket
                                .send(Message::Text(
                                    json!(["OK", auth[1]["id"], true, ""]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            let Message::Text(raw) = socket.recv().await.unwrap().unwrap() else {
                                panic!("guarded renewal required")
                            };
                            let frame: Value = serde_json::from_str(&raw).unwrap();
                            let record: Retained =
                                serde_json::from_reader(File::open(path).unwrap()).unwrap();
                            assert_eq!(frame[0], "GATEWAY_RENEW");
                            let candidate: Event =
                                serde_json::from_value(frame[2].clone()).unwrap();
                            let retained_confirmation = frame[1] == candidate.id.to_hex()
                                && [&record.anchor].into_iter().chain(record.alternate_revisions.iter())
                                    .any(|head| head == &candidate);
                            assert!(record.pending.as_ref() == Some(&candidate) || retained_confirmation,
                                "every submission or exact confirmation must already be durably retained");
                            let stall = state.lock().unwrap().stall.map(|id| id.to_hex());
                            if stall.as_deref() == frame[1].as_str() {
                                // The caller deadline closes this connection.
                                let _ = socket.recv().await;
                                return;
                            }
                            let reply = {
                                let mut relay = state.lock().unwrap();
                                relay.attempts.push(candidate.clone());
                                let current = relay.current.as_ref().map(|head| head.id.to_hex());
                                let matches = current.as_deref() == frame[1].as_str();
                                if relay.ambiguous || !matches {
                                    Some(json!([
                                        "OK",
                                        candidate.id,
                                        false,
                                        "conflict: gateway renewal precondition failed"
                                    ]))
                                } else if frame[1] == candidate.id.to_hex() {
                                    Some(json!(["OK", candidate.id, true, gateway::CONFIRMED_ACK]))
                                } else {
                                    relay.current = Some(candidate.clone());
                                    if std::mem::take(&mut relay.drop_commit_reply) {
                                        None
                                    } else {
                                        Some(json!([
                                            "OK",
                                            candidate.id,
                                            true,
                                            gateway::RENEWED_ACK
                                        ]))
                                    }
                                }
                            };
                            if let Some(reply) = reply {
                                socket
                                    .send(Message::Text(reply.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        })
                    }
                },
            ),
        )
        .with_state(path);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });

    let owner = Keys::generate();
    let gateway = Keys::generate().public_key();
    let manager = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    let anchor_time = now - gateway::MAX_DELEGATION_SECS - 10;
    let anchor = gateway::Delegation::grant(
        gateway,
        anchor_time + gateway::MAX_DELEGATION_SECS,
        anchor_time,
    )
    .unwrap()
    .sign_with_keys(&owner)
    .unwrap();
    {
        let mut relay = state.lock().unwrap();
        relay.current = Some(anchor.clone());
        relay.drop_commit_reply = true;
    }
    let client = BuzzClient::new(format!("http://{addr}"), owner, None, None).unwrap();
    let relay = format!("ws://{addr}");
    journal
        .save(&Retained {
            owner: client.keys().public_key(),
            relay: relay.clone(),
            manager,
            gateway,
            anchor: anchor.clone(),
            alternate_revisions: Vec::new(),
            pending: None,
            next_predecessor: 0,
            next_confirmation: 0,
            enrollment_pending: false,
        })
        .unwrap();

    assert!(
        renew_due(&client, &relay, &journal, journal.load().unwrap())
            .await
            .is_err()
    );
    let after_lost_reply = journal.load().unwrap();
    assert_eq!(after_lost_reply.anchor, anchor);
    let pending = after_lost_reply.pending.clone().unwrap();
    // A pending candidate plus an expired undeleted competitor must not confirm.
    state.lock().unwrap().ambiguous = true;
    assert!(
        renew_due(&client, &relay, &journal, journal.load().unwrap())
            .await
            .is_err()
    );
    assert_eq!(journal.load().unwrap().pending, Some(pending.clone()));
    state.lock().unwrap().ambiguous = false;

    renew_due(&client, &relay, &journal, after_lost_reply)
        .await
        .unwrap();
    let saved = journal.load().unwrap();
    assert_eq!(saved.anchor, pending);
    assert!(saved.pending.is_none());
    assert_eq!(
        state.lock().unwrap().attempts.as_slice(),
        &[
            pending.clone(),
            pending.clone(),
            pending.clone(),
            pending.clone(),
            pending.clone()
        ]
    );
    // A slow oldest predecessor must not starve the actual later predecessor.
    let alternate =
        gateway::Delegation::grant(gateway, now + gateway::MAX_DELEGATION_SECS - 1, now - 1)
            .unwrap()
            .sign_with_keys(client.keys())
            .unwrap();
    let mut retry = journal.load().unwrap();
    retry.anchor = anchor.clone();
    retry.pending = Some(pending.clone());
    retry.alternate_revisions = vec![alternate.clone()];
    retry.next_predecessor = 0;
    journal.save(&retry).unwrap();
    {
        let mut relay = state.lock().unwrap();
        relay.current = Some(alternate);
        relay.stall = Some(anchor.id);
    }
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(200),
        renew_due(&client, &relay, &journal, journal.load().unwrap())
    )
    .await
    .is_err());
    assert_eq!(journal.load().unwrap().next_predecessor, 1);
    assert_eq!(journal.load().unwrap().pending, Some(pending.clone()));
    state.lock().unwrap().stall = None;
    renew_due(&client, &relay, &journal, journal.load().unwrap())
        .await
        .unwrap();
    assert_eq!(journal.load().unwrap().anchor, pending);
    assert_eq!(journal.load().unwrap().next_predecessor, 0);
    // A corrected clock can renew the actual old head without overwriting an
    // uncertain future candidate that might already have committed.
    let old =
        gateway::Delegation::grant(gateway, now + 300, now + 300 - gateway::MAX_DELEGATION_SECS)
            .unwrap()
            .sign_with_keys(client.keys())
            .unwrap();
    let future = gateway::Delegation::grant(
        gateway,
        now + 3600 + gateway::MAX_DELEGATION_SECS,
        now + 3600,
    )
    .unwrap()
    .sign_with_keys(client.keys())
    .unwrap();
    for committed in [false, true] {
        let mut retained = journal.load().unwrap();
        retained.anchor = old.clone();
        retained.pending = Some(future.clone());
        retained.alternate_revisions.clear();
        retained.next_predecessor = 0;
        journal.save(&retained).unwrap();
        state.lock().unwrap().current = Some(if committed {
            future.clone()
        } else {
            old.clone()
        });
        let result = renew_due_at(&client, &relay, &journal, retained, now).await;
        assert_eq!(result.is_ok(), !committed);
        let retained = journal.load().unwrap();
        if committed {
            assert_eq!(state.lock().unwrap().current, Some(future.clone()));
            assert!(retained
                .alternate_revisions
                .iter()
                .any(|event| event.id == future.id));
            // Once the clock catches up, the retained future predecessor is
            // eligible again. No new setup or ordinary grant is required.
            renew_due_at(&client, &relay, &journal, retained, now + 3601)
                .await
                .unwrap();
            assert!(journal.load().unwrap().anchor.created_at > future.created_at);
        } else {
            assert!(retained.pending.is_none());
            assert!(retained.anchor.created_at < future.created_at);
        }
    }
    // A committed setup anchor with a lost reply is also an eligible
    // predecessor after the clock catches up, not only alternate candidates.
    let mut retained = journal.load().unwrap();
    retained.anchor = future.clone();
    retained.alternate_revisions = vec![old.clone()];
    retained.pending = None;
    retained.next_predecessor = 0;
    journal.save(&retained).unwrap();
    state.lock().unwrap().current = Some(future.clone());
    assert!(renew_due_at(&client, &relay, &journal, retained, now)
        .await
        .is_err());
    renew_due_at(
        &client,
        &relay,
        &journal,
        journal.load().unwrap(),
        now + 3601,
    )
    .await
    .unwrap();
    assert!(journal.load().unwrap().anchor.created_at > future.created_at);

    // Four unresolved alternatives cannot prevent confirming the exact
    // newly eligible committed candidate and freeing the bounded journal.
    let mut retained = journal.load().unwrap();
    retained.anchor = old.clone();
    retained.pending = Some(gateway::sign_renewal(client.keys(), gateway, &old, now).unwrap());
    retained.alternate_revisions = (1..=3)
        .map(|offset| {
            gateway::Delegation::grant(
                gateway,
                now + 300 - offset,
                now + 300 - offset - gateway::MAX_DELEGATION_SECS,
            )
            .unwrap()
            .sign_with_keys(client.keys())
            .unwrap()
        })
        .chain([future.clone()])
        .collect();
    retained.next_predecessor = 0;
    retained.next_confirmation = 0;
    journal.save(&retained).unwrap();
    state.lock().unwrap().current = Some(future.clone());
    renew_due_at(&client, &relay, &journal, retained, now + 3601)
        .await
        .unwrap();
    let recovered = journal.load().unwrap();
    assert_eq!(recovered.anchor, future);
    assert!(recovered.pending.is_none());
    assert!(recovered.alternate_revisions.is_empty());
    // Every slot can expire during an outage. Exact proof of a retained
    // expired canonical row must free capacity before a fresh successor is saved.
    for canonical in 0..6 {
        let revisions: Vec<_> = (1..=6)
            .map(|offset| {
                gateway::Delegation::grant(
                    gateway,
                    now - offset,
                    now - offset - gateway::MAX_DELEGATION_SECS,
                )
                .unwrap()
                .sign_with_keys(client.keys())
                .unwrap()
            })
            .collect();
        let mut retained = journal.load().unwrap();
        retained.anchor = revisions[0].clone();
        retained.pending = Some(revisions[1].clone());
        retained.alternate_revisions = revisions[2..].to_vec();
        retained.next_confirmation = 0;
        journal.save(&retained).unwrap();
        state.lock().unwrap().current = Some(revisions[canonical].clone());
        let expiry = renew_due_at(&client, &relay, &journal, retained, now)
            .await
            .unwrap();
        assert!(expiry > now + RENEW_BEFORE_SECS);
        let recovered = journal.load().unwrap();
        assert!(recovered.pending.is_none());
        assert!(recovered.alternate_revisions.is_empty());
    }
    server.abort();
}
