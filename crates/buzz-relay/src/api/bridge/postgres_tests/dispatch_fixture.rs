//! Private paired test. No client credentials inherited by the child.
use super::*;
use buzz_core::dispatch::{DispatchRequest, DispatchScope};
use buzz_db::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_sdk::gateway::{Delegation, Permission};
use serde_json::{json, Value};
use uuid::Uuid;

async fn post(
    state: &Arc<crate::state::AppState>,
    host: &str,
    key: &Keys,
    mut body: Value,
    expected: u16,
) -> Value {
    let event = if body.get("action").is_some() {
        let mut at = nostr::Timestamp::now();
        if let Some(created) = body["action"]["reserve"]["grant_created"].as_u64() {
            at = nostr::Timestamp::from(created);
            body["nonce"] = json!(Uuid::nil());
        } else {
            body["nonce"] = json!(Uuid::new_v4());
        }
        let req: DispatchRequest = serde_json::from_value(body).unwrap();
        req.builder()
            .unwrap()
            .custom_created_at(at)
            .sign_with_keys(key)
            .unwrap()
    } else {
        serde_json::from_value(body).unwrap()
    };
    let bytes = serde_json::to_vec(&event).unwrap();
    let path = "/events";
    let headers = make_nip98_headers(key, &format!("http://{host}{path}"), "POST", &bytes);
    let (status, _, data) =
        oneshot_request_full(state.clone(), "POST", path, host, headers.clone(), &bytes).await;
    assert_eq!(
        status.as_u16(),
        expected,
        "event kind {}",
        event.kind.as_u16()
    );
    if expected != 200 {
        return Value::Null;
    }
    assert_ne!(
        oneshot_request(state.clone(), "POST", path, host, headers, &bytes)
            .await
            .as_u16(),
        200
    );
    let ack: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(ack["accepted"], true);
    assert_eq!(ack["event_id"], event.id.to_hex());
    if event.kind.as_u16() == 9 {
        return Value::Null;
    }
    serde_json::from_str(ack["message"].as_str().unwrap()).unwrap()
}

mod external_infra_dispatch {
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires loopback network, disposable PostgreSQL, Redis, Buzz CLI and OrderUp test binary"]
    async fn paired_order_up() {
        super::exercise(true).await;
    }
}

// PostgreSQL and Redis only, so CI's PostgreSQL lane discovers and runs it.
mod delegated_channel_access_postgres_tests {
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires disposable PostgreSQL and Redis"]
    async fn delegated_channel_access_and_signed_reservations() {
        super::exercise(false).await;
    }
}

async fn exercise(paired: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let mut state = bridge_handler_test_state().await.unwrap();
    let app = Arc::get_mut(&mut state).unwrap();
    app.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        app.redis_pool.clone(),
    ));
    let cfg = Arc::make_mut(&mut app.config);
    cfg.relay_url = format!("ws://{host}");
    cfg.dispatch_scopes.clear();
    cfg.require_relay_membership = true;
    let db = &app.db;
    // The paired run brings an empty database. CI's PostgreSQL lane clones one
    // that already has the schema, where migrating again fails.
    if paired {
        buzz_db::migration::run_migrations(db.pool()).await.unwrap();
    }
    let community = db.ensure_configured_community(&host).await.unwrap().id;
    let mut pairs = Vec::new();
    for n in 0..2 {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        for key in [&owner, &gateway] {
            let membership = db
                .add_relay_member(
                    community,
                    &key.public_key().to_hex(),
                    "member",
                    None,
                    &app.relay_keypair,
                )
                .await
                .unwrap();
            assert!(membership.outcome);
        }
        let channel = Uuid::new_v4();
        let now = nostr::Timestamp::now().as_secs();
        let grant = Delegation::grant_with(
            gateway.public_key(),
            now + 900,
            now,
            Permission::ALL.into_iter().collect(),
        )
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
        db.replace_parameterized_event(community, &grant, &gateway.public_key().to_hex(), None)
            .await
            .unwrap();
        db.create_channel_with_id(
            community,
            channel,
            &format!("dispatch-{n}"),
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &owner.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap();
        db.add_member(
            community,
            channel,
            &gateway.public_key().to_bytes(),
            MemberRole::Member,
            Some(&owner.public_key().to_bytes()),
        )
        .await
        .unwrap();
        let scope = DispatchScope {
            community: *community.as_uuid(),
            destination: Uuid::new_v4(),
            owner_key: owner.public_key(),
            gateway: gateway.public_key(),
            channel,
            owner: "operator".into(),
            target: "demo".into(),
            repository: "example/demo".into(),
        };
        let tag = Tag::parse(["h", &channel.to_string()]).unwrap();
        let root = EventBuilder::new(Kind::Custom(9), "synthetic")
            .tag(tag.clone())
            .sign_with_keys(&owner)
            .unwrap();

        let task = json!({"operation":"order-up.enqueue.v1","channel":channel,"root":root.id,"owner":"operator","target":"demo","repository":"example/demo","title":"Synthetic task","instructions":"Exercise the native admission fixture only."});
        let event = EventBuilder::new(Kind::Custom(9), task.to_string())
            .tags([
                tag,
                Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();

        let req = json!({"scope":scope,"root":root.id,"handoff_id":event.id,"delivery_id":null,
            "action":{"reserve":{"grant_created":now,"grant_id":grant.id,"result_read":true}}});
        pairs.push((owner, gateway, scope, req, root, event));
    }
    cfg.require_auth_token = false;
    cfg.allow_nip_oa_auth = true;
    for (owner, _, _, _, root, event) in &pairs {
        post(&state, &host, owner, json!(root), 200).await;
        post(&state, &host, owner, json!(event), 200).await;
    }
    let (owner, _, _, req, _, _) = &pairs[0];
    post(&state, &host, owner, req.clone(), 403).await;
    Arc::make_mut(&mut Arc::make_mut(&mut state).config).dispatch_scopes =
        pairs.iter().map(|p| p.2.clone()).collect();
    let mut body = req.clone();
    body["nonce"] = json!(Uuid::nil());
    let command: DispatchRequest = serde_json::from_value(body).unwrap();
    let bytes =
        serde_json::to_vec(&command.builder().unwrap().sign_with_keys(owner).unwrap()).unwrap();
    let mut dev = axum::http::HeaderMap::new();
    dev.insert("x-pubkey", owner.public_key().to_hex().parse().unwrap());
    let proof = EventBuilder::new(Kind::HttpAuth, "")
        .tags([
            Tag::parse(["u", &format!("http://{host}/events")]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
        ])
        .sign_with_keys(owner)
        .unwrap();
    for headers in [
        dev,
        nip98_auth_headers(&serde_json::to_string(&proof).unwrap()),
    ] {
        assert_eq!(
            oneshot_request(state.clone(), "POST", "/events", &host, headers, &bytes)
                .await
                .as_u16(),
            403
        );
    }
    // Strict proof precedes membership side effects. Use a fresh synthetic
    // agent and a live owner tag so the positive control creates the link.
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
    let url = format!("http://{host}/events");
    let agent_event = command.builder().unwrap().sign_with_keys(&agent).unwrap();
    let agent_body = serde_json::to_vec(&agent_event).unwrap();
    let unbound = EventBuilder::new(Kind::HttpAuth, "")
        .tags([
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
        ])
        .sign_with_keys(&agent)
        .unwrap();
    for bound in [false, true] {
        let mut headers = if bound {
            make_nip98_headers(&agent, &url, "POST", &agent_body)
        } else {
            nip98_auth_headers(&serde_json::to_string(&unbound).unwrap())
        };
        headers.insert("x-auth-tag", auth.parse().unwrap());
        // This signer cannot reserve the owner's intent in either case.
        assert_eq!(
            oneshot_request(
                state.clone(),
                "POST",
                "/events",
                &host,
                headers,
                &agent_body
            )
            .await
            .as_u16(),
            403
        );
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM users WHERE community_id=$1 AND pubkey=$2)",
        )
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .fetch_one(state.db.pool())
        .await
        .unwrap();
        assert_eq!(exists, bound);
        assert_eq!(
            state
                .db
                .is_agent_owner(
                    community,
                    agent.public_key().as_bytes(),
                    owner.public_key().as_bytes()
                )
                .await
                .unwrap(),
            bound
        );
    }
    let marks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM parameterized_event_watermarks WHERE community_id=$1 AND kind=$2",
    )
    .bind(community.as_uuid())
    .bind(buzz_core::kind::KIND_DISPATCH_CONTROL as i32)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(marks, 0);
    if !paired {
        for (i, (owner, gateway, scope, _, _, _)) in pairs.iter().enumerate() {
            delegated_channel_access(
                &state,
                &host,
                gateway,
                &pairs[1 - i].0,
                scope.channel,
                false,
            )
            .await;
            delegated_channel_access(&state, &host, gateway, owner, pairs[1 - i].2.channel, false)
                .await;
            delegated_channel_access(&state, &host, gateway, owner, scope.channel, true).await;
            delegated_channel_access(&state, &host, &pairs[1 - i].1, owner, scope.channel, false)
                .await;
        }
    }
    let router = crate::router::build_router(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    if let Ok(binary) = std::env::var("TEST_DISPATCH_CLIENT") {
        let status = tokio::process::Command::new(binary)
            .env_clear()
            .env("TEST_DISPATCH_ADDR", &host)
            .args(["--ignored", "--exact", "dispatch_requires_transport_proof"])
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }
    for (i, (owner, gateway, scope, req, _, _)) in pairs.iter().enumerate() {
        let other = &pairs[1 - i];
        let mut check = req.clone();
        check["action"] = json!("original");
        post(&state, &host, gateway, check.clone(), 403).await;
        post(&state, &host, gateway, req.clone(), 403).await;
        post(&state, &host, &other.0, req.clone(), 403).await;
        let receipt = post(&state, &host, owner, req.clone(), 200).await;
        assert_eq!(
            receipt["delivery_id"],
            post(&state, &host, owner, req.clone(), 200).await["delivery_id"]
        );
        post(&state, &host, &other.1, check.clone(), 403).await;
        let mut mismatch = check.clone();
        mismatch["scope"]["destination"] = json!(other.2.destination);
        post(&state, &host, gateway, mismatch, 403).await;
        if !paired {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(std::env::var("ORDER_UP_TEST_BIN").unwrap());
        child
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("BUZZ_RELAY_URL", format!("http://{host}"))
            .env("BUZZ_PRIVATE_KEY", gateway.secret_key().to_secret_hex())
            .env("TEST_BUZZ_BIN", std::env::var("TEST_BUZZ_BIN").unwrap())
            .env(
                "ORDER_UP_DISPATCH_SCOPE",
                serde_json::to_string(scope).unwrap(),
            )
            .env("TEST_INTENT", req.to_string())
            .env("TEST_POSITIVE", i.to_string())
            .args(["--ignored", "--nocapture", "paired_controller"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = child.spawn().unwrap();
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        for action in ["revoke_dispatch", "revoke_read"] {
            loop {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(90), lines.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .expect("controller stopped early");
                if line.ends_with(action) {
                    break;
                }
            }
            check["action"] = json!(action);
            post(&state, &host, owner, check.clone(), 200).await;
            post(&state, &host, owner, req.clone(), 403).await;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .await
                .unwrap();
        }
        assert!(child.wait().await.unwrap().success());
    }
    // No control event can be found by channel history or full-text search.
    let visible: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2")
            .bind(community.as_uuid())
            .bind(buzz_core::kind::KIND_DISPATCH_CONTROL as i32)
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert_eq!(visible, 0);
    let marks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM parameterized_event_watermarks WHERE community_id=$1 AND kind=$2",
    )
    .bind(community.as_uuid())
    .bind(buzz_core::kind::KIND_DISPATCH_CONTROL as i32)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(marks, if paired { 8 } else { 2 });
    if !paired {
        delegated_channel_access_follows_roles_and_grant(&state, &host, community, &pairs[0]).await;
    }
    server.abort();
}

/// One signed `/channels/delegated-access` call. An allowed read echoes only the
/// decision; a refusal is a bodiless 403.
async fn delegated_channel_access(
    state: &Arc<crate::state::AppState>,
    host: &str,
    key: &Keys,
    owner: &Keys,
    channel: Uuid,
    allowed: bool,
) {
    let path = "/channels/delegated-access";
    let request = Uuid::new_v4();
    let bytes = serde_json::to_vec(&json!({
        "owner":owner.public_key(),"channel":channel,"request":request
    }))
    .unwrap();
    let headers = make_nip98_headers(key, &format!("http://{host}{path}"), "POST", &bytes);
    let (status, response_headers, data) =
        oneshot_request_full(state.clone(), "POST", path, host, headers, &bytes).await;
    if allowed {
        assert_eq!(status.as_u16(), 200);
        assert_eq!(response_headers["cache-control"], "no-store");
        let mut extended = serde_json::from_slice::<Value>(&bytes).unwrap();
        extended["gateway"] = json!(key.public_key());
        let duplicate = format!(
            r#"{{"request":"{request}",{}"#,
            &std::str::from_utf8(&bytes).unwrap()[1..]
        );
        for extra in [
            serde_json::to_vec(&extended).unwrap(),
            serde_json::to_vec(&json!([owner.public_key(), channel, request])).unwrap(),
            duplicate.into_bytes(),
        ] {
            let signed = make_nip98_headers(key, &format!("http://{host}{path}"), "POST", &extra);
            let (rejected, _, _) =
                oneshot_request_full(state.clone(), "POST", path, host, signed, &extra).await;
            assert_eq!(rejected.as_u16(), 400);
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&data).unwrap(),
            json!({
                "owner":owner.public_key(),"gateway":key.public_key(),
                "channel":channel,"request":request,"allowed":true
            })
        );
    } else {
        assert_eq!(status.as_u16(), 403);
        assert!(data.is_empty());
    }
}

/// Every read rechecks both posting roles and the live grant over HTTP:
/// a demotion, a removal or a revocation refuses the next read, and only a
/// restored role or a newer signed grant allows it again.
async fn delegated_channel_access_follows_roles_and_grant(
    state: &Arc<crate::state::AppState>,
    host: &str,
    community: buzz_core::CommunityId,
    (owner, gateway, scope, req, _, _): &(
        Keys,
        Keys,
        DispatchScope,
        Value,
        nostr::Event,
        nostr::Event,
    ),
) {
    let read =
        |allowed| delegated_channel_access(state, host, gateway, owner, scope.channel, allowed);
    // Set one seat's role and whether it has left the channel.
    let seat = |key: &Keys, role: &'static str, removed: bool| {
        let key = key.public_key().to_bytes();
        async move {
            sqlx::query(
                "UPDATE channel_members SET role = $4::member_role,
                 removed_at = CASE WHEN $5 THEN now() END
                 WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
            )
            .bind(community.as_uuid())
            .bind(scope.channel)
            .bind(key.as_slice())
            .bind(role)
            .bind(removed)
            .execute(state.db.pool())
            .await
            .unwrap();
        }
    };
    read(true).await;
    for (key, role) in [(owner, "owner"), (gateway, "member")] {
        for (changed, removed) in [("guest", false), (role, true)] {
            seat(key, changed, removed).await;
            read(false).await;
            seat(key, role, false).await;
            read(true).await;
        }
    }
    seat(owner, "bot", false).await;
    read(false).await;
    seat(owner, "owner", false).await;
    // Signed replacements newer than the fixture grant; no wall-clock sleeps.
    let created = req["action"]["reserve"]["grant_created"].as_u64().unwrap();
    let gateway_key = gateway.public_key();
    for (event, allowed) in [
        (Delegation::revoke(gateway_key, created + 1), false),
        (
            Delegation::grant_with(
                gateway_key,
                created + 900,
                created + 2,
                Permission::ALL.into_iter().collect(),
            ),
            true,
        ),
    ] {
        let event = event.unwrap().sign_with_keys(owner).unwrap();
        state
            .db
            .replace_parameterized_event(community, &event, &gateway_key.to_hex(), None)
            .await
            .unwrap();
        read(allowed).await;
    }
}
