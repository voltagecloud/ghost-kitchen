//! Progress summaries: short, agent-signed status lines in a thread.
//!
//! A summary is a kind `9` thread reply with one structured tag:
//!
//! ```text
//! ["buzz-progress", "1", <state>, <work item id or "">]
//! ```
//!
//! plus the channel `h` tag, one `reply`-marked `e` tag naming the root and the agent's NIP-OA
//! `auth` tag. Members of the channel read it through the relay's usual
//! membership gate. See `voltage/paseo-public-workspaces.md`, Decision 2.
//!
//! This module builds and parses summaries and holds the reader rule
//! ([`read_thread`]), so the harness, the CLI, the Paseo panels and the bridge
//! all apply one rule.

use std::collections::BTreeMap;
use std::fmt;

use nostr::{Event, EventBuilder, EventId, Kind, PublicKey, Tag};
use uuid::Uuid;

use crate::SdkError;

/// Tag name of a progress summary.
pub const PROGRESS_TAG: &str = "buzz-progress";
/// Tag name of a thread stop or resume control (Decision 5).
pub const THREAD_CONTROL_TAG: &str = "buzz-thread-control";
/// The only summary format version.
pub const VERSION: &str = "1";
/// Maximum summary length, in characters.
pub const MAX_TEXT_CHARS: usize = 280;
/// Maximum work item id length, in characters.
pub const MAX_WORK_ITEM_CHARS: usize = 128;
/// A `working` summary older than this shows as Unknown (decision D5).
pub const FRESH_SECS: u64 = 600;
/// At most one summary per agent and thread in this many seconds, plus one
/// on each state change.
pub const RATE_SECS: u64 = 120;
/// Clock skew tolerated for a summary dated in the future.
const FUTURE_SKEW_SECS: u64 = 60;

/// What an agent reports about its work in the thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum State {
    /// Working on the thread now.
    Working,
    /// Waiting on another agent or an external result.
    Waiting,
    /// Blocked and cannot continue.
    Blocked,
    /// Needs a decision from its owner; the text names it.
    NeedsYou,
    /// Not working on the thread.
    Stopped,
}

impl State {
    /// Every state, in wire order.
    pub const ALL: [State; 5] = [
        State::Working,
        State::Waiting,
        State::Blocked,
        State::NeedsYou,
        State::Stopped,
    ];

    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "waiting",
            State::Blocked => "blocked",
            State::NeedsYou => "needs-you",
            State::Stopped => "stopped",
        }
    }

    /// Parse a wire value. Unknown values are `None`.
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == value)
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn refused(reason: &str) -> SdkError {
    SdkError::InvalidInput(format!(
        "progress summary refused: {reason}. A summary is at most {MAX_TEXT_CHARS} characters, \
         with no @ mentions, no nostr: references and no code fences."
    ))
}

/// Check the content rules for a summary's text: not empty, at most
/// [`MAX_TEXT_CHARS`] characters, no `@` (mentions), no `nostr:` references,
/// no code fences. The error text tells the agent which rule it broke.
pub fn validate_text(text: &str) -> Result<(), SdkError> {
    if text.trim().is_empty() {
        return Err(refused("the text is empty"));
    }
    let chars = text.chars().count();
    if chars > MAX_TEXT_CHARS {
        return Err(refused(&format!("the text has {chars} characters")));
    }
    if text.contains('@') {
        return Err(refused("the text contains '@'"));
    }
    if text.to_ascii_lowercase().contains("nostr:") {
        return Err(refused("the text contains a nostr: reference"));
    }
    if text.contains("```") || text.contains("~~~") {
        return Err(refused("the text contains a code fence"));
    }
    Ok(())
}

fn validate_work_item(item: &str) -> Result<(), SdkError> {
    if item.chars().count() > MAX_WORK_ITEM_CHARS
        || item.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(SdkError::InvalidInput(format!(
            "work item id must be at most {MAX_WORK_ITEM_CHARS} characters without spaces"
        )));
    }
    Ok(())
}

/// Build an unsigned summary reply in `channel`'s thread `root`.
///
/// The caller signs it with the agent key and adds the agent's NIP-OA `auth`
/// tag (the CLI's `sign_event` does both); readers ignore a summary without a
/// valid attestation.
pub fn build(
    channel: Uuid,
    root: EventId,
    state: State,
    work_item: Option<&str>,
    text: &str,
) -> Result<EventBuilder, SdkError> {
    validate_text(text)?;
    let work_item = work_item.unwrap_or_default();
    validate_work_item(work_item)?;
    let tags = [
        vec!["h".to_string(), channel.to_string()],
        // Buzz's direct reply to a thread root: one `reply`-marked `e` tag,
        // so NIP-10 readers place the summary in the thread.
        vec!["e".into(), root.to_hex(), String::new(), "reply".into()],
        vec![
            PROGRESS_TAG.into(),
            VERSION.into(),
            state.as_str().into(),
            work_item.into(),
        ],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
    Ok(EventBuilder::new(Kind::Custom(9), text).tags(tags))
}

/// Whether a tag name marks an event that the harness never turns into a
/// prompt and leaves out of thread context: a progress summary or a thread
/// control.
pub fn is_marker_tag(name: &str) -> bool {
    name == PROGRESS_TAG || name == THREAD_CONTROL_TAG
}

/// Whether `event` carries a [`PROGRESS_TAG`] or [`THREAD_CONTROL_TAG`] tag,
/// valid or not.
pub fn is_marked(event: &Event) -> bool {
    event
        .tags
        .iter()
        .filter_map(|t| t.as_slice().first())
        .any(|name| is_marker_tag(name))
}

/// A verified progress summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// The summary event.
    pub id: EventId,
    /// The agent that signed it.
    pub agent: PublicKey,
    /// The agent's owner, proven by its NIP-OA attestation.
    pub owner: PublicKey,
    /// The channel (`h` tag).
    pub channel: Uuid,
    /// The thread root.
    pub root: EventId,
    /// The reported state.
    pub state: State,
    /// The board work item, when one is named.
    pub work_item: Option<String>,
    /// The summary text.
    pub text: String,
    /// Signed creation time, in seconds.
    pub created_at: u64,
}

/// Why an event is not a usable summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// Malformed tag, kind, route or content.
    Malformed(&'static str),
    /// Signature or NIP-OA attestation missing or invalid.
    Unverified,
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Invalid::Malformed(why) => write!(f, "malformed progress summary: {why}"),
            Invalid::Unverified => f.write_str("progress summary without a valid attestation"),
        }
    }
}

fn tags_named<'a>(event: &'a Event, name: &'a str) -> impl Iterator<Item = &'a [String]> + 'a {
    event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(move |t| t.first().map(String::as_str) == Some(name))
}

/// Parse a summary. `Ok(None)` when `event` carries no [`PROGRESS_TAG`].
///
/// A summary must be a signed kind `9` with exactly one progress tag of
/// version `1` and a known state, one canonical `h` channel, one root `e` tag,
/// text that passes [`validate_text`], and exactly one NIP-OA `auth` tag that
/// attests the signer. Anything else is an error, and readers ignore it.
pub fn parse(event: &Event) -> Result<Option<Summary>, Invalid> {
    let mut progress = tags_named(event, PROGRESS_TAG);
    let Some(tag) = progress.next() else {
        return Ok(None);
    };
    if progress.next().is_some() || tag.len() != 4 {
        return Err(Invalid::Malformed("progress tag"));
    }
    if tag[1] != VERSION {
        return Err(Invalid::Malformed("version"));
    }
    let state = State::parse(&tag[2]).ok_or(Invalid::Malformed("state"))?;
    let work_item = (!tag[3].is_empty()).then(|| tag[3].clone());
    if work_item
        .as_deref()
        .is_some_and(|w| validate_work_item(w).is_err())
    {
        return Err(Invalid::Malformed("work item"));
    }
    if event.kind != Kind::Custom(9) {
        return Err(Invalid::Malformed("kind"));
    }
    let channel = match tags_named(event, "h").collect::<Vec<_>>().as_slice() {
        [h] if h.len() >= 2 => Uuid::parse_str(&h[1])
            .ok()
            .filter(|c| c.to_string() == h[1])
            .ok_or(Invalid::Malformed("channel"))?,
        _ => return Err(Invalid::Malformed("channel")),
    };
    // A summary replies directly to the thread root: exactly one `e` tag,
    // marked `reply` (Buzz's direct reply) or `root` (NIP-10).
    let root = match tags_named(event, "e").collect::<Vec<_>>().as_slice() {
        [e] if matches!(e.get(3).map(String::as_str), Some("reply" | "root")) => {
            EventId::from_hex(&e[1]).map_err(|_| Invalid::Malformed("root"))?
        }
        _ => return Err(Invalid::Malformed("root")),
    };
    if validate_text(&event.content).is_err() {
        return Err(Invalid::Malformed("content"));
    }
    if event.verify().is_err() {
        return Err(Invalid::Unverified);
    }
    let owner = match tags_named(event, "auth").collect::<Vec<_>>().as_slice() {
        [auth] => {
            let json = serde_json::to_string(auth).map_err(|_| Invalid::Unverified)?;
            crate::nip_oa::verify_auth_tag_for_auth_event(
                &json,
                &event.pubkey,
                event.created_at.as_secs(),
            )
            .map_err(|_| Invalid::Unverified)?
        }
        _ => return Err(Invalid::Unverified),
    };
    Ok(Some(Summary {
        id: event.id,
        agent: event.pubkey,
        owner,
        channel,
        root,
        state,
        work_item,
        text: event.content.clone(),
        created_at: event.created_at.as_secs(),
    }))
}

/// Why a row shows Unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    /// The newest summary says `working` but is older than [`FRESH_SECS`]
    /// (or dated in the future).
    NoFreshProgress,
    /// The agent's summaries carry no valid NIP-OA attestation.
    UnverifiedAgent,
    /// The agent's owner is not a public owner in the channel now.
    OwnerPrivate,
}

impl Unknown {
    /// The reason as the panels show it.
    pub fn reason(self) -> &'static str {
        match self {
            Unknown::NoFreshProgress => "no fresh progress",
            Unknown::UnverifiedAgent => "unverified agent",
            Unknown::OwnerPrivate => "owner keeps activity private",
        }
    }
}

/// What a reader shows for one agent in a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Shown as the state of the newest summary.
    Reported(State),
    /// Shown as Unknown, never as working.
    Unknown(Unknown),
}

/// One agent's progress in a thread, after the reader rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProgress {
    /// What to show.
    pub status: Status,
    /// The newest verified summary, when there is one. For `needs-you` its
    /// text is the decision.
    pub newest: Option<Summary>,
    /// Verified summaries from this agent in the thread.
    pub count: usize,
}

/// The reader rule for one summary: `working` counts only while it is at
/// most [`FRESH_SECS`] old; every other state shows as reported.
pub fn status(summary: &Summary, now: u64) -> Status {
    let fresh = summary.created_at <= now.saturating_add(FUTURE_SKEW_SECS)
        && now.saturating_sub(summary.created_at) <= FRESH_SECS;
    match summary.state {
        State::Working if !fresh => Status::Unknown(Unknown::NoFreshProgress),
        state => Status::Reported(state),
    }
}

/// Apply the reader rule to the events of one thread.
///
/// Considers only summaries in `channel` under `root`. For each agent it
/// takes the newest verified summary, by (`created_at`, id). A key whose
/// summaries all fail verification shows **Unknown: unverified agent**. A
/// summary whose attested owner `is_public` rejects (a private owner in the
/// channel now, Decision 1) shows **Unknown: owner keeps activity private**;
/// the caller reads the owners' `30621` records and must treat a failed read
/// as private. Events without a progress tag are ignored.
pub fn read_thread(
    events: &[Event],
    channel: Uuid,
    root: EventId,
    now: u64,
    is_public: impl Fn(&PublicKey) -> bool,
) -> BTreeMap<PublicKey, AgentProgress> {
    let mut verified: BTreeMap<PublicKey, (Summary, usize)> = BTreeMap::new();
    let mut unverified: Vec<PublicKey> = Vec::new();
    for event in events {
        match parse(event) {
            Ok(Some(summary)) if summary.channel == channel && summary.root == root => {
                let entry = verified
                    .entry(summary.agent)
                    .or_insert_with(|| (summary.clone(), 0));
                entry.1 += 1;
                if (summary.created_at, summary.id) > (entry.0.created_at, entry.0.id) {
                    entry.0 = summary;
                }
            }
            Err(Invalid::Unverified) if routed_to(event, channel, root) => {
                unverified.push(event.pubkey);
            }
            _ => {}
        }
    }
    let mut out: BTreeMap<PublicKey, AgentProgress> = unverified
        .into_iter()
        .map(|agent| {
            (
                agent,
                AgentProgress {
                    status: Status::Unknown(Unknown::UnverifiedAgent),
                    newest: None,
                    count: 0,
                },
            )
        })
        .collect();
    for (agent, (newest, count)) in verified {
        let status = if is_public(&newest.owner) {
            status(&newest, now)
        } else {
            Status::Unknown(Unknown::OwnerPrivate)
        };
        out.insert(
            agent,
            AgentProgress {
                status,
                newest: Some(newest),
                count,
            },
        );
    }
    out
}

/// Whether `event` names `channel` and `root`, for an unverified summary.
fn routed_to(event: &Event, channel: Uuid, root: EventId) -> bool {
    let channel = channel.to_string();
    let root = root.to_hex();
    tags_named(event, "h").any(|h| h.get(1) == Some(&channel))
        && tags_named(event, "e").any(|e| e.get(1) == Some(&root))
}

/// The rate rule: seconds until a summary in `state` may be posted, given the
/// agent's previous summary in the thread (`last` = its state and time), or
/// `None` when it may be posted now. A state change always posts.
pub fn wait_secs(last: Option<(State, u64)>, state: State, now: u64) -> Option<u64> {
    let (last_state, at) = last?;
    let elapsed = now.saturating_sub(at);
    (last_state == state && elapsed < RATE_SECS).then(|| RATE_SECS - elapsed)
}

/// The decision in a turn's text whose first line is `Needs you: <decision>`
/// (case-insensitive), as the agents panel reads it. `None` otherwise.
pub fn needs_you(turn_text: &str) -> Option<&str> {
    let first = turn_text.trim_start().lines().next()?;
    let prefix = "needs you:";
    // Compare bytes: a byte slice of `first` can end inside a multi-byte
    // character. The prefix is ASCII, so the split after a match is safe.
    let head = first.as_bytes().get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    let decision = first.get(prefix.len()..)?.trim();
    (!decision.is_empty()).then_some(decision)
}

#[cfg(test)]
#[path = "progress_tests.rs"]
mod tests;
