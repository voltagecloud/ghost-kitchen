use super::*;
use axum::{extract::State, routing::post, Json, Router};
use nostr::{Event, EventBuilder, Keys, Kind};
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn handoff_preserves_signed_request_scope_and_rejects_unaddressed_sources() {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let colleague = Keys::generate();
    let human = Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let source = EventBuilder::new(Kind::Custom(9), "review this change")
        .tag(nostr::Tag::parse(["h".to_owned(), channel.to_string()]).unwrap())
        .tag(nostr::Tag::public_key(agent.public_key()))
        .sign_with_keys(&human)
        .unwrap();
    let query_source = source.clone();
    let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
    let replies = writes.clone();
    let worker = colleague.clone();
    let app = Router::new()
        .route("/query", post(move |Json(filters): Json<Vec<serde_json::Value>>| {
            let source = query_source.clone();
            let replies=replies.clone();
            let worker=worker.clone();
            async move {
                if filters[0].get("#e").is_some(){
                    let id=replies.lock().unwrap()[0].id;
                    assert_eq!(filters[0]["#e"],json!([id]));
                    let receipt=EventBuilder::new(Kind::Custom(9),"picked up")
                        .tag(nostr::Tag::parse(["h",&channel.to_string()]).unwrap())
                        .tag(nostr::Tag::parse(["e",&source.id.to_hex(),"","root"]).unwrap())
                        .tag(nostr::Tag::parse(["e",&id.to_hex(),"","reply"]).unwrap())
                        .tag(nostr::Tag::parse(["buzz-handoff-status","picked_up"]).unwrap())
                        .sign_with_keys(&worker).unwrap();
                    return Json(vec![receipt]);
                }
                assert_eq!(filters[0]["ids"], json!([source.id]));
                assert_eq!(filters[0]["kinds"], json!([9, 40002]));
                Json(vec![source])
            }
        }))
        .route("/events", post(|State(writes): State<Arc<Mutex<Vec<Event>>>>, Json(event): Json<Event>| async move {
            event.verify().unwrap();
            let id = event.id;
            writes.lock().unwrap().push(event);
            Json(json!({"event_id":id,"accepted":true,"message":""}))
        })).with_state(writes.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let command = || AgentsCmd::Handoff {
        agent: colleague.public_key().to_hex(),
        from: source.id.to_hex(),
        message: "check the permission boundary".into(),
    };
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let client = BuzzClient::new(
        url.clone(),
        agent.clone(),
        Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
        None,
    )
    .unwrap();
    dispatch(command(), &client).await.unwrap();
    let human_client = BuzzClient::new(url.clone(), human, None, None).unwrap();
    assert!(dispatch(command(), &human_client).await.is_err());
    let other = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &other.public_key(), "").unwrap();
    let unaddressed = BuzzClient::new(
        url,
        other,
        Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
        None,
    )
    .unwrap();
    assert!(dispatch(command(), &unaddressed).await.is_err());
    let events = writes.lock().unwrap();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.pubkey, agent.public_key());
    assert_eq!(
        buzz_sdk::sharing::task::scope(
            event,
            colleague.public_key(),
            nostr::Timestamp::now().as_secs()
        )
        .unwrap(),
        buzz_sdk::sharing::task::Scope {
            channel,
            root: source.id
        }
    );
    let origin = buzz_sdk::sharing::task::origin(event).unwrap().unwrap();
    assert_eq!(origin.request, source.id);
    assert_eq!(origin.agent, agent.public_key());
    assert_eq!(origin.parent, source.id);
    server.abort();
}

#[tokio::test]
async fn share_and_unshare_publish_signed_scoped_heads_after_owner_verification() {
    let owner = Keys::generate();
    let agent = Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let profile = EventBuilder::new(Kind::Metadata, "{}")
        .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
        .sign_with_keys(&agent)
        .unwrap();
    let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
    let app = Router::new()
        .route("/query", post(move |Json(filter): Json<Vec<serde_json::Value>>| {
            let profile = profile.clone();
            async move {
                // The current grant head is read before a write: none yet.
                if filter[0]["kinds"] == json!([30180]) {
                    return Json(Vec::new());
                }
                assert_eq!(filter[0]["kinds"], json!([0]));
                assert_eq!(filter[0]["authors"], json!([profile.pubkey]));
                Json(vec![profile])
            }
        }))
        .route("/events", post(|State(writes): State<Arc<Mutex<Vec<Event>>>>, Json(event): Json<Event>| async move {
            assert!(event.verify().is_ok());
            let id = event.id;
            writes.lock().unwrap().push(event);
            Json(json!({"event_id":id, "accepted":true, "message":""}))
        })).with_state(writes.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url.clone(), owner.clone(), None, None).unwrap();
    for command in [
        AgentsCmd::Share {
            agent: agent.public_key().to_hex(),
            channel,
        },
        AgentsCmd::Unshare {
            agent: agent.public_key().to_hex(),
            channel,
        },
    ] {
        dispatch(command, &client).await.unwrap();
    }
    let denied = BuzzClient::new(url, Keys::generate(), None, None).unwrap();
    assert!(dispatch(
        AgentsCmd::Share {
            agent: agent.public_key().to_hex(),
            channel
        },
        &denied
    )
    .await
    .is_err());
    let events = writes.lock().unwrap();
    assert_eq!(events.len(), 2, "a non-owner must never publish a grant");
    for (event, enabled) in events.iter().zip([true, false]) {
        let grant = buzz_sdk::sharing::Grant::parse(event).unwrap();
        assert_eq!(event.pubkey, owner.public_key());
        assert_eq!(grant.enabled, enabled);
        assert_eq!(grant.channel, channel);
        assert_eq!(grant.agent, agent.public_key());
    }
    server.abort();
}

#[tokio::test]
async fn return_answers_only_the_delegation_and_never_a_result_or_human_mention() {
    let owner = Keys::generate();
    let (coordinator, worker, human) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = uuid::Uuid::new_v4();
    let request = EventBuilder::new(Kind::Custom(9), "ship it")
        .tag(nostr::Tag::parse(["h".to_owned(), channel.to_string()]).unwrap())
        .tag(nostr::Tag::public_key(coordinator.public_key()))
        .sign_with_keys(&human)
        .unwrap();
    let now = nostr::Timestamp::now().as_secs();
    let handoff = buzz_sdk::sharing::task::handoff(
        &request,
        coordinator.public_key(),
        worker.public_key(),
        "build the price feed",
        now,
    )
    .unwrap()
    .sign_with_keys(&coordinator)
    .unwrap();
    let mention = EventBuilder::new(Kind::Custom(9), "@worker hi")
        .tag(nostr::Tag::parse(["h".to_owned(), channel.to_string()]).unwrap())
        .tag(nostr::Tag::public_key(worker.public_key()))
        .sign_with_keys(&human)
        .unwrap();
    let delegated = buzz_sdk::sharing::task::handoff(
        &mention,
        worker.public_key(),
        coordinator.public_key(),
        "check",
        now,
    )
    .unwrap()
    .sign_with_keys(&worker)
    .unwrap();
    let completed = buzz_sdk::sharing::task::complete(
        &delegated,
        coordinator.public_key(),
        "checked",
        buzz_sdk::sharing::task::Completion::Reported,
        true,
        now,
    )
    .unwrap()
    .sign_with_keys(&coordinator)
    .unwrap();
    let known = vec![handoff.clone(), mention.clone(), completed.clone()];
    let writes = Arc::new(Mutex::new(Vec::<Event>::new()));
    let app = Router::new()
        .route("/query", post(move |Json(filters): Json<Vec<serde_json::Value>>| {
            let known = known.clone();
            async move {
                let id = filters[0]["ids"][0].as_str().unwrap().to_owned();
                Json(known.into_iter().filter(|e| e.id.to_hex() == id).collect::<Vec<_>>())
            }
        }))
        .route("/events", post(|State(writes): State<Arc<Mutex<Vec<Event>>>>, Json(event): Json<Event>| async move {
            event.verify().unwrap();
            let id = event.id;
            writes.lock().unwrap().push(event);
            Json(json!({"event_id":id,"accepted":true,"message":""}))
        })).with_state(writes.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &worker.public_key(), "").unwrap();
    let client = BuzzClient::new(
        url,
        worker.clone(),
        Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
        None,
    )
    .unwrap();
    let back = |from: &Event| AgentsCmd::Return {
        urgent: false,
        from: from.id.to_hex(),
        message: Some("price feed merged".into()),
        job: None,
    };
    dispatch(back(&handoff), &client).await.unwrap();
    assert!(dispatch(back(&mention), &client).await.is_err());
    assert!(dispatch(back(&completed), &client).await.is_err());
    let events = writes.lock().unwrap();
    assert_eq!(events.len(), 1, "only the incoming handoff gets a return");
    let result = &events[0];
    assert_eq!(result.pubkey, worker.public_key());
    // Addressed to the coordinator, as the reply to its handoff.
    buzz_sdk::sharing::task::scope(result, coordinator.public_key(), now + 1).unwrap();
    let origin = buzz_sdk::sharing::task::origin(result).unwrap().unwrap();
    assert_eq!(origin.request, request.id);
    assert_eq!(origin.agent, coordinator.public_key());
    assert_eq!(origin.parent, handoff.id);
    assert_eq!(
        buzz_sdk::sharing::task::completion(result).unwrap(),
        Some((buzz_sdk::sharing::task::Completion::Reported, false))
    );
    server.abort();
}

#[tokio::test]
async fn sharing_resolves_owner_and_live_gateway_without_hiding_explicit_mismatches() {
    let (owner, agent, gateway, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let channel = uuid::Uuid::new_v4();
    let now = nostr::Timestamp::now().as_secs();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let profile = EventBuilder::new(Kind::Metadata, "{}")
        .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
        .sign_with_keys(&agent)
        .unwrap();
    let delegation = buzz_sdk::gateway::Delegation::grant(gateway.public_key(), now + 3600, now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let grant = buzz_sdk::sharing::Grant::builder(agent.public_key(), channel, true)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let fixtures = Arc::new(Mutex::new(vec![
        profile,
        delegation,
        EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(&gateway)
            .unwrap(),
        grant,
    ]));
    let captured = fixtures.clone();
    let app = Router::new().route(
        "/query",
        post(move |Json(filters): Json<Vec<serde_json::Value>>| {
            let events = captured.clone();
            async move {
                assert_eq!(filters[0]["consistency"], "strong");
                let filter: nostr::Filter = serde_json::from_value(filters[0].clone()).unwrap();
                let matches: Vec<Event> = events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| {
                        filter.match_event(event, nostr::filter::MatchEventOptions::default())
                    })
                    .cloned()
                    .collect();
                Json(matches)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url, gateway.clone(), None, None).unwrap();
    for (requested, expected, resolution, count) in [
        (None, owner.public_key(), "agent_profile", 1),
        (
            Some(owner.public_key().to_hex()),
            owner.public_key(),
            "explicit_owner",
            1,
        ),
        (
            Some(gateway.public_key().to_hex()),
            owner.public_key(),
            "delegated_gateway",
            1,
        ),
        (
            Some(stranger.public_key().to_hex()),
            stranger.public_key(),
            "explicit_owner_mismatch",
            0,
        ),
    ] {
        let output = sharing_read::read(
            &client,
            &agent.public_key().to_hex(),
            channel,
            requested.as_deref(),
        )
        .await
        .unwrap();
        assert_eq!(output["query_owner"], json!(expected));
        assert_eq!(output["resolved_owner"], json!(owner.public_key()));
        assert_eq!(output["signing_key"], json!(gateway.public_key()));
        assert_eq!(output["requested_owner"], json!(requested));
        assert_eq!(output["owner_resolution"], resolution);
        assert_eq!(output["grants"].as_array().unwrap().len(), count);
        assert_eq!(output["warning"].is_string(), count == 0);
    }
    // A revoked gateway remains an explicit mismatched query, never a live delegation.
    fixtures.lock().unwrap().push(
        buzz_sdk::gateway::Delegation::revoke(gateway.public_key(), now + 1)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
    );
    let output = sharing_read::read(
        &client,
        &agent.public_key().to_hex(),
        channel,
        Some(&gateway.public_key().to_hex()),
    )
    .await
    .unwrap();
    assert_eq!(output["owner_resolution"], "explicit_owner_mismatch");
    fixtures
        .lock()
        .unwrap()
        .retain(|event| event.pubkey != agent.public_key());
    assert!(
        sharing_read::read(&client, &agent.public_key().to_hex(), channel, None)
            .await
            .is_err()
    );
    server.abort();
}

#[test]
fn handoff_receipts_require_signed_exact_target_thread_trigger_and_status() {
    let sender = Keys::generate();
    let worker = Keys::generate();
    let other = Keys::generate();
    let channel = uuid::Uuid::new_v4().to_string();
    let root = EventBuilder::new(Kind::Custom(9), "task")
        .tag(nostr::Tag::parse(["h", &channel]).unwrap())
        .tag(nostr::Tag::public_key(sender.public_key()))
        .sign_with_keys(&other)
        .unwrap();
    let event = buzz_sdk::sharing::task::handoff(
        &root,
        sender.public_key(),
        worker.public_key(),
        "review",
        nostr::Timestamp::now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&sender)
    .unwrap();
    let receipt = |signer: &Keys, thread: nostr::EventId, id: nostr::EventId, status: &str| {
        let reply = EventBuilder::new(Kind::Custom(9), "untrusted prose")
            .tag(nostr::Tag::parse(["h", &channel]).unwrap())
            .tag(nostr::Tag::parse(["e", &thread.to_hex(), "", "root"]).unwrap())
            .tag(nostr::Tag::parse(["e", &id.to_hex(), "", "reply"]).unwrap())
            .tag(nostr::Tag::parse(["buzz-handoff-status", status]).unwrap())
            .sign_with_keys(signer)
            .unwrap();
        outcome(&reply, &event, worker.public_key())
    };
    for status in ["failed", "refused", "picked_up", "unknown"] {
        assert_eq!(
            receipt(&worker, root.id, event.id, status).as_deref(),
            Some(status)
        );
        assert_eq!(receipt(&other, root.id, event.id, status), None);
        assert_eq!(receipt(&worker, root.id, root.id, status), None);
        assert_eq!(receipt(&worker, event.id, event.id, status), None);
    }
    assert_eq!(receipt(&worker, root.id, event.id, "posted"), None);
}
