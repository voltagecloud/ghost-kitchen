use super::*;
use axum::{
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    routing::get,
    Router,
};
use nostr::{EventBuilder, Keys, Kind, Tag};
use tokio::sync::mpsc;

fn signed(tags: &[&[&str]], content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        )
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

async fn read(socket: &mut WebSocket) -> Value {
    match socket.recv().await.unwrap().unwrap() {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text, got {other:?}"),
    }
}

async fn write(socket: &mut WebSocket, value: Value) {
    let _ = socket.send(Message::Text(value.to_string().into())).await;
}

async fn line(lines: &mut mpsc::Receiver<Value>) -> Value {
    timeout(Duration::from_secs(8), lines.recv())
        .await
        .expect("a line in time")
        .expect("watch still running")
}

/// Stored and live replies get a line, transcripts never do, and the watch
/// reconnects after a dropped socket, a silent one and a closed subscription.
#[tokio::test]
async fn replies_are_streamed_live_and_the_watch_reconnects() {
    let (channel, other) = (Uuid::new_v4(), Uuid::new_v4());
    let root = signed(&[], "root").id;
    let (h, e) = (channel.to_string(), root.to_hex());
    let thread: [&[&str]; 2] = [&["h", &h], &["e", &e, "", "root"]];
    let stored = signed(&thread, "stored");
    let live = signed(&thread, "live");
    let later = signed(&thread, "after reconnect");
    let transcript = signed(&[thread[0], thread[1], &["paseo", "x"]], "transcript");
    let (requests, mut requested) = mpsc::channel::<Value>(8);
    let app = Router::new().route(
        "/",
        get({
            let (stored, transcript, live, later) =
                (stored.clone(), transcript, live.clone(), later.clone());
            let h = h.clone();
            let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            move |upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |mut socket| async move {
                    let n = connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    write(&mut socket, json!(["AUTH", "challenge"])).await;
                    let auth = read(&mut socket).await;
                    write(&mut socket, json!(["OK", auth[1]["id"], true, ""])).await;
                    let mut id = Value::Null;
                    for _ in 0..2 {
                        let request = read(&mut socket).await;
                        let subscription = request[1].clone();
                        if request[2]["#h"] == json!([h]) {
                            id = subscription.clone();
                            write(&mut socket, json!(["EVENT", id, stored])).await;
                        }
                        requests.send(request).await.unwrap();
                        write(&mut socket, json!(["EOSE", subscription])).await;
                    }
                    match n {
                        0 => {
                            write(&mut socket, json!(["EVENT", id, transcript])).await;
                            write(&mut socket, json!(["EVENT", id, live])).await;
                            // Then the relay drops the connection.
                        }
                        1 => {
                            // Pings alone keep a quiet thread connected.
                            for _ in 0..12 {
                                sleep(Duration::from_millis(100)).await;
                                let _ = socket.send(Message::Ping(Default::default())).await;
                            }
                            write(&mut socket, json!(["EVENT", id, later])).await;
                            sleep(Duration::from_secs(20)).await;
                        }
                        // Access to one channel ends.
                        2 => {
                            write(&mut socket, json!(["CLOSED", id, "restricted"])).await;
                            sleep(Duration::from_secs(20)).await;
                        }
                        _ => sleep(Duration::from_secs(20)).await,
                    }
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = BuzzClient::new(url, Keys::generate(), None, None).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let args = RepliesArgs {
        channels: vec![channel, other, channel],
        roots: vec![root],
    };
    let (emit, mut lines) = mpsc::channel(16);
    let watching = tokio::spawn(async move {
        watch(&client, &args, Duration::from_millis(600), move |value| {
            emit.try_send(value).unwrap();
            Ok(())
        })
        .await
    });

    let connected = json!({"type":"status","status":"connected"});
    let reply = |event: &Event| json!({"type":"reply","channel":h,"event_id":event.id.to_hex()});
    assert_eq!(line(&mut lines).await, connected);
    let mut watched = BTreeSet::new();
    for _ in 0..2 {
        let request = requested.recv().await.unwrap();
        assert_eq!(request[0], "REQ");
        assert_eq!(request[2]["kinds"], json!([9]));
        assert_eq!(request[2]["#e"], json!([e]));
        watched.insert(request[2]["#h"].to_string());
    }
    let expected = [channel, other].map(|channel| json!([channel]).to_string());
    assert_eq!(watched, BTreeSet::from(expected));
    assert_eq!(line(&mut lines).await, reply(&stored));
    assert_eq!(line(&mut lines).await, reply(&live));
    assert_eq!(line(&mut lines).await["status"], "degraded");
    assert_eq!(line(&mut lines).await, connected);
    assert_eq!(line(&mut lines).await, reply(&stored));
    assert_eq!(line(&mut lines).await, reply(&later));
    // The silent relay is noticed and left, and so is a closed subscription.
    for _ in 0..2 {
        assert_eq!(line(&mut lines).await["status"], "degraded");
        assert_eq!(line(&mut lines).await, connected);
        assert_eq!(line(&mut lines).await, reply(&stored));
    }

    watching.abort();
    server.abort();
}

#[tokio::test]
async fn too_many_threads_are_refused() {
    let client =
        BuzzClient::new("http://127.0.0.1:9".into(), Keys::generate(), None, None).unwrap();
    let args = RepliesArgs {
        channels: vec![Uuid::new_v4()],
        roots: vec![signed(&[], "root").id; MAX_THREADS + 1],
    };
    assert!(matches!(
        dispatch(args, &client).await,
        Err(CliError::Usage(_))
    ));
}
