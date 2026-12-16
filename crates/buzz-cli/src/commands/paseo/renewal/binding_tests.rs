use super::*;
use axum::{
    extract::{ws::Message, State, WebSocketUpgrade},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use nostr::Keys;
use serde_json::Value;
use std::sync::{Arc, Mutex};

struct Fixture {
    manager: Keys,
    gateway: PublicKey,
    unavailable: bool,
    profiles: usize,
    renewals: usize,
    current: Option<Event>,
}

#[tokio::test]
async fn production_check_fences_journal_identity_target_and_manager_reads() {
    let owner = Keys::generate();
    let manager_key = Keys::generate();
    let gateway_key = Keys::generate().public_key();
    let state = Arc::new(Mutex::new(Fixture {
        manager: manager_key.clone(),
        gateway: gateway_key,
        unavailable: false,
        profiles: 0,
        renewals: 0,
        current: None,
    }));
    let routes = Router::new().route("/", get(
        |State(state): State<Arc<Mutex<Fixture>>>, upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(move |mut socket| async move {
                let wire = |value: Value| Message::Text(value.to_string().into());
                socket.send(wire(json!(["AUTH", "fixture"]))).await.unwrap();
                while let Some(Ok(Message::Text(raw))) = socket.recv().await {
                    let frame: Value = serde_json::from_str(&raw).unwrap();
                    match frame[0].as_str().unwrap() {
                        "AUTH" => socket.send(wire(json!(["OK", frame[1]["id"], true, ""]))).await.unwrap(),
                        "REQ" => socket.send(wire(json!(["EOSE", frame[1]]))).await.unwrap(),
                        "EVENT" => {
                            let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
                            let reply = {
                                let mut state = state.lock().unwrap();
                                let opened = buzz_session_control::open_request(&event, &state.manager).unwrap();
                                assert_eq!(opened.request.op, buzz_session_control::Op::Profile);
                                assert!(opened.auth_tag.is_none());
                                state.profiles += 1;
                                if state.unavailable { return; }
                                let offer = URL_SAFE_NO_PAD.encode(json!({
                                    "v":2,"serverId":"fixture",
                                    "daemonPublicKeyB64":base64::engine::general_purpose::STANDARD.encode([7u8;32]),
                                    "relay":{"endpoint":"fixture.invalid:443","useTls":true}
                                }).to_string());
                                let response = json!({"ok":true,"paseo":{
                                    "password":URL_SAFE_NO_PAD.encode([9u8;32]),
                                    "server_id":"fixture", "offer_url":format!("https://app.paseo.sh/#offer={offer}"),
                                    "gateway_pubkey":state.gateway.to_hex()
                                }});
                                buzz_session_control::build_reply(&state.manager, &opened.signer, &event.id,
                                    &buzz_session_control::Reply::done(opened.request.request_id, response), Timestamp::now()).unwrap()
                            };
                            socket.send(wire(json!(["OK", event.id, true, ""]))).await.unwrap();
                            socket.send(wire(json!(["EVENT", "paseo-pairing", reply]))).await.unwrap();
                        }
                        "GATEWAY_RENEW" => {
                            let response = {
                                let mut state = state.lock().unwrap();
                                state.renewals += 1;
                                if let Some(current) = &state.current {
                                    let candidate: Event = serde_json::from_value(frame[2].clone()).unwrap();
                                    if frame[1] != current.id.to_hex() {
                                        json!(["OK", candidate.id, false, gateway::RENEWAL_CONFLICT])
                                    } else if candidate.id == current.id {
                                        json!(["OK", candidate.id, true, gateway::CONFIRMED_ACK])
                                    } else {
                                        state.current = Some(candidate.clone());
                                        json!(["OK", candidate.id, true, gateway::RENEWED_ACK])
                                    }
                                } else { json!(["OK", frame[2]["id"], false, "restricted: fixture refusal"]) }
                            };
                            socket.send(wire(response)).await.unwrap();
                            return;
                        }
                        other => panic!("unexpected write {other}"),
                    }
                }
            })
        }
    )).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = BuzzClient::new(format!("http://{address}"), owner.clone(), None, None).unwrap();
    // Production Manager::new requires WSS. This loopback fixture supplies the
    // same authenticated manager exchange without external TLS infrastructure.
    let manager = Manager {
        relay: format!("ws://{address}"),
        owner: owner.clone(),
        manager: manager_key.public_key(),
    };
    for case in [
        "missing",
        "malformed",
        "owner",
        "relay",
        "manager",
        "gateway",
        "unavailable",
        "not-due",
        "valid",
        "near-expiry",
        "unconfirmed-enrollment",
        "confirmed-enrollment",
        "unconfirmed-expired",
        "failed-repeat-setup",
        "urgent-alternate",
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let journal = Journal {
            path: scratch.path().join("journal.json"),
            _lock: File::create(scratch.path().join("lock")).unwrap(),
        };
        let now = Timestamp::now().as_secs();
        let issued = if matches!(
            case,
            "not-due"
                | "unconfirmed-enrollment"
                | "confirmed-enrollment"
                | "failed-repeat-setup"
                | "urgent-alternate"
        ) {
            now
        } else {
            now - gateway::MAX_DELEGATION_SECS - 1
        };
        let anchor =
            gateway::Delegation::grant(gateway_key, issued + gateway::MAX_DELEGATION_SECS, issued)
                .unwrap()
                .sign_with_keys(&owner)
                .unwrap();
        let mut retained = Retained {
            owner: owner.public_key(),
            relay: manager.relay.clone(),
            manager: manager.manager,
            gateway: gateway_key,
            anchor,
            alternate_revisions: Vec::new(),
            pending: None,
            next_predecessor: 0,
            next_confirmation: 0,
            enrollment_pending: false,
        };
        if case == "near-expiry" {
            retained.pending = Some(
                gateway::Delegation::grant(
                    gateway_key,
                    now + 60,
                    now + 60 - gateway::MAX_DELEGATION_SECS,
                )
                .unwrap()
                .sign_with_keys(&owner)
                .unwrap(),
            );
        }
        retained.enrollment_pending = matches!(
            case,
            "unconfirmed-enrollment"
                | "confirmed-enrollment"
                | "unconfirmed-expired"
                | "failed-repeat-setup"
                | "urgent-alternate"
        );
        if matches!(case, "failed-repeat-setup" | "urgent-alternate") {
            let expiry = if case == "urgent-alternate" {
                now + 30
            } else {
                now + gateway::MAX_DELEGATION_SECS - 1
            };
            retained.alternate_revisions.push(
                gateway::Delegation::grant(
                    gateway_key,
                    expiry,
                    expiry - gateway::MAX_DELEGATION_SECS,
                )
                .unwrap()
                .sign_with_keys(&owner)
                .unwrap(),
            );
            assert_eq!(retry_expiry(&client, &manager, &retained), Some(expiry));
        }
        match case {
            "owner" => retained.owner = Keys::generate().public_key(),
            "relay" => retained.relay = "wss://other.invalid".into(),
            "manager" => retained.manager = Keys::generate().public_key(),
            _ => {}
        }
        if case == "malformed" {
            fs::write(&journal.path, b"invalid journal").unwrap();
        } else if case != "missing" {
            journal.save(&retained).unwrap();
            if matches!(case, "unconfirmed-enrollment" | "confirmed-enrollment") {
                let mut legacy = serde_json::to_value(&retained).unwrap();
                legacy.as_object_mut().unwrap().remove("enrollment_pending");
                fs::write(&journal.path, serde_json::to_vec(&legacy).unwrap()).unwrap();
                assert!(
                    journal.load().unwrap().enrollment_pending,
                    "a missing enrollment confirmation field must not imply success"
                );
            }
        }
        {
            let mut state = state.lock().unwrap();
            state.gateway = if case == "gateway" {
                Keys::generate().public_key()
            } else {
                gateway_key
            };
            state.unavailable = matches!(case, "unavailable" | "urgent-alternate");
            state.profiles = 0;
            state.renewals = 0;
            state.current = if matches!(case, "confirmed-enrollment" | "unconfirmed-expired") {
                Some(retained.anchor.clone())
            } else if case == "failed-repeat-setup" {
                retained.alternate_revisions.first().cloned()
            } else {
                retained.pending.clone()
            };
        }
        let result = check_with_journal(&client, &manager, &journal).await;
        assert_eq!(
            result.is_ok(),
            matches!(
                case,
                "not-due" | "near-expiry" | "confirmed-enrollment" | "unconfirmed-expired"
            ),
            "{case}"
        );
        let observed = state.lock().unwrap();
        assert_eq!(
            observed.renewals,
            if matches!(case, "near-expiry" | "unconfirmed-expired") {
                3
            } else {
                usize::from(matches!(
                    case,
                    "valid"
                        | "unconfirmed-enrollment"
                        | "confirmed-enrollment"
                        | "failed-repeat-setup"
                ))
            },
            "{case}: guarded writes"
        );
        assert_eq!(
            observed.profiles,
            usize::from(matches!(
                case,
                "gateway"
                    | "unavailable"
                    | "valid"
                    | "near-expiry"
                    | "unconfirmed-enrollment"
                    | "confirmed-enrollment"
                    | "unconfirmed-expired"
                    | "failed-repeat-setup"
                    | "urgent-alternate"
            )),
            "{case}: manager reads"
        );
        if matches!(
            case,
            "unconfirmed-enrollment" | "confirmed-enrollment" | "unconfirmed-expired"
        ) {
            assert_eq!(
                journal.load().unwrap().enrollment_pending,
                case == "unconfirmed-enrollment"
            );
        }
        if matches!(case, "near-expiry" | "unconfirmed-expired") {
            let saved = journal.load().unwrap();
            assert!(saved.pending.is_none());
            assert!(
                gateway::retained_expiry(saved.owner, saved.gateway, &saved.anchor).unwrap()
                    > now + RENEW_BEFORE_SECS
            );
        }
        if matches!(case, "failed-repeat-setup" | "urgent-alternate") {
            assert!(journal.load().unwrap().enrollment_pending);
            assert_eq!(
                observed.current.as_ref(),
                if case == "failed-repeat-setup" {
                    retained.alternate_revisions.first()
                } else {
                    None
                }
            );
        }
        if case == "valid" {
            assert!(
                journal.load().unwrap().pending.is_some(),
                "refusal preserves exact candidate"
            );
        }
    }
    server.abort();
}
