//! Repeat-correction detection (in-place rewrite & relocation) and nightly
//! cross-agent consolidation (merge duplicate skills, split overgrown skills,
//! retire stale entries).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use nostr::Event;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::shared_memory::{
    monotonic_created_at, parse_and_validate_event, record_repeat_correction, select_head,
    Explicitness, MemoryEntry, MemoryScope, ParsedSharedMemory, SharedMemoryBody, SharedMemorySlug,
    SourceRef, ENTRY_ID_MAX_BYTES, MAX_ENTRIES, MAX_SOURCES_PER_ENTRY, SHARED_MEMORY_MAX_BYTES,
    TITLE_MAX_BYTES,
};

use super::distill::{contains_secret_pattern, DistilledSignal};
use super::reconcile::{edit_invalidates_entry, PlannedWrite, VerifiedSourceInfo};
use super::{
    fits_slug_budget, jaccard_similarity, overlap_coefficient, sanitize_slug_segment,
    significant_tokens, source_allowed_for_scope, truncate_utf8, ChannelMetadata,
};

/// Tuning parameters for repeat-correction detection.
#[derive(Debug, Clone, PartialEq)]
pub struct RepeatCorrectionConfig {
    /// Combined lexical similarity threshold required to match an existing entry.
    pub similarity_threshold: f64,
    /// Minimum shared significant domain tokens required for a lexical match.
    pub min_shared_tokens: usize,
}

impl Default for RepeatCorrectionConfig {
    fn default() -> Self {
        Self {
            similarity_threshold: 0.42,
            min_shared_tokens: 2,
        }
    }
}

/// A matched existing entry that should be rewritten in place or relocated
/// rather than appended as a duplicate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepeatCorrectionMatch {
    /// Slug currently holding the existing entry.
    pub source_slug: String,
    /// Entry ID inside `source_slug`.
    pub entry_id: String,
    /// Destination slug (equal to `source_slug` for in-place rewrite, or a more
    /// specific canonical slug when relocating).
    pub target_slug: String,
    /// Similarity score in `[0.0, 1.0]`.
    pub similarity: f64,
}

/// Result of applying one [`DistilledSignal`] to a scope's working memory documents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SignalApplication {
    /// Existing entry rewritten in place with incremented `repeat_count`.
    RewrittenInPlace {
        /// Slug modified.
        slug: String,
        /// Existing entry ID updated in place.
        entry_id: String,
        /// Updated `repeat_count`.
        repeat_count: u32,
    },
    /// Existing entry relocated to a more specific slug with incremented `repeat_count`.
    Relocated {
        /// Original slug from which the entry moved.
        from_slug: String,
        /// Destination slug now holding the rewritten entry.
        to_slug: String,
        /// Entry ID preserved across relocation.
        entry_id: String,
        /// Updated `repeat_count`.
        repeat_count: u32,
        /// Whether `from_slug` became empty and was tombstoned.
        tombstoned_source: bool,
    },
    /// New entry created or non-repeat entry upserted.
    CreatedOrUpserted {
        /// Slug written.
        slug: String,
        /// Entry ID written.
        entry_id: String,
    },
    /// Existing entry had higher explicitness and was not overwritten, or write
    /// was skipped because of capacity/size bounds.
    SupersededNoOp {
        /// Slug preserved untouched.
        slug: String,
        /// Existing entry ID that won precedence (or skipped candidate ID).
        entry_id: String,
    },
}

fn normalize_applies_to(applies_to: Option<&str>) -> Option<&str> {
    applies_to.map(str::trim).filter(|s| !s.is_empty())
}

/// Returns `true` iff `signal` has sufficient explicitness authority to rewrite
/// an existing entry with explicitness `existing`.
///
/// Strictly enforces NIP-SM §Conflict Resolution: an incoming signal may only
/// rewrite an existing entry when `signal.explicitness >= existing`. Neither
/// `Stated`, `Observed`, nor `Inferred` — even with `is_correction == true` —
/// can overwrite or downgrade a higher-explicitness rule such as `Instructed`.
fn can_rewrite_entry(existing: Explicitness, signal: &DistilledSignal) -> bool {
    signal.explicitness >= existing
}

/// Detect whether `signal` corrects or reinforces an existing entry in `docs`.
///
/// Respects:
/// - Namespace compatibility (`skill/*`, `person-skill/<pk>/*`, `profile/<pk>`).
/// - Scoped coexistence (`applies_to`): distinct `applies_to` scopes never match
///   or overwrite one another.
/// - Explicitness precedence: lower-explicitness signals never rewrite or
///   downgrade higher-explicitness entries, even when `is_correction == true`.
pub fn detect_repeat_correction(
    signal: &DistilledSignal,
    docs: &BTreeMap<String, SharedMemoryBody>,
    cfg: &RepeatCorrectionConfig,
) -> Option<RepeatCorrectionMatch> {
    find_matching_entry(signal, docs, cfg, true)
}

fn find_matching_entry(
    signal: &DistilledSignal,
    docs: &BTreeMap<String, SharedMemoryBody>,
    cfg: &RepeatCorrectionConfig,
    require_rewrite_authority: bool,
) -> Option<RepeatCorrectionMatch> {
    let signal_slug = SharedMemorySlug::parse(&signal.slug).ok()?;
    let signal_tokens = significant_tokens(&signal.text);
    let signal_applies = normalize_applies_to(signal.applies_to.as_deref());

    let mut best: Option<(RepeatCorrectionMatch, bool, u32)> = None;

    for (doc_slug, body) in docs {
        if body.is_tombstone() {
            continue;
        }
        let Ok(parsed_doc_slug) = SharedMemorySlug::parse(doc_slug) else {
            continue;
        };
        if !namespaces_compatible(&parsed_doc_slug, &signal_slug, signal.is_correction) {
            continue;
        }

        let same_slug = doc_slug == &signal.slug;
        for entry in &body.entries {
            // Respect scoped coexistence: distinct `applies_to` values coexist.
            if normalize_applies_to(entry.applies_to.as_deref()) != signal_applies {
                continue;
            }
            let allowed = can_rewrite_entry(entry.explicitness, signal);
            if require_rewrite_authority && !allowed {
                continue;
            }
            if !require_rewrite_authority && allowed {
                continue;
            }

            let sim = if entry.id == signal.entry_id && same_slug {
                1.0
            } else {
                let entry_tokens = significant_tokens(&entry.text);
                let shared = signal_tokens.intersection(&entry_tokens).count();
                if shared < cfg.min_shared_tokens {
                    continue;
                }
                let jacc = jaccard_similarity(&signal_tokens, &entry_tokens);
                let ov = overlap_coefficient(&signal_tokens, &entry_tokens);
                // Blend Jaccard (precision) and overlap (recall for concise corrections).
                0.5 * jacc + 0.5 * ov
            };

            if sim < cfg.similarity_threshold {
                continue;
            }

            // Decide whether to rewrite in place or relocate to a more specific slug.
            let target_slug = if should_relocate(doc_slug, &signal.slug, signal.is_correction) {
                signal.slug.clone()
            } else {
                doc_slug.clone()
            };

            let candidate = RepeatCorrectionMatch {
                source_slug: doc_slug.clone(),
                entry_id: entry.id.clone(),
                target_slug,
                similarity: sim,
            };

            let replace = match &best {
                None => true,
                Some((prev, prev_same, prev_repeat)) => {
                    sim > prev.similarity + 1e-9
                        || ((sim - prev.similarity).abs() <= 1e-9
                            && (same_slug && !prev_same
                                || (same_slug == *prev_same
                                    && (entry.repeat_count > *prev_repeat
                                        || (entry.repeat_count == *prev_repeat
                                            && (
                                                candidate.source_slug.as_str(),
                                                candidate.entry_id.as_str(),
                                            ) < (
                                                prev.source_slug.as_str(),
                                                prev.entry_id.as_str(),
                                            ))))))
                }
            };
            if replace {
                best = Some((candidate, same_slug, entry.repeat_count));
            }
        }
    }

    best.map(|(m, _, _)| m)
}

fn namespaces_compatible(
    existing: &SharedMemorySlug,
    incoming: &SharedMemorySlug,
    is_correction: bool,
) -> bool {
    match (existing, incoming) {
        (SharedMemorySlug::Skill { .. }, SharedMemorySlug::Skill { .. }) => true,
        (
            SharedMemorySlug::PersonSkill { pubkey: a, .. },
            SharedMemorySlug::PersonSkill { pubkey: b, .. },
        ) => a == b,
        (SharedMemorySlug::Profile { pubkey: a }, SharedMemorySlug::Profile { pubkey: b }) => {
            a == b
        }
        // Allow a human correction to relocate a generic skill entry into their person-skill.
        (SharedMemorySlug::Skill { .. }, SharedMemorySlug::PersonSkill { .. }) if is_correction => {
            true
        }
        _ => false,
    }
}

fn should_relocate(source_slug: &str, signal_slug: &str, is_correction: bool) -> bool {
    if source_slug == signal_slug || !is_correction {
        return false;
    }
    // Relocate out of generic catch-all skills into a domain-specific or person-specific slug,
    // or from a parent skill into a nested sub-skill.
    source_slug == "skill/general-ops"
        || signal_slug.starts_with(&format!("{source_slug}/"))
        || (source_slug.starts_with("skill/") && signal_slug.starts_with("person-skill/"))
}

fn make_room_for_source(sources: &mut Vec<SourceRef>, incoming_id: &str) {
    if sources.len() >= MAX_SOURCES_PER_ENTRY && !sources.iter().any(|s| s.event_id == incoming_id)
    {
        // Preserve index 0 as the original provenance anchor and evict oldest follow-up citation.
        if sources.len() > 1 {
            sources.remove(1);
        } else {
            sources.remove(0);
        }
    }
}

fn allocate_unique_entry_id(
    entries: &[MemoryEntry],
    base_id: &str,
    applies_to: Option<&str>,
) -> String {
    if !entries.iter().any(|e| e.id == base_id) {
        return base_id.to_string();
    }
    if let Some(ctx_seg) =
        normalize_applies_to(applies_to).and_then(|s| sanitize_slug_segment(s, 24))
    {
        let prefix_max = ENTRY_ID_MAX_BYTES.saturating_sub(ctx_seg.len() + 1);
        let cand = format!("{}-{ctx_seg}", truncate_utf8(base_id, prefix_max));
        if !entries.iter().any(|e| e.id == cand) {
            return cand;
        }
    }
    for n in 2..=1000usize {
        let suffix = format!("-v{n}");
        let prefix_max = ENTRY_ID_MAX_BYTES.saturating_sub(suffix.len());
        let cand = format!("{}{suffix}", truncate_utf8(base_id, prefix_max));
        if !entries.iter().any(|e| e.id == cand) {
            return cand;
        }
    }
    base_id.to_string()
}

fn rewrite_entry_in_place(
    docs: &mut BTreeMap<String, SharedMemoryBody>,
    slug: &str,
    entry_id: &str,
    signal: &DistilledSignal,
    ts: u64,
) -> Option<SignalApplication> {
    let body = docs.get(slug)?;
    let mut candidate_body = body.clone();
    let existing = candidate_body
        .entries
        .iter_mut()
        .find(|e| e.id == entry_id)?;
    if !can_rewrite_entry(existing.explicitness, signal) {
        return Some(SignalApplication::SupersededNoOp {
            slug: slug.to_string(),
            entry_id: entry_id.to_string(),
        });
    }
    make_room_for_source(&mut existing.sources, &signal.source.event_id);

    record_repeat_correction(
        &mut candidate_body,
        entry_id,
        signal.text.clone(),
        signal.source.clone(),
        ts,
    )
    .ok()?;

    let updated = candidate_body
        .entries
        .iter_mut()
        .find(|e| e.id == entry_id)?;
    updated.explicitness = signal.explicitness;
    append_unique_sources(&mut updated.sources, &signal.extra_sources);
    let repeat_count = updated.repeat_count;

    if candidate_body.to_json_string().is_err() {
        return None;
    }
    docs.insert(slug.to_string(), candidate_body);
    Some(SignalApplication::RewrittenInPlace {
        slug: slug.to_string(),
        entry_id: entry_id.to_string(),
        repeat_count,
    })
}

/// Apply `signal` to `docs` using repeat-correction detection:
///
/// - If an existing entry matches with rewrite authority, rewrite it **in place**
///   (or relocate it cleanly to a more specific slug after validating target
///   capacity, coexistence, precedence, and serialized size) and increment
///   `repeat_count` instead of appending a duplicate entry.
/// - If an existing entry matches with higher explicitness that blocks rewrite,
///   preserve it untouched and return [`SignalApplication::SupersededNoOp`].
/// - Otherwise create or upsert the entry under `signal.slug`, respecting
///   explicitness precedence and `applies_to` coexistence.
pub fn apply_signal_with_repeat_detection(
    docs: &mut BTreeMap<String, SharedMemoryBody>,
    signal: &DistilledSignal,
    scope: MemoryScope,
    cfg: &RepeatCorrectionConfig,
    now: u64,
) -> SignalApplication {
    let ts = now.max(signal.created_at);

    if let Some(matched) = detect_repeat_correction(signal, docs, cfg) {
        if matched.source_slug == matched.target_slug {
            if let Some(app) =
                rewrite_entry_in_place(docs, &matched.source_slug, &matched.entry_id, signal, ts)
            {
                return app;
            }
        } else {
            // Relocate existing entry from `source_slug` to `target_slug`, validating
            // target capacity, `applies_to` coexistence, explicitness precedence, and
            // exact serialized JSON size BEFORE mutating or tombstoning `source_slug`.
            if let Some(app) = try_relocate_entry(docs, &matched, signal, scope, ts) {
                return app;
            }
            // Fallback: keep the correction safely rewritten in place on `source_slug`
            // without losing the entry or tombstoning `source_slug`.
            if let Some(app) =
                rewrite_entry_in_place(docs, &matched.source_slug, &matched.entry_id, signal, ts)
            {
                return app;
            }
        }
        // Rewrite was skipped (e.g., 64 KiB body cap); never fall through to append a duplicate.
        return SignalApplication::SupersededNoOp {
            slug: matched.source_slug,
            entry_id: matched.entry_id,
        };
    } else if let Some(blocked) = find_matching_entry(signal, docs, cfg, false) {
        // A stronger-explicitness entry already covers this claim in the same `applies_to`
        // scope: do not overwrite it and do not append a conflicting duplicate.
        return SignalApplication::SupersededNoOp {
            slug: blocked.source_slug,
            entry_id: blocked.entry_id,
        };
    }

    // No repeat match: insert or upsert under `signal.slug`, matching BOTH `id` AND `applies_to`
    // so identical text under distinct `applies_to` scopes coexists instead of overwriting.
    let mut sources = vec![signal.source.clone()];
    append_unique_sources(&mut sources, &signal.extra_sources);
    let mut candidate = MemoryEntry {
        id: signal.entry_id.clone(),
        text: signal.text.clone(),
        explicitness: signal.explicitness,
        sources,
        applies_to: signal.applies_to.clone(),
        repeat_count: 1,
        updated_at: ts,
    };

    let mut body = docs
        .get(&signal.slug)
        .filter(|b| !b.is_tombstone())
        .cloned()
        .unwrap_or_else(|| {
            SharedMemoryBody::new(signal.slug.clone(), signal.title.clone(), scope, Vec::new())
        });

    let cand_applies = normalize_applies_to(candidate.applies_to.as_deref());
    let final_id = if let Some(existing) = body.entries.iter_mut().find(|e| {
        e.id == candidate.id && normalize_applies_to(e.applies_to.as_deref()) == cand_applies
    }) {
        if existing.supersedes(&candidate) || !can_rewrite_entry(existing.explicitness, signal) {
            return SignalApplication::SupersededNoOp {
                slug: signal.slug.clone(),
                entry_id: existing.id.clone(),
            };
        }
        let prev_sources = existing.sources.clone();
        let prev_repeat = existing.repeat_count;
        let preserved_id = existing.id.clone();
        *existing = candidate;
        existing.id = preserved_id.clone();
        existing.repeat_count = prev_repeat.max(1);
        append_unique_sources(&mut existing.sources, &prev_sources);
        preserved_id
    } else if body.entries.len() < MAX_ENTRIES {
        candidate.id = allocate_unique_entry_id(
            &body.entries,
            &candidate.id,
            candidate.applies_to.as_deref(),
        );
        let assigned_id = candidate.id.clone();
        body.entries.push(candidate);
        assigned_id
    } else {
        return SignalApplication::SupersededNoOp {
            slug: signal.slug.clone(),
            entry_id: signal.entry_id.clone(),
        };
    };

    if body.to_json_string().is_ok() {
        docs.insert(signal.slug.clone(), body);
        SignalApplication::CreatedOrUpserted {
            slug: signal.slug.clone(),
            entry_id: final_id,
        }
    } else {
        SignalApplication::SupersededNoOp {
            slug: signal.slug.clone(),
            entry_id: final_id,
        }
    }
}

fn try_relocate_entry(
    docs: &mut BTreeMap<String, SharedMemoryBody>,
    matched: &RepeatCorrectionMatch,
    signal: &DistilledSignal,
    scope: MemoryScope,
    ts: u64,
) -> Option<SignalApplication> {
    let source_entry = docs
        .get(&matched.source_slug)?
        .entries
        .iter()
        .find(|e| e.id == matched.entry_id)?
        .clone();

    if !can_rewrite_entry(source_entry.explicitness, signal) {
        return Some(SignalApplication::SupersededNoOp {
            slug: matched.source_slug.clone(),
            entry_id: matched.entry_id.clone(),
        });
    }

    let mut relocated = source_entry;
    relocated.text = signal.text.clone();
    relocated.repeat_count = relocated.repeat_count.saturating_add(1);
    relocated.updated_at = ts;
    relocated.explicitness = signal.explicitness;
    make_room_for_source(&mut relocated.sources, &signal.source.event_id);
    append_unique_sources(&mut relocated.sources, std::slice::from_ref(&signal.source));
    append_unique_sources(&mut relocated.sources, &signal.extra_sources);

    let mut target_body = docs
        .get(&matched.target_slug)
        .filter(|b| !b.is_tombstone())
        .cloned()
        .unwrap_or_else(|| {
            SharedMemoryBody::new(
                matched.target_slug.clone(),
                signal.title.clone(),
                scope,
                Vec::new(),
            )
        });

    let reloc_applies = normalize_applies_to(relocated.applies_to.as_deref());
    let (final_entry_id, new_repeat) = if let Some(existing_target) =
        target_body.entries.iter_mut().find(|e| {
            e.id == relocated.id && normalize_applies_to(e.applies_to.as_deref()) == reloc_applies
        }) {
        if !can_rewrite_entry(existing_target.explicitness, signal) {
            return Some(SignalApplication::SupersededNoOp {
                slug: matched.target_slug.clone(),
                entry_id: existing_target.id.clone(),
            });
        }
        existing_target.text = relocated.text;
        existing_target.repeat_count = existing_target.repeat_count.max(relocated.repeat_count);
        existing_target.updated_at = ts;
        existing_target.explicitness = signal.explicitness;
        append_unique_sources(&mut existing_target.sources, &relocated.sources);
        (existing_target.id.clone(), existing_target.repeat_count)
    } else if target_body.entries.len() < MAX_ENTRIES {
        relocated.id = allocate_unique_entry_id(
            &target_body.entries,
            &relocated.id,
            relocated.applies_to.as_deref(),
        );
        let id = relocated.id.clone();
        let rc = relocated.repeat_count;
        target_body.entries.push(relocated);
        (id, rc)
    } else {
        // Target is at capacity: refuse relocation so caller falls back to in-place rewrite.
        return None;
    };

    // Validate exact JSON size & NIP-SM invariants on `target_body` BEFORE touching `source_slug`.
    if target_body.to_json_string().is_err() {
        return None;
    }

    // Target is validated; now safely mutate `source_slug` and commit `target_body`.
    let tombstoned_source = if let Some(src_body) = docs.get_mut(&matched.source_slug) {
        if let Some(idx) = src_body
            .entries
            .iter()
            .position(|e| e.id == matched.entry_id)
        {
            src_body.entries.remove(idx);
        }
        if src_body.entries.is_empty() {
            *src_body = SharedMemoryBody::tombstone(matched.source_slug.clone(), scope);
            true
        } else {
            false
        }
    } else {
        false
    };

    docs.insert(matched.target_slug.clone(), target_body);

    Some(SignalApplication::Relocated {
        from_slug: matched.source_slug.clone(),
        to_slug: matched.target_slug.clone(),
        entry_id: final_entry_id,
        repeat_count: new_repeat,
        tombstoned_source,
    })
}

fn append_unique_sources(dst: &mut Vec<SourceRef>, extra: &[SourceRef]) {
    for src in extra {
        if dst.len() >= MAX_SOURCES_PER_ENTRY {
            break;
        }
        if !dst.iter().any(|s| s.event_id == src.event_id) {
            dst.push(src.clone());
        }
    }
}

/// Configuration for nightly cross-agent consolidation ([`consolidate_scope`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationConfig {
    /// Similarity threshold above which two distinct skill slugs in the same
    /// scope and namespace are merged into one canonical skill.
    pub merge_similarity_threshold: f64,
    /// Similarity threshold above which two entries in the same `applies_to`
    /// scope are deduplicated into one entry during merging.
    pub entry_dedup_similarity_threshold: f64,
    /// Maximum entries in one skill document before splitting into sub-skills.
    pub max_entries_per_skill: usize,
    /// Maximum serialized JSON byte size for one skill document before splitting.
    pub max_bytes_per_skill: usize,
    /// Maximum age (seconds) before an unreinforced `Inferred` entry is retired.
    pub inferred_max_age_secs: u64,
    /// Maximum age (seconds) before an unreinforced `Observed` entry is retired.
    pub observed_max_age_secs: u64,
    /// Maximum age (seconds) before an unreinforced `Stated` entry is retired.
    pub stated_max_age_secs: u64,
    /// Optional maximum age (seconds) for `Instructed` entries (`None` = never auto-retire).
    pub retire_instructed_after_secs: Option<u64>,
    /// Entries with `repeat_count >= high_repeat_protection` receive 2x retention TTL.
    pub high_repeat_protection: u32,
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        Self {
            merge_similarity_threshold: 0.55,
            entry_dedup_similarity_threshold: 0.70,
            max_entries_per_skill: 16,
            max_bytes_per_skill: 16 * 1024,
            inferred_max_age_secs: 14 * 86_400,
            observed_max_age_secs: 30 * 86_400,
            stated_max_age_secs: 90 * 86_400,
            retire_instructed_after_secs: None,
            high_repeat_protection: 3,
        }
    }
}

/// Audit record of duplicate skills merged into a canonical slug.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedSlugRecord {
    /// Surviving canonical slug.
    pub canonical_slug: String,
    /// Duplicate slugs merged into `canonical_slug`.
    pub absorbed_slugs: Vec<String>,
    /// Distinct agent pubkeys whose heads contributed to the merged skill.
    pub contributing_authors: Vec<String>,
}

/// Audit record of an overgrown skill split into focused child skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitSlugRecord {
    /// Original overgrown skill slug.
    pub parent_slug: String,
    /// Newly created focused child skill slugs.
    pub child_slugs: Vec<String>,
}

/// Audit record of a stale entry retired during nightly consolidation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredEntryRecord {
    /// Slug from which the stale entry was retired.
    pub slug: String,
    /// Retired entry ID.
    pub entry_id: String,
    /// Explicitness tier of the retired entry.
    pub explicitness: Explicitness,
    /// Age in seconds at retirement time.
    pub age_secs: u64,
}

/// Complete, safely ordered nightly consolidation plan for one trust scope.
///
/// [`ConsolidationPlan::writes`] is always ordered with live/merged/child
/// documents FIRST and tombstones LAST so partial publish failures never orphan
/// or erase consolidated knowledge.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConsolidationPlan {
    /// Replacement heads to publish under the consolidator's keypair.
    pub writes: Vec<PlannedWrite>,
    /// Duplicate skills merged across agents or near-duplicate slugs.
    pub merged_slugs: Vec<MergedSlugRecord>,
    /// Overgrown skills split into focused child skills.
    pub split_slugs: Vec<SplitSlugRecord>,
    /// Stale entries retired according to TTL policy.
    pub retired_entries: Vec<RetiredEntryRecord>,
    /// Slugs consolidated/merged away whose original heads were authored by
    /// other pubkeys (cannot be tombstoned under another author's NIP-33 key).
    pub skipped_foreign_tombstones: Vec<String>,
    /// Number of valid live input heads processed within this scope.
    pub input_heads: usize,
}

/// Optional source-liveness, edit, and channel-scope validation policy applied
/// during [`consolidate_scope_with_policy`] before merging entries (including
/// foreign agents' entries) into the consolidator's replacement heads.
#[derive(Debug, Clone, Copy)]
pub struct ConsolidationSourcePolicy<'a> {
    /// Source event IDs confirmed deleted (NIP-09) or missing on the relay.
    pub invalidated_ids: &'a HashSet<String>,
    /// Latest author-verified `kind:40003` edits (`event_id -> (created_at, editor_pk, content)`).
    pub latest_edits: &'a HashMap<String, (u64, String, String)>,
    /// Verified `kind:39000` channel metadata map for trust-scope validation.
    pub channels: Option<&'a HashMap<Uuid, ChannelMetadata>>,
    /// Verified relay-side provenance (`author`, actual `h` channel UUID) per live source event.
    pub verified_sources: Option<&'a HashMap<String, VerifiedSourceInfo>>,
}

#[derive(Debug, Clone)]
struct WorkingDoc {
    body: SharedMemoryBody,
    authors: BTreeSet<String>,
    newest_ts: u64,
}

/// Run nightly cross-agent consolidation across all valid `kind:30182` heads
/// within a single [`MemoryScope`] (secret guard always enforced; pass a
/// [`ConsolidationSourcePolicy`] via [`consolidate_scope_with_policy`] when
/// relay source-liveness and channel metadata are available).
pub fn consolidate_scope(
    scope: MemoryScope,
    all_agent_events: &[Event],
    consolidator_pubkey: &str,
    cfg: &ConsolidationConfig,
    now: u64,
) -> ConsolidationPlan {
    consolidate_scope_with_policy(scope, all_agent_events, consolidator_pubkey, cfg, None, now)
}

/// Run nightly cross-agent consolidation across all valid `kind:30182` heads
/// within a single [`MemoryScope`], sanitizing every entry (own and foreign)
/// against secret patterns and optional live source/edit/scope policy BEFORE
/// merging into the consolidator's replacement heads.
///
/// Strictly fail-closed on scope: any event whose signature fails, whose NIP-SM
/// envelope is invalid, or whose `body.scope != scope` is ignored.
pub fn consolidate_scope_with_policy(
    scope: MemoryScope,
    all_agent_events: &[Event],
    consolidator_pubkey: &str,
    cfg: &ConsolidationConfig,
    source_policy: Option<&ConsolidationSourcePolicy<'_>>,
    now: u64,
) -> ConsolidationPlan {
    let mut plan = ConsolidationPlan::default();

    // Step 0: Validate events, enforce strict scope isolation, select NIP-33
    // winning head per `(author, d_tag)` in deterministic BTreeMap order.
    let mut by_author_d: BTreeMap<(String, String), Vec<(Event, ParsedSharedMemory)>> =
        BTreeMap::new();
    for ev in all_agent_events {
        if ev.verify().is_err() {
            continue;
        }
        let Ok(parsed) = parse_and_validate_event(ev) else {
            continue;
        };
        if parsed.body.scope != scope {
            continue;
        }
        by_author_d
            .entry((ev.pubkey.to_hex(), parsed.d_tag()))
            .or_default()
            .push((ev.clone(), parsed));
    }

    let mut consolidator_prior_ts: HashMap<String, u64> = HashMap::new();
    let mut consolidator_live_bodies: HashMap<String, SharedMemoryBody> = HashMap::new();
    let mut live_by_slug: BTreeMap<String, Vec<(Event, ParsedSharedMemory)>> = BTreeMap::new();

    for ((author, _d_tag), members) in by_author_d {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((ev, parsed)) = members.into_iter().find(|(e, _)| e.id == head.id) else {
            continue;
        };
        let slug = parsed.body.slug.clone();
        if author == consolidator_pubkey {
            consolidator_prior_ts.insert(slug.clone(), ev.created_at.as_secs());
            if !parsed.body.is_tombstone() {
                consolidator_live_bodies.insert(slug.clone(), parsed.body.clone());
            }
        }
        if parsed.body.is_tombstone() || parsed.body.entries.is_empty() {
            continue;
        }
        plan.input_heads += 1;
        live_by_slug.entry(slug).or_default().push((ev, parsed));
    }

    // Step 1: Cross-agent reconciliation for every logical slug, stripping secrets
    // and invalidated/revoked sources BEFORE merging any foreign or local entry.
    let mut working: BTreeMap<String, WorkingDoc> = BTreeMap::new();
    let mut to_tombstone: BTreeSet<String> = BTreeSet::new();
    // Maps a tombstoned slug -> replacement live slugs that MUST succeed before
    // emitting the tombstone (crash-safety invariant).
    let mut tombstone_deps: HashMap<String, Vec<String>> = HashMap::new();

    for (slug, heads) in live_by_slug {
        let Some(rep_ev) = select_head(heads.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((_, rep_parsed)) = heads.iter().find(|(e, _)| e.id == rep_ev.id) else {
            continue;
        };
        let mut authors = BTreeSet::new();
        let mut newest_ts = rep_ev.created_at.as_secs();
        let mut combined_entries: Vec<MemoryEntry> = Vec::new();

        for (ev, parsed) in &heads {
            newest_ts = newest_ts.max(ev.created_at.as_secs());
            let mut head_contributed = false;
            for entry in &parsed.body.entries {
                let Some(sanitized) = sanitize_entry_for_consolidation(entry, scope, source_policy)
                else {
                    continue;
                };
                head_contributed = true;
                merge_entry_into_vec(
                    &mut combined_entries,
                    sanitized,
                    cfg.entry_dedup_similarity_threshold,
                );
            }
            if head_contributed {
                authors.insert(ev.pubkey.to_hex());
            }
        }

        if combined_entries.is_empty() {
            to_tombstone.insert(slug);
            continue;
        }

        sort_entries_canonical(&mut combined_entries);

        if authors.len() > 1 {
            plan.merged_slugs.push(MergedSlugRecord {
                canonical_slug: slug.clone(),
                absorbed_slugs: Vec::new(),
                contributing_authors: authors.iter().cloned().collect(),
            });
        }

        let safe_title = if contains_secret_pattern(&rep_parsed.body.title) {
            truncate_utf8(&format!("Shared memory: {slug}"), TITLE_MAX_BYTES).to_string()
        } else {
            rep_parsed.body.title.clone()
        };

        working.insert(
            slug.clone(),
            WorkingDoc {
                body: SharedMemoryBody::new(slug, safe_title, scope, combined_entries),
                authors,
                newest_ts,
            },
        );
    }

    // Step 2: Retire stale entries according to explicitness TTL & repeat protection.
    let slugs: Vec<String> = working.keys().cloned().collect();
    for slug in slugs {
        let Some(doc) = working.get_mut(&slug) else {
            continue;
        };
        let mut surviving = Vec::with_capacity(doc.body.entries.len());
        for entry in doc.body.entries.drain(..) {
            if let Some(age_secs) = stale_entry_age(&entry, cfg, now) {
                plan.retired_entries.push(RetiredEntryRecord {
                    slug: slug.clone(),
                    entry_id: entry.id,
                    explicitness: entry.explicitness,
                    age_secs,
                });
            } else {
                surviving.push(entry);
            }
        }
        doc.body.entries = surviving;
        if doc.body.entries.is_empty() {
            working.remove(&slug);
            to_tombstone.insert(slug);
        }
    }

    // Step 3: Merge near-duplicate skills within the same scope and namespace.
    merge_duplicate_skills(
        &mut working,
        &mut to_tombstone,
        &mut tombstone_deps,
        &mut plan,
        cfg,
    );

    // Step 4: Split overgrown skills into focused child skills.
    split_overgrown_skills(
        &mut working,
        &mut to_tombstone,
        &mut tombstone_deps,
        &mut plan,
        scope,
        cfg,
    );

    // Step 5: Build safely ordered writes (live/merged/split first, tombstones last).
    // Track ready vs failed live slugs so a tombstone is NEVER emitted when any
    // replacement live write failed serialization/validation.
    let mut live_writes = Vec::new();
    let mut tombstone_writes = Vec::new();
    let mut ready_live_slugs: HashSet<String> = HashSet::new();
    let mut failed_live_slugs: HashSet<String> = HashSet::new();

    for (slug, mut doc) in working {
        sort_entries_canonical(&mut doc.body.entries);
        // Skip write when consolidator already holds an identical live head.
        if consolidator_live_bodies.get(&slug) == Some(&doc.body) {
            ready_live_slugs.insert(slug);
            continue;
        }
        // Only write valid bodies (enforces exact JSON size & NIP-SM invariants).
        if doc.body.to_json_string().is_err() {
            failed_live_slugs.insert(slug);
            continue;
        }
        let prior = consolidator_prior_ts.get(&slug).copied();
        let created_at = monotonic_created_at(now, prior);
        ready_live_slugs.insert(slug.clone());
        live_writes.push(PlannedWrite {
            slug,
            body: doc.body,
            created_at,
            is_tombstone: false,
        });
    }

    for slug in to_tombstone {
        if !tombstone_replacements_ready(
            &slug,
            &tombstone_deps,
            &ready_live_slugs,
            &failed_live_slugs,
        ) {
            continue;
        }
        if consolidator_live_bodies.contains_key(&slug) {
            let prior = consolidator_prior_ts.get(&slug).copied();
            let created_at = monotonic_created_at(now, prior);
            tombstone_writes.push(PlannedWrite {
                slug: slug.clone(),
                body: SharedMemoryBody::tombstone(slug, scope),
                created_at,
                is_tombstone: true,
            });
        } else {
            plan.skipped_foreign_tombstones.push(slug);
        }
    }

    live_writes.sort_by(|a, b| a.slug.cmp(&b.slug));
    tombstone_writes.sort_by(|a, b| a.slug.cmp(&b.slug));
    plan.skipped_foreign_tombstones.sort();
    plan.skipped_foreign_tombstones.dedup();
    plan.writes.extend(live_writes);
    plan.writes.extend(tombstone_writes);
    plan
}

fn sanitize_entry_for_consolidation(
    entry: &MemoryEntry,
    scope: MemoryScope,
    source_policy: Option<&ConsolidationSourcePolicy<'_>>,
) -> Option<MemoryEntry> {
    if contains_secret_pattern(&entry.text) {
        return None;
    }
    let mut sanitized = entry.clone();
    if let Some(pol) = source_policy {
        sanitized.sources.retain(|src| {
            if pol.invalidated_ids.contains(&src.event_id) {
                return false;
            }
            if pol
                .latest_edits
                .get(&src.event_id)
                .is_some_and(|(_, editor, edited_text)| {
                    editor == &src.author && edit_invalidates_entry(edited_text, &sanitized.text)
                })
            {
                return false;
            }
            let effective_channel =
                if let Some(info) = pol.verified_sources.and_then(|map| map.get(&src.event_id)) {
                    if info.author != src.author
                        || src.channel_id.is_some_and(|c| Some(c) != info.channel_id)
                    {
                        return false;
                    }
                    info.channel_id
                } else {
                    src.channel_id
                };
            if pol
                .channels
                .is_some_and(|ch_map| !source_allowed_for_scope(scope, effective_channel, ch_map))
            {
                return false;
            }
            true
        });
    }
    (!sanitized.sources.is_empty()).then_some(sanitized)
}

fn tombstone_replacements_ready(
    slug: &str,
    tombstone_deps: &HashMap<String, Vec<String>>,
    ready_live_slugs: &HashSet<String>,
    failed_live_slugs: &HashSet<String>,
) -> bool {
    let Some(direct) = tombstone_deps.get(slug) else {
        return true;
    };
    let mut stack: Vec<&str> = direct.iter().map(String::as_str).collect();
    let mut visited: HashSet<&str> = HashSet::new();
    while let Some(dep) = stack.pop() {
        if !visited.insert(dep) {
            continue;
        }
        if failed_live_slugs.contains(dep) {
            return false;
        }
        if let Some(next) = tombstone_deps.get(dep) {
            for n in next {
                stack.push(n.as_str());
            }
        } else if !ready_live_slugs.contains(dep) {
            return false;
        }
    }
    true
}

fn stale_entry_age(entry: &MemoryEntry, cfg: &ConsolidationConfig, now: u64) -> Option<u64> {
    let base_ttl = match entry.explicitness {
        Explicitness::Inferred => Some(cfg.inferred_max_age_secs),
        Explicitness::Observed => Some(cfg.observed_max_age_secs),
        Explicitness::Stated => Some(cfg.stated_max_age_secs),
        Explicitness::Instructed => cfg.retire_instructed_after_secs,
    }?;
    let effective_ttl = if entry.repeat_count >= cfg.high_repeat_protection {
        base_ttl.saturating_mul(2)
    } else {
        base_ttl
    };
    let age = now.saturating_sub(entry.updated_at);
    (age > effective_ttl).then_some(age)
}

fn merge_entry_into_vec(
    entries: &mut Vec<MemoryEntry>,
    candidate: MemoryEntry,
    dedup_threshold: f64,
) {
    let cand_applies = normalize_applies_to(candidate.applies_to.as_deref());
    let cand_tokens = significant_tokens(&candidate.text);

    // First look for exact `(id, applies_to)` match, then high lexical overlap within same `applies_to`.
    let match_idx = entries
        .iter()
        .position(|e| {
            e.id == candidate.id && normalize_applies_to(e.applies_to.as_deref()) == cand_applies
        })
        .or_else(|| {
            entries.iter().position(|e| {
                if normalize_applies_to(e.applies_to.as_deref()) != cand_applies {
                    return false;
                }
                let e_tokens = significant_tokens(&e.text);
                if e_tokens.intersection(&cand_tokens).count() < 2 {
                    return false;
                }
                jaccard_similarity(&e_tokens, &cand_tokens) >= dedup_threshold
            })
        });

    let Some(idx) = match_idx else {
        if entries.len() < MAX_ENTRIES {
            // Ensure unique entry ID if same ID existed under a different `applies_to`.
            let mut unique = candidate;
            unique.id = allocate_unique_entry_id(entries, &unique.id, unique.applies_to.as_deref());
            entries.push(unique);
        }
        return;
    };

    let existing = &mut entries[idx];
    let candidate_wins = if candidate.supersedes(existing) {
        true
    } else if existing.supersedes(&candidate) {
        false
    } else if candidate.repeat_count != existing.repeat_count {
        candidate.repeat_count > existing.repeat_count
    } else {
        candidate.text.len() > existing.text.len()
    };

    let max_repeat = existing.repeat_count.max(candidate.repeat_count);
    let max_updated = existing.updated_at.max(candidate.updated_at);

    if candidate_wins {
        let old_sources = existing.sources.clone();
        let preserved_id = existing.id.clone();
        *existing = candidate;
        existing.id = preserved_id;
        append_unique_sources(&mut existing.sources, &old_sources);
    } else {
        append_unique_sources(&mut existing.sources, &candidate.sources);
    }
    existing.repeat_count = max_repeat;
    existing.updated_at = max_updated;
}

fn merge_duplicate_skills(
    working: &mut BTreeMap<String, WorkingDoc>,
    to_tombstone: &mut BTreeSet<String>,
    tombstone_deps: &mut HashMap<String, Vec<String>>,
    plan: &mut ConsolidationPlan,
    cfg: &ConsolidationConfig,
) {
    let keys: Vec<String> = working.keys().cloned().collect();
    let parsed_slugs: HashMap<String, SharedMemorySlug> = keys
        .iter()
        .filter_map(|k| Some((k.clone(), SharedMemorySlug::parse(k).ok()?)))
        .collect();
    let doc_tokens: HashMap<String, BTreeSet<String>> = keys
        .iter()
        .filter_map(|k| {
            let doc = working.get(k)?;
            let mut combined = String::from(&doc.body.title);
            for e in &doc.body.entries {
                combined.push(' ');
                combined.push_str(&e.text);
            }
            Some((k.clone(), significant_tokens(&combined)))
        })
        .collect();

    let mut visited: HashSet<String> = HashSet::new();
    let mut clusters: Vec<Vec<String>> = Vec::new();

    for i in 0..keys.len() {
        let k1 = &keys[i];
        if visited.contains(k1) {
            continue;
        }
        let Some(s1) = parsed_slugs.get(k1) else {
            continue;
        };
        // Never merge person profiles across different pubkeys.
        if matches!(s1, SharedMemorySlug::Profile { .. }) {
            continue;
        }

        let mut cluster = vec![k1.clone()];
        visited.insert(k1.clone());

        for k2 in keys.iter().skip(i + 1) {
            if visited.contains(k2) {
                continue;
            }
            let Some(s2) = parsed_slugs.get(k2) else {
                continue;
            };
            if !same_merge_bucket(s1, s2) {
                continue;
            }
            if skills_are_duplicates(
                s1,
                s2,
                &doc_tokens[k1],
                &doc_tokens[k2],
                cfg.merge_similarity_threshold,
            ) {
                visited.insert(k2.clone());
                cluster.push(k2.clone());
            }
        }

        if cluster.len() > 1 {
            clusters.push(cluster);
        }
    }

    for cluster in clusters {
        // Choose canonical slug deterministically: highest total repeat_count,
        // then most entries, then newest_ts, then smallest slug.
        let Some(canonical) = cluster
            .iter()
            .max_by(|a, b| {
                let da = &working[*a];
                let db = &working[*b];
                let ra: u32 = da.body.entries.iter().map(|e| e.repeat_count).sum();
                let rb: u32 = db.body.entries.iter().map(|e| e.repeat_count).sum();
                ra.cmp(&rb)
                    .then_with(|| da.body.entries.len().cmp(&db.body.entries.len()))
                    .then_with(|| da.newest_ts.cmp(&db.newest_ts))
                    .then_with(|| b.cmp(a))
            })
            .cloned()
        else {
            continue;
        };

        let mut absorbed = Vec::new();
        let mut merged_authors: BTreeSet<String> = working
            .get(&canonical)
            .map(|d| d.authors.clone())
            .unwrap_or_default();

        for other in cluster {
            if other == canonical {
                continue;
            }
            let Some(other_doc) = working.remove(&other) else {
                continue;
            };
            merged_authors.extend(other_doc.authors);
            if let Some(canon_doc) = working.get_mut(&canonical) {
                canon_doc.newest_ts = canon_doc.newest_ts.max(other_doc.newest_ts);
                for entry in other_doc.body.entries {
                    merge_entry_into_vec(
                        &mut canon_doc.body.entries,
                        entry,
                        cfg.entry_dedup_similarity_threshold,
                    );
                }
                canon_doc.authors = merged_authors.clone();
            }
            absorbed.push(other.clone());
            tombstone_deps
                .entry(other.clone())
                .or_default()
                .push(canonical.clone());
            to_tombstone.insert(other);
        }

        absorbed.sort();
        plan.merged_slugs.push(MergedSlugRecord {
            canonical_slug: canonical,
            absorbed_slugs: absorbed,
            contributing_authors: merged_authors.into_iter().collect(),
        });
    }
}

fn same_merge_bucket(a: &SharedMemorySlug, b: &SharedMemorySlug) -> bool {
    match (a, b) {
        (SharedMemorySlug::Skill { .. }, SharedMemorySlug::Skill { .. }) => true,
        (
            SharedMemorySlug::PersonSkill { pubkey: pa, .. },
            SharedMemorySlug::PersonSkill { pubkey: pb, .. },
        ) => pa == pb,
        _ => false,
    }
}

fn skills_are_duplicates(
    s1: &SharedMemorySlug,
    s2: &SharedMemorySlug,
    t1: &BTreeSet<String>,
    t2: &BTreeSet<String>,
    threshold: f64,
) -> bool {
    let sub1 = sub_slug_tokens(s1);
    let sub2 = sub_slug_tokens(s2);
    // Exact token-set permutation of sub-slugs (e.g. `deploy-staging` vs `staging-deploy`).
    if !sub1.is_empty() && sub1 == sub2 {
        return true;
    }
    let jacc = jaccard_similarity(t1, t2);
    let ov = overlap_coefficient(t1, t2);
    let shared = t1.intersection(t2).count();
    shared >= 3 && (jacc >= threshold || (ov >= 0.80 && jacc >= threshold * 0.7))
}

fn sub_slug_tokens(slug: &SharedMemorySlug) -> BTreeSet<String> {
    let raw = match slug {
        SharedMemorySlug::Skill { slug } | SharedMemorySlug::PersonSkill { slug, .. } => slug,
        SharedMemorySlug::Profile { .. } => return BTreeSet::new(),
    };
    raw.split(['/', '-', '_'])
        .filter(|s| s.len() >= 2)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn split_overgrown_skills(
    working: &mut BTreeMap<String, WorkingDoc>,
    to_tombstone: &mut BTreeSet<String>,
    tombstone_deps: &mut HashMap<String, Vec<String>>,
    plan: &mut ConsolidationPlan,
    scope: MemoryScope,
    cfg: &ConsolidationConfig,
) {
    let max_entries = cfg.max_entries_per_skill.max(2);
    let max_bytes = cfg.max_bytes_per_skill.clamp(1024, SHARED_MEMORY_MAX_BYTES);

    let candidates: Vec<String> = working
        .iter()
        .filter(|(slug, doc)| {
            !slug.starts_with("profile/")
                && (doc.body.entries.len() > max_entries
                    || !doc
                        .body
                        .to_json_string()
                        .is_ok_and(|json| json.len() <= max_bytes))
        })
        .map(|(slug, _)| slug.clone())
        .collect();

    for parent_slug in candidates {
        let Some(doc) = working.remove(&parent_slug) else {
            continue;
        };
        if doc.body.entries.len() < 2 {
            // Cannot split a 1-entry document.
            working.insert(parent_slug, doc);
            continue;
        }

        let original_doc = doc.clone();
        let buckets = partition_entries_for_split(
            &parent_slug,
            &doc.body.title,
            scope,
            doc.body.entries,
            max_entries,
            max_bytes,
        );
        if buckets.len() < 2 {
            working.insert(parent_slug, original_doc);
            continue;
        }

        // Reserve all pre-existing working slugs so a split NEVER overwrites an existing skill.
        let mut reserved: HashSet<String> = working.keys().cloned().collect();
        reserved.insert(parent_slug.clone());

        let mut planned_children: Vec<(String, WorkingDoc)> = Vec::with_capacity(buckets.len());
        let mut split_valid = true;
        for (idx, (bucket_name, mut entries)) in buckets.into_iter().enumerate() {
            let Some(child_slug) =
                derive_unique_child_slug(&parent_slug, &bucket_name, idx + 1, &reserved)
            else {
                split_valid = false;
                break;
            };
            let child_title = truncate_utf8(
                &format!("{} ({})", doc.body.title, bucket_name.replace('-', " ")),
                TITLE_MAX_BYTES,
            )
            .to_string();
            sort_entries_canonical(&mut entries);
            let child_body = SharedMemoryBody::new(child_slug.clone(), child_title, scope, entries);
            // Validate exact serialized JSON size & all NIP-SM invariants BEFORE committing split.
            if child_body.to_json_string().is_err() {
                split_valid = false;
                break;
            }
            reserved.insert(child_slug.clone());
            planned_children.push((
                child_slug,
                WorkingDoc {
                    body: child_body,
                    authors: doc.authors.clone(),
                    newest_ts: doc.newest_ts,
                },
            ));
        }

        if !split_valid || planned_children.len() < 2 {
            // Abort split cleanly and restore parent intact (no tombstone emitted!).
            working.insert(parent_slug, original_doc);
            continue;
        }

        let mut child_slugs = Vec::with_capacity(planned_children.len());
        for (child_slug, child_doc) in planned_children {
            child_slugs.push(child_slug.clone());
            working.insert(child_slug, child_doc);
        }

        child_slugs.sort();
        tombstone_deps.insert(parent_slug.clone(), child_slugs.clone());
        to_tombstone.insert(parent_slug.clone());
        plan.split_slugs.push(SplitSlugRecord {
            parent_slug,
            child_slugs,
        });
    }
}

fn partition_entries_for_split(
    parent_slug: &str,
    parent_title: &str,
    scope: MemoryScope,
    entries: Vec<MemoryEntry>,
    max_entries: usize,
    max_bytes: usize,
) -> BTreeMap<String, Vec<MemoryEntry>> {
    // Strategy 1: Partition by `applies_to` when >= 2 distinct contexts exist.
    let mut by_ctx: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    for e in &entries {
        let key = e
            .applies_to
            .as_deref()
            .and_then(|s| sanitize_slug_segment(s, 32))
            .unwrap_or_else(|| "general".to_string());
        by_ctx.entry(key).or_default().push(e.clone());
    }
    if by_ctx.len() >= 2
        && buckets_within_limits(
            parent_slug,
            parent_title,
            scope,
            &by_ctx,
            max_entries,
            max_bytes,
        )
    {
        return by_ctx;
    }

    // Strategy 2: Partition by entry ID prefix (before `-` or `_`) when >= 2 prefixes exist.
    let mut by_prefix: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    for e in &entries {
        let prefix =
            e.id.split(['-', '_'])
                .next()
                .and_then(|p| sanitize_slug_segment(p, 32))
                .unwrap_or_else(|| "misc".to_string());
        by_prefix.entry(prefix).or_default().push(e.clone());
    }
    if by_prefix.len() >= 2
        && buckets_within_limits(
            parent_slug,
            parent_title,
            scope,
            &by_prefix,
            max_entries,
            max_bytes,
        )
    {
        return by_prefix;
    }

    // Strategy 3: Deterministic size- and count-bounded balanced chunks (`part-1`, `part-2`, ...)
    // measured with exact `SharedMemoryBody::to_json_string()` lengths.
    let mut sorted = entries;
    sort_entries_canonical(&mut sorted);
    let mut chunks: BTreeMap<String, Vec<MemoryEntry>> = BTreeMap::new();
    let mut part_idx = 1usize;
    let mut current: Vec<MemoryEntry> = Vec::new();
    let target_entries = max_entries.max(2);

    for entry in sorted {
        if !current.is_empty() {
            let bucket_name = format!("part-{part_idx}");
            let mut probe = current.clone();
            probe.push(entry.clone());
            let exceeds = probe.len() > target_entries
                || !bucket_fits_exact_json(
                    parent_slug,
                    parent_title,
                    scope,
                    &bucket_name,
                    part_idx,
                    probe,
                    max_bytes,
                );
            if exceeds {
                chunks.insert(bucket_name, current);
                part_idx += 1;
                current = Vec::new();
            }
        }
        current.push(entry);
    }
    if !current.is_empty() {
        chunks.insert(format!("part-{part_idx}"), current);
    }
    chunks
}

fn bucket_fits_exact_json(
    parent_slug: &str,
    parent_title: &str,
    scope: MemoryScope,
    bucket_name: &str,
    idx: usize,
    entries: Vec<MemoryEntry>,
    max_bytes: usize,
) -> bool {
    let probe_slug = derive_child_slug(parent_slug, bucket_name, idx);
    let probe_title = truncate_utf8(
        &format!("{parent_title} ({})", bucket_name.replace('-', " ")),
        TITLE_MAX_BYTES,
    )
    .to_string();
    let body = SharedMemoryBody::new(probe_slug, probe_title, scope, entries);
    body.to_json_string()
        .is_ok_and(|json| json.len() <= max_bytes && json.len() <= SHARED_MEMORY_MAX_BYTES)
}

fn buckets_within_limits(
    parent_slug: &str,
    parent_title: &str,
    scope: MemoryScope,
    buckets: &BTreeMap<String, Vec<MemoryEntry>>,
    max_entries: usize,
    max_bytes: usize,
) -> bool {
    buckets.iter().enumerate().all(|(idx, (name, entries))| {
        entries.len() <= max_entries
            && bucket_fits_exact_json(
                parent_slug,
                parent_title,
                scope,
                name,
                idx + 1,
                entries.clone(),
                max_bytes,
            )
    })
}

fn derive_unique_child_slug(
    parent_slug: &str,
    bucket_name: &str,
    fallback_idx: usize,
    reserved: &HashSet<String>,
) -> Option<String> {
    let base = derive_child_slug(parent_slug, bucket_name, fallback_idx);
    if !reserved.contains(&base)
        && fits_slug_budget(0, &base)
        && SharedMemorySlug::parse(&base).is_ok()
    {
        return Some(base);
    }
    let seg =
        sanitize_slug_segment(bucket_name, 24).unwrap_or_else(|| format!("part-{fallback_idx}"));
    for suffix_n in 2..=64usize {
        let cand = format!("{parent_slug}/{seg}-{suffix_n}");
        if !reserved.contains(&cand)
            && fits_slug_budget(0, &cand)
            && SharedMemorySlug::parse(&cand).is_ok()
        {
            return Some(cand);
        }
        let short = format!("{parent_slug}/p{fallback_idx}-{suffix_n}");
        if !reserved.contains(&short)
            && fits_slug_budget(0, &short)
            && SharedMemorySlug::parse(&short).is_ok()
        {
            return Some(short);
        }
        if let Some((prefix, _)) = parent_slug.rsplit_once('/') {
            let trimmed = format!("{prefix}/p{fallback_idx}-{suffix_n}");
            if !reserved.contains(&trimmed)
                && fits_slug_budget(0, &trimmed)
                && SharedMemorySlug::parse(&trimmed).is_ok()
            {
                return Some(trimmed);
            }
        }
    }
    None
}

fn derive_child_slug(parent_slug: &str, bucket_name: &str, fallback_idx: usize) -> String {
    let seg =
        sanitize_slug_segment(bucket_name, 32).unwrap_or_else(|| format!("part-{fallback_idx}"));
    let candidate = format!("{parent_slug}/{seg}");
    if fits_slug_budget(0, &candidate) && SharedMemorySlug::parse(&candidate).is_ok() {
        return candidate;
    }
    let fallback = format!("{parent_slug}/p{fallback_idx}");
    if fits_slug_budget(0, &fallback) && SharedMemorySlug::parse(&fallback).is_ok() {
        return fallback;
    }
    // Extreme slug length fallback: replace last segment cleanly.
    if let Some((prefix, _)) = parent_slug.rsplit_once('/') {
        let trimmed = format!("{prefix}/p{fallback_idx}");
        if SharedMemorySlug::parse(&trimmed).is_ok() {
            return trimmed;
        }
    }
    format!("skill/split-{fallback_idx}")
}

fn sort_entries_canonical(entries: &mut [MemoryEntry]) {
    entries.sort_by(|a, b| {
        b.explicitness
            .cmp(&a.explicitness)
            .then_with(|| b.repeat_count.cmp(&a.repeat_count))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}
