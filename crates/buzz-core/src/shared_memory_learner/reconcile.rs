//! Cascading withdrawal for NIP-09 (`kind:5`) deletions and `kind:40003` source edits.
//!
//! When a cited source event is deleted, missing/soft-deleted on the relay,
//! edited so that it no longer supports a claim, or moved outside the document's
//! trust scope, affected `kind:30182` heads are reconciled:
//!
//! 1. Withdrawn/invalidated `SourceRef` citations are removed from every entry.
//! 2. Entries that retain at least one surviving valid source stay intact with
//!    their reduced `sources` list.
//! 3. Entries left with zero surviving sources are dropped.
//! 4. A replacement `kind:30182` head (or a tombstone when zero entries remain)
//!    is planned with a monotonically increasing `created_at`.

use std::collections::{HashMap, HashSet};

use nostr::Event;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::kind::{KIND_DELETION, KIND_STREAM_MESSAGE_EDIT};
use crate::shared_memory::{
    is_lower_hex_64, monotonic_created_at, withdraw_source, MemoryScope, ParsedSharedMemory,
    SharedMemoryBody,
};

use super::distill::{contains_secret_pattern, is_retraction_text};
use super::{overlap_coefficient, significant_tokens, source_allowed_for_scope, ChannelMetadata};

/// Reason a cited source event was withdrawn from a shared memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidationReason {
    /// Explicit NIP-09 `kind:5` deletion event targeting the source.
    Nip09Deletion,
    /// Source event is no longer live/retrievable on the relay (soft-deleted or purged).
    MissingOrDeletedOnRelay,
    /// Source event was edited (`kind:40003`) and no longer supports the distilled entry.
    EditedNoLongerSupports,
    /// Source channel's visibility changed and is no longer permitted for the target scope.
    ScopeRevoked,
}

/// One replacement `kind:30182` body to publish, paired with its monotonic `created_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedWrite {
    /// Logical NIP-SM slug (`skill/*`, `person-skill/*`, or `profile/*`).
    pub slug: String,
    /// Validated replacement body (live or tombstone).
    pub body: SharedMemoryBody,
    /// Monotonic `created_at` guaranteed `>= max(now, prior_head + 1)`.
    pub created_at: u64,
    /// True when `body` is a tombstone retiring the coordinate.
    pub is_tombstone: bool,
}

/// Audit record of one entry removed during cascading withdrawal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawnEntryRecord {
    /// Document slug from which the entry was dropped.
    pub slug: String,
    /// Dropped entry ID.
    pub entry_id: String,
    /// Invalidated source event IDs that triggered withdrawal.
    pub withdrawn_sources: Vec<String>,
    /// Primary reason for withdrawal.
    pub reason: InvalidationReason,
}

/// Verified relay-side provenance facts for a live cited source event.
///
/// Populated from verified live events fetched on the relay so withdrawal and
/// consolidation do not blindly trust an optional or omitted `SourceRef.channel_id`
/// or a forged `SourceRef.author`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedSourceInfo {
    /// Verified NIP-01 signer pubkey (64-char lowercase hex) of the live event.
    pub author: String,
    /// Verified canonical channel UUID from the live event's `h` tag (`None` if global).
    pub channel_id: Option<Uuid>,
}

/// Output of [`plan_cascading_withdrawals`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WithdrawalPlan {
    /// Replacement heads to publish (live updates first, tombstones last).
    pub writes: Vec<PlannedWrite>,
    /// Entries dropped because zero surviving sources remained.
    pub withdrawn_entries: Vec<WithdrawnEntryRecord>,
    /// Slugs whose documents became empty and will be tombstoned.
    pub tombstoned_slugs: Vec<String>,
    /// Count of individual source citations stripped from surviving multi-sourced entries.
    pub stripped_source_citations: usize,
}

/// Extract verified target event IDs from NIP-09 (`kind:5`) deletion events.
///
/// Events with wrong kind or invalid NIP-01 signatures are ignored.
/// When target source authors are known, prefer [`extract_authorized_deleted_event_ids`]
/// so third-party pubkeys cannot forge deletions for another author's event.
pub fn extract_deleted_event_ids(deletion_events: &[Event]) -> HashSet<String> {
    let mut deleted = HashSet::new();
    for event in deletion_events {
        if u32::from(event.kind.as_u16()) != KIND_DELETION {
            continue;
        }
        if event.verify().is_err() {
            continue;
        }
        for tag in event.tags.iter() {
            let [k, target, ..] = tag.as_slice() else {
                continue;
            };
            if k == "e" && is_lower_hex_64(target) {
                deleted.insert(target.clone());
            }
        }
    }
    deleted
}

/// Extract verified target event IDs from NIP-09 (`kind:5`) deletion events
/// whose signer pubkey matches the target event's verified author in `source_authors`.
///
/// Fails closed: deletions for targets missing from `source_authors` or signed
/// by a different pubkey are ignored.
pub fn extract_authorized_deleted_event_ids(
    deletion_events: &[Event],
    source_authors: &HashMap<String, String>,
) -> HashSet<String> {
    let mut deleted = HashSet::new();
    for event in deletion_events {
        if u32::from(event.kind.as_u16()) != KIND_DELETION {
            continue;
        }
        if event.verify().is_err() {
            continue;
        }
        let signer = event.pubkey.to_hex();
        for tag in event.tags.iter() {
            let [k, target, ..] = tag.as_slice() else {
                continue;
            };
            if k == "e"
                && is_lower_hex_64(target)
                && source_authors
                    .get(target)
                    .is_some_and(|expected| expected == &signer)
            {
                deleted.insert(target.clone());
            }
        }
    }
    deleted
}

/// Resolve the latest verified `kind:40003` edit content per target event ID.
///
/// Returns `target_event_id -> (created_at, editor_pubkey_hex, edited_content)`.
/// Ties on `created_at` break deterministically by lowest edit event ID.
/// When target source authors are known, prefer [`extract_authorized_latest_edits`]
/// so a third-party edit cannot shadow the original author's edit.
pub fn extract_latest_edits(edit_events: &[Event]) -> HashMap<String, (u64, String, String)> {
    extract_latest_edits_inner(edit_events, None)
}

/// Resolve the latest verified `kind:40003` edit content per target event ID,
/// accepting ONLY edits signed by the target event's verified author in `source_authors`.
///
/// Fails closed: edits whose target is absent from `source_authors` or whose
/// signer does not match the target's author are ignored before head selection.
pub fn extract_authorized_latest_edits(
    edit_events: &[Event],
    source_authors: &HashMap<String, String>,
) -> HashMap<String, (u64, String, String)> {
    extract_latest_edits_inner(edit_events, Some(source_authors))
}

fn extract_latest_edits_inner(
    edit_events: &[Event],
    source_authors: Option<&HashMap<String, String>>,
) -> HashMap<String, (u64, String, String)> {
    let mut best: HashMap<String, (u64, String, String, String)> = HashMap::new();

    for event in edit_events {
        if u32::from(event.kind.as_u16()) != KIND_STREAM_MESSAGE_EDIT {
            continue;
        }
        if event.verify().is_err() {
            continue;
        }
        let Some(target) = event.tags.iter().find_map(|t| {
            let parts = t.as_slice();
            (parts.first().map(String::as_str) == Some("e"))
                .then(|| parts.get(1))
                .flatten()
                .filter(|id| is_lower_hex_64(id))
                .cloned()
        }) else {
            continue;
        };

        let editor = event.pubkey.to_hex();
        if source_authors.is_some_and(|authors| {
            !authors
                .get(&target)
                .is_some_and(|expected| expected == &editor)
        }) {
            continue;
        }

        let ts = event.created_at.as_secs();
        let edit_id = event.id.to_hex();
        let content = event.content.clone();

        match best.get(&target) {
            Some((prev_ts, prev_id, _, _))
                if ts < *prev_ts || (ts == *prev_ts && edit_id >= *prev_id) => {}
            _ => {
                best.insert(target, (ts, edit_id, editor, content));
            }
        }
    }

    best.into_iter()
        .map(|(target, (ts, _, editor, content))| (target, (ts, editor, content)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectivePolarity {
    Affirmative,
    Prohibitive,
    Mixed,
    Neutral,
}

fn directive_polarity(text: &str) -> DirectivePolarity {
    let normalized: String = text
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let padded = format!(
        " {} ",
        normalized.split_whitespace().collect::<Vec<_>>().join(" ")
    );

    const PROHIBITIVE: &[&str] = &[
        " never ",
        " do not ",
        " don't ",
        " dont ",
        " must not ",
        " mustn't ",
        " should not ",
        " shouldn't ",
        " cannot ",
        " can't ",
        " cant ",
        " avoid ",
        " stop ",
        " forbidden ",
        " no longer ",
        " not ",
    ];
    let has_prohibitive = PROHIBITIVE.iter().any(|p| padded.contains(p));

    let stripped = padded
        .replace(" must not ", " ")
        .replace(" not always ", " ")
        .replace(" not required ", " ")
        .replace(" not mandatory ", " ");
    const AFFIRMATIVE: &[&str] = &[
        " always ",
        " must ",
        " required ",
        " mandatory ",
        " make sure to ",
        " make sure you ",
    ];
    let has_affirmative = AFFIRMATIVE.iter().any(|p| stripped.contains(p));

    match (has_affirmative, has_prohibitive) {
        (true, true) => DirectivePolarity::Mixed,
        (true, false) => DirectivePolarity::Affirmative,
        (false, true) => DirectivePolarity::Prohibitive,
        (false, false) => DirectivePolarity::Neutral,
    }
}

/// Returns `true` when an edited source message (`kind:40003`) retracts, flips
/// directive polarity, or materially ceases to support an existing distilled
/// memory entry.
pub fn edit_invalidates_entry(edited_content: &str, entry_text: &str) -> bool {
    let trimmed = edited_content.trim();
    if trimmed.is_empty() || contains_secret_pattern(trimmed) {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();
    if is_retraction_text(&lower) {
        return true;
    }

    // Polarity flip check (e.g. `"always"` <-> `"never"`, `"do not"` <-> affirmative).
    let entry_pol = directive_polarity(entry_text);
    let edited_pol = directive_polarity(trimmed);
    if matches!(
        (entry_pol, edited_pol),
        (
            DirectivePolarity::Affirmative,
            DirectivePolarity::Prohibitive
        ) | (
            DirectivePolarity::Prohibitive,
            DirectivePolarity::Affirmative
        ) | (DirectivePolarity::Prohibitive, DirectivePolarity::Neutral)
            | (DirectivePolarity::Neutral, DirectivePolarity::Prohibitive)
    ) {
        return true;
    }

    let entry_tokens = significant_tokens(entry_text);
    if entry_tokens.len() < 3 {
        return false;
    }
    let edited_tokens = significant_tokens(trimmed);
    if edited_tokens.is_empty() {
        return true;
    }
    // Check what fraction of the entry's domain tokens remain supported in the edited text.
    let supported = entry_tokens.intersection(&edited_tokens).count();
    let entry_coverage = supported as f64 / entry_tokens.len() as f64;
    let overlap = overlap_coefficient(&entry_tokens, &edited_tokens);
    entry_coverage < 0.35 && overlap < 0.45
}

/// Plan cascading source withdrawals across live `kind:30182` heads in `scope`.
///
/// - Heads outside `scope` or already tombstoned are skipped (fail closed).
/// - Every `SourceRef` matching `invalidated_ids`, invalidated by `latest_edits`,
///   or whose channel is no longer permitted for `scope` (when `channels` is
///   provided) is stripped.
/// - Entries retaining at least one surviving source stay; entries with zero
///   surviving sources are removed.
/// - Documents left with zero entries produce a tombstone head.
///
/// When verified live event metadata (`author` and actual `h` channel UUID) is
/// available from the relay, prefer [`plan_cascading_withdrawals_with_sources`]
/// so citations with `SourceRef.channel_id == None` or mismatched provenance
/// are checked against the live event's true channel and author.
pub fn plan_cascading_withdrawals(
    scope: MemoryScope,
    live_heads: &[(Event, ParsedSharedMemory)],
    invalidated_ids: &HashSet<String>,
    latest_edits: &HashMap<String, (u64, String, String)>,
    channels: Option<&HashMap<Uuid, ChannelMetadata>>,
    now: u64,
) -> WithdrawalPlan {
    plan_cascading_withdrawals_with_sources(
        scope,
        live_heads,
        invalidated_ids,
        latest_edits,
        channels,
        None,
        now,
    )
}

/// Plan cascading source withdrawals across live `kind:30182` heads in `scope`,
/// additionally validating every surviving `SourceRef` against live relay-verified
/// event provenance (`verified_sources`).
pub fn plan_cascading_withdrawals_with_sources(
    scope: MemoryScope,
    live_heads: &[(Event, ParsedSharedMemory)],
    invalidated_ids: &HashSet<String>,
    latest_edits: &HashMap<String, (u64, String, String)>,
    channels: Option<&HashMap<Uuid, ChannelMetadata>>,
    verified_sources: Option<&HashMap<String, VerifiedSourceInfo>>,
    now: u64,
) -> WithdrawalPlan {
    let mut plan = WithdrawalPlan::default();
    let mut live_writes = Vec::new();
    let mut tombstone_writes = Vec::new();

    for (head_event, parsed) in live_heads {
        if parsed.body.scope != scope || parsed.body.is_tombstone() {
            continue;
        }

        let mut working = parsed.body.clone();
        let mut changed = false;

        // Pass 1: apply explicit deletions / missing-source IDs via core `withdraw_source`.
        let mut withdrawn_reasons: HashMap<String, (Vec<String>, InvalidationReason)> =
            HashMap::new();
        for entry in &parsed.body.entries {
            let dead: Vec<String> = entry
                .sources
                .iter()
                .filter(|s| invalidated_ids.contains(&s.event_id))
                .map(|s| s.event_id.clone())
                .collect();
            if !dead.is_empty() {
                withdrawn_reasons
                    .insert(entry.id.clone(), (dead, InvalidationReason::Nip09Deletion));
            }
        }

        for id in invalidated_ids {
            let res = withdraw_source(&working, id);
            if res.body != working {
                changed = true;
                let dropped_set: HashSet<&str> =
                    res.withdrawn_entry_ids.iter().map(String::as_str).collect();
                for entry in &working.entries {
                    if !dropped_set.contains(entry.id.as_str())
                        && entry
                            .sources
                            .iter()
                            .any(|s| s.event_id.eq_ignore_ascii_case(id))
                    {
                        plan.stripped_source_citations += 1;
                    }
                }
                for dropped_id in res.withdrawn_entry_ids {
                    let (sources, reason) = withdrawn_reasons
                        .remove(&dropped_id)
                        .unwrap_or_else(|| (vec![id.clone()], InvalidationReason::Nip09Deletion));
                    plan.withdrawn_entries.push(WithdrawnEntryRecord {
                        slug: parsed.body.slug.clone(),
                        entry_id: dropped_id,
                        withdrawn_sources: sources,
                        reason,
                    });
                }
                working = res.body;
            }
        }

        // Pass 2: check remaining sources against edits (`kind:40003`) and channel scope revocations.
        let mut surviving_entries = Vec::with_capacity(working.entries.len());
        for mut entry in working.entries {
            let mut removed_for_edit = Vec::new();
            let mut removed_for_scope = Vec::new();
            entry.sources.retain(|src| {
                if latest_edits
                    .get(&src.event_id)
                    .is_some_and(|(_, editor, edited_text)| {
                        editor == &src.author && edit_invalidates_entry(edited_text, &entry.text)
                    })
                {
                    removed_for_edit.push(src.event_id.clone());
                    return false;
                }
                let effective_channel =
                    if let Some(info) = verified_sources.and_then(|map| map.get(&src.event_id)) {
                        if info.author != src.author
                            || src.channel_id.is_some_and(|c| Some(c) != info.channel_id)
                        {
                            removed_for_scope.push(src.event_id.clone());
                            return false;
                        }
                        info.channel_id
                    } else {
                        src.channel_id
                    };
                if channels.is_some_and(|ch_map| {
                    !source_allowed_for_scope(scope, effective_channel, ch_map)
                }) {
                    removed_for_scope.push(src.event_id.clone());
                    return false;
                }
                true
            });

            let removed_total = removed_for_edit.len() + removed_for_scope.len();
            if removed_total > 0 {
                changed = true;
                if entry.sources.is_empty() {
                    let (mut withdrawn_sources, reason) = if !removed_for_scope.is_empty() {
                        (removed_for_scope, InvalidationReason::ScopeRevoked)
                    } else {
                        (removed_for_edit, InvalidationReason::EditedNoLongerSupports)
                    };
                    if let Some((prev_dead, _)) = withdrawn_reasons.remove(&entry.id) {
                        withdrawn_sources.extend(prev_dead);
                    }
                    plan.withdrawn_entries.push(WithdrawnEntryRecord {
                        slug: parsed.body.slug.clone(),
                        entry_id: entry.id,
                        withdrawn_sources,
                        reason,
                    });
                    continue;
                }
                plan.stripped_source_citations += removed_total;
            }
            surviving_entries.push(entry);
        }
        working.entries = surviving_entries;

        if !changed {
            continue;
        }

        let created_at = monotonic_created_at(now, Some(head_event.created_at.as_secs()));
        if working.entries.is_empty() {
            let tomb = SharedMemoryBody::tombstone(parsed.body.slug.clone(), scope);
            plan.tombstoned_slugs.push(parsed.body.slug.clone());
            tombstone_writes.push(PlannedWrite {
                slug: parsed.body.slug.clone(),
                body: tomb,
                created_at,
                is_tombstone: true,
            });
        } else {
            live_writes.push(PlannedWrite {
                slug: parsed.body.slug.clone(),
                body: working,
                created_at,
                is_tombstone: false,
            });
        }
    }

    live_writes.sort_by(|a, b| a.slug.cmp(&b.slug));
    tombstone_writes.sort_by(|a, b| a.slug.cmp(&b.slug));
    plan.tombstoned_slugs.sort();
    plan.writes.extend(live_writes);
    plan.writes.extend(tombstone_writes);
    plan
}
