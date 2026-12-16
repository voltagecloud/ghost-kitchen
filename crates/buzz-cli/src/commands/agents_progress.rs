//! `buzz agents progress`: an agent posts a progress summary in its thread.
//!
//! See `voltage/paseo-public-workspaces.md`, Decision 2. The command refuses
//! when the owner is not a public owner in the channel (or that cannot be
//! read), when the text breaks the content rules, and when the rate rule has
//! no slot; each refusal says why and posts nothing.

use buzz_sdk::progress::{self, State};
use nostr::{EventId, PublicKey};
use serde_json::json;
use uuid::Uuid;

use crate::client::BuzzClient;
use crate::error::CliError;

/// The harness's binding for a thread-bound session.
const BOUND_SESSION_ENV: &str = "BUZZ_ACP_BOUND_SESSION";
/// Own recent replies read for the rate rule.
const RATE_READ_LIMIT: u64 = 50;

/// The thread to post in: both flags, or the bound session's thread.
fn route(
    channel: Option<Uuid>,
    thread: Option<String>,
    bound: Option<&str>,
) -> Result<(Uuid, EventId), CliError> {
    if let (Some(channel), Some(thread)) = (channel, thread) {
        return Ok((channel, crate::validate::parse_event_id(&thread)?));
    }
    let missing = || {
        CliError::Usage(format!(
            "no thread: pass --channel and --thread, or run inside a thread-bound session ({BOUND_SESSION_ENV})"
        ))
    };
    let binding: serde_json::Value =
        serde_json::from_str(bound.ok_or_else(missing)?).map_err(|_| missing())?;
    let channel = binding["channel_id"]
        .as_str()
        .and_then(|c| Uuid::parse_str(c).ok())
        .ok_or_else(missing)?;
    let root = binding["thread_root"].as_str().ok_or_else(missing)?;
    Ok((channel, crate::validate::parse_event_id(root)?))
}

/// The newest summary state and time among `events` (this agent's replies).
fn last_summary(events: &[nostr::Event]) -> Option<(State, u64)> {
    events
        .iter()
        .filter_map(|event| {
            let tag = event
                .tags
                .iter()
                .map(|t| t.as_slice())
                .find(|t| t.first().map(String::as_str) == Some(progress::PROGRESS_TAG))?;
            let state = State::parse(tag.get(2)?)?;
            Some((event.created_at.as_secs(), event.id, state))
        })
        .max_by_key(|(at, id, _)| (*at, *id))
        .map(|(at, _, state)| (state, at))
}

/// The command's two refusals: a private owner posts nothing (Decision 1),
/// and a repeated state waits for its rate slot. `last` is the agent's newest
/// summary in the thread.
fn may_post(
    public: bool,
    last: Option<(State, u64)>,
    state: State,
    now: u64,
) -> Result<(), CliError> {
    if !public {
        return Err(CliError::Usage(
            "activity in this channel is private: the owner's workspace is not public, so no summary was posted".into(),
        ));
    }
    if let Some(wait) = progress::wait_secs(last, state, now) {
        return Err(CliError::Usage(format!(
            "rate limited: one summary per {} seconds unless the state changes; next slot in {wait} seconds",
            progress::RATE_SECS
        )));
    }
    Ok(())
}

pub(super) async fn run(
    client: &BuzzClient,
    state: &str,
    text: &str,
    work_item: Option<&str>,
    channel: Option<Uuid>,
    thread: Option<String>,
) -> Result<(), CliError> {
    let owner = client
        .auth_tag_owner_hex()
        .and_then(|hex| PublicKey::from_hex(&hex).ok())
        .ok_or_else(|| CliError::Auth("progress summaries require an agent identity".into()))?;
    let state = State::parse(state).ok_or_else(|| {
        CliError::Usage("--state must be working, waiting, blocked, needs-you or stopped".into())
    })?;
    let builder = route(
        channel,
        thread,
        std::env::var(BOUND_SESSION_ENV).ok().as_deref(),
    )
    .and_then(|(channel, root)| {
        progress::build(channel, root, state, work_item, text)
            .map(|builder| (channel, root, builder))
            .map_err(|e| CliError::Usage(e.to_string()))
    });
    let (channel, root, builder) = builder?;
    let public = crate::commands::paseo::workspaces::public_owner(client, owner, channel).await?;
    may_post(public, None, state, 0)?;
    let me = client.keys().public_key();
    let raw = client
        .query(&json!({
            "kinds": [9], "authors": [me.to_hex()], "#e": [root.to_hex()],
            "#h": [channel.to_string()], "limit": RATE_READ_LIMIT,
        }))
        .await?;
    let own: Vec<nostr::Event> = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid summary response: {e}")))?;
    let now = nostr::Timestamp::now().as_secs();
    may_post(public, last_summary(&own), state, now)?;
    println!(
        "{}",
        client.submit_event(client.sign_event(builder)?).await?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn route_prefers_flags_then_bound_thread() {
        let c = Uuid::new_v4();
        let flags = route(Some(c), Some(ROOT.into()), Some("{}")).unwrap();
        assert_eq!(flags, (c, EventId::from_hex(ROOT).unwrap()));
        let bound = json!({"channel_id": c, "thread_root": ROOT}).to_string();
        assert_eq!(route(None, None, Some(&bound)).unwrap(), flags);
    }

    #[test]
    fn route_refuses_without_a_thread() {
        let dm = json!({"dm_channel_id": Uuid::new_v4()}).to_string();
        for bound in [None, Some("not json"), Some(dm.as_str())] {
            let err = route(None, None, bound).unwrap_err().to_string();
            assert!(err.contains("--channel and --thread"), "{err}");
        }
    }

    #[test]
    fn a_private_owner_posts_nothing() {
        let err = may_post(false, None, State::Working, 0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("activity in this channel is private"), "{err}");
        assert!(may_post(true, None, State::Working, 0).is_ok());
    }

    #[test]
    fn a_repeated_state_waits_for_its_rate_slot() {
        let last = Some((State::Working, 100));
        let err = may_post(true, last, State::Working, 110)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("rate limited") && err.contains("next slot in"),
            "{err}"
        );
        assert!(may_post(true, last, State::Working, 100 + progress::RATE_SECS).is_ok());
        assert!(
            may_post(true, last, State::Stopped, 110).is_ok(),
            "a state change posts"
        );
    }

    #[test]
    fn last_summary_takes_the_newest_progress_reply() {
        let keys = nostr::Keys::generate();
        let at = |state: State, secs: u64| {
            progress::build(Uuid::new_v4(), EventId::all_zeros(), state, None, "text")
                .unwrap()
                .custom_created_at(nostr::Timestamp::from(secs))
                .sign_with_keys(&keys)
                .unwrap()
        };
        let plain = nostr::EventBuilder::new(nostr::Kind::Custom(9), "reply")
            .custom_created_at(nostr::Timestamp::from(300))
            .sign_with_keys(&keys)
            .unwrap();
        let events = [at(State::Working, 100), at(State::Stopped, 200), plain];
        assert_eq!(last_summary(&events), Some((State::Stopped, 200)));
        assert_eq!(last_summary(&[]), None);
    }
}
