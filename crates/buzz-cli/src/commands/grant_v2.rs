//! Stage 7 grant writes: relay feature gates, grant version 2 (a person
//! allowlist) and the create-if-absent default grant.
//!
//! Every writer here is disabled by default. A relay must advertise the
//! feature in its NIP-11 `supported_extensions`, and a missing or unreadable
//! document counts as "not advertised". Nothing is written without it.
//!
//! DEDUPE: [`build_v2`] and [`parse_head`] duplicate what the SDK's version 2
//! `Grant` parser and builder (`buzz-sdk` sharing, stage 7 part A) provide.
//! Replace both with the SDK's once it merges.
use buzz_core::kind::KIND_AGENT_CHANNEL_GRANT;
use buzz_sdk::sharing::Grant;
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

/// Most people one allowlist holds.
pub(crate) const MAX_PEOPLE: usize = 64;

/// The stage 7 features a relay advertises in NIP-11 `supported_extensions`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Features {
    /// Grant version 2 with `people`; every replica enforces the restriction.
    pub grant_v2: bool,
    /// `["precondition","absent"]` is honored for kind 30180.
    pub grant_create_only: bool,
    /// Kind 30183 pending sharing choices are accepted.
    pub sharing_choice: bool,
}

impl Features {
    pub(crate) fn from_info(info: &Value) -> Self {
        let has = |name: &str| {
            info["supported_extensions"]
                .as_array()
                .is_some_and(|all| all.iter().any(|f| f == name))
        };
        Self {
            grant_v2: has("grant-v2"),
            grant_create_only: has("grant-create-only"),
            sharing_choice: has("sharing-choice"),
        }
    }

    /// Read the relay's NIP-11 document. Any failure means no features.
    pub(crate) async fn fetch(client: &BuzzClient) -> Self {
        match client.get_public("/").await {
            Ok(raw) => serde_json::from_str(&raw)
                .map(|info: Value| Self::from_info(&info))
                .unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub(crate) fn to_json(self) -> Value {
        json!({
            "grant_v2": self.grant_v2,
            "grant_create_only": self.grant_create_only,
            "sharing_choice": self.sharing_choice,
        })
    }
}

/// Wording for a refused allowlist write.
pub(crate) const NEEDS_V2: &str = "this relay does not advertise grant-v2, so person allowlists cannot be written; nothing was changed";
/// Wording for a refused default grant.
pub(crate) const NEEDS_CREATE_ONLY: &str = "this relay does not advertise grant-create-only, so a default grant is not written; share the agent explicitly instead";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Content {
    version: u32,
    agent: PublicKey,
    channel: Uuid,
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    people: Option<Vec<PublicKey>>,
}

/// A grant head as the CLI reads it, version 1 or 2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub agent: PublicKey,
    pub channel: Uuid,
    pub enabled: bool,
    pub v2: bool,
    /// `None` when the head has no allowlist.
    pub people: Option<Vec<PublicKey>>,
}

/// Parse a signed head of either version; `None` when malformed.
///
/// A version 2 head is always read here, never through the SDK. The SDK
/// rejects version 2 until #432 merges and accepts it afterward; reading it
/// here keeps `people` in both cases, whichever PR merges first.
pub(crate) fn parse_head(event: &Event) -> Option<Head> {
    let version = serde_json::from_str::<Value>(&event.content)
        .ok()
        .and_then(|content| content.get("version")?.as_u64());
    if version == Some(2) {
        return parse_v2_head(event);
    }
    let grant = Grant::parse(event).ok()?;
    if grant.version != 1 {
        return None;
    }
    Some(Head {
        agent: grant.agent,
        channel: grant.channel,
        enabled: grant.enabled,
        v2: false,
        people: None,
    })
}

fn parse_v2_head(event: &Event) -> Option<Head> {
    if event.kind.as_u16() as u32 != KIND_AGENT_CHANNEL_GRANT || event.verify().is_err() {
        return None;
    }
    // `PublicKey` also reads npub and uppercase hex. The SDK and the relay
    // take only lowercase hex, so reject any other form here too.
    let raw: Value = serde_json::from_str(&event.content).ok()?;
    if let Some(people) = raw.get("people").and_then(Value::as_array) {
        for person in people {
            let text = person.as_str()?;
            if PublicKey::from_hex(text).ok()?.to_hex() != text {
                return None;
            }
        }
    }
    // Read the struct from the text, not `raw`, so a repeated key is rejected.
    let content: V2Content = serde_json::from_str(&event.content).ok()?;
    if content.version != 2 || content.agent == event.pubkey {
        return None;
    }
    let people = content.people;
    if let Some(people) = &people {
        validate_people(people, event.pubkey, content.agent).ok()?;
    }
    for (name, value) in [
        ("d", Grant::coordinate(content.agent, content.channel)),
        ("h", content.channel.to_string()),
        ("p", content.agent.to_hex()),
    ] {
        let tags: Vec<_> = event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
            .collect();
        if tags.len() != 1 || tags[0].as_slice() != [name, &value] {
            return None;
        }
    }
    Some(Head {
        agent: content.agent,
        channel: content.channel,
        enabled: content.enabled,
        v2: true,
        people,
    })
}

/// The relay's rules for `people`: at most 64, sorted, unique, and neither
/// the owner nor the agent.
pub(crate) fn validate_people(
    people: &[PublicKey],
    owner: PublicKey,
    agent: PublicKey,
) -> Result<(), CliError> {
    let bad = |message: &str| CliError::Usage(message.into());
    if people.len() > MAX_PEOPLE {
        return Err(bad("an allowlist holds at most 64 people"));
    }
    if people
        .windows(2)
        .any(|pair| pair[0].to_hex() >= pair[1].to_hex())
    {
        return Err(bad("people must be sorted and unique"));
    }
    if people.iter().any(|key| *key == owner || *key == agent) {
        return Err(bad(
            "the owner and the agent are not listed in an allowlist",
        ));
    }
    Ok(())
}

/// Sort and dedupe, so equal sets serialize equally.
pub(crate) fn normalize(mut people: Vec<PublicKey>) -> Vec<PublicKey> {
    people.sort_by_key(PublicKey::to_hex);
    people.dedup();
    people
}

fn scope_tags(agent: PublicKey, channel: Uuid) -> Result<Vec<Tag>, CliError> {
    [
        vec!["d".into(), Grant::coordinate(agent, channel)],
        vec!["h".into(), channel.to_string()],
        vec!["p".into(), agent.to_hex()],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| CliError::Other(e.to_string()))
}

/// Build a version 2 head. `people` absent clears the allowlist.
pub(crate) fn build_v2(
    agent: PublicKey,
    channel: Uuid,
    enabled: bool,
    people: Option<Vec<PublicKey>>,
) -> Result<EventBuilder, CliError> {
    let content = serde_json::to_string(&V2Content {
        version: 2,
        agent,
        channel,
        enabled,
        people: people.map(normalize),
    })
    .map_err(|e| CliError::Other(e.to_string()))?;
    Ok(
        EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content)
            .tags(scope_tags(agent, channel)?),
    )
}

/// A version 1 default grant that the relay accepts only while no head
/// exists. Callers must have checked [`Features::grant_create_only`].
pub(crate) fn build_guarded_default(
    agent: PublicKey,
    channel: Uuid,
) -> Result<EventBuilder, CliError> {
    let tag = Tag::parse(["precondition", "absent"]).map_err(|e| CliError::Other(e.to_string()))?;
    Ok(Grant::builder(agent, channel, true)
        .map_err(|e| CliError::Usage(e.to_string()))?
        .tag(tag))
}

/// Write a head that replaces `current`, preserving its shape: a version 2
/// head stays version 2 with the same `people`, so an old path never drops an
/// allowlist. `people` overrides the preserved list when given (`Some(None)`
/// clears it). Refuses, writing nothing, when the head is version 2 and the
/// relay does not advertise grant-v2, except a disable: a revocation must
/// always work.
pub(crate) fn replacement(
    features: Features,
    current: Option<&Head>,
    agent: PublicKey,
    channel: Uuid,
    enabled: bool,
    people: Option<Option<Vec<PublicKey>>>,
) -> Result<EventBuilder, CliError> {
    let v2_head = current.is_some_and(|head| head.v2);
    let target = match people {
        Some(people) => people,
        None => current.and_then(|head| head.people.clone()),
    };
    let wants_v2 = v2_head || target.is_some();
    if wants_v2 && !features.grant_v2 {
        if enabled {
            return Err(CliError::Other(NEEDS_V2.into()));
        }
        // Revocation: a version 1 disabled head is always accepted.
        return Grant::builder(agent, channel, false).map_err(|e| CliError::Usage(e.to_string()));
    }
    if wants_v2 {
        build_v2(agent, channel, enabled, target)
    } else {
        Grant::builder(agent, channel, enabled).map_err(|e| CliError::Usage(e.to_string()))
    }
}
