//! Delegated channel access over HTTP, against PostgreSQL and Redis.
use std::sync::Arc;

use super::postgres_tests::{bridge_handler_test_state, make_nip98_headers, oneshot_request_full};
use buzz_db::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_sdk::gateway::{Delegation, Permission};
use nostr::Keys;
use serde_json::{json, Value};
use uuid::Uuid;

/// One owner, their delegate, and a private channel both can post in.
struct Seat {
    owner: Keys,
    delegate: Keys,
    channel: Uuid,
    granted_at: u64,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires disposable PostgreSQL and Redis"]
async fn delegated_channel_access_requires_both_seats_and_a_live_grant() {
    let host = format!("delegated-{}.test", Uuid::new_v4());
    let mut state = bridge_handler_test_state().await.unwrap();
    let app = Arc::get_mut(&mut state).unwrap();
    app.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        app.redis_pool.clone(),
    ));
    let cfg = Arc::make_mut(&mut app.config);
    cfg.relay_url = format!("ws://{host}");
    cfg.require_relay_membership = true;
    let community = app.db.ensure_configured_community(&host).await.unwrap().id;
    let seats = [
        seat_delegate(&state, community, "delegated-0").await,
        seat_delegate(&state, community, "delegated-1").await,
    ];
    for (i, seat) in seats.iter().enumerate() {
        let other = &seats[1 - i];
        for (key, owner, channel, allowed) in [
            (&seat.delegate, &other.owner, seat.channel, false),
            (&seat.delegate, &seat.owner, other.channel, false),
            (&seat.delegate, &seat.owner, seat.channel, true),
            (&other.delegate, &seat.owner, seat.channel, false),
        ] {
            delegated_channel_access(&state, &host, key, owner, channel, allowed).await;
        }
    }
    delegated_channel_access_follows_roles_and_grant(&state, &host, community, &seats[0]).await;
}

async fn seat_delegate(
    state: &Arc<crate::state::AppState>,
    community: buzz_core::CommunityId,
    name: &str,
) -> Seat {
    let db = &state.db;
    let owner = Keys::generate();
    let delegate = Keys::generate();
    for key in [&owner, &delegate] {
        let membership = db
            .add_relay_member(
                community,
                &key.public_key().to_hex(),
                "member",
                None,
                &state.relay_keypair,
            )
            .await
            .unwrap();
        assert!(membership.outcome);
    }
    let now = nostr::Timestamp::now().as_secs();
    let grant = Delegation::grant_with(
        delegate.public_key(),
        now + 900,
        now,
        Permission::ALL.into_iter().collect(),
    )
    .unwrap()
    .sign_with_keys(&owner)
    .unwrap();
    db.replace_parameterized_event(community, &grant, &delegate.public_key().to_hex(), None)
        .await
        .unwrap();
    let channel = Uuid::new_v4();
    db.create_channel_with_id(
        community,
        channel,
        name,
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
        &delegate.public_key().to_bytes(),
        MemberRole::Member,
        Some(&owner.public_key().to_bytes()),
    )
    .await
    .unwrap();
    Seat {
        owner,
        delegate,
        channel,
        granted_at: now,
    }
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
    Seat {
        owner,
        delegate,
        channel,
        granted_at,
    }: &Seat,
) {
    let read = |allowed| delegated_channel_access(state, host, delegate, owner, *channel, allowed);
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
            .bind(*channel)
            .bind(key.as_slice())
            .bind(role)
            .bind(removed)
            .execute(state.db.pool())
            .await
            .unwrap();
        }
    };
    read(true).await;
    for (key, role) in [(owner, "owner"), (delegate, "member")] {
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
    let created = *granted_at;
    let delegate_key = delegate.public_key();
    for (event, allowed) in [
        (Delegation::revoke(delegate_key, created + 1), false),
        (
            Delegation::grant_with(
                delegate_key,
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
            .replace_parameterized_event(community, &event, &delegate_key.to_hex(), None)
            .await
            .unwrap();
        read(allowed).await;
    }
}
