use super::*;
use axum::{extract::State, routing::post, Json, Router};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::Value;
use std::sync::{Arc, Mutex};

type Store = Arc<Mutex<Vec<Value>>>;
async fn query(State(store): State<Store>, Json(filters): Json<Value>) -> Json<Value> {
    let f = &filters[0];
    assert!(f["kinds"].is_array());
    if f["kinds"][0] == 9 {
        assert!(f["#h"].is_array());
    }
    let values: Vec<_> = store
        .lock()
        .unwrap()
        .iter()
        .filter(|e| {
            if !f["kinds"].as_array().unwrap().contains(&e["kind"]) {
                return false;
            }
            for (filter, field) in [("authors", "pubkey"), ("ids", "id")] {
                if let Some(wanted) = f[filter].as_array() {
                    if !wanted.contains(&e[field]) {
                        return false;
                    }
                }
            }
            for tag in ["h", "p", "d"] {
                if let Some(wanted) = f[format!("#{tag}")].as_array() {
                    if !e["tags"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t[0] == tag && wanted.contains(&t[1]))
                    {
                        return false;
                    }
                }
            }
            if let Some(since) = f["since"].as_u64() {
                if e["created_at"].as_u64().unwrap() < since {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    Json(json!(values))
}
async fn publish(State(store): State<Store>, Json(event): Json<Event>) -> Json<Value> {
    event.verify().unwrap();
    assert_eq!(event.kind.as_u16() as u32, KIND_READ_STATE);
    {
        let mut events = store.lock().unwrap();
        events.retain(|e| e["kind"] != 30078);
        events.push(json!(event));
    }
    Json(json!({"accepted":true,"event_id":event.id}))
}
fn signed(keys: &Keys, kind: u16, tags: Vec<Vec<String>>, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
        .sign_with_keys(keys)
        .unwrap()
}
fn read_blob(keys: &Keys, owner: PublicKey, reads: Value) -> Event {
    let content = nostr::nips::nip44::encrypt(
        keys.secret_key(),
        &keys.public_key(),
        reads.to_string(),
        nostr::nips::nip44::Version::V2,
    )
    .unwrap();
    signed(
        keys,
        30078,
        vec![vec!["d".into(), format!("paseo-inbox:{owner}")]],
        &content,
    )
}
#[tokio::test]
async fn mention_read_and_failure_journey() {
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let agent = Keys::generate();
    let author = Keys::generate();
    let channel = uuid::Uuid::new_v4().to_string();
    let workspace = signed(
        &owner,
        30621,
        vec![
            vec!["d".into(), "test".into()],
            vec!["buzz-paseo".into(), "workspace".into()],
            vec!["buzz-channel".into(), channel.clone()],
        ],
        "",
    );
    let listing = signed(
        &owner,
        30177,
        vec![vec!["d".into(), agent.public_key().to_hex()]],
        "{}",
    );
    let root = signed(
        &author,
        9,
        vec![
            vec!["h".into(), channel.clone()],
            vec!["p".into(), agent.public_key().to_hex()],
            vec!["p".into(), owner.public_key().to_hex()],
        ],
        "please investigate",
    );
    let reply = EventBuilder::new(Kind::Custom(9), "reply mention")
        .tags([
            Tag::parse(["h", &channel]).unwrap(),
            Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(root.created_at.as_secs() + 1))
        .sign_with_keys(&author)
        .unwrap();
    let now = Timestamp::now().as_secs();
    let initial = read_blob(
        &gateway,
        owner.public_key(),
        json!({"stale/root":now - 604801, "retained/root":now - 172800}),
    );
    let concurrent = read_blob(
        &gateway,
        owner.public_key(),
        json!({"stale/root":now - 604801, "retained/root":now - 172800, "concurrent/root":now}),
    );
    let store: Store = Arc::new(Mutex::new(vec![
        json!(workspace),
        json!(listing),
        json!(reply),
        json!(root),
        json!(initial),
        json!({"kind":39000,"tags":[["d",channel],["t","stream"]]}),
    ]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let publish_attempts = attempts.clone();
    let fail_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let query_fail_reads = fail_reads.clone();
    let expected_slot = format!("paseo-inbox:{}", owner.public_key());
    let app = Router::new()
        .route(
            "/query",
            post(
                move |State(store): State<Store>, Json(filters): Json<Value>| {
                    let fail = query_fail_reads.clone();
                    let slot = expected_slot.clone();
                    async move {
                        if filters[0]["kinds"][0] == 30078 {
                            assert_eq!(filters[0]["#d"], json!([slot]));
                            if fail.load(std::sync::atomic::Ordering::SeqCst) {
                                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                            }
                        }
                        Ok(query(State(store), Json(filters)).await)
                    }
                },
            ),
        )
        .route(
            "/events",
            post(
                move |State(store): State<Store>, Json(event): Json<Event>| {
                    let attempts = publish_attempts.clone();
                    let concurrent = concurrent.clone();
                    async move {
                        if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            let mut events = store.lock().unwrap();
                            events.retain(|e| e["kind"] != 30078);
                            events.push(json!(concurrent));
                            Json(json!({"accepted":true,"message":"duplicate"}))
                        } else {
                            publish(State(store), Json(event)).await
                        }
                    }
                },
            ),
        )
        .with_state(store.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url, gateway, None, None).unwrap();
    let args = InboxArgs {
        owner: Some(owner.public_key()),
        watch: false,
        since_secs: 86400,
        limit: 100,
        command: None,
    };
    let rows = snapshot(&client, &args).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].root_id, root.id.to_hex());
    assert_eq!(rows[0].latest_event_id, reply.id.to_hex());
    assert_eq!(rows[0].mentioned_key, agent.public_key().to_hex());
    assert!(rows[0].unread);
    let direct = rows[0].owner_mention.as_ref().unwrap();
    assert_eq!(direct.event_id, root.id.to_hex());
    assert_eq!(direct.preview, "please investigate");
    assert!(direct.unread);
    let mut inbox = seed(
        &client,
        &args,
        scope(&client, owner.public_key()).await.unwrap(),
        None,
    )
    .await
    .unwrap();
    let own_reply = EventBuilder::new(Kind::Custom(9), "my own note")
        .tags([
            Tag::parse(["h", &channel]).unwrap(),
            Tag::parse(["p", &owner.public_key().to_hex()]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(root.created_at.as_secs() + 2))
        .sign_with_keys(client.keys())
        .unwrap();
    let row = inbox.apply(&own_reply).unwrap();
    assert_eq!(row.latest_event_id, own_reply.id.to_hex());
    assert_eq!(
        row.owner_mention.as_ref().unwrap().event_id,
        root.id.to_hex()
    );
    inbox.limit = 1;
    let agent_only = EventBuilder::new(Kind::Custom(9), "another thread")
        .tags([
            Tag::parse(["h", &channel]).unwrap(),
            Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(root.created_at.as_secs() + 3))
        .sign_with_keys(&author)
        .unwrap();
    assert!(inbox.apply(&agent_only).is_none());
    let changed = inbox.update_reads(
        [(
            format!("{channel}/{}", root.id.to_hex()),
            root.created_at.as_secs(),
        )]
        .into(),
    );
    assert_eq!(changed.len(), 1);
    assert!(changed[0].unread);
    assert!(!changed[0].owner_mention.as_ref().unwrap().unread);
    assert_eq!(
        inbox.apply(&agent_only).unwrap().root_id,
        agent_only.id.to_hex()
    );
    dispatch(
        InboxArgs {
            command: Some(InboxCmd::Read { thread: root.id }),
            ..args
        },
        &client,
    )
    .await
    .unwrap();
    let args = InboxArgs {
        owner: Some(owner.public_key()),
        watch: false,
        since_secs: 86400,
        limit: 100,
        command: None,
    };
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    let reads = read::load(&client, owner.public_key()).await.unwrap();
    assert!(!reads.contains_key("stale/root"));
    assert!(reads.contains_key("retained/root"));
    assert!(reads.contains_key("concurrent/root"));
    assert!(!snapshot(&client, &args).await.unwrap()[0].unread);
    for content in [
        "invalid ciphertext".to_owned(),
        nostr::nips::nip44::encrypt(
            client.keys().secret_key(),
            &client.keys().public_key(),
            "not json",
            nostr::nips::nip44::Version::V2,
        )
        .unwrap(),
    ] {
        let corrupt = signed(
            client.keys(),
            30078,
            vec![vec![
                "d".into(),
                format!("paseo-inbox:{}", owner.public_key()),
            ]],
            &content,
        );
        {
            let mut events = store.lock().unwrap();
            events.retain(|e| e["kind"] != 30078);
            events.push(json!(corrupt));
        }
        assert!(snapshot(&client, &args).await.unwrap()[0].unread);
        read::mark(&client, owner.public_key(), root.id)
            .await
            .unwrap();
        assert!(read::load(&client, owner.public_key())
            .await
            .unwrap()
            .contains_key(&format!("{channel}/{}", root.id)));
    }
    fail_reads.store(true, std::sync::atomic::Ordering::SeqCst);
    let before = attempts.load(std::sync::atomic::Ordering::SeqCst);
    assert!(snapshot(&client, &args).await.is_err());
    assert!(read::mark(&client, owner.public_key(), root.id)
        .await
        .is_err());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), before);
    server.abort();
    assert!(snapshot(&client, &args).await.is_err());
}

#[tokio::test]
async fn watch_installs_subscription_before_history_and_reconnects() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let channel = uuid::Uuid::new_v4().to_string();
    let workspace = signed(
        &owner,
        30621,
        vec![
            vec!["d".into(), "watch".into()],
            vec!["buzz-paseo".into(), "workspace".into()],
            vec!["buzz-channel".into(), channel.clone()],
        ],
        "",
    );
    let mention = signed(
        &Keys::generate(),
        9,
        vec![
            vec!["h".into(), channel.clone()],
            vec!["p".into(), owner.public_key().to_hex()],
        ],
        "during subscription",
    );
    let store: Store = Arc::new(Mutex::new(vec![
        json!(workspace),
        json!({"kind":39000,"tags":[["d",channel],["t","stream"]]}),
    ]));
    let count = Arc::new(AtomicUsize::new(0));
    let live_only = signed(
        &Keys::generate(),
        9,
        vec![
            vec!["h".into(), channel.clone()],
            vec!["p".into(), owner.public_key().to_hex()],
        ],
        "websocket only",
    );
    let marker = read_blob(
        &gateway,
        owner.public_key(),
        json!({format!("{channel}/{}",live_only.id):Timestamp::now().as_secs()}),
    );
    let live_seen = Arc::new(tokio::sync::Notify::new());
    let unread_seen = Arc::new(tokio::sync::Notify::new());
    let socket_live_seen = live_seen.clone();
    let socket_unread_seen = unread_seen.clone();
    let live_id = live_only.id.to_hex();
    let connections = Arc::new(Mutex::new(Vec::<tokio::time::Instant>::new()));
    let socket_connections = connections.clone();
    let socket_count = count.clone();
    let socket_store = store.clone();
    let query_count = count.clone();
    let (finished, mut received) = tokio::sync::mpsc::channel(3);
    let output = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = output.clone();
    let app = Router::new()
        .route(
            "/",
            get(move |upgrade: WebSocketUpgrade| {
                let count = socket_count.clone();
                let connections = socket_connections.clone();
                let marker = marker.clone();
                let live_seen = socket_live_seen.clone();
                let unread_seen = socket_unread_seen.clone();
                let mention = mention.clone();
                let live_only = live_only.clone();
                let store = socket_store.clone();
                async move {
                    upgrade.on_upgrade(move |mut socket| async move {
                        socket
                            .send(Message::Text(
                                json!(["AUTH", "challenge"]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        let auth: Value = match socket.recv().await.unwrap().unwrap() {
                            Message::Text(t) => serde_json::from_str(&t).unwrap(),
                            _ => panic!("expected auth"),
                        };
                        socket
                            .send(Message::Text(
                                json!(["OK", auth[1]["id"], true, ""]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        let request: Value = match socket.recv().await.unwrap().unwrap() {
                            Message::Text(t) => serde_json::from_str(&t).unwrap(),
                            _ => panic!("expected req"),
                        };
                        let reads: Value = match socket.recv().await.unwrap().unwrap() {
                            Message::Text(t) => serde_json::from_str(&t).unwrap(),
                            _ => panic!("expected marker req"),
                        };
                        assert_eq!(reads[0], "REQ");
                        assert_ne!(reads[1], request[1]);
                        assert_eq!(reads[2]["kinds"], json!([30078]));
                        assert!(reads[2]["#h"].is_null());
                        assert_eq!(request[0], "REQ");
                        assert!(request[2]["kinds"].as_array().unwrap().contains(&json!(9)));
                        assert_eq!(request[2]["#h"], json!([channel]));
                        assert!(
                            request[2]["since"].as_u64().unwrap() <= Timestamp::now().as_secs()
                        );
                        assert!(request[2]["#p"].is_array());

                        store.lock().unwrap().push(json!(mention));
                        let number = count.fetch_add(1, Ordering::SeqCst) + 1;
                        connections
                            .lock()
                            .unwrap()
                            .push(tokio::time::Instant::now());
                        for _ in 0..2 {
                            socket
                                .send(Message::Text(
                                    json!(["EVENT", request[1], mention]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                        }
                        socket
                            .send(Message::Text(
                                json!(["EOSE", request[1]]).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        socket
                            .send(Message::Text(json!(["EOSE", reads[1]]).to_string().into()))
                            .await
                            .unwrap();
                        for _ in 0..2 {
                            socket
                                .send(Message::Text(
                                    json!(["EVENT", request[1], live_only]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                        }
                        if number == 1 {
                            live_seen.notified().await;
                            store.lock().unwrap().push(json!(marker));
                            socket
                                .send(Message::Text(
                                    json!(["EVENT", reads[1], marker]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            unread_seen.notified().await;
                            socket.send(Message::Close(None)).await.unwrap();
                        } else if number == 2 {
                            // A distinct replayed event must not reset the failure counter.
                            let replay = signed(
                                &Keys::generate(),
                                9,
                                vec![vec!["h".into(), channel.clone()]],
                                "non-mention replay",
                            );
                            socket
                                .send(Message::Text(
                                    json!(["EVENT", request[1], replay]).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            socket.send(Message::Close(None)).await.unwrap();
                        } else {
                            while let Some(Ok(_)) = socket.recv().await {}
                        }
                    })
                }
            }),
        )
        .route(
            "/query",
            post(
                move |State(store): State<Store>, Json(filters): Json<Value>| {
                    let count = query_count.clone();
                    async move {
                        if filters[0]["kinds"][0] == 9 {
                            assert!(
                                count.load(Ordering::SeqCst) > 0,
                                "history before subscription"
                            );
                            assert_eq!(filters[0]["consistency"], "strong");
                        }
                        query(State(store), Json(filters)).await
                    }
                },
            ),
        )
        .with_state(store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BuzzClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        gateway,
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let args = InboxArgs {
        owner: Some(owner.public_key()),
        watch: true,
        since_secs: 86400,
        limit: 100,
        command: None,
    };
    let task = tokio::spawn(async move {
        stream::watch(&client, &args, move |value| {
            if value["status"] == "connected" {
                finished.try_send(()).unwrap();
            }
            if value["latest_event_id"] == live_id {
                if value["unread"] == true {
                    live_seen.notify_one();
                }
                if value["unread"] == false {
                    unread_seen.notify_one();
                }
            }
            captured.lock().unwrap().push(value);
            Ok(())
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(count.load(Ordering::SeqCst) >= 3);
    {
        let times = connections.lock().unwrap();
        assert!(
            times[2].duration_since(times[1]) >= Duration::from_millis(1400),
            "backoff reset by replay"
        );
    }
    let rows = output.lock().unwrap();
    assert_eq!(
        rows.iter().filter(|v| v["type"] == "thread").count(),
        3,
        "{rows:?}"
    );
    assert!(rows.iter().any(|v| v["status"] == "degraded"));
    assert_eq!(
        rows.iter()
            .filter(|v| v["type"] == "thread" && v["unread"] == false)
            .count(),
        1
    );
    task.abort();
    server.abort();
}

fn workspace(keys: &Keys, slug: &str, channel: &str) -> Event {
    signed(
        keys,
        30621,
        vec![
            vec!["d".into(), slug.into()],
            vec!["buzz-paseo".into(), "workspace".into()],
            vec!["buzz-channel".into(), channel.into()],
        ],
        "",
    )
}

async fn next_line(
    lines: &mut tokio::sync::mpsc::Receiver<Value>,
    matches: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let value = lines.recv().await.expect("watch still running");
            if matches(&value) {
                return value;
            }
        }
    })
    .await
    .expect("expected line from inbox watcher")
}

#[tokio::test]
async fn watch_reconnects_when_relay_goes_silent_during_scope_refresh() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::routing::get;
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    let send_pings = Arc::new(AtomicBool::new(true));
    let scope_checks = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/",
            get({
                let send_pings = send_pings.clone();
                move |upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |mut socket| async move {
                        socket.send(Message::Text(r#"["AUTH","test"]"#.into())).await.unwrap();
                        let Message::Text(auth) = socket.recv().await.unwrap().unwrap() else {
                            panic!("expected auth");
                        };
                        let auth: Value = serde_json::from_str(&auth).unwrap();
                        let ok = json!(["OK", auth[1]["id"], true, ""]);
                        socket.send(Message::Text(ok.to_string().into())).await.unwrap();
                        // Empty scope subscribes only to read state.
                        let Message::Text(req) = socket.recv().await.unwrap().unwrap() else {
                            panic!("expected read-state subscription");
                        };
                        let req: Value = serde_json::from_str(&req).unwrap();
                        assert_eq!(req[0], "REQ");
                        let eose = json!(["EOSE", req[1]]);
                        socket.send(Message::Text(eose.to_string().into())).await.unwrap();
                        let mut pings = tokio::time::interval(Duration::from_millis(50));
                        loop {
                            tokio::select! {
                                message = socket.recv() => {
                                    if !matches!(message, Some(Ok(Message::Pong(_)))) {
                                        break;
                                    }
                                }
                                _ = pings.tick() => {
                                    if send_pings.load(Ordering::SeqCst)
                                        && socket.send(Message::Ping(Default::default())).await.is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    })
                }
            }),
        )
        .route(
            "/query",
            post({
                let scope_checks = scope_checks.clone();
                move |Json(filters): Json<Value>| async move {
                    if filters[0]["kinds"][0] == KIND_MANAGED_AGENT {
                        scope_checks.fetch_add(1, Ordering::SeqCst);
                    }
                    Json(json!([]))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BuzzClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        Keys::generate(),
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let args = InboxArgs {
        owner: Some(Keys::generate().public_key()),
        watch: true,
        since_secs: 86400,
        limit: 100,
        command: None,
    };
    let idle_timeout = Duration::from_millis(500);
    let (emit, mut lines) = tokio::sync::mpsc::channel(16);
    let watch = tokio::spawn(async move {
        stream::watch_with_timings(
            &client,
            &args,
            Duration::from_millis(50),
            idle_timeout,
            move |line| {
                emit.try_send(line).unwrap();
                Ok(())
            },
        )
        .await
    });
    next_line(&mut lines, |line| line["status"] == "connected").await;
    assert!(
        tokio::time::timeout(idle_timeout * 2, lines.recv())
            .await
            .is_err(),
        "pings should keep the watcher connected"
    );

    let checks_before_silence = scope_checks.load(Ordering::SeqCst);
    send_pings.store(false, Ordering::SeqCst);
    let degraded = next_line(&mut lines, |line| line["status"] == "degraded").await;
    assert!(degraded["message"]
        .as_str()
        .unwrap()
        .contains("relay idle timeout"));
    assert!(scope_checks.load(Ordering::SeqCst) >= checks_before_silence + 2);
    next_line(&mut lines, |line| line["status"] == "connected").await;

    watch.abort();
    server.abort();
}

#[tokio::test]
async fn watch_refreshes_scope_with_overlap_and_preserves_rows_on_lookup_failure() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::{http::StatusCode, routing::get};
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    use tokio::sync::{mpsc, Notify};

    let owner = Keys::generate();
    let gateway = Keys::generate();
    let agent = Keys::generate();
    let author = Keys::generate();
    let kept = uuid::Uuid::new_v4().to_string();
    let added = uuid::Uuid::new_v4().to_string();
    let now = Timestamp::now().as_secs();
    let mention =
        |channel: &str, target: PublicKey, text: &str, time: u64, root: Option<EventId>| {
            let mut tags = vec![
                Tag::parse(["h", channel]).unwrap(),
                Tag::parse(["p", &target.to_hex()]).unwrap(),
            ];
            if let Some(root) = root {
                tags.push(Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap());
            }
            EventBuilder::new(Kind::Custom(9), text)
                .tags(tags)
                .custom_created_at(Timestamp::from(time))
                .sign_with_keys(&author)
                .unwrap()
        };
    let base = mention(&kept, owner.public_key(), "base", now - 3, None);
    let agent_reply = mention(
        &kept,
        agent.public_key(),
        "agent reply",
        now - 2,
        Some(base.id),
    );
    let historical = mention(&added, owner.public_key(), "old", now - 600, None);
    let overlap = mention(&added, owner.public_key(), "overlap", now - 1, None);
    let on_failure = mention(&kept, owner.public_key(), "still live", now, None);
    let store: Store = Arc::new(Mutex::new(vec![
        json!(workspace(&owner, "kept", &kept)),
        json!({"kind":39000,"tags":[["d",kept],["t","stream"]]}),
        json!({"kind":39000,"tags":[["d",added],["t","stream"]]}),
        json!(base),
        json!(agent_reply),
        json!(historical),
        json!(read_blob(
            &gateway,
            owner.public_key(),
            json!({format!("{added}/{}", historical.id): now}),
        )),
    ]));
    let fail_scope = Arc::new(AtomicBool::new(false));
    let scope_checked = Arc::new(Notify::new());
    let (requests, mut requested) = mpsc::channel(16);
    let (send_to_watch, incoming) = mpsc::channel::<Value>(16);
    let incoming = Arc::new(Mutex::new(Some(incoming)));
    let app = Router::new()
        .route(
            "/",
            get(move |upgrade: WebSocketUpgrade| {
                let mut incoming = incoming.lock().unwrap().take().expect("one connection");
                let requests = requests.clone();
                async move {
                    upgrade.on_upgrade(move |mut socket| async move {
                        socket.send(Message::Text(r#"["AUTH","test"]"#.into())).await.unwrap();
                        let Message::Text(auth) = socket.recv().await.unwrap().unwrap() else {
                            panic!("expected auth");
                        };
                        let auth: Value = serde_json::from_str(&auth).unwrap();
                        let ok = json!(["OK", auth[1]["id"], true, ""]);
                        socket.send(Message::Text(ok.to_string().into())).await.unwrap();
                        loop {
                            tokio::select! {
                                request = socket.recv() => {
                                    let Some(Ok(Message::Text(text))) = request else { break };
                                    requests.send(serde_json::from_str(&text).unwrap()).await.unwrap();
                                }
                                value = incoming.recv() => {
                                    let Some(value) = value else { break };
                                    socket.send(Message::Text(value.to_string().into())).await.unwrap();
                                }
                            }
                        }
                    })
                }
            }),
        )
        .route(
            "/query",
            post({
                let fail_scope = fail_scope.clone();
                let scope_checked = scope_checked.clone();
                move |State(store): State<Store>, Json(filters): Json<Value>| {
                    let fail_scope = fail_scope.clone();
                    let scope_checked = scope_checked.clone();
                    async move {
                        if filters[0]["kinds"][0] == KIND_MANAGED_AGENT {
                            scope_checked.notify_one();
                            if fail_scope.load(Ordering::SeqCst) {
                                return Err(StatusCode::SERVICE_UNAVAILABLE);
                            }
                        }
                        Ok(query(State(store), Json(filters)).await)
                    }
                }
            }),
        )
        .with_state(store.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BuzzClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        gateway,
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let args = InboxArgs {
        owner: Some(owner.public_key()),
        watch: true,
        since_secs: 86400,
        limit: 100,
        command: None,
    };
    let (emit, mut lines) = mpsc::channel(32);
    let output = Arc::new(Mutex::new(Vec::new()));
    let captured = output.clone();
    let watch = tokio::spawn(async move {
        stream::watch_with_timings(
            &client,
            &args,
            Duration::from_millis(100),
            stream::RELAY_IDLE_TIMEOUT,
            move |line| {
                captured.lock().unwrap().push(line.clone());
                emit.try_send(line).unwrap();
                Ok(())
            },
        )
        .await
    });

    let old = next_line(&mut requested, |line| line[0] == "REQ").await;
    let reads = next_line(&mut requested, |line| line[0] == "REQ").await;
    assert_eq!(old[2]["#h"], json!([kept]));
    for id in [&old[1], &reads[1]] {
        send_to_watch.send(json!(["EOSE", id])).await.unwrap();
    }
    next_line(&mut lines, |line| {
        line["latest_event_id"] == base.id.to_hex()
    })
    .await;
    next_line(&mut lines, |line| line["status"] == "connected").await;

    // Cross two successful polls without changing either set.
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(2), scope_checked.notified())
            .await
            .unwrap();
    }
    assert!(
        requested.try_recv().is_err(),
        "unchanged scope resubscribed"
    );
    fail_scope.store(true, Ordering::SeqCst);
    next_line(&mut lines, |line| line["status"] == "degraded").await;
    store.lock().unwrap().push(json!(on_failure));
    send_to_watch
        .send(json!(["EVENT", old[1], on_failure]))
        .await
        .unwrap();
    next_line(&mut lines, |line| {
        line["latest_event_id"] == on_failure.id.to_hex()
    })
    .await;
    assert!(
        requested.try_recv().is_err(),
        "lookup failure replaced live scope"
    );
    assert!(!output
        .lock()
        .unwrap()
        .iter()
        .any(|line| line["type"] == "remove"));

    store.lock().unwrap().extend([
        json!(workspace(&owner, "added", &added)),
        json!(signed(
            &owner,
            30177,
            vec![vec!["d".into(), agent.public_key().to_hex()]],
            "{}",
        )),
    ]);
    fail_scope.store(false, Ordering::SeqCst);
    let new = next_line(&mut requested, |line| line[0] == "REQ").await;
    assert_ne!(old[1], new[1]);
    assert_eq!(new[2]["#h"].as_array().unwrap().len(), 2);
    assert_eq!(new[2]["#p"].as_array().unwrap().len(), 2);
    assert!(historical.created_at.as_secs() < new[2]["since"].as_u64().unwrap());
    for value in [
        json!(["EVENT", old[1], base]),
        json!(["EVENT", new[1], base]),
        json!(["EVENT", new[1], overlap]),
    ] {
        send_to_watch.send(value).await.unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), requested.recv())
            .await
            .is_err()
    );
    send_to_watch.send(json!(["EOSE", new[1]])).await.unwrap();
    assert_eq!(
        next_line(&mut requested, |_| true).await,
        json!(["CLOSE", old[1]])
    );
    next_line(&mut lines, |line| line["status"] == "connected").await;
    let count = |event: &Event| {
        output
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line["latest_event_id"] == event.id.to_hex())
            .count()
    };
    assert_eq!(count(&base), 1);
    assert_eq!(count(&agent_reply), 1);
    assert_eq!(count(&historical), 1);
    assert_eq!(count(&overlap), 1);
    assert!(output.lock().unwrap().iter().any(|line| {
        line["latest_event_id"] == historical.id.to_hex() && line["unread"] == false
    }));
    send_to_watch
        .send(json!(["EVENT", new[1], overlap]))
        .await
        .unwrap();

    store.lock().unwrap().retain(|event| {
        event["kind"] != KIND_MANAGED_AGENT
            && !(event["kind"] == 30621 && event["tags"][0][1] == "added")
    });
    let shrunk = next_line(&mut requested, |line| line[0] == "REQ").await;
    assert_eq!(shrunk[2]["#h"], json!([kept]));
    assert_eq!(shrunk[2]["#p"], json!([owner.public_key()]));
    send_to_watch
        .send(json!(["EOSE", shrunk[1]]))
        .await
        .unwrap();
    assert_eq!(
        next_line(&mut requested, |_| true).await,
        json!(["CLOSE", new[1]])
    );
    next_line(&mut lines, |line| {
        line["latest_event_id"] == base.id.to_hex()
    })
    .await;
    let removals = output
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line["type"] == "remove")
        .map(|line| line["root_id"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        removals,
        BTreeSet::from([
            base.id.to_hex(),
            historical.id.to_hex(),
            overlap.id.to_hex()
        ])
    );
    assert_eq!(count(&overlap), 1);

    // The final channel can disappear without killing the watcher.
    store.lock().unwrap().retain(|event| event["kind"] != 30621);
    assert_eq!(
        next_line(&mut requested, |_| true).await,
        json!(["CLOSE", shrunk[1]])
    );
    next_line(&mut lines, |line| {
        line["type"] == "remove" && line["root_id"] == on_failure.id.to_hex()
    })
    .await;
    watch.abort();
    server.abort();
}

/// Manual: a running local relay (with its own Postgres and Redis) reached
/// over the network, so it lives outside the PostgreSQL test lane.
mod external_infra {
    use super::*;

    /// Exercise the watch protocol against an isolated local relay configured as
    /// described in TESTING.md. Override its origin with PASEO_INBOX_E2E_URL.
    #[tokio::test]
    #[ignore = "requires a local Buzz relay on the network; see TESTING.md"]
    async fn live_relay_refreshes_watch_when_workspace_membership_changes() {
        use std::time::Duration;

        async fn submit(client: &BuzzClient, event: Event) {
            let response: Value =
                serde_json::from_str(&client.submit_event(event).await.unwrap()).unwrap();
            assert_eq!(response["accepted"], true, "{response}");
        }

        let url =
            std::env::var("PASEO_INBOX_E2E_URL").unwrap_or_else(|_| "http://127.0.0.1:3000".into());
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.scheme(), "http");
        assert!(matches!(parsed.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback()));
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let author = Keys::generate();
        let owner_client = BuzzClient::new(url.clone(), owner.clone(), None, None).unwrap();
        let gateway_client = BuzzClient::new(url.clone(), gateway.clone(), None, None).unwrap();
        let author_client = BuzzClient::new(url.clone(), author.clone(), None, None).unwrap();
        let channel = uuid::Uuid::new_v4().to_string();
        submit(
            &author_client,
            signed(
                &author,
                9007,
                vec![
                    vec!["h".into(), channel.clone()],
                    vec!["name".into(), format!("inbox-e2e-{channel}")],
                    vec!["channel_type".into(), "stream".into()],
                    vec!["visibility".into(), "open".into()],
                ],
                "",
            ),
        )
        .await;

        let args = InboxArgs {
            owner: Some(owner.public_key()),
            watch: true,
            since_secs: 86_400,
            limit: 100,
            command: None,
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let output = captured.clone();
        let (emit, mut lines) = tokio::sync::mpsc::channel(32);
        let watch_client = BuzzClient::new(url, gateway.clone(), None, None).unwrap();
        let watcher = tokio::spawn(async move {
            stream::watch_with_timings(
                &watch_client,
                &args,
                Duration::from_millis(200),
                stream::RELAY_IDLE_TIMEOUT,
                move |line| {
                    output.lock().unwrap().push(line.clone());
                    emit.try_send(line).unwrap();
                    Ok(())
                },
            )
            .await
        });
        next_line(&mut lines, |line| line["status"] == "connected").await;
        let mention = |text, time| {
            EventBuilder::new(Kind::Custom(9), text)
                .tags([
                    Tag::parse(["h", &channel]).unwrap(),
                    Tag::parse(["p", &owner.public_key().to_hex()]).unwrap(),
                ])
                .custom_created_at(Timestamp::from(time))
                .sign_with_keys(&author)
                .unwrap()
        };
        let now = Timestamp::now().as_secs();
        let before = mention("before workspace", now - 600);
        submit(&author_client, before.clone()).await;
        submit(
            &gateway_client,
            read_blob(
                &gateway,
                owner.public_key(),
                json!({
                    format!("{channel}/{}", before.id): now,
                }),
            ),
        )
        .await;
        let slug = format!("inbox-{channel}");
        let project = workspace(&owner, &slug, &channel);
        submit(&owner_client, project.clone()).await;
        let line = next_line(&mut lines, |line| {
            line["latest_event_id"] == before.id.to_hex()
        })
        .await;
        assert_eq!(line["unread"], false);
        let after = mention("after workspace", Timestamp::now().as_secs());
        submit(&author_client, after.clone()).await;
        let line = next_line(&mut lines, |line| {
            line["latest_event_id"] == after.id.to_hex()
        })
        .await;
        assert_eq!(line["unread"], true);

        let deletion = buzz_sdk::build_delete_addressable(
            buzz_core::kind::KIND_PROJECT,
            &owner.public_key().to_hex(),
            &slug,
        )
        .unwrap()
        .custom_created_at(Timestamp::from(project.created_at.as_secs() + 1))
        .sign_with_keys(&owner)
        .unwrap();
        submit(&owner_client, deletion).await;
        let removed = [
            next_line(&mut lines, |line| line["type"] == "remove").await,
            next_line(&mut lines, |line| line["type"] == "remove").await,
        ];
        let removed_ids = removed
            .iter()
            .map(|line| line["root_id"].as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            removed_ids,
            BTreeSet::from([before.id.to_hex(), after.id.to_hex()])
        );
        let rows = captured.lock().unwrap();
        assert_eq!(rows.iter().filter(|row| row["type"] == "thread").count(), 2);
        assert_eq!(rows.iter().filter(|row| row["type"] == "status").count(), 1);
        watcher.abort();
    }
}
