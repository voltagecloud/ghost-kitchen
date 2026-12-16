//! Owner-authored permission to invoke one agent in one channel.
//!
//! Grants convey task invocation only. They never authorize lifecycle operations,
//! credential access, or access to other conversations. Consumers must also check
//! current channel membership before accepting a task.

use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{kind::KIND_AGENT_CHANNEL_GRANT, nip_oa, SdkError};

pub mod attribution;
pub mod budget;
pub mod deny_list;
pub mod human;
pub mod policy;
pub mod task;

/// One versioned owner opt-in. A disabled head is a durable revocation.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Grant {
    /// Wire version: one, or two when `people` may be present.
    pub version: u32,
    /// The agent whose configured tools members may invoke.
    pub agent: PublicKey,
    /// The single conversation in which invocation is permitted.
    pub channel: Uuid,
    /// Whether members may send explicit task mentions.
    pub enabled: bool,
    /// Version 2 only. `None`: every current posting member may invoke the
    /// agent. `Some`: only the owner and these keys, each still a current
    /// posting member; empty admits only the owner. Sorted, unique, at most
    /// [`MAX_PEOPLE`], never the owner or the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub people: Option<Vec<PublicKey>>,
}

/// The wire shape; `people` stays text until it is checked as canonical.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u32,
    agent: PublicKey,
    channel: Uuid,
    enabled: bool,
    #[serde(default)]
    people: Option<Vec<String>>,
}

/// The most keys a version 2 allowlist may list.
pub const MAX_PEOPLE: usize = 64;

impl Grant {
    /// Whether `person` may invoke the agent under this grant, given the
    /// grant's `owner`. The caller still checks current membership.
    pub fn admits(&self, owner: &PublicKey, person: &PublicKey) -> bool {
        person == owner
            || self
                .people
                .as_ref()
                .is_none_or(|people| people.contains(person))
    }

    /// The stable NIP-33 coordinate, including both target and channel.
    pub fn coordinate(agent: PublicKey, channel: Uuid) -> String {
        format!("{agent}:{channel}")
    }

    /// Build a public grant without embedding runtime configuration or secrets.
    /// The caller must sign with the human owner's key.
    pub fn builder(
        agent: PublicKey,
        channel: Uuid,
        enabled: bool,
    ) -> Result<EventBuilder, SdkError> {
        Self::build(Self {
            version: 1,
            agent,
            channel,
            enabled,
            people: None,
        })
    }

    /// Build a version 2 grant with a person allowlist. `people` must be
    /// sorted, unique, and exclude the agent; the relay also rejects the
    /// signer. Writers must not call this until the relay accepts version 2.
    pub fn builder_with_people(
        agent: PublicKey,
        channel: Uuid,
        enabled: bool,
        people: Vec<PublicKey>,
    ) -> Result<EventBuilder, SdkError> {
        Self::build(Self {
            version: 2,
            agent,
            channel,
            enabled,
            people: Some(people),
        })
    }

    fn build(grant: Self) -> Result<EventBuilder, SdkError> {
        let (agent, channel) = (grant.agent, grant.channel);
        let tags = [
            vec!["d".into(), Self::coordinate(agent, channel)],
            vec!["h".into(), channel.to_string()],
            vec!["p".into(), agent.to_hex()],
        ]
        .into_iter()
        .map(Tag::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
        let content =
            serde_json::to_string(&grant).map_err(|e| SdkError::InvalidInput(e.to_string()))?;
        Ok(EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content).tags(tags))
    }

    /// Verify the signature, version and unambiguous signed scope.
    /// Ownership is checked separately against the agent's live profile.
    pub fn parse(event: &Event) -> Result<Self, SdkError> {
        if event.kind.as_u16() as u32 != KIND_AGENT_CHANNEL_GRANT || event.verify().is_err() {
            return Err(invalid("invalid grant signature or kind"));
        }
        let wire: Wire =
            serde_json::from_str(&event.content).map_err(|_| invalid("invalid grant content"))?;
        let people = match (wire.version, wire.people) {
            (1, None) => None,
            (2, people) => people
                .map(|people| people_list(people, &event.pubkey, &wire.agent))
                .transpose()?,
            _ => return Err(invalid("invalid grant version or agent")),
        };
        let grant = Self {
            version: wire.version,
            agent: wire.agent,
            channel: wire.channel,
            enabled: wire.enabled,
            people,
        };
        if grant.agent == event.pubkey {
            return Err(invalid("invalid grant version or agent"));
        }
        for (name, value) in [
            ("d", Self::coordinate(grant.agent, grant.channel)),
            ("h", grant.channel.to_string()),
            ("p", grant.agent.to_hex()),
        ] {
            let tags: Vec<_> = event
                .tags
                .iter()
                .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
                .collect();
            if tags.len() != 1 || tags[0].as_slice() != [name, &value] {
                return Err(invalid("ambiguous grant scope"));
            }
        }
        Ok(grant)
    }
}

/// Check a version 2 `people` list: canonical lowercase hex, sorted, unique,
/// at most [`MAX_PEOPLE`], without the owner or the agent.
fn people_list(
    raw: Vec<String>,
    owner: &PublicKey,
    agent: &PublicKey,
) -> Result<Vec<PublicKey>, SdkError> {
    if raw.len() > MAX_PEOPLE || raw.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(invalid("invalid grant people list"));
    }
    raw.iter()
        .map(|hex| {
            let key = PublicKey::from_hex(hex).map_err(|_| invalid("invalid grant person"))?;
            if key.to_hex() != *hex || key == *owner || key == *agent {
                return Err(invalid("invalid grant person"));
            }
            Ok(key)
        })
        .collect()
}

/// Verify an agent's current kind:0 owner attestation at admission time.
/// Missing or ambiguous credentials fail closed; caller obtains the current head.
pub fn profile_owner(profile: &Event, now: u64) -> Result<PublicKey, SdkError> {
    if profile.kind != Kind::Metadata || profile.verify().is_err() {
        return Err(invalid("invalid agent profile"));
    }
    let auth: Vec<_> = profile
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("auth"))
        .collect();
    if auth.len() != 1 || auth[0].as_slice().len() != 4 {
        return Err(invalid("agent profile must have one owner attestation"));
    }
    let text = serde_json::to_string(auth[0].as_slice())
        .map_err(|_| invalid("invalid owner attestation"))?;
    nip_oa::verify_auth_tag_for_auth_event(&text, &profile.pubkey, now)
}

fn invalid(message: &str) -> SdkError {
    SdkError::InvalidInput(message.into())
}

#[cfg(test)]
mod tests;
