//! The human test of Decision 5 (`voltage/paseo-public-workspaces.md`,
//! "Human test"): who may stop and resume a thread's agents.
//!
//! 1. Resolve the author: a key that exactly one owner delegates live as a
//!    gateway speaks for that owner ([`crate::gateway::gateway_of`]). A key
//!    that delegation heads name but that is not live speaks for nobody. Any
//!    other key speaks for itself.
//! 2. The resolved key is a direct member in the relay-signed NIP-43 list.
//! 3. The resolved key's profile is not an agent: no `auth` tag, and its
//!    channel role is not `bot`.
//!
//! A failed or unavailable read is [`Error::Unavailable`]; callers count the
//! author as not human. The relay does not require an `auth` tag on kind `9`,
//! so a missing tag never means human.

use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use std::future::Future;
use uuid::Uuid;

use super::policy::{self, Error};
use crate::gateway::GatewayOf;

/// An author that passed the human test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Human {
    /// The person the author speaks for: the author, or a live gateway's owner.
    pub key: PublicKey,
    /// The live gateway that signed for `key`, if any.
    pub gateway: Option<PublicKey>,
    /// The person's display name from their profile, if it has one.
    pub name: Option<String>,
}

/// Judge `author` of an event in `channel` by the human test. `query` must
/// read the relay's writer (`"consistency":"strong"`) and receives filters
/// that carry a `limit`.
pub async fn human_principal<F, Fut>(
    mut query: F,
    relay: PublicKey,
    channel: Uuid,
    author: PublicKey,
    now: u64,
) -> Result<Human, Error>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Vec<Event>, ()>>,
{
    let (key, gateway) = match crate::gateway::gateway_of(&mut query, author, now)
        .await
        .map_err(|()| Error::Unavailable)?
    {
        GatewayOf::NotGateway => (author, None),
        GatewayOf::Live(owner) => (owner, Some(author)),
        GatewayOf::NotLive => {
            return Err(Error::Denied(
                "a gateway counts as its owner only while its delegation is live",
            ))
        }
    };
    let members = policy::one(
        &mut query,
        json!({"kinds":[crate::kind::KIND_NIP43_MEMBERSHIP_LIST], "authors":[relay], "limit":1}),
    )
    .await?
    .ok_or(Error::Unavailable)?;
    if members.pubkey != relay
        || members.kind.as_u16() as u32 != crate::kind::KIND_NIP43_MEMBERSHIP_LIST
        || members.verify().is_err()
    {
        return Err(Error::Unavailable);
    }
    policy::workspace_human(&members, key)?;
    let roster = policy::one(
        &mut query,
        json!({"kinds":[crate::kind::KIND_NIP29_GROUP_MEMBERS], "authors":[relay], "#d":[channel.to_string()], "limit":1}),
    )
    .await?
    .ok_or(Error::Unavailable)?;
    if roster.pubkey != relay
        || roster.kind.as_u16() as u32 != crate::kind::KIND_NIP29_GROUP_MEMBERS
        || roster.verify().is_err()
        || !roster
            .tags
            .iter()
            .any(|t| t.as_slice() == ["d".to_string(), channel.to_string()])
    {
        return Err(Error::Unavailable);
    }
    let role = policy::member_role(&roster, key)?;
    let profile = policy::profile(&mut query, key, "a person needs a profile").await?;
    if policy::is_agent(&profile, role, now)? {
        return Err(Error::Denied("an agent cannot stop or resume a thread"));
    }
    if let Some(gateway) = gateway {
        if !crate::gateway::channel_member(&roster, relay, channel, gateway) {
            return Err(Error::Denied(
                "a gateway must remain a posting member of this channel",
            ));
        }
    }
    Ok(Human {
        key,
        gateway,
        name: display_name(&profile),
    })
}

/// `display_name`, else `name`, from a kind 0 profile; trimmed, non-empty.
fn display_name(profile: &Event) -> Option<String> {
    let content: Value = serde_json::from_str(&profile.content).ok()?;
    ["display_name", "name"].iter().find_map(|field| {
        content[field]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    })
}

#[cfg(test)]
#[path = "human_tests.rs"]
mod tests;
