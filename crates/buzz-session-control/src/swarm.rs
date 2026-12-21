//! Routing-layer swarm control payloads carried inside [`crate::Op::Swarm`]
//! (`docs/swarm-routing.md`).
//!
//! Swarms reuse registered persona templates and isolate each duplicate worker
//! on its own channel thread root, with no new Nostr keys and no changes to
//! `buzz-relay`.

use std::collections::{BTreeMap, BTreeSet};

use nostr::{Event, PublicKey};
use serde::{Deserialize, Serialize};

/// Tag marking a swarm-managed root message on the relay:
/// `["buzz-swarm", "<swarm_id>", "<roster_name>"]`.
pub const SWARM_TAG: &str = "buzz-swarm";
/// Hard upper bound on total workers inside one swarm (across `Create` and
/// `AddWorkers`).
pub const MAX_WORKERS_HARD_CAP: usize = 32;
/// Hard upper bound on workers submitted in a single `Create` or `AddWorkers`
/// NIP-44 envelope (keeps payloads well below [`crate::MAX_PLAINTEXT_BYTES`]).
pub const MAX_BATCH_WORKERS: usize = 16;
/// Default per-swarm concurrent Sandbox limit when omitted by the caller.
pub const DEFAULT_MAX_CONCURRENCY: u8 = 6;
/// Hard upper bound on per-swarm concurrency.
pub const MAX_CONCURRENCY_HARD_CAP: u8 = 16;
/// Minimum worker inactivity timeout override, in seconds.
pub const MIN_INACTIVITY_SECS: u64 = 120;
/// Maximum worker inactivity timeout override, in seconds.
pub const MAX_INACTIVITY_SECS: u64 = 3600;
/// Default worker inactivity timeout for swarm workers, in seconds.
pub const DEFAULT_INACTIVITY_SECS: u64 = 300;
/// Maximum length of a swarm title, in UTF-8 bytes.
pub const MAX_TITLE_BYTES: usize = 160;
/// Maximum length of a worker roster handle, in ASCII bytes.
pub const MAX_ROSTER_NAME_LEN: usize = 32;
/// Maximum serialized byte size of one worker trigger event.
pub const MAX_TRIGGER_EVENT_BYTES: usize = 60_000;
/// Maximum number of repository-relative `owned_paths` declared per worker.
pub const MAX_OWNED_PATHS_PER_WORKER: usize = 32;
/// Maximum UTF-8 byte length of a single `owned_paths` entry.
pub const MAX_OWNED_PATH_LEN: usize = 256;

/// Explicit role assigned to a swarm worker.
///
/// Builders hold exclusive write ownership over their declared `owned_paths`.
/// Verifiers and research workers are read-only and may overlap builder paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRole {
    /// Modifies files strictly within its assigned `owned_paths` / slice.
    Builder,
    /// Read-only independent verifier that checks requirements and reports defects.
    Verifier,
    /// Read-only investigator that gathers facts and reports findings.
    Research,
}

impl WorkerRole {
    /// Canonical lowercase string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builder => "builder",
            Self::Verifier => "verifier",
            Self::Research => "research",
        }
    }

    /// Parse a canonical lowercase role string.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "builder" => Some(Self::Builder),
            "verifier" => Some(Self::Verifier),
            "research" => Some(Self::Research),
            _ => None,
        }
    }

    /// Whether this role may write repository files (and therefore requires
    /// disjoint `owned_paths` with other writer workers).
    pub fn is_writer(self) -> bool {
        matches!(self, Self::Builder)
    }
}

impl std::fmt::Display for WorkerRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalize and validate one repository-relative path for `owned_paths`.
///
/// Strips redundant leading `./` and trailing `/`, while rejecting empty paths,
/// `.` / `..` traversal segments, leading `/`, backslashes, control characters,
/// and entries exceeding [`MAX_OWNED_PATH_LEN`] bytes.
pub fn normalize_owned_path(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_OWNED_PATH_LEN
        || raw.trim() != raw
        || raw.starts_with('/')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    let mut trimmed = raw;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed = trimmed.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.trim() != trimmed {
        return None;
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        segments.push(seg);
    }
    Some(segments.join("/"))
}

/// Validate and normalize a worker's `owned_paths` list.
pub fn normalize_owned_paths(paths: &[String]) -> Result<Vec<String>, ValidationError> {
    if paths.len() > MAX_OWNED_PATHS_PER_WORKER {
        return Err(ValidationError::InvalidOwnedPath);
    }
    let mut normalized = Vec::with_capacity(paths.len());
    for raw in paths {
        let Some(norm) = normalize_owned_path(raw) else {
            return Err(ValidationError::InvalidOwnedPath);
        };
        if !normalized
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&norm))
        {
            normalized.push(norm);
        }
    }
    Ok(normalized)
}

/// Whether two normalized relative paths refer to the same path or one is a
/// directory prefix of the other (respecting `/` segment boundaries).
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    if a == b {
        return true;
    }
    let is_prefix = |parent: &str, child: &str| {
        child.len() > parent.len()
            && child.starts_with(parent)
            && child.as_bytes()[parent.len()] == b'/'
    };
    is_prefix(&a, &b) || is_prefix(&b, &a)
}

/// Whether any path in `left` overlaps any path in `right`.
///
/// Callers should pass normalized paths (e.g. from [`normalize_owned_paths`]).
pub fn owned_paths_overlap(left: &[String], right: &[String]) -> bool {
    left.iter()
        .any(|l| right.iter().any(|r| paths_overlap(l, r)))
}

fn default_concurrency() -> u8 {
    DEFAULT_MAX_CONCURRENCY
}

/// How the Swarm Coordinator reports progress and completion to
/// `parent_thread_root`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyMode {
    /// Post one aggregated summary when every worker reaches a terminal state.
    #[default]
    All,
    /// Post a one-line progress note as each worker finishes, plus the final
    /// aggregated summary.
    Each,
    /// Do not post to `parent_thread_root`; callers inspect status or worker
    /// threads directly.
    None,
}

/// Maximum number of swarms returned by one `List` page.
pub const MAX_LIST_LIMIT: usize = 50;

/// Default number of swarms returned by one `List` page.
pub const DEFAULT_LIST_LIMIT: usize = 20;

/// Maximum serialized JSON byte size for one `List` reply (well below the
/// 65,535-byte session-control plaintext limit).
pub const MAX_LIST_RESPONSE_BYTES: usize = 48_000;

/// Maximum serialized JSON byte size for one swarm detail reply (`Create`,
/// `AddWorkers`, `Status`, `Cancel`), leaving >5 KB headroom below the
/// 65,535-byte session-control plaintext limit for the reply envelope.
pub const MAX_DETAIL_RESPONSE_BYTES: usize = 60_000;

/// Parse a `List` pagination cursor of the form `<created_at>:<swarm_id>`.
pub fn parse_list_cursor(cursor: &str) -> Option<(u64, &str)> {
    let (ts_raw, swarm_id) = cursor.split_once(':')?;
    if ts_raw.is_empty() || !ts_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ts: u64 = ts_raw.parse().ok()?;
    if !is_canonical_uuid(swarm_id) {
        return None;
    }
    Some((ts, swarm_id))
}

/// Format a `List` pagination cursor from `(created_at, swarm_id)`.
pub fn format_list_cursor(created_at: u64, swarm_id: &str) -> String {
    format!("{created_at}:{swarm_id}")
}

/// One [`crate::Op::Swarm`] control action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Read supported app names for this live parent through Op::Delegate only.
    ConnectorAccess {},
    /// Create a new swarm and enqueue its initial workers.
    Create(CreateRequest),
    /// Append additional workers (including duplicate personas) to an active
    /// swarm.
    AddWorkers(AddWorkersRequest),
    /// Read the durable state of one swarm.
    Status {
        /// Canonical lowercase hyphenated UUID of the swarm.
        swarm_id: String,
    },
    /// List swarms owned by this developer (paginated).
    List {
        /// Optional canonical channel UUID filter.
        #[serde(default)]
        channel_id: Option<String>,
        /// Optional canonical 64-hex parent thread root filter.
        #[serde(default)]
        parent_thread_root: Option<String>,
        /// When true, return only active (non-terminal) swarms.
        #[serde(default)]
        active_only: bool,
        /// Optional opaque cursor (`<created_at>:<swarm_id>`) from the prior page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        /// Optional maximum items to return (`1..=50`, default 20).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// Cancel queued workers and stop running Sandboxes for a whole swarm or
    /// one named worker.
    Cancel {
        /// Canonical lowercase hyphenated UUID of the swarm.
        swarm_id: String,
        /// Optional roster handle to cancel; omit to cancel the entire swarm.
        #[serde(default)]
        worker: Option<String>,
    },
}

/// Payload for [`Request::Create`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    /// Caller-chosen canonical lowercase hyphenated UUID.
    pub swarm_id: String,
    /// Relay WebSocket URL (`ws://` or `wss://`).
    pub relay_url: String,
    /// Canonical lowercase hyphenated channel UUID where worker threads live.
    pub channel_id: String,
    /// Optional canonical 64-hex parent thread root for fan-in summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_root: Option<String>,
    /// Short human-readable title for the swarm.
    pub title: String,
    /// Maximum number of concurrent worker Sandboxes for this swarm.
    #[serde(default = "default_concurrency")]
    pub max_concurrency: u8,
    /// Parent-thread notification mode.
    #[serde(default)]
    pub notify_mode: NotifyMode,
    /// Optional worker inactivity timeout override (clamped to
    /// `[MIN_INACTIVITY_SECS, MAX_INACTIVITY_SECS]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_inactivity_seconds: Option<u64>,
    /// Initial worker tasks to fan out.
    pub workers: Vec<WorkerSpec>,
}

/// Payload for [`Request::AddWorkers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddWorkersRequest {
    /// Target active swarm's canonical UUID.
    pub swarm_id: String,
    /// Additional workers to append to the active swarm.
    pub workers: Vec<WorkerSpec>,
}

/// One worker task inside a swarm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSpec {
    /// Unique roster handle inside the swarm (e.g. `brokkr-1`, `brokkr-2`).
    pub roster_name: String,
    /// Target registered persona's public key.
    pub agent_pubkey: PublicKey,
    /// Signed channel root message (kind 9 or 40002) published to `channel_id`,
    /// `p`-tagging `agent_pubkey` and carrying
    /// `["buzz-swarm", "<swarm_id>", "<roster_name>"]`.
    pub trigger: Event,
    /// Optional explicit worker role (`builder`, `verifier`, or `research`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<WorkerRole>,
    /// Optional repository-relative paths owned by this worker (exclusive write
    /// ownership for builders/default writers; read-only focus paths for
    /// verifiers and research workers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_paths: Vec<String>,
}

impl WorkerSpec {
    /// Whether this worker may write repository files (builders and legacy
    /// workers without an explicit read-only role).
    pub fn is_writer(&self) -> bool {
        self.role.is_none_or(WorkerRole::is_writer)
    }
}

/// Why a swarm request failed structural validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    /// Invalid swarm UUID.
    #[error("swarm_id must be a canonical lowercase UUID")]
    InvalidSwarmId,
    /// Invalid channel UUID.
    #[error("channel_id must be a canonical lowercase UUID")]
    InvalidChannelId,
    /// Invalid relay URL.
    #[error("relay_url must be a valid ws:// or wss:// URL")]
    InvalidRelayUrl,
    /// Invalid parent thread root event ID.
    #[error("parent_thread_root must be a lowercase 64-character hex event ID")]
    InvalidParentThread,
    /// Invalid title.
    #[error("title must be 1..=160 trimmed UTF-8 bytes without control characters")]
    InvalidTitle,
    /// Invalid concurrency setting.
    #[error("max_concurrency must be between 1 and {MAX_CONCURRENCY_HARD_CAP}")]
    InvalidConcurrency,
    /// Empty or oversized worker batch.
    #[error("workers must contain between 1 and {MAX_BATCH_WORKERS} entries per request")]
    InvalidWorkerCount,
    /// Invalid roster handle.
    #[error("worker roster_name must be 1..=32 lowercase [a-z0-9_-] starting with [a-z0-9]")]
    InvalidRosterName,
    /// Duplicate roster handle inside the batch.
    #[error("duplicate worker roster_name in request")]
    DuplicateRosterName,
    /// Duplicate trigger event ID inside the batch.
    #[error("duplicate worker trigger event ID in request")]
    DuplicateTriggerId,
    /// Trigger event failed signature, kind, size, or tag validation.
    #[error("worker trigger event is invalid: {0}")]
    InvalidTrigger(&'static str),
    /// Invalid pagination cursor.
    #[error("cursor must have the form <unix_seconds>:<canonical_swarm_uuid>")]
    InvalidCursor,
    /// Invalid pagination limit.
    #[error("limit must be between 1 and {MAX_LIST_LIMIT}")]
    InvalidLimit,
    /// Invalid `owned_paths` entry or count.
    #[error("owned_paths must contain at most {MAX_OWNED_PATHS_PER_WORKER} relative repository paths (1..={MAX_OWNED_PATH_LEN} bytes, no leading '/', '..', '\\\\', or control characters)")]
    InvalidOwnedPath,
    /// Two writer workers in the same swarm claimed overlapping `owned_paths`.
    #[error("builder workers in the same swarm cannot claim overlapping owned_paths")]
    OverlappingOwnedPaths,
}

/// Whether `value` is a canonical lowercase hyphenated UUID (`8-4-4-4-12`).
pub fn is_canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, b)| match idx {
        8 | 13 | 18 | 23 => *b == b'-',
        _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
    })
}

/// Whether `value` is a lowercase 64-character hex identifier (event ID or pubkey).
pub fn is_hex_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `value` is a valid worker roster name: 1..=32 ASCII bytes, starting
/// with `[a-z0-9]`, containing only `[a-z0-9_-]`.
pub fn is_roster_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=MAX_ROSTER_NAME_LEN).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Whether `title` is a valid swarm title.
pub fn is_valid_title(title: &str) -> bool {
    !title.is_empty()
        && title.len() <= MAX_TITLE_BYTES
        && title.trim() == title
        && !title.chars().any(char::is_control)
}

/// Whether `relay_url` is a valid `ws://` or `wss://` endpoint.
pub fn is_valid_relay_url(relay_url: &str) -> bool {
    url::Url::parse(relay_url)
        .ok()
        .is_some_and(|u| matches!(u.scheme(), "ws" | "wss") && u.host_str().is_some())
}

/// Clamp an optional worker inactivity override into the safe range.
pub fn clamp_inactivity_seconds(value: Option<u64>) -> u64 {
    value
        .unwrap_or(DEFAULT_INACTIVITY_SECS)
        .clamp(MIN_INACTIVITY_SECS, MAX_INACTIVITY_SECS)
}

/// Extract `(swarm_id, roster_name)` from a valid root `buzz-swarm` trigger event.
///
/// Returns `Some((swarm_id, roster_name))` only when `event` is a top-level
/// channel message (kind 9 or 40002, no `e` tags) carrying exactly one
/// well-formed `["buzz-swarm", "<uuid>", "<roster_name>"]` tag.
///
/// Shared with the mention listener so root swarm triggers bypass the
/// single-slot `buzz-mention-inbox-*` while follow-up replies (which carry `e`
/// tags and no `buzz-swarm` tag) continue routing normally.
pub fn swarm_root_tag(event: &Event) -> Option<(&str, &str)> {
    let kind = event.kind.as_u16();
    if kind != 9 && kind != 40002 {
        return None;
    }
    if event
        .tags
        .iter()
        .any(|tag| tag.as_slice().first().map(String::as_str) == Some("e"))
    {
        return None;
    }
    let mut found = None;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) == Some(SWARM_TAG) {
            if found.is_some() || slice.len() != 3 {
                return None;
            }
            let swarm_id = slice[1].as_str();
            let roster = slice[2].as_str();
            if !is_canonical_uuid(swarm_id) || !is_roster_name(roster) {
                return None;
            }
            found = Some((swarm_id, roster));
        }
    }
    found
}

/// Whether `event` is a swarm-managed root trigger message.
pub fn is_swarm_root_trigger(event: &Event) -> bool {
    swarm_root_tag(event).is_some()
}

/// Validate worker `owned_paths` and enforce disjoint write ownership across
/// all writer workers in `workers`.
pub fn validate_worker_ownership(workers: &[WorkerSpec]) -> Result<(), ValidationError> {
    let mut writer_paths: Vec<Vec<String>> = Vec::new();
    for worker in workers {
        let normalized = normalize_owned_paths(&worker.owned_paths)?;
        if worker.is_writer() && !normalized.is_empty() {
            if writer_paths
                .iter()
                .any(|existing| owned_paths_overlap(existing, &normalized))
            {
                return Err(ValidationError::OverlappingOwnedPaths);
            }
            writer_paths.push(normalized);
        }
    }
    Ok(())
}

/// Validate a batch of [`WorkerSpec`] entries against `(swarm_id, channel_id)`.
pub fn validate_worker_batch(
    swarm_id: &str,
    channel_id: &str,
    workers: &[WorkerSpec],
) -> Result<(), ValidationError> {
    if !is_canonical_uuid(swarm_id) {
        return Err(ValidationError::InvalidSwarmId);
    }
    if !is_canonical_uuid(channel_id) {
        return Err(ValidationError::InvalidChannelId);
    }
    if workers.is_empty() || workers.len() > MAX_BATCH_WORKERS {
        return Err(ValidationError::InvalidWorkerCount);
    }
    let mut seen_rosters = BTreeSet::new();
    let mut seen_triggers = BTreeSet::new();
    for worker in workers {
        if !is_roster_name(&worker.roster_name) {
            return Err(ValidationError::InvalidRosterName);
        }
        if !seen_rosters.insert(worker.roster_name.as_str()) {
            return Err(ValidationError::DuplicateRosterName);
        }
        if !seen_triggers.insert(worker.trigger.id) {
            return Err(ValidationError::DuplicateTriggerId);
        }
        validate_worker_trigger(swarm_id, channel_id, worker)?;
    }
    validate_worker_ownership(workers)?;
    Ok(())
}

fn validate_worker_trigger(
    swarm_id: &str,
    channel_id: &str,
    worker: &WorkerSpec,
) -> Result<(), ValidationError> {
    let event = &worker.trigger;
    let kind = event.kind.as_u16();
    if kind != 9 && kind != 40002 {
        return Err(ValidationError::InvalidTrigger(
            "trigger must be kind 9 or 40002",
        ));
    }
    let bytes = serde_json::to_vec(event)
        .map_err(|_| ValidationError::InvalidTrigger("trigger could not be serialized"))?;
    if bytes.len() > MAX_TRIGGER_EVENT_BYTES {
        return Err(ValidationError::InvalidTrigger(
            "trigger exceeds 60,000 bytes",
        ));
    }
    if event.verify().is_err() {
        return Err(ValidationError::InvalidTrigger(
            "trigger signature is invalid",
        ));
    }
    let channels: Vec<&str> = event
        .tags
        .iter()
        .filter_map(|tag| match tag.as_slice() {
            [k, v, ..] if k == "h" => Some(v.as_str()),
            _ => None,
        })
        .collect();
    if channels != [channel_id] {
        return Err(ValidationError::InvalidTrigger(
            "trigger must carry exactly one h tag matching channel_id",
        ));
    }
    let agent_hex = worker.agent_pubkey.to_hex();
    let addressed = event.tags.iter().any(|tag| match tag.as_slice() {
        [k, v, ..] if k == "p" => v == &agent_hex,
        _ => false,
    });
    if !addressed {
        return Err(ValidationError::InvalidTrigger(
            "trigger must p-tag worker agent_pubkey",
        ));
    }
    let Some((tag_swarm, tag_roster)) = swarm_root_tag(event) else {
        return Err(ValidationError::InvalidTrigger(
            "trigger must be a root message carrying one buzz-swarm tag",
        ));
    };
    if tag_swarm != swarm_id || tag_roster != worker.roster_name {
        return Err(ValidationError::InvalidTrigger(
            "trigger buzz-swarm tag must match swarm_id and roster_name",
        ));
    }
    Ok(())
}

impl CreateRequest {
    /// Validate all structural fields and signed worker triggers.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !is_canonical_uuid(&self.swarm_id) {
            return Err(ValidationError::InvalidSwarmId);
        }
        if !is_valid_relay_url(&self.relay_url) {
            return Err(ValidationError::InvalidRelayUrl);
        }
        if !is_canonical_uuid(&self.channel_id) {
            return Err(ValidationError::InvalidChannelId);
        }
        if let Some(parent) = &self.parent_thread_root {
            if !is_hex_id(parent) {
                return Err(ValidationError::InvalidParentThread);
            }
        }
        if !is_valid_title(&self.title) {
            return Err(ValidationError::InvalidTitle);
        }
        if self.max_concurrency == 0 || self.max_concurrency > MAX_CONCURRENCY_HARD_CAP {
            return Err(ValidationError::InvalidConcurrency);
        }
        validate_worker_batch(&self.swarm_id, &self.channel_id, &self.workers)
    }
}

impl AddWorkersRequest {
    /// Validate the request against the existing swarm's `channel_id`.
    pub fn validate(&self, channel_id: &str) -> Result<(), ValidationError> {
        validate_worker_batch(&self.swarm_id, channel_id, &self.workers)
    }
}

impl Request {
    /// Whether an enrolled hosted Paseo gateway may invoke this action.
    ///
    /// A connector lookup requires the live parent's own binding proof.
    pub fn gateway_may(&self) -> bool {
        !matches!(self, Self::ConnectorAccess {})
    }

    /// Validate structural fields that do not require stored swarm state.
    pub fn validate_shape(&self) -> Result<(), ValidationError> {
        match self {
            Self::ConnectorAccess {} => Ok(()),
            Self::Create(create) => create.validate(),
            Self::AddWorkers(add) => {
                if !is_canonical_uuid(&add.swarm_id) {
                    return Err(ValidationError::InvalidSwarmId);
                }
                if add.workers.is_empty() || add.workers.len() > MAX_BATCH_WORKERS {
                    return Err(ValidationError::InvalidWorkerCount);
                }
                let mut seen_rosters = BTreeSet::new();
                let mut seen_triggers = BTreeSet::new();
                for worker in &add.workers {
                    if !is_roster_name(&worker.roster_name) {
                        return Err(ValidationError::InvalidRosterName);
                    }
                    if !seen_rosters.insert(worker.roster_name.as_str()) {
                        return Err(ValidationError::DuplicateRosterName);
                    }
                    if !seen_triggers.insert(worker.trigger.id) {
                        return Err(ValidationError::DuplicateTriggerId);
                    }
                }
                validate_worker_ownership(&add.workers)?;
                Ok(())
            }
            Self::Status { swarm_id } => {
                if !is_canonical_uuid(swarm_id) {
                    return Err(ValidationError::InvalidSwarmId);
                }
                Ok(())
            }
            Self::List {
                channel_id,
                parent_thread_root,
                cursor,
                limit,
                ..
            } => {
                if let Some(ch) = channel_id {
                    if !is_canonical_uuid(ch) {
                        return Err(ValidationError::InvalidChannelId);
                    }
                }
                if let Some(parent) = parent_thread_root {
                    if !is_hex_id(parent) {
                        return Err(ValidationError::InvalidParentThread);
                    }
                }
                if let Some(cur) = cursor {
                    if parse_list_cursor(cur).is_none() {
                        return Err(ValidationError::InvalidCursor);
                    }
                }
                if let Some(lim) = limit {
                    if *lim == 0 || *lim > MAX_LIST_LIMIT {
                        return Err(ValidationError::InvalidLimit);
                    }
                }
                Ok(())
            }
            Self::Cancel { swarm_id, worker } => {
                if !is_canonical_uuid(swarm_id) {
                    return Err(ValidationError::InvalidSwarmId);
                }
                if let Some(roster) = worker {
                    if !is_roster_name(roster) {
                        return Err(ValidationError::InvalidRosterName);
                    }
                }
                Ok(())
            }
        }
    }
}

/// Lifecycle state of a routing-layer swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmState {
    /// At least one worker is non-terminal or still has a pending stop fence.
    Active,
    /// Every worker completed cleanly.
    Completed,
    /// All workers finished, with at least one failed or cancelled.
    PartialFailed,
    /// Every worker was cancelled.
    Cancelled,
}

impl SwarmState {
    /// Whether the swarm has reached a terminal state.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Active)
    }

    /// Kubernetes label value (`"active"` or `"terminal"`).
    pub fn label_value(self) -> &'static str {
        if self.is_terminal() {
            "terminal"
        } else {
            "active"
        }
    }
}

/// Lifecycle state of one worker inside a swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    /// Waiting for a concurrency slot.
    Queued,
    /// Claimed and launching its Sandbox.
    Launching,
    /// Sandbox active and processing the task.
    Running,
    /// Worker posted a terminal reply.
    Completed,
    /// Worker failed permanently.
    Failed,
    /// Worker was cancelled before completion.
    Cancelled,
}

impl WorkerState {
    /// Whether the worker is in a terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether the worker has a Sandbox launch or execution in flight.
    pub fn is_in_flight(self) -> bool {
        matches!(self, Self::Launching | Self::Running)
    }

    /// Wire key used in [`SwarmListItem::counts`].
    pub fn count_key(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Launching => "launching",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Public wire view of one worker inside [`SwarmDetail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmWorkerDetail {
    /// Roster handle within the swarm.
    pub roster_name: String,
    /// Worker persona public key (64-char lowercase hex).
    pub agent_pubkey: String,
    /// Worker thread root event ID (64-char lowercase hex).
    pub thread_root: String,
    /// Optional explicit worker role (`builder`, `verifier`, or `research`).
    #[serde(default)]
    pub role: Option<WorkerRole>,
    /// Normalized repo-relative path prefixes owned by this worker.
    #[serde(default)]
    pub owned_paths: Vec<String>,
    /// Deep link to the worker thread.
    pub link: String,
    /// Current worker lifecycle state.
    pub state: WorkerState,
    /// Launch attempts made so far.
    pub attempts: u8,
    /// Whether a fenced Sandbox stop is pending confirmation.
    pub stop_requested: bool,
    /// Kubernetes Sandbox name, if assigned.
    pub sandbox_name: Option<String>,
    /// Sandbox generation observed on launch, if known.
    pub generation: Option<String>,
    /// Pod UID observed on launch, if known.
    pub pod_uid: Option<String>,
    /// Last error code recorded for the worker, if any.
    pub last_error_code: Option<String>,
    /// Event ID of the worker's completion message, if any.
    pub completion_event_id: Option<String>,
    /// Short excerpt of the worker's completion summary, if any.
    pub summary_excerpt: Option<String>,
    /// Unix timestamp when the worker started running, if any.
    pub started_at: Option<u64>,
    /// Unix timestamp when the worker reached a terminal state, if any.
    pub finished_at: Option<u64>,
}

/// Public detail view of a swarm returned by `Create`, `AddWorkers`, `Status`,
/// and `Cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmDetail {
    /// Canonical lowercase hyphenated swarm UUID.
    pub swarm_id: String,
    /// Canonical lowercase hyphenated channel UUID.
    pub channel_id: String,
    /// Optional 64-hex parent thread root event ID.
    pub parent_thread_root: Option<String>,
    /// Human-readable swarm title.
    pub title: String,
    /// Overall swarm lifecycle state.
    pub state: SwarmState,
    /// Whether swarm-wide cancellation was requested.
    pub cancel_requested: bool,
    /// Effective per-swarm concurrent Sandbox limit.
    pub max_concurrency: u8,
    /// Parent-thread notification mode.
    pub notify_mode: NotifyMode,
    /// Unix timestamp when the swarm was created.
    pub created_at: u64,
    /// Unix timestamp when the swarm was last updated.
    pub updated_at: u64,
    /// Event ID of the fan-in summary posted to the parent thread, if any.
    pub parent_summary_event_id: Option<String>,
    /// Public view of every worker in the swarm.
    pub workers: Vec<SwarmWorkerDetail>,
    /// Set to `true` only when `owned_paths` were omitted to keep a legacy
    /// oversized detail payload within [`MAX_DETAIL_RESPONSE_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_paths_truncated: Option<bool>,
}

/// Compact summary of one swarm returned inside [`SwarmListResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmListItem {
    /// Canonical lowercase hyphenated swarm UUID.
    pub swarm_id: String,
    /// Canonical lowercase hyphenated channel UUID.
    pub channel_id: String,
    /// Optional 64-hex parent thread root event ID.
    pub parent_thread_root: Option<String>,
    /// Human-readable swarm title.
    pub title: String,
    /// Overall swarm lifecycle state.
    pub state: SwarmState,
    /// Whether swarm-wide cancellation was requested.
    pub cancel_requested: bool,
    /// Total number of workers in the swarm.
    pub worker_count: usize,
    /// Per-state worker counts.
    pub counts: BTreeMap<String, usize>,
    /// Unix timestamp when the swarm was created.
    pub created_at: u64,
    /// Unix timestamp when the swarm was last updated.
    pub updated_at: u64,
}

/// Success payload for `Create`, `AddWorkers`, and `Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmDetailResponse {
    /// Full detail view of the swarm.
    pub swarm: SwarmDetail,
}

/// Success payload for `List`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmListResponse {
    /// Swarms in this page.
    pub swarms: Vec<SwarmListItem>,
    /// Opaque pagination cursor when more items follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Success payload for `Cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmCancelResponse {
    /// Updated detail view of the swarm.
    pub swarm: SwarmDetail,
    /// Number of workers still waiting on fenced stop confirmation, if non-zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopping: Option<usize>,
}

/// Typed success response for [`crate::Op::Swarm`].
///
/// Serializes at the wire boundary with `"ok": true` alongside the variant's
/// exact fields.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum SwarmResponse {
    /// Detail view (`Create`, `AddWorkers`, `Status`).
    Detail(SwarmDetailResponse),
    /// Paginated list (`List`).
    List(SwarmListResponse),
    /// Cancel result (`Cancel`).
    Cancel(SwarmCancelResponse),
}

impl SwarmResponse {
    /// Construct a `Detail` response from a [`SwarmDetail`].
    pub fn detail(swarm: SwarmDetail) -> Self {
        Self::Detail(SwarmDetailResponse { swarm })
    }

    /// Construct a `List` response.
    pub fn list(swarms: Vec<SwarmListItem>, next_cursor: Option<String>) -> Self {
        Self::List(SwarmListResponse {
            swarms,
            next_cursor,
        })
    }

    /// Construct a `Cancel` response, omitting `stopping` when zero.
    pub fn cancel(swarm: SwarmDetail, stopping: usize) -> Self {
        Self::Cancel(SwarmCancelResponse {
            swarm,
            stopping: (stopping > 0).then_some(stopping),
        })
    }
}

impl Serialize for SwarmResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct OkEnvelope<'a, T: Serialize> {
            ok: bool,
            #[serde(flatten)]
            body: &'a T,
        }
        match self {
            Self::Detail(body) => OkEnvelope { ok: true, body }.serialize(serializer),
            Self::List(body) => OkEnvelope { ok: true, body }.serialize(serializer),
            Self::Cancel(body) => OkEnvelope { ok: true, body }.serialize(serializer),
        }
    }
}

/// Content of the Pod's signed proof inside an agent-attested Delegate request.
/// One persona can run in many Pods, each with separate delegation authority.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    /// The parent's bound channel.
    pub channel_id: String,
    /// The parent's bound thread.
    pub thread_root: String,
    /// A scoped coordinator operation.
    pub request: Request,
}

/// A direct channel reply, using the same NIP-10 markers as the SDK and relay.
pub fn thread_reply(
    channel: &str,
    root: &str,
    text: &str,
) -> Result<nostr::EventBuilder, ValidationError> {
    let id = nostr::EventId::from_hex(root).map_err(|_| ValidationError::InvalidParentThread)?;
    let thread = buzz_sdk::ThreadRef {
        root_event_id: id,
        parent_event_id: id,
    };
    buzz_sdk::build_message(
        channel
            .parse()
            .map_err(|_| ValidationError::InvalidChannelId)?,
        text,
        Some(&thread),
        &[],
        false,
        &[],
        &[],
    )
    .map_err(|_| ValidationError::InvalidTrigger("invalid worker reply"))
}

/// The roster view and final summary must agree on what the worker said.
/// With duplicate personas a parent's follow-up also bears the worker key.
pub fn is_worker_reply(event: &Event, agent: PublicKey, channel: &str, root: &str) -> bool {
    event.pubkey == agent
        && matches!(event.kind.as_u16(), 9 | 40002)
        && !buzz_sdk::progress::is_marked(event)
        && !event.tags.iter().any(|t| t.as_slice()[0] == "buzz-coder")
        && event
            .tags
            .iter()
            .filter(|tag| tag.as_slice()[0] == "h")
            .map(|t| t.as_slice())
            .eq([["h", channel].as_slice()])
        && buzz_core::nip10::parse_thread_markers(&event.tags)
            .resolve()
            .is_some_and(|(thread, _)| thread == root)
        && event.verify().is_ok()
}

/// Signed follow-up restricted to a single worker's thread. The outer event
/// bears the persona's identity. The inner proof identifies the parent Pod.
pub fn worker_message(
    key: &nostr::Keys,
    channel: &str,
    root: &str,
    agent: PublicKey,
    text: &str,
) -> Result<nostr::EventBuilder, ValidationError> {
    use nostr::Tag;
    let bad = |_| ValidationError::InvalidTrigger("invalid message tag");
    let builder = thread_reply(channel, root, text)?.tag(Tag::public_key(agent));
    let proof = builder
        .clone()
        .sign_with_keys(key)
        .map_err(|_| ValidationError::InvalidTrigger("could not sign worker message"))?;
    let encoded = serde_json::to_string(&proof)
        .map_err(|_| ValidationError::InvalidTrigger("invalid message"))?;
    Ok(builder
        .custom_created_at(proof.created_at)
        .tag(Tag::parse(["buzz-coder", &encoded]).map_err(bad)?))
}

/// Verify a parent Pod's signature over the exact message and routing tags.
/// The outer signature and the parent persona are checked by the caller.
pub fn verified_message(
    event: &Event,
    key: PublicKey,
    channel: &str,
    root: &str,
    agent: PublicKey,
) -> bool {
    let mut tags = event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t.first().is_none_or(|s| s != "auth"));
    let Some([marker, raw]) = tags.nth(3) else {
        return false;
    };
    if marker != "buzz-coder" || tags.next().is_some() || raw.len() > 65535 {
        return false;
    }
    let Ok(proof) = serde_json::from_str::<Event>(raw) else {
        return false;
    };
    let agent_hex = agent.to_hex();
    let expected = [
        vec!["h", channel],
        vec!["e", root, "", "reply"],
        vec!["p", agent_hex.as_str()],
    ];
    proof.pubkey == key
        && proof.created_at == event.created_at
        && proof.kind.as_u16() == 9
        && proof.kind == event.kind
        && proof.content == event.content
        && proof.tags.len() == 3
        && proof
            .tags
            .iter()
            .zip(&expected)
            .all(|(t, v)| t.as_slice() == v.as_slice())
        && event
            .tags
            .iter()
            .filter(|t| t.as_slice()[0] != "auth")
            .take(3)
            .eq(proof.tags.iter())
        && proof.verify().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const SWARM_ID: &str = "11111111-2222-4333-8444-555555555555";
    const CHANNEL_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    fn signed_trigger(
        signer: &Keys,
        channel: &str,
        agent: PublicKey,
        swarm_id: &str,
        roster: &str,
        content: &str,
    ) -> Event {
        EventBuilder::new(Kind::Custom(9), content)
            .tag(Tag::parse(["h", channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, swarm_id, roster]).unwrap())
            .sign_with_keys(signer)
            .unwrap()
    }

    #[test]
    fn duplicate_persona_workers_with_unique_triggers_validate() {
        let owner = Keys::generate();
        let brokkr = Keys::generate().public_key();
        let req = CreateRequest {
            swarm_id: SWARM_ID.into(),
            relay_url: "wss://relay.example.invalid".into(),
            channel_id: CHANNEL_ID.into(),
            parent_thread_root: Some("a".repeat(64)),
            title: "Parallel module fixes".into(),
            max_concurrency: 4,
            notify_mode: NotifyMode::All,
            worker_inactivity_seconds: Some(300),
            workers: vec![
                WorkerSpec {
                    roster_name: "brokkr-1".into(),
                    agent_pubkey: brokkr,
                    trigger: signed_trigger(
                        &owner, CHANNEL_ID, brokkr, SWARM_ID, "brokkr-1", "task 1",
                    ),
                    role: None,
                    owned_paths: Vec::new(),
                },
                WorkerSpec {
                    roster_name: "brokkr-2".into(),
                    agent_pubkey: brokkr,
                    trigger: signed_trigger(
                        &owner, CHANNEL_ID, brokkr, SWARM_ID, "brokkr-2", "task 2",
                    ),
                    role: None,
                    owned_paths: Vec::new(),
                },
            ],
        };
        assert_eq!(req.validate(), Ok(()));
        assert!(is_swarm_root_trigger(&req.workers[0].trigger));
    }

    #[test]
    fn rejects_duplicate_roster_and_reply_triggers() {
        let owner = Keys::generate();
        let brokkr = Keys::generate().public_key();
        let t1 = signed_trigger(&owner, CHANNEL_ID, brokkr, SWARM_ID, "brokkr-1", "task 1");
        let t2 = signed_trigger(&owner, CHANNEL_ID, brokkr, SWARM_ID, "brokkr-1", "task 2");
        assert_eq!(
            validate_worker_batch(
                SWARM_ID,
                CHANNEL_ID,
                &[
                    WorkerSpec {
                        roster_name: "brokkr-1".into(),
                        agent_pubkey: brokkr,
                        trigger: t1,
                        role: None,
                        owned_paths: Vec::new(),
                    },
                    WorkerSpec {
                        roster_name: "brokkr-1".into(),
                        agent_pubkey: brokkr,
                        trigger: t2,
                        role: None,
                        owned_paths: Vec::new(),
                    },
                ],
            ),
            Err(ValidationError::DuplicateRosterName)
        );

        let reply = EventBuilder::new(Kind::Custom(9), "follow up")
            .tag(Tag::parse(["h", CHANNEL_ID]).unwrap())
            .tag(Tag::public_key(brokkr))
            .tag(Tag::parse(["e", &"b".repeat(64), "", "root"]).unwrap())
            .tag(Tag::parse([SWARM_TAG, SWARM_ID, "brokkr-3"]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        assert!(!is_swarm_root_trigger(&reply));
        assert!(matches!(
            validate_worker_batch(
                SWARM_ID,
                CHANNEL_ID,
                &[WorkerSpec {
                    roster_name: "brokkr-3".into(),
                    agent_pubkey: brokkr,
                    trigger: reply,
                    role: None,
                    owned_paths: Vec::new(),
                }],
            ),
            Err(ValidationError::InvalidTrigger(_))
        ));
    }

    #[test]
    fn add_workers_and_roster_checks() {
        let owner = Keys::generate();
        let brokkr = Keys::generate().public_key();
        let add = AddWorkersRequest {
            swarm_id: SWARM_ID.into(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-3".into(),
                agent_pubkey: brokkr,
                trigger: signed_trigger(&owner, CHANNEL_ID, brokkr, SWARM_ID, "brokkr-3", "task 3"),
                role: None,
                owned_paths: Vec::new(),
            }],
        };
        assert_eq!(add.validate(CHANNEL_ID), Ok(()));
        assert!(!is_roster_name("Brokkr-1"));
        assert!(!is_roster_name("-brokkr"));
        assert!(is_roster_name("brokkr_1-a"));
        assert_eq!(clamp_inactivity_seconds(Some(10)), MIN_INACTIVITY_SECS);
        assert_eq!(clamp_inactivity_seconds(Some(99_999)), MAX_INACTIVITY_SECS);
        assert_eq!(clamp_inactivity_seconds(None), DEFAULT_INACTIVITY_SECS);

        let cur = format_list_cursor(1_700_000_000, "11111111-2222-4333-8444-555555555555");
        assert_eq!(
            parse_list_cursor(&cur),
            Some((1_700_000_000, "11111111-2222-4333-8444-555555555555"))
        );
        assert_eq!(parse_list_cursor("bad-cursor"), None);
        assert_eq!(parse_list_cursor("123:not-a-uuid"), None);

        let good_list = Request::List {
            channel_id: None,
            parent_thread_root: None,
            active_only: false,
            cursor: Some(cur),
            limit: Some(10),
        };
        assert!(good_list.validate_shape().is_ok());

        let bad_limit = Request::List {
            channel_id: None,
            parent_thread_root: None,
            active_only: false,
            cursor: None,
            limit: Some(MAX_LIST_LIMIT + 1),
        };
        assert_eq!(
            bad_limit.validate_shape(),
            Err(ValidationError::InvalidLimit)
        );

        let bad_cursor = Request::List {
            channel_id: None,
            parent_thread_root: None,
            active_only: false,
            cursor: Some("not-valid".into()),
            limit: None,
        };
        assert_eq!(
            bad_cursor.validate_shape(),
            Err(ValidationError::InvalidCursor)
        );
    }

    #[test]
    fn owned_paths_normalization_and_overlap_checks() {
        assert_eq!(
            normalize_owned_path("./crates/buzz-acp/"),
            Some("crates/buzz-acp".into())
        );
        assert_eq!(
            normalize_owned_path(".github/workflows/ci.yml"),
            Some(".github/workflows/ci.yml".into())
        );
        for good in [
            "./crates/buzz-acp/",
            ".github/workflows/ci.yml",
            "src/lib.rs",
        ] {
            let norm = normalize_owned_path(good).expect("expected valid path");
            assert_eq!(
                normalize_owned_path(&norm).as_deref(),
                Some(norm.as_str()),
                "normalization must be idempotent for {good:?} -> {norm:?}"
            );
        }
        for bad in [
            "",
            ".",
            "./",
            "/etc/passwd",
            "crates/../other",
            "crates\\foo",
            "crates//foo",
            " crates/foo",
            "crates/foo ",
            "foo /",
            "./ foo",
            "./ foo /",
            "crates/foo\n",
        ] {
            assert_eq!(normalize_owned_path(bad), None, "expected {bad:?} invalid");
        }
        assert!(paths_overlap("crates/foo", "crates/foo/src/lib.rs"));
        assert!(paths_overlap("crates/foo/src/lib.rs", "crates/foo"));
        assert!(paths_overlap("README.md", "readme.md"));
        assert!(!paths_overlap("crates/foo", "crates/foobar"));
        assert!(!paths_overlap("crates/foo", "crates/bar"));

        let owner = Keys::generate();
        let brokkr = Keys::generate().public_key();
        let tyr = Keys::generate().public_key();
        let make =
            |roster: &str, pk: PublicKey, role: Option<WorkerRole>, paths: &[&str]| WorkerSpec {
                roster_name: roster.into(),
                agent_pubkey: pk,
                trigger: signed_trigger(&owner, CHANNEL_ID, pk, SWARM_ID, roster, "task"),
                role,
                owned_paths: paths.iter().map(|s| (*s).to_owned()).collect(),
            };

        // Two builders with overlapping nested paths fail.
        assert_eq!(
            validate_worker_batch(
                SWARM_ID,
                CHANNEL_ID,
                &[
                    make(
                        "brokkr-1",
                        brokkr,
                        Some(WorkerRole::Builder),
                        &["./crates/a/"]
                    ),
                    make(
                        "brokkr-2",
                        brokkr,
                        Some(WorkerRole::Builder),
                        &["crates/a/src/lib.rs"],
                    ),
                ],
            ),
            Err(ValidationError::OverlappingOwnedPaths)
        );

        // Unspecified role defaults to writer and still conflicts with a builder.
        assert_eq!(
            validate_worker_batch(
                SWARM_ID,
                CHANNEL_ID,
                &[
                    make("brokkr-1", brokkr, None, &["crates/a"]),
                    make("brokkr-2", brokkr, Some(WorkerRole::Builder), &["crates/a"]),
                ],
            ),
            Err(ValidationError::OverlappingOwnedPaths)
        );

        // Builder + Verifier + Research on the same paths succeed, as do disjoint builders.
        assert_eq!(
            validate_worker_batch(
                SWARM_ID,
                CHANNEL_ID,
                &[
                    make("brokkr-1", brokkr, Some(WorkerRole::Builder), &["crates/a"]),
                    make(
                        "brokkr-2",
                        brokkr,
                        Some(WorkerRole::Builder),
                        &["crates/ab"]
                    ),
                    make("tyr-1", tyr, Some(WorkerRole::Verifier), &["crates/a"]),
                    make("tyr-2", tyr, Some(WorkerRole::Research), &["crates/a/src"]),
                ],
            ),
            Ok(())
        );

        // Backwards-compatible wire deserialization omits role and owned_paths.
        let legacy_spec = make("brokkr-1", brokkr, None, &[]);
        let json = serde_json::to_value(&legacy_spec).unwrap();
        assert!(json.get("role").is_none());
        assert!(json.get("owned_paths").is_none());
        let decoded: WorkerSpec = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.role, None);
        assert!(decoded.owned_paths.is_empty());
    }
}
