//! Stage 7 tests for kind 30180 (version 2, create-if-absent, restrictions)
//! and kind 30183 (pending sharing choices).
//!
//! The `parse_*` tests run without infrastructure. The `postgres_*` tests are
//! `#[ignore]`d and run in CI against Postgres.

use std::sync::Arc;

use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_core::kind::{KIND_AGENT_CHANNEL_GRANT, KIND_AGENT_SHARING_CHOICE};
use buzz_core::tenant::TenantContext;
use buzz_core::CommunityId;
use buzz_db::replaceable::AgentGrantShape;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use uuid::Uuid;

use super::agent_grant::{parse, MAX_PEOPLE};
use super::agent_sharing_choice;
use super::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::state::AppState;

fn tag(parts: &[&str]) -> Tag {
    Tag::parse(
        parts
            .iter()
            .map(|part| part.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

struct Spec {
    version: u32,
    enabled: bool,
    people: Option<Vec<String>>,
    absent: bool,
    at: u64,
    agent: PublicKey,
    channel: Uuid,
}

fn grant_event(owner: &Keys, spec: Spec) -> Event {
    let mut content = serde_json::json!({
        "version": spec.version,
        "agent": spec.agent.to_hex(),
        "channel": spec.channel,
        "enabled": spec.enabled,
    });
    if let Some(people) = &spec.people {
        content["people"] = serde_json::json!(people);
    }
    let mut tags = vec![
        tag(&[
            "d",
            &buzz_sdk::sharing::Grant::coordinate(spec.agent, spec.channel),
        ]),
        tag(&["h", &spec.channel.to_string()]),
        tag(&["p", &spec.agent.to_hex()]),
    ];
    if spec.absent {
        tags.push(tag(&["precondition", "absent"]));
    }
    EventBuilder::new(
        Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16),
        content.to_string(),
    )
    .tags(tags)
    .custom_created_at(Timestamp::from(spec.at))
    .sign_with_keys(owner)
    .unwrap()
}

fn simple(agent: PublicKey, channel: Uuid, at: u64) -> Spec {
    Spec {
        version: 1,
        enabled: true,
        people: None,
        absent: false,
        at,
        agent,
        channel,
    }
}

fn key_hex(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

// ---- unit tests (no infrastructure) -------------------------------------

#[test]
fn parse_accepts_v1_and_v2_shapes() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let shape = |spec: Spec| parse(&grant_event(&owner, spec)).unwrap().shape;
    assert_eq!(shape(simple(agent, channel, 1)), AgentGrantShape::V1Enabled);
    let disabled = Spec {
        enabled: false,
        ..simple(agent, channel, 1)
    };
    assert_eq!(shape(disabled), AgentGrantShape::V1Disabled);
    let open = Spec {
        version: 2,
        ..simple(agent, channel, 1)
    };
    assert_eq!(shape(open), AgentGrantShape::V2Open);
    let restricted = Spec {
        version: 2,
        people: Some(vec![key_hex(1), key_hex(2)]),
        ..simple(agent, channel, 1)
    };
    assert_eq!(shape(restricted), AgentGrantShape::V2Restricted);
    // An empty list is present: it admits only the owner.
    let empty = Spec {
        version: 2,
        people: Some(vec![]),
        ..simple(agent, channel, 1)
    };
    assert_eq!(shape(empty), AgentGrantShape::V2Restricted);
}

#[test]
fn parse_rejects_bad_people() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let with = |people: Vec<String>| {
        parse(&grant_event(
            &owner,
            Spec {
                version: 2,
                people: Some(people),
                ..simple(agent, channel, 1)
            },
        ))
        .is_err()
    };
    assert!(with(vec![key_hex(2), key_hex(1)]), "unsorted");
    assert!(with(vec![key_hex(1), key_hex(1)]), "duplicate");
    assert!(with(vec![owner.public_key().to_hex()]), "owner listed");
    assert!(with(vec![agent.to_hex()]), "agent listed");
    assert!(with(vec!["zz".repeat(32)]), "non-hex");
    assert!(with(vec![key_hex(0xab).to_uppercase()]), "uppercase hex");
    assert!(with(vec![key_hex(1)[..62].to_string()]), "short key");
    let many: Vec<String> = (0..=MAX_PEOPLE)
        .map(|i| format!("{:064x}", i + 1))
        .collect();
    assert!(with(many), "over 64 keys");
    let at_limit: Vec<String> = (0..MAX_PEOPLE).map(|i| format!("{:064x}", i + 1)).collect();
    assert!(!with(at_limit), "exactly 64 keys is allowed");
}

#[test]
fn parse_rejects_people_on_v1_and_unknown_versions_and_preconditions() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let v1_people = Spec {
        people: Some(vec![]),
        ..simple(agent, channel, 1)
    };
    assert!(parse(&grant_event(&owner, v1_people)).is_err());
    let v3 = Spec {
        version: 3,
        ..simple(agent, channel, 1)
    };
    assert!(parse(&grant_event(&owner, v3)).is_err());
    let absent = Spec {
        absent: true,
        ..simple(agent, channel, 1)
    };
    assert!(parse(&grant_event(&owner, absent)).unwrap().create_only);
    assert!(
        !parse(&grant_event(&owner, simple(agent, channel, 1)))
            .unwrap()
            .create_only
    );
    // Any other precondition value, or two of them, is refused, never ignored.
    let mut event = grant_event(&owner, simple(agent, channel, 1));
    let mut tags: Vec<Tag> = event.tags.iter().cloned().collect();
    tags.push(tag(&["precondition", "present"]));
    event = EventBuilder::new(event.kind, event.content.clone())
        .tags(tags.clone())
        .custom_created_at(event.created_at)
        .sign_with_keys(&owner)
        .unwrap();
    assert!(parse(&event).is_err());
    tags.pop();
    tags.push(tag(&["precondition", "absent"]));
    tags.push(tag(&["precondition", "absent"]));
    let twice = EventBuilder::new(event.kind, event.content.clone())
        .tags(tags)
        .custom_created_at(event.created_at)
        .sign_with_keys(&owner)
        .unwrap();
    assert!(parse(&twice).is_err());
}

fn choice_event(
    gateway: &Keys,
    agent: &PublicKey,
    owner: &PublicKey,
    channel: Uuid,
    choice: &str,
) -> Event {
    EventBuilder::new(
        Kind::Custom(KIND_AGENT_SHARING_CHOICE as u16),
        serde_json::json!({
            "version": 1, "agent": agent.to_hex(), "channel": channel,
            "owner": owner.to_hex(), "choice": choice, "against": "none",
        })
        .to_string(),
    )
    .tags([
        tag(&["d", &buzz_sdk::sharing::Grant::coordinate(*agent, channel)]),
        tag(&["h", &channel.to_string()]),
        tag(&["p", &owner.to_hex()]),
    ])
    .sign_with_keys(gateway)
    .unwrap()
}

#[test]
fn choice_parse_accepts_private_only() {
    let gateway = Keys::generate();
    let agent = Keys::generate().public_key();
    let owner = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    assert!(agent_sharing_choice::parse(&choice_event(
        &gateway, &agent, &owner, channel, "private"
    ))
    .is_ok());
    assert!(
        agent_sharing_choice::parse(&choice_event(&gateway, &agent, &owner, channel, "shared"))
            .is_err(),
        "a gateway may never widen access"
    );
}

#[test]
fn sharing_choice_kind_is_distinct_from_shared_memory() {
    assert_eq!(KIND_AGENT_SHARING_CHOICE, 30183);
    assert_ne!(
        KIND_AGENT_SHARING_CHOICE,
        buzz_core::kind::KIND_SHARED_MEMORY
    );
    assert!(super::ingest::requires_h_channel_scope(
        KIND_AGENT_SHARING_CHOICE
    ));
}

// ---- Postgres tests (CI) ---------------------------------------------------

/// Under `postgres_tests` so CI discovers them and runs them against Postgres.
mod postgres_tests {
    use super::*;

    struct World {
        state: Arc<AppState>,
        tenant: TenantContext,
        owner: Keys,
        agent: Keys,
        channel: Uuid,
        pool: sqlx::PgPool,
    }

    async fn world() -> World {
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let state = crate::state::tests::test_state_with_database_pool(pool.clone()).await;
        let id = Uuid::new_v4();
        let host = format!("grant-v2-{id}.test");
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&host)
            .execute(&pool)
            .await
            .unwrap();
        let tenant = TenantContext::resolved(CommunityId::from_uuid(id), host);
        let owner = Keys::generate();
        let agent = Keys::generate();
        let channel = state
            .db
            .create_channel(
                tenant.community(),
                "sharing",
                ChannelType::Stream,
                ChannelVisibility::Private,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap();
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
        let profile = EventBuilder::new(Kind::Metadata, "{}")
            .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
            .sign_with_keys(&agent)
            .unwrap();
        state
            .db
            .insert_event(tenant.community(), &profile, None)
            .await
            .unwrap();
        state
            .db
            .add_member(
                tenant.community(),
                channel.id,
                &agent.public_key().to_bytes(),
                MemberRole::Bot,
                Some(&owner.public_key().to_bytes()),
            )
            .await
            .unwrap();
        World {
            state,
            tenant,
            owner,
            agent,
            channel: channel.id,
            pool,
        }
    }

    impl World {
        fn agent_key(&self) -> PublicKey {
            self.agent.public_key()
        }

        async fn ingest(&self, signer: &Keys, event: Event) -> Result<bool, IngestError> {
            self.ingest_scoped(signer, event, vec![buzz_auth::Scope::MessagesWrite])
                .await
        }

        async fn ingest_scoped(
            &self,
            signer: &Keys,
            event: Event,
            scopes: Vec<buzz_auth::Scope>,
        ) -> Result<bool, IngestError> {
            ingest_event(
                &self.state,
                &self.tenant,
                event,
                IngestAuth::Http {
                    pubkey: signer.public_key(),
                    scopes,
                    auth_method: HttpAuthMethod::Nip98,
                },
            )
            .await
            .map(|result| result.accepted)
        }
    }

    fn now() -> u64 {
        Timestamp::now().as_secs()
    }

    async fn head_content(w: &World) -> Option<String> {
        sqlx::query_scalar(
            "SELECT content FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3 \
             AND deleted_at IS NULL ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(w.tenant.community().as_uuid())
        .bind(KIND_AGENT_CHANNEL_GRANT as i32)
        .bind(w.owner.public_key().to_bytes().as_slice())
        .fetch_optional(&w.pool)
        .await
        .unwrap()
    }

    async fn restriction_rows(w: &World) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM agent_grant_restrictions WHERE community_id = $1 AND owner = $2",
        )
        .bind(w.tenant.community().as_uuid())
        .bind(w.owner.public_key().to_bytes().as_slice())
        .fetch_one(&w.pool)
        .await
        .unwrap()
    }

    fn restricted(w: &World, at: u64) -> Event {
        grant_event(
            &w.owner,
            Spec {
                version: 2,
                people: Some(vec![key_hex(1)]),
                ..simple(w.agent_key(), w.channel, at)
            },
        )
    }

    fn v1(w: &World, enabled: bool, at: u64) -> Event {
        grant_event(
            &w.owner,
            Spec {
                enabled,
                ..simple(w.agent_key(), w.channel, at)
            },
        )
    }

    fn refusal_text(error: IngestError) -> String {
        match error {
            IngestError::Rejected(text) | IngestError::CanvasConflict(text) => text,
            other => format!("{other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_v2_grant_is_accepted_and_stored() {
        let w = world().await;
        assert!(w
            .ingest(&w.owner, restricted(&w, now() - 10))
            .await
            .unwrap());
        assert!(head_content(&w).await.unwrap().contains("\"version\":2"));
        assert_eq!(restriction_rows(&w).await, 1);
        // An allowlist naming the owner or agent is refused by the relay.
        let bad = grant_event(
            &w.owner,
            Spec {
                version: 2,
                people: Some(vec![w.owner.public_key().to_hex()]),
                ..simple(w.agent_key(), w.channel, now() - 5)
            },
        );
        assert!(w.ingest(&w.owner, bad).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_v1_enabled_cannot_replace_restricted_v2_but_v1_disabled_can() {
        let w = world().await;
        let t = now() - 100;
        assert!(w.ingest(&w.owner, restricted(&w, t)).await.unwrap());
        let refused = w.ingest(&w.owner, v1(&w, true, t + 10)).await.unwrap_err();
        assert!(refusal_text(refused).starts_with("conflict:"));
        assert!(head_content(&w).await.unwrap().contains("\"people\""));
        // A revocation always works and leaves the restriction record in place.
        assert!(w.ingest(&w.owner, v1(&w, false, t + 20)).await.unwrap());
        assert!(!head_content(&w).await.unwrap().contains("people"));
        assert_eq!(restriction_rows(&w).await, 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_restriction_survives_v1_disabled_and_v2_open_clears_it() {
        let w = world().await;
        let t = now() - 100;
        assert!(w.ingest(&w.owner, restricted(&w, t)).await.unwrap());
        assert!(w.ingest(&w.owner, v1(&w, false, t + 10)).await.unwrap());
        // v1 enabled after v1 disabled, over what was a restricted v2 head: refused.
        assert!(w.ingest(&w.owner, v1(&w, true, t + 20)).await.is_err());
        assert_eq!(restriction_rows(&w).await, 1);
        // A v2 head without `people` clears the restriction (here disabled).
        let open_disabled = grant_event(
            &w.owner,
            Spec {
                version: 2,
                enabled: false,
                ..simple(w.agent_key(), w.channel, t + 30)
            },
        );
        assert!(w.ingest(&w.owner, open_disabled).await.unwrap());
        assert_eq!(restriction_rows(&w).await, 0);
        assert!(w.ingest(&w.owner, v1(&w, true, t + 40)).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_precondition_absent_is_create_only() {
        let w = world().await;
        let t = now() - 100;
        let absent = |at, enabled| {
            grant_event(
                &w.owner,
                Spec {
                    absent: true,
                    enabled,
                    ..simple(w.agent_key(), w.channel, at)
                },
            )
        };
        assert!(w.ingest(&w.owner, absent(t, false)).await.unwrap());
        let refused = w.ingest(&w.owner, absent(t + 10, true)).await.unwrap_err();
        assert_eq!(refusal_text(refused), "conflict: sharing already set");
        // The refused write left the first head in place.
        assert!(head_content(&w)
            .await
            .unwrap()
            .contains("\"enabled\":false"));
        // An owner's explicit unconditional write still works.
        assert!(w.ingest(&w.owner, v1(&w, true, t + 20)).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_precondition_absent_two_concurrent_writers_admit_one() {
        let w = world().await;
        let t = now() - 100;
        let writer = |at, enabled| {
            grant_event(
                &w.owner,
                Spec {
                    absent: true,
                    enabled,
                    ..simple(w.agent_key(), w.channel, at)
                },
            )
        };
        // The later timestamp must not let the second writer win: both claim a
        // vacant coordinate and exactly one may.
        let (a, b) = tokio::join!(
            w.ingest(&w.owner, writer(t, false)),
            w.ingest(&w.owner, writer(t + 5, true))
        );
        assert_eq!(a.is_ok() as u8 + b.is_ok() as u8, 1, "{a:?} {b:?}");
        let loser = a.err().or(b.err()).unwrap();
        assert_eq!(refusal_text(loser), "conflict: sharing already set");
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2 AND deleted_at IS NULL",
        )
        .bind(w.tenant.community().as_uuid())
        .bind(KIND_AGENT_CHANNEL_GRANT as i32)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_v1_over_v2_check_holds_under_two_concurrent_writers() {
        // The v1 enabled grant carries the newer timestamp, so only the
        // restriction check, not timestamp ordering, can keep the allowlist.
        for _ in 0..8 {
            let w = world().await;
            let t = now() - 100;
            let (a, b) = tokio::join!(
                w.ingest(&w.owner, restricted(&w, t + 1)),
                w.ingest(&w.owner, v1(&w, true, t + 2))
            );
            let rows = restriction_rows(&w).await;
            let head = head_content(&w).await.unwrap();
            let v2_head = head.contains("\"people\"");
            // Either the allowlist landed first and the v1 write was refused, or
            // v1 landed first and the older v2 write was superseded. Never both.
            assert_eq!(rows == 1, v2_head, "row {rows} head {head} ({a:?} {b:?})");
            if v2_head {
                assert!(b.is_err(), "v1 enabled must not replace the allowlist");
            }
        }
    }

    struct Gateway {
        keys: Keys,
    }

    async fn add_gateway(w: &World, member: bool, delegate: bool) -> Gateway {
        let keys = Keys::generate();
        let profile = EventBuilder::new(Kind::Metadata, "{}")
            .tag(tag(&[
                buzz_sdk::gateway::GATEWAY_PROFILE_TAG,
                &w.owner.public_key().to_hex(),
            ]))
            .sign_with_keys(&keys)
            .unwrap();
        w.state
            .db
            .insert_event(w.tenant.community(), &profile, None)
            .await
            .unwrap();
        if delegate {
            let delegation =
                buzz_sdk::gateway::build_gateway_grant(&w.owner, keys.public_key(), now() + 3600)
                    .unwrap();
            w.state
                .db
                .replace_parameterized_event(
                    w.tenant.community(),
                    &delegation,
                    &keys.public_key().to_hex(),
                    None,
                )
                .await
                .unwrap();
        }
        if member {
            w.state
                .db
                .add_member(
                    w.tenant.community(),
                    w.channel,
                    &keys.public_key().to_bytes(),
                    MemberRole::Member,
                    Some(&w.owner.public_key().to_bytes()),
                )
                .await
                .unwrap();
        }
        Gateway { keys }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_sharing_choice_accepts_only_a_live_gateway_of_the_owner() {
        let w = world().await;
        let choice = |signer: &Keys, owner: &PublicKey, kind: &str| {
            choice_event(signer, &w.agent_key(), owner, w.channel, kind)
        };
        let owner_pk = w.owner.public_key();

        let live = add_gateway(&w, true, true).await;
        assert!(w
            .ingest(&live.keys, choice(&live.keys, &owner_pk, "private"))
            .await
            .unwrap());
        // The stored choice is channel-scoped, so reads follow channel membership.
        let channel_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT channel_id FROM events WHERE community_id = $1 AND kind = $2",
        )
        .bind(w.tenant.community().as_uuid())
        .bind(KIND_AGENT_SHARING_CHOICE as i32)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(channel_id, Some(w.channel));

        // A shared choice is refused even from the live gateway.
        assert!(w
            .ingest(&live.keys, choice(&live.keys, &owner_pk, "shared"))
            .await
            .is_err());

        // A key the owner never delegated is refused, even as a channel member.
        let stranger = add_gateway(&w, true, false).await;
        assert!(w
            .ingest(&stranger.keys, choice(&stranger.keys, &owner_pk, "private"))
            .await
            .is_err());

        // A gateway that is not a channel member is refused.
        let outsider = add_gateway(&w, false, true).await;
        assert!(w
            .ingest(&outsider.keys, choice(&outsider.keys, &owner_pk, "private"))
            .await
            .is_err());

        // The stated owner must be the agent's verified owner.
        let other_owner = Keys::generate().public_key();
        assert!(w
            .ingest(&live.keys, choice(&live.keys, &other_owner, "private"))
            .await
            .is_err());

        // A revoked gateway is refused.
        let revoke = buzz_sdk::gateway::Delegation::revoke(live.keys.public_key(), now() + 1)
            .unwrap()
            .sign_with_keys(&w.owner)
            .unwrap();
        // Revoking a gateway is a users:write operation.
        assert!(w
            .ingest_scoped(&w.owner, revoke, vec![buzz_auth::Scope::UsersWrite])
            .await
            .unwrap());
        assert!(w
            .ingest(&live.keys, choice(&live.keys, &owner_pk, "private"))
            .await
            .is_err());
    }
}
