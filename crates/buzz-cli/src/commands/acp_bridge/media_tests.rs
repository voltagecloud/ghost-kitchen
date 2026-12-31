//! Production bridge + HTTP client tests; the HTTP fixture verifies signed
//! Blossom/NIP-98 requests. Live-relay acceptance is a separate runtime check.

use super::*;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use sha2::{Digest, Sha256};

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[derive(Clone)]
struct HttpRelay {
    url: String,
    gateway: PublicKey,
    agent: PublicKey,
    channel: Uuid,
    fail_upload: bool,
    submitted: mpsc::UnboundedSender<Event>,
    blobs: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
}

fn signed(headers: &HeaderMap) -> Event {
    let auth = headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Nostr ")
        .unwrap();
    let raw = URL_SAFE_NO_PAD
        .decode(auth)
        .or_else(|_| STANDARD.decode(auth))
        .unwrap();
    let event: Event = serde_json::from_slice(&raw).unwrap();
    event.verify().unwrap();
    event
}

async fn upload(
    State(state): State<HttpRelay>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let auth = signed(&headers);
    assert_eq!(auth.pubkey, state.gateway);
    assert_eq!(auth.kind.as_u16(), 24242);
    assert_eq!(tag(&auth, "t")[0][1], "upload");
    let hash = hex::encode(Sha256::digest(&body));
    assert_eq!(tag(&auth, "x")[0][1], hash);
    assert_eq!(headers["x-sha-256"].to_str().unwrap(), hash);
    if state.fail_upload {
        return Err(StatusCode::BAD_REQUEST);
    }
    state
        .blobs
        .lock()
        .unwrap()
        .insert(hash.clone(), body.to_vec());
    let mime = crate::upload_validation::validate_upload(&body).unwrap();
    Ok(Json(
        json!({"url":format!("{}/media/{hash}.png",state.url),"sha256":hash,"size":body.len(),"type":mime,"uploaded":nostr::Timestamp::now().as_secs()}),
    ))
}

async fn query(State(state): State<HttpRelay>, headers: HeaderMap) -> Json<Value> {
    assert_eq!(signed(&headers).pubkey, state.gateway);
    Json(
        json!([{"kind":39002,"tags":[["d",state.channel.to_string()],["p",state.gateway.to_hex()],["p",state.agent.to_hex()]]}]),
    )
}

async fn submit(
    State(state): State<HttpRelay>,
    headers: HeaderMap,
    Json(event): Json<Event>,
) -> Json<Value> {
    assert_eq!(signed(&headers).pubkey, state.gateway);
    event.verify().unwrap();
    assert_eq!(event.pubkey, state.gateway);
    if event.content.starts_with("Reject this prompt") {
        return Json(
            json!({"event_id":event.id.to_hex(),"accepted":false,"message":"fixture rejection"}),
        );
    }
    state.submitted.send(event.clone()).unwrap();
    Json(json!({"event_id":event.id.to_hex(),"accepted":true,"message":""}))
}

async fn download(
    State(state): State<HttpRelay>,
    axum::extract::Path(file): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Vec<u8>, StatusCode> {
    let auth = signed(&headers);
    assert_eq!(auth.pubkey, state.agent);
    assert_eq!(tag(&auth, "t")[0][1], "get");
    let hash = file.strip_suffix(".png").unwrap();
    state
        .blobs
        .lock()
        .unwrap()
        .get(hash)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)
}

#[tokio::test]
async fn acp_image_uses_signed_blossom_imeta_and_agent_authenticated_download() {
    use crate::png_upload::tests::{rgba_png, with_chunks, ICC_CHUNK, PHYS_CHUNK};

    let expected = [rgba_png([31, 128, 200, 90]), rgba_png([180, 60, 30, 255])];
    let first = with_chunks(
        &expected[0],
        &[(*b"iCCP", ICC_CHUNK), (*b"pHYs", PHYS_CHUNK)],
    );
    let second = with_chunks(&expected[1], &[(*b"tEXt", b"Comment\0synthetic")]);
    for (fail_upload, malformed_second) in [(false, false), (true, false), (false, true)] {
        let second = if malformed_second {
            &second[..second.len() - 1]
        } else {
            &second
        };
        let ids = Ids::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (submitted_tx, mut submitted) = mpsc::unbounded_channel();
        let state = HttpRelay {
            url: url.clone(),
            gateway: ids.signer.public_key(),
            agent: ids.agent.public_key(),
            channel: ids.channel,
            fail_upload,
            submitted: submitted_tx,
            blobs: Arc::default(),
        };
        let blobs = Arc::clone(&state.blobs);
        let router = Router::new()
            .route("/upload", put(upload))
            .route("/query", post(query))
            .route("/events", post(submit))
            .route("/media/{file}", get(download))
            .with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let relay = Arc::new(super::super::ClientRelay {
            identity: tokio::sync::OnceCell::new(),
            channels: tokio::sync::watch::channel(std::collections::BTreeMap::new()).0,
            client: crate::client::BuzzClient::new(url.clone(), ids.signer.clone(), None, None)
                .unwrap(),
            scope: ids.scope(),
        });
        let resender = Arc::clone(&relay);
        let (relay_tx, relay_rx) = mpsc::channel(8);
        let (stdin, input) = tokio::io::duplex(1 << 16);
        let (output, stdout) = tokio::io::duplex(1 << 16);
        let bridge = tokio::spawn(run_bridge(
            ids.scope(),
            relay,
            relay_rx,
            BufReader::new(input),
            output,
            Timing::default(),
        ));
        let mut client = Client {
            stdin,
            stdout: BufReader::new(stdout).lines(),
        };
        relay_tx.send(RelayInbound::Live).await.unwrap();
        let (init, _) = client.request(1, "initialize", json!({})).await;
        assert_eq!(
            init["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        let (new, _) = client.request(2, "session/new", json!({})).await;
        let session = new["result"]["sessionId"].as_str().unwrap();
        client.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"inspect this screenshot"},{"type":"image","mimeType":"image/png","data":STANDARD.encode(&first)},{"type":"image","mimeType":"image/png","data":STANDARD.encode(second)}]}})).await;
        if fail_upload || malformed_second {
            let (failed, _) = client.response(3).await;
            assert!(
                failed["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(if fail_upload {
                        "image upload failed"
                    } else {
                        "image 2 preparation failed"
                    }),
                "{failed}"
            );
            assert!(
                submitted.try_recv().is_err(),
                "text must not post when preparing or uploading images fails"
            );
            assert!(blobs.lock().unwrap().is_empty());
        } else {
            let message = recv(&mut submitted).await;
            let imeta = tag(&message, "imeta");
            assert_eq!(imeta.len(), 2);
            assert!(imeta[0].iter().any(|part| part == "m image/png"));
            assert_eq!(tag(&message, "h")[0][1], ids.channel.to_string());
            assert_eq!(tag(&message, "p")[0][1], ids.agent.public_key().to_hex());
            let media = imeta[0]
                .iter()
                .find_map(|part| part.strip_prefix("url "))
                .unwrap();
            assert!(message.content.contains(&format!("![image]({media})")));
            // `/recover` and `/fresh` resend the user's text with the uploaded
            // copy instead of new bytes: nothing is uploaded again, and the
            // image is linked once.
            let resent = super::super::bridge::BridgeRelay::prepare_content(
                resender.as_ref(),
                ids.channel,
                super::super::prompt::Prompt {
                    text: "inspect this screenshot".into(),
                    images: Vec::new(),
                    context: String::new(),
                    context_channel: None,
                    media: imeta.iter().map(|tag| tag.to_vec()).collect(),
                },
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                resent
                    .content
                    .matches(&format!("![image]({media})"))
                    .count(),
                1,
                "{}",
                resent.content
            );
            assert_eq!(tag(&resent, "imeta"), imeta);
            let agent =
                crate::client::BuzzClient::new(url.clone(), ids.agent.clone(), None, None).unwrap();
            for (tag, expected) in imeta.iter().zip(&expected) {
                let media = tag
                    .iter()
                    .find_map(|part| part.strip_prefix("url "))
                    .unwrap();
                let hash = hex::encode(Sha256::digest(expected));
                assert!(tag.contains(&format!("x {hash}")));
                assert!(message.content.contains(&format!("![image]({media})")));
                assert_eq!(
                    agent.download_media(media).await.unwrap().as_ref(),
                    expected
                );
            }

            // Both CLI file commands use upload_file. The original stays as written.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("synthetic.png");
            std::fs::write(&path, &first).unwrap();
            let uploader =
                crate::client::BuzzClient::new(url, ids.signer.clone(), None, None).unwrap();
            let descriptor = uploader.upload_file(path.to_str().unwrap()).await.unwrap();
            assert_eq!(descriptor.sha256, hex::encode(Sha256::digest(&expected[0])));
            assert_eq!(std::fs::read(path).unwrap(), first);
        }
        drop(client);
        bridge.await.unwrap().unwrap();
        server.abort();
    }
}

#[test]
fn image_limits_and_mime_are_checked_before_upload() {
    use super::super::prompt::{parse, MAX_IMAGES, MAX_IMAGE_BYTES};
    let image = json!({"type":"image","mimeType":"image/png","data":PNG});
    assert_eq!(
        parse(Some(&json!([image.clone()]))).unwrap().images.len(),
        1
    );
    assert!(parse(Some(&json!(vec![image; MAX_IMAGES + 1]))).is_err());
    let mut oversized = STANDARD.decode(PNG).unwrap();
    oversized.resize(MAX_IMAGE_BYTES + 1, 0);
    for block in [
        json!({"type":"image","mimeType":"image/svg+xml","data":PNG}),
        json!({"type":"image","mimeType":"image/jpeg","data":PNG}),
        json!({"type":"image","mimeType":"image/png","data":"!"}),
        json!({"type":"image","mimeType":"image/png","data":STANDARD.encode(oversized)}),
    ] {
        assert!(parse(Some(&json!([block]))).is_err());
    }
}

#[tokio::test]
async fn embedded_text_stays_in_the_signed_channel_message_and_confirmed_recovery() {
    for (uri, text) in [
        (
            "buzz-upload:fresh.md",
            "# Fresh markdown\r\n@Unresolved Agent\r[label](https://example.invalid)\n```\ncobalt-otter\n```",
        ),
        (
            "file:///private/quarterly%20%28draft%29%20%5B%40Alex%5D.json",
            r#"{"canary":"amber-owl-9183","mention":"@Unresolved Agent"}"#,
        ),
    ] {
        let ids = Ids::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (submitted_tx, mut submitted) = mpsc::unbounded_channel();
        let state = HttpRelay {
            url: url.clone(),
            gateway: ids.signer.public_key(),
            agent: ids.agent.public_key(),
            channel: ids.channel,
            fail_upload: false,
            submitted: submitted_tx,
            blobs: Arc::default(),
        };
        let blobs = Arc::clone(&state.blobs);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/upload", put(upload))
                    .route("/query", post(query))
                    .route("/events", post(submit))
                    .route("/media/{file}", get(download))
                    .with_state(state),
            )
            .await
            .unwrap();
        });
        let relay = Arc::new(super::super::ClientRelay {
            identity: tokio::sync::OnceCell::new(),
            channels: tokio::sync::watch::channel(std::collections::BTreeMap::new()).0,
            client: crate::client::BuzzClient::new(url.clone(), ids.signer.clone(), None, None)
                .unwrap(),
            scope: ids.scope(),
        });
        let (relay_tx, relay_rx) = mpsc::channel(8);
        let (stdin, input) = tokio::io::duplex(1 << 17);
        let (output, stdout) = tokio::io::duplex(1 << 16);
        let bridge = tokio::spawn(run_bridge(
            ids.scope(),
            Arc::clone(&relay),
            relay_rx,
            BufReader::new(input),
            output,
            Timing {
                no_telemetry_grace: Duration::from_millis(100),
                ..Timing::default()
            },
        ));
        let mut client = Client {
            stdin,
            stdout: BufReader::new(stdout).lines(),
        };
        relay_tx.send(RelayInbound::Live).await.unwrap();
        client.request(1, "initialize", json!({})).await;
        let (new, _) = client.request(2, "session/new", json!({})).await;
        let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
        // Escaping alone can push a valid UTF-8 prompt beyond mention launch.
        client.send(prompt(7, &session, &"\"".repeat(170 * 1024))).await;
        assert!(client.response(7).await.0["error"]["message"]
            .as_str()
            .unwrap()
            .contains("320 KiB"));
        assert!(submitted.try_recv().is_err());

        let instruction = format!("Quote the canary from the attachment\n{}", "é".repeat(40 * 1024));
        client.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
            "sessionId":session,"prompt":[
                {"type":"text","text":instruction},
                {"type":"resource","resource":{"uri":uri,"text":text,"mimeType":"text/plain"}}
            ]
        }})).await;
        let message = recv(&mut submitted).await;
        assert!(message.content.starts_with(&instruction));
        for line in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
            assert!(message
                .content
                .lines()
                .any(|posted| posted == format!("    {line}")));
        }
        assert_eq!(tag(&message, "p").len(), 1);
        assert_eq!(tag(&message, "p")[0][1], ids.agent.public_key().to_hex());
        assert_eq!(tag(&message, "h")[0][1], ids.channel.to_string());
        assert!(tag(&message, "imeta").is_empty());
        assert!(!message.content.contains("file:///private/"));
        assert_eq!(message.pubkey, ids.signer.public_key());
        let root = message.id.to_hex();
        relay_tx
            .send(RelayInbound::Event(Box::new(thread_reply(
                &ids.agent,
                ids.channel,
                &root,
                &root,
                "Read the selected file.",
            ))))
            .await
            .unwrap();
        let (ended, _) = client.response(3).await;
        assert_eq!(ended["result"]["stopReason"], "end_turn");
        client.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{
            "sessionId":session,"prompt":[
                {"type":"text","text":"Reject this prompt"},
                {"type":"resource","resource":{"uri":"buzz-upload:rejected.md","text":"rejected canary"}}
            ]
        }})).await;
        assert!(client.response(4).await.0.get("error").is_some());
        client.send(json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{
            "sessionId":session,"prompt":[
                {"type":"resource","resource":{"uri":"buzz-upload:large.md","text":"a".repeat(262_144)}}
            ]
        }})).await;
        assert!(client.response(5).await.0["error"]["message"]
            .as_str()
            .unwrap()
            .contains("256 KiB"));
        assert!(submitted.try_recv().is_err());
        relay_tx
            .send(RelayInbound::Event(Box::new(thread_reply(
                &ids.agent,
                ids.channel,
                &root,
                &"ab".repeat(32),
                ENDED_NOTICE,
            ))))
            .await
            .unwrap();
        tokio::time::timeout(WAIT, async {
            loop {
                let message = client.stdout.next_line().await.unwrap().unwrap();
                if message.contains("available_commands_update") && message.contains("recover") {
                    break;
                }
            }
        })
        .await
        .unwrap();
        client.send(prompt(6, &session, "/recover")).await;
        let recovered = recv(&mut submitted).await;
        assert_ne!(recovered.id, message.id);
        assert_eq!(recovered.content, message.content);
        assert_eq!(tag(&recovered, "p"), tag(&message, "p"));
        assert!(
            blobs.lock().unwrap().is_empty(),
            "text never enters the blob store"
        );
        assert_eq!(
            buzz_core::nip10::parse_thread_markers(&recovered.tags).resolve(),
            Some((root.clone(), root))
        );
        drop(client);
        bridge.await.unwrap().unwrap();
        server.abort();
    }
}
