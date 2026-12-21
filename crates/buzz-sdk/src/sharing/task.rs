//! Signed task scope and explicit, verifiable handoff ancestry.

use crate::SdkError;
use nostr::{Event, EventBuilder, EventId, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A mention's signed channel and canonical thread binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// The sole canonical channel tag.
    pub channel: Uuid,
    /// The NIP-10 containing thread, or the message itself for a new thread.
    pub root: EventId,
}

/// Provenance retained across cross-owner agent handoffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    /// The original human task, signed directly or delegated by the verified relay.
    pub request: EventId,
    /// The agent that human initially addressed.
    pub agent: PublicKey,
    /// The incoming task the handing-off agent is processing.
    pub parent: EventId,
}

fn invalid() -> SdkError {
    SdkError::InvalidInput("invalid shared task scope or provenance".into())
}

/// Read exactly one named tag, rejecting duplicates and malformed arity.
pub fn single_tag<'a>(
    event: &'a Event,
    name: &str,
    arity: usize,
) -> Result<Option<&'a [String]>, SdkError> {
    let mut tags = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name));
    let first = tags.next().map(Tag::as_slice);
    if tags.next().is_some() || first.is_some_and(|tag| tag.len() != arity) {
        return Err(invalid());
    }
    Ok(first)
}

/// Verify an explicit actionable mention and derive its immutable scope.
pub fn scope(event: &Event, agent: PublicKey, now: u64) -> Result<Scope, SdkError> {
    if event.verify().is_err()
        || !matches!(event.kind.as_u16(), 9 | 40002)
        || event.pubkey == agent
        || event.created_at.as_secs() > now.saturating_add(60)
    {
        return Err(invalid());
    }
    let channel = single_tag(event, "h", 2)?.ok_or_else(invalid)?;
    let parsed = Uuid::parse_str(&channel[1]).map_err(|_| invalid())?;
    if parsed.to_string() != channel[1] {
        return Err(invalid());
    }
    let addressed = event
        .tags
        .iter()
        .filter(|tag| {
            let p = tag.as_slice();
            p.first().map(String::as_str) == Some("p")
                && p.get(1).map(String::as_str) == Some(&agent.to_hex())
        })
        .count();
    if addressed != 1 {
        return Err(invalid());
    }
    let mut root = None;
    let mut reply = None;
    for tag in event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|t| t.first().map(String::as_str) == Some("e"))
    {
        let slot = match tag.get(3).map(String::as_str) {
            Some("root") => &mut root,
            Some("reply") => &mut reply,
            Some("mention") => continue,
            _ => return Err(invalid()),
        };
        let id = EventId::from_hex(tag.get(1).ok_or_else(invalid)?).map_err(|_| invalid())?;
        if id.to_hex() != tag[1] || slot.replace(id).is_some() {
            return Err(invalid());
        }
    }
    Ok(Scope {
        channel: parsed,
        root: root.or(reply).unwrap_or(event.id),
    })
}

/// Decode the paired task/parent tags. Claimed ancestry never grants access by itself.
pub fn origin(event: &Event) -> Result<Option<Origin>, SdkError> {
    let task = single_tag(event, "buzz-task", 3)?;
    let parent = single_tag(event, "buzz-parent", 2)?;
    match (task, parent) {
        (None, None) => Ok(None),
        (Some(task), Some(parent)) => Ok(Some(Origin {
            request: EventId::from_hex(&task[1]).map_err(|_| invalid())?,
            agent: PublicKey::from_hex(&task[2]).map_err(|_| invalid())?,
            parent: EventId::from_hex(&parent[1]).map_err(|_| invalid())?,
        })),
        _ => Err(invalid()),
    }
}

/// Build an explicit handoff from an admitted incoming message. The manager
/// independently checks the parent's durable admission and remaining budget.
pub fn handoff(
    source: &Event,
    sender: PublicKey,
    target: PublicKey,
    text: &str,
    now: u64,
) -> Result<EventBuilder, SdkError> {
    let scope = scope(source, sender, now)?;
    if sender == target {
        return Err(invalid());
    }
    let origin = origin(source)?.unwrap_or(Origin {
        request: source.id,
        agent: sender,
        parent: source.id,
    });
    build(
        scope,
        Origin {
            parent: source.id,
            ..origin
        },
        target,
        text,
    )
}

fn build(
    scope: Scope,
    origin: Origin,
    target: PublicKey,
    text: &str,
) -> Result<EventBuilder, SdkError> {
    if text.trim().is_empty() || text.len() > 60_000 {
        return Err(invalid());
    }
    let tags = [
        vec!["h".into(), scope.channel.to_string()],
        vec!["p".into(), target.to_hex()],
        vec!["e".into(), scope.root.to_hex(), "".into(), "root".into()],
        vec![
            "e".into(),
            origin.parent.to_hex(),
            "".into(),
            "reply".into(),
        ],
        vec![
            "buzz-task".into(),
            origin.request.to_hex(),
            origin.agent.to_hex(),
        ],
        vec!["buzz-parent".into(), origin.parent.to_hex()],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| invalid())?;
    Ok(EventBuilder::new(Kind::Custom(9), text).tags(tags))
}

/// A signed handoff outcome. Its identity is the parent event named by the
/// existing task ancestry. This tag never grants permission to wake an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// The peer supplied a result in the message content.
    Reported,
    /// The runtime recorded a terminal failure.
    Failed,
}

/// Parse the completion marker and its explicit urgency.
pub fn completion(event: &Event) -> Result<Option<(Completion, bool)>, SdkError> {
    let Some(tag) = single_tag(event, "buzz-completion", 4)? else {
        return Ok(None);
    };
    if tag[1] != "1" || origin(event)?.is_none() {
        return Err(invalid());
    }
    let outcome = match tag[2].as_str() {
        "reported" => Completion::Reported,
        "failed" => Completion::Failed,
        _ => return Err(invalid()),
    };
    let urgent = match tag[3].as_str() {
        "routine" => false,
        "urgent" => true,
        _ => return Err(invalid()),
    };
    Ok(Some((outcome, urgent)))
}

/// An addressed, signed delegation with no explicit completion marker.
/// The manager still verifies ancestry, admission and the one-return budget.
/// Keep only the routing evidence, never the incoming message body.
#[derive(Debug, Clone)]
pub struct IncomingHandoff {
    scope: Scope,
    delegator: PublicKey,
    reply: Origin,
}

impl IncomingHandoff {
    /// Human mentions and explicit results cannot produce another return.
    /// Untagged legacy results still require the manager's receipt check.
    pub fn parse(source: &Event, worker: PublicKey, now: u64) -> Result<Self, SdkError> {
        let scope = scope(source, worker, now)?;
        let origin = origin(source)?.ok_or_else(invalid)?;
        if completion(source)?.is_some() {
            return Err(invalid());
        }
        Ok(Self {
            scope,
            delegator: source.pubkey,
            reply: Origin {
                parent: source.id,
                ..origin
            },
        })
    }

    /// Signed channel and canonical thread of the incoming delegation.
    pub fn scope(&self) -> Scope {
        self.scope
    }

    /// The event this return answers, including on a retry.
    pub fn trigger(&self) -> EventId {
        self.reply.parent
    }

    /// Build a result addressed only to the delegator in the original thread.
    pub fn complete(
        &self,
        text: &str,
        outcome: Completion,
        urgent: bool,
    ) -> Result<EventBuilder, SdkError> {
        let outcome = match outcome {
            Completion::Reported => "reported",
            Completion::Failed => "failed",
        };
        let urgency = if urgent { "urgent" } else { "routine" };
        let tag = Tag::parse(["buzz-completion", "1", outcome, urgency]).map_err(|_| invalid())?;
        Ok(build(self.scope, self.reply, self.delegator, text)?.tag(tag))
    }
}

/// Construct a result for the peer whose signed delegation addressed this
/// agent. A receiving manager still verifies the ancestry and return budget.
pub fn complete(
    source: &Event,
    sender: PublicKey,
    text: &str,
    outcome: Completion,
    urgent: bool,
    now: u64,
) -> Result<EventBuilder, SdkError> {
    IncomingHandoff::parse(source, sender, now)?.complete(text, outcome, urgent)
}

#[cfg(test)]
mod tests;

/// Session proof, always the last tag of a handoff. It grants nothing
/// without the manager's live Pod lookup and shared admission.
pub const SESSION: &str = "buzz-handoff-session";

/// Bind every byte covered by the persona signature (including auth and
/// ancestry) to a short-lived, domain-separated signature by the parent Pod.
pub fn bind_session(
    event: Event,
    persona: &nostr::Keys,
    pod: &nostr::Keys,
) -> Result<Event, SdkError> {
    if event.pubkey != persona.public_key()
        || event.verify().is_err()
        || single_tag(&event, SESSION, 2)?.is_some()
    {
        return Err(invalid());
    }
    let proof = EventBuilder::new(Kind::Custom(9), format!("{SESSION}:{}", event.id))
        .custom_created_at(event.created_at)
        .sign_with_keys(pod)
        .map_err(|_| invalid())?;
    let encoded = serde_json::to_string(&proof).map_err(|_| invalid())?;
    EventBuilder::new(event.kind, event.content)
        .custom_created_at(event.created_at)
        .tags(event.tags)
        .tag(Tag::parse([SESSION, &encoded]).map_err(|_| invalid())?)
        .sign_with_keys(persona)
        .map_err(|_| invalid())
}

/// Return the signing key, never an authorization decision. Reject alternate
/// encodings so a persona cannot mint a fresh trigger ID from an old proof.
pub fn session_key(event: &Event, now: u64) -> Result<Option<PublicKey>, SdkError> {
    let Some(tag) = single_tag(event, SESSION, 2)? else {
        return Ok(None);
    };
    let mut tags = event.tags.clone();
    if tags.pop().as_ref().map(Tag::as_slice) != Some(tag)
        || event.verify().is_err()
        || event.created_at.as_secs().abs_diff(now) > 300
        || tag[1].len() > 1024
    {
        return Err(invalid());
    }
    let id = EventId::new(
        &event.pubkey,
        &event.created_at,
        &event.kind,
        &tags,
        &event.content,
    );
    let proof: Event = serde_json::from_str(&tag[1]).map_err(|_| invalid())?;
    if proof.kind != Kind::Custom(9)
        || !proof.tags.is_empty()
        || proof.created_at != event.created_at
        || proof.content != format!("{SESSION}:{id}")
        || proof.verify().is_err()
        || serde_json::to_string(&proof).map_err(|_| invalid())? != tag[1]
    {
        return Err(invalid());
    }
    Ok(Some(proof.pubkey))
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use nostr::Keys;
    #[test]
    fn session_cannot_be_transplanted_by_a_persona_or_refreshed() {
        let agent = Keys::generate();
        let pod = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(9), "work")
            .tag(Tag::public_key(Keys::generate().public_key()))
            .sign_with_keys(&agent)
            .unwrap();
        let now = event.created_at.as_secs();
        assert_eq!(session_key(&event, now).unwrap(), None);
        let bound = bind_session(event, &agent, &pod).unwrap();
        assert_eq!(session_key(&bound, now).unwrap(), Some(pod.public_key()));
        assert!(session_key(&bound, now + 301).is_err());
        for (text, ts) in [("changed", now), ("work", now + 1)] {
            let changed = EventBuilder::new(Kind::Custom(9), text)
                .tags(bound.tags.clone())
                .custom_created_at(ts.into())
                .sign_with_keys(&agent)
                .unwrap();
            assert!(session_key(&changed, now).is_err());
        }
    }
}
