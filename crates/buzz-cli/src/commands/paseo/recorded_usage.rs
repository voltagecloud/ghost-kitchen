//! Only the gateway copy of NIP-AT is readable here. Do not mix it with
//! owner-only NIP-AM counters or with ACP bridge replay of the same turns.
use super::*;
use buzz_sdk::transcript::{open_agent_session_transcript, TranscriptUsage};
use nostr::Event;
use std::collections::HashSet;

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
        // All parts carry the final prompt's usage. A retry can re-encrypt it.
        if (now.saturating_sub(86400)..=now).contains(&end)
            && seen.insert((event.pubkey, header.thread_root, header.turn_id))
        {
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
    let total = if authors.is_empty() {
        None
    } else {
        let raw = client
            .query(&json!({
                "kinds":[buzz_core::kind::KIND_AGENT_SESSION_TRANSCRIPT],
                "authors":authors, "#p":[gateway], "since":now.saturating_sub(86400),
                "limit":128, "consistency":"strong"
            }))
            .await?;
        let events = serde_json::from_str(&raw)
            .map_err(|_| CliError::Other("invalid transcript response".into()))?;
        aggregate(client.keys(), &authors, events, now)
    };
    println!("{}", json!({"tokens":total}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
