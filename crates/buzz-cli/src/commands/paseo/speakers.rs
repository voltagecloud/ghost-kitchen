//! Verified authors of shared-thread messages, for the speaker labels of the
//! Buzz threads plugin. A label comes from the signed event, never from the
//! `[Name]` text the bridge writes in front of a post.
use std::collections::{HashMap, HashSet};

use nostr::{Event, EventId, PublicKey};
use serde_json::{json, Value};

use crate::{client::BuzzClient, error::CliError, validate::validate_uuid};
use buzz_core::kind::KIND_THREAD_WINDOW_BOUNDS;

/// Most events one call looks up.
const MAX_EVENTS: usize = 64;
/// The thread message kinds a shared-thread session shows (chat and stream).
const KINDS: [u16; 2] = [9, 40002];
/// Longest name returned, in characters.
const NAME_CHARS: usize = 64;
/// Largest profile read, as in the bridge's labels.
const PROFILE_BYTES: usize = 64 * 1024;
/// Thread windows the relay serves in one query (NIP-CW).
const WINDOWS_PER_QUERY: usize = 4;

#[derive(clap::Args)]
pub(crate) struct SpeakersArgs {
    /// The channel the events were posted in.
    #[arg(long)]
    channel: String,
    /// A thread message to look up; repeat for up to 64.
    #[arg(long = "event", required = true, value_name = "EVENT_ID")]
    events: Vec<EventId>,
    /// The owner this key acts for; their posts are marked `you`.
    #[arg(long)]
    owner: Option<PublicKey>,
}

/// Print one JSON array with an entry for each requested event that the relay
/// returns in `--channel` with a valid signature:
/// `{id, root, kind, author, name, agent, owner?, you, created_at, content}`.
/// `root` is the thread root by NIP-10 (the event itself for a root). `agent`
/// is true only when the event carries exactly one valid NIP-OA `auth` tag
/// whose conditions it meets; `owner` is then the attesting key. `name` is the
/// author's profile name, or null. `you` is true when `--owner` or this
/// command's own signing key wrote the event. An event the relay does not
/// return, or whose thread it no longer serves to this key, is left out; a
/// failed read is an error.
///
/// After reading the events, the command asks the relay for a thread window
/// of each event's thread. The relay serves a window only after checking the
/// reader's channel access on its writer, not its cached access set, and signs
/// its bounds. An event whose thread gets no bounds is left out, so access
/// removed before that check ends releases nothing.
pub(super) async fn dispatch(args: SpeakersArgs, client: &BuzzClient) -> Result<(), CliError> {
    let rows = lookup(client, &args.channel, &args.events, args.owner).await?;
    println!("{}", Value::Array(rows));
    Ok(())
}

async fn lookup(
    client: &BuzzClient,
    channel: &str,
    events: &[EventId],
    owner: Option<PublicKey>,
) -> Result<Vec<Value>, CliError> {
    validate_uuid(channel)?;
    let channel = channel.to_ascii_lowercase();
    let wanted: HashSet<EventId> = events.iter().copied().collect();
    if wanted.len() > MAX_EVENTS {
        return Err(CliError::Usage(format!(
            "--event: at most {MAX_EVENTS} events"
        )));
    }
    let ids: Vec<String> = wanted.iter().map(EventId::to_hex).collect();
    // A post can reach the bridge before a read replica has it: read the
    // writer, as the bridge does for thread history.
    let filter = json!({
        "ids": ids,
        "kinds": KINDS,
        "#h": [channel],
        "consistency": "strong",
    });
    let mut events: Vec<Event> = client
        .query_all_bounded(filter, MAX_EVENTS as u32)
        .await?
        .into_iter()
        .filter_map(|value| serde_json::from_value::<Event>(value).ok())
        .filter(|event| {
            wanted.contains(&event.id)
                && KINDS.contains(&event.kind.as_u16())
                && channel_of(event).as_deref() == Some(channel.as_str())
                && event.verify().is_ok()
        })
        .collect();
    events.sort_by_key(|event| (event.created_at, event.id));
    events.dedup_by_key(|event| event.id);
    let readable = readable_threads(client, &channel, events.iter().map(thread_root)).await?;
    events.retain(|event| readable.contains(&thread_root(event)));
    let names = profile_names(client, &events).await?;
    let signer = client.keys().public_key();
    Ok(events
        .iter()
        .map(|event| {
            let you = event.pubkey == signer || Some(event.pubkey) == owner;
            speaker(event, names.get(&event.pubkey).cloned().flatten(), you)
        })
        .collect())
}

fn channel_of(event: &Event) -> Option<String> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "h" => Some(value.to_ascii_lowercase()),
        _ => None,
    })
}

/// The newest profile name of each author; a missing profile maps to `None`.
async fn profile_names(
    client: &BuzzClient,
    events: &[Event],
) -> Result<HashMap<PublicKey, Option<String>>, CliError> {
    let authors: Vec<String> = events
        .iter()
        .map(|event| event.pubkey)
        .collect::<HashSet<_>>()
        .iter()
        .map(PublicKey::to_hex)
        .collect();
    if authors.is_empty() {
        return Ok(HashMap::new());
    }
    let filter = json!({ "kinds": [0], "authors": authors });
    let mut newest: HashMap<PublicKey, Event> = HashMap::new();
    for profile in client
        .query_all_bounded(filter, MAX_EVENTS as u32 * 4)
        .await?
        .into_iter()
        .filter_map(|value| serde_json::from_value::<Event>(value).ok())
        .filter(|event| {
            event.kind.as_u16() == 0
                && event.content.len() <= PROFILE_BYTES
                && event.verify().is_ok()
        })
    {
        // The bridge's labels pick the same profile (`acp_bridge/names.rs`):
        // the newest, and of two at one second the smaller id (NIP-01).
        let replace = newest.get(&profile.pubkey).is_none_or(|current| {
            profile
                .created_at
                .cmp(&current.created_at)
                .then_with(|| current.id.cmp(&profile.id))
                .is_gt()
        });
        if replace {
            newest.insert(profile.pubkey, profile);
        }
    }
    Ok(events
        .iter()
        .map(|event| (event.pubkey, newest.get(&event.pubkey).and_then(name)))
        .collect())
}

/// The profile's `display_name`, else its `name`, without control or
/// invisible format characters (bidirectional overrides, zero-width marks),
/// which could make one name read as another.
pub(super) fn name(profile: &Event) -> Option<String> {
    let content: Value = serde_json::from_str(&profile.content).ok()?;
    ["display_name", "name"]
        .into_iter()
        .filter_map(|field| content[field].as_str())
        .map(|name| {
            name.chars()
                .filter(|ch| !ch.is_control() && !invisible(*ch))
                .take(NAME_CHARS)
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .find(|name| !name.is_empty())
}

/// Unicode format characters (category Cf) that change how text reads
/// without showing: bidirectional controls, zero-width and invisible marks.
/// The joiners ZWNJ and ZWJ stay: emoji sequences and some scripts need them.
pub(super) fn invisible(ch: char) -> bool {
    matches!(ch,
        '\u{00AD}' | '\u{061C}' | '\u{180E}'
        | '\u{200B}' | '\u{200E}' | '\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}')
}

/// The thread root by NIP-10: the event itself for a root.
fn thread_root(event: &Event) -> String {
    buzz_core::nip10::parse_thread_markers(&event.tags)
        .resolve()
        .map_or_else(|| event.id.to_hex(), |(root, _)| root.to_ascii_lowercase())
}

/// The roots among `roots` whose thread in `channel` the relay serves to this
/// reader now: those it returns signed window bounds for.
async fn readable_threads(
    client: &BuzzClient,
    channel: &str,
    roots: impl Iterator<Item = String>,
) -> Result<HashSet<String>, CliError> {
    let mut roots: Vec<String> = roots.collect();
    roots.sort_unstable();
    roots.dedup();
    let mut readable = HashSet::new();
    for chunk in roots.chunks(WINDOWS_PER_QUERY) {
        let filters: Vec<Value> = chunk
            .iter()
            .map(|root| {
                json!({
                    "thread_window": true,
                    "#h": [channel],
                    "#e": [root],
                    "kinds": KINDS,
                    "limit": 1,
                })
            })
            .collect();
        let response = client.query_multi(&filters).await?;
        let events: Vec<Event> = serde_json::from_str(&response)
            .map_err(|e| CliError::Other(format!("malformed thread window response: {e}")))?;
        for bounds in events.iter().filter(|event| {
            u32::from(event.kind.as_u16()) == KIND_THREAD_WINDOW_BOUNDS
                && channel_of(event).as_deref() == Some(channel)
                && event.verify().is_ok()
        }) {
            if let Some(root) = bounds.tags.iter().find_map(|tag| match tag.as_slice() {
                [name, value, ..] if name == "e" => Some(value.to_ascii_lowercase()),
                _ => None,
            }) {
                if chunk.contains(&root) {
                    readable.insert(root);
                }
            }
        }
    }
    Ok(readable)
}

fn speaker(event: &Event, name: Option<String>, you: bool) -> Value {
    let root = thread_root(event);
    let owner = attesting_owner(event);
    let mut row = json!({
        "id": event.id.to_hex(),
        "root": root,
        "kind": event.kind.as_u16(),
        "author": event.pubkey.to_hex(),
        "name": name,
        "agent": owner.is_some(),
        "you": you,
        "created_at": event.created_at.as_secs(),
        "content": event.content,
    });
    if let Some(owner) = owner {
        row["owner"] = json!(owner.to_hex());
    }
    row
}

/// The owner whose NIP-OA attestation on `event` verifies and whose conditions
/// the event meets. More than one `auth` tag counts as none (NIP-OA).
pub(crate) fn attesting_owner(event: &Event) -> Option<PublicKey> {
    let mut tags = event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(|parts| parts.first().map(String::as_str) == Some("auth"));
    let (Some(parts), None) = (tags.next(), tags.next()) else {
        return None;
    };
    let json = serde_json::to_string(parts).ok()?;
    let owner = buzz_sdk::nip_oa::verify_auth_tag(&json, &event.pubkey).ok()?;
    let conditions = parts.get(2)?;
    let kind = u64::from(event.kind.as_u16());
    let created_at = event.created_at.as_secs();
    // `verify_auth_tag` has checked the grammar; an empty string has no clauses.
    let met = conditions.is_empty()
        || conditions.split('&').all(|clause| {
            if let Some(value) = clause.strip_prefix("kind=") {
                value.parse::<u64>() == Ok(kind)
            } else if let Some(value) = clause.strip_prefix("created_at<") {
                value.parse::<u64>().is_ok_and(|bound| created_at < bound)
            } else if let Some(value) = clause.strip_prefix("created_at>") {
                value.parse::<u64>().is_ok_and(|bound| created_at > bound)
            } else {
                false
            }
        });
    met.then_some(owner)
}

#[cfg(test)]
#[path = "speakers_tests.rs"]
mod tests;
