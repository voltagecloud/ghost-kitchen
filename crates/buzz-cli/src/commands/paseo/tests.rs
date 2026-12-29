use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

/// A standard-base64 daemon key with `+`, `/` and `=`, which the link must escape.
const DAEMON_KEY: &str = "ab+/cd+/ef+/gh+/ij+/kl+/mn+/op+/qr+/st+/uvw=";

thread_local! {
    static OFFER_URL: String = format!(
        "https://app.paseo.sh/#offer={}",
        URL_SAFE_NO_PAD.encode(
            json!({"v":2,"serverId":"srv_fixture","daemonPublicKeyB64":DAEMON_KEY,
                "relay":{"endpoint":"relay.example.invalid:443","useTls":true}})
            .to_string()
        )
    );
}

#[tokio::test]
async fn pairing_uses_encrypted_owner_profile_and_only_valid_correlated_reply() {
    for row in [
        "valid",
        "wrong-signer",
        "wrong-recipient",
        "expired",
        "missing",
        "bad-offer",
        "pending",
        "timeout",
    ] {
        let owner = Keys::generate();
        let manager = Keys::generate();
        let expected = manager.public_key();
        let owner_pub = owner.public_key();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = format!("ws://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!(["AUTH", "challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: Value = serde_json::from_str(&text).unwrap();
                match frame[0].as_str().unwrap() {
                    "AUTH" => ws
                        .send(Message::Text(
                            json!(["OK", frame[1]["id"], true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap(),
                    "REQ" => ws
                        .send(Message::Text(
                            json!(["EOSE", "paseo-pairing"]).to_string().into(),
                        ))
                        .await
                        .unwrap(),
                    "EVENT" => {
                        let event: nostr::Event = serde_json::from_value(frame[1].clone()).unwrap();
                        let opened = buzz_session_control::open_request(&event, &manager).unwrap();
                        assert_eq!(opened.signer, owner_pub);
                        assert_eq!(opened.request.op, Op::Profile);
                        assert!(opened.auth_tag.is_none());
                        assert_eq!(opened.request.payload, json!({}));
                        assert!(!event.content.contains("profile"));
                        ws.send(Message::Text(
                            json!(["OK", event.id, true, ""]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        if row == "timeout" {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            return;
                        }
                        let signer = if row == "wrong-signer" {
                            Keys::generate()
                        } else {
                            manager.clone()
                        };
                        let now = Timestamp::now().as_secs();
                        let offer_url = if row == "bad-offer" {
                            "https://app.paseo.sh/#offer=fixture".to_owned()
                        } else {
                            OFFER_URL.with(Clone::clone)
                        };
                        let response = if row == "missing" {
                            json!({"ok":true})
                        } else {
                            json!({"ok":true,"codex_login_pending":row == "pending","profile":{"private":"MUST_NOT_LEAK"},"paseo":{"password":URL_SAFE_NO_PAD.encode([7u8;32]),"server_id":"srv_fixture","offer_url":offer_url,"gateway_pubkey":expected}})
                        };
                        let reply = buzz_session_control::build_reply(
                            &signer,
                            &owner_pub,
                            &event.id,
                            &buzz_session_control::Reply::done(opened.request.request_id, response),
                            Timestamp::from(now),
                        )
                        .unwrap();
                        let reply = if matches!(row, "wrong-recipient" | "expired") {
                            let tags = reply
                                .tags
                                .iter()
                                .map(|tag| match tag.as_slice()[0].as_str() {
                                    "p" if row == "wrong-recipient" => {
                                        nostr::Tag::public_key(Keys::generate().public_key())
                                    }
                                    "expiration" if row == "expired" => {
                                        nostr::Tag::expiration(Timestamp::from(now - 1))
                                    }
                                    _ => tag.clone(),
                                })
                                .collect::<Vec<_>>();
                            nostr::EventBuilder::new(reply.kind, reply.content)
                                .tags(tags)
                                .custom_created_at(reply.created_at)
                                .sign_with_keys(&signer)
                                .unwrap()
                        } else {
                            reply
                        };
                        ws.send(Message::Text(
                            json!(["EVENT", "paseo-pairing", reply]).to_string().into(),
                        ))
                        .await
                        .unwrap();
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        return;
                    }
                    other => panic!("unexpected {other}"),
                }
            }
        });
        let result = exchange(&relay, &owner, expected, Duration::from_millis(500)).await;
        if row == "valid" {
            let (public, secret) = result.unwrap();
            let password = URL_SAFE_NO_PAD.encode([7u8; 32]);
            assert_eq!(secret.password.as_str(), password);
            assert_eq!(public.as_object().unwrap().len(), 3);
            assert!(public.get("password").is_none());
            assert!(!public.to_string().contains(&password));
            assert!(!public.to_string().contains("MUST_NOT_LEAK"));
            // Decode as Paseo does: decodeURIComponent, then URL and searchParams.
            let fragment = secret
                .link
                .strip_prefix("https://app.paseo.sh/#connect=")
                .unwrap();
            let relay: String = url::form_urlencoded::parse(format!("x={fragment}").as_bytes())
                .next()
                .unwrap()
                .1
                .into_owned();
            let relay = url::Url::parse(&relay).unwrap();
            assert_eq!(relay.scheme(), "relay");
            assert_eq!(
                (relay.host_str(), relay.port()),
                (Some("relay.example.invalid"), Some(443))
            );
            assert_eq!(relay.path(), "/srv_fixture");
            let query: std::collections::HashMap<_, _> = relay.query_pairs().into_owned().collect();
            assert_eq!(query["key"], DAEMON_KEY);
            assert_eq!(query["ssl"], "true");
            assert_eq!(query["password"], password);
            assert!(qr(&secret.link).is_some());
        } else {
            assert!(result.is_err(), "{row}");
        }
        task.abort();
    }
}

#[test]
fn dispatch_ack_must_match_the_signed_event_and_action() {
    use buzz_core::dispatch::{DispatchAction, DispatchScope};
    use nostr::EventId;
    use uuid::Uuid;
    let gateway = Keys::generate();
    let request = DispatchRequest {
        scope: DispatchScope {
            community: Uuid::new_v4(),
            destination: Uuid::new_v4(),
            owner_key: Keys::generate().public_key(),
            gateway: gateway.public_key(),
            channel: Uuid::new_v4(),
            owner: "operator".into(),
            target: "demo".into(),
            repository: "example/demo".into(),
        },
        root: EventId::from_byte_array([0; 32]),
        handoff_id: EventId::from_byte_array([0; 32]),
        nonce: Uuid::new_v4(),
        delivery_id: None,
        action: DispatchAction::Channel,
    };
    let event = request.builder().unwrap().sign_with_keys(&gateway).unwrap();
    let decide = |accepted: bool, id: EventId, result: Value| {
        let ack = json!({"accepted":accepted,"event_id":id,"message":result.to_string()});
        DispatchDecision::from_ack(&event, request.clone(), &ack.to_string())
    };
    let allowed = json!({"allowed":true});
    assert!(decide(false, event.id, allowed.clone()).is_none());
    assert!(decide(true, request.root, allowed.clone()).is_none());
    assert!(decide(true, event.id, json!(null)).is_none());
    assert!(decide(
        true,
        event.id,
        json!({"delivery_id":Uuid::new_v4(),"expires":123})
    )
    .is_none());
    let decision = decide(true, event.id, allowed.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(decision).unwrap(),
        json!({
            "request":request,"caller":gateway.public_key(),"result":allowed
        })
    );
}

#[tokio::test]
async fn linked_read_accepts_only_the_exact_delegated_channel_decision() {
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use uuid::Uuid;

    let keys = Keys::generate();
    let owner = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let request = Uuid::new_v4();
    let expected = json!({"owner": owner, "gateway": keys.public_key(), "channel": channel,
        "request": request, "allowed": true});
    for (field, value) in [
        ("allowed", json!(true)),
        ("allowed", json!(false)),
        ("owner", json!(keys.public_key())),
        ("gateway", json!(owner)),
        ("channel", json!(Uuid::new_v4())),
        ("request", json!(Uuid::new_v4())),
        ("extra", json!(true)),
        (
            "array",
            json!([owner, keys.public_key(), channel, request, true]),
        ),
    ] {
        let mut reply = expected.clone();
        if field == "array" {
            reply = value;
        } else {
            reply[field] = value;
        }
        let allowed = reply == expected;
        let app = Router::new().route(
            "/channels/delegated-access",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert!(headers["authorization"]
                        .to_str()
                        .unwrap()
                        .starts_with("Nostr "));
                    assert_eq!(
                        body,
                        json!({"owner": owner, "channel": channel, "request": request})
                    );
                    Json(reply)
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BuzzClient::new(url, keys.clone(), None, None).unwrap();
        let result = dispatch(
            PaseoCmd::LinkedRead(linked_read::LinkedReadArgs {
                owner,
                channel,
                request,
            }),
            &client,
        )
        .await;
        server.abort();
        if allowed {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(CliError::Auth(_))),
                "{field}: {result:?}"
            );
        }
    }
}

#[tokio::test]
async fn linked_read_refuses_a_reply_that_repeats_a_field() {
    use axum::{routing::post, Router};
    use uuid::Uuid;

    let keys = Keys::generate();
    let owner = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let request = Uuid::new_v4();
    let exact = serde_json::to_string(&json!({"owner": owner, "gateway": keys.public_key(),
        "channel": channel, "request": request, "allowed": true}))
    .unwrap();
    // Each duplicate comes first and the granting value last, which a map-based
    // parse would keep.
    let mut replies = vec![(None, exact.clone())];
    for field in ["allowed", "owner", "gateway", "channel", "request"] {
        let first = if field == "allowed" {
            json!(false)
        } else {
            json!(null)
        };
        replies.push((
            Some(field),
            format!("{{\"{field}\":{first},{}", &exact[1..]),
        ));
    }
    for (repeated, reply) in replies {
        let app = Router::new().route(
            "/channels/delegated-access",
            post(move || async move { reply }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BuzzClient::new(url, keys.clone(), None, None).unwrap();
        let result = dispatch(
            PaseoCmd::LinkedRead(linked_read::LinkedReadArgs {
                owner,
                channel,
                request,
            }),
            &client,
        )
        .await;
        server.abort();
        match repeated {
            None => result.unwrap(),
            Some(field) => assert!(
                matches!(result, Err(CliError::Auth(_))),
                "{field}: {result:?}"
            ),
        }
    }
}
