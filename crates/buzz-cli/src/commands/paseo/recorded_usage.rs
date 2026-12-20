//! Only the gateway copy of NIP-AT is readable here. Do not mix it with
//! owner-only NIP-AM counters or with ACP bridge replay of the same turns.
use super::*;
use buzz_sdk::transcript::{open_agent_session_transcript, TranscriptUsage};
use nostr::Event;
use std::collections::HashSet;

/// Most transcript parts one query reads. Reaching it means older parts may be missing.
const PART_CAP: usize = 128;

fn possibly_truncated(returned: usize) -> bool {
    returned >= PART_CAP
}

fn tokens(usage: &TranscriptUsage) -> Option<u64> {
    usage
        .total_tokens
        .or_else(|| usage.input_tokens?.checked_add(usage.output_tokens?))
}

fn aggregate(
    keys: &Keys,
    authors: &HashSet<PublicKey>,
    events: Vec<Event>,
    now: u64,
) -> Option<u64> {
    let mut seen = HashSet::new();
    let mut total: Option<u64> = None;
    for event in events {
        if !authors.contains(&event.pubkey) {
            continue;
        }
        let Ok((header, payload)) = open_agent_session_transcript(keys, &event.pubkey, &event)
        else {
            continue;
        };
        let Ok(end) = chrono::DateTime::parse_from_rfc3339(&payload.ended_at) else {
            continue;
        };
        let Ok(end) = u64::try_from(end.timestamp()) else {
            continue;
        };
        let Some(count) = payload.usage.as_ref().and_then(tokens) else {
            continue;
        };
        // All parts of one turn carry the same payload, and a retry can re-encrypt it. A
        // harness reuses turn ids across restarts, so the sequence number and times keep
        // distinct turns apart while every part of one turn still maps to one key.
        let turn = (
            event.pubkey,
            header.thread_root,
            header.turn_id,
            payload.turn_seq,
            payload.started_at,
            payload.ended_at,
        );
        if (now.saturating_sub(86400)..=now).contains(&end) && seen.insert(turn) {
            total = Some(total.unwrap_or_default().checked_add(count)?);
        }
    }
    total
}

pub(super) async fn show(client: &BuzzClient, owner: PublicKey) -> Result<(), CliError> {
    let gateway = client.keys().public_key();
    if delegated::live_grant(client, owner, gateway)
        .await?
        .is_none()
    {
        return Err(CliError::Auth("live gateway grant required".into()));
    }
    let now = Timestamp::now().as_secs();
    let authors: HashSet<_> = channel_agents::owned(client, owner, now, &mut Vec::new())
        .await?
        .agents
        .into_iter()
        .map(|agent| agent.pubkey)
        .collect();
    let (total, truncated) = if authors.is_empty() {
        (None, false)
    } else {
        let raw = client
            .query(&json!({
                "kinds":[buzz_core::kind::KIND_AGENT_SESSION_TRANSCRIPT],
                "authors":authors, "#p":[gateway], "since":now.saturating_sub(86400),
                "limit":PART_CAP, "consistency":"strong"
            }))
            .await?;
        let events: Vec<Event> = serde_json::from_str(&raw)
            .map_err(|_| CliError::Other("invalid transcript response".into()))?;
        let truncated = possibly_truncated(events.len());
        (aggregate(client.keys(), &authors, events, now), truncated)
    };
    // `truncated`: the part cap was reached, so `tokens` is a lower bound.
    println!("{}", json!({"tokens":total,"truncated":truncated}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn part_cap_boundary_signals_truncation() {
        assert!(!possibly_truncated(0));
        assert!(!possibly_truncated(PART_CAP - 1));
        assert!(possibly_truncated(PART_CAP));
        assert!(possibly_truncated(PART_CAP + 1));
    }

    #[test]
    fn final_prompt_excludes_cache_breakdowns() {
        let mut usage = TranscriptUsage {
            input_tokens: Some(50),
            cached_read_tokens: Some(40),
            ..Default::default()
        };
        assert_eq!(tokens(&usage), None);
        usage.output_tokens = Some(20);
        assert_eq!(tokens(&usage), Some(70));
        usage.total_tokens = Some(75);
        assert_eq!(tokens(&usage), Some(75));
    }
}

#[cfg(test)]
#[test]
fn transcript_replay_is_scoped_to_recipient_author_and_window() {
    use buzz_sdk::transcript::{
        build_agent_session_transcript, encrypt_part, TranscriptEnvelope, TranscriptPayload,
    };
    let reader = Keys::generate();
    let agent = Keys::generate();
    let authors = HashSet::from([agent.public_key()]);
    let header = TranscriptEnvelope {
        recipient: reader.public_key(),
        thread_root: nostr::EventId::from_byte_array([7; 32]),
        channel: uuid::Uuid::new_v4(),
        turn_id: "first".into(),
        part_index: 0,
        part_count: 2,
    };
    let payload: TranscriptPayload = serde_json::from_value(json!({
        "v":1, "turn_id":"first", "turn_seq":1, "thread_root":header.thread_root,
        "started_at":"2026-01-01T00:00:00Z", "ended_at":"2026-01-01T00:00:01Z",
        "stop_reason":"end_turn", "usage":{"totalTokens":100}
    }))
    .unwrap();
    let part = |index| {
        let content = encrypt_part(&agent, &header.recipient, &payload).unwrap();
        build_agent_session_transcript(
            &TranscriptEnvelope {
                part_index: index,
                ..header.clone()
            },
            &content,
        )
        .unwrap()
        .sign_with_keys(&agent)
        .unwrap()
    };
    let events = vec![part(0), part(1), part(0)];
    let now = 1767225602;
    assert_eq!(aggregate(&reader, &authors, events.clone(), now), Some(100));
    assert_eq!(
        aggregate(&reader, &authors, events.clone(), now + 86400),
        None
    );
    assert_eq!(
        aggregate(&reader, &HashSet::new(), events.clone(), now),
        None
    );
    assert_eq!(aggregate(&Keys::generate(), &authors, events, now), None);
}

#[cfg(test)]
#[test]
fn reused_turn_ids_stay_distinct_while_parts_deduplicate() {
    use buzz_sdk::transcript::{
        build_agent_session_transcript, encrypt_part, TranscriptEnvelope, TranscriptPayload,
    };
    let reader = Keys::generate();
    let agent = Keys::generate();
    let authors = HashSet::from([agent.public_key()]);
    let base = TranscriptEnvelope {
        recipient: reader.public_key(),
        thread_root: nostr::EventId::from_byte_array([7; 32]),
        channel: uuid::Uuid::new_v4(),
        turn_id: "reused".into(),
        part_index: 0,
        part_count: 2,
    };
    // Same thread root and turn id; a restarted harness restarts its sequence.
    let part = |seq: u64, second: u8, tokens: u64, index: usize| {
        let payload: TranscriptPayload = serde_json::from_value(json!({
            "v":1, "turn_id":"reused", "turn_seq":seq, "thread_root":base.thread_root,
            "started_at":format!("2026-01-01T00:00:{:02}Z", second),
            "ended_at":format!("2026-01-01T00:00:{:02}Z", second + 1),
            "stop_reason":"end_turn", "usage":{"totalTokens":tokens}
        }))
        .unwrap();
        let content = encrypt_part(&agent, &base.recipient, &payload).unwrap();
        build_agent_session_transcript(
            &TranscriptEnvelope {
                part_index: index,
                ..base.clone()
            },
            &content,
        )
        .unwrap()
        .sign_with_keys(&agent)
        .unwrap()
    };
    let events = vec![
        part(1, 0, 100, 0),
        part(1, 0, 100, 1),
        part(1, 0, 100, 0),
        part(1, 10, 40, 0),
        part(1, 10, 40, 1),
    ];
    assert_eq!(aggregate(&reader, &authors, events, 1767225620), Some(140));
}
