//! Low-signal chatter filter and multi-source distillation into NIP-SM candidates.
//!
//! Processes four verified input streams inside a single trust scope:
//! 1. Channel threads (`kind:9`, `kind:40002`, `kind:45001`, `kind:45003`)
//! 2. `NIP-AT` session transcript summaries (anchored to a verified citable
//!    channel message in the same thread — never citing `kind:44201` directly)
//! 3. Handoff/return outcomes (`buzz-completion`, `buzz-task`/`buzz-parent`,
//!    `kind:43004`, `kind:43006`)
//! 4. `buzz-ingest` GitHub, Linear, and Slack events (`ext-source` / `ext-action`)

use std::collections::{BTreeMap, HashMap, HashSet};

use nostr::Event;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::integration::{ext_fields, is_integration_event};
use crate::kind::{
    KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_JOB_ERROR, KIND_JOB_RESULT, KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2,
};
use crate::nip10::parse_thread_markers;
use crate::shared_memory::{
    is_lower_hex_64, Explicitness, SharedMemorySlug, SourceRef, APPLIES_TO_MAX_BYTES,
    ENTRY_ID_MAX_BYTES, ENTRY_TEXT_MAX_BYTES, TITLE_MAX_BYTES,
};

use super::{
    extract_event_channel, is_citable_source_kind, jaccard_similarity, sanitize_slug_segment,
    significant_tokens, truncate_utf8,
};

/// Outcome status for an agent handoff or return event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    /// Initial delegation handoff (`buzz-task` + `buzz-parent` without completion).
    Handoff,
    /// Completed handoff return (`buzz-completion` = `reported`).
    Reported,
    /// Terminal failed handoff return (`buzz-completion` = `failed`).
    Failed,
    /// Structured job result (`kind:43004`).
    JobResult,
    /// Structured job error (`kind:43006`).
    JobError,
}

/// Source stream classification for a [`LearnerInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LearnerInputKind {
    /// Ordinary channel thread root or reply message.
    ChannelMessage {
        /// Whether this message is a reply in an existing thread.
        is_reply: bool,
        /// Thread root event ID hex when known.
        thread_root: Option<String>,
        /// Whether the author is a known agent pubkey.
        is_from_agent: bool,
        /// Whether this message mentions an agent pubkey (`p` tag).
        mentions_agent: bool,
    },
    /// Handoff or return outcome between agents.
    HandoffOutcome {
        /// Handoff/return lifecycle outcome.
        outcome: HandoffStatus,
        /// Whether the completion was flagged `urgent`.
        urgent: bool,
        /// Originating task request event ID when carried in `buzz-task`.
        task_request_id: Option<String>,
    },
    /// External GitHub, Linear, or Slack occurrence mirrored by `buzz-ingest`.
    IntegrationEvent {
        /// Provider (`github`, `linear`, `slack`, ...).
        source: String,
        /// Normalized action (`pull_request_review.submitted`, `check_run.completed`, ...).
        action: String,
        /// Provider-side actor login/name.
        actor: String,
        /// Optional human reference (`owner/repo#42`, `ENG-123`).
        reference: Option<String>,
        /// Optional repository (`owner/repo`).
        repo: Option<String>,
        /// Optional PR review state (`approved`, `changes_requested`, `commented`).
        review_state: Option<String>,
        /// Optional CI check conclusion (`success`, `failure`, `timed_out`, ...).
        conclusion: Option<String>,
        /// Provider labels attached to the event.
        labels: Vec<String>,
    },
    /// Summary distilled from a decrypted `NIP-AT` transcript (`kind:44201`),
    /// anchored to a verified citable channel message in the same thread.
    TranscriptSummary {
        /// Harness turn ID.
        turn_id: String,
        /// Agent pubkey hex that produced the turn.
        agent_pubkey: String,
        /// Thread root event ID hex.
        thread_root: String,
        /// ACP stop reason (`end_turn`, `error`, `cancelled`, `max_tokens`, ...).
        stop_reason: String,
        /// Repositories touched during the turn (`owner/repo`).
        repos: Vec<String>,
    },
}

/// One normalized, scope-checked input event ready for chatter filtering and distillation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnerInput {
    /// Verified citable `SourceRef` pointing to a live, non-restricted event in scope.
    pub source: SourceRef,
    /// Unix timestamp (seconds) of the source event.
    pub created_at: u64,
    /// Effective UTF-8 text (incorporating the latest valid edit if edited).
    pub text: String,
    /// Stream-specific metadata.
    pub kind: LearnerInputKind,
    /// True when the event carries `["buzz:workflow", "true"]` (always dropped).
    pub is_workflow_dispatch: bool,
    /// Optional target participant 64-hex pubkey for person-targeted memories.
    pub target_pubkey: Option<String>,
}

/// Reason why the chatter filter dropped an input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// Event is a relay-signed workflow trigger message (`buzz:workflow=true`).
    WorkflowDispatch,
    /// Event text contains a credential or secret pattern (never written to plaintext NIP-SM).
    ContainsSecret,
    /// Event text explicitly retracts/disregards a previous statement (e.g. `"never mind"`).
    Retraction,
    /// Empty or trivially short message without explicit directive cues.
    EmptyOrTrivial,
    /// Short acknowledgment, greeting, or pleasantry (`thanks`, `lgtm`, `ok`, ...).
    Acknowledgment,
    /// Ephemeral one-off status update (`running tests`, `pushed`, `deploying now`, ...).
    StatusUpdate,
    /// Routine webhook noise (green CI, PR sync/open, bare approval).
    RoutineIntegrationNoise,
    /// Routine agent handoff or bare completion ping without reusable guidance.
    RoutineHandoffNoise,
    /// Routine agent transcript turn without errors or reusable operational insights.
    RoutineTranscriptNoise,
    /// Lacks durable directive, preference, internal-system fact, pitfall, or corroboration.
    InsufficientSignal,
}

/// A high-signal memory candidate distilled from one or more verified inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistilledSignal {
    /// Target logical NIP-SM slug (`skill/*`, `person-skill/<pk>/*`, or `profile/<pk>`).
    pub slug: String,
    /// Human-readable document title (non-empty, ≤ [`TITLE_MAX_BYTES`]).
    pub title: String,
    /// Stable entry ID within the document (≤ [`ENTRY_ID_MAX_BYTES`]).
    pub entry_id: String,
    /// Distilled memory statement (≤ [`ENTRY_TEXT_MAX_BYTES`]).
    pub text: String,
    /// Four-tier explicitness (`Instructed`, `Stated`, `Observed`, `Inferred`).
    pub explicitness: Explicitness,
    /// Primary verified source citation.
    pub source: SourceRef,
    /// Additional corroborating source citations (for merged/corroborated patterns).
    #[serde(default)]
    pub extra_sources: Vec<SourceRef>,
    /// Optional context/team scope (`applies_to`) for scoped coexistence.
    pub applies_to: Option<String>,
    /// Whether this signal represents a human/review correction of existing work.
    pub is_correction: bool,
    /// Timestamp (Unix seconds) of the latest contributing source.
    pub created_at: u64,
    /// Deterministic signal quality score (0..=100).
    pub score: u32,
}

/// Result of running the chatter filter on one [`LearnerInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterDecision {
    /// Low-signal or disallowed input dropped with an explicit reason.
    Drop(DropReason),
    /// High-signal candidate ready for repeat-correction check and upsert.
    Keep(Box<DistilledSignal>),
}

/// Configuration knobs for chatter filtering and distillation.
#[derive(Debug, Clone, PartialEq)]
pub struct DistillConfig {
    /// Minimum non-whitespace character length for non-directive messages.
    pub min_text_chars: usize,
    /// Minimum score (0..=100) required to keep a signal.
    pub min_signal_score: u32,
    /// Minimum distinct source events required to admit a tentative `Inferred` signal.
    pub min_inferred_corroboration: usize,
    /// Similarity threshold for grouping corroborating tentative signals.
    pub corroboration_similarity: f64,
}

impl Default for DistillConfig {
    fn default() -> Self {
        Self {
            min_text_chars: 24,
            min_signal_score: 55,
            min_inferred_corroboration: 2,
            corroboration_similarity: 0.45,
        }
    }
}

/// Aggregate result of filtering and distilling a batch of [`LearnerInput`]s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistillBatchReport {
    /// Total inputs inspected.
    pub total_inputs: usize,
    /// Count of inputs dropped by the chatter filter.
    pub dropped_count: usize,
    /// Per-reason drop breakdown for observability.
    pub drop_reasons: BTreeMap<String, usize>,
    /// Surviving distilled signals ready for repeat-correction matching and publishing.
    pub signals: Vec<DistilledSignal>,
}

/// Classify a raw signed Nostr channel event into a [`LearnerInput`].
///
/// Returns `None` if the event fails signature verification, is soft-deleted
/// in `deleted_ids`, is not a citable NIP-SM source kind, or is not one of the
/// supported conversation/handoff/integration kinds.
pub fn classify_channel_event(
    event: &Event,
    agent_pubkeys: &HashSet<String>,
    latest_edits: &HashMap<String, (u64, String, String)>,
    deleted_ids: &HashSet<String>,
) -> Option<LearnerInput> {
    if event.verify().is_err() {
        return None;
    }
    let event_id = event.id.to_hex();
    if deleted_ids.contains(&event_id) {
        return None;
    }
    if !is_citable_source_kind(event) {
        return None;
    }

    let kind_u32 = u32::from(event.kind.as_u16());
    let Ok(channel_id) = extract_event_channel(event) else {
        return None;
    };
    let author = event.pubkey.to_hex();
    let effective_text = latest_edits
        .get(&event_id)
        .filter(|(_, editor, _)| editor == &author)
        .map(|(_, _, edited)| edited.clone())
        .unwrap_or_else(|| event.content.clone());

    let is_workflow_dispatch = event
        .tags
        .iter()
        .any(|t| matches!(t.as_slice(), [k, v, ..] if k == "buzz:workflow" && v == "true"));

    let source = SourceRef {
        event_id,
        author: author.clone(),
        channel_id,
    };

    let kind = match kind_u32 {
        KIND_JOB_RESULT => LearnerInputKind::HandoffOutcome {
            outcome: HandoffStatus::JobResult,
            urgent: false,
            task_request_id: first_tag_value(event, "e"),
        },
        KIND_JOB_ERROR => LearnerInputKind::HandoffOutcome {
            outcome: HandoffStatus::JobError,
            urgent: true,
            task_request_id: first_tag_value(event, "e"),
        },
        KIND_STREAM_MESSAGE | KIND_STREAM_MESSAGE_V2 | KIND_FORUM_POST | KIND_FORUM_COMMENT => {
            if is_integration_event(&event.tags) {
                let fields = ext_fields(&event.tags);
                let labels = fields
                    .get("labels")
                    .map(|raw| {
                        raw.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                LearnerInputKind::IntegrationEvent {
                    source: fields.get("source").cloned().unwrap_or_default(),
                    action: fields.get("action").cloned().unwrap_or_default(),
                    actor: fields.get("actor").cloned().unwrap_or_default(),
                    reference: fields.get("ref").cloned(),
                    repo: fields.get("repo").cloned(),
                    review_state: fields.get("review_state").cloned(),
                    conclusion: fields.get("conclusion").cloned(),
                    labels,
                }
            } else if let Some((outcome, urgent, task_request_id)) = parse_handoff_tags(event) {
                LearnerInputKind::HandoffOutcome {
                    outcome,
                    urgent,
                    task_request_id,
                }
            } else {
                let markers = parse_thread_markers(&event.tags);
                let resolved = markers.resolve();
                let is_reply = resolved.is_some();
                let thread_root = resolved.map(|(r, _)| r);
                let is_from_agent = agent_pubkeys.contains(&author);
                let mentions_agent = event.tags.iter().any(|t| {
                    let parts = t.as_slice();
                    parts.first().map(String::as_str) == Some("p")
                        && parts
                            .get(1)
                            .is_some_and(|pk| agent_pubkeys.contains(pk.as_str()))
                });
                LearnerInputKind::ChannelMessage {
                    is_reply,
                    thread_root,
                    is_from_agent,
                    mentions_agent,
                }
            }
        }
        _ => return None,
    };

    Some(LearnerInput {
        source,
        created_at: event.created_at.as_secs(),
        text: effective_text,
        kind,
        is_workflow_dispatch,
        target_pubkey: None,
    })
}

fn first_tag_value(event: &Event, name: &str) -> Option<String> {
    event.tags.iter().find_map(|t| {
        let parts = t.as_slice();
        (parts.first().map(String::as_str) == Some(name))
            .then(|| parts.get(1).cloned())
            .flatten()
    })
}

fn parse_handoff_tags(event: &Event) -> Option<(HandoffStatus, bool, Option<String>)> {
    let mut task_request_id = None;
    let mut has_parent = false;
    let mut completion: Option<(HandoffStatus, bool)> = None;

    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        match parts {
            [k, req, ..] if k == "buzz-task" => {
                task_request_id = Some(req.clone());
            }
            [k, _, ..] if k == "buzz-parent" => {
                has_parent = true;
            }
            [k, v, status, urgency] if k == "buzz-completion" && v == "1" => {
                let outcome = match status.as_str() {
                    "reported" => HandoffStatus::Reported,
                    "failed" => HandoffStatus::Failed,
                    _ => continue,
                };
                let urgent = urgency == "urgent";
                completion = Some((outcome, urgent));
            }
            _ => {}
        }
    }

    if let Some((status, urgent)) = completion {
        return Some((status, urgent, task_request_id));
    }
    if task_request_id.is_some() && has_parent {
        return Some((HandoffStatus::Handoff, false, task_request_id));
    }
    None
}

/// Returns `true` if `text` appears to contain a private key, API token, or
/// credential that MUST NEVER be persisted into plaintext `kind:30182` memory.
pub fn contains_secret_pattern(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const FIXED_MARKERS: &[&str] = &[
        "nsec1",
        "-----begin ",
        "ghp_",
        "gho_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "sk-ant-",
        "sk-proj-",
        "sk-live-",
        "glpat-",
        "npm_",
        "aws_secret_access_key",
        "buzz_private_key=",
        "password=",
        "api_key=",
    ];
    if FIXED_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }

    // AWS access key ID shape (`AKIA` + 16 uppercase alphanumerics) — scan ALL occurrences.
    for (idx, _) in text.match_indices("AKIA") {
        let rest = &text[idx + 4..];
        if rest.len() >= 16
            && rest
                .as_bytes()
                .iter()
                .take(16)
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return true;
        }
    }

    // `Bearer <token>` with a 16+ char non-whitespace token — scan ALL occurrences
    // using ASCII byte matching so non-ASCII case folding cannot shift byte offsets.
    let bytes = text.as_bytes();
    if bytes.len() >= 7 {
        for idx in 0..=bytes.len() - 7 {
            if bytes[idx..idx + 7].eq_ignore_ascii_case(b"bearer ") {
                let token = text[idx + 7..]
                    .split_whitespace()
                    .next()
                    .unwrap_or_default();
                let token_lower = token.to_ascii_lowercase();
                if token.len() >= 16 && !token_lower.contains("redacted") && !token.contains('<') {
                    return true;
                }
            }
        }
    }

    false
}

/// Returns `true` when lowercase text explicitly retracts or disregards a statement.
pub(crate) fn is_retraction_text(lower: &str) -> bool {
    const RETRACTION_MARKERS: &[&str] = &[
        "[deleted]",
        "[retracted]",
        "[removed]",
        "retracted",
        "disregard",
        "scratch that",
        "ignore this",
        "ignore that",
        "ignore previous",
        "never mind",
        "nevermind",
        "nvm",
        "no longer applies",
        "no longer valid",
        "redacted",
    ];
    RETRACTION_MARKERS.iter().any(|m| lower.contains(m))
}

/// Filter and distill a single [`LearnerInput`] (without cross-input corroboration).
///
/// For batch processing that also promotes corroborated tentative patterns into
/// `Inferred` entries, prefer [`distill_batch`].
pub fn filter_and_distill(input: &LearnerInput, cfg: &DistillConfig) -> FilterDecision {
    match classify_single(input, cfg) {
        SingleOutcome::Drop(reason) => FilterDecision::Drop(reason),
        SingleOutcome::Keep(sig) => FilterDecision::Keep(Box::new(sig)),
        SingleOutcome::Tentative(_) => FilterDecision::Drop(DropReason::InsufficientSignal),
    }
}

/// Filter and distill a batch of [`LearnerInput`]s inside one trust scope.
///
/// Drops low-signal chatter (~5/6 one-offs & status updates), enforces the
/// secret guard, admits strong `Instructed`/`Stated`/`Observed` signals, and
/// admits tentative `Inferred` patterns ONLY when corroborated across at least
/// `cfg.min_inferred_corroboration` distinct source events.
pub fn distill_batch(inputs: &[LearnerInput], cfg: &DistillConfig) -> DistillBatchReport {
    let mut drop_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut dropped_count = 0usize;
    let mut signals: Vec<DistilledSignal> = Vec::new();
    let mut tentatives: Vec<DistilledSignal> = Vec::new();

    for input in inputs {
        match classify_single(input, cfg) {
            SingleOutcome::Drop(reason) => {
                dropped_count += 1;
                *drop_reasons
                    .entry(drop_reason_label(reason).to_string())
                    .or_default() += 1;
            }
            SingleOutcome::Keep(sig) => signals.push(sig),
            SingleOutcome::Tentative(sig) => tentatives.push(sig),
        }
    }

    // Corroborate tentative (`Inferred`) signals across distinct source events.
    let mut used = vec![false; tentatives.len()];
    let token_sets: Vec<_> = tentatives
        .iter()
        .map(|t| significant_tokens(&t.text))
        .collect();

    for i in 0..tentatives.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut cluster = vec![i];
        let mut distinct_events: HashSet<&str> = HashSet::new();
        distinct_events.insert(tentatives[i].source.event_id.as_str());

        for j in (i + 1)..tentatives.len() {
            if used[j] || tentatives[j].slug != tentatives[i].slug {
                continue;
            }
            let sim = jaccard_similarity(&token_sets[i], &token_sets[j]);
            if sim >= cfg.corroboration_similarity {
                used[j] = true;
                distinct_events.insert(tentatives[j].source.event_id.as_str());
                cluster.push(j);
            }
        }

        if distinct_events.len() >= cfg.min_inferred_corroboration {
            let mut primary = tentatives[cluster[0]].clone();
            primary.explicitness = Explicitness::Inferred;
            primary.score = primary.score.saturating_add(15).min(100);
            for &idx in &cluster[1..] {
                let other = &tentatives[idx];
                if other.created_at > primary.created_at {
                    primary.created_at = other.created_at;
                }
                if other.source.event_id != primary.source.event_id
                    && !primary
                        .extra_sources
                        .iter()
                        .any(|s| s.event_id == other.source.event_id)
                {
                    primary.extra_sources.push(other.source.clone());
                }
            }
            signals.push(primary);
        } else {
            let dropped = cluster.len();
            dropped_count += dropped;
            *drop_reasons
                .entry(drop_reason_label(DropReason::InsufficientSignal).to_string())
                .or_default() += dropped;
        }
    }

    DistillBatchReport {
        total_inputs: inputs.len(),
        dropped_count,
        drop_reasons,
        signals,
    }
}

enum SingleOutcome {
    Drop(DropReason),
    Keep(DistilledSignal),
    Tentative(DistilledSignal),
}

fn drop_reason_label(reason: DropReason) -> &'static str {
    match reason {
        DropReason::WorkflowDispatch => "workflow_dispatch",
        DropReason::ContainsSecret => "contains_secret",
        DropReason::Retraction => "retraction",
        DropReason::EmptyOrTrivial => "empty_or_trivial",
        DropReason::Acknowledgment => "acknowledgment",
        DropReason::StatusUpdate => "status_update",
        DropReason::RoutineIntegrationNoise => "routine_integration_noise",
        DropReason::RoutineHandoffNoise => "routine_handoff_noise",
        DropReason::RoutineTranscriptNoise => "routine_transcript_noise",
        DropReason::InsufficientSignal => "insufficient_signal",
    }
}

fn classify_single(input: &LearnerInput, cfg: &DistillConfig) -> SingleOutcome {
    if input.is_workflow_dispatch {
        return SingleOutcome::Drop(DropReason::WorkflowDispatch);
    }
    if input.source.validate().is_err() {
        return SingleOutcome::Drop(DropReason::InsufficientSignal);
    }

    let trimmed = normalize_whitespace(&input.text);
    if trimmed.is_empty() {
        return SingleOutcome::Drop(DropReason::EmptyOrTrivial);
    }
    if contains_secret_pattern(&trimmed) {
        return SingleOutcome::Drop(DropReason::ContainsSecret);
    }

    let lower = trimmed.to_ascii_lowercase();

    // Retractions must be filtered BEFORE directive cues (`"never "` inside `"never mind"`).
    if is_retraction_text(&lower) {
        return SingleOutcome::Drop(DropReason::Retraction);
    }

    // Stream-specific pre-filters for routine operational noise.
    match &input.kind {
        LearnerInputKind::IntegrationEvent {
            action,
            review_state,
            conclusion,
            ..
        } => {
            if is_routine_integration_noise(
                action,
                review_state.as_deref(),
                conclusion.as_deref(),
                &lower,
            ) {
                return SingleOutcome::Drop(DropReason::RoutineIntegrationNoise);
            }
        }
        LearnerInputKind::HandoffOutcome { outcome, .. } => {
            if matches!(
                outcome,
                HandoffStatus::Handoff | HandoffStatus::Reported | HandoffStatus::JobResult
            ) && !has_directive_cue(&lower)
                && !has_preference_cue(&lower)
                && !has_correction_cue(&lower)
                && !has_pitfall_or_finding_cue(&lower)
            {
                return SingleOutcome::Drop(DropReason::RoutineHandoffNoise);
            }
        }
        LearnerInputKind::TranscriptSummary { stop_reason, .. } => {
            let is_failure_turn =
                matches!(stop_reason.as_str(), "error" | "max_tokens" | "refusal");
            if !is_failure_turn && !has_directive_cue(&lower) && !has_pitfall_or_finding_cue(&lower)
            {
                return SingleOutcome::Drop(DropReason::RoutineTranscriptNoise);
            }
        }
        LearnerInputKind::ChannelMessage { .. } => {}
    }

    if is_acknowledgment(&lower) {
        return SingleOutcome::Drop(DropReason::Acknowledgment);
    }

    let has_directive = has_directive_cue(&lower);
    let has_preference = has_preference_cue(&lower);
    let has_correction = has_correction_cue(&lower) || is_changes_requested(&input.kind);
    let has_pitfall = has_pitfall_or_finding_cue(&lower) || is_failure_outcome(&input.kind);
    let has_fact = has_system_fact_cue(&lower);

    if is_status_update(&lower)
        && !has_directive
        && !has_preference
        && !has_correction
        && !has_pitfall
    {
        return SingleOutcome::Drop(DropReason::StatusUpdate);
    }

    let char_count = trimmed.chars().filter(|c| !c.is_whitespace()).count();
    if char_count < cfg.min_text_chars && !has_directive && !has_correction {
        return SingleOutcome::Drop(DropReason::EmptyOrTrivial);
    }

    // Score durable signal strength (0..=100).
    let mut score: u32 = 0;
    if has_directive {
        score += 65;
    }
    if has_preference {
        score += 60;
    }
    if has_correction {
        score += 55;
    }
    if has_pitfall {
        score += 50;
    }
    if has_fact {
        score += 40;
    }
    if char_count >= 60 && (has_directive || has_preference || has_pitfall || has_fact) {
        score += 10;
    }
    if is_changes_requested(&input.kind) {
        score += 20;
    }
    score = score.min(100);

    // Determine explicitness tier.
    let explicitness = if has_directive {
        Explicitness::Instructed
    } else if has_preference || has_fact {
        Explicitness::Stated
    } else if has_pitfall || has_correction {
        Explicitness::Observed
    } else {
        Explicitness::Inferred
    };

    // High-signal direct admission vs tentative corroboration queue.
    if score < 35 {
        return SingleOutcome::Drop(DropReason::InsufficientSignal);
    }

    let Some(signal) =
        build_distilled_signal(input, &trimmed, &lower, explicitness, has_correction, score)
    else {
        return SingleOutcome::Drop(DropReason::InsufficientSignal);
    };

    if score >= cfg.min_signal_score && explicitness != Explicitness::Inferred {
        SingleOutcome::Keep(signal)
    } else {
        SingleOutcome::Tentative(signal)
    }
}

fn build_distilled_signal(
    input: &LearnerInput,
    trimmed: &str,
    lower: &str,
    explicitness: Explicitness,
    is_correction: bool,
    score: u32,
) -> Option<DistilledSignal> {
    let applies_to = derive_applies_to(input, lower);
    // Only fall back to `input.source.author` for person-targeted slugs when the
    // input is a direct human channel message. Never attribute bot/webhook
    // (`IntegrationEvent`), agent (`is_from_agent`), handoff, or transcript text
    // to a bot/agent pubkey unless an explicit verified `target_pubkey` is given.
    let person_target_pk = match &input.kind {
        LearnerInputKind::ChannelMessage {
            is_from_agent: false,
            ..
        } => Some(
            input
                .target_pubkey
                .as_deref()
                .filter(|pk| is_lower_hex_64(pk))
                .unwrap_or(&input.source.author),
        ),
        _ => input
            .target_pubkey
            .as_deref()
            .filter(|pk| is_lower_hex_64(pk)),
    };

    let (slug, title) = classify_slug_and_title(input, lower, person_target_pk)?;
    let slug_str = slug.to_string();
    // Double-check against NIP-SM slug parser.
    SharedMemorySlug::parse(&slug_str).ok()?;

    let clean_text = truncate_utf8(trimmed, ENTRY_TEXT_MAX_BYTES).to_string();
    if clean_text.trim().is_empty() {
        return None;
    }

    let entry_id = derive_entry_id(&clean_text, applies_to.as_deref());
    let title = truncate_utf8(&title, TITLE_MAX_BYTES).to_string();

    Some(DistilledSignal {
        slug: slug_str,
        title,
        entry_id,
        text: clean_text,
        explicitness,
        source: input.source.clone(),
        extra_sources: Vec::new(),
        applies_to,
        is_correction,
        created_at: input.created_at,
        score,
    })
}

fn classify_slug_and_title(
    input: &LearnerInput,
    lower: &str,
    person_target_pk: Option<&str>,
) -> Option<(SharedMemorySlug, String)> {
    let is_person_profile = has_profile_cue(lower);
    let is_person_skill = !is_person_profile && has_person_skill_cue(lower);

    if let Some(target_pk) = person_target_pk.filter(|pk| is_lower_hex_64(pk)) {
        if is_person_profile {
            let short_pk = &target_pk[..8];
            return Some((
                SharedMemorySlug::Profile {
                    pubkey: target_pk.to_string(),
                },
                format!("Participant profile ({short_pk})"),
            ));
        }

        if is_person_skill {
            let topic = derive_topic_slug(input, lower);
            let title = format!("Personal workflow: {}", topic.replace('-', " "));
            return Some((
                SharedMemorySlug::PersonSkill {
                    pubkey: target_pk.to_string(),
                    slug: topic,
                },
                title,
            ));
        }
    }

    let topic = derive_topic_slug(input, lower);
    let title = format!("Shared skill: {}", topic.replace('-', " "));
    Some((SharedMemorySlug::Skill { slug: topic }, title))
}

fn derive_topic_slug(input: &LearnerInput, lower: &str) -> String {
    // Prefer repository or known operational domain buckets so related facts
    // naturally land in the same skill slug for repeat-correction matching.
    const DOMAIN_BUCKETS: &[(&str, &[&str])] = &[
        (
            "deploy-staging",
            &[
                "staging",
                "deploy",
                "rollout",
                "canary",
                "helm",
                "argo",
                "migration",
            ],
        ),
        (
            "code-review",
            &[
                "review",
                "pr ",
                "pull request",
                "diff",
                "squash",
                "rebase",
                "commit",
                "changes_requested",
            ],
        ),
        (
            "testing-ci",
            &[
                "cargo test",
                "nextest",
                "clippy",
                "cargo fmt",
                "ci ",
                "flake",
                "pytest",
                "unittest",
                "test suite",
            ],
        ),
        (
            "security-auth",
            &[
                "secret",
                "token",
                "auth",
                "permission",
                "acl",
                "private key",
                "nip-42",
                "nip-98",
                "nip-44",
            ],
        ),
        (
            "database-schema",
            &[
                "postgres",
                "migration",
                "schema",
                "pgschema",
                "sql",
                "index",
                "partition",
                "sqlite",
            ],
        ),
        (
            "infra-ops",
            &[
                "nixos",
                "flake.nix",
                "ci-gate",
                "build-job",
                "terraform",
                "systemd",
            ],
        ),
        (
            "incident-response",
            &[
                "incident",
                "outage",
                "rollback",
                "postmortem",
                "alert",
                "sev1",
                "p1",
            ],
        ),
        (
            "agent-handoffs",
            &[
                "handoff",
                "subagent",
                "workflow",
                "transcript",
                "engram",
                "shared memory",
            ],
        ),
    ];

    for &(bucket, keywords) in DOMAIN_BUCKETS {
        if keywords.iter().any(|kw| lower.contains(kw)) {
            return bucket.to_string();
        }
    }

    if let LearnerInputKind::IntegrationEvent {
        repo: Some(repo), ..
    } = &input.kind
    {
        if let Some(seg) = sanitize_slug_segment(repo, 48) {
            return seg;
        }
    }
    if let LearnerInputKind::TranscriptSummary { repos, .. } = &input.kind {
        if let Some(first) = repos.first() {
            if let Some(seg) = sanitize_slug_segment(first, 48) {
                return seg;
            }
        }
    }

    let tokens: Vec<String> = significant_tokens(lower).into_iter().take(2).collect();
    if !tokens.is_empty() {
        let joined = tokens.join("-");
        if let Some(seg) = sanitize_slug_segment(&joined, 48) {
            return seg;
        }
    }

    "general-ops".to_string()
}

fn derive_applies_to(input: &LearnerInput, lower: &str) -> Option<String> {
    if let LearnerInputKind::IntegrationEvent {
        repo: Some(repo), ..
    } = &input.kind
    {
        let trimmed = repo.trim();
        if !trimmed.is_empty() && trimmed.len() <= APPLIES_TO_MAX_BYTES {
            return Some(trimmed.to_string());
        }
    }
    if let LearnerInputKind::TranscriptSummary { repos, .. } = &input.kind {
        if let Some(first) = repos.first() {
            let trimmed = first.trim();
            if !trimmed.is_empty() && trimmed.len() <= APPLIES_TO_MAX_BYTES {
                return Some(trimmed.to_string());
            }
        }
    }
    // Extract explicit `applies_to:<scope>` or `team-<name>` context marker when present.
    for word in lower.split_whitespace() {
        let clean = word
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != ':');
        if let Some(ctx) = clean.strip_prefix("applies_to:") {
            if !ctx.is_empty() && ctx.len() <= APPLIES_TO_MAX_BYTES {
                return Some(ctx.to_string());
            }
        }
        if clean.starts_with("team-") && clean.len() > 5 && clean.len() <= APPLIES_TO_MAX_BYTES {
            return Some(clean.to_string());
        }
    }
    None
}

fn derive_entry_id(text: &str, applies_to: Option<&str>) -> String {
    let tokens: Vec<String> = significant_tokens(text).into_iter().take(4).collect();
    let prefix = if tokens.is_empty() {
        "entry".to_string()
    } else {
        sanitize_slug_segment(&tokens.join("-"), 48).unwrap_or_else(|| "entry".to_string())
    };
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.update([0u8]);
    if let Some(ctx) = applies_to.map(str::trim).filter(|s| !s.is_empty()) {
        hasher.update(ctx.as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    let id = format!("{prefix}-{}", &digest[..8]);
    truncate_utf8(&id, ENTRY_ID_MAX_BYTES).to_string()
}

fn normalize_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_acknowledgment(lower: &str) -> bool {
    let stripped = lower.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '!' | '.' | ',' | '?' | ':' | ';')
    });
    const EXACT_ACKS: &[&str] = &[
        "ok",
        "okay",
        "k",
        "kk",
        "yes",
        "yep",
        "yup",
        "yeah",
        "no",
        "nope",
        "thanks",
        "thank you",
        "thx",
        "ty",
        "tysm",
        "np",
        "no problem",
        "lgtm",
        "looks good",
        "looks good to me",
        "sounds good",
        "sgtm",
        "sg",
        "done",
        "on it",
        "got it",
        "ack",
        "acknowledged",
        "noted",
        "cool",
        "nice",
        "great",
        "awesome",
        "sweet",
        "gm",
        "gn",
        "good morning",
        "good night",
        "brb",
        "afk",
        "back",
        "+1",
        "merged",
        "pushed",
        "rebased",
        "shipped",
        "approved",
        "wip",
        "will do",
        "sure",
        "roger",
        "copy that",
    ];
    if EXACT_ACKS.contains(&stripped) {
        return true;
    }
    // Short pleasantry like "thanks @alice!" or "lgtm, merging now" without durable rules.
    if stripped.len() <= 40
        && [
            "thanks ",
            "thank you ",
            "lgtm",
            "sounds good",
            "looks good",
            "got it",
            "on it",
        ]
        .iter()
        .any(|p| stripped.starts_with(p))
        && !has_directive_cue(stripped)
        && !has_correction_cue(stripped)
        && !has_preference_cue(stripped)
    {
        return true;
    }
    false
}

fn is_status_update(lower: &str) -> bool {
    const STATUS_PREFIXES: &[&str] = &[
        "running ",
        "building ",
        "deploying ",
        "starting ",
        "taking a look",
        "looking into",
        "working on",
        "almost done",
        "will check",
        "checking ",
        "re-running",
        "rerunning",
        "pushed ",
        "opened pr",
        "opened a pr",
        "merged pr",
        "merged #",
        "ci is green",
        "ci passed",
        "tests pass",
        "tests are green",
        "all green",
        "status:",
        "update:",
        "pinging ",
        "waiting on ",
        "waiting for ",
        "stepping away",
        "back from ",
        "heading to ",
        "in progress",
    ];
    STATUS_PREFIXES.iter().any(|p| lower.starts_with(p))
        || (lower.len() <= 90
            && (lower.contains("ci is green")
                || lower.contains("all checks passed")
                || lower.contains("just pushed")
                || lower.contains("just merged")
                || lower.contains("taking a look now")
                || lower.contains("starting on this")))
}

fn is_routine_integration_noise(
    action: &str,
    review_state: Option<&str>,
    conclusion: Option<&str>,
    lower: &str,
) -> bool {
    // Green / in-progress check runs are routine status chatter.
    if action.starts_with("check_run.")
        && matches!(conclusion, Some("success" | "neutral" | "skipped") | None)
        && !action.ends_with(".failed")
    {
        return true;
    }
    // Routine PR lifecycle pings unless body carries explicit guidance/correction.
    if matches!(
        action,
        "pull_request.opened"
            | "pull_request.synchronize"
            | "pull_request.reopened"
            | "pull_request.closed"
            | "pull_request.labeled"
            | "pull_request.ready_for_review"
    ) && !has_directive_cue(lower)
        && !has_pitfall_or_finding_cue(lower)
    {
        return true;
    }
    // Bare PR approval with no actionable guidance is chatter.
    if action.starts_with("pull_request_review.")
        && review_state == Some("approved")
        && !has_directive_cue(lower)
        && !has_preference_cue(lower)
        && !has_correction_cue(lower)
    {
        return true;
    }
    false
}

fn is_changes_requested(kind: &LearnerInputKind) -> bool {
    matches!(
        kind,
        LearnerInputKind::IntegrationEvent {
            review_state: Some(state),
            ..
        } if state.eq_ignore_ascii_case("changes_requested")
    )
}

fn is_failure_outcome(kind: &LearnerInputKind) -> bool {
    match kind {
        LearnerInputKind::HandoffOutcome {
            outcome: HandoffStatus::Failed | HandoffStatus::JobError,
            ..
        } => true,
        LearnerInputKind::IntegrationEvent {
            conclusion: Some(c),
            ..
        } => matches!(c.as_str(), "failure" | "timed_out" | "action_required"),
        LearnerInputKind::TranscriptSummary { stop_reason, .. } => {
            matches!(stop_reason.as_str(), "error" | "max_tokens" | "refusal")
        }
        _ => false,
    }
}

fn has_directive_cue(lower: &str) -> bool {
    const DIRECTIVES: &[&str] = &[
        "always ",
        "never ",
        "must ",
        "must not ",
        "do not ",
        "don't ",
        "dont ",
        "rule:",
        "policy:",
        "standing rule",
        "from now on",
        "make sure to ",
        "make sure you ",
        "remember to ",
        "stop doing ",
        "stop using ",
        "required:",
        "mandatory",
        "forbidden",
    ];
    DIRECTIVES.iter().any(|c| lower.contains(c))
}

fn has_preference_cue(lower: &str) -> bool {
    const PREFS: &[&str] = &[
        "i prefer ",
        "we prefer ",
        "prefer ",
        "please keep ",
        "please use ",
        "please avoid ",
        "my preference",
        "my timezone",
        "my working hours",
        "ask me before ",
        "don't ping me",
        "i want prs ",
        "i want pull requests ",
    ];
    PREFS.iter().any(|c| lower.contains(c))
}

fn has_correction_cue(lower: &str) -> bool {
    const CORRECTIONS: &[&str] = &[
        "instead of ",
        "use ", // only paired below
        "not that",
        "actually,",
        "actually ",
        "wrong ",
        "incorrect",
        "again,",
        "again —",
        "we already ",
        "still failing",
        "still missing",
        "forgot to ",
        "missed ",
        "should be ",
        "should use ",
        "please fix ",
        "changes_requested",
        "blocking:",
    ];
    CORRECTIONS
        .iter()
        .filter(|&&c| c != "use ")
        .any(|c| lower.contains(c))
        || (lower.contains("instead") && lower.contains("use "))
}

fn has_pitfall_or_finding_cue(lower: &str) -> bool {
    const PITFALLS: &[&str] = &[
        "root cause",
        "pitfall",
        "gotcha",
        "regression",
        "failed because",
        "breaks when",
        "broke ",
        "blocking finding",
        "blocking:",
        "postmortem",
        "workaround",
        "avoid ",
        "caveat",
        "do not use ",
        "lesson learned",
    ];
    PITFALLS.iter().any(|c| lower.contains(c))
}

fn has_system_fact_cue(lower: &str) -> bool {
    const FACTS: &[&str] = &[
        "we use ",
        "our ",
        "we decided ",
        "convention:",
        "architecture:",
        "runs on ",
        "deployed to ",
        "hosted on ",
        "lives in ",
        "owned by ",
        "note that ",
        "cluster is ",
    ];
    FACTS.iter().any(|c| lower.contains(c))
}

fn has_profile_cue(lower: &str) -> bool {
    const PROFILE_CUES: &[&str] = &[
        "my timezone",
        "my working hours",
        "my role",
        "call me ",
        "i prefer concise",
        "i prefer short",
        "i prefer async",
        "ask me before",
        "don't ping me",
        "my preference is",
    ];
    PROFILE_CUES.iter().any(|c| lower.contains(c))
}

fn has_person_skill_cue(lower: &str) -> bool {
    const PERSON_SKILL_CUES: &[&str] = &[
        "when reviewing my ",
        "for my prs",
        "for my pull requests",
        "i prefer prs",
        "i prefer pull requests",
        "i want prs",
        "when working with me",
        "for my reviews",
    ];
    PERSON_SKILL_CUES.iter().any(|c| lower.contains(c))
}
