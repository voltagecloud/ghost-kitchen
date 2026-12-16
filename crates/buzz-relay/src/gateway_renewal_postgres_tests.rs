use std::sync::Arc;
use std::time::Duration;

use buzz_db::replaceable::ParameterizedReplacePrecondition;
use buzz_sdk::gateway::{self, Delegation, MAX_DELEGATION_SECS};
use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

#[derive(Default)]
struct Traces(std::sync::Mutex<Vec<buzz_conformance::TraceStep>>);
impl buzz_conformance::Tracer for Traces {
    fn record(&self, step: buzz_conformance::TraceStep) {
        self.0.lock().unwrap().push(step);
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn send(socket: &mut Socket, frame: Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn receive(socket: &mut Socket, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame[0] == kind {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("relay response")
}

async fn auth(uri: &str, keys: &Keys) -> (Socket, Value) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = uri.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("host", "127.0.0.1".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let challenge = receive(&mut socket, "AUTH").await;
    let event = EventBuilder::new(Kind::Authentication, "")
        .tags([
            Tag::parse(["relay", "ws://127.0.0.1"]).unwrap(),
            Tag::parse(["challenge", challenge[1].as_str().unwrap()]).unwrap(),
        ])
        .sign_with_keys(keys)
        .unwrap();
    send(&mut socket, json!(["AUTH", event])).await;
    let ok = receive(&mut socket, "OK").await;
    assert_eq!(ok[1], event.id.to_hex());
    (socket, ok)
}

async fn wait_for_blocked_writer(db: &buzz_db::Db) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0)",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("competing writer must reach the held transaction lock");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn guarded_gateway_renewal_websocket_preserves_authority_and_revision() {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("disposable Postgres and Redis");
    let mut state = Arc::unwrap_or_clone(state);
    let config = Arc::make_mut(&mut state.config);
    config.relay_url = "ws://127.0.0.1".into();
    config.require_relay_membership = true;
    config.gateway_renewal_enabled = true;
    let traces = Arc::new(Traces::default());
    state.tracer = traces.clone();
    let db = state.db.clone();
    let community = db
        .ensure_configured_community("127.0.0.1")
        .await
        .unwrap()
        .id;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("ws://{}", listener.local_addr().unwrap());
    let owner = Keys::generate();
    let outsider = Keys::generate();
    let other_member = Keys::generate();
    for keys in [&owner, &other_member] {
        let _ = db
            .add_relay_member(
                community,
                &keys.public_key().to_hex(),
                "member",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
    }
    let state = Arc::new(state);
    let app = crate::router::build_router(state.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (mut socket, owner_auth) = auth(&uri, &owner).await;
    assert_eq!(owner_auth[2], true, "{owner_auth}");
    let (mut other_socket, member_auth) = auth(&uri, &other_member).await;
    assert_eq!(member_auth[2], true, "{member_auth}");
    let (_, outsider_auth) = auth(&uri, &outsider).await;
    assert_eq!(outsider_auth[2], false, "{outsider_auth}");

    let now = Timestamp::now().as_secs();
    for order in ["revoke-first", "renew-first", "sequential"] {
        let (gateway, revoke, renewal) = (0..128)
            .find_map(|_| {
                let gateway = Keys::generate().public_key();
                let renewal = Delegation::grant(gateway, now + MAX_DELEGATION_SECS, now)
                    .unwrap()
                    .sign_with_keys(&owner)
                    .unwrap();
                let revoke = Delegation::revoke(gateway, now)
                    .unwrap()
                    .sign_with_keys(&owner)
                    .unwrap();
                (renewal.id < revoke.id).then_some((gateway, revoke, renewal))
            })
            .expect("same-second revocation fixture that defeats lowest-ID ordering");
        let d = gateway.to_hex();
        let previous = Delegation::grant(gateway, now - 1, now - 1 - MAX_DELEGATION_SECS)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap();

        let guarded = json!(["GATEWAY_RENEW", previous.id, renewal]);
        send(&mut socket, guarded.clone()).await;
        assert_eq!(receive(&mut socket, "OK").await[2], false);
        db.replace_parameterized_event(community, &previous, &d, None)
            .await
            .unwrap();
        send(&mut socket, json!(["GATEWAY_RENEW", previous.id, previous])).await;
        assert_eq!(
            receive(&mut socket, "OK").await,
            json!(["OK", previous.id, true, gateway::CONFIRMED_ACK])
        );
        assert!(
            Delegation::parse(&previous).unwrap().1.unwrap() <= now,
            "read-only confirmation must not extend the expired grant"
        );
        send(&mut other_socket, guarded.clone()).await;
        assert_eq!(receive(&mut other_socket, "OK").await[2], false);
        let wrong: Event = EventBuilder::new(Kind::TextNote, "outside gateway scope")
            .sign_with_keys(&owner)
            .unwrap();
        send(&mut socket, json!(["GATEWAY_RENEW", previous.id, wrong])).await;
        assert_eq!(receive(&mut socket, "OK").await[2], false);

        if order == "revoke-first" {
            let mut tx = db.begin_event_write_transaction(community).await.unwrap();
            db.replace_parameterized_event_in_transaction(
                &mut tx,
                &revoke,
                &d,
                None,
                ParameterizedReplacePrecondition::Unconditional,
            )
            .await
            .unwrap();
            send(&mut socket, guarded.clone()).await;
            wait_for_blocked_writer(&db).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err()
            );
            tx.commit().await.unwrap();
            assert_eq!(receive(&mut socket, "OK").await[2], false);
        } else if order == "renew-first" {
            let mut tx = db.begin_event_write_transaction(community).await.unwrap();
            let written = db
                .renew_gateway_delegation_in_transaction(&mut tx, &renewal, previous.id)
                .await
                .unwrap();
            assert_eq!(
                written.status,
                buzz_db::replaceable::ParameterizedReplaceStatus::Inserted
            );
            send(&mut socket, json!(["EVENT", revoke])).await;
            wait_for_blocked_writer(&db).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err(),
                "ordinary revocation must wait for the renewal transaction"
            );
            tx.commit().await.unwrap();
            assert_eq!(receive(&mut socket, "OK").await[2], true);
        } else {
            send(&mut socket, guarded.clone()).await;
            let ack = receive(&mut socket, "OK").await;
            assert_eq!(ack, json!(["OK", renewal.id, true, gateway::RENEWED_ACK]));
            send(&mut socket, guarded.clone()).await;
            assert_eq!(
                receive(&mut socket, "OK").await[2],
                false,
                "duplicate must require reconciliation"
            );
            send(&mut socket, json!(["GATEWAY_RENEW", renewal.id, renewal])).await;
            assert_eq!(
                receive(&mut socket, "OK").await,
                json!(["OK", renewal.id, true, gateway::CONFIRMED_ACK])
            );
            // Restore the expired predecessor as an undeleted competing row.
            sqlx::query("UPDATE events SET deleted_at=NULL WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(previous.id.as_bytes().as_slice())
                .execute(db.pool())
                .await
                .unwrap();
            send(&mut socket, json!(["GATEWAY_RENEW", renewal.id, renewal])).await;
            assert_eq!(receive(&mut socket, "OK").await[2], false);
            send(&mut socket, json!(["EVENT", revoke])).await;
            assert_eq!(receive(&mut socket, "OK").await[2], true);
        }
        let ids: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND d_tag=$2 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(&d)
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(ids, [revoke.id.as_bytes().to_vec()]);
        send(&mut socket, guarded).await;
        assert_eq!(receive(&mut socket, "OK").await[2], false);
    }
    // A renewal from a slightly faster owner host can win before a revoke.
    // The relay must report rejection, so a caller can reread and re-sign.
    let gateway = Keys::generate().public_key();
    let ahead = Delegation::grant(gateway, now + 5 + MAX_DELEGATION_SECS, now + 5)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    db.replace_parameterized_event(community, &ahead, &gateway.to_hex(), None)
        .await
        .unwrap();
    let stale_revoke = Delegation::revoke(gateway, now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    send(&mut socket, json!(["EVENT", stale_revoke])).await;
    assert_eq!(
        receive(&mut socket, "OK").await,
        json!(["OK", stale_revoke.id, false, gateway::REVOKE_CONFLICT])
    );
    let retry = Delegation::revoke(gateway, now + 6)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    send(&mut socket, json!(["EVENT", retry])).await;
    assert_eq!(receive(&mut socket, "OK").await[2], true);
    traces.0.lock().unwrap().clear();
    send(&mut socket, json!(["EVENT", retry])).await;
    assert_eq!(
        receive(&mut socket, "OK").await,
        json!(["OK", retry.id, true, "duplicate:"])
    );
    assert!(traces.0.lock().unwrap().iter().any(|step| matches!(
        step.action,
        buzz_conformance::TraceAction::WriteInsertGlobal { .. }
    )));
    assert!(traces
        .0
        .lock()
        .unwrap()
        .iter()
        .all(|step| !matches!(step.action, buzz_conformance::TraceAction::ImplBug { .. })));

    // Disconnect while the guarded handler is waiting on the real coordinate lock.
    let gateway = Keys::generate().public_key();
    let previous = Delegation::grant(gateway, now - 1, now - 1 - MAX_DELEGATION_SECS)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let candidate = Delegation::grant(gateway, now + MAX_DELEGATION_SECS, now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    db.replace_parameterized_event(community, &previous, &gateway.to_hex(), None)
        .await
        .unwrap();
    let mut held = db.begin_event_write_transaction(community).await.unwrap();
    db.renew_gateway_delegation_in_transaction(&mut held, &candidate, previous.id)
        .await
        .unwrap();
    let permits = state.handler_semaphore.available_permits();
    let (mut cancelled_socket, _) = auth(&uri, &owner).await;
    send(
        &mut cancelled_socket,
        json!(["GATEWAY_RENEW", previous.id, candidate]),
    )
    .await;
    wait_for_blocked_writer(&db).await;
    cancelled_socket.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = cancelled_socket.next().await {
            if matches!(frame.unwrap(), Message::Close(_)) {
                return;
            }
        }
    })
    .await
    .expect("server closes cancelled connection");
    held.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.handler_semaphore.available_permits() != permits {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancelled handler rolls back and releases permit");
    let candidate_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(candidate.id.as_bytes().as_slice())
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        candidate_rows, 0,
        "disconnected renewal must not commit after lock release"
    );
    assert!(traces
        .0
        .lock()
        .unwrap()
        .iter()
        .all(|step| !matches!(step.action, buzz_conformance::TraceAction::ImplBug { .. })));
    server.abort();
}
