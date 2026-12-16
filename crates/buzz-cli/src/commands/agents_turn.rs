//! `buzz agents turn`: what an agent's turn in a thread produced.
//!
//! A coordinator posts a message that mentions an agent, then asks here for
//! the outcome. An agent harness publishes a NIP-AT transcript (kind 44201)
//! when a turn ends, encrypted to the agent's owner and the owner's live
//! gateways. Its header names each GitHub checkout the agent worked in: the
//! branch, the `HEAD` commit, and whether that commit is pushed. Another
//! owner's agent publishes nothing this signer can read, so its thread
//! replies are the only signal of its turn.
//!
//! The header is the harness's report, not proof. A caller that pins a commit
//! must still fetch that commit from GitHub.

use std::collections::HashMap;
use std::time::Duration;

use buzz_core::kind::KIND_AGENT_SESSION_TRANSCRIPT;
use buzz_sdk::transcript::{open_agent_session_transcript, TranscriptPayload};
use nostr::Event;
use serde_json::Value;
use tokio::time::Instant;

use super::*;

/// Events per read. A turn has at most eight transcript parts.
const PAGE: usize = 100;
/// Most thread replies returned.
const MAX_REPLIES: usize = 20;
/// Transcripts are stamped by the agent's clock and `--after` by the
/// sender's. The transcript read reaches this far before `--after`, so a
/// slow agent clock does not hide the turn; the turn's own end time decides.
const CLOCK_SKEW_SECS: u64 = 300;

/// When `--wait` stops waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Until {
    /// A readable transcript shows the turn ended.
    Completed,
    /// The turn ended, or the agent replied in the thread.
    Replied,
}

/// One `buzz agents turn` request.
pub(crate) struct Request {
    pub agent: String,
    pub channel: uuid::Uuid,
    pub thread: String,
    pub after: Option<String>,
    pub trigger: Option<String>,
    pub wait: Duration,
    pub until: Until,
}

/// Time between reads while waiting: `start`, doubling up to `max`.
#[derive(Clone, Copy)]
pub(crate) struct Poll {
    pub start: Duration,
    pub max: Duration,
}

impl Default for Poll {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(5),
            max: Duration::from_secs(15),
        }
    }
}

struct Snapshot {
    turn: Option<TranscriptPayload>,
    replies: Vec<Event>,
    /// A read returned a full page, so older events may be missing.
    truncated: bool,
}

async fn query(client: &BuzzClient, mut filter: Value) -> Result<Vec<Event>, CliError> {
    filter["consistency"] = json!("strong");
    let raw = client.query(&filter).await?;
    serde_json::from_str(&raw).map_err(|_| CliError::Other("invalid turn lookup response".into()))
}

fn in_channel(event: &Event, channel: uuid::Uuid) -> bool {
    let channel = channel.to_string();
    event
        .tags
        .iter()
        .any(|tag| matches!(tag.as_slice(), [name, value, ..] if name == "h" && *value == channel))
}

/// Whether `event` is a reply in `thread`.
fn in_thread(event: &Event, thread: &str) -> bool {
    buzz_core::nip10::parse_thread_markers(&event.tags)
        .resolve()
        .is_some_and(|(root, _)| root == thread)
}

fn seconds(rfc3339: &str) -> Option<u64> {
    let time = chrono::DateTime::parse_from_rfc3339(rfc3339).ok()?;
    u64::try_from(time.timestamp()).ok()
}

/// The creation time of the `--after` message, which must be in the thread.
async fn floor_of(client: &BuzzClient, request: &Request) -> Result<Option<u64>, CliError> {
    let Some(after) = &request.after else {
        return Ok(None);
    };
    validate_hex64(after)?;
    let found = query(client, json!({"kinds":[9, 40002],"ids":[after],"limit":1})).await?;
    let message = found
        .iter()
        .find(|event| event.id.to_hex() == *after && event.verify().is_ok())
        .ok_or_else(|| CliError::Usage(format!("--after message {after} was not found")))?;
    let of_thread = message.id.to_hex() == request.thread || in_thread(message, &request.thread);
    if !in_channel(message, request.channel) || !of_thread {
        return Err(CliError::Usage(format!(
            "--after message {after} is not in thread {} of channel {}",
            request.thread, request.channel
        )));
    }
    Ok(Some(message.created_at.as_secs()))
}

/// Read the agent's turns and replies once. With a `floor`, the turn is the
/// first that ended at or after it; without one, the latest.
async fn snapshot(
    client: &BuzzClient,
    request: &Request,
    agent: PublicKey,
    floor: Option<u64>,
) -> Result<Snapshot, CliError> {
    let reader = client.keys();
    let scope = json!({
        "authors": [agent.to_hex()],
        "#h": [request.channel.to_string()],
        "#e": [request.thread],
        "limit": PAGE,
    });
    let mut transcripts = scope.clone();
    transcripts["kinds"] = json!([KIND_AGENT_SESSION_TRANSCRIPT]);
    transcripts["#p"] = json!([reader.public_key().to_hex()]);
    let mut messages = scope;
    messages["kinds"] = json!([9, 40002]);
    if let Some(floor) = floor {
        transcripts["since"] = json!(floor.saturating_sub(CLOCK_SKEW_SECS));
        messages["since"] = json!(floor);
    }
    let parts = query(client, transcripts).await?;
    let mut truncated = parts.len() >= PAGE;
    // Every part of a turn repeats the header, so any one part gives it.
    let mut turns: HashMap<String, (u64, TranscriptPayload)> = HashMap::new();
    for part in &parts {
        let Ok((envelope, payload)) = open_agent_session_transcript(reader, &agent, part) else {
            continue;
        };
        if envelope.channel != request.channel || envelope.thread_root.to_hex() != request.thread {
            continue;
        }
        if request
            .trigger
            .as_ref()
            .is_some_and(|id| !payload.triggering_event_ids.contains(id))
        {
            continue;
        }
        let Some(ended) = seconds(&payload.ended_at) else {
            continue;
        };
        if floor.is_none_or(|floor| ended >= floor) {
            turns
                .entry(payload.turn_id.clone())
                .or_insert((ended, payload));
        }
    }
    let ordered = turns.into_values();
    let turn = match floor {
        Some(_) => ordered.min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.turn_id.cmp(&b.1.turn_id))),
        None => ordered.max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.turn_id.cmp(&b.1.turn_id))),
    }
    .map(|(_, payload)| payload);

    let found = query(client, messages).await?;
    truncated |= found.len() >= PAGE;
    let mut replies: Vec<Event> = found
        .into_iter()
        .filter(|event| {
            event.pubkey == agent
                && event.verify().is_ok()
                && in_channel(event, request.channel)
                && in_thread(event, &request.thread)
                && floor.is_none_or(|floor| event.created_at.as_secs() >= floor)
        })
        .collect();
    replies.sort_by_key(|event| (event.created_at, event.id));
    replies.dedup_by_key(|event| event.id);
    if replies.len() > MAX_REPLIES {
        replies.drain(..replies.len() - MAX_REPLIES);
    }
    Ok(Snapshot {
        turn,
        replies,
        truncated,
    })
}

fn output(request: &Request, agent: PublicKey, snapshot: Snapshot) -> Value {
    let status = match (&snapshot.turn, snapshot.replies.is_empty()) {
        (Some(_), _) => "completed",
        (None, false) => "replied",
        (None, true) => "pending",
    };
    let turn = snapshot.turn.map(|turn| {
        json!({
            "turn_id": turn.turn_id,
            "triggering_event_ids":turn.triggering_event_ids,
            "started_at": turn.started_at,
            "ended_at": turn.ended_at,
            "stop_reason": turn.stop_reason,
            "usage": turn.usage,
            "workspace": turn.workspace,
        })
    });
    let replies: Vec<Value> = snapshot
        .replies
        .iter()
        .map(|event| {
            json!({
                "event_id": event.id.to_hex(),
                "created_at": event.created_at.as_secs(),
                "content": event.content,
            })
        })
        .collect();
    json!({
        "status": status,
        "agent": agent.to_hex(),
        "channel": request.channel.to_string(),
        "thread": request.thread,
        "turn": turn,
        "replies": replies,
        "truncated": snapshot.truncated,
    })
}

/// Read the turn, waiting up to `request.wait` for `request.until`. The
/// wait is bounded, and its end is not an error: the status says what is
/// known by then.
pub(crate) async fn read(
    client: &BuzzClient,
    request: &Request,
    poll: Poll,
) -> Result<Value, CliError> {
    validate_hex64(&request.agent)?;
    validate_hex64(&request.thread)?;
    if let Some(id) = &request.trigger {
        validate_hex64(id)?;
    }
    let agent = PublicKey::from_hex(&request.agent).map_err(|e| CliError::Usage(e.to_string()))?;
    let floor = floor_of(client, request).await?;
    let deadline = Instant::now() + request.wait;
    let mut delay = poll.start;
    loop {
        let snapshot = snapshot(client, request, agent, floor).await?;
        let done = match request.until {
            Until::Completed => snapshot.turn.is_some(),
            Until::Replied => snapshot.turn.is_some() || !snapshot.replies.is_empty(),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if done || left.is_zero() {
            return Ok(output(request, agent, snapshot));
        }
        // The last sleep is cut to the deadline, so one read lands on it.
        tokio::time::sleep(delay.min(left)).await;
        delay = (delay * 2).min(poll.max);
    }
}

#[cfg(test)]
#[path = "agents_turn_tests.rs"]
mod tests;
