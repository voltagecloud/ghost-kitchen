//! Kind 30183 pending sharing choices.
//!
//! A hosted Paseo gateway records that an agent it placed should stay private;
//! the owner's personal host later signs the matching grant. A choice can only
//! restrict, so a compromised gateway can at most make an agent private.
//! See `voltage/paseo-agent-allowlist.md`, section 3.

use std::sync::Arc;

use buzz_db::EventQuery;
use buzz_sdk::sharing::{profile_owner, Grant};
use nostr::{Event, EventId, PublicKey, Timestamp};
use serde::Deserialize;
use uuid::Uuid;

use super::ingest::IngestError;
use crate::state::AppState;
use buzz_core::tenant::TenantContext;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireChoice {
    version: u32,
    agent: PublicKey,
    channel: Uuid,
    owner: PublicKey,
    choice: String,
    against: String,
}

/// A choice whose signed content and tags agree.
pub(super) struct ParsedChoice {
    pub(super) agent: PublicKey,
    pub(super) channel: Uuid,
    pub(super) owner: PublicKey,
}

fn exactly_one(event: &Event, name: &str, value: &str) -> bool {
    let mut tags = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().map(String::as_str) == Some(name));
    let first = tags.next();
    tags.next().is_none() && first.is_some_and(|tag| tag.len() == 2 && tag[1] == value)
}

/// Parse a kind 30183 event without touching the database.
pub(super) fn parse(event: &Event) -> Result<ParsedChoice, &'static str> {
    if event.kind.as_u16() as u32 != buzz_core::kind::KIND_AGENT_SHARING_CHOICE
        || event.verify().is_err()
    {
        return Err("malformed signed choice");
    }
    let choice: WireChoice =
        serde_json::from_str(&event.content).map_err(|_| "malformed signed choice")?;
    if choice.version != 1 || choice.agent == event.pubkey || choice.owner == event.pubkey {
        return Err("malformed signed choice");
    }
    // A gateway cannot widen access: only `private` is accepted.
    if choice.choice != "private" {
        return Err("only a private choice is supported");
    }
    let against_ok = choice.against == "none"
        || (choice.against.len() == 64 && EventId::from_hex(&choice.against).is_ok());
    if !against_ok {
        return Err("against must be a grant event id or none");
    }
    for (name, value) in [
        ("d", Grant::coordinate(choice.agent, choice.channel)),
        ("h", choice.channel.to_string()),
        ("p", choice.owner.to_hex()),
    ] {
        if !exactly_one(event, name, &value) {
            return Err("malformed signed choice");
        }
    }
    Ok(ParsedChoice {
        agent: choice.agent,
        channel: choice.channel,
        owner: choice.owner,
    })
}

pub(super) async fn validate(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
) -> Result<(), IngestError> {
    let reject = |text: &str| IngestError::Rejected(format!("invalid sharing choice: {text}"));
    let internal = |what: &str, e: buzz_db::DbError| IngestError::Internal(format!("{what}: {e}"));
    let choice = parse(event).map_err(reject)?;
    let now = Timestamp::now().as_secs();

    // The agent's verified owner must be the stated owner.
    let agent_profiles = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![0]),
            authors: Some(vec![choice.agent.to_bytes().to_vec()]),
            limit: Some(1),
            global_only: true,
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .map_err(|e| internal("agent profile lookup failed", e))?;
    let verified_owner = agent_profiles
        .first()
        .filter(|profile| profile.event.pubkey == choice.agent)
        .and_then(|profile| profile_owner(&profile.event, now).ok());
    if verified_owner != Some(choice.owner) {
        return Err(reject("owner is not the agent's verified owner"));
    }

    // The signer must be a live gateway of the owner: its own profile names the
    // owner and the owner's delegation heads list it as live.
    let signer_profiles = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![0]),
            authors: Some(vec![event.pubkey.to_bytes().to_vec()]),
            limit: Some(1),
            global_only: true,
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .map_err(|e| internal("gateway profile lookup failed", e))?;
    let signer_profiles: Vec<Event> = signer_profiles
        .into_iter()
        .map(|stored| stored.event)
        .collect();
    let names_owner = signer_profiles
        .first()
        .and_then(buzz_sdk::gateway::profile_gateway_owner)
        == Some(choice.owner);
    let heads: Vec<Event> = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION as i32]),
            authors: Some(vec![choice.owner.to_bytes().to_vec()]),
            limit: Some(buzz_sdk::gateway::LOOKUP_LIMIT as i64),
            global_only: true,
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .map_err(|e| internal("gateway delegation lookup failed", e))?
        .into_iter()
        .map(|stored| stored.event)
        .collect();
    let live = names_owner
        && buzz_sdk::gateway::is_live_delegate(
            choice.owner,
            event.pubkey,
            &heads,
            &signer_profiles,
            now,
        );
    if !live {
        return Err(reject("signer is not a live gateway of the owner"));
    }

    // Both must be explicit channel members, as for an enabled grant.
    for member in [choice.owner, event.pubkey] {
        let is_member = state
            .db
            .is_member(tenant.community(), choice.channel, &member.to_bytes())
            .await
            .map_err(|e| internal("choice membership lookup failed", e))?;
        if !is_member {
            return Err(reject("owner and gateway must be channel members"));
        }
    }
    Ok(())
}
