//! `buzz mem shared` — ACL-scoped multiplayer shared memory (NIP-SM, `kind:30182`).
//!
//! Subcommands:
//! - `buzz mem shared ls [--channel <uuid>] [--workspace] [--author <pubkey>] [--json]`
//! - `buzz mem shared get <slug> [--channel <uuid>] [--author <pubkey>] [--json]`
//! - `buzz mem shared set <slug> --title <title> [--channel <uuid>] [--entry-id <id>] --text <text|-> --source <event-id> --source-author <pubkey> [--source-channel <uuid>] [--explicitness instructed|stated|observed|inferred] [--applies-to <ctx>]`
//! - `buzz mem shared repeat <slug> --entry-id <id> --text <new-text|-> --source <event-id> --source-author <pubkey> [--source-channel <uuid>] [--channel <uuid>]`
//! - `buzz mem shared withdraw <slug> --source <event-id> [--channel <uuid>]`
//! - `buzz mem shared rm <slug> [--channel <uuid>]`
//! - `buzz mem shared learn (--workspace | --channel <uuid>) [--window-hours <h>] [--include-transcripts] [--transcript-agent <pubkey>] [--limit <n>] [--dry-run] [--json]`
//! - `buzz mem shared reconcile (--workspace | --channel <uuid>) [--source <event-id>...] [--dry-run] [--json]`
//! - `buzz mem shared consolidate (--workspace | --channel <uuid>) [--max-entries <n>] [--max-bytes <n>] [--inferred-ttl-days <d>] [--observed-ttl-days <d>] [--stated-ttl-days <d>] [--dry-run] [--json]`
//! - `buzz mem shared workflow --mode learn|consolidate (--workspace | --channel <uuid>) --agent <name> [--cron <expr>] [--workflow-channel <uuid>] [--install]`

use std::collections::HashMap;
use std::io::Read;
use std::time::SystemTime;

use buzz_core::kind::KIND_SHARED_MEMORY;
use buzz_core::shared_memory::{
    build_shared_memory_event, monotonic_created_at, parse_and_validate_event,
    record_repeat_correction, select_head, withdraw_source, Explicitness, MemoryEntry, MemoryScope,
    ParsedSharedMemory, SharedMemoryBody, SharedMemoryError, SharedMemorySlug, SourceRef,
    WithdrawalResult, ENTRY_TEXT_MAX_BYTES, MAX_SOURCES_PER_ENTRY,
};
use clap::{Subcommand, ValueEnum};
use nostr::{Event, EventId, PublicKey};
use serde::Serialize;
use uuid::Uuid;

use crate::client::BuzzClient;
use crate::commands::parse_write_response;
use crate::error::CliError;

const DEFAULT_ENTRY_ID: &str = "default";

/// Explicitness level for a NIP-SM memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExplicitnessArg {
    /// Explicit instruction or standing directive (highest precedence).
    #[value(name = "instructed")]
    Instructed,
    /// Directly stated fact or preference by a participant.
    #[value(name = "stated")]
    Stated,
    /// Directly observed behavior or outcome.
    #[value(name = "observed")]
    Observed,
    /// Tentative conclusion inferred indirectly from context.
    #[value(name = "inferred")]
    Inferred,
}

impl From<ExplicitnessArg> for Explicitness {
    fn from(value: ExplicitnessArg) -> Self {
        match value {
            ExplicitnessArg::Instructed => Self::Instructed,
            ExplicitnessArg::Stated => Self::Stated,
            ExplicitnessArg::Observed => Self::Observed,
            ExplicitnessArg::Inferred => Self::Inferred,
        }
    }
}

/// Subcommands for `buzz mem shared`.
#[derive(Debug, Subcommand)]
pub enum SharedMemCmd {
    /// List non-tombstoned NIP-SM shared memory heads (kind 30182)
    Ls {
        /// Filter to channel-scoped memories for this channel UUID
        #[arg(long, conflicts_with = "workspace")]
        channel: Option<Uuid>,
        /// Filter to workspace-scoped memories only
        #[arg(long, default_value_t = false, conflicts_with = "channel")]
        workspace: bool,
        /// Filter to memories authored by this pubkey (hex or npub)
        #[arg(long)]
        author: Option<String>,
        /// Emit JSON instead of tab-delimited lines
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show the winning head for a shared memory slug
    Get {
        /// Logical NIP-SM slug (`skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`)
        slug: String,
        /// Channel UUID for channel-scoped memory (omit or pass `--workspace` for workspace scope)
        #[arg(long, conflicts_with = "workspace")]
        channel: Option<Uuid>,
        /// Explicitly select workspace-scoped shared memory
        #[arg(long, default_value_t = false, conflicts_with = "channel")]
        workspace: bool,
        /// Author pubkey (hex or npub) to select a specific author's head
        #[arg(long)]
        author: Option<String>,
        /// Emit JSON instead of human-readable text
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Create or upsert an entry in a shared memory document
    Set {
        /// Logical NIP-SM slug (`skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`)
        slug: String,
        /// Human-readable document title
        #[arg(long)]
        title: String,
        /// Channel UUID for channel-scoped memory (omit for workspace scope)
        #[arg(long)]
        channel: Option<Uuid>,
        /// Stable entry ID within the document (defaults to `default`)
        #[arg(long)]
        entry_id: Option<String>,
        /// Memory statement text, or `-` to read from stdin
        #[arg(long)]
        text: String,
        /// Cited source event ID (64-char hex)
        #[arg(long)]
        source: String,
        /// Cited source author pubkey (hex or npub)
        #[arg(long)]
        source_author: String,
        /// Channel UUID where the cited source event was posted (if channel-scoped)
        #[arg(long)]
        source_channel: Option<Uuid>,
        /// How directly this entry was established
        #[arg(long, value_enum, default_value = "stated")]
        explicitness: ExplicitnessArg,
        /// Optional context/team scope allowing coexistence instead of overwrite
        #[arg(long)]
        applies_to: Option<String>,
    },
    /// Rewrite an existing entry in place and increment its repeat_count
    Repeat {
        /// Logical NIP-SM slug (`skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`)
        slug: String,
        /// Entry ID to rewrite in place
        #[arg(long)]
        entry_id: String,
        /// Corrected statement text, or `-` to read from stdin
        #[arg(long)]
        text: String,
        /// Cited source event ID for the repeat correction (64-char hex)
        #[arg(long)]
        source: String,
        /// Cited source author pubkey (hex or npub)
        #[arg(long)]
        source_author: String,
        /// Channel UUID where the cited source event was posted (if channel-scoped)
        #[arg(long)]
        source_channel: Option<Uuid>,
        /// Channel UUID for channel-scoped memory (omit for workspace scope)
        #[arg(long)]
        channel: Option<Uuid>,
    },
    /// Cascade-withdraw a cited source event from a shared memory document
    Withdraw {
        /// Logical NIP-SM slug (`skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`)
        slug: String,
        /// Source event ID to withdraw (64-char hex)
        #[arg(long)]
        source: String,
        /// Channel UUID for channel-scoped memory (omit for workspace scope)
        #[arg(long)]
        channel: Option<Uuid>,
    },
    /// Publish a tombstone withdrawing an entire shared memory document
    Rm {
        /// Logical NIP-SM slug (`skill/…`, `person-skill/<pubkey>/…`, or `profile/<pubkey>`)
        slug: String,
        /// Channel UUID for channel-scoped memory (omit for workspace scope)
        #[arg(long)]
        channel: Option<Uuid>,
    },
    /// Run one per-trust-scope Learner pass (public workspace OR one restricted non-DM channel)
    Learn {
        /// Learn strictly from open, listed, non-DM, non-system workspace channels
        #[arg(
            long,
            default_value_t = false,
            conflicts_with = "channel",
            required_unless_present = "channel"
        )]
        workspace: bool,
        /// Learn strictly from this single non-DM channel (never cross-polluting other channels)
        #[arg(
            long,
            conflicts_with = "workspace",
            required_unless_present = "workspace"
        )]
        channel: Option<Uuid>,
        /// Lookback window in hours (1..=720)
        #[arg(long, default_value_t = 24)]
        window_hours: u64,
        /// Decrypt NIP-AT transcripts addressed to this key and anchor findings to citable channel messages
        #[arg(long, default_value_t = false)]
        include_transcripts: bool,
        /// Agent pubkey (hex or npub) whose NIP-AT transcripts to inspect (repeatable)
        #[arg(long = "transcript-agent")]
        transcript_agents: Vec<String>,
        /// Maximum events fetched per channel (1..=2000)
        #[arg(long, default_value_t = 500)]
        limit: u32,
        /// Compute and report the plan without publishing events to the relay
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Emit structured JSON summary
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Reconcile NIP-09 deletions and source edits via cascading withdrawal across a trust scope
    Reconcile {
        /// Reconcile workspace-scoped shared memories
        #[arg(
            long,
            default_value_t = false,
            conflicts_with = "channel",
            required_unless_present = "channel"
        )]
        workspace: bool,
        /// Reconcile channel-scoped shared memories for this single non-DM channel
        #[arg(
            long,
            conflicts_with = "workspace",
            required_unless_present = "workspace"
        )]
        channel: Option<Uuid>,
        /// Optional specific source event ID(s) to target via `#e` lookup (repeatable)
        #[arg(long = "source")]
        sources: Vec<String>,
        /// Compute and report withdrawals without publishing replacement heads
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Emit structured JSON summary
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Run nightly cross-agent consolidation (merge duplicates, split overgrown skills, retire stale)
    Consolidate {
        /// Consolidate workspace-scoped shared memories across agents
        #[arg(
            long,
            default_value_t = false,
            conflicts_with = "channel",
            required_unless_present = "channel"
        )]
        workspace: bool,
        /// Consolidate channel-scoped shared memories for this single non-DM channel
        #[arg(
            long,
            conflicts_with = "workspace",
            required_unless_present = "workspace"
        )]
        channel: Option<Uuid>,
        /// Maximum entries per skill before splitting into focused sub-skills
        #[arg(long, default_value_t = 16)]
        max_entries: usize,
        /// Maximum serialized body bytes per skill before splitting
        #[arg(long, default_value_t = 16_384)]
        max_bytes: usize,
        /// Retention window (days) for unreinforced `inferred` entries
        #[arg(long, default_value_t = 14)]
        inferred_ttl_days: u64,
        /// Retention window (days) for unreinforced `observed` entries
        #[arg(long, default_value_t = 30)]
        observed_ttl_days: u64,
        /// Retention window (days) for unreinforced `stated` entries
        #[arg(long, default_value_t = 90)]
        stated_ttl_days: u64,
        /// Compute and report consolidation plan without publishing
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Emit structured JSON summary
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Render or install a scheduled Buzz workflow (`kind:30620`) for Learner or Consolidation
    Workflow {
        /// Workflow operating mode (`learn` or `consolidate`)
        #[arg(long, value_enum)]
        mode: crate::commands::mem_shared_learner::WorkflowModeArg,
        /// Bind workflow to workspace-public shared memory
        #[arg(
            long,
            default_value_t = false,
            conflicts_with = "channel",
            required_unless_present = "channel"
        )]
        workspace: bool,
        /// Bind workflow strictly to this single restricted non-DM channel
        #[arg(
            long,
            conflicts_with = "workspace",
            required_unless_present = "workspace"
        )]
        channel: Option<Uuid>,
        /// Channel display name of the agent to mention/wake (without `@`, e.g. `Learner`)
        #[arg(long)]
        agent: String,
        /// Optional UTC cron schedule override (5/6/7 fields)
        #[arg(long)]
        cron: Option<String>,
        /// Lookback window in hours for `learn` mode
        #[arg(long, default_value_t = 24)]
        window_hours: u64,
        /// Include `--include-transcripts` in generated `learn` workflow command (requires `--transcript-agent`)
        #[arg(long, default_value_t = false)]
        include_transcripts: bool,
        /// Agent pubkey (hex or npub) passed to `--transcript-agent` when `--include-transcripts` is set (repeatable)
        #[arg(long = "transcript-agent")]
        transcript_agents: Vec<String>,
        /// Channel UUID where the `kind:30620` workflow is installed (required for `--install --workspace`; must match `--channel` for channel scope)
        #[arg(long)]
        workflow_channel: Option<Uuid>,
        /// Sign and publish (or idempotently update) the generated workflow as a `kind:30620` event instead of printing YAML
        #[arg(long, default_value_t = false)]
        install: bool,
    },
}

/// Summary row for `buzz mem shared ls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedMemoryListing {
    pub scope: String,
    pub slug: String,
    pub d_tag: String,
    pub title: String,
    pub author: String,
    pub entry_count: usize,
    pub repeat_count: u32,
    pub event_id: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeFilter {
    All,
    WorkspaceOnly,
    Channel(Uuid),
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn scope_from_channel(channel: Option<Uuid>) -> MemoryScope {
    match channel {
        Some(channel_id) => MemoryScope::Channel { channel_id },
        None => MemoryScope::Workspace,
    }
}

fn scope_label(scope: MemoryScope) -> String {
    match scope {
        MemoryScope::Workspace => "workspace".to_string(),
        MemoryScope::Channel { channel_id } => format!("channel:{channel_id}"),
    }
}

fn explicitness_label(explicitness: Explicitness) -> &'static str {
    match explicitness {
        Explicitness::Instructed => "instructed",
        Explicitness::Stated => "stated",
        Explicitness::Observed => "observed",
        Explicitness::Inferred => "inferred",
    }
}

pub(super) fn parse_pubkey_flag(flag: &str, raw: &str) -> Result<PublicKey, CliError> {
    PublicKey::parse(raw.trim())
        .map_err(|e| CliError::Usage(format!("{flag} must be a valid 64-hex pubkey or npub: {e}")))
}

pub(super) fn parse_event_id_flag(flag: &str, raw: &str) -> Result<String, CliError> {
    let id = EventId::from_hex(raw.trim())
        .map_err(|e| CliError::Usage(format!("{flag} must be a 64-char hex event ID: {e}")))?;
    Ok(id.to_hex())
}

fn parse_slug_arg(raw: &str) -> Result<SharedMemorySlug, CliError> {
    SharedMemorySlug::parse(raw)
        .map_err(|e| CliError::Usage(format!("invalid shared-memory slug: {e}")))
}

pub(super) fn map_shared_memory_err(err: SharedMemoryError) -> CliError {
    match err {
        SharedMemoryError::EntryNotFound(id) => {
            CliError::NotFound(format!("entry not found: {id}"))
        }
        SharedMemoryError::InvalidSlug(_)
        | SharedMemoryError::InvalidScope(_)
        | SharedMemoryError::InvalidBody(_)
        | SharedMemoryError::InvalidEnvelope(_)
        | SharedMemoryError::BodyTooLarge(_) => CliError::Usage(err.to_string()),
        SharedMemoryError::Sign(_) => CliError::Other(err.to_string()),
    }
}

fn read_text_arg(raw: &str) -> Result<String, CliError> {
    if raw != "-" {
        return Ok(raw.to_string());
    }
    let limit = ENTRY_TEXT_MAX_BYTES + 1;
    let mut buf = String::new();
    std::io::stdin()
        .take(limit as u64)
        .read_to_string(&mut buf)
        .map_err(|e| CliError::Other(format!("stdin read failed: {e}")))?;
    if buf.len() > ENTRY_TEXT_MAX_BYTES {
        return Err(CliError::Usage(format!(
            "stdin text exceeds {ENTRY_TEXT_MAX_BYTES}-byte NIP-SM entry text limit"
        )));
    }
    if buf.trim().is_empty() {
        return Err(CliError::Usage(
            "refusing to write empty text from stdin".into(),
        ));
    }
    Ok(buf)
}

pub(super) fn parse_events(json: &str) -> Result<Vec<Event>, CliError> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| CliError::Other(format!("relay returned invalid JSON: {e}")))?;
    let arr = value
        .as_array()
        .ok_or_else(|| CliError::Other("relay response is not an array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for ev in arr {
        if let Ok(event) = serde_json::from_value::<Event>(ev.clone()) {
            out.push(event);
        }
    }
    Ok(out)
}

fn collect_listings(
    events: Vec<Event>,
    scope_filter: ScopeFilter,
    author_filter: Option<&PublicKey>,
) -> Vec<SharedMemoryListing> {
    let mut groups: HashMap<(String, String), Vec<(Event, ParsedSharedMemory)>> = HashMap::new();
    for ev in events {
        if author_filter.is_some_and(|author| ev.pubkey != *author) {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let Ok(parsed) = parse_and_validate_event(&ev) else {
            continue;
        };
        let scope_matches = match scope_filter {
            ScopeFilter::All => true,
            ScopeFilter::WorkspaceOnly => parsed.body.scope == MemoryScope::Workspace,
            ScopeFilter::Channel(cid) => {
                parsed.body.scope == MemoryScope::Channel { channel_id: cid }
            }
        };
        if !scope_matches {
            continue;
        }
        let key = (ev.pubkey.to_hex(), parsed.d_tag());
        groups.entry(key).or_default().push((ev, parsed));
    }

    let mut listings = Vec::with_capacity(groups.len());
    for (_key, members) in groups {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((_, parsed)) = members.into_iter().find(|(e, _)| e.id == head.id) else {
            continue;
        };
        if parsed.body.is_tombstone() {
            continue;
        }
        let repeat_count = parsed
            .body
            .entries
            .iter()
            .fold(0u32, |acc, entry| acc.saturating_add(entry.repeat_count));
        listings.push(SharedMemoryListing {
            scope: scope_label(parsed.body.scope),
            slug: parsed.body.slug.clone(),
            d_tag: parsed.d_tag(),
            title: parsed.body.title.clone(),
            author: head.pubkey.to_hex(),
            entry_count: parsed.body.entries.len(),
            repeat_count,
            event_id: head.id.to_hex(),
            created_at: head.created_at.as_secs(),
        });
    }

    listings.sort_by(|a, b| {
        a.scope
            .cmp(&b.scope)
            .then_with(|| a.slug.cmp(&b.slug))
            .then_with(|| a.author.cmp(&b.author))
    });
    listings
}

/// Select the winning head for a single `(author, d_tag)` coordinate,
/// including tombstones (so write operations preserve monotonic `created_at`
/// across tombstones and can distinguish tombstoned heads).
fn select_author_head(
    events: Vec<Event>,
    author: &PublicKey,
    expected_scope: MemoryScope,
    expected_d: &str,
) -> Option<(Event, ParsedSharedMemory)> {
    let mut valid = Vec::new();
    for ev in events {
        if ev.pubkey != *author || ev.verify().is_err() {
            continue;
        }
        let Ok(parsed) = parse_and_validate_event(&ev) else {
            continue;
        };
        if parsed.body.scope != expected_scope || parsed.d_tag() != expected_d {
            continue;
        }
        valid.push((ev, parsed));
    }
    let head = select_head(valid.iter().map(|(e, _)| e.clone()))?;
    valid.into_iter().find(|(e, _)| e.id == head.id)
}

/// Select the winning live head for `expected_d` (optionally scoped to one
/// author). Deduplicates each author's NIP-33 history first so a tombstoned
/// author cannot be resurrected by an older event, then chooses the winning
/// non-tombstone head via `select_head`.
fn select_winning_live_head(
    events: Vec<Event>,
    expected_scope: MemoryScope,
    expected_d: &str,
    author_filter: Option<&PublicKey>,
) -> Result<(Event, ParsedSharedMemory), CliError> {
    let mut by_author: HashMap<String, Vec<(Event, ParsedSharedMemory)>> = HashMap::new();
    for ev in events {
        if author_filter.is_some_and(|author| ev.pubkey != *author) {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let Ok(parsed) = parse_and_validate_event(&ev) else {
            continue;
        };
        if parsed.body.scope != expected_scope || parsed.d_tag() != expected_d {
            continue;
        }
        by_author
            .entry(ev.pubkey.to_hex())
            .or_default()
            .push((ev, parsed));
    }

    let mut live_heads: Vec<(Event, ParsedSharedMemory)> = Vec::new();
    let mut saw_tombstone = false;
    for (_author, members) in by_author {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((ev, parsed)) = members.into_iter().find(|(e, _)| e.id == head.id) else {
            continue;
        };
        if parsed.body.is_tombstone() {
            saw_tombstone = true;
            continue;
        }
        live_heads.push((ev, parsed));
    }

    if live_heads.is_empty() {
        return if saw_tombstone {
            Err(CliError::NotFound(format!("tombstoned: {expected_d}")))
        } else {
            Err(CliError::NotFound(format!("not found: {expected_d}")))
        };
    }

    let winner = select_head(live_heads.iter().map(|(e, _)| e.clone()))
        .ok_or_else(|| CliError::NotFound(format!("not found: {expected_d}")))?;
    live_heads
        .into_iter()
        .find(|(e, _)| e.id == winner.id)
        .ok_or_else(|| CliError::NotFound(format!("not found: {expected_d}")))
}

#[allow(clippy::too_many_arguments)]
fn apply_set_upsert(
    current: Option<&SharedMemoryBody>,
    slug: &SharedMemorySlug,
    scope: MemoryScope,
    title: String,
    entry_id: String,
    text: String,
    explicitness: Explicitness,
    source: SourceRef,
    applies_to: Option<String>,
    now: u64,
) -> Result<SharedMemoryBody, CliError> {
    source.validate().map_err(map_shared_memory_err)?;

    let mut body = match current {
        Some(existing) if !existing.is_tombstone() => {
            let mut next = existing.clone();
            next.title = title;
            next
        }
        _ => SharedMemoryBody::new(slug.to_string(), title, scope, Vec::new()),
    };

    if let Some(existing_entry) = body.entries.iter_mut().find(|e| e.id == entry_id) {
        let already_cited = existing_entry
            .sources
            .iter()
            .any(|s| s.event_id == source.event_id);
        if !already_cited && existing_entry.sources.len() >= MAX_SOURCES_PER_ENTRY {
            return Err(CliError::Usage(format!(
                "entry {:?} already has {MAX_SOURCES_PER_ENTRY} sources",
                existing_entry.id
            )));
        }
        existing_entry.text = text;
        existing_entry.explicitness = explicitness;
        existing_entry.applies_to = applies_to;
        existing_entry.updated_at = now;
        if !already_cited {
            existing_entry.sources.push(source);
        }
    } else {
        body.entries.push(MemoryEntry {
            id: entry_id,
            text,
            explicitness,
            sources: vec![source],
            applies_to,
            repeat_count: 1,
            updated_at: now,
        });
    }

    body.validate().map_err(map_shared_memory_err)?;
    Ok(body)
}

fn apply_repeat(
    current: &SharedMemoryBody,
    entry_id: &str,
    new_text: impl Into<String>,
    source: SourceRef,
    now: u64,
) -> Result<SharedMemoryBody, CliError> {
    let mut updated = current.clone();
    record_repeat_correction(&mut updated, entry_id, new_text, source, now)
        .map_err(map_shared_memory_err)?;
    updated.validate().map_err(map_shared_memory_err)?;
    Ok(updated)
}

fn apply_withdraw(
    current: &SharedMemoryBody,
    slug: &SharedMemorySlug,
    scope: MemoryScope,
    source_event_id: &str,
) -> (SharedMemoryBody, WithdrawalResult, bool) {
    let result = withdraw_source(current, source_event_id);
    if result.body.entries.is_empty() {
        (
            SharedMemoryBody::tombstone(slug.to_string(), scope),
            result,
            true,
        )
    } else {
        let body = result.body.clone();
        (body, result, false)
    }
}

fn sanitize_tsv_field(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\t' | '\r' | '\n' => ' ',
            _ => c,
        })
        .collect()
}

fn render_listings_text(listings: &[SharedMemoryListing]) -> String {
    let mut out = String::new();
    for item in listings {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            sanitize_tsv_field(&item.scope),
            sanitize_tsv_field(&item.slug),
            sanitize_tsv_field(&item.title),
            item.entry_count,
            item.repeat_count
        ));
    }
    out
}

fn format_head_json(event: &Event, parsed: &ParsedSharedMemory) -> serde_json::Value {
    serde_json::json!({
        "event_id": event.id.to_hex(),
        "author": event.pubkey.to_hex(),
        "created_at": event.created_at.as_secs(),
        "d_tag": parsed.d_tag(),
        "scope": scope_label(parsed.body.scope),
        "body": parsed.body,
    })
}

fn render_head_text(event: &Event, parsed: &ParsedSharedMemory) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} ({}, {})\n",
        parsed.body.title,
        parsed.body.slug,
        scope_label(parsed.body.scope)
    ));
    out.push_str(&format!(
        "author: {}  created_at: {}  event: {}\n",
        event.pubkey.to_hex(),
        event.created_at.as_secs(),
        event.id.to_hex()
    ));
    for entry in &parsed.body.entries {
        out.push_str(&format!(
            "- [{}] id={} repeat_count={}",
            explicitness_label(entry.explicitness),
            entry.id,
            entry.repeat_count
        ));
        if let Some(ref ctx) = entry.applies_to {
            out.push_str(&format!(" applies_to={ctx}"));
        }
        out.push_str(&format!(": {}\n", entry.text));
    }
    out
}

fn author_head_filter(author: &PublicKey, scope: MemoryScope, d_tag: &str) -> serde_json::Value {
    let mut filter = serde_json::json!({
        "kinds": [KIND_SHARED_MEMORY],
        "authors": [author.to_hex()],
        "#d": [d_tag],
        "consistency": "strong",
        "limit": 32,
    });
    if let MemoryScope::Channel { channel_id } = scope {
        filter["#h"] = serde_json::json!([channel_id.to_string()]);
    }
    filter
}

async fn fetch_author_head(
    client: &BuzzClient,
    author: &PublicKey,
    scope: MemoryScope,
    d_tag: &str,
) -> Result<Option<(Event, ParsedSharedMemory)>, CliError> {
    let filter = author_head_filter(author, scope, d_tag);
    let raw = client.query(&filter).await?;
    let events = parse_events(&raw)?;
    Ok(select_author_head(events, author, scope, d_tag))
}

pub(super) async fn submit_shared_memory(
    client: &BuzzClient,
    event: Event,
) -> Result<(), CliError> {
    let raw = client.submit_event(event).await?;
    parse_write_response(
        &raw,
        "relay reported shared-memory event as duplicate / dominated by a newer head",
    )?;
    Ok(())
}

/// `buzz mem shared ls` — list non-tombstoned shared memory heads.
pub async fn cmd_ls(
    client: &BuzzClient,
    channel: Option<Uuid>,
    workspace: bool,
    author_flag: Option<&str>,
    json: bool,
) -> Result<(), CliError> {
    if channel.is_some() && workspace {
        return Err(CliError::Usage(
            "--channel and --workspace are mutually exclusive".into(),
        ));
    }
    let author = author_flag
        .map(|raw| parse_pubkey_flag("--author", raw))
        .transpose()?;
    let scope_filter = if workspace {
        ScopeFilter::WorkspaceOnly
    } else if let Some(cid) = channel {
        ScopeFilter::Channel(cid)
    } else {
        ScopeFilter::All
    };

    let mut filter = serde_json::json!({
        "kinds": [KIND_SHARED_MEMORY],
        "limit": 5000,
    });
    if let Some(cid) = channel {
        filter["#h"] = serde_json::json!([cid.to_string()]);
    }
    if let Some(ref pk) = author {
        filter["authors"] = serde_json::json!([pk.to_hex()]);
    }

    let raw = client.query(&filter).await?;
    let events = parse_events(&raw)?;
    let listings = collect_listings(events, scope_filter, author.as_ref());

    if json {
        println!("{}", serde_json::to_string(&listings).unwrap_or_default());
    } else if listings.is_empty() {
        eprintln!("(no shared memories)");
    } else {
        print!("{}", render_listings_text(&listings));
    }
    Ok(())
}

/// `buzz mem shared get` — print the winning head for `ws:<slug>` or `ch:<uuid>:<slug>`.
pub async fn cmd_get(
    client: &BuzzClient,
    raw_slug: &str,
    channel: Option<Uuid>,
    author_flag: Option<&str>,
    json: bool,
) -> Result<(), CliError> {
    let slug = parse_slug_arg(raw_slug)?;
    let scope = scope_from_channel(channel);
    let d_tag = scope.d_tag(&slug);
    let author = author_flag
        .map(|raw| parse_pubkey_flag("--author", raw))
        .transpose()?;

    let mut filter = serde_json::json!({
        "kinds": [KIND_SHARED_MEMORY],
        "#d": [d_tag],
        "limit": 64,
    });
    if let MemoryScope::Channel { channel_id } = scope {
        filter["#h"] = serde_json::json!([channel_id.to_string()]);
    }
    if let Some(ref pk) = author {
        filter["authors"] = serde_json::json!([pk.to_hex()]);
    }

    let raw = client.query(&filter).await?;
    let events = parse_events(&raw)?;
    let (head, parsed) = select_winning_live_head(events, scope, &d_tag, author.as_ref())?;

    if json {
        println!("{}", format_head_json(&head, &parsed));
    } else {
        print!("{}", render_head_text(&head, &parsed));
    }
    Ok(())
}

/// `buzz mem shared set` — upsert an entry in a shared memory document.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_set(
    client: &BuzzClient,
    raw_slug: &str,
    title: String,
    channel: Option<Uuid>,
    entry_id: Option<String>,
    raw_text: &str,
    raw_source: &str,
    raw_source_author: &str,
    source_channel: Option<Uuid>,
    explicitness: ExplicitnessArg,
    applies_to: Option<String>,
) -> Result<(), CliError> {
    let slug = parse_slug_arg(raw_slug)?;
    let scope = scope_from_channel(channel);
    let d_tag = scope.d_tag(&slug);
    let text = read_text_arg(raw_text)?;
    let source = SourceRef {
        event_id: parse_event_id_flag("--source", raw_source)?,
        author: parse_pubkey_flag("--source-author", raw_source_author)?.to_hex(),
        channel_id: source_channel,
    };
    let entry_id = entry_id.unwrap_or_else(|| DEFAULT_ENTRY_ID.to_string());

    let my_pubkey = client.keys().public_key();
    let current = fetch_author_head(client, &my_pubkey, scope, &d_tag).await?;
    let prior_created_at = current.as_ref().map(|(e, _)| e.created_at.as_secs());
    let created_at = monotonic_created_at(now_secs(), prior_created_at);

    let body = apply_set_upsert(
        current.as_ref().map(|(_, p)| &p.body),
        &slug,
        scope,
        title,
        entry_id,
        text,
        explicitness.into(),
        source,
        applies_to,
        created_at,
    )?;

    let event = build_shared_memory_event(client.keys(), &body, created_at)
        .map_err(map_shared_memory_err)?;
    let id = event.id.to_hex();
    submit_shared_memory(client, event).await?;
    eprintln!("wrote {d_tag} (event {id}, created_at {created_at})");
    Ok(())
}

/// `buzz mem shared repeat` — rewrite an existing entry in place and increment `repeat_count`.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_repeat(
    client: &BuzzClient,
    raw_slug: &str,
    entry_id: &str,
    raw_text: &str,
    raw_source: &str,
    raw_source_author: &str,
    source_channel: Option<Uuid>,
    channel: Option<Uuid>,
) -> Result<(), CliError> {
    let slug = parse_slug_arg(raw_slug)?;
    let scope = scope_from_channel(channel);
    let d_tag = scope.d_tag(&slug);
    let text = read_text_arg(raw_text)?;
    let source = SourceRef {
        event_id: parse_event_id_flag("--source", raw_source)?,
        author: parse_pubkey_flag("--source-author", raw_source_author)?.to_hex(),
        channel_id: source_channel,
    };

    let my_pubkey = client.keys().public_key();
    let (head, parsed) = fetch_author_head(client, &my_pubkey, scope, &d_tag)
        .await?
        .ok_or_else(|| CliError::NotFound(format!("not found: {d_tag}")))?;
    if parsed.body.is_tombstone() {
        return Err(CliError::NotFound(format!("tombstoned: {d_tag}")));
    }

    let created_at = monotonic_created_at(now_secs(), Some(head.created_at.as_secs()));
    let body = apply_repeat(&parsed.body, entry_id, text, source, created_at)?;
    let event = build_shared_memory_event(client.keys(), &body, created_at)
        .map_err(map_shared_memory_err)?;
    let id = event.id.to_hex();
    submit_shared_memory(client, event).await?;
    eprintln!("repeated {d_tag} entry {entry_id} (event {id}, created_at {created_at})");
    Ok(())
}

/// `buzz mem shared withdraw` — cascade-withdraw a cited source event.
pub async fn cmd_withdraw(
    client: &BuzzClient,
    raw_slug: &str,
    raw_source: &str,
    channel: Option<Uuid>,
) -> Result<(), CliError> {
    let slug = parse_slug_arg(raw_slug)?;
    let scope = scope_from_channel(channel);
    let d_tag = scope.d_tag(&slug);
    let source_event_id = parse_event_id_flag("--source", raw_source)?;

    let my_pubkey = client.keys().public_key();
    let (head, parsed) = fetch_author_head(client, &my_pubkey, scope, &d_tag)
        .await?
        .ok_or_else(|| CliError::NotFound(format!("not found: {d_tag}")))?;
    if parsed.body.is_tombstone() {
        return Err(CliError::NotFound(format!("tombstoned: {d_tag}")));
    }

    let created_at = monotonic_created_at(now_secs(), Some(head.created_at.as_secs()));
    let (next_body, withdrawal, tombstoned) =
        apply_withdraw(&parsed.body, &slug, scope, &source_event_id);
    if next_body == parsed.body {
        eprintln!("source {source_event_id} is not cited in {d_tag}; no changes published");
        return Ok(());
    }

    let event = build_shared_memory_event(client.keys(), &next_body, created_at)
        .map_err(map_shared_memory_err)?;
    let id = event.id.to_hex();
    submit_shared_memory(client, event).await?;
    if tombstoned {
        eprintln!(
            "withdrew {source_event_id} from {d_tag}; no entries remain, published tombstone (event {id}, created_at {created_at})"
        );
    } else {
        eprintln!(
            "withdrew {source_event_id} from {d_tag} (removed {} entries, {} surviving; event {id}, created_at {created_at})",
            withdrawal.withdrawn_entry_ids.len(),
            withdrawal.surviving_entry_ids.len()
        );
    }
    Ok(())
}

/// `buzz mem shared rm` — publish a tombstone withdrawing a shared memory document.
pub async fn cmd_rm(
    client: &BuzzClient,
    raw_slug: &str,
    channel: Option<Uuid>,
) -> Result<(), CliError> {
    let slug = parse_slug_arg(raw_slug)?;
    let scope = scope_from_channel(channel);
    let d_tag = scope.d_tag(&slug);

    let my_pubkey = client.keys().public_key();
    let current = fetch_author_head(client, &my_pubkey, scope, &d_tag).await?;
    let prior_created_at = current.as_ref().map(|(e, _)| e.created_at.as_secs());
    let created_at = monotonic_created_at(now_secs(), prior_created_at);

    let body = SharedMemoryBody::tombstone(slug.to_string(), scope);
    let event = build_shared_memory_event(client.keys(), &body, created_at)
        .map_err(map_shared_memory_err)?;
    let id = event.id.to_hex();
    submit_shared_memory(client, event).await?;
    eprintln!("tombstoned {d_tag} (event {id}, created_at {created_at})");
    Ok(())
}

pub async fn dispatch(cmd: SharedMemCmd, client: &BuzzClient) -> Result<(), CliError> {
    match cmd {
        SharedMemCmd::Ls {
            channel,
            workspace,
            author,
            json,
        } => cmd_ls(client, channel, workspace, author.as_deref(), json).await,
        SharedMemCmd::Get {
            slug,
            channel,
            workspace: _,
            author,
            json,
        } => cmd_get(client, &slug, channel, author.as_deref(), json).await,
        SharedMemCmd::Set {
            slug,
            title,
            channel,
            entry_id,
            text,
            source,
            source_author,
            source_channel,
            explicitness,
            applies_to,
        } => {
            cmd_set(
                client,
                &slug,
                title,
                channel,
                entry_id,
                &text,
                &source,
                &source_author,
                source_channel,
                explicitness,
                applies_to,
            )
            .await
        }
        SharedMemCmd::Repeat {
            slug,
            entry_id,
            text,
            source,
            source_author,
            source_channel,
            channel,
        } => {
            cmd_repeat(
                client,
                &slug,
                &entry_id,
                &text,
                &source,
                &source_author,
                source_channel,
                channel,
            )
            .await
        }
        SharedMemCmd::Withdraw {
            slug,
            source,
            channel,
        } => cmd_withdraw(client, &slug, &source, channel).await,
        SharedMemCmd::Rm { slug, channel } => cmd_rm(client, &slug, channel).await,
        SharedMemCmd::Learn {
            workspace,
            channel,
            window_hours,
            include_transcripts,
            transcript_agents,
            limit,
            dry_run,
            json,
        } => {
            crate::commands::mem_shared_learner::cmd_learn(
                client,
                workspace,
                channel,
                window_hours,
                include_transcripts,
                &transcript_agents,
                limit,
                dry_run,
                json,
            )
            .await
        }
        SharedMemCmd::Reconcile {
            workspace,
            channel,
            sources,
            dry_run,
            json,
        } => {
            crate::commands::mem_shared_learner::cmd_reconcile(
                client, workspace, channel, &sources, dry_run, json,
            )
            .await
        }
        SharedMemCmd::Consolidate {
            workspace,
            channel,
            max_entries,
            max_bytes,
            inferred_ttl_days,
            observed_ttl_days,
            stated_ttl_days,
            dry_run,
            json,
        } => {
            crate::commands::mem_shared_learner::cmd_consolidate(
                client,
                workspace,
                channel,
                max_entries,
                max_bytes,
                inferred_ttl_days,
                observed_ttl_days,
                stated_ttl_days,
                dry_run,
                json,
            )
            .await
        }
        SharedMemCmd::Workflow {
            mode,
            workspace,
            channel,
            agent,
            cron,
            window_hours,
            include_transcripts,
            transcript_agents,
            workflow_channel,
            install,
        } => {
            crate::commands::mem_shared_learner::cmd_workflow(
                client,
                mode,
                workspace,
                channel,
                &agent,
                cron.as_deref(),
                window_hours,
                include_transcripts,
                &transcript_agents,
                workflow_channel,
                install,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use nostr::Keys;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: SharedMemCmd,
    }

    fn hex64(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    fn make_source(id_char: char, author: &PublicKey, channel_id: Option<Uuid>) -> SourceRef {
        SourceRef {
            event_id: hex64(id_char),
            author: author.to_hex(),
            channel_id,
        }
    }

    fn make_entry(
        id: &str,
        text: &str,
        explicitness: Explicitness,
        sources: Vec<SourceRef>,
        repeat_count: u32,
        updated_at: u64,
    ) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            text: text.into(),
            explicitness,
            sources,
            applies_to: None,
            repeat_count,
            updated_at,
        }
    }

    // ── CLI argument parsing ──────────────────────────────────────────────

    #[test]
    fn cli_parses_all_shared_subcommands() {
        let ch = Uuid::new_v4();
        let ch_str = ch.to_string();
        let src_id = hex64('1');
        let author_pk = Keys::generate().public_key().to_hex();

        let ls = TestCli::try_parse_from([
            "shared",
            "ls",
            "--channel",
            &ch_str,
            "--author",
            &author_pk,
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            ls.cmd,
            SharedMemCmd::Ls {
                channel: Some(c),
                workspace: false,
                author: Some(_),
                json: true,
            } if c == ch
        ));

        let ls_ws = TestCli::try_parse_from(["shared", "ls", "--workspace"]).unwrap();
        assert!(matches!(
            ls_ws.cmd,
            SharedMemCmd::Ls {
                channel: None,
                workspace: true,
                ..
            }
        ));

        // --channel and --workspace conflict at clap parse time.
        assert!(
            TestCli::try_parse_from(["shared", "ls", "--channel", &ch_str, "--workspace"]).is_err()
        );

        let get = TestCli::try_parse_from([
            "shared",
            "get",
            "skill/deploy",
            "--channel",
            &ch_str,
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            get.cmd,
            SharedMemCmd::Get {
                ref slug,
                channel: Some(c),
                workspace: false,
                json: true,
                ..
            } if slug == "skill/deploy" && c == ch
        ));

        let get_ws =
            TestCli::try_parse_from(["shared", "get", "skill/deploy", "--workspace", "--json"])
                .unwrap();
        assert!(matches!(
            get_ws.cmd,
            SharedMemCmd::Get {
                ref slug,
                channel: None,
                workspace: true,
                json: true,
                ..
            } if slug == "skill/deploy"
        ));
        assert!(TestCli::try_parse_from([
            "shared",
            "get",
            "skill/deploy",
            "--workspace",
            "--channel",
            &ch_str,
        ])
        .is_err());

        let set = TestCli::try_parse_from([
            "shared",
            "set",
            "skill/deploy",
            "--title",
            "Deploy checklist",
            "--channel",
            &ch_str,
            "--entry-id",
            "migrations",
            "--text",
            "Run migrations first",
            "--source",
            &src_id,
            "--source-author",
            &author_pk,
            "--source-channel",
            &ch_str,
            "--explicitness",
            "instructed",
            "--applies-to",
            "team-ops",
        ])
        .unwrap();
        assert!(matches!(
            set.cmd,
            SharedMemCmd::Set {
                ref slug,
                ref title,
                channel: Some(c),
                entry_id: Some(ref eid),
                explicitness: ExplicitnessArg::Instructed,
                applies_to: Some(ref ctx),
                ..
            } if slug == "skill/deploy"
                && title == "Deploy checklist"
                && c == ch
                && eid == "migrations"
                && ctx == "team-ops"
        ));

        let repeat = TestCli::try_parse_from([
            "shared",
            "repeat",
            "skill/deploy",
            "--entry-id",
            "migrations",
            "--text",
            "Dry-run migrations first",
            "--source",
            &src_id,
            "--source-author",
            &author_pk,
        ])
        .unwrap();
        assert!(matches!(repeat.cmd, SharedMemCmd::Repeat { .. }));

        let withdraw = TestCli::try_parse_from([
            "shared",
            "withdraw",
            "skill/deploy",
            "--source",
            &src_id,
            "--channel",
            &ch_str,
        ])
        .unwrap();
        assert!(matches!(withdraw.cmd, SharedMemCmd::Withdraw { .. }));

        let rm = TestCli::try_parse_from(["shared", "rm", "skill/deploy", "--channel", &ch_str])
            .unwrap();
        assert!(matches!(
            rm.cmd,
            SharedMemCmd::Rm {
                ref slug,
                channel: Some(c),
            } if slug == "skill/deploy" && c == ch
        ));

        // Learner, reconcile, consolidate, and workflow require explicit mutually-exclusive scope.
        assert!(TestCli::try_parse_from(["shared", "learn"]).is_err());
        assert!(
            TestCli::try_parse_from(["shared", "learn", "--workspace", "--channel", &ch_str])
                .is_err()
        );
        let learn = TestCli::try_parse_from([
            "shared",
            "learn",
            "--workspace",
            "--window-hours",
            "12",
            "--include-transcripts",
            "--transcript-agent",
            &author_pk,
            "--dry-run",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            learn.cmd,
            SharedMemCmd::Learn {
                workspace: true,
                channel: None,
                window_hours: 12,
                include_transcripts: true,
                dry_run: true,
                json: true,
                ..
            }
        ));

        let reconcile = TestCli::try_parse_from([
            "shared",
            "reconcile",
            "--channel",
            &ch_str,
            "--source",
            &src_id,
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            reconcile.cmd,
            SharedMemCmd::Reconcile {
                workspace: false,
                channel: Some(c),
                json: true,
                ..
            } if c == ch
        ));

        let consolidate = TestCli::try_parse_from([
            "shared",
            "consolidate",
            "--workspace",
            "--max-entries",
            "12",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            consolidate.cmd,
            SharedMemCmd::Consolidate {
                workspace: true,
                channel: None,
                max_entries: 12,
                dry_run: true,
                json: true,
                ..
            }
        ));

        let wf = TestCli::try_parse_from([
            "shared",
            "workflow",
            "--mode",
            "consolidate",
            "--channel",
            &ch_str,
            "--agent",
            "Learner",
            "--cron",
            "45 4 * * *",
            "--install",
        ])
        .unwrap();
        assert!(matches!(
            wf.cmd,
            SharedMemCmd::Workflow {
                mode: crate::commands::mem_shared_learner::WorkflowModeArg::Consolidate,
                workspace: false,
                channel: Some(c),
                ref agent,
                install: true,
                ..
            } if c == ch && agent == "Learner"
        ));

        let wf_tx = TestCli::try_parse_from([
            "shared",
            "workflow",
            "--mode",
            "learn",
            "--workspace",
            "--agent",
            "Learner",
            "--include-transcripts",
            "--transcript-agent",
            &hex64('a'),
        ])
        .unwrap();
        assert!(matches!(
            wf_tx.cmd,
            SharedMemCmd::Workflow {
                mode: crate::commands::mem_shared_learner::WorkflowModeArg::Learn,
                workspace: true,
                include_transcripts: true,
                ref transcript_agents,
                ..
            } if transcript_agents == &[hex64('a')]
        ));
    }

    // ── Listing, head selection & tombstones ──────────────────────────────

    #[test]
    fn collect_listings_dedupes_heads_excludes_tombstones_and_filters_scope() {
        let author_a = Keys::generate();
        let author_b = Keys::generate();
        let ch_a = Uuid::new_v4();
        let ch_b = Uuid::new_v4();

        // Author A writes v1 then v2 for ws:skill/deploy.
        let ws_v1 = SharedMemoryBody::new(
            "skill/deploy",
            "Old deploy",
            MemoryScope::Workspace,
            vec![make_entry(
                "e1",
                "old",
                Explicitness::Observed,
                vec![make_source('1', &author_a.public_key(), None)],
                1,
                100,
            )],
        );
        let ws_v2 = SharedMemoryBody::new(
            "skill/deploy",
            "New deploy",
            MemoryScope::Workspace,
            vec![
                make_entry(
                    "e1",
                    "updated",
                    Explicitness::Instructed,
                    vec![make_source('1', &author_a.public_key(), None)],
                    3,
                    200,
                ),
                make_entry(
                    "e2",
                    "second",
                    Explicitness::Stated,
                    vec![make_source('2', &author_a.public_key(), None)],
                    2,
                    200,
                ),
            ],
        );
        let ev_ws_v1 = build_shared_memory_event(&author_a, &ws_v1, 100).unwrap();
        let ev_ws_v2 = build_shared_memory_event(&author_a, &ws_v2, 200).unwrap();

        // Author A writes then tombstones ws:skill/obsolete.
        let obs_live = SharedMemoryBody::new(
            "skill/obsolete",
            "Obsolete",
            MemoryScope::Workspace,
            vec![make_entry(
                "e1",
                "gone",
                Explicitness::Stated,
                vec![make_source('3', &author_a.public_key(), None)],
                1,
                100,
            )],
        );
        let obs_tomb = SharedMemoryBody::tombstone("skill/obsolete", MemoryScope::Workspace);
        let ev_obs_live = build_shared_memory_event(&author_a, &obs_live, 100).unwrap();
        let ev_obs_tomb = build_shared_memory_event(&author_a, &obs_tomb, 300).unwrap();

        // Author B writes channel-scoped memory in ch_a and ch_b.
        let ch_a_body = SharedMemoryBody::new(
            "skill/deploy",
            "Channel A deploy",
            MemoryScope::Channel { channel_id: ch_a },
            vec![make_entry(
                "e1",
                "ch_a rule",
                Explicitness::Instructed,
                vec![make_source('4', &author_b.public_key(), Some(ch_a))],
                4,
                150,
            )],
        );
        let ch_b_body = SharedMemoryBody::new(
            "skill/other",
            "Channel B skill",
            MemoryScope::Channel { channel_id: ch_b },
            vec![make_entry(
                "e1",
                "ch_b rule",
                Explicitness::Stated,
                vec![make_source('5', &author_b.public_key(), Some(ch_b))],
                1,
                160,
            )],
        );
        let ev_ch_a = build_shared_memory_event(&author_b, &ch_a_body, 150).unwrap();
        let ev_ch_b = build_shared_memory_event(&author_b, &ch_b_body, 160).unwrap();

        let all_events = vec![
            ev_ws_v1,
            ev_ws_v2,
            ev_obs_live,
            ev_obs_tomb,
            ev_ch_a,
            ev_ch_b,
        ];

        // All accessible scopes: 3 live heads (obsolete excluded, ws v1 superseded by v2).
        let all = collect_listings(all_events.clone(), ScopeFilter::All, None);
        assert_eq!(all.len(), 3);
        let ws_item = all.iter().find(|l| l.scope == "workspace").unwrap();
        assert_eq!(ws_item.title, "New deploy");
        assert_eq!(ws_item.entry_count, 2);
        assert_eq!(ws_item.repeat_count, 5);

        // Workspace-only filter.
        let ws_only = collect_listings(all_events.clone(), ScopeFilter::WorkspaceOnly, None);
        assert_eq!(ws_only.len(), 1);
        assert_eq!(ws_only[0].slug, "skill/deploy");

        // Channel filter isolates ch_a from ch_b and workspace.
        let ch_a_only = collect_listings(all_events.clone(), ScopeFilter::Channel(ch_a), None);
        assert_eq!(ch_a_only.len(), 1);
        assert_eq!(ch_a_only[0].title, "Channel A deploy");
        assert_eq!(ch_a_only[0].repeat_count, 4);

        // Author filter.
        let by_a = collect_listings(all_events, ScopeFilter::All, Some(&author_a.public_key()));
        assert_eq!(by_a.len(), 1);
        assert_eq!(by_a[0].author, author_a.public_key().to_hex());

        // Rendering produces expected tab-delimited fields.
        let rendered = render_listings_text(&ws_only);
        assert_eq!(rendered, "workspace\tskill/deploy\tNew deploy\t2\t5\n");
    }

    #[test]
    fn select_winning_live_head_respects_tombstones_and_picks_newest() {
        let author_a = Keys::generate();
        let author_b = Keys::generate();
        let slug = SharedMemorySlug::parse("skill/deploy").unwrap();
        let d = MemoryScope::Workspace.d_tag(&slug);

        let a_live = build_shared_memory_event(
            &author_a,
            &SharedMemoryBody::new(
                "skill/deploy",
                "A v1",
                MemoryScope::Workspace,
                vec![make_entry(
                    "e1",
                    "a",
                    Explicitness::Stated,
                    vec![make_source('1', &author_a.public_key(), None)],
                    1,
                    100,
                )],
            ),
            100,
        )
        .unwrap();
        let a_tomb = build_shared_memory_event(
            &author_a,
            &SharedMemoryBody::tombstone("skill/deploy", MemoryScope::Workspace),
            250,
        )
        .unwrap();

        // Only author A exists and tombstoned it -> NotFound("tombstoned: ...").
        let err = select_winning_live_head(
            vec![a_live.clone(), a_tomb.clone()],
            MemoryScope::Workspace,
            &d,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, CliError::NotFound(msg) if msg.contains("tombstoned")));

        // Author B has a live head -> B wins while A's tombstoned history stays suppressed.
        let b_live = build_shared_memory_event(
            &author_b,
            &SharedMemoryBody::new(
                "skill/deploy",
                "B live",
                MemoryScope::Workspace,
                vec![make_entry(
                    "e1",
                    "b",
                    Explicitness::Instructed,
                    vec![make_source('2', &author_b.public_key(), None)],
                    2,
                    200,
                )],
            ),
            200,
        )
        .unwrap();
        let (winner, parsed) = select_winning_live_head(
            vec![a_live, a_tomb, b_live.clone()],
            MemoryScope::Workspace,
            &d,
            None,
        )
        .unwrap();
        assert_eq!(winner.id, b_live.id);
        assert_eq!(parsed.body.title, "B live");

        // Head rendering includes title, slug, explicitness, repeat_count, and text.
        let text = render_head_text(&winner, &parsed);
        assert!(text.contains("B live (skill/deploy, workspace)"));
        assert!(text.contains("[instructed] id=e1 repeat_count=2: b"));

        let json = format_head_json(&winner, &parsed);
        assert_eq!(json["d_tag"], "ws:skill/deploy");
        assert_eq!(json["body"]["title"], "B live");
    }

    // ── Upsert, repeat, withdraw, tombstone logic ─────────────────────────

    #[test]
    fn upsert_creates_updates_and_preserves_other_entries() {
        let author = Keys::generate().public_key();
        let slug = SharedMemorySlug::parse("skill/release").unwrap();
        let s1 = make_source('1', &author, None);
        let s2 = make_source('2', &author, None);

        // Create new doc from None.
        let doc1 = apply_set_upsert(
            None,
            &slug,
            MemoryScope::Workspace,
            "Release runbook".into(),
            "tag-first".into(),
            "Sign release tags.".into(),
            Explicitness::Instructed,
            s1.clone(),
            Some("prod".into()),
            1_000,
        )
        .unwrap();
        assert_eq!(doc1.entries.len(), 1);
        assert_eq!(doc1.entries[0].repeat_count, 1);

        // Add second entry while keeping first.
        let doc2 = apply_set_upsert(
            Some(&doc1),
            &slug,
            MemoryScope::Workspace,
            "Release runbook v2".into(),
            "announce".into(),
            "Announce in #releases.".into(),
            Explicitness::Stated,
            s2.clone(),
            None,
            1_010,
        )
        .unwrap();
        assert_eq!(doc2.title, "Release runbook v2");
        assert_eq!(doc2.entries.len(), 2);

        // Upsert existing entry in place and append new source without duplicating.
        let doc3 = apply_set_upsert(
            Some(&doc2),
            &slug,
            MemoryScope::Workspace,
            "Release runbook v2".into(),
            "tag-first".into(),
            "Always SSH-sign release tags.".into(),
            Explicitness::Instructed,
            s2,
            Some("prod".into()),
            1_020,
        )
        .unwrap();
        assert_eq!(doc3.entries.len(), 2);
        let entry = doc3.entries.iter().find(|e| e.id == "tag-first").unwrap();
        assert_eq!(entry.text, "Always SSH-sign release tags.");
        assert_eq!(entry.sources.len(), 2);
        assert_eq!(entry.repeat_count, 1);
    }

    #[test]
    fn repeat_rewrites_in_place_and_increments_count() {
        let author = Keys::generate().public_key();
        let slug = SharedMemorySlug::parse("skill/release").unwrap();
        let s1 = make_source('1', &author, None);
        let s2 = make_source('2', &author, None);

        let doc = apply_set_upsert(
            None,
            &slug,
            MemoryScope::Workspace,
            "Release".into(),
            "tag-first".into(),
            "Sign tags.".into(),
            Explicitness::Instructed,
            s1,
            None,
            1_000,
        )
        .unwrap();

        let repeated = apply_repeat(
            &doc,
            "tag-first",
            "Always verify tag signature before push.",
            s2,
            1_050,
        )
        .unwrap();
        assert_eq!(repeated.entries.len(), 1);
        assert_eq!(repeated.entries[0].repeat_count, 2);
        assert_eq!(
            repeated.entries[0].text,
            "Always verify tag signature before push."
        );
        assert_eq!(repeated.entries[0].sources.len(), 2);

        // Missing entry -> NotFound.
        let missing = apply_repeat(
            &doc,
            "nonexistent",
            "text",
            make_source('3', &author, None),
            1_060,
        )
        .unwrap_err();
        assert!(matches!(missing, CliError::NotFound(_)));
    }

    #[test]
    fn withdraw_drops_unsupported_entries_and_tombstones_when_empty() {
        let author = Keys::generate().public_key();
        let ch = Uuid::new_v4();
        let scope = MemoryScope::Channel { channel_id: ch };
        let slug = SharedMemorySlug::parse("skill/ops").unwrap();
        let s1 = make_source('1', &author, Some(ch));
        let s2 = make_source('2', &author, Some(ch));

        let doc = SharedMemoryBody::new(
            slug.to_string(),
            "Ops",
            scope,
            vec![
                make_entry(
                    "only-s1",
                    "drop me",
                    Explicitness::Observed,
                    vec![s1.clone()],
                    1,
                    10,
                ),
                make_entry(
                    "both",
                    "keep me",
                    Explicitness::Stated,
                    vec![s1.clone(), s2.clone()],
                    1,
                    20,
                ),
            ],
        );

        // First withdraw removes `only-s1`, keeps `both` with s2 only.
        let (after_s1, res1, tomb1) = apply_withdraw(&doc, &slug, scope, &s1.event_id);
        assert!(!tomb1);
        assert!(!after_s1.is_tombstone());
        assert_eq!(res1.withdrawn_entry_ids, vec!["only-s1"]);
        assert_eq!(res1.surviving_entry_ids, vec!["both"]);
        assert_eq!(after_s1.entries.len(), 1);
        assert_eq!(after_s1.entries[0].sources.len(), 1);

        // Withdrawing the remaining source s2 tombstones the whole document.
        let (after_s2, res2, tomb2) = apply_withdraw(&after_s1, &slug, scope, &s2.event_id);
        assert!(tomb2);
        assert!(after_s2.is_tombstone());
        assert!(after_s2.entries.is_empty());
        assert_eq!(res2.withdrawn_entry_ids, vec!["both"]);
        assert!(after_s2.validate().is_ok());
    }

    #[test]
    fn author_head_filter_requests_strong_consistency() {
        let author = Keys::generate().public_key();
        let ch = Uuid::new_v4();

        let ws_filter = author_head_filter(&author, MemoryScope::Workspace, "ws:skill/deploy");
        assert_eq!(ws_filter["consistency"], "strong");
        assert_eq!(ws_filter["#d"][0], "ws:skill/deploy");
        assert!(ws_filter.get("#h").is_none());

        let ch_d = format!("ch:{ch}:skill/deploy");
        let ch_filter = author_head_filter(&author, MemoryScope::Channel { channel_id: ch }, &ch_d);
        assert_eq!(ch_filter["consistency"], "strong");
        assert_eq!(ch_filter["#h"][0], ch.to_string());
    }

    #[test]
    fn render_listings_text_sanitizes_tabs_and_newlines_in_titles() {
        let listing = SharedMemoryListing {
            scope: "workspace".into(),
            slug: "skill/deploy".into(),
            d_tag: "ws:skill/deploy".into(),
            title: "Line1\tCol\nLine2\rLine3".into(),
            author: hex64('a'),
            entry_count: 1,
            repeat_count: 2,
            event_id: hex64('b'),
            created_at: 100,
        };
        let rendered = render_listings_text(&[listing]);
        assert_eq!(rendered.lines().count(), 1);
        let cols: Vec<&str> = rendered.trim_end_matches('\n').split('\t').collect();
        assert_eq!(cols.len(), 5);
        assert_eq!(cols[2], "Line1 Col Line2 Line3");
    }

    #[tokio::test]
    async fn cmd_withdraw_short_circuits_noop_without_publishing_event() {
        use axum::{routing::post, Json, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let keys = Keys::generate();
        let cited = make_source('1', &keys.public_key(), None);
        let uncited_id = hex64('9');

        let body = SharedMemoryBody::new(
            "skill/ops",
            "Ops",
            MemoryScope::Workspace,
            vec![make_entry(
                "e1",
                "Keep this",
                Explicitness::Stated,
                vec![cited],
                1,
                100,
            )],
        );
        let head_event = build_shared_memory_event(&keys, &body, 100).unwrap();
        let query_payload = serde_json::json!([head_event]);

        let query_seen_strong = Arc::new(AtomicUsize::new(0));
        let publish_count = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let query_payload = query_payload.clone();
                    let query_seen_strong = Arc::clone(&query_seen_strong);
                    move |Json(filters): Json<serde_json::Value>| {
                        let query_payload = query_payload.clone();
                        let query_seen_strong = Arc::clone(&query_seen_strong);
                        async move {
                            if filters
                                .as_array()
                                .and_then(|arr| arr.first())
                                .and_then(|f| f.get("consistency"))
                                .and_then(|v| v.as_str())
                                == Some("strong")
                            {
                                query_seen_strong.fetch_add(1, Ordering::SeqCst);
                            }
                            Json(query_payload)
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let publish_count = Arc::clone(&publish_count);
                    move || {
                        let publish_count = Arc::clone(&publish_count);
                        async move {
                            publish_count.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"accepted": true, "message": ""}))
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = BuzzClient::new(format!("http://{addr}"), keys, None, None).unwrap();
        cmd_withdraw(&client, "skill/ops", &uncited_id, None)
            .await
            .unwrap();

        assert_eq!(query_seen_strong.load(Ordering::SeqCst), 1);
        assert_eq!(
            publish_count.load(Ordering::SeqCst),
            0,
            "no-op withdraw must not publish a replacement event"
        );
        server.abort();
    }
}
