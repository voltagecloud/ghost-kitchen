//! Mentioning events grouped by workspace thread; latest fields refer to mentions.
use crate::{client::BuzzClient, error::CliError};
use buzz_core::kind::{KIND_MANAGED_AGENT, KIND_READ_STATE};
use nostr::{Event, EventId, PublicKey, Timestamp};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
#[path = "inbox_read.rs"]
mod read;
#[path = "inbox_watch.rs"]
mod stream;
#[derive(clap::Args)]
pub(crate) struct InboxArgs {
    /// Owner whose workspace and agent mentions to include.
    #[arg(long, global = true)]
    owner: Option<PublicKey>,
    /// Stream thread upserts, removals, and connection status until interrupted.
    #[arg(long)]
    watch: bool,
    /// Backfill window in seconds, from 1 to 604800 (seven days).
    #[arg(long, default_value_t = 86400, value_parser = clap::value_parser!(u64).range(1..=604800))]
    since_secs: u64,
    /// Maximum threads retained, from 1 to 1000.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=1000))]
    limit: u32,
    /// Optional read-marker operation.
    #[command(subcommand)]
    command: Option<InboxCmd>,
}

#[derive(clap::Subcommand)]
pub(crate) enum InboxCmd {
    /// Mark a workspace thread read through the current time.
    Read { thread: EventId },
}

pub(super) async fn dispatch(args: InboxArgs, client: &BuzzClient) -> Result<(), CliError> {
    let owner = args
        .owner
        .ok_or_else(|| CliError::Usage("--owner is required".into()))?;
    match args.command {
        Some(InboxCmd::Read { thread }) => emit(read::mark(client, owner, thread).await?),
        None if args.watch => stream::watch(client, &args, emit).await,
        None => {
            for row in snapshot(client, &args).await? {
                emit(json!(row))?;
            }
            Ok(())
        }
    }
}
fn emit(value: Value) -> Result<(), CliError> {
    use std::io::Write;
    writeln!(std::io::stdout().lock(), "{value}").map_err(|e| CliError::Other(e.to_string()))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum RowKind {
    Thread,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct ThreadRow {
    #[serde(rename = "type")]
    row_type: RowKind,
    channel: String,
    root_id: String,
    latest_event_id: String,
    latest_event_time: u64,
    mentioning_author: String,
    mentioned_key: String,
    preview: String,
    unread: bool,
    // Keep the last direct mention even after an agent-to-agent update.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_mention: Option<OwnerMention>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct OwnerMention {
    event_id: String,
    event_time: u64,
    author: String,
    preview: String,
    unread: bool,
}

fn tag_value<'a>(event: &'a nostr::Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [key, value, ..] if key == name => Some(value.as_str()),
        _ => None,
    })
}

async fn events(
    client: &BuzzClient,
    mut filter: serde_json::Value,
) -> Result<Vec<nostr::Event>, CliError> {
    filter["consistency"] = json!("strong");
    client
        .query_all_bounded(filter, 10000)
        .await?
        .into_iter()
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|e| CliError::Other(format!("invalid inbox event: {e}")))
        })
        .collect()
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    channels: BTreeSet<String>,
    mentioned: BTreeSet<String>,
}
async fn scope(client: &BuzzClient, owner: PublicKey) -> Result<Scope, CliError> {
    let channels = super::workspaces::load(client, owner)
        .await?
        .workspaces
        .into_iter()
        .map(|w| w.channel.to_string())
        .collect();
    let mut mentioned = BTreeSet::from([owner.to_hex()]);
    for event in events(
        client,
        json!({"kinds":[KIND_MANAGED_AGENT],"authors":[owner]}),
    )
    .await?
    {
        if event.pubkey == owner {
            if let Some(key) = tag_value(&event, "d").and_then(|v| PublicKey::from_hex(v).ok()) {
                mentioned.insert(key.to_hex());
            }
        }
    }
    Ok(Scope {
        channels,
        mentioned,
    })
}
struct Inbox {
    scope: Scope,
    owner: String,
    gateway: PublicKey,
    rows: HashMap<(String, String), ThreadRow>,
    reads: read::Reads,
    limit: usize,
    window: u64,
}
impl Inbox {
    fn apply(&mut self, event: &Event) -> Option<ThreadRow> {
        let cutoff = Timestamp::now().as_secs().saturating_sub(self.window);
        if event.kind.as_u16() != 9 || event.created_at.as_secs() < cutoff {
            return None;
        }
        let channel =
            tag_value(event, "h").filter(|v| self.scope.channels.iter().any(|c| c == v))?;
        let mentioned_key = event
            .tags
            .iter()
            .filter_map(|tag| match tag.as_slice() {
                [name, key, ..] if name == "p" && self.scope.mentioned.contains(key) => Some(key),
                _ => None,
            })
            .min_by_key(|key| *key != &self.owner)?;
        let root = buzz_core::nip10::parse_thread_markers(&event.tags)
            .resolve()
            .map(|(root, _)| root)
            .unwrap_or_else(|| event.id.to_hex());
        let key = (channel.to_owned(), root.clone());
        let time = event.created_at.as_secs();
        let id = event.id.to_hex();
        let read_at = self.reads.get(&format!("{channel}/{root}"));
        let unread = read_at.is_none_or(|at| time > *at);
        let inbound_direct = mentioned_key == &self.owner
            && event.pubkey != self.gateway
            && event.pubkey.to_hex() != self.owner;
        let mut owner_mention = None;
        if let Some(previous) = self.rows.get_mut(&key) {
            let new_direct = inbound_direct
                && previous
                    .owner_mention
                    .as_ref()
                    .is_none_or(|mention| (mention.event_time, &mention.event_id) < (time, &id));
            if new_direct {
                previous.owner_mention = Some(OwnerMention::from_event(event, unread));
            }
            if (previous.latest_event_time, &previous.latest_event_id) >= (time, &id) {
                return new_direct.then(|| previous.clone());
            }
            owner_mention = previous.owner_mention.take();
        } else if inbound_direct {
            owner_mention = Some(OwnerMention::from_event(event, unread));
        }
        let row = ThreadRow {
            row_type: RowKind::Thread,
            channel: channel.to_owned(),
            root_id: root.clone(),
            latest_event_id: id,
            latest_event_time: time,
            mentioning_author: event.pubkey.to_hex(),
            mentioned_key: mentioned_key.clone(),
            preview: event.content.chars().take(500).collect(),
            unread,
            owner_mention,
        };
        self.rows.insert(key.clone(), row);
        if self.rows.len() > self.limit {
            if let Some(old) = self
                .rows
                .iter()
                .min_by_key(|(_, row)| {
                    let attention = row
                        .owner_mention
                        .as_ref()
                        .is_some_and(|mention| mention.unread && mention.event_time >= cutoff);
                    (attention, row.latest_event_time, &row.latest_event_id)
                })
                .map(|(k, _)| k.clone())
            {
                self.rows.remove(&old);
            }
        }
        self.rows.get(&key).cloned()
    }
    fn update_reads(&mut self, reads: read::Reads) -> Vec<ThreadRow> {
        self.reads = reads;
        self.rows
            .values_mut()
            .filter_map(|row| {
                let read_at = self.reads.get(&format!("{}/{}", row.channel, row.root_id));
                let unread = read_at.is_none_or(|at| row.latest_event_time > *at);
                let mut changed = unread != row.unread;
                row.unread = unread;
                if let Some(mention) = &mut row.owner_mention {
                    let unread = read_at.is_none_or(|at| mention.event_time > *at);
                    changed |= unread != mention.unread;
                    mention.unread = unread;
                }
                changed.then(|| row.clone())
            })
            .collect()
    }
}
impl OwnerMention {
    fn from_event(event: &Event, unread: bool) -> Self {
        Self {
            event_id: event.id.to_hex(),
            event_time: event.created_at.as_secs(),
            author: event.pubkey.to_hex(),
            preview: event.content.chars().take(500).collect(),
            unread,
        }
    }
}
async fn seed(
    client: &BuzzClient,
    args: &InboxArgs,
    scope: Scope,
    previous: Option<&Inbox>,
) -> Result<Inbox, CliError> {
    let owner = args
        .owner
        .ok_or_else(|| CliError::Usage("--owner is required".into()))?;
    let messages = if scope.channels.is_empty() {
        Vec::new()
    } else {
        events(client,json!({"kinds":[9],"#h":scope.channels,"#p":scope.mentioned,"since":Timestamp::now().as_secs().saturating_sub(args.since_secs)})).await?
    };
    let cutoff = Timestamp::now().as_secs().saturating_sub(args.since_secs);
    // Reconnects in the same scope can keep rows delivered by the previous
    // socket. A changed scope needs to re-evaluate every mention from history.
    let rows = previous
        .filter(|previous| previous.scope == scope)
        .map(|previous| {
            previous
                .rows
                .iter()
                .filter(|(_, row)| row.latest_event_time >= cutoff)
                .map(|(key, row)| (key.clone(), row.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut inbox = Inbox {
        scope,
        owner: owner.to_hex(),
        gateway: client.keys().public_key(),
        rows,
        reads: read::Reads::new(),
        limit: args.limit as usize,
        window: args.since_secs,
    };
    inbox.update_reads(read::load(client, owner).await?);
    for event in messages {
        inbox.apply(&event);
    }
    Ok(inbox)
}
async fn snapshot(client: &BuzzClient, args: &InboxArgs) -> Result<Vec<ThreadRow>, CliError> {
    let owner = args
        .owner
        .ok_or_else(|| CliError::Usage("--owner is required".into()))?;
    let inbox = seed(client, args, scope(client, owner).await?, None).await?;
    let mut rows: Vec<_> = inbox.rows.into_values().collect();
    rows.sort_by(|a, b| {
        (b.latest_event_time, &b.latest_event_id).cmp(&(a.latest_event_time, &a.latest_event_id))
    });
    Ok(rows)
}
#[cfg(test)]
#[path = "inbox_tests.rs"]
mod tests;
