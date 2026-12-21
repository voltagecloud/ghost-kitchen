use std::sync::Arc;

use buzz_db::replaceable::AgentGrantShape;
use buzz_db::EventQuery;
use buzz_sdk::sharing::{profile_owner, Grant};
use nostr::{Event, PublicKey, Timestamp};
use serde::Deserialize;
use uuid::Uuid;

use super::ingest::IngestError;
use crate::state::AppState;
use buzz_core::tenant::TenantContext;

/// Most keys a version 2 grant may list.
pub(super) const MAX_PEOPLE: usize = 64;

/// Wire form of a version 1 or 2 grant. Parsed here, not through the SDK's
/// `Grant`, which accepts version 1 only; fold the two together once the SDK
/// parses version 2.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireGrant {
    version: u32,
    agent: PublicKey,
    channel: Uuid,
    enabled: bool,
    people: Option<Vec<String>>,
}

/// A grant that passed signature, scope and ownership checks.
pub(super) struct ValidGrant {
    pub(super) agent: PublicKey,
    pub(super) channel: Uuid,
    pub(super) enabled: bool,
    pub(super) shape: AgentGrantShape,
    /// `["precondition", "absent"]` was present: claim a vacant coordinate only.
    pub(super) create_only: bool,
    /// The signed `d` tag, the NIP-33 coordinate.
    pub(super) coordinate: String,
}

fn canonical_key(value: &str) -> Option<PublicKey> {
    (value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    .then(|| PublicKey::from_hex(value).ok())
    .flatten()
}

fn single_tag<'a>(event: &'a Event, name: &str) -> Option<&'a [String]> {
    let mut tags = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().map(String::as_str) == Some(name));
    let tag = tags.next()?;
    tags.next().is_none().then_some(tag)
}

/// Parse and verify a kind 30180 event, version 1 or 2, without touching the
/// database.
pub(super) fn parse(event: &Event) -> Result<ValidGrant, &'static str> {
    if event.kind.as_u16() as u32 != buzz_core::kind::KIND_AGENT_CHANNEL_GRANT
        || event.verify().is_err()
    {
        return Err("malformed signed grant");
    }
    let grant: WireGrant =
        serde_json::from_str(&event.content).map_err(|_| "malformed signed grant")?;
    if !matches!(grant.version, 1 | 2) || grant.agent == event.pubkey {
        return Err("malformed signed grant");
    }
    let coordinate = Grant::coordinate(grant.agent, grant.channel);
    for (name, value) in [
        ("d", coordinate.clone()),
        ("h", grant.channel.to_string()),
        ("p", grant.agent.to_hex()),
    ] {
        if single_tag(event, name) != Some(&[name.to_string(), value][..]) {
            return Err("malformed signed grant");
        }
    }
    let create_only = match event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().map(String::as_str) == Some("precondition"))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => false,
        [tag] if **tag == ["precondition", "absent"] => true,
        _ => return Err("unsupported precondition"),
    };
    let shape = match (grant.version, grant.people) {
        (1, None) if grant.enabled => AgentGrantShape::V1Enabled,
        (1, None) => AgentGrantShape::V1Disabled,
        (1, Some(_)) => return Err("version 1 grants have no people list"),
        (_, None) => AgentGrantShape::V2Open,
        (_, Some(people)) => {
            if people.len() > MAX_PEOPLE {
                return Err("too many people");
            }
            let mut previous: Option<&str> = None;
            for key in &people {
                let key_ok = canonical_key(key)
                    .is_some_and(|parsed| parsed != event.pubkey && parsed != grant.agent);
                if !key_ok || previous.is_some_and(|before| before >= key.as_str()) {
                    return Err("people must be sorted, unique, lowercase hex keys that exclude the owner and agent");
                }
                previous = Some(key);
            }
            AgentGrantShape::V2Restricted
        }
    };
    Ok(ValidGrant {
        agent: grant.agent,
        channel: grant.channel,
        enabled: grant.enabled,
        shape,
        create_only,
        coordinate,
    })
}

pub(super) async fn validate(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
) -> Result<ValidGrant, IngestError> {
    let reject = |text: &str| IngestError::Rejected(format!("invalid agent grant: {text}"));
    let valid = parse(event).map_err(reject)?;
    let (agent, channel) = (valid.agent, valid.channel);
    let profiles = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![0]),
            authors: Some(vec![agent.to_bytes().to_vec()]),
            limit: Some(1),
            global_only: true,
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .map_err(|e| IngestError::Internal(format!("agent profile lookup failed: {e}")))?;
    let profile = profiles
        .first()
        .ok_or_else(|| reject("agent has no current profile"))?;
    if profile.event.pubkey != agent
        || profile_owner(&profile.event, Timestamp::now().as_secs()).ok() != Some(event.pubkey)
    {
        return Err(reject("only the agent's verified owner may change sharing"));
    }
    if valid.enabled {
        // Explicit membership is required even for open channels. A human must
        // deliberately add their agent before exposing its configured tools.
        for member in [event.pubkey, agent] {
            let is_member = state
                .db
                .is_member(tenant.community(), channel, &member.to_bytes())
                .await
                .map_err(|e| {
                    IngestError::Internal(format!("grant membership lookup failed: {e}"))
                })?;
            if !is_member {
                return Err(reject("owner and agent must be channel members"));
            }
        }
        let channel = state
            .db
            .get_channel_for_event_write(tenant.community(), channel)
            .await
            .map_err(|e| IngestError::Internal(format!("grant channel lookup failed: {e}")))?;
        if channel.channel_type == buzz_core::channel::ChannelType::Dm {
            return Err(reject("direct messages cannot be shared"));
        }
    }
    Ok(valid)
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use buzz_core::{
        channel::{ChannelType, ChannelVisibility, MemberRole},
        CommunityId,
    };
    use nostr::{EventBuilder, Keys, Kind};
    use uuid::Uuid;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_grant_requires_live_owner_and_explicit_membership() {
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let state = crate::state::tests::test_state_with_database_pool(pool.clone()).await;
        let id = Uuid::new_v4();
        let host = format!("grant-{id}.test");
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&host)
            .execute(&pool)
            .await
            .unwrap();
        let tenant = TenantContext::resolved(CommunityId::from_uuid(id), host);
        let owner = Keys::generate();
        let agent = Keys::generate();
        let stranger = Keys::generate();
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
        let grant = |signer: &Keys, enabled| {
            Grant::builder(agent.public_key(), channel.id, enabled)
                .unwrap()
                .sign_with_keys(signer)
                .unwrap()
        };
        // Open-channel write permission alone cannot expose an agent's tools.
        assert!(validate(&tenant, &state, &grant(&owner, true))
            .await
            .is_err());
        // create_channel already made the human an owner. Add the agent
        // through that owner, preserving the canonical membership roles.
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
        assert!(validate(&tenant, &state, &grant(&owner, true))
            .await
            .is_ok());
        assert!(validate(&tenant, &state, &grant(&stranger, true))
            .await
            .is_err());
        assert!(validate(&tenant, &state, &grant(&stranger, false))
            .await
            .is_err());
        assert!(validate(&tenant, &state, &grant(&owner, false))
            .await
            .is_ok());
        // Bind the full ingestion seam: a removed owner can still durably
        // revoke, including after archive, but cannot re-enable sharing.
        state
            .db
            .add_member(
                tenant.community(),
                channel.id,
                &stranger.public_key().to_bytes(),
                MemberRole::Owner,
                Some(&owner.public_key().to_bytes()),
            )
            .await
            .unwrap();
        state
            .db
            .remove_member(
                tenant.community(),
                channel.id,
                &owner.public_key().to_bytes(),
                &stranger.public_key().to_bytes(),
            )
            .await
            .unwrap();
        let ingest = |event| {
            super::super::ingest::ingest_event(
                &state,
                &tenant,
                event,
                super::super::ingest::IngestAuth::Http {
                    pubkey: owner.public_key(),
                    scopes: vec![buzz_auth::Scope::MessagesWrite],
                    auth_method: super::super::ingest::HttpAuthMethod::Nip98,
                },
            )
        };
        assert!(ingest(grant(&owner, true)).await.is_err());
        assert!(ingest(grant(&owner, false)).await.unwrap().accepted);
        state
            .db
            .archive_channel(tenant.community(), channel.id)
            .await
            .unwrap();
        let revoke = Grant::builder(agent.public_key(), channel.id, false)
            .unwrap()
            .custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 1))
            .sign_with_keys(&owner)
            .unwrap();
        assert!(ingest(revoke).await.unwrap().accepted);
        // A profile rotation invalidates the old owner's authority.
        let auth = buzz_sdk::nip_oa::compute_auth_tag(&stranger, &agent.public_key(), "").unwrap();
        let rotated = EventBuilder::new(Kind::Metadata, "{}")
            .custom_created_at(Timestamp::from(profile.created_at.as_secs() + 1))
            .tag(buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap())
            .sign_with_keys(&agent)
            .unwrap();
        state
            .db
            .insert_event(tenant.community(), &rotated, None)
            .await
            .unwrap();
        assert!(validate(&tenant, &state, &grant(&owner, true))
            .await
            .is_err());
        assert!(validate(&tenant, &state, &grant(&owner, false))
            .await
            .is_err());
    }
}
