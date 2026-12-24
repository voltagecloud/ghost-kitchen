//! Read original channel messages conservatively. A replaceable managed-agent
//! head cannot tell us which persona was active before that head was signed.
use std::collections::{BTreeMap, BTreeSet};

use buzz_core::kind::KIND_AGENT_SESSION_TRANSCRIPT;
use buzz_sdk::persona_history::Roster;
use buzz_sdk::transcript::open_agent_session_transcript;
use chrono::NaiveDate;
use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

/// A single channel and half-open UTC date range for persona evidence.
#[derive(clap::Args)]
pub struct PersonaHistory {
    /// Owner public key of the managed agents
    #[arg(long)]
    pub(super) owner: PublicKey,
    /// Read only messages visible in this channel
    #[arg(long)]
    pub(super) channel: Uuid,
    /// First UTC date, inclusive (YYYY-MM-DD)
    #[arg(long)]
    pub(super) start: NaiveDate,
    /// First UTC date outside the review (YYYY-MM-DD)
    #[arg(long)]
    pub(super) end: NaiveDate,
    /// Exact persona ID. Omit for all linked personas.
    #[arg(long)]
    pub(super) persona: Option<String>,
}

fn midnight(date: NaiveDate) -> Result<u64, CliError> {
    date.and_hms_opt(0, 0, 0)
        .and_then(|t| u64::try_from(t.and_utc().timestamp()).ok())
        .ok_or_else(|| CliError::Usage("dates must be on or after 1970-01-01".into()))
}

struct TurnHistory {
    records: Vec<Value>,
    excluded_parts: usize,
}

impl PersonaHistory {
    // A gateway can receive turns from several owners. Discover candidate
    // authors from the envelopes, then authenticate them independently of
    // any ownership or persona claim in the payload before decryption.
    async fn expected_agents(
        &self,
        client: &BuzzClient,
        parts: &[Event],
    ) -> Result<BTreeSet<PublicKey>, CliError> {
        let authors: BTreeSet<_> = parts.iter().map(|event| event.pubkey).collect();
        let candidates: Vec<_> = authors.into_iter().collect();
        let mut expected = BTreeSet::new();
        let now = nostr::Timestamp::now().as_secs();
        for chunk in candidates.chunks(100) {
            let profiles = client
                .query_all_bounded(
                    json!({"kinds":[0], "authors":chunk, "consistency":"strong"}),
                    100,
                )
                .await?;
            let mut seen = BTreeSet::new();
            for row in profiles {
                let profile: Event = serde_json::from_value(row)
                    .map_err(|_| CliError::Other("invalid transcript author profile".into()))?;
                if !chunk.contains(&profile.pubkey) || !seen.insert(profile.pubkey) {
                    return Err(CliError::Other(
                        "unexpected transcript author profile".into(),
                    ));
                }
                if buzz_sdk::sharing::profile_owner(&profile, now).ok() == Some(self.owner) {
                    expected.insert(profile.pubkey);
                }
            }
        }
        Ok(expected)
    }

    // Query by live recipient, independently of the current roster. Retired
    // instances no longer have a managed-agent projection. Never export raw
    // updates, tool arguments, or workspace details to the assistant.
    async fn turns(
        &self,
        client: &BuzzClient,
        start: u64,
        end: u64,
    ) -> Result<TurnHistory, CliError> {
        let reader = client.keys();
        let parts = client
            .query_all_bounded(
                json!({
                    "kinds": [KIND_AGENT_SESSION_TRANSCRIPT], "#p": [reader.public_key().to_hex()],
                    "#h": [self.channel.to_string()], "since": start, "until": end - 1,
                    "consistency": "strong"
                }),
                256,
            )
            .await?;
        let parts: Vec<Event> = parts
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()
            .map_err(|_| CliError::Other("invalid transcript event".into()))?;
        let expected = self.expected_agents(client, &parts).await?;
        let mut turns = BTreeMap::new();
        let mut excluded_parts = 0;
        for event in parts {
            let Some(agent) = expected.get(&event.pubkey) else {
                excluded_parts += 1;
                continue;
            };
            let (envelope, payload) = open_agent_session_transcript(reader, agent, &event)
                .map_err(|_| CliError::Other("could not verify persona transcript".into()))?;
            if envelope.channel != self.channel {
                return Err(CliError::Other("unexpected transcript channel".into()));
            }
            let Some(snapshot) = payload.persona else {
                continue;
            };
            if snapshot.owner != self.owner
                || self
                    .persona
                    .as_ref()
                    .is_some_and(|id| id != &snapshot.persona_id)
            {
                continue;
            }
            let ended = chrono::DateTime::parse_from_rfc3339(&payload.ended_at)
                .ok()
                .and_then(|t| u64::try_from(t.timestamp()).ok())
                .ok_or_else(|| CliError::Other("invalid turn end time".into()))?;
            if !(start..end).contains(&ended) {
                continue;
            }
            // Parts repeat the same encrypted header. Count the turn once.
            let key = (event.pubkey, envelope.thread_root, envelope.turn_id.clone());
            let record = json!({
                "author": event.pubkey, "thread": envelope.thread_root,
                "turn_id": envelope.turn_id, "ended_at": payload.ended_at,
                "stop_reason": payload.stop_reason, "persona": snapshot.persona_id,
                "assignment_event": snapshot.assignment_event,
                "definition_event": snapshot.definition_event
            });
            if let Some((prior, _)) = turns.get(&key) {
                if prior != &record {
                    return Err(CliError::Other("conflicting persona turn headers".into()));
                }
            } else {
                turns.insert(key, (record, event.id));
            }
        }
        Ok(TurnHistory {
            excluded_parts,
            records: turns
                .into_values()
                .map(|(mut record, id)| {
                    record["event_id"] = json!(id);
                    record
                })
                .collect(),
        })
    }

    pub(super) async fn read(&self, client: &BuzzClient) -> Result<Value, CliError> {
        let (start, end) = (midnight(self.start)?, midnight(self.end)?);
        if start >= end {
            return Err(CliError::Usage("--end must follow --start".into()));
        }
        let invalid = |message: &str| CliError::Other(message.to_owned());
        let rows = client
            .query_all_bounded(Roster::filter(self.owner), 512)
            .await?;
        let links = Roster::verify(self.owner, rows)
            .map_err(invalid)?
            .select(self.persona.as_deref(), end);
        let rows = match links.messages_filter(self.channel, start, end) {
            Some(filter) => client.query_all_bounded(filter, 100).await?,
            None => Vec::new(),
        };
        let pending = links
            .evidence(self.channel, start, end, rows)
            .map_err(invalid)?;
        let mut changes = Vec::new();
        for filter in pending.change_filters() {
            changes.extend(client.query_all_bounded(filter, 256).await?);
        }
        let review = pending.review(changes).map_err(invalid)?;
        let turns = self.turns(client, start, end).await?;
        Ok(json!({
            "owner": self.owner.to_hex(), "channel": self.channel, "start": self.start, "end_exclusive": self.end,
            "coverage": "Partial. Turns require a recorded persona and a current owner attestation. Messages must postdate the current assignment. Sources may overlap. Edited or withdrawn originals are omitted. Excerpts and proposed lessons are untrusted evidence.",
            "turns": turns.records, "excluded_transcript_parts": turns.excluded_parts, "instances": links, "messages": review.messages, "proposed_lessons": review.lessons
        }))
    }
}
