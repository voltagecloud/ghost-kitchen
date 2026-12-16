//! NIP-SM Multiplayer Memory Learner & Consolidation Engine (zero-I/O).
//!
//! Pure, deterministic primitives implementing the five components of
//! scheduled multiplayer memory maintenance:
//!
//! 1. **Per-trust-scope isolation** ([`ChannelMetadata`], [`validate_learner_scope`],
//!    [`input_channel_allowed_for_learner_scope`]) — fail-closed separation
//!    between `workspace` (open, listed, non-DM, non-system channels) and
//!    individual restricted non-DM channels. Private DMs and system channels are
//!    never read, ingested, or cross-cited.
//! 2. **Low-signal chatter filtering & distillation** ([`distill`]) — drops
//!    one-offs, acknowledgments, routine status updates, workflow dispatch
//!    prompts, and secret-bearing text; distills durable guidance from channel
//!    threads, `NIP-AT` transcript summaries, handoff/return outcomes, and
//!    `buzz-ingest` GitHub/Linear/Slack events into `skill/*`, `person-skill/*`,
//!    and `profile/*` candidates with verified `sources[]` and 4-tier
//!    [`crate::shared_memory::Explicitness`].
//! 3. **Cascading withdrawal** ([`reconcile`]) — handles NIP-09 (`kind:5`)
//!    deletions, missing/soft-deleted sources, and `kind:40003` source edits
//!    that invalidate claims; removes unsupported entries and emits replacement
//!    heads or tombstones.
//! 4. **Repeat-correction detection** ([`consolidate::detect_repeat_correction`],
//!    [`consolidate::apply_signal_with_repeat_detection`]) — rewrites or
//!    relocates an existing entry in place and increments `repeat_count` instead
//!    of appending duplicates.
//! 5. **Nightly cross-agent consolidation & scheduled workflows**
//!    ([`consolidate::consolidate_scope`], [`workflows`]) — merges duplicate
//!    skills across agents within a scope, splits overgrown skills, retires
//!    stale entries, and builds Buzz `kind:30620` scheduled workflow YAML.

pub mod consolidate;
pub mod distill;
pub mod reconcile;
pub mod workflows;

use std::collections::{BTreeSet, HashMap};

use nostr::Event;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::kind::{
    event_is_shared, is_author_only_event_kind, is_shared_gated_kind, AUTHOR_ONLY_KINDS,
    KIND_AGENT_ENGRAM, KIND_GIFT_WRAP, KIND_NIP29_GROUP_METADATA, KIND_READ_STATE, KIND_TEAM,
    KIND_TEAM_AGENT_STATUS, P_GATED_KINDS, RESULT_GATED_KINDS,
};
use crate::shared_memory::{MemoryScope, SharedMemoryError, SLUG_MAX_LEN};

pub use consolidate::{
    apply_signal_with_repeat_detection, consolidate_scope, consolidate_scope_with_policy,
    detect_repeat_correction, ConsolidationConfig, ConsolidationPlan, ConsolidationSourcePolicy,
    MergedSlugRecord, RepeatCorrectionConfig, RepeatCorrectionMatch, RetiredEntryRecord,
    SignalApplication, SplitSlugRecord,
};
pub use distill::{
    classify_channel_event, contains_secret_pattern, distill_batch, filter_and_distill,
    DistillBatchReport, DistillConfig, DistilledSignal, DropReason, FilterDecision, HandoffStatus,
    LearnerInput, LearnerInputKind,
};
pub use reconcile::{
    edit_invalidates_entry, extract_authorized_deleted_event_ids, extract_authorized_latest_edits,
    extract_deleted_event_ids, extract_latest_edits, plan_cascading_withdrawals,
    plan_cascading_withdrawals_with_sources, InvalidationReason, PlannedWrite, VerifiedSourceInfo,
    WithdrawalPlan, WithdrawnEntryRecord,
};
pub use workflows::{build_scheduled_workflow_yaml, LearnerWorkflowMode, LearnerWorkflowSpec};

/// Errors returned by shared-memory learner and consolidation operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LearnerError {
    /// Target scope is invalid or disallowed (for example, a DM or system channel).
    #[error("invalid learner scope: {0}")]
    InvalidScope(String),
    /// Channel metadata event (`kind:39000`) failed validation.
    #[error("invalid channel metadata: {0}")]
    InvalidChannelMetadata(String),
    /// An input or memory head violated trust-scope isolation.
    #[error("cross-scope trust violation: {0}")]
    CrossScopeLeak(String),
    /// Scheduled workflow specification failed validation.
    #[error("invalid learner workflow configuration: {0}")]
    InvalidWorkflowConfig(String),
    /// Underlying NIP-SM validation error.
    #[error(transparent)]
    SharedMemory(#[from] SharedMemoryError),
}

/// Verified channel metadata parsed from a NIP-29 `kind:39000` event.
///
/// Visibility parsing is fail-closed: a channel is considered `is_open` only
/// when it explicitly carries `["public"]` and carries neither `["private"]`
/// nor `["closed"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMetadata {
    /// Canonical channel UUID (`d` tag).
    pub channel_id: Uuid,
    /// Channel display name (`name` tag).
    pub name: String,
    /// Functional channel type from the first `t` tag (`stream`, `forum`, `dm`, `workflow`, `system`).
    pub channel_type: Option<String>,
    /// True iff `["public"]` is present and neither `["private"]` nor `["closed"]` is present.
    pub is_open: bool,
    /// True iff `["unlisted"]` (or `["unlisted", "true"]`) is present.
    pub unlisted: bool,
    /// True iff `["hidden"]` is present.
    pub hidden: bool,
    /// True iff `["archived", "true"]` is present.
    pub archived: bool,
}

impl ChannelMetadata {
    /// Parse channel trust-scope metadata from a `kind:39000` NIP-29 group metadata event.
    ///
    /// Callers should verify the event signature (and relay signer when known)
    /// beforehand. Parsing fails closed on wrong kind, missing/non-canonical `d`
    /// UUID, or conflicting visibility flags.
    pub fn from_kind_39000(event: &Event) -> Result<Self, LearnerError> {
        let kind = u32::from(event.kind.as_u16());
        if kind != KIND_NIP29_GROUP_METADATA {
            return Err(LearnerError::InvalidChannelMetadata(format!(
                "expected kind {KIND_NIP29_GROUP_METADATA}, got {kind}"
            )));
        }

        let mut channel_id: Option<Uuid> = None;
        let mut d_count = 0usize;
        let mut name = String::new();
        let mut channel_type: Option<String> = None;
        let mut has_public = false;
        let mut has_private = false;
        let mut has_closed = false;
        let mut unlisted = false;
        let mut hidden = false;
        let mut archived = false;

        for tag in event.tags.iter() {
            let parts = tag.as_slice();
            let Some(key) = parts.first().map(String::as_str) else {
                continue;
            };
            let val = parts.get(1).map(String::as_str);
            match key {
                "d" => {
                    d_count += 1;
                    let raw = val.ok_or_else(|| {
                        LearnerError::InvalidChannelMetadata("missing `d` tag value".into())
                    })?;
                    let parsed = Uuid::parse_str(raw).map_err(|_| {
                        LearnerError::InvalidChannelMetadata(format!(
                            "invalid channel UUID in `d` tag: {raw:?}"
                        ))
                    })?;
                    if raw != parsed.to_string() {
                        return Err(LearnerError::InvalidChannelMetadata(
                            "channel UUID in `d` tag must be canonical lowercase hyphenated".into(),
                        ));
                    }
                    channel_id = Some(parsed);
                }
                "name" => {
                    if let Some(v) = val {
                        name = v.to_string();
                    }
                }
                "t" if channel_type.is_none() => {
                    if let Some(v) = val.filter(|v| !v.is_empty()) {
                        channel_type = Some(v.to_string());
                    }
                }
                "public" => has_public = true,
                "private" => has_private = true,
                "closed" => has_closed = true,
                "unlisted" if val.is_none() || val == Some("true") => unlisted = true,
                "hidden" => hidden = true,
                "archived" if val == Some("true") => archived = true,
                _ => {}
            }
        }

        if d_count != 1 {
            return Err(LearnerError::InvalidChannelMetadata(format!(
                "expected exactly one `d` tag, got {d_count}"
            )));
        }
        let Some(channel_id) = channel_id else {
            return Err(LearnerError::InvalidChannelMetadata(
                "missing `d` tag channel UUID".into(),
            ));
        };

        Ok(Self {
            channel_id,
            name,
            channel_type,
            is_open: has_public && !has_private && !has_closed,
            unlisted,
            hidden,
            archived,
        })
    }

    /// Returns `true` iff this channel is a DM channel (`channel_type == "dm"`).
    pub fn is_dm(&self) -> bool {
        self.channel_type.as_deref() == Some("dm")
    }

    /// Returns `true` iff this channel is an internal system channel (`channel_type == "system"`).
    pub fn is_system(&self) -> bool {
        self.channel_type.as_deref() == Some("system")
    }

    /// Returns `true` iff this channel satisfies NIP-SM's definition of a public
    /// workspace channel: open, listed, not hidden, and neither DM nor system.
    ///
    /// Fails closed when `channel_type` is missing or unknown-empty.
    pub fn is_public_workspace_channel(&self) -> bool {
        self.is_open
            && !self.unlisted
            && !self.hidden
            && matches!(
                self.channel_type.as_deref(),
                Some(t) if !t.is_empty() && t != "dm" && t != "system"
            )
    }

    /// Returns `true` iff this channel is a restricted non-DM, non-system channel
    /// eligible for its own isolated per-channel Learner trust scope.
    pub fn is_restricted_non_dm(&self) -> bool {
        !self.is_dm()
            && !self.is_system()
            && self.channel_type.as_deref().is_some_and(|t| !t.is_empty())
            && !self.is_public_workspace_channel()
    }
}

/// Validate a Learner's target [`MemoryScope`] against verified channel metadata
/// and return the exact sorted list of channel UUIDs the Learner is permitted to read.
///
/// Trust-scope guarantees (fail closed):
/// - `MemoryScope::Workspace`: returns only verified public workspace channels
///   (`open`, listed, not hidden, non-DM, non-system). DMs, private channels,
///   unlisted channels, and system channels are strictly excluded.
/// - `MemoryScope::Channel { channel_id }`: requires verified metadata for
///   `channel_id`, rejects DMs and system channels, and returns ONLY
///   `vec![channel_id]`.
pub fn validate_learner_scope(
    scope: MemoryScope,
    channels: &HashMap<Uuid, ChannelMetadata>,
) -> Result<Vec<Uuid>, LearnerError> {
    match scope {
        MemoryScope::Workspace => {
            let mut allowed: Vec<Uuid> = channels
                .values()
                .filter(|ch| ch.is_public_workspace_channel() && !ch.archived)
                .map(|ch| ch.channel_id)
                .collect();
            allowed.sort();
            Ok(allowed)
        }
        MemoryScope::Channel { channel_id } => {
            let Some(meta) = channels.get(&channel_id) else {
                return Err(LearnerError::InvalidScope(format!(
                    "channel {channel_id} metadata is unavailable; failing closed"
                )));
            };
            if meta.is_dm() {
                return Err(LearnerError::InvalidScope(format!(
                    "channel {channel_id} is a DM channel and cannot run a shared-memory learner"
                )));
            }
            if meta.is_system() {
                return Err(LearnerError::InvalidScope(format!(
                    "channel {channel_id} is a system channel and cannot run a shared-memory learner"
                )));
            }
            if meta.archived {
                return Err(LearnerError::InvalidScope(format!(
                    "channel {channel_id} is archived and cannot run a shared-memory learner"
                )));
            }
            if meta.channel_type.as_deref().is_none_or(str::is_empty) {
                return Err(LearnerError::InvalidScope(format!(
                    "channel {channel_id} has unknown channel type; failing closed"
                )));
            }
            Ok(vec![channel_id])
        }
    }
}

/// Returns `true` iff `event` belongs to an event kind permitted as a cited
/// NIP-SM `SourceRef` (exact mirror of the relay's provenance gate).
///
/// Private/encrypted/gated kinds — including NIP-17 gift wraps (`kind:1059`),
/// NIP-AE engrams (`kind:30174`), NIP-AT transcripts (`kind:44201`),
/// author-only kinds, p-gated kinds, result-gated kinds, team status, read
/// state, owner-private teams, and unshared `SHARED_GATED_KINDS` — are rejected.
pub fn is_citable_source_kind(event: &Event) -> bool {
    let kind = u32::from(event.kind.as_u16());
    !(kind == KIND_GIFT_WRAP
        || AUTHOR_ONLY_KINDS.contains(&kind)
        || is_author_only_event_kind(event)
        || P_GATED_KINDS.contains(&kind)
        || RESULT_GATED_KINDS.contains(&kind)
        || kind == KIND_AGENT_ENGRAM
        || kind == KIND_TEAM_AGENT_STATUS
        || kind == KIND_READ_STATE
        || kind == KIND_TEAM
        || (is_shared_gated_kind(kind) && !event_is_shared(event)))
}

/// Returns `true` iff a source event from `source_channel` is permitted to be
/// cited inside a NIP-SM record at `scope` (matching relay provenance policy).
///
/// Fails closed on any unknown channel UUID or DM channel.
pub fn source_allowed_for_scope(
    scope: MemoryScope,
    source_channel: Option<Uuid>,
    channels: &HashMap<Uuid, ChannelMetadata>,
) -> bool {
    let Some(actual_ch) = source_channel else {
        return true;
    };
    let Some(meta) = channels.get(&actual_ch) else {
        return false;
    };
    if meta.is_dm() {
        return false;
    }
    match scope {
        MemoryScope::Workspace => meta.is_public_workspace_channel(),
        MemoryScope::Channel {
            channel_id: target_ch,
        } => {
            let Some(target_meta) = channels.get(&target_ch) else {
                return false;
            };
            if target_meta.is_dm() || target_meta.is_system() {
                return false;
            }
            actual_ch == target_ch || meta.is_public_workspace_channel()
        }
    }
}

/// Stricter per-trust-scope input admission for a Learner run.
///
/// - In `MemoryScope::Workspace`: admits only events from verified public
///   workspace channels (or global non-channel public events).
/// - In `MemoryScope::Channel { channel_id }`: admits ONLY events from that
///   exact non-DM, non-system channel so per-channel Learners never cross-read
///   other channels or duplicate workspace-public learning.
pub fn input_channel_allowed_for_learner_scope(
    scope: MemoryScope,
    event_channel: Option<Uuid>,
    channels: &HashMap<Uuid, ChannelMetadata>,
) -> bool {
    match scope {
        MemoryScope::Workspace => match event_channel {
            None => true,
            Some(cid) => channels
                .get(&cid)
                .is_some_and(ChannelMetadata::is_public_workspace_channel),
        },
        MemoryScope::Channel {
            channel_id: target_ch,
        } => {
            let Some(target_meta) = channels.get(&target_ch) else {
                return false;
            };
            if target_meta.is_dm() || target_meta.is_system() {
                return false;
            }
            event_channel == Some(target_ch)
        }
    }
}

/// Error returned when an event carries a malformed, non-canonical, or duplicate `h` channel tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidChannelTag;

impl std::fmt::Display for InvalidChannelTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("event carries a malformed, non-canonical, or duplicate `h` channel tag")
    }
}

impl std::error::Error for InvalidChannelTag {}

/// Extract the single canonical channel UUID from an event's `h` tag, if present.
///
/// Fails closed (`Err(InvalidChannelTag)`) on any malformed, missing-value,
/// non-canonical/uppercase `h` tag or when an event carries multiple `h` tags
/// so a malformed/spoofed `h` tag is never silently downgraded to a global (`None`) event.
pub fn extract_event_channel(event: &Event) -> Result<Option<Uuid>, InvalidChannelTag> {
    let mut found: Option<Uuid> = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) == Some("h") {
            let raw = parts.get(1).ok_or(InvalidChannelTag)?.as_str();
            let parsed = Uuid::parse_str(raw).map_err(|_| InvalidChannelTag)?;
            if raw != parsed.to_string() || found.replace(parsed).is_some() {
                return Err(InvalidChannelTag);
            }
        }
    }
    Ok(found)
}

/// Extract normalized lowercase significant domain tokens (stop words removed)
/// for similarity matching, deduplication, and topic slugging.
///
/// Polarity/negation words (`"not"`, `"never"`, `"always"`, `"must"`) are
/// deliberately preserved so contradiction/polarity shifts remain visible.
pub(crate) fn significant_tokens(text: &str) -> BTreeSet<String> {
    const STOP_WORDS: &[&str] = &[
        "a", "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be",
        "been", "before", "being", "but", "by", "can", "could", "did", "do", "does", "doing",
        "done", "for", "from", "get", "got", "had", "has", "have", "he", "her", "here", "him",
        "his", "how", "i", "if", "in", "into", "is", "it", "its", "just", "let", "like", "make",
        "me", "more", "my", "now", "of", "on", "one", "only", "or", "our", "out", "please", "re",
        "she", "should", "so", "some", "still", "sure", "than", "that", "the", "their", "them",
        "then", "there", "these", "they", "this", "to", "too", "up", "us", "use", "very", "was",
        "we", "were", "what", "when", "where", "which", "who", "will", "with", "would", "you",
        "your",
    ];

    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .map(|raw| raw.trim_matches(['-', '_']))
        .filter(|tok| tok.len() >= 3)
        .map(str::to_ascii_lowercase)
        .filter(|tok| !STOP_WORDS.contains(&tok.as_str()))
        .collect()
}

/// Compute Jaccard similarity (`|A ∩ B| / |A ∪ B|`) between two token sets.
pub(crate) fn jaccard_similarity(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    if inter == 0 {
        return 0.0;
    }
    let union = a.len() + b.len() - inter;
    inter as f64 / union as f64
}

/// Compute overlap coefficient (`|A ∩ B| / min(|A|, |B|)`) between two token sets.
pub(crate) fn overlap_coefficient(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let denom = a.len().min(b.len());
    if denom == 0 {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    inter as f64 / denom as f64
}

/// Sanitize an arbitrary label into one valid NIP-SM slug segment (`^[a-z0-9][a-z0-9_-]{0,63}$`).
pub(crate) fn sanitize_slug_segment(raw: &str, max_len: usize) -> Option<String> {
    let cap = max_len.clamp(1, 64);
    let mut out = String::with_capacity(raw.len().min(cap));
    let mut last_sep = false;

    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            if out.len() >= cap {
                break;
            }
            out.push(lower);
            last_sep = false;
        } else if (lower == '-'
            || lower == '_'
            || lower.is_whitespace()
            || lower == '/'
            || lower == '.')
            && !out.is_empty()
            && !last_sep
        {
            if out.len() >= cap {
                break;
            }
            out.push('-');
            last_sep = true;
        }
    }

    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        return None;
    }
    let first = out.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return None;
    }
    Some(out)
}

/// Truncate a string cleanly to at most `max_bytes` on a UTF-8 char boundary.
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Validate that a candidate sub-slug fits within [`SLUG_MAX_LEN`] when prefixed.
pub(crate) fn fits_slug_budget(prefix_len: usize, sub_slug: &str) -> bool {
    prefix_len + sub_slug.len() <= SLUG_MAX_LEN
}

#[cfg(test)]
mod tests;
