//! Verified owner assignments and channel evidence shared by the CLI and
//! harness. Replaced assignments cannot establish historical attribution.
use std::collections::{BTreeMap, HashMap, HashSet};

use buzz_core::kind::{
    KIND_DELETION, KIND_MANAGED_AGENT, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_EDIT,
    KIND_STREAM_MESSAGE_V2,
};
use buzz_core::shared_memory_learner::{
    classify_channel_event, contains_secret_pattern, distill_batch, DistillConfig, LearnerInput,
};
use nostr::{Event, PublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::transcript::TurnPersona;

#[derive(Deserialize)]
struct Projection {
    persona_id: Option<String>,
}

#[derive(Serialize)]
struct Link {
    persona: String,
    linked_at: u64,
    assignment_event: String,
}

/// Verified assignments indexed by agent key. Never cache across requests.
#[derive(Serialize)]
#[serde(transparent)]
pub struct Roster {
    #[serde(skip)]
    owner: PublicKey,
    links: BTreeMap<String, Link>,
}

/// One original message suitable for citation. Its text is untrusted.
#[derive(Serialize)]
pub struct Evidence {
    persona: String,
    author: String,
    created_at: u64,
    event_id: String,
    excerpt: String,
    excerpt_truncated: bool,
}

fn signed(row: Value) -> Result<Event, &'static str> {
    let event: Event = serde_json::from_value(row).map_err(|_| "invalid persona history event")?;
    event
        .verify()
        .map_err(|_| "invalid persona history signature")?;
    Ok(event)
}

fn single_tag<'a>(event: &'a Event, name: &str) -> Result<&'a str, &'static str> {
    let mut tags = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().is_some_and(|key| key == name));
    match (tags.next(), tags.next()) {
        (Some([_, value, ..]), None) => Ok(value),
        _ => Err("missing or ambiguous persona history tag"),
    }
}

impl Roster {
    /// Filter for the current assignments of a single owner.
    pub fn filter(owner: PublicKey) -> Value {
        json!({"kinds": [KIND_MANAGED_AGENT], "authors": [owner.to_hex()], "consistency": "strong"})
    }

    /// Require a unique signed head for each linked instance.
    pub fn verify(owner: PublicKey, rows: Vec<Value>) -> Result<Self, &'static str> {
        let mut links = BTreeMap::new();
        for row in rows {
            let event = signed(row)?;
            if event.pubkey != owner || u32::from(event.kind.as_u16()) != KIND_MANAGED_AGENT {
                return Err("unexpected managed agent event");
            }
            if event.content.is_empty() {
                continue;
            }
            let agent: Projection = serde_json::from_str(&event.content)
                .map_err(|_| "invalid managed agent projection")?;
            let Some(persona) = agent.persona_id else {
                continue;
            };
            if !TurnPersona::valid_id(&persona) {
                continue;
            }
            let author =
                PublicKey::from_hex(single_tag(&event, "d")?).map_err(|_| "invalid agent key")?;
            let link = Link {
                persona,
                linked_at: event.created_at.as_secs(),
                assignment_event: event.id.to_hex(),
            };
            if links.insert(author.to_hex(), link).is_some() {
                return Err("ambiguous managed agent assignment");
            }
        }
        Ok(Self { owner, links })
    }

    /// Resolve the active persona of the addressed instance before applying
    /// the historical cutoff. A new instance may ask about older siblings.
    pub fn persona(&self, agent: PublicKey) -> Option<&str> {
        self.links
            .get(&agent.to_hex())
            .map(|link| link.persona.as_str())
    }

    /// Keep assignments that can contribute messages to the requested period.
    pub fn select(mut self, persona: Option<&str>, end: u64) -> Self {
        self.links
            .retain(|_, link| link.linked_at < end && persona.is_none_or(|id| id == link.persona));
        self
    }

    /// Never allow an empty authors filter to become a channel-wide query.
    pub fn messages_filter(&self, channel: Uuid, start: u64, end: u64) -> Option<Value> {
        (!self.links.is_empty() && start < end).then(|| {
            json!({
                "kinds": [KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_V2],
                "authors": self.links.keys().collect::<Vec<_>>(), "#h": [channel.to_string()],
                "since": start, "until": end - 1, "consistency": "strong"
            })
        })
    }

    /// Verify scope locally, deduplicate by signed ID and order oldest first.
    pub fn evidence(
        &self,
        channel: Uuid,
        start: u64,
        end: u64,
        rows: Vec<Value>,
    ) -> Result<PendingEvidence, &'static str> {
        let mut messages = BTreeMap::new();
        let channel = channel.to_string();
        let agents = self.links.keys().cloned().collect();
        let no_edits = HashMap::new();
        let no_deletes = HashSet::new();
        for row in rows {
            let event = signed(row)?;
            let author = event.pubkey.to_hex();
            let link = self.links.get(&author).ok_or("unexpected message author")?;
            if !matches!(
                u32::from(event.kind.as_u16()),
                KIND_STREAM_MESSAGE | KIND_STREAM_MESSAGE_V2
            ) || single_tag(&event, "h")? != channel
            {
                return Err("unexpected persona history source");
            }
            let time = event.created_at.as_secs();
            if !(start..end).contains(&time) || time <= link.linked_at {
                continue;
            }
            if let Some(input) = classify_channel_event(&event, &agents, &no_edits, &no_deletes) {
                if !input.is_workflow_dispatch && !contains_secret_pattern(&input.text) {
                    messages.insert((time, event.id), (link.persona.clone(), input));
                }
            }
        }
        Ok(PendingEvidence {
            owner: self.owner,
            channel,
            messages: messages.into_values().collect(),
        })
    }
}

/// Messages that still require a current withdrawal check.
pub struct PendingEvidence {
    owner: PublicKey,
    channel: String,
    messages: Vec<(String, LearnerInput)>,
}

/// One candidate lesson backed by distinct messages from a single persona.
#[derive(Serialize)]
pub struct Lesson {
    persona: String,
    text: String,
    sources: Vec<String>,
}

/// Rebuild this projection from live sources on every read. A withdrawn
/// message must never survive in a separate copy of a derived lesson.
#[derive(Default)]
pub struct Review {
    /// Chronological signed message excerpts.
    pub messages: Vec<Evidence>,
    /// Proposed lessons, never standing instructions.
    pub lessons: Vec<Lesson>,
}

impl PendingEvidence {
    /// Name the channel explicitly so edits and deletions in system and
    /// unlisted channels remain visible. Also check unscoped NIP-09 events.
    /// Neither query is bounded by the original review period.
    pub fn change_filters(&self) -> Vec<Value> {
        if self.messages.is_empty() {
            return Vec::new();
        }
        let ids: Vec<_> = self
            .messages
            .iter()
            .map(|(_, input)| &input.source.event_id)
            .collect();
        vec![
            json!({"kinds":[KIND_DELETION, KIND_STREAM_MESSAGE_EDIT], "#e":ids,
                "#h":[self.channel], "consistency":"strong"}),
            json!({"kinds":[KIND_DELETION], "#e":ids, "consistency":"strong"}),
        ]
    }

    /// An author or their owning human can withdraw an original. Never
    /// substitute edited text, which may belong to a different assignment.
    pub fn review(self, changes: Vec<Value>) -> Result<Review, &'static str> {
        let authors: HashMap<_, _> = self
            .messages
            .iter()
            .map(|(_, input)| (input.source.event_id.as_str(), &input.source.author))
            .collect();
        let mut withdrawn = HashSet::new();
        for row in changes {
            let event = signed(row)?;
            let id = match u32::from(event.kind.as_u16()) {
                // Match relay ingest and the ACP queue. A query can match any
                // e tag, but only the first valid one identifies the edit target.
                KIND_STREAM_MESSAGE_EDIT if single_tag(&event, "h")? == self.channel => event
                    .tags
                    .iter()
                    .find_map(|tag| match tag.as_slice() {
                        [name, id, ..] if name == "e" => nostr::EventId::from_hex(id).ok(),
                        _ => None,
                    })
                    .ok_or("missing persona edit target")?
                    .to_hex(),
                KIND_DELETION => single_tag(&event, "e")?.to_ascii_lowercase(),
                _ => return Err("unexpected persona change event"),
            };
            if let Some(author) = authors.get(id.as_str()) {
                if event.pubkey == self.owner || event.pubkey.to_hex() == **author {
                    withdrawn.insert(id);
                }
            }
        }
        let mut groups = BTreeMap::<String, Vec<LearnerInput>>::new();
        let mut review = Review::default();
        for (persona, input) in self.messages {
            let id = &input.source.event_id;
            if withdrawn.contains(id) {
                continue;
            }
            let mut text = input.text.chars();
            review.messages.push(Evidence {
                persona: persona.clone(),
                author: input.source.author.clone(),
                created_at: input.created_at,
                event_id: id.clone(),
                excerpt: text.by_ref().take(512).collect(),
                excerpt_truncated: text.next().is_some(),
            });
            groups.entry(persona).or_default().push(input);
        }
        for (persona, inputs) in groups {
            let mut grouped = BTreeMap::<String, Vec<String>>::new();
            for signal in distill_batch(&inputs, &DistillConfig::default()).signals {
                let ids = grouped.entry(signal.text).or_default();
                ids.push(signal.source.event_id);
                ids.extend(signal.extra_sources.into_iter().map(|src| src.event_id));
            }
            for (text, mut sources) in grouped {
                sources.sort();
                sources.dedup();
                review.lessons.push(Lesson {
                    persona: persona.clone(),
                    text,
                    sources,
                });
            }
        }
        review
            .lessons
            .sort_by_key(|l| std::cmp::Reverse(l.sources.len()));
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    fn signed_row(keys: &Keys, kind: u16, tag: [&str; 2], at: u64, text: &str) -> Value {
        json!(EventBuilder::new(Kind::Custom(kind), text)
            .tags([Tag::parse(tag).unwrap()])
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap())
    }

    #[test]
    fn edit_with_secondary_references_only_withdraws_first_valid_target() {
        let owner = Keys::generate();
        let agent = Keys::generate();
        let channel = Uuid::new_v4();
        let link = signed_row(
            &owner,
            30177,
            ["d", &agent.public_key().to_hex()],
            1,
            r#"{"persona_id":"tyr"}"#,
        );
        let roster = Roster::verify(owner.public_key(), vec![link]).unwrap();
        let message = |text: &str| signed_row(&agent, 9, ["h", &channel.to_string()], 2, text);
        let first = message("Always verify the rollback before a migration.");
        let second = message("Always test the backup before a migration.");
        let edit = json!(EventBuilder::new(Kind::Custom(40003), "corrected")
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["e", "malformed"]).unwrap(),
                Tag::parse(["e", first["id"].as_str().unwrap()]).unwrap(),
                Tag::parse(["e", second["id"].as_str().unwrap()]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap());
        // The original edit target may lie outside the review period.
        for rows in [vec![first, second.clone()], vec![second.clone()]] {
            let result = roster
                .evidence(channel, 1, 10, rows)
                .unwrap()
                .review(vec![edit.clone()])
                .unwrap();
            assert_eq!(result.messages.len(), 1);
            assert_eq!(result.messages[0].event_id, second["id"].as_str().unwrap());
            assert_eq!(result.lessons.len(), 1);
            assert_eq!(json!(result.lessons[0].sources), json!([second["id"]]));
        }
    }

    #[test]
    fn lessons_group_distinct_sources_by_persona_and_follow_withdrawals() {
        let owner = Keys::generate();
        let channel = Uuid::new_v4();
        let agents = [Keys::generate(), Keys::generate(), Keys::generate()];
        let mut links = Vec::new();
        let mut messages = Vec::new();
        for (agent, persona) in agents.iter().zip(["tyr", "tyr", "other"]) {
            links.push(signed_row(
                &owner,
                30177,
                ["d", &agent.public_key().to_hex()],
                1,
                &json!({"persona_id":persona}).to_string(),
            ));
            messages.push(signed_row(
                agent,
                9,
                ["h", &channel.to_string()],
                2,
                "Always verify the migration rollback before release.",
            ));
        }
        messages.push(messages[0].clone());
        let roster = Roster::verify(owner.public_key(), links).unwrap();
        let pending = || roster.evidence(channel, 1, 10, messages.clone()).unwrap();
        let first = messages[0]["id"].as_str().unwrap();
        let second = messages[1]["id"].as_str().unwrap();
        let forgery = signed_row(&agents[2], 5, ["e", first], 12, "");
        let full = pending().review(vec![forgery]).unwrap();
        assert_eq!(full.messages.len(), 3);
        assert_eq!(full.lessons.len(), 2);
        assert_eq!(full.lessons[0].sources.len(), 2);
        assert_eq!(full.lessons[0].persona, "tyr");
        let edit = |by: &Keys, target: &str, channel: Uuid| {
            json!(EventBuilder::new(Kind::Custom(40003), "withdrawn")
                .tags([
                    Tag::parse(["h", &channel.to_string()]).unwrap(),
                    Tag::parse(["e", target]).unwrap()
                ])
                .sign_with_keys(by)
                .unwrap())
        };
        let unrelated = pending()
            .review(vec![edit(&agents[2], first, channel)])
            .unwrap();
        assert_eq!(unrelated.messages.len(), 3);
        assert!(pending()
            .review(vec![edit(&owner, first, Uuid::new_v4())])
            .is_err());
        let corrected = pending()
            .review(vec![
                edit(&owner, first, channel),
                signed_row(&owner, 5, ["e", second], 14, ""),
            ])
            .unwrap();
        assert_eq!(corrected.messages.len(), 1);
        assert_eq!(corrected.lessons.len(), 1);
        assert_eq!(corrected.lessons[0].persona, "other");
        let changed = pending()
            .review(vec![
                signed_row(&agents[0], 5, ["e", first], 12, ""),
                edit(&agents[1], second, channel),
            ])
            .unwrap();
        assert_eq!(changed.messages.len(), 1);
        assert_eq!(changed.lessons.len(), 1);
        assert_eq!(changed.lessons[0].persona, "other");
    }
}
