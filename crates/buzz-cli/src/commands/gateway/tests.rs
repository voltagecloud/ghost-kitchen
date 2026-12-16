use super::*;
use axum::{extract::State, routing::post, Json, Router};
use nostr::{EventBuilder, Keys, Kind};
use std::sync::{Arc, Mutex};
type RevokeFixture = Arc<Mutex<(Event, Vec<Event>)>>;

#[tokio::test]
async fn grant_revoke_and_regrant_replace_heads_and_refuse_agent_credentials() {
    let owner = Keys::generate();
    let gateway = Keys::generate();
    let heads = Arc::new(Mutex::new(Vec::<Event>::new()));
    let app = Router::new()
        .route(
            "/query",
            post(
                |State(heads): State<Arc<Mutex<Vec<Event>>>>,
                 Json(filters): Json<serde_json::Value>| async move {
                    assert_eq!(filters[0]["consistency"], json!("strong"));
                    assert_eq!(
                        filters[0]["kinds"],
                        json!([buzz_sdk::kind::KIND_AGENT_GATEWAY_DELEGATION])
                    );
                    assert_eq!(filters[0]["limit"], json!(1));
                    let coordinate = filters[0]["#d"]
                        .as_array()
                        .filter(|values| values.len() == 1)
                        .map(|values| values[0].clone())
                        .expect("one gateway coordinate");
                    Json(
                        heads
                            .lock()
                            .unwrap()
                            .iter()
                            .rev()
                            // Match an honest relay's author and coordinate filter
                            // for grant heads; metadata is an intentionally
                            // corrupt response below.
                            .find(|head| {
                                head.kind == Kind::Metadata
                                    || (filters[0]["authors"] == json!([head.pubkey])
                                        && head.tags.iter().any(|tag| {
                                            tag.as_slice().first().map(String::as_str) == Some("d")
                                                && tag.as_slice().get(1).map(|v| json!(v))
                                                    == Some(coordinate.clone())
                                        }))
                            })
                            .cloned()
                            .into_iter()
                            .collect::<Vec<_>>(),
                    )
                },
            ),
        )
        .route(
            "/events",
            post(
                |State(heads): State<Arc<Mutex<Vec<Event>>>>, Json(event): Json<Event>| async move {
                    event.verify().unwrap();
                    let id = event.id;
                    heads.lock().unwrap().push(event);
                    Json(json!({"event_id":id,"accepted":true,"message":""}))
                },
            ),
        )
        .with_state(heads.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BuzzClient::new(url.clone(), owner.clone(), None, None).unwrap();
    let grant_with = |permissions: Vec<PermissionArg>| GatewayCmd::Grant {
        pubkey: gateway.public_key().to_hex(),
        expires: "2w".into(),
        permissions,
    };
    let grant = || grant_with(Vec::new());
    dispatch(grant(), &client).await.unwrap();
    dispatch(
        GatewayCmd::Revoke {
            pubkey: gateway.public_key().to_hex(),
        },
        &client,
    )
    .await
    .unwrap();
    dispatch(grant(), &client).await.unwrap();
    {
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 3);
        for (event, enabled) in heads.iter().zip([true, false, true]) {
            assert_eq!(event.pubkey, owner.public_key());
            assert_eq!(Delegation::parse(event).unwrap().0.enabled, enabled);
        }
        assert!(heads[0].created_at < heads[1].created_at);
        assert!(heads[1].created_at < heads[2].created_at);
    }
    // A newer head for another gateway is outside this coordinate: the
    // replacement time comes from this gateway's own head.
    let other = Keys::generate();
    let newer = heads.lock().unwrap()[2].created_at.as_secs() + 1;
    heads.lock().unwrap().push(
        Delegation::grant(other.public_key(), newer + 3_600, newer)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
    );
    dispatch(grant(), &client).await.unwrap();
    {
        let heads = heads.lock().unwrap();
        let (renewed, _) = Delegation::parse(heads.last().unwrap()).unwrap();
        assert_eq!(renewed.gateway, gateway.public_key());
        assert!(renewed.enabled);
    }
    // Permissions are explicit; a grant without the option keeps the current
    // head's, `none` clears them, and a revocation leaves none to keep.
    let latest = |heads: &std::sync::Mutex<Vec<Event>>| {
        Permissions::from_tags(heads.lock().unwrap().last().unwrap())
    };
    dispatch(
        grant_with(vec![
            PermissionArg::ChannelCreate,
            PermissionArg::ChannelMembers,
        ]),
        &client,
    )
    .await
    .unwrap();
    let chosen = Permissions::NONE
        .with(Permission::ChannelCreate)
        .with(Permission::ChannelMembers);
    assert_eq!(latest(&heads), chosen);
    dispatch(grant(), &client).await.unwrap();
    assert_eq!(
        latest(&heads),
        chosen,
        "a plain renewal keeps the owner's choice"
    );
    assert!(dispatch(
        grant_with(vec![PermissionArg::None, PermissionArg::ChannelAdmins]),
        &client
    )
    .await
    .is_err());
    dispatch(grant_with(vec![PermissionArg::None]), &client)
        .await
        .unwrap();
    assert_eq!(latest(&heads), Permissions::NONE);
    dispatch(grant_with(vec![PermissionArg::ChannelAdmins]), &client)
        .await
        .unwrap();
    dispatch(
        GatewayCmd::Revoke {
            pubkey: gateway.public_key().to_hex(),
        },
        &client,
    )
    .await
    .unwrap();
    dispatch(grant(), &client).await.unwrap();
    assert_eq!(
        latest(&heads),
        Permissions::NONE,
        "revocation ends every permission"
    );
    for expires in ["0d", "91d", "18446744073709551615d", "forever"] {
        assert!(dispatch(
            GatewayCmd::Grant {
                pubkey: gateway.public_key().to_hex(),
                expires: expires.into(),
                permissions: Vec::new(),
            },
            &client
        )
        .await
        .is_err());
    }
    assert!(dispatch(
        GatewayCmd::Grant {
            pubkey: owner.public_key().to_hex(),
            expires: "1d".into(),
            permissions: Vec::new(),
        },
        &client
    )
    .await
    .is_err());
    let agent = Keys::generate();
    let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let agent_client = BuzzClient::new(
        url,
        agent,
        Some(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()),
        None,
    )
    .unwrap();
    assert!(dispatch(grant(), &agent_client).await.is_err());
    // A verified but unrelated head must not influence the replacement time.
    heads.lock().unwrap().clear();
    heads.lock().unwrap().push(
        EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(&owner)
            .unwrap(),
    );
    assert!(dispatch(grant(), &client).await.is_err());
    // A future head must fail visibly instead of accepting a dominated revoke.
    let future = Timestamp::now().as_secs() + 120;
    heads.lock().unwrap().clear();
    heads.lock().unwrap().push(
        Delegation::grant(gateway.public_key(), future + 3_600, future)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap(),
    );
    assert!(matches!(
        dispatch(
            GatewayCmd::Revoke {
                pubkey: gateway.public_key().to_hex()
            },
            &client
        )
        .await,
        Err(CliError::Conflict(_))
    ));
    assert_eq!(
        heads.lock().unwrap().len(),
        1,
        "no misleading revocation was published"
    );
    server.abort();
}

#[tokio::test]
async fn revoke_rereads_and_resigns_after_a_faster_renewal_wins() {
    let owner = Keys::generate();
    let gateway = Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    let old = Delegation::grant(gateway, now + 3600, now)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let ahead = Delegation::grant(gateway, now + 3660, now + 60)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let state = Arc::new(Mutex::new((old, Vec::<Event>::new())));
    let raced = ahead.clone();
    let app = Router::new()
        .route("/query", post(|State(state): State<RevokeFixture>| async move {
            Json(vec![state.lock().unwrap().0.clone()])
        }))
        .route("/events", post(move |State(state): State<RevokeFixture>, Json(event): Json<Event>| {
            let raced = raced.clone();
            async move {
                event.verify().unwrap();
                assert!(!Delegation::parse(&event).unwrap().0.enabled);
                let mut state = state.lock().unwrap();
                state.1.push(event.clone());
                if state.1.len() == 1 {
                    state.0 = raced;
                    Json(json!({"event_id":event.id,"accepted":false,"message":buzz_sdk::gateway::REVOKE_CONFLICT}))
                } else {
                    assert!(event.created_at >= state.0.created_at);
                    state.0 = event.clone();
                    Json(json!({"event_id":event.id,"accepted":true,"message":""}))
                }
            }
        })).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BuzzClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        owner,
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    revoke(&client, gateway).await.unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.1.len(), 2);
    assert!(state.1[0].created_at < ahead.created_at);
    assert!(state.1[1].created_at >= ahead.created_at);
    assert_eq!(timestamp_after_head(&ahead, now, true).unwrap(), now + 60);
    assert!(timestamp_after_head(&ahead, now, false).is_err());
    assert_ne!(state.1[0].id, state.1[1].id);
    server.abort();
}

#[tokio::test]
async fn revoke_samples_clock_after_the_strong_read_crosses_skew_boundary() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let owner = Keys::generate();
    let gateway = Keys::generate().public_key();
    let now = 1_800_000_000;
    let head = Delegation::grant(gateway, now + 61 + 3600, now + 61)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    let read = Arc::new(AtomicBool::new(false));
    let observed = read.clone();
    let app = Router::new().route(
        "/query",
        post(move || {
            let head = head.clone();
            let observed = observed.clone();
            async move {
                observed.store(true, Ordering::SeqCst);
                Json(vec![head])
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BuzzClient::new(
        format!("http://{}", listener.local_addr().unwrap()),
        owner,
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let selected = next_timestamp(
        &client,
        gateway,
        || {
            assert!(
                read.load(Ordering::SeqCst),
                "sample the signing clock after reading"
            );
            now + 2
        },
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        selected,
        now + 62,
        "a newer revocation now fits the skew bound"
    );
    server.abort();
}
