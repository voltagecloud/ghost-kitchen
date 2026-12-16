//! `buzz mem shared learn|reconcile|consolidate|workflow` — scheduled Learner,
//! cascading withdrawal reconciliation, nightly cross-agent consolidation, and
//! `kind:30620` scheduled workflow generation/installation.

use std::collections::{BTreeMap, HashMap, HashSet};

use buzz_core::kind::{
    KIND_AGENT_SESSION_TRANSCRIPT, KIND_DELETION, KIND_FORUM_COMMENT, KIND_FORUM_POST,
    KIND_JOB_ERROR, KIND_JOB_REQUEST, KIND_JOB_RESULT, KIND_NIP29_GROUP_METADATA,
    KIND_SHARED_MEMORY, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_EDIT, KIND_STREAM_MESSAGE_V2,
    KIND_WORKFLOW_DEF,
};
use buzz_core::nip10::parse_thread_markers;
use buzz_core::shared_memory::{
    build_shared_memory_event, monotonic_created_at, parse_and_validate_event, select_head,
    MemoryScope, ParsedSharedMemory, SharedMemoryBody, SourceRef,
};
use buzz_core::shared_memory_learner::{
    apply_signal_with_repeat_detection, build_scheduled_workflow_yaml, classify_channel_event,
    consolidate_scope_with_policy, distill_batch, extract_authorized_deleted_event_ids,
    extract_authorized_latest_edits, extract_event_channel,
    input_channel_allowed_for_learner_scope, is_citable_source_kind,
    plan_cascading_withdrawals_with_sources, source_allowed_for_scope, validate_learner_scope,
    ChannelMetadata, ConsolidationConfig, ConsolidationSourcePolicy, DistillConfig, LearnerError,
    LearnerInput, LearnerInputKind, LearnerWorkflowMode, LearnerWorkflowSpec, MergedSlugRecord,
    PlannedWrite, RepeatCorrectionConfig, RetiredEntryRecord, SignalApplication, SplitSlugRecord,
    VerifiedSourceInfo, WithdrawnEntryRecord,
};
use buzz_sdk::transcript::open_agent_session_transcript;
use clap::ValueEnum;
use nostr::{Event, PublicKey};
use serde::Serialize;
use uuid::Uuid;

use crate::client::{extract_relay_response_field, print_create_response, BuzzClient};
use crate::commands::mem_shared::{
    map_shared_memory_err, now_secs, parse_event_id_flag, parse_events, parse_pubkey_flag,
    submit_shared_memory,
};
use crate::error::CliError;
use crate::validate::sdk_err;

const MAX_WORKSPACE_CHANNELS: usize = 64;
const MAX_CHANNELS_QUERY: u32 = 2000;
const MAX_CHANNEL_EVENTS_CAP: u32 = 2000;
const MAX_SHARED_MEMORY_FETCH: u32 = 2000;
const MAX_TRANSCRIPT_PARTS_PER_CHANNEL: u32 = 256;
const SOURCE_LIVENESS_CHUNK: usize = 100;

/// Channel conversation, handoff, and job kinds scanned during `buzz mem shared learn`.
const LEARNABLE_CHANNEL_KINDS: [u32; 7] = [
    KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2,
    KIND_FORUM_POST,
    KIND_FORUM_COMMENT,
    KIND_JOB_REQUEST,
    KIND_JOB_RESULT,
    KIND_JOB_ERROR,
];

/// Workflow mode argument for `buzz mem shared workflow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkflowModeArg {
    /// Periodic trust-scope Learner + withdrawal reconciliation.
    #[value(name = "learn")]
    Learn,
    /// Nightly cross-agent consolidation (merge, split, retire).
    #[value(name = "consolidate")]
    Consolidate,
}

impl From<WorkflowModeArg> for LearnerWorkflowMode {
    fn from(value: WorkflowModeArg) -> Self {
        match value {
            WorkflowModeArg::Learn => Self::Learn,
            WorkflowModeArg::Consolidate => Self::Consolidate,
        }
    }
}

/// Structured output report for `buzz mem shared learn`.
#[derive(Debug, Clone, Serialize)]
pub struct LearnReport {
    pub scope: String,
    pub dry_run: bool,
    pub channels_scanned: Vec<String>,
    pub total_inputs: usize,
    pub chatter_dropped: usize,
    pub drop_reasons: BTreeMap<String, usize>,
    pub signals_distilled: usize,
    pub applications: Vec<SignalApplication>,
    pub withdrawn_entries: Vec<WithdrawnEntryRecord>,
    pub tombstoned_slugs: Vec<String>,
    pub published_writes: usize,
    pub planned_writes: usize,
}

/// Structured output report for `buzz mem shared reconcile`.
#[derive(Debug, Clone, Serialize)]
pub struct ReconcileReport {
    pub scope: String,
    pub dry_run: bool,
    pub heads_inspected: usize,
    pub invalidated_sources: usize,
    pub stripped_source_citations: usize,
    pub withdrawn_entries: Vec<WithdrawnEntryRecord>,
    pub tombstoned_slugs: Vec<String>,
    pub planned_writes: usize,
    pub published_writes: usize,
}

/// Structured output report for `buzz mem shared consolidate`.
#[derive(Debug, Clone, Serialize)]
pub struct ConsolidateReport {
    pub scope: String,
    pub dry_run: bool,
    pub input_heads: usize,
    pub merged_slugs: Vec<MergedSlugRecord>,
    pub split_slugs: Vec<SplitSlugRecord>,
    pub retired_entries: Vec<RetiredEntryRecord>,
    pub skipped_foreign_tombstones: Vec<String>,
    pub planned_writes: usize,
    pub published_writes: usize,
}

fn map_learner_err(err: LearnerError) -> CliError {
    match err {
        LearnerError::InvalidScope(msg)
        | LearnerError::InvalidChannelMetadata(msg)
        | LearnerError::CrossScopeLeak(msg)
        | LearnerError::InvalidWorkflowConfig(msg) => CliError::Usage(msg),
        LearnerError::SharedMemory(e) => map_shared_memory_err(e),
    }
}

fn resolve_explicit_scope(workspace: bool, channel: Option<Uuid>) -> Result<MemoryScope, CliError> {
    match (workspace, channel) {
        (true, None) => Ok(MemoryScope::Workspace),
        (false, Some(channel_id)) => Ok(MemoryScope::Channel { channel_id }),
        (true, Some(_)) => Err(CliError::Usage(
            "--workspace and --channel are mutually exclusive".into(),
        )),
        (false, None) => Err(CliError::Usage(
            "explicit trust scope required: pass --workspace or --channel <uuid>".into(),
        )),
    }
}

fn scope_display(scope: MemoryScope) -> String {
    match scope {
        MemoryScope::Workspace => "workspace".to_string(),
        MemoryScope::Channel { channel_id } => format!("channel:{channel_id}"),
    }
}

fn decode_value_events(values: Vec<serde_json::Value>) -> Vec<Event> {
    values
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Event>(v).ok())
        .collect()
}

fn collect_verified_channel_heads(raw_events: Vec<Event>) -> HashMap<Uuid, ChannelMetadata> {
    let mut by_channel: HashMap<Uuid, Vec<(Event, ChannelMetadata)>> = HashMap::new();
    for ev in raw_events {
        if ev.verify().is_err() {
            continue;
        }
        let Ok(meta) = ChannelMetadata::from_kind_39000(&ev) else {
            continue;
        };
        by_channel
            .entry(meta.channel_id)
            .or_default()
            .push((ev, meta));
    }

    let mut out = HashMap::with_capacity(by_channel.len());
    for (cid, members) in by_channel {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        if let Some((_, meta)) = members.into_iter().find(|(e, _)| e.id == head.id) {
            out.insert(cid, meta);
        }
    }
    out
}

/// Fetch and verify NIP-29 `kind:39000` channel metadata for `scope` with strong consistency.
///
/// For `Workspace`, uses `query_all_bounded` so exceeding the cap fails closed
/// instead of silently dropping channels and falsely revoking citations.
async fn fetch_verified_channels(
    client: &BuzzClient,
    scope: MemoryScope,
) -> Result<HashMap<Uuid, ChannelMetadata>, CliError> {
    let raw_events = match scope {
        MemoryScope::Workspace => {
            let filter = serde_json::json!({
                "kinds": [KIND_NIP29_GROUP_METADATA],
                "consistency": "strong",
            });
            decode_value_events(client.query_all_bounded(filter, MAX_CHANNELS_QUERY).await?)
        }
        MemoryScope::Channel { channel_id } => {
            let filter = serde_json::json!({
                "kinds": [KIND_NIP29_GROUP_METADATA],
                "#d": [channel_id.to_string()],
                "consistency": "strong",
                "limit": 16,
            });
            let raw = client.query(&filter).await?;
            parse_events(&raw)?
        }
    };

    Ok(collect_verified_channel_heads(raw_events))
}

async fn fetch_channels_by_ids(
    client: &BuzzClient,
    missing: &[Uuid],
    channels: &mut HashMap<Uuid, ChannelMetadata>,
) -> Result<(), CliError> {
    for chunk in missing.chunks(SOURCE_LIVENESS_CHUNK) {
        let ids: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let filter = serde_json::json!({
            "kinds": [KIND_NIP29_GROUP_METADATA],
            "#d": ids,
            "consistency": "strong",
        });
        let raw_events = decode_value_events(client.query_all_bounded(filter, 1000).await?);
        channels.extend(collect_verified_channel_heads(raw_events));
    }
    Ok(())
}

/// Fetch and verify `kind:39000` metadata for any `SourceRef.channel_id` cited in
/// `bodies` that is missing from `channels`.
///
/// Ensures channel-scoped (`Channel(X)`) reconciliation and consolidation can
/// verify valid NIP-SM §2 cross-citations to public workspace channels (`!= X`)
/// instead of falsely revoking them as `ScopeRevoked`.
async fn fetch_missing_cited_channels<'a>(
    client: &BuzzClient,
    bodies: impl IntoIterator<Item = &'a SharedMemoryBody>,
    channels: &mut HashMap<Uuid, ChannelMetadata>,
) -> Result<(), CliError> {
    let mut missing: Vec<Uuid> = Vec::new();
    let mut seen: HashSet<Uuid> = HashSet::new();
    for body in bodies {
        for entry in &body.entries {
            for src in &entry.sources {
                let Some(cid) = src.channel_id else {
                    continue;
                };
                if !channels.contains_key(&cid) && seen.insert(cid) {
                    missing.push(cid);
                }
            }
        }
    }

    fetch_channels_by_ids(client, &missing, channels).await
}

/// Select winning non-tombstoned NIP-33 heads across ALL authors within `scope`.
fn select_all_live_heads_in_scope(
    events: &[Event],
    scope: MemoryScope,
) -> Vec<(Event, ParsedSharedMemory)> {
    let mut by_author_d: BTreeMap<(String, String), Vec<(Event, ParsedSharedMemory)>> =
        BTreeMap::new();
    for ev in events {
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

    let mut live_heads = Vec::new();
    for (_key, members) in by_author_d {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((ev, parsed)) = members.into_iter().find(|(e, _)| e.id == head.id) else {
            continue;
        };
        if !parsed.body.is_tombstone() && !parsed.body.entries.is_empty() {
            live_heads.push((ev, parsed));
        }
    }
    live_heads
}

/// Fetch `kind:30182` events for `scope` (optionally filtered to one author and/or `#e` source IDs).
async fn fetch_scope_memory_events(
    client: &BuzzClient,
    scope: MemoryScope,
    author: Option<&PublicKey>,
    cited_e_ids: Option<&[String]>,
) -> Result<Vec<Event>, CliError> {
    let mut filter = serde_json::json!({
        "kinds": [KIND_SHARED_MEMORY],
        "consistency": "strong",
    });
    if let MemoryScope::Channel { channel_id } = scope {
        filter["#h"] = serde_json::json!([channel_id.to_string()]);
    }
    if let Some(pk) = author {
        filter["authors"] = serde_json::json!([pk.to_hex()]);
    }
    if let Some(ids) = cited_e_ids.filter(|ids| !ids.is_empty()) {
        filter["#e"] = serde_json::json!(ids);
    }

    let values = client
        .query_paginated(filter, MAX_SHARED_MEMORY_FETCH)
        .await?;
    Ok(decode_value_events(values))
}

/// Select the winning NIP-33 head per `(author, d_tag)` within `scope`,
/// returning `(live_heads, prior_ts_by_slug)` for `author_filter`.
fn select_author_heads_in_scope(
    events: Vec<Event>,
    scope: MemoryScope,
    author: &PublicKey,
) -> (Vec<(Event, ParsedSharedMemory)>, HashMap<String, u64>) {
    let mut by_d: HashMap<String, Vec<(Event, ParsedSharedMemory)>> = HashMap::new();
    for ev in events {
        if ev.pubkey != *author || ev.verify().is_err() {
            continue;
        }
        let Ok(parsed) = parse_and_validate_event(&ev) else {
            continue;
        };
        if parsed.body.scope != scope {
            continue;
        }
        by_d.entry(parsed.d_tag()).or_default().push((ev, parsed));
    }

    let mut live_heads = Vec::new();
    let mut prior_ts = HashMap::new();
    for (_d, members) in by_d {
        let Some(head) = select_head(members.iter().map(|(e, _)| e.clone())) else {
            continue;
        };
        let Some((ev, parsed)) = members.into_iter().find(|(e, _)| e.id == head.id) else {
            continue;
        };
        prior_ts.insert(parsed.body.slug.clone(), ev.created_at.as_secs());
        if !parsed.body.is_tombstone() {
            live_heads.push((ev, parsed));
        }
    }
    (live_heads, prior_ts)
}

type LatestEditMap = HashMap<String, (u64, String, String)>;

struct PendingTranscriptTurn {
    created_at: u64,
    thread_root: String,
    source: SourceRef,
    stop_reason: String,
    repos: Vec<String>,
    snippets: Vec<String>,
}

struct CitedSourceInspection {
    invalidated_ids: HashSet<String>,
    latest_edits: LatestEditMap,
    verified_sources: HashMap<String, VerifiedSourceInfo>,
}

/// Inspect all cited source IDs on `live_heads` against the relay:
/// - Queries `{ids, consistency: "strong", limit}` WITHOUT restricting `"kinds"`,
///   then verifies NIP-01 signatures, `is_citable_source_kind(&ev)`, and
///   `actual_ch = extract_event_channel(&ev)` (failing closed on malformed/multi `h` tags).
/// - Fetches verified `kind:39000` metadata (strong consistency) for every live
///   event's actual `h` channel missing from `channels`, and enforces
///   `source_allowed_for_scope(scope, actual_ch, channels)` even when
///   `SourceRef.channel_id` was omitted (`None`).
/// - Captures verified `(author, actual_ch)` per live source event so mismatched
///   `SourceRef.author` or `SourceRef.channel_id` citations are stripped fail-closed.
/// - Queries `kind:5` NIP-09 deletions and `kind:40003` edits verified against
///   each live event's authoritative signer pubkey.
async fn inspect_cited_source_status(
    client: &BuzzClient,
    scope: MemoryScope,
    live_heads: &[(Event, ParsedSharedMemory)],
    extra_invalidated: &HashSet<String>,
    channels: &mut HashMap<Uuid, ChannelMetadata>,
) -> Result<CitedSourceInspection, CliError> {
    let mut cited_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cited_refs_by_id: HashMap<String, Vec<SourceRef>> = HashMap::new();
    for (_, parsed) in live_heads {
        for entry in &parsed.body.entries {
            for src in &entry.sources {
                if seen.insert(src.event_id.clone()) {
                    cited_ids.push(src.event_id.clone());
                }
                cited_refs_by_id
                    .entry(src.event_id.clone())
                    .or_default()
                    .push(src.clone());
            }
        }
    }

    let mut invalidated = extra_invalidated.clone();
    let mut all_edits: Vec<Event> = Vec::new();
    let mut verified_authors: HashMap<String, String> = HashMap::new();
    let mut verified_sources: HashMap<String, VerifiedSourceInfo> = HashMap::new();
    let mut missing_actual_channels: Vec<Uuid> = Vec::new();
    let mut seen_missing_ch: HashSet<Uuid> = HashSet::new();

    for chunk in cited_ids.chunks(SOURCE_LIVENESS_CHUNK) {
        // 1. Authoritative kindless liveness check on cited source event IDs.
        let live_filter = serde_json::json!({
            "ids": chunk,
            "consistency": "strong",
            "limit": chunk.len(),
        });
        let raw_live = client.query(&live_filter).await?;
        let live_events = parse_events(&raw_live)?;
        let mut live_set: HashSet<String> = HashSet::new();
        for ev in live_events {
            if ev.verify().is_err() || !is_citable_source_kind(&ev) {
                continue;
            }
            let Ok(actual_ch) = extract_event_channel(&ev) else {
                // Malformed, non-canonical, or multi `h` tag: fail closed as invalid.
                continue;
            };
            let id = ev.id.to_hex();
            let author = ev.pubkey.to_hex();
            if let Some(cid) =
                actual_ch.filter(|cid| !channels.contains_key(cid) && seen_missing_ch.insert(*cid))
            {
                missing_actual_channels.push(cid);
            }
            verified_authors.insert(id.clone(), author.clone());
            verified_sources.insert(
                id.clone(),
                VerifiedSourceInfo {
                    author,
                    channel_id: actual_ch,
                },
            );
            live_set.insert(id);
        }
        for id in chunk {
            if !live_set.contains(id) {
                invalidated.insert(id.clone());
            }
        }

        // 2. NIP-09 deletions targeting cited source IDs (author-verified against live event).
        let del_filter = serde_json::json!({
            "kinds": [KIND_DELETION],
            "#e": chunk,
            "consistency": "strong",
            "limit": 500,
        });
        let raw_del = client.query(&del_filter).await?;
        let del_events = parse_events(&raw_del)?;
        invalidated.extend(extract_authorized_deleted_event_ids(
            &del_events,
            &verified_authors,
        ));

        // 3. Message edits (`kind:40003`) targeting cited source IDs.
        let edit_filter = serde_json::json!({
            "kinds": [KIND_STREAM_MESSAGE_EDIT],
            "#e": chunk,
            "consistency": "strong",
            "limit": 500,
        });
        let raw_edits = client.query(&edit_filter).await?;
        all_edits.extend(parse_events(&raw_edits)?);
    }

    // 4. Fetch strong-consistency metadata for any live event's actual `h` channel
    //    missing from `channels`, then enforce trust-scope eligibility on `actual_ch`
    //    even when `SourceRef.channel_id` was `None`.
    if !missing_actual_channels.is_empty() {
        fetch_channels_by_ids(client, &missing_actual_channels, channels).await?;
    }
    for (id, info) in &verified_sources {
        if !source_allowed_for_scope(scope, info.channel_id, channels) {
            invalidated.insert(id.clone());
            continue;
        }
        // If every citation to `id` disagrees with the live event's author or channel_id,
        // mark `id` invalidated at the inspection level too (per-SourceRef mismatches
        // among mixed heads are also enforced via `verified_sources`).
        let any_matching_ref = cited_refs_by_id.get(id).is_some_and(|refs| {
            refs.iter().any(|src| {
                src.author == info.author
                    && src.channel_id.is_none_or(|c| Some(c) == info.channel_id)
            })
        });
        if !any_matching_ref {
            invalidated.insert(id.clone());
        }
    }

    let latest_edits = extract_authorized_latest_edits(&all_edits, &verified_authors);
    Ok(CitedSourceInspection {
        invalidated_ids: invalidated,
        latest_edits,
        verified_sources,
    })
}

/// Fetch and decrypt `NIP-AT` transcripts (`kind:44201`) for `transcript_agents`
/// inside `channel_id`, anchoring every extracted summary strictly to a live
/// citable `kind:9` event in the same thread and channel (never citing `kind:44201`).
async fn fetch_anchored_transcript_inputs(
    client: &BuzzClient,
    channel_id: Uuid,
    since: u64,
    transcript_agents: &[PublicKey],
    citable_thread_anchors: &HashMap<String, SourceRef>,
) -> Result<Vec<LearnerInput>, CliError> {
    if transcript_agents.is_empty() || citable_thread_anchors.is_empty() {
        return Ok(Vec::new());
    }

    let agent_map: HashMap<String, PublicKey> = transcript_agents
        .iter()
        .map(|pk| (pk.to_hex(), *pk))
        .collect();
    let authors: Vec<String> = agent_map.keys().cloned().collect();
    let reader_hex = client.keys().public_key().to_hex();

    let filter = serde_json::json!({
        "kinds": [KIND_AGENT_SESSION_TRANSCRIPT],
        "authors": authors,
        "#p": [reader_hex],
        "#h": [channel_id.to_string()],
        "since": since,
        "consistency": "strong",
    });
    let parts = decode_value_events(
        client
            .query_paginated(filter, MAX_TRANSCRIPT_PARTS_PER_CHANNEL)
            .await?,
    );

    // Group decrypted parts by `(agent_hex, turn_id)`.
    let mut turns: HashMap<(String, String), PendingTranscriptTurn> = HashMap::new();
    for part in &parts {
        let agent_hex = part.pubkey.to_hex();
        let Some(agent_pk) = agent_map.get(&agent_hex) else {
            continue;
        };
        let Ok((envelope, payload)) = open_agent_session_transcript(client.keys(), agent_pk, part)
        else {
            continue;
        };
        if envelope.channel != channel_id {
            continue;
        }
        let thread_root = envelope.thread_root.to_hex();
        // Fail closed: skip any transcript whose thread has no live citable channel event.
        let Some(anchor_source) = citable_thread_anchors.get(&thread_root) else {
            continue;
        };

        let entry = turns
            .entry((agent_hex, payload.turn_id.clone()))
            .or_insert_with(|| PendingTranscriptTurn {
                created_at: part.created_at.as_secs(),
                thread_root: thread_root.clone(),
                source: anchor_source.clone(),
                stop_reason: payload.stop_reason.clone(),
                repos: payload.workspace.iter().map(|w| w.repo.clone()).collect(),
                snippets: Vec::new(),
            });
        entry.created_at = entry.created_at.max(part.created_at.as_secs());
        for upd in &payload.updates {
            if entry.snippets.len() >= 8 {
                break;
            }
            if let Some(excerpt) = extract_transcript_update_summary(upd) {
                entry.snippets.push(excerpt);
            }
        }
    }

    let mut out = Vec::new();
    for ((agent_hex, turn_id), pending) in turns {
        let text = if pending.snippets.is_empty() {
            format!(
                "Agent turn {turn_id} ended with stop_reason={}.",
                pending.stop_reason
            )
        } else {
            pending.snippets.join(" ")
        };
        out.push(LearnerInput {
            source: pending.source,
            created_at: pending.created_at,
            text,
            kind: LearnerInputKind::TranscriptSummary {
                turn_id,
                agent_pubkey: agent_hex,
                thread_root: pending.thread_root,
                stop_reason: pending.stop_reason,
                repos: pending.repos,
            },
            is_workflow_dispatch: false,
            target_pubkey: None,
        });
    }
    Ok(out)
}

fn extract_transcript_update_summary(upd: &serde_json::Value) -> Option<String> {
    let kind = upd.get("sessionUpdate").and_then(|v| v.as_str())?;
    match kind {
        "tool_call_update" => {
            let status = upd.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status == "failed" || status == "error" {
                let title = upd.get("title").and_then(|v| v.as_str()).unwrap_or("tool");
                let raw = upd
                    .get("rawOutput")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let snippet: String = raw.chars().take(240).collect();
                return Some(format!("Pitfall: tool {title} failed: {snippet}"));
            }
            None
        }
        "agent_message_chunk" => {
            let text = upd
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .trim();
            if text.is_empty() {
                None
            } else {
                Some(text.chars().take(400).collect())
            }
        }
        _ => None,
    }
}

async fn publish_planned_writes(
    client: &BuzzClient,
    writes: &[PlannedWrite],
) -> Result<usize, CliError> {
    let mut published = 0usize;
    for write in writes {
        let event = build_shared_memory_event(client.keys(), &write.body, write.created_at)
            .map_err(map_shared_memory_err)?;
        submit_shared_memory(client, event).await?;
        published += 1;
    }
    Ok(published)
}

/// `buzz mem shared learn` — execute one per-trust-scope Learner pass.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_learn(
    client: &BuzzClient,
    workspace: bool,
    channel: Option<Uuid>,
    window_hours: u64,
    include_transcripts: bool,
    transcript_agent_flags: &[String],
    limit: u32,
    dry_run: bool,
    json: bool,
) -> Result<(), CliError> {
    let scope = resolve_explicit_scope(workspace, channel)?;
    if !(1..=720).contains(&window_hours) {
        return Err(CliError::Usage(
            "--window-hours must be between 1 and 720".into(),
        ));
    }
    let per_channel_limit = limit.clamp(1, MAX_CHANNEL_EVENTS_CAP);

    let mut transcript_agents = Vec::with_capacity(transcript_agent_flags.len());
    for raw in transcript_agent_flags {
        transcript_agents.push(parse_pubkey_flag("--transcript-agent", raw)?);
    }

    let mut channels = fetch_verified_channels(client, scope).await?;
    let mut allowed_channels = validate_learner_scope(scope, &channels).map_err(map_learner_err)?;
    allowed_channels.truncate(MAX_WORKSPACE_CHANNELS);

    let now = now_secs();
    let since = now.saturating_sub(window_hours.saturating_mul(3600));
    let my_pk = client.keys().public_key();

    // 1. Fetch existing heads authored by this key in `scope` and reconcile withdrawals first.
    let existing_events = fetch_scope_memory_events(client, scope, Some(&my_pk), None).await?;
    let (live_heads, prior_ts) = select_author_heads_in_scope(existing_events, scope, &my_pk);

    // Fetch metadata for any cross-cited channels (e.g. Channel(X) citing a public workspace channel).
    fetch_missing_cited_channels(
        client,
        live_heads.iter().map(|(_, p)| &p.body),
        &mut channels,
    )
    .await?;

    let empty_set = HashSet::new();
    let inspection =
        inspect_cited_source_status(client, scope, &live_heads, &empty_set, &mut channels).await?;
    let withdrawal_plan = plan_cascading_withdrawals_with_sources(
        scope,
        &live_heads,
        &inspection.invalidated_ids,
        &inspection.latest_edits,
        Some(&channels),
        Some(&inspection.verified_sources),
        now,
    );

    // Seed working document map with current live heads, then overlay withdrawals.
    let mut original_docs: BTreeMap<String, SharedMemoryBody> = BTreeMap::new();
    let mut working_docs: BTreeMap<String, SharedMemoryBody> = BTreeMap::new();
    for (_, parsed) in &live_heads {
        original_docs.insert(parsed.body.slug.clone(), parsed.body.clone());
        working_docs.insert(parsed.body.slug.clone(), parsed.body.clone());
    }
    for w in &withdrawal_plan.writes {
        working_docs.insert(w.slug.clone(), w.body.clone());
    }

    // 2. Collect verified inputs ONLY from `allowed_channels` in this trust scope.
    let agent_hexes: HashSet<String> = transcript_agents.iter().map(PublicKey::to_hex).collect();
    let mut inputs: Vec<LearnerInput> = Vec::new();

    for &cid in &allowed_channels {
        if !input_channel_allowed_for_learner_scope(scope, Some(cid), &channels) {
            continue;
        }
        let msg_filter = serde_json::json!({
            "kinds": LEARNABLE_CHANNEL_KINDS,
            "#h": [cid.to_string()],
            "since": since,
            "consistency": "strong",
        });
        let msg_events = decode_value_events(
            client
                .query_paginated(msg_filter, per_channel_limit)
                .await?,
        );
        let msg_authors: HashMap<String, String> = msg_events
            .iter()
            .filter(|ev| ev.verify().is_ok())
            .map(|ev| (ev.id.to_hex(), ev.pubkey.to_hex()))
            .collect();

        let edit_filter = serde_json::json!({
            "kinds": [KIND_STREAM_MESSAGE_EDIT],
            "#h": [cid.to_string()],
            "since": since,
            "consistency": "strong",
        });
        let edit_events = decode_value_events(
            client
                .query_paginated(edit_filter, per_channel_limit)
                .await?,
        );
        let latest_edits = extract_authorized_latest_edits(&edit_events, &msg_authors);

        let del_filter = serde_json::json!({
            "kinds": [KIND_DELETION],
            "since": since,
            "consistency": "strong",
        });
        let del_events = decode_value_events(
            client
                .query_paginated(del_filter, per_channel_limit)
                .await?,
        );
        let mut deleted_ids = extract_authorized_deleted_event_ids(&del_events, &msg_authors);
        deleted_ids.extend(inspection.invalidated_ids.iter().cloned());

        // Track one verified live citable channel message per thread root for NIP-AT anchoring.
        let mut thread_anchors: HashMap<String, SourceRef> = HashMap::new();
        for ev in &msg_events {
            if let Some(input) =
                classify_channel_event(ev, &agent_hexes, &latest_edits, &deleted_ids)
            {
                // Fail closed: event MUST carry the exact channel UUID currently being scanned.
                if input.source.channel_id != Some(cid)
                    || !input_channel_allowed_for_learner_scope(
                        scope,
                        input.source.channel_id,
                        &channels,
                    )
                {
                    continue;
                }
                let root = parse_thread_markers(&ev.tags)
                    .resolve()
                    .map(|(r, _)| r)
                    .unwrap_or_else(|| ev.id.to_hex());
                thread_anchors
                    .entry(root)
                    .or_insert_with(|| input.source.clone());
                inputs.push(input);
            }
        }

        if include_transcripts && !transcript_agents.is_empty() {
            let transcript_inputs = fetch_anchored_transcript_inputs(
                client,
                cid,
                since,
                &transcript_agents,
                &thread_anchors,
            )
            .await?;
            inputs.extend(transcript_inputs);
        }
    }

    // 3. Filter low-signal chatter & distill high-signal candidates.
    let batch = distill_batch(&inputs, &DistillConfig::default());

    // 4. Apply repeat-correction rewrite/relocation and upserts.
    let repeat_cfg = RepeatCorrectionConfig::default();
    let mut applications = Vec::with_capacity(batch.signals.len());
    let mut relocated_deps: HashMap<String, Vec<String>> = HashMap::new();
    for sig in &batch.signals {
        let app =
            apply_signal_with_repeat_detection(&mut working_docs, sig, scope, &repeat_cfg, now);
        if let SignalApplication::Relocated {
            ref from_slug,
            ref to_slug,
            ..
        } = app
        {
            relocated_deps
                .entry(from_slug.clone())
                .or_default()
                .push(to_slug.clone());
        }
        applications.push(app);
    }

    // 5. Diff working_docs against original_docs; order live updates before tombstones,
    //    and NEVER emit a tombstone if a relocated replacement live write failed validation.
    let mut live_writes = Vec::new();
    let mut pending_tombstones = Vec::new();
    let mut failed_live_slugs: HashSet<String> = HashSet::new();
    for (slug, body) in working_docs {
        if original_docs.get(&slug) == Some(&body) {
            continue;
        }
        let is_tombstone = body.is_tombstone();
        if body.to_json_string().is_err() {
            if !is_tombstone {
                failed_live_slugs.insert(slug);
            }
            continue;
        }
        let created_at = monotonic_created_at(now, prior_ts.get(&slug).copied());
        let planned = PlannedWrite {
            slug,
            body,
            created_at,
            is_tombstone,
        };
        if is_tombstone {
            pending_tombstones.push(planned);
        } else {
            live_writes.push(planned);
        }
    }
    let tombstone_writes: Vec<PlannedWrite> = pending_tombstones
        .into_iter()
        .filter(|w| {
            relocated_deps
                .get(&w.slug)
                .is_none_or(|targets| targets.iter().all(|t| !failed_live_slugs.contains(t)))
        })
        .collect();
    let mut all_writes = Vec::with_capacity(live_writes.len() + tombstone_writes.len());
    all_writes.extend(live_writes);
    all_writes.extend(tombstone_writes);

    let published_writes = if dry_run {
        0
    } else {
        publish_planned_writes(client, &all_writes).await?
    };

    let report = LearnReport {
        scope: scope_display(scope),
        dry_run,
        channels_scanned: allowed_channels.iter().map(Uuid::to_string).collect(),
        total_inputs: batch.total_inputs,
        chatter_dropped: batch.dropped_count,
        drop_reasons: batch.drop_reasons,
        signals_distilled: batch.signals.len(),
        applications,
        withdrawn_entries: withdrawal_plan.withdrawn_entries,
        tombstoned_slugs: withdrawal_plan.tombstoned_slugs,
        planned_writes: all_writes.len(),
        published_writes,
    };

    if json {
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else {
        eprintln!(
            "learn {} ({}): scanned {} channel(s), inputs={}, dropped={}, distilled={}, writes={}/{}",
            report.scope,
            if dry_run { "dry-run" } else { "applied" },
            report.channels_scanned.len(),
            report.total_inputs,
            report.chatter_dropped,
            report.signals_distilled,
            report.published_writes,
            report.planned_writes,
        );
    }
    Ok(())
}

/// `buzz mem shared reconcile` — cascading withdrawal for NIP-09 deletions & source edits.
pub async fn cmd_reconcile(
    client: &BuzzClient,
    workspace: bool,
    channel: Option<Uuid>,
    raw_sources: &[String],
    dry_run: bool,
    json: bool,
) -> Result<(), CliError> {
    let scope = resolve_explicit_scope(workspace, channel)?;
    let mut channels = fetch_verified_channels(client, scope).await?;
    let _ = validate_learner_scope(scope, &channels).map_err(map_learner_err)?;

    let mut explicit_sources = Vec::with_capacity(raw_sources.len());
    for raw in raw_sources {
        explicit_sources.push(parse_event_id_flag("--source", raw)?);
    }
    let explicit_set: HashSet<String> = explicit_sources.iter().cloned().collect();

    let my_pk = client.keys().public_key();
    let e_filter = (!explicit_sources.is_empty()).then_some(explicit_sources.as_slice());
    let head_events = fetch_scope_memory_events(client, scope, Some(&my_pk), e_filter).await?;
    let (live_heads, _) = select_author_heads_in_scope(head_events, scope, &my_pk);

    fetch_missing_cited_channels(
        client,
        live_heads.iter().map(|(_, p)| &p.body),
        &mut channels,
    )
    .await?;

    let inspection =
        inspect_cited_source_status(client, scope, &live_heads, &explicit_set, &mut channels)
            .await?;
    let plan = plan_cascading_withdrawals_with_sources(
        scope,
        &live_heads,
        &inspection.invalidated_ids,
        &inspection.latest_edits,
        Some(&channels),
        Some(&inspection.verified_sources),
        now_secs(),
    );

    let published_writes = if dry_run {
        0
    } else {
        publish_planned_writes(client, &plan.writes).await?
    };

    let report = ReconcileReport {
        scope: scope_display(scope),
        dry_run,
        heads_inspected: live_heads.len(),
        invalidated_sources: inspection.invalidated_ids.len(),
        stripped_source_citations: plan.stripped_source_citations,
        withdrawn_entries: plan.withdrawn_entries,
        tombstoned_slugs: plan.tombstoned_slugs,
        planned_writes: plan.writes.len(),
        published_writes,
    };

    if json {
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else {
        eprintln!(
            "reconcile {} ({}): heads={}, invalidated_sources={}, withdrawn_entries={}, tombstoned={}, writes={}/{}",
            report.scope,
            if dry_run { "dry-run" } else { "applied" },
            report.heads_inspected,
            report.invalidated_sources,
            report.withdrawn_entries.len(),
            report.tombstoned_slugs.len(),
            report.published_writes,
            report.planned_writes,
        );
    }
    Ok(())
}

/// `buzz mem shared consolidate` — nightly cross-agent consolidation within one scope.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_consolidate(
    client: &BuzzClient,
    workspace: bool,
    channel: Option<Uuid>,
    max_entries: usize,
    max_bytes: usize,
    inferred_ttl_days: u64,
    observed_ttl_days: u64,
    stated_ttl_days: u64,
    dry_run: bool,
    json: bool,
) -> Result<(), CliError> {
    let scope = resolve_explicit_scope(workspace, channel)?;
    let mut channels = fetch_verified_channels(client, scope).await?;
    let _ = validate_learner_scope(scope, &channels).map_err(map_learner_err)?;

    let events = fetch_scope_memory_events(client, scope, None, None).await?;
    // Verify cited source liveness, deletions, edits, and cross-cited channel
    // metadata across ALL agents' live heads before merging foreign entries!
    let all_live_heads = select_all_live_heads_in_scope(&events, scope);
    fetch_missing_cited_channels(
        client,
        all_live_heads.iter().map(|(_, p)| &p.body),
        &mut channels,
    )
    .await?;
    let empty_set = HashSet::new();
    let inspection =
        inspect_cited_source_status(client, scope, &all_live_heads, &empty_set, &mut channels)
            .await?;

    let cfg = ConsolidationConfig {
        max_entries_per_skill: max_entries.max(2),
        max_bytes_per_skill: max_bytes.max(1024),
        inferred_max_age_secs: inferred_ttl_days.saturating_mul(86_400),
        observed_max_age_secs: observed_ttl_days.saturating_mul(86_400),
        stated_max_age_secs: stated_ttl_days.saturating_mul(86_400),
        ..ConsolidationConfig::default()
    };

    let policy = ConsolidationSourcePolicy {
        invalidated_ids: &inspection.invalidated_ids,
        latest_edits: &inspection.latest_edits,
        channels: Some(&channels),
        verified_sources: Some(&inspection.verified_sources),
    };
    let my_pk_hex = client.keys().public_key().to_hex();
    let plan =
        consolidate_scope_with_policy(scope, &events, &my_pk_hex, &cfg, Some(&policy), now_secs());

    let published_writes = if dry_run {
        0
    } else {
        publish_planned_writes(client, &plan.writes).await?
    };

    let report = ConsolidateReport {
        scope: scope_display(scope),
        dry_run,
        input_heads: plan.input_heads,
        merged_slugs: plan.merged_slugs,
        split_slugs: plan.split_slugs,
        retired_entries: plan.retired_entries,
        skipped_foreign_tombstones: plan.skipped_foreign_tombstones,
        planned_writes: plan.writes.len(),
        published_writes,
    };

    if json {
        println!("{}", serde_json::to_string(&report).unwrap_or_default());
    } else {
        eprintln!(
            "consolidate {} ({}): heads={}, merged={}, split={}, retired={}, writes={}/{}",
            report.scope,
            if dry_run { "dry-run" } else { "applied" },
            report.input_heads,
            report.merged_slugs.len(),
            report.split_slugs.len(),
            report.retired_entries.len(),
            report.published_writes,
            report.planned_writes,
        );
    }
    Ok(())
}

fn extract_workflow_name_from_content(content: &str) -> Option<String> {
    if let Some(name) = serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|val| {
            val.get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
    {
        return Some(name);
    }
    for line in content.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some(rest) = line.strip_prefix("name:") else {
            continue;
        };
        let raw = rest.trim();
        let unquoted = if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
            raw[1..raw.len() - 1].replace("''", "'")
        } else if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
            raw[1..raw.len() - 1].to_string()
        } else {
            raw.to_string()
        };
        if !unquoted.is_empty() {
            return Some(unquoted);
        }
    }
    None
}

async fn find_existing_workflow_for_update(
    client: &BuzzClient,
    target_channel: Uuid,
    expected_name: &str,
) -> Result<Option<(Uuid, String)>, CliError> {
    let my_pk = client.keys().public_key();
    let filter = serde_json::json!({
        "kinds": [KIND_WORKFLOW_DEF],
        "#h": [target_channel.to_string()],
        "authors": [my_pk.to_hex()],
        "consistency": "strong",
    });
    let events = decode_value_events(client.query_all_bounded(filter, 500).await?);

    let mut by_d: BTreeMap<Uuid, Vec<Event>> = BTreeMap::new();
    for ev in events {
        if ev.pubkey != my_pk || ev.verify().is_err() {
            continue;
        }
        let d_uuid = ev.tags.iter().find_map(|t| {
            let [k, v, ..] = t.as_slice() else {
                return None;
            };
            (k == "d")
                .then(|| Uuid::parse_str(v).ok().filter(|u| u.to_string() == *v))
                .flatten()
        });
        if let Some(wf_uuid) = d_uuid {
            by_d.entry(wf_uuid).or_default().push(ev);
        }
    }

    let mut best: Option<(u64, String, Uuid)> = None;
    for (wf_uuid, members) in by_d {
        let Some(head) = select_head(members) else {
            continue;
        };
        if extract_workflow_name_from_content(&head.content).as_deref() != Some(expected_name) {
            continue;
        }
        let ts = head.created_at.as_secs();
        let rev = head.id.to_hex();
        let replace = match &best {
            None => true,
            Some((prev_ts, prev_rev, _)) => ts > *prev_ts || (ts == *prev_ts && rev < *prev_rev),
        };
        if replace {
            best = Some((ts, rev, wf_uuid));
        }
    }
    Ok(best.map(|(_, rev, wf_uuid)| (wf_uuid, rev)))
}

/// `buzz mem shared workflow` — render or idempotently install a `kind:30620` scheduled workflow.
#[allow(clippy::too_many_arguments)]
pub async fn cmd_workflow(
    client: &BuzzClient,
    mode: WorkflowModeArg,
    workspace: bool,
    channel: Option<Uuid>,
    agent: &str,
    cron: Option<&str>,
    window_hours: u64,
    include_transcripts: bool,
    transcript_agent_flags: &[String],
    workflow_channel: Option<Uuid>,
    install: bool,
) -> Result<(), CliError> {
    let scope = resolve_explicit_scope(workspace, channel)?;
    let mut spec = LearnerWorkflowSpec::with_defaults(mode.into(), scope, agent);
    if let Some(expr) = cron {
        spec.cron = expr.to_string();
    }
    spec.window_hours = window_hours;
    spec.include_transcripts = include_transcripts;
    for raw in transcript_agent_flags {
        spec.transcript_agents
            .push(parse_pubkey_flag("--transcript-agent", raw)?.to_hex());
    }

    let yaml = build_scheduled_workflow_yaml(&spec).map_err(map_learner_err)?;

    if !install {
        print!("{yaml}");
        return Ok(());
    }

    // Enforce strict trust-scope placement when installing a kind:30620 workflow.
    let target_channel = match scope {
        MemoryScope::Channel { channel_id } => {
            if let Some(wf_ch) = workflow_channel.filter(|&wf_ch| wf_ch != channel_id) {
                return Err(CliError::Usage(format!(
                    "restricted-channel workflow for {channel_id} must be installed inside that same channel (got --workflow-channel {wf_ch})"
                )));
            }
            channel_id
        }
        MemoryScope::Workspace => workflow_channel.ok_or_else(|| {
            CliError::Usage(
                "--workflow-channel <uuid> is required with --install --workspace".into(),
            )
        })?,
    };

    // Fail closed: verify the workflow destination channel is non-DM, non-system, non-archived,
    // AND for workspace schedules MUST be an open, listed public workspace channel!
    let target_scope = MemoryScope::Channel {
        channel_id: target_channel,
    };
    let channels = fetch_verified_channels(client, target_scope).await?;
    let _ = validate_learner_scope(target_scope, &channels).map_err(map_learner_err)?;
    if scope == MemoryScope::Workspace {
        let is_public = channels
            .get(&target_channel)
            .is_some_and(|m| m.is_public_workspace_channel() && !m.archived);
        if !is_public {
            return Err(CliError::Usage(format!(
                "--workflow-channel {target_channel} must be an open, listed, non-archived public workspace channel for --workspace schedules"
            )));
        }
    }

    // Idempotent install: update matching existing workflow by name if present, else create.
    let expected_name = spec.workflow_name();
    let (workflow_id, builder) = if let Some((existing_id, expected_revision)) =
        find_existing_workflow_for_update(client, target_channel, &expected_name).await?
    {
        (
            existing_id,
            buzz_sdk::build_workflow_update(target_channel, existing_id, &yaml, &expected_revision)
                .map_err(sdk_err)?,
        )
    } else {
        let new_id = Uuid::new_v4();
        (
            new_id,
            buzz_sdk::build_workflow_def(target_channel, new_id, &yaml).map_err(sdk_err)?,
        )
    };
    let event = client.sign_event(builder)?;
    let resp = client.submit_event(event).await?;
    let final_id = extract_relay_response_field(&resp, "workflow_id")
        .unwrap_or_else(|| workflow_id.to_string());
    print_create_response(&resp, "workflow_id", &final_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::{routing::post, Json, Router};
    use buzz_core::shared_memory::{Explicitness, MemoryEntry};
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    fn make_39000(relay: &Keys, cid: Uuid, name: &str, ctype: &str, flags: &[&str]) -> Event {
        let mut tags = vec![
            Tag::parse(["d", &cid.to_string()]).unwrap(),
            Tag::parse(["name", name]).unwrap(),
        ];
        for &f in flags {
            tags.push(Tag::parse([f]).unwrap());
        }
        tags.push(Tag::parse(["t", ctype]).unwrap());
        EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_METADATA as u16), "")
            .tags(tags)
            .sign_with_keys(relay)
            .unwrap()
    }

    fn make_channel_msg(keys: &Keys, cid: Uuid, text: &str, ts: u64) -> Event {
        EventBuilder::new(Kind::Custom(KIND_STREAM_MESSAGE as u16), text)
            .tags([Tag::parse(["h", &cid.to_string()]).unwrap()])
            .custom_created_at(Timestamp::from(ts))
            .sign_with_keys(keys)
            .unwrap()
    }

    #[tokio::test]
    async fn learn_fails_closed_on_dm_channel_without_reading_or_publishing() {
        let relay = Keys::generate();
        let learner = Keys::generate();
        let dm_ch = Uuid::new_v4();
        let dm_meta = make_39000(&relay, dm_ch, "dm", "dm", &["private", "hidden", "closed"]);
        let published = Arc::new(Mutex::new(Vec::<Event>::new()));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let dm_meta = dm_meta.clone();
                    move |Json(filters): Json<serde_json::Value>| {
                        let dm_meta = dm_meta.clone();
                        async move {
                            let kind = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .and_then(|f| f.get("kinds"))
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                Json(serde_json::json!([dm_meta]))
                            } else {
                                panic!("DM learner must fail closed before querying messages");
                            }
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), learner, None, None).unwrap();
        let err = cmd_learn(
            &client,
            false,
            Some(dm_ch),
            24,
            false,
            &[],
            100,
            false,
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
        assert!(published.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn reconcile_queries_by_e_tag_and_publishes_tombstone_for_deleted_source() {
        let relay = Keys::generate();
        let learner = Keys::generate();
        let author = Keys::generate();
        let pub_ch = Uuid::new_v4();

        let pub_meta = make_39000(&relay, pub_ch, "eng", "stream", &["public"]);
        let deleted_src = make_channel_msg(&author, pub_ch, "Always do old step.", 100);
        let deleted_id = deleted_src.id.to_hex();

        let body = SharedMemoryBody::new(
            "skill/deploy-staging",
            "Deploy staging",
            MemoryScope::Workspace,
            vec![MemoryEntry {
                id: "old-step".into(),
                text: "Always do old step.".into(),
                explicitness: Explicitness::Instructed,
                sources: vec![SourceRef {
                    event_id: deleted_id.clone(),
                    author: author.public_key().to_hex(),
                    channel_id: Some(pub_ch),
                }],
                applies_to: None,
                repeat_count: 1,
                updated_at: 100,
            }],
        );
        let head = build_shared_memory_event(&learner, &body, 150).unwrap();

        let saw_e_query = Arc::new(Mutex::new(false));
        let published = Arc::new(Mutex::new(Vec::<Event>::new()));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let pub_meta = pub_meta.clone();
                    let head = head.clone();
                    let deleted_id = deleted_id.clone();
                    let saw_e_query = Arc::clone(&saw_e_query);
                    move |Json(filters): Json<serde_json::Value>| {
                        let pub_meta = pub_meta.clone();
                        let head = head.clone();
                        let deleted_id = deleted_id.clone();
                        let saw_e_query = Arc::clone(&saw_e_query);
                        async move {
                            let f = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .cloned()
                                .unwrap_or_default();
                            let first_kind = f
                                .get("kinds")
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if first_kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                return Json(serde_json::json!([pub_meta]));
                            }
                            if first_kind == Some(KIND_SHARED_MEMORY as u64) {
                                if f.get("#e")
                                    .and_then(|v| v.as_array())
                                    .is_some_and(|arr| arr.iter().any(|x| x == &deleted_id))
                                {
                                    *saw_e_query.lock().unwrap() = true;
                                }
                                return Json(serde_json::json!([head]));
                            }
                            // Liveness / kind:5 / kind:40003 lookups: return empty (deleted!).
                            Json(serde_json::json!([]))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), learner, None, None).unwrap();
        cmd_reconcile(
            &client,
            true,
            None,
            std::slice::from_ref(&deleted_id),
            false,
            true,
        )
        .await
        .unwrap();

        assert!(
            *saw_e_query.lock().unwrap(),
            "reconcile must query affected kind:30182 heads via #e"
        );
        let events = published.lock().unwrap();
        assert_eq!(events.len(), 1);
        let parsed = parse_and_validate_event(&events[0]).unwrap();
        assert!(parsed.body.is_tombstone());
        assert_eq!(parsed.body.slug, "skill/deploy-staging");
        server.abort();
    }

    #[tokio::test]
    async fn workflow_install_rejects_cross_channel_restricted_binding() {
        let learner = Keys::generate();
        let ch_a = Uuid::new_v4();
        let ch_b = Uuid::new_v4();
        let client = BuzzClient::new("http://127.0.0.1:9".into(), learner, None, None).unwrap();

        let err = cmd_workflow(
            &client,
            WorkflowModeArg::Learn,
            false,
            Some(ch_a),
            "Learner",
            None,
            24,
            false,
            &[],
            Some(ch_b),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));

        // --include-transcripts without --transcript-agent must also fail closed.
        let err_tx = cmd_workflow(
            &client,
            WorkflowModeArg::Learn,
            true,
            None,
            "Learner",
            None,
            24,
            true,
            &[],
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_tx, CliError::Usage(_)));
    }

    #[tokio::test]
    async fn reconcile_channel_scope_preserves_valid_public_channel_cross_citation_and_kind1_source(
    ) {
        let relay = Keys::generate();
        let learner = Keys::generate();
        let author = Keys::generate();
        let priv_ch = Uuid::new_v4();
        let pub_ch = Uuid::new_v4();

        let priv_meta = make_39000(&relay, priv_ch, "payments-priv", "stream", &["private"]);
        let pub_meta = make_39000(&relay, pub_ch, "engineering", "stream", &["public"]);
        // Kind 1 (short text note) posted in public workspace channel — valid citable kind
        // outside the 7 channel-scan kinds!
        let pub_note =
            EventBuilder::new(Kind::Custom(1), "Always run DB migrations before deploy.")
                .tags([Tag::parse(["h", &pub_ch.to_string()]).unwrap()])
                .custom_created_at(Timestamp::from(100))
                .sign_with_keys(&author)
                .unwrap();
        let pub_note_id = pub_note.id.to_hex();

        let body = SharedMemoryBody::new(
            "skill/payments-deploy",
            "Payments deploy",
            MemoryScope::Channel {
                channel_id: priv_ch,
            },
            vec![MemoryEntry {
                id: "db-mig".into(),
                text: "Always run DB migrations before deploy.".into(),
                explicitness: Explicitness::Instructed,
                sources: vec![SourceRef {
                    event_id: pub_note_id.clone(),
                    author: author.public_key().to_hex(),
                    channel_id: Some(pub_ch),
                }],
                applies_to: None,
                repeat_count: 1,
                updated_at: 100,
            }],
        );
        let head = build_shared_memory_event(&learner, &body, 150).unwrap();

        let published = Arc::new(Mutex::new(Vec::<Event>::new()));
        let saw_kindless_ids_lookup = Arc::new(Mutex::new(false));
        let saw_pub_meta_fetch = Arc::new(Mutex::new(false));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let priv_meta = priv_meta.clone();
                    let pub_meta = pub_meta.clone();
                    let pub_note = pub_note.clone();
                    let head = head.clone();
                    let priv_str = priv_ch.to_string();
                    let pub_str = pub_ch.to_string();
                    let saw_kindless = Arc::clone(&saw_kindless_ids_lookup);
                    let saw_pub_meta = Arc::clone(&saw_pub_meta_fetch);
                    move |Json(filters): Json<serde_json::Value>| {
                        let priv_meta = priv_meta.clone();
                        let pub_meta = pub_meta.clone();
                        let pub_note = pub_note.clone();
                        let head = head.clone();
                        let priv_str = priv_str.clone();
                        let pub_str = pub_str.clone();
                        let saw_kindless = Arc::clone(&saw_kindless);
                        let saw_pub_meta = Arc::clone(&saw_pub_meta);
                        async move {
                            let f = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .cloned()
                                .unwrap_or_default();
                            if f.get("ids").is_some() {
                                assert!(
                                    f.get("kinds").is_none(),
                                    "liveness ids lookup must not restrict kinds"
                                );
                                assert_eq!(
                                    f.get("consistency").and_then(|v| v.as_str()),
                                    Some("strong")
                                );
                                *saw_kindless.lock().unwrap() = true;
                                return Json(serde_json::json!([pub_note]));
                            }
                            let first_kind = f
                                .get("kinds")
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if first_kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                assert_eq!(
                                    f.get("consistency").and_then(|v| v.as_str()),
                                    Some("strong")
                                );
                                let d_vals: Vec<&str> = f
                                    .get("#d")
                                    .and_then(|v| v.as_array())
                                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                                    .unwrap_or_default();
                                let mut out = Vec::new();
                                if d_vals.contains(&priv_str.as_str()) {
                                    out.push(priv_meta);
                                }
                                if d_vals.contains(&pub_str.as_str()) {
                                    *saw_pub_meta.lock().unwrap() = true;
                                    out.push(pub_meta);
                                }
                                return Json(serde_json::json!(out));
                            }
                            if first_kind == Some(KIND_SHARED_MEMORY as u64) {
                                return Json(serde_json::json!([head]));
                            }
                            Json(serde_json::json!([]))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), learner, None, None).unwrap();
        cmd_reconcile(&client, false, Some(priv_ch), &[], false, true)
            .await
            .unwrap();

        assert!(*saw_kindless_ids_lookup.lock().unwrap());
        assert!(*saw_pub_meta_fetch.lock().unwrap());
        assert!(
            published.lock().unwrap().is_empty(),
            "valid public-channel kind:1 cross-citation must NOT be revoked or tombstoned"
        );
        server.abort();
    }

    #[tokio::test]
    async fn consolidate_strips_deleted_and_secret_foreign_entries_before_publishing() {
        let relay = Keys::generate();
        let consolidator = Keys::generate();
        let foreign_agent = Keys::generate();
        let author = Keys::generate();
        let pub_ch = Uuid::new_v4();

        let pub_meta = make_39000(&relay, pub_ch, "eng", "stream", &["public"]);
        let live_src = make_channel_msg(&author, pub_ch, "Always run cargo fmt before gate.", 100);
        let dead_src = make_channel_msg(&author, pub_ch, "Deleted legacy step.", 101);
        let live_id = live_src.id.to_hex();
        let dead_id = dead_src.id.to_hex();

        let foreign_body = SharedMemoryBody::new(
            "skill/testing-ci",
            "Testing CI",
            MemoryScope::Workspace,
            vec![
                MemoryEntry {
                    id: "keep-live".into(),
                    text: "Always run cargo fmt before gate.".into(),
                    explicitness: Explicitness::Instructed,
                    sources: vec![SourceRef {
                        event_id: live_id.clone(),
                        author: author.public_key().to_hex(),
                        channel_id: Some(pub_ch),
                    }],
                    applies_to: None,
                    repeat_count: 1,
                    updated_at: now_secs(),
                },
                MemoryEntry {
                    id: "drop-dead".into(),
                    text: "Deleted legacy step.".into(),
                    explicitness: Explicitness::Stated,
                    sources: vec![SourceRef {
                        event_id: dead_id.clone(),
                        author: author.public_key().to_hex(),
                        channel_id: Some(pub_ch),
                    }],
                    applies_to: None,
                    repeat_count: 1,
                    updated_at: now_secs(),
                },
                MemoryEntry {
                    id: "drop-secret".into(),
                    text: "Use token ghp_1234567890abcdefghijklmnop for CI.".into(),
                    explicitness: Explicitness::Stated,
                    sources: vec![SourceRef {
                        event_id: live_id.clone(),
                        author: author.public_key().to_hex(),
                        channel_id: Some(pub_ch),
                    }],
                    applies_to: None,
                    repeat_count: 1,
                    updated_at: now_secs(),
                },
            ],
        );
        let foreign_head = build_shared_memory_event(&foreign_agent, &foreign_body, 200).unwrap();

        let published = Arc::new(Mutex::new(Vec::<Event>::new()));
        let app = Router::new()
            .route(
                "/query",
                post({
                    let pub_meta = pub_meta.clone();
                    let foreign_head = foreign_head.clone();
                    let live_src = live_src.clone();
                    move |Json(filters): Json<serde_json::Value>| {
                        let pub_meta = pub_meta.clone();
                        let foreign_head = foreign_head.clone();
                        let live_src = live_src.clone();
                        async move {
                            let f = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .cloned()
                                .unwrap_or_default();
                            if f.get("ids").is_some() {
                                // Only `live_src` exists on relay; `dead_src` is deleted/missing.
                                return Json(serde_json::json!([live_src]));
                            }
                            let first_kind = f
                                .get("kinds")
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if first_kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                return Json(serde_json::json!([pub_meta]));
                            }
                            if first_kind == Some(KIND_SHARED_MEMORY as u64) {
                                return Json(serde_json::json!([foreign_head]));
                            }
                            Json(serde_json::json!([]))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), consolidator, None, None).unwrap();
        cmd_consolidate(&client, true, None, 16, 16384, 14, 30, 90, false, true)
            .await
            .unwrap();

        let events = published.lock().unwrap();
        assert_eq!(events.len(), 1);
        let parsed = parse_and_validate_event(&events[0]).unwrap();
        assert_eq!(parsed.body.entries.len(), 1);
        assert_eq!(parsed.body.entries[0].id, "keep-live");
        server.abort();
    }

    #[tokio::test]
    async fn workflow_install_validates_public_workspace_channel_and_updates_idempotently() {
        let relay = Keys::generate();
        let owner = Keys::generate();
        let priv_ch = Uuid::new_v4();
        let pub_ch = Uuid::new_v4();
        let existing_wf_id = Uuid::new_v4();

        let priv_meta = make_39000(&relay, priv_ch, "private-ops", "stream", &["private"]);
        let pub_meta = make_39000(&relay, pub_ch, "public-ops", "stream", &["public"]);

        let existing_yaml = "name: 'shared-memory-learner-workspace'\nenabled: true\n";
        let existing_wf_ev =
            EventBuilder::new(Kind::Custom(KIND_WORKFLOW_DEF as u16), existing_yaml)
                .tags([
                    Tag::parse(["d", &existing_wf_id.to_string()]).unwrap(),
                    Tag::parse(["h", &pub_ch.to_string()]).unwrap(),
                ])
                .custom_created_at(Timestamp::from(100))
                .sign_with_keys(&owner)
                .unwrap();
        let existing_rev = existing_wf_ev.id.to_hex();

        let published = Arc::new(Mutex::new(Vec::<Event>::new()));
        let app = Router::new()
            .route(
                "/query",
                post({
                    let priv_meta = priv_meta.clone();
                    let pub_meta = pub_meta.clone();
                    let existing_wf_ev = existing_wf_ev.clone();
                    let priv_str = priv_ch.to_string();
                    let pub_str = pub_ch.to_string();
                    move |Json(filters): Json<serde_json::Value>| {
                        let priv_meta = priv_meta.clone();
                        let pub_meta = pub_meta.clone();
                        let existing_wf_ev = existing_wf_ev.clone();
                        let priv_str = priv_str.clone();
                        let pub_str = pub_str.clone();
                        async move {
                            let f = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .cloned()
                                .unwrap_or_default();
                            let first_kind = f
                                .get("kinds")
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if first_kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                let d = f
                                    .get("#d")
                                    .and_then(|v| v.as_array())
                                    .and_then(|a| a.first())
                                    .and_then(|x| x.as_str());
                                if d == Some(priv_str.as_str()) {
                                    return Json(serde_json::json!([priv_meta]));
                                }
                                if d == Some(pub_str.as_str()) {
                                    return Json(serde_json::json!([pub_meta]));
                                }
                            }
                            if first_kind == Some(KIND_WORKFLOW_DEF as u64) {
                                return Json(serde_json::json!([existing_wf_ev]));
                            }
                            Json(serde_json::json!([]))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), owner, None, None).unwrap();

        // 1. Workspace schedule MUST refuse a private workflow channel!
        let err = cmd_workflow(
            &client,
            WorkflowModeArg::Learn,
            true,
            None,
            "Learner",
            None,
            24,
            false,
            &[],
            Some(priv_ch),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
        assert!(published.lock().unwrap().is_empty());

        // 2. Workspace schedule on open public channel idempotently UPDATES existing workflow ID!
        cmd_workflow(
            &client,
            WorkflowModeArg::Learn,
            true,
            None,
            "Learner",
            None,
            24,
            false,
            &[],
            Some(pub_ch),
            true,
        )
        .await
        .unwrap();

        let events = published.lock().unwrap();
        assert_eq!(events.len(), 1);
        let d_tag = events[0].tags.iter().find_map(|t| {
            let [k, v, ..] = t.as_slice() else {
                return None;
            };
            (k == "d").then(|| v.clone())
        });
        let rev_tag = events[0].tags.iter().find_map(|t| {
            let [k, v, ..] = t.as_slice() else {
                return None;
            };
            (k == "expected-revision").then(|| v.clone())
        });
        assert_eq!(d_tag.as_deref(), Some(existing_wf_id.to_string().as_str()));
        assert_eq!(rev_tag.as_deref(), Some(existing_rev.as_str()));
        server.abort();
    }

    #[tokio::test]
    async fn reconcile_and_consolidate_revoke_omitted_channel_id_when_actual_channel_is_private_and_reject_mismatched_refs(
    ) {
        let relay = Keys::generate();
        let owner = Keys::generate();
        let foreign_agent = Keys::generate();
        let author = Keys::generate();
        let wrong_author = Keys::generate();
        let pub_ch = Uuid::new_v4();
        let other_pub_ch = Uuid::new_v4();
        let priv_ch = Uuid::new_v4();

        let pub_meta = make_39000(&relay, pub_ch, "public-eng", "stream", &["public"]);
        let other_pub_meta = make_39000(&relay, other_pub_ch, "public-ops", "stream", &["public"]);
        let priv_meta = make_39000(
            &relay,
            priv_ch,
            "flipped-private",
            "stream",
            &["private", "closed"],
        );

        let pub_msg = make_channel_msg(&author, pub_ch, "Always run cargo fmt before push.", 100);
        let priv_msg = make_channel_msg(
            &author,
            priv_ch,
            "Always keep private channel billing rules isolated.",
            101,
        );
        let pub_msg_id = pub_msg.id.to_hex();
        let priv_msg_id = priv_msg.id.to_hex();

        let make_mixed_body = || {
            SharedMemoryBody::new(
                "skill/ops-acl",
                "Ops ACL",
                MemoryScope::Workspace,
                vec![
                    MemoryEntry {
                        id: "valid-public".into(),
                        text: "Always run cargo fmt before push.".into(),
                        explicitness: Explicitness::Instructed,
                        sources: vec![SourceRef {
                            event_id: pub_msg_id.clone(),
                            author: author.public_key().to_hex(),
                            channel_id: Some(pub_ch),
                        }],
                        applies_to: None,
                        repeat_count: 1,
                        updated_at: now_secs(),
                    },
                    // Omitted `channel_id: None`, but the actual live event carries `["h", priv_ch]`!
                    MemoryEntry {
                        id: "omitted-ch-flipped-private".into(),
                        text: "Always keep private channel billing rules isolated.".into(),
                        explicitness: Explicitness::Instructed,
                        sources: vec![SourceRef {
                            event_id: priv_msg_id.clone(),
                            author: author.public_key().to_hex(),
                            channel_id: None,
                        }],
                        applies_to: None,
                        repeat_count: 1,
                        updated_at: now_secs(),
                    },
                    // Forged author mismatch against live `pub_msg`.
                    MemoryEntry {
                        id: "forged-author".into(),
                        text: "Forged author citation.".into(),
                        explicitness: Explicitness::Stated,
                        sources: vec![SourceRef {
                            event_id: pub_msg_id.clone(),
                            author: wrong_author.public_key().to_hex(),
                            channel_id: Some(pub_ch),
                        }],
                        applies_to: None,
                        repeat_count: 1,
                        updated_at: now_secs(),
                    },
                    // Forged channel_id mismatch against live `pub_msg` (claims other_pub_ch != pub_ch).
                    MemoryEntry {
                        id: "forged-channel".into(),
                        text: "Forged channel citation.".into(),
                        explicitness: Explicitness::Stated,
                        sources: vec![SourceRef {
                            event_id: pub_msg_id.clone(),
                            author: author.public_key().to_hex(),
                            channel_id: Some(other_pub_ch),
                        }],
                        applies_to: None,
                        repeat_count: 1,
                        updated_at: now_secs(),
                    },
                ],
            )
        };

        let owner_head = build_shared_memory_event(&owner, &make_mixed_body(), 150).unwrap();
        let foreign_head =
            build_shared_memory_event(&foreign_agent, &make_mixed_body(), 160).unwrap();

        let published = Arc::new(Mutex::new(Vec::<Event>::new()));
        let saw_priv_meta_lookup = Arc::new(Mutex::new(false));
        let serve_foreign_only = Arc::new(Mutex::new(false));

        let app = Router::new()
            .route(
                "/query",
                post({
                    let pub_meta = pub_meta.clone();
                    let other_pub_meta = other_pub_meta.clone();
                    let priv_meta = priv_meta.clone();
                    let pub_msg = pub_msg.clone();
                    let priv_msg = priv_msg.clone();
                    let owner_head = owner_head.clone();
                    let foreign_head = foreign_head.clone();
                    let priv_str = priv_ch.to_string();
                    let other_pub_str = other_pub_ch.to_string();
                    let saw_priv_meta = Arc::clone(&saw_priv_meta_lookup);
                    let serve_foreign = Arc::clone(&serve_foreign_only);
                    move |Json(filters): Json<serde_json::Value>| {
                        let pub_meta = pub_meta.clone();
                        let other_pub_meta = other_pub_meta.clone();
                        let priv_meta = priv_meta.clone();
                        let pub_msg = pub_msg.clone();
                        let priv_msg = priv_msg.clone();
                        let owner_head = owner_head.clone();
                        let foreign_head = foreign_head.clone();
                        let priv_str = priv_str.clone();
                        let other_pub_str = other_pub_str.clone();
                        let saw_priv_meta = Arc::clone(&saw_priv_meta);
                        let serve_foreign = Arc::clone(&serve_foreign);
                        async move {
                            let f = filters
                                .as_array()
                                .and_then(|a| a.first())
                                .cloned()
                                .unwrap_or_default();
                            if f.get("ids").is_some() {
                                return Json(serde_json::json!([pub_msg, priv_msg]));
                            }
                            let first_kind = f
                                .get("kinds")
                                .and_then(|k| k.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_u64());
                            if first_kind == Some(KIND_NIP29_GROUP_METADATA as u64) {
                                if let Some(d_arr) = f.get("#d").and_then(|v| v.as_array()) {
                                    let d_vals: Vec<&str> =
                                        d_arr.iter().filter_map(|x| x.as_str()).collect();
                                    let mut out = Vec::new();
                                    if d_vals.contains(&priv_str.as_str()) {
                                        *saw_priv_meta.lock().unwrap() = true;
                                        out.push(priv_meta);
                                    }
                                    if d_vals.contains(&other_pub_str.as_str()) {
                                        out.push(other_pub_meta);
                                    }
                                    return Json(serde_json::json!(out));
                                }
                                // Workspace-wide metadata scan only returns currently-public channels;
                                // `priv_ch` is omitted so `inspect_cited_source_status` must fetch it!
                                return Json(serde_json::json!([pub_meta, other_pub_meta]));
                            }
                            if first_kind == Some(KIND_SHARED_MEMORY as u64) {
                                if *serve_foreign.lock().unwrap() {
                                    return Json(serde_json::json!([foreign_head]));
                                }
                                return Json(serde_json::json!([owner_head]));
                            }
                            Json(serde_json::json!([]))
                        }
                    }
                }),
            )
            .route(
                "/events",
                post({
                    let published = Arc::clone(&published);
                    move |Json(ev): Json<Event>| {
                        let published = Arc::clone(&published);
                        async move {
                            published.lock().unwrap().push(ev);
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

        let client = BuzzClient::new(format!("http://{addr}"), owner, None, None).unwrap();

        // 1. `cmd_reconcile` revokes omitted-channel private source + mismatched author/channel refs!
        cmd_reconcile(&client, true, None, &[], false, true)
            .await
            .unwrap();
        assert!(*saw_priv_meta_lookup.lock().unwrap());
        {
            let mut events = published.lock().unwrap();
            assert_eq!(events.len(), 1);
            let parsed = parse_and_validate_event(&events[0]).unwrap();
            assert_eq!(parsed.body.entries.len(), 1);
            assert_eq!(parsed.body.entries[0].id, "valid-public");
            events.clear();
        }

        // 2. `cmd_consolidate` strips the same 3 invalid entries from a foreign agent's head!
        *serve_foreign_only.lock().unwrap() = true;
        cmd_consolidate(&client, true, None, 16, 16384, 14, 30, 90, false, true)
            .await
            .unwrap();
        {
            let events = published.lock().unwrap();
            assert_eq!(events.len(), 1);
            let parsed = parse_and_validate_event(&events[0]).unwrap();
            assert_eq!(parsed.body.entries.len(), 1);
            assert_eq!(parsed.body.entries[0].id, "valid-public");
        }
        server.abort();
    }
}
