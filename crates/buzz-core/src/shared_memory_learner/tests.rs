use std::collections::{BTreeMap, HashMap, HashSet};

use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use uuid::Uuid;

use crate::kind::{
    KIND_AGENT_ENGRAM, KIND_AGENT_SESSION_TRANSCRIPT, KIND_DELETION, KIND_GIFT_WRAP,
    KIND_JOB_ERROR, KIND_NIP29_GROUP_METADATA, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_EDIT,
};
use crate::shared_memory::{
    build_shared_memory_event, parse_and_validate_event, Explicitness, MemoryEntry, MemoryScope,
    SharedMemoryBody, SourceRef,
};

use super::*;

fn hex64(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

fn make_kind_39000(
    relay_keys: &Keys,
    channel_id: Uuid,
    name: &str,
    channel_type: Option<&str>,
    flags: &[&str],
) -> Event {
    let mut tags = vec![
        Tag::parse(["d", &channel_id.to_string()]).unwrap(),
        Tag::parse(["name", name]).unwrap(),
    ];
    for &flag in flags {
        tags.push(Tag::parse([flag]).unwrap());
    }
    if let Some(ct) = channel_type {
        tags.push(Tag::parse(["t", ct]).unwrap());
    }
    EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_METADATA as u16), "")
        .tags(tags)
        .sign_with_keys(relay_keys)
        .unwrap()
}

fn make_msg(keys: &Keys, channel_id: Uuid, content: &str, extra_tags: Vec<Tag>, ts: u64) -> Event {
    let mut tags = vec![Tag::parse(["h", &channel_id.to_string()]).unwrap()];
    tags.extend(extra_tags);
    EventBuilder::new(Kind::Custom(KIND_STREAM_MESSAGE as u16), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(ts))
        .sign_with_keys(keys)
        .unwrap()
}

fn make_source(ch: char, author: &Keys, channel_id: Option<Uuid>) -> SourceRef {
    SourceRef {
        event_id: hex64(ch),
        author: author.public_key().to_hex(),
        channel_id,
    }
}

fn make_entry(
    id: &str,
    text: &str,
    explicitness: Explicitness,
    sources: Vec<SourceRef>,
    applies_to: Option<&str>,
    repeat_count: u32,
    updated_at: u64,
) -> MemoryEntry {
    MemoryEntry {
        id: id.into(),
        text: text.into(),
        explicitness,
        sources,
        applies_to: applies_to.map(str::to_string),
        repeat_count,
        updated_at,
    }
}

// ── 1. Trust-scope isolation & fail-closed channel classification ──────────────

#[test]
fn trust_scope_separates_public_workspace_from_restricted_and_rejects_dms_and_unknowns() {
    let relay = Keys::generate();
    let pub_stream = Uuid::new_v4();
    let pub_forum = Uuid::new_v4();
    let unlisted_open = Uuid::new_v4();
    let private_ch = Uuid::new_v4();
    let other_private_ch = Uuid::new_v4();
    let dm_ch = Uuid::new_v4();
    let sys_ch = Uuid::new_v4();
    let unknown_ch = Uuid::new_v4();
    let ambiguous_ch = Uuid::new_v4();

    let mut channels = HashMap::new();
    for ev in [
        make_kind_39000(
            &relay,
            pub_stream,
            "engineering",
            Some("stream"),
            &["public"],
        ),
        make_kind_39000(&relay, pub_forum, "rfcs", Some("forum"), &["public"]),
        make_kind_39000(
            &relay,
            unlisted_open,
            "hidden-open",
            Some("stream"),
            &["public", "unlisted"],
        ),
        make_kind_39000(
            &relay,
            private_ch,
            "payments-private",
            Some("stream"),
            &["private", "closed"],
        ),
        make_kind_39000(
            &relay,
            other_private_ch,
            "security-private",
            Some("stream"),
            &["private", "closed"],
        ),
        make_kind_39000(
            &relay,
            dm_ch,
            "dm",
            Some("dm"),
            &["private", "hidden", "closed"],
        ),
        make_kind_39000(&relay, sys_ch, "acl", Some("system"), &["public"]),
        make_kind_39000(
            &relay,
            ambiguous_ch,
            "conflict",
            Some("stream"),
            &["public", "private"],
        ),
    ] {
        let meta = ChannelMetadata::from_kind_39000(&ev).unwrap();
        channels.insert(meta.channel_id, meta);
    }

    // Ambiguous `public` + `private` must fail closed as non-open.
    assert!(!channels[&ambiguous_ch].is_open);
    assert!(!channels[&ambiguous_ch].is_public_workspace_channel());

    // Workspace learner reads ONLY open, listed, non-DM, non-system channels.
    let ws_channels = validate_learner_scope(MemoryScope::Workspace, &channels).unwrap();
    let mut expected_ws = vec![pub_stream, pub_forum];
    expected_ws.sort();
    assert_eq!(ws_channels, expected_ws);
    assert!(input_channel_allowed_for_learner_scope(
        MemoryScope::Workspace,
        Some(pub_stream),
        &channels
    ));
    for forbidden in [
        unlisted_open,
        private_ch,
        other_private_ch,
        dm_ch,
        sys_ch,
        unknown_ch,
        ambiguous_ch,
    ] {
        assert!(
            !input_channel_allowed_for_learner_scope(
                MemoryScope::Workspace,
                Some(forbidden),
                &channels
            ),
            "workspace learner must never admit channel {forbidden}"
        );
        assert!(
            !source_allowed_for_scope(MemoryScope::Workspace, Some(forbidden), &channels),
            "workspace provenance must reject channel {forbidden}"
        );
    }

    // Restricted channel learner reads ONLY its own non-DM channel.
    let priv_scope = MemoryScope::Channel {
        channel_id: private_ch,
    };
    assert_eq!(
        validate_learner_scope(priv_scope, &channels).unwrap(),
        vec![private_ch]
    );
    assert!(input_channel_allowed_for_learner_scope(
        priv_scope,
        Some(private_ch),
        &channels
    ));
    // Must NEVER cross-read another private channel, DM, or public channel in a channel learner run.
    for cross in [other_private_ch, dm_ch, sys_ch, pub_stream, unknown_ch] {
        assert!(
            !input_channel_allowed_for_learner_scope(priv_scope, Some(cross), &channels),
            "restricted channel learner must not ingest channel {cross}"
        );
    }

    // DMs, system channels, and unknown channels fail closed on target scope validation.
    for disallowed_target in [dm_ch, sys_ch, unknown_ch] {
        assert!(
            validate_learner_scope(
                MemoryScope::Channel {
                    channel_id: disallowed_target,
                },
                &channels
            )
            .is_err(),
            "scope validation must fail closed for {disallowed_target}"
        );
    }
}

#[test]
fn restricted_kinds_including_nip_at_transcripts_and_dms_are_never_citable_sources() {
    let author = Keys::generate();
    let ch = Uuid::new_v4();

    let regular = make_msg(&author, ch, "Always run migrations first.", vec![], 100);
    assert!(is_citable_source_kind(&regular));

    for restricted_kind in [
        KIND_GIFT_WRAP,
        KIND_AGENT_ENGRAM,
        KIND_AGENT_SESSION_TRANSCRIPT,
    ] {
        let ev = EventBuilder::new(Kind::Custom(restricted_kind as u16), "secret")
            .sign_with_keys(&author)
            .unwrap();
        assert!(
            !is_citable_source_kind(&ev),
            "kind {restricted_kind} must never be cited directly as a NIP-SM source"
        );
    }
}

// ── 2. Chatter filter (~5/6 filtered) & multi-source distillation ────────────

#[test]
fn chatter_filter_drops_five_sixths_noise_and_distills_all_four_streams_with_explicitness() {
    let human = Keys::generate();
    let agent = Keys::generate();
    let ingest = Keys::generate();
    let ch = Uuid::new_v4();
    let cfg = DistillConfig::default();

    let mut agents = HashSet::new();
    agents.insert(agent.public_key().to_hex());
    let no_edits = HashMap::new();
    let no_deletes = HashSet::new();

    // 25 realistic low-signal chatter messages (acks, one-off status updates,
    // routine GitHub/Linear/Slack pings, routine handoffs, workflow trigger, secret).
    let chatter_texts = [
        "thanks!",
        "lgtm",
        "ok",
        "sounds good",
        "on it",
        "done",
        "merged",
        "pushed",
        "gm everyone",
        "brb getting coffee",
        "+1",
        "got it thanks @Learner",
        "running tests now",
        "deploying to staging now",
        "taking a look at that PR",
        "almost done with the rebase",
        "ci is green on main",
        "opened PR #412 for review",
        "waiting on CI before merge",
        "status: in progress on TASK-42",
        "checking the logs right now",
        "re-running the flaky job",
        "just pushed another commit",
        "my token is ghp_1234567890abcdefghijklmnop never share this",
    ];
    let mut inputs: Vec<LearnerInput> = Vec::new();
    for (i, text) in chatter_texts.iter().enumerate() {
        let ev = make_msg(&human, ch, text, vec![], 1_000 + i as u64);
        inputs.push(classify_channel_event(&ev, &agents, &no_edits, &no_deletes).unwrap());
    }
    // Routine GitHub green check_run webhook (25th noise item).
    let green_ci = make_msg(
        &ingest,
        ch,
        "GitHub voltagecloud/ghost-kitchen#407 — check_run.completed by bot\nCI\nsuccess\nAll checks passed",
        vec![
            Tag::parse(["ext-source", "github"]).unwrap(),
            Tag::parse(["ext-action", "check_run.completed"]).unwrap(),
            Tag::parse(["ext-actor", "github-actions"]).unwrap(),
            Tag::parse(["ext-repo", "voltagecloud/ghost-kitchen"]).unwrap(),
            Tag::parse(["ext-conclusion", "success"]).unwrap(),
        ],
        1_100,
    );
    inputs.push(classify_channel_event(&green_ci, &agents, &no_edits, &no_deletes).unwrap());

    // Relay workflow trigger dispatch (26th noise item — must always drop).
    let trigger_msg = make_msg(
        &human,
        ch,
        "@Learner Always run the workspace learner now.",
        vec![Tag::parse(["buzz:workflow", "true"]).unwrap()],
        1_101,
    );
    inputs.push(classify_channel_event(&trigger_msg, &agents, &no_edits, &no_deletes).unwrap());

    // Routine handoff completion (27th noise item).
    let routine_handoff = make_msg(
        &agent,
        ch,
        "Finished the branch and pushed commits.",
        vec![
            Tag::parse(["buzz-task", &hex64('1'), &agent.public_key().to_hex()]).unwrap(),
            Tag::parse(["buzz-parent", &hex64('2')]).unwrap(),
            Tag::parse(["buzz-completion", "1", "reported", "routine"]).unwrap(),
        ],
        1_102,
    );
    inputs.push(classify_channel_event(&routine_handoff, &agents, &no_edits, &no_deletes).unwrap());

    // Routine end_turn NIP-AT transcript (28th noise item).
    inputs.push(LearnerInput {
        source: make_source('9', &agent, Some(ch)),
        created_at: 1_103,
        text: "Completed turn cleanly with 3 read calls.".into(),
        kind: LearnerInputKind::TranscriptSummary {
            turn_id: "turn-ok".into(),
            agent_pubkey: agent.public_key().to_hex(),
            thread_root: hex64('9'),
            stop_reason: "end_turn".into(),
            repos: vec!["voltagecloud/ghost-kitchen".into()],
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    });

    // 5 genuine durable signals across ALL 4 streams + all namespaces & explicitness levels:
    // (1) Instructed shared skill from channel thread:
    let ev_instructed = make_msg(
        &human,
        ch,
        "Always run database migrations with reconcile-schema-after-pgschema.sql before deploying staging pods.",
        vec![],
        2_000,
    );
    inputs.push(classify_channel_event(&ev_instructed, &agents, &no_edits, &no_deletes).unwrap());

    // (2) Stated person profile preference from channel thread:
    let ev_profile = make_msg(
        &human,
        ch,
        "My timezone is America/New_York and I prefer concise bullet summaries before asking for approval.",
        vec![],
        2_001,
    );
    inputs.push(classify_channel_event(&ev_profile, &agents, &no_edits, &no_deletes).unwrap());

    // (3) Observed PR review correction from `buzz-ingest` GitHub webhook:
    let ev_github = make_msg(
        &ingest,
        ch,
        "GitHub voltagecloud/ghost-kitchen#407 — pull_request_review.submitted by alice\nChanges requested: instead of unwrap(), return a typed CliError so the CLI exits cleanly.",
        vec![
            Tag::parse(["ext-source", "github"]).unwrap(),
            Tag::parse(["ext-action", "pull_request_review.submitted"]).unwrap(),
            Tag::parse(["ext-actor", "alice"]).unwrap(),
            Tag::parse(["ext-repo", "voltagecloud/ghost-kitchen"]).unwrap(),
            Tag::parse(["ext-review-state", "changes_requested"]).unwrap(),
        ],
        2_002,
    );
    inputs.push(classify_channel_event(&ev_github, &agents, &no_edits, &no_deletes).unwrap());

    // (4) Observed handoff failure outcome (`buzz-completion` = `failed`):
    let ev_handoff_fail = make_msg(
        &agent,
        ch,
        "Root cause: cargo clippy failed because buzz-core enforces #![warn(missing_docs)] on every public struct field.",
        vec![
            Tag::parse(["buzz-task", &hex64('3'), &agent.public_key().to_hex()]).unwrap(),
            Tag::parse(["buzz-parent", &hex64('4')]).unwrap(),
            Tag::parse(["buzz-completion", "1", "failed", "urgent"]).unwrap(),
        ],
        2_003,
    );
    inputs.push(classify_channel_event(&ev_handoff_fail, &agents, &no_edits, &no_deletes).unwrap());

    // (5) Observed failure from decrypted NIP-AT transcript anchored to a live kind:9 event:
    inputs.push(LearnerInput {
        source: make_source('a', &agent, Some(ch)),
        created_at: 2_004,
        text: "Pitfall: running cargo test directly inside worker.slice hit OOM; use build-job with ci-gate --isolated.".into(),
        kind: LearnerInputKind::TranscriptSummary {
            turn_id: "turn-oom".into(),
            agent_pubkey: agent.public_key().to_hex(),
            thread_root: hex64('a'),
            stop_reason: "error".into(),
            repos: vec!["voltagecloud/ghost-kitchen".into()],
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    });

    // (6) Structured kind:43006 job error:
    let job_err = EventBuilder::new(
        Kind::Custom(KIND_JOB_ERROR as u16),
        "Root cause: nix flake check requires --exclusive on build-host because eval exceeds 12 GiB.",
    )
    .tags([Tag::parse(["h", &ch.to_string()]).unwrap()])
    .custom_created_at(Timestamp::from(2_005))
    .sign_with_keys(&agent)
    .unwrap();
    inputs.push(classify_channel_event(&job_err, &agents, &no_edits, &no_deletes).unwrap());

    let report = distill_batch(&inputs, &cfg);
    assert_eq!(report.total_inputs, 34);
    // 28 of 34 dropped (~82.4% — right in the ~5/6 chatter filter band!), all 6 signals kept.
    assert_eq!(report.dropped_count, 28);
    assert_eq!(report.signals.len(), 6);
    assert_eq!(report.drop_reasons.get("contains_secret"), Some(&1));
    assert_eq!(report.drop_reasons.get("workflow_dispatch"), Some(&1));
    assert_eq!(
        report.drop_reasons.get("routine_integration_noise"),
        Some(&1)
    );
    assert_eq!(report.drop_reasons.get("routine_handoff_noise"), Some(&1));
    assert_eq!(
        report.drop_reasons.get("routine_transcript_noise"),
        Some(&1)
    );

    // Check explicitness & namespaces of distilled signals.
    assert!(report.signals.iter().any(|s| {
        s.slug == "skill/deploy-staging" && s.explicitness == Explicitness::Instructed
    }));
    assert!(report.signals.iter().any(|s| {
        s.slug == format!("profile/{}", human.public_key().to_hex())
            && s.explicitness == Explicitness::Stated
    }));
    assert!(report.signals.iter().any(|s| {
        s.is_correction
            && s.applies_to.as_deref() == Some("voltagecloud/ghost-kitchen")
            && s.source.event_id == ev_github.id.to_hex()
    }));
}

#[test]
fn inferred_signals_require_cross_event_corroboration() {
    let human = Keys::generate();
    let ch = Uuid::new_v4();
    let cfg = DistillConfig::default();

    let one = LearnerInput {
        source: make_source('1', &human, Some(ch)),
        created_at: 100,
        text: "Our staging cluster lives in us-east-2 behind the staging ingress.".into(),
        kind: LearnerInputKind::ChannelMessage {
            is_reply: false,
            thread_root: None,
            is_from_agent: false,
            mentions_agent: false,
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    };
    // Single modest-score fact (< 55 when short) is filtered alone...
    let strict_cfg = DistillConfig {
        min_signal_score: 60,
        ..cfg.clone()
    };
    let single_report = distill_batch(std::slice::from_ref(&one), &strict_cfg);
    assert_eq!(single_report.signals.len(), 0);

    // ...and admitted as corroborated `Inferred` when two distinct source events agree.
    let two = LearnerInput {
        source: make_source('2', &human, Some(ch)),
        created_at: 200,
        text: "Our staging cluster lives in us-east-2 behind the staging ingress controller."
            .into(),
        ..one.clone()
    };
    let pair_report = distill_batch(&[one, two], &strict_cfg);
    assert_eq!(pair_report.signals.len(), 1);
    assert_eq!(pair_report.signals[0].explicitness, Explicitness::Inferred);
    assert_eq!(pair_report.signals[0].extra_sources.len(), 1);
}

// ── 3. Cascading withdrawal for NIP-09 deletions & kind:40003 edits ──────────

#[test]
fn cascading_withdrawal_handles_nip09_deletions_source_edits_and_tombstones() {
    let learner = Keys::generate();
    let author = Keys::generate();
    let ch = Uuid::new_v4();
    let other_ch = Uuid::new_v4();

    let s_deleted = make_source('1', &author, Some(ch));
    let s_surviving = make_source('2', &author, Some(ch));
    let s_edited_retracted = make_source('3', &author, Some(ch));
    let s_edited_minor = make_source('4', &author, Some(ch));

    // Doc A: entry 1 depends only on s_deleted (dropped), entry 2 has s_deleted + s_surviving (survives).
    let body_a = SharedMemoryBody::new(
        "skill/deploy-staging",
        "Staging deploy",
        MemoryScope::Workspace,
        vec![
            make_entry(
                "only-deleted",
                "Run legacy deploy script before pods",
                Explicitness::Stated,
                vec![s_deleted.clone()],
                None,
                1,
                100,
            ),
            make_entry(
                "multi-sourced",
                "Always run database migrations before API rollout",
                Explicitness::Instructed,
                vec![s_deleted.clone(), s_surviving.clone()],
                None,
                2,
                100,
            ),
            make_entry(
                "edited-minor",
                "Always verify staging health endpoint after rollout",
                Explicitness::Instructed,
                vec![s_edited_minor.clone()],
                None,
                1,
                100,
            ),
        ],
    );
    // Doc B: single entry whose only source is edited to a retraction -> document tombstoned!
    let body_b = SharedMemoryBody::new(
        "skill/old-tip",
        "Old tip",
        MemoryScope::Workspace,
        vec![make_entry(
            "retracted-tip",
            "Use deprecated staging proxy endpoint for local tests",
            Explicitness::Observed,
            vec![s_edited_retracted.clone()],
            None,
            1,
            100,
        )],
    );
    // Doc C: channel-scoped head must NEVER be touched by workspace withdrawal pass!
    let body_c = SharedMemoryBody::new(
        "skill/deploy-staging",
        "Channel deploy",
        MemoryScope::Channel {
            channel_id: other_ch,
        },
        vec![make_entry(
            "ch-entry",
            "Private channel deploy note",
            Explicitness::Stated,
            vec![s_deleted.clone()],
            None,
            1,
            100,
        )],
    );

    let ev_a = build_shared_memory_event(&learner, &body_a, 150).unwrap();
    let ev_b = build_shared_memory_event(&learner, &body_b, 150).unwrap();
    let ev_c = build_shared_memory_event(&learner, &body_c, 150).unwrap();

    // Build NIP-09 kind:5 deletion targeting s_deleted.
    let del_ev = EventBuilder::new(Kind::Custom(KIND_DELETION as u16), "removed")
        .tags([Tag::parse(["e", &s_deleted.event_id]).unwrap()])
        .sign_with_keys(&author)
        .unwrap();
    let deleted_ids = extract_deleted_event_ids(&[del_ev]);
    assert!(deleted_ids.contains(&s_deleted.event_id));

    // Build kind:40003 edits: one retracting s_edited_retracted, one minor wording tweak to s_edited_minor.
    let edit_retract = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE_EDIT as u16),
        "Never mind, scratch that — proxy endpoint is retired.",
    )
    .tags([
        Tag::parse(["e", &s_edited_retracted.event_id]).unwrap(),
        Tag::parse(["h", &ch.to_string()]).unwrap(),
    ])
    .custom_created_at(Timestamp::from(180))
    .sign_with_keys(&author)
    .unwrap();
    let edit_minor = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE_EDIT as u16),
        "Always verify the staging health endpoint after rollout finishes.",
    )
    .tags([
        Tag::parse(["e", &s_edited_minor.event_id]).unwrap(),
        Tag::parse(["h", &ch.to_string()]).unwrap(),
    ])
    .custom_created_at(Timestamp::from(180))
    .sign_with_keys(&author)
    .unwrap();
    let latest_edits = extract_latest_edits(&[edit_retract, edit_minor]);

    let heads = vec![
        (ev_a.clone(), parse_and_validate_event(&ev_a).unwrap()),
        (ev_b.clone(), parse_and_validate_event(&ev_b).unwrap()),
        (ev_c.clone(), parse_and_validate_event(&ev_c).unwrap()),
    ];

    let plan = plan_cascading_withdrawals(
        MemoryScope::Workspace,
        &heads,
        &deleted_ids,
        &latest_edits,
        None,
        200,
    );

    assert_eq!(plan.writes.len(), 2);
    // Live update first, tombstone last!
    assert!(!plan.writes[0].is_tombstone);
    assert_eq!(plan.writes[0].slug, "skill/deploy-staging");
    assert_eq!(plan.writes[0].created_at, 200);
    assert_eq!(plan.writes[0].body.entries.len(), 2);
    let multi = plan.writes[0]
        .body
        .entries
        .iter()
        .find(|e| e.id == "multi-sourced")
        .unwrap();
    assert_eq!(multi.sources, vec![s_surviving]);
    // Minor edit that still supports claim survives!
    assert!(plan.writes[0]
        .body
        .entries
        .iter()
        .any(|e| e.id == "edited-minor"));

    assert!(plan.writes[1].is_tombstone);
    assert_eq!(plan.writes[1].slug, "skill/old-tip");
    assert!(plan.writes[1].body.is_tombstone());
    assert_eq!(plan.tombstoned_slugs, vec!["skill/old-tip"]);
    assert_eq!(plan.withdrawn_entries.len(), 2);
    assert_eq!(plan.stripped_source_citations, 1);
}

// ── 4. Repeat-correction detection: in-place rewrite & relocation ────────────

#[test]
fn repeat_correction_rewrites_in_place_and_relocates_instead_of_duplicating() {
    let author = Keys::generate();
    let cfg = RepeatCorrectionConfig::default();

    let mut docs = BTreeMap::new();
    docs.insert(
        "skill/deploy-staging".to_string(),
        SharedMemoryBody::new(
            "skill/deploy-staging",
            "Staging deploy",
            MemoryScope::Workspace,
            vec![
                make_entry(
                    "run-migrations",
                    "Run database migrations before rolling out staging API pods.",
                    Explicitness::Observed,
                    vec![make_source('1', &author, None)],
                    None,
                    1,
                    100,
                ),
                make_entry(
                    "payments-migrations",
                    "Run database migrations before rolling out staging API pods.",
                    Explicitness::Observed,
                    vec![make_source('2', &author, None)],
                    Some("team-payments"),
                    1,
                    100,
                ),
            ],
        ),
    );
    docs.insert(
        "skill/general-ops".to_string(),
        SharedMemoryBody::new(
            "skill/general-ops",
            "General ops",
            MemoryScope::Workspace,
            vec![make_entry(
                "clippy-docs",
                "Run cargo clippy with missing_docs warnings on buzz-core.",
                Explicitness::Observed,
                vec![make_source('3', &author, None)],
                None,
                1,
                100,
            )],
        ),
    );

    // 1. Human corrects the existing unscoped deploy entry -> rewritten IN PLACE,
    //    repeat_count incremented 1 -> 2, explicitness promoted Observed -> Instructed,
    //    and team-payments scoped entry left untouched (coexists_with!).
    let correction = DistilledSignal {
        slug: "skill/deploy-staging".into(),
        title: "Staging deploy".into(),
        entry_id: "new-generated-id".into(),
        text: "Always dry-run and apply database migrations before rolling out staging API pods."
            .into(),
        explicitness: Explicitness::Instructed,
        source: make_source('4', &author, None),
        extra_sources: vec![],
        applies_to: None,
        is_correction: true,
        created_at: 200,
        score: 90,
    };

    let outcome = apply_signal_with_repeat_detection(
        &mut docs,
        &correction,
        MemoryScope::Workspace,
        &cfg,
        200,
    );
    assert_eq!(
        outcome,
        SignalApplication::RewrittenInPlace {
            slug: "skill/deploy-staging".into(),
            entry_id: "run-migrations".into(),
            repeat_count: 2,
        }
    );
    let deploy_doc = &docs["skill/deploy-staging"];
    assert_eq!(
        deploy_doc.entries.len(),
        2,
        "must rewrite in place without appending a duplicate"
    );
    let updated = deploy_doc
        .entries
        .iter()
        .find(|e| e.id == "run-migrations")
        .unwrap();
    assert_eq!(updated.repeat_count, 2);
    assert_eq!(updated.explicitness, Explicitness::Instructed);
    assert_eq!(updated.sources.len(), 2);

    // 2. Human corrects a generic `skill/general-ops` entry with a more specific
    //    domain slug -> RELOCATED cleanly, repeat_count incremented 1 -> 2, source doc tombstoned!
    let relocate_sig = DistilledSignal {
        slug: "skill/testing-ci".into(),
        title: "Shared skill: testing ci".into(),
        entry_id: "clippy-strict".into(),
        text:
            "Always run cargo clippy --all-targets -- -D warnings with missing_docs on buzz-core."
                .into(),
        explicitness: Explicitness::Instructed,
        source: make_source('5', &author, None),
        extra_sources: vec![],
        applies_to: None,
        is_correction: true,
        created_at: 250,
        score: 90,
    };

    let reloc = apply_signal_with_repeat_detection(
        &mut docs,
        &relocate_sig,
        MemoryScope::Workspace,
        &cfg,
        250,
    );
    assert_eq!(
        reloc,
        SignalApplication::Relocated {
            from_slug: "skill/general-ops".into(),
            to_slug: "skill/testing-ci".into(),
            entry_id: "clippy-docs".into(),
            repeat_count: 2,
            tombstoned_source: true,
        }
    );
    assert!(docs["skill/general-ops"].is_tombstone());
    let relocated_entry = &docs["skill/testing-ci"].entries[0];
    assert_eq!(relocated_entry.repeat_count, 2);
    assert_eq!(relocated_entry.sources.len(), 2);
}

// ── 5. Nightly cross-agent consolidation (merge, split, retire, isolate) ─────

#[test]
fn nightly_consolidation_merges_duplicates_splits_overgrown_retires_stale_and_isolates_scopes() {
    let consolidator = Keys::generate();
    let agent_b = Keys::generate();
    let foreign_ch = Uuid::new_v4();
    let now = 100 * 86_400; // Day 100

    // Duplicate skills across agents (`skill/deploy-staging` by consolidator + `skill/staging-deploy` by agent_b).
    let d1 = SharedMemoryBody::new(
        "skill/deploy-staging",
        "Deploy staging",
        MemoryScope::Workspace,
        vec![make_entry(
            "migrations",
            "Always run database migrations before API rollout on staging.",
            Explicitness::Instructed,
            vec![make_source('1', &consolidator, None)],
            None,
            3,
            now - 86_400,
        )],
    );
    let d2 = SharedMemoryBody::new(
        "skill/staging-deploy",
        "Staging deploy notes",
        MemoryScope::Workspace,
        vec![
            make_entry(
                "migrations-dup",
                "Run database migrations before API rollout on staging.",
                Explicitness::Observed,
                vec![make_source('2', &agent_b, None)],
                None,
                1,
                now - 100,
            ),
            make_entry(
                "smoke-check",
                "Verify staging readiness probe returns HTTP 200 after deploy.",
                Explicitness::Stated,
                vec![make_source('3', &agent_b, None)],
                None,
                1,
                now - 100,
            ),
        ],
    );

    // Stale skill: old `Inferred` entry (30d old > 14d TTL) -> retired + tombstoned!
    let stale_doc = SharedMemoryBody::new(
        "skill/stale-hunch",
        "Stale hunch",
        MemoryScope::Workspace,
        vec![make_entry(
            "old-hunch",
            "Maybe restart redis when cache misses spike",
            Explicitness::Inferred,
            vec![make_source('4', &consolidator, None)],
            None,
            1,
            now - 30 * 86_400,
        )],
    );

    // Overgrown skill: 6 genuinely distinct entries across two `applies_to` teams
    // with `max_entries_per_skill = 4` -> split!
    let big_entries = vec![
        make_entry(
            "pay-ledger",
            "Reconcile daily settlement ledger balances against upstream bank clearing files.",
            Explicitness::Stated,
            vec![make_source('a', &consolidator, None)],
            Some("team-payments"),
            1,
            now - 1_000,
        ),
        make_entry(
            "pay-escrow",
            "Verify merchant escrow reserve ratios before releasing automated batch payouts.",
            Explicitness::Stated,
            vec![make_source('b', &consolidator, None)],
            Some("team-payments"),
            1,
            now - 1_000,
        ),
        make_entry(
            "pay-webhooks",
            "Validate HMAC signature headers on incoming payment processor webhook callbacks.",
            Explicitness::Stated,
            vec![make_source('c', &consolidator, None)],
            Some("team-payments"),
            1,
            now - 1_000,
        ),
        make_entry(
            "inf-drain",
            "Cordon and drain Kubernetes worker nodes prior to kernel security reboots.",
            Explicitness::Stated,
            vec![make_source('d', &consolidator, None)],
            Some("team-infra"),
            1,
            now - 1_000,
        ),
        make_entry(
            "inf-certs",
            "Rotate internal mTLS leaf certificates thirty days before expiration timestamps.",
            Explicitness::Stated,
            vec![make_source('e', &consolidator, None)],
            Some("team-infra"),
            1,
            now - 1_000,
        ),
        make_entry(
            "inf-backups",
            "Confirm encrypted Postgres WAL archive snapshots restore cleanly on staging.",
            Explicitness::Stated,
            vec![make_source('f', &consolidator, None)],
            Some("team-infra"),
            1,
            now - 1_000,
        ),
    ];
    let overgrown_doc = SharedMemoryBody::new(
        "skill/runbook",
        "Operations runbook",
        MemoryScope::Workspace,
        big_entries,
    );

    // Foreign channel-scoped doc must NEVER leak into workspace consolidation!
    let foreign_doc = SharedMemoryBody::new(
        "skill/deploy-staging",
        "Private deploy",
        MemoryScope::Channel {
            channel_id: foreign_ch,
        },
        vec![make_entry(
            "secret-step",
            "PRIVATE_CHANNEL_ONLY_STEP",
            Explicitness::Instructed,
            vec![make_source('9', &agent_b, Some(foreign_ch))],
            None,
            5,
            now - 10,
        )],
    );

    let events = vec![
        build_shared_memory_event(&consolidator, &d1, now - 86_400).unwrap(),
        build_shared_memory_event(&agent_b, &d2, now - 100).unwrap(),
        build_shared_memory_event(&consolidator, &stale_doc, now - 30 * 86_400).unwrap(),
        build_shared_memory_event(&consolidator, &overgrown_doc, now - 1_000).unwrap(),
        build_shared_memory_event(&agent_b, &foreign_doc, now - 10).unwrap(),
    ];

    let cfg = ConsolidationConfig {
        max_entries_per_skill: 4,
        ..ConsolidationConfig::default()
    };

    let plan = consolidate_scope(
        MemoryScope::Workspace,
        &events,
        &consolidator.public_key().to_hex(),
        &cfg,
        now,
    );

    // Merged duplicate skills: `skill/staging-deploy` absorbed into `skill/deploy-staging`.
    assert!(plan.merged_slugs.iter().any(|m| {
        m.canonical_slug == "skill/deploy-staging"
            && m.absorbed_slugs == vec!["skill/staging-deploy"]
    }));
    let merged_write = plan
        .writes
        .iter()
        .find(|w| w.slug == "skill/deploy-staging" && !w.is_tombstone)
        .expect("canonical merged skill write");
    assert_eq!(merged_write.body.entries.len(), 2);
    // Foreign private channel entry must NOT appear!
    assert!(!merged_write
        .body
        .entries
        .iter()
        .any(|e| e.text.contains("PRIVATE_CHANNEL_ONLY_STEP")));
    // Foreign-authored duplicate slug reported in skipped_foreign_tombstones.
    assert!(plan
        .skipped_foreign_tombstones
        .contains(&"skill/staging-deploy".to_string()));

    // Overgrown skill split into `skill/runbook/team-infra` and `skill/runbook/team-payments`.
    assert_eq!(plan.split_slugs.len(), 1);
    assert_eq!(plan.split_slugs[0].parent_slug, "skill/runbook");
    assert_eq!(
        plan.split_slugs[0].child_slugs,
        vec!["skill/runbook/team-infra", "skill/runbook/team-payments"]
    );

    // Stale entry retired and its consolidator-owned doc tombstoned.
    assert_eq!(plan.retired_entries.len(), 1);
    assert_eq!(plan.retired_entries[0].entry_id, "old-hunch");
    assert!(plan
        .writes
        .iter()
        .any(|w| w.slug == "skill/stale-hunch" && w.is_tombstone));
    assert!(plan
        .writes
        .iter()
        .any(|w| w.slug == "skill/runbook" && w.is_tombstone));

    // Write ordering invariant: every live/child write precedes every tombstone!
    let first_tomb = plan.writes.iter().position(|w| w.is_tombstone).unwrap();
    assert!(plan.writes[..first_tomb].iter().all(|w| !w.is_tombstone));
    assert!(plan.writes[first_tomb..].iter().all(|w| w.is_tombstone));
}

#[test]
fn workflow_yaml_builder_rejects_template_injection_invalid_cron_and_noop_transcripts() {
    let mut bad_agent = LearnerWorkflowSpec::with_defaults(
        LearnerWorkflowMode::Learn,
        MemoryScope::Workspace,
        "Learner {{trigger.text}}",
    );
    assert!(build_scheduled_workflow_yaml(&bad_agent).is_err());

    bad_agent.agent_name = "@Learner".into();
    assert!(build_scheduled_workflow_yaml(&bad_agent).is_err());

    for invalid_cron in [
        "not-a-cron",
        "99 25 * * *",
        "0 0 32 * *",
        "0 0 * 13 *",
        "*/0 * * * *",
        "10-5 * * * *",
        "1,,2 * * * *",
        "0 0 * * 9",
    ] {
        let mut bad_cron = LearnerWorkflowSpec::with_defaults(
            LearnerWorkflowMode::Consolidate,
            MemoryScope::Workspace,
            "Learner",
        );
        bad_cron.cron = invalid_cron.into();
        assert!(
            build_scheduled_workflow_yaml(&bad_cron).is_err(),
            "cron {invalid_cron:?} must be rejected"
        );
    }

    // `--include-transcripts` without `--transcript-agent` fails closed (never emits a no-op flag).
    let mut tx_spec = LearnerWorkflowSpec::with_defaults(
        LearnerWorkflowMode::Learn,
        MemoryScope::Workspace,
        "Learner",
    );
    tx_spec.include_transcripts = true;
    assert!(build_scheduled_workflow_yaml(&tx_spec).is_err());

    // Valid transcript agent pubkey emits both flags cleanly.
    let pk = hex64('a');
    tx_spec.transcript_agents = vec![pk.clone()];
    let rendered = build_scheduled_workflow_yaml(&tx_spec).unwrap();
    assert!(rendered.contains(&format!("--include-transcripts --transcript-agent {pk}")));
    assert!(!rendered.contains("{{"));
}

// ── 6. Adversarial security, coexistence, polarity & crash-safety tests ──────

#[test]
fn extract_event_channel_and_classify_fail_closed_on_malformed_uppercase_and_multi_h_tags() {
    let author = Keys::generate();
    let ch1 = Uuid::new_v4();
    let ch2 = Uuid::new_v4();
    let agents = HashSet::new();
    let no_edits = HashMap::new();
    let no_deletes = HashSet::new();

    // Non-canonical uppercase UUID in `h` tag -> Err(()), rejected by classify_channel_event!
    let upper_ev = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE as u16),
        "Always validate channel tags before ingesting.",
    )
    .tags([Tag::parse(["h", &ch1.to_string().to_ascii_uppercase()]).unwrap()])
    .sign_with_keys(&author)
    .unwrap();
    assert!(extract_event_channel(&upper_ev).is_err());
    assert!(classify_channel_event(&upper_ev, &agents, &no_edits, &no_deletes).is_none());

    // Malformed UUID in `h` tag -> Err(()), NEVER downgraded to global `None`!
    let bad_ev = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE as u16),
        "Always validate channel tags before ingesting.",
    )
    .tags([Tag::parse(["h", "not-a-uuid"]).unwrap()])
    .sign_with_keys(&author)
    .unwrap();
    assert!(extract_event_channel(&bad_ev).is_err());
    assert!(classify_channel_event(&bad_ev, &agents, &no_edits, &no_deletes).is_none());

    // Duplicate/multi `h` tags -> Err(()), NEVER downgraded to global `None`!
    let multi_ev = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE as u16),
        "Always validate channel tags before ingesting.",
    )
    .tags([
        Tag::parse(["h", &ch1.to_string()]).unwrap(),
        Tag::parse(["h", &ch2.to_string()]).unwrap(),
    ])
    .sign_with_keys(&author)
    .unwrap();
    assert!(extract_event_channel(&multi_ev).is_err());
    assert!(classify_channel_event(&multi_ev, &agents, &no_edits, &no_deletes).is_none());
}

#[test]
fn archived_channel_is_rejected_by_validate_learner_scope() {
    let relay = Keys::generate();
    let archived_ch = Uuid::new_v4();
    let ev = EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_METADATA as u16), "")
        .tags([
            Tag::parse(["d", &archived_ch.to_string()]).unwrap(),
            Tag::parse(["name", "old-private"]).unwrap(),
            Tag::parse(["private"]).unwrap(),
            Tag::parse(["archived", "true"]).unwrap(),
            Tag::parse(["t", "stream"]).unwrap(),
        ])
        .sign_with_keys(&relay)
        .unwrap();
    let meta = ChannelMetadata::from_kind_39000(&ev).unwrap();
    assert!(meta.archived);
    let mut channels = HashMap::new();
    channels.insert(archived_ch, meta);
    assert!(validate_learner_scope(
        MemoryScope::Channel {
            channel_id: archived_ch
        },
        &channels
    )
    .is_err());
}

#[test]
fn secret_guard_scans_all_occurrences_past_placeholders_and_retractions_are_dropped() {
    // Placeholder followed by a real token MUST still be caught!
    assert!(contains_secret_pattern(
        "Use Bearer <redacted-placeholder> in docs, never Bearer real_live_secret_token_987654321"
    ));
    assert!(contains_secret_pattern(concat!(
        "Prefix AKIA_short is fine, real AKIA",
        "ABCDEFGHIJKLMNOP is leaked"
    )));
    assert!(!contains_secret_pattern(
        "Always pass Authorization: Bearer <redacted-token> in examples."
    ));

    // Retracted message containing `"never mind"` MUST drop as Retraction, NOT distill as Instructed!
    let human = Keys::generate();
    let ch = Uuid::new_v4();
    let retracted_input = LearnerInput {
        source: make_source('1', &human, Some(ch)),
        created_at: 500,
        text: "Never mind, disregard the previous staging database migration rule.".into(),
        kind: LearnerInputKind::ChannelMessage {
            is_reply: false,
            thread_root: None,
            is_from_agent: false,
            mentions_agent: false,
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    };
    assert_eq!(
        filter_and_distill(&retracted_input, &DistillConfig::default()),
        FilterDecision::Drop(DropReason::Retraction)
    );
}

#[test]
fn integration_and_transcript_profile_cues_never_misattributed_to_bot_pubkey() {
    let ingest_bot = Keys::generate();
    let agent = Keys::generate();
    let ch = Uuid::new_v4();
    let cfg = DistillConfig::default();

    let webhook = LearnerInput {
        source: make_source('1', &ingest_bot, Some(ch)),
        created_at: 100,
        text: "GitHub org/repo#9 — comment by alice: My timezone is UTC and I prefer concise PR summaries.".into(),
        kind: LearnerInputKind::IntegrationEvent {
            source: "github".into(),
            action: "issue_comment.created".into(),
            actor: "alice".into(),
            reference: Some("org/repo#9".into()),
            repo: Some("org/repo".into()),
            review_state: None,
            conclusion: None,
            labels: vec![],
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    };
    if let FilterDecision::Keep(sig) = filter_and_distill(&webhook, &cfg) {
        assert!(
            !sig.slug.starts_with("profile/") && !sig.slug.starts_with("person-skill/"),
            "webhook text must never create profile/<bot-pubkey>, got {}",
            sig.slug
        );
    }

    let transcript = LearnerInput {
        source: make_source('2', &agent, Some(ch)),
        created_at: 101,
        text: "Pitfall: my timezone setting broke cron parsing in tests.".into(),
        kind: LearnerInputKind::TranscriptSummary {
            turn_id: "t1".into(),
            agent_pubkey: agent.public_key().to_hex(),
            thread_root: hex64('2'),
            stop_reason: "error".into(),
            repos: vec!["org/repo".into()],
        },
        is_workflow_dispatch: false,
        target_pubkey: None,
    };
    if let FilterDecision::Keep(sig) = filter_and_distill(&transcript, &cfg) {
        assert!(
            !sig.slug.starts_with("profile/") && !sig.slug.starts_with("person-skill/"),
            "transcript without explicit target_pubkey must not write profile/<agent>, got {}",
            sig.slug
        );
    }
}

#[test]
fn edit_invalidates_entry_catches_polarity_flips_and_authorized_extractors_reject_forgeries() {
    // Polarity flips MUST invalidate despite high token overlap!
    assert!(edit_invalidates_entry(
        "Never run database migrations before API rollout on staging.",
        "Always run database migrations before API rollout on staging."
    ));
    assert!(edit_invalidates_entry(
        "Always use unwrap in buzz-cli handlers.",
        "Do not use unwrap in buzz-cli handlers."
    ));
    assert!(edit_invalidates_entry(
        "Use unwrap in buzz-cli handlers.",
        "Do not use unwrap in buzz-cli handlers."
    ));
    assert!(edit_invalidates_entry(
        "Do not run database migrations before API rollout on staging.",
        "Run database migrations before API rollout on staging."
    ));
    // Non-flipping clarification survives.
    assert!(!edit_invalidates_entry(
        "Always run database migrations before rolling out API pods on staging.",
        "Always run database migrations before API rollout on staging."
    ));

    // Forged third-party kind:5 deletion and kind:40003 edit MUST be ignored!
    let real_author = Keys::generate();
    let attacker = Keys::generate();
    let ch = Uuid::new_v4();
    let src_ev = make_msg(
        &real_author,
        ch,
        "Always check staging health.",
        vec![],
        100,
    );
    let src_id = src_ev.id.to_hex();
    let mut source_authors = HashMap::new();
    source_authors.insert(src_id.clone(), real_author.public_key().to_hex());

    let forged_del = EventBuilder::new(Kind::Custom(KIND_DELETION as u16), "forged delete")
        .tags([Tag::parse(["e", &src_id]).unwrap()])
        .sign_with_keys(&attacker)
        .unwrap();
    assert!(
        extract_authorized_deleted_event_ids(&[forged_del], &source_authors).is_empty(),
        "third-party kind:5 deletion must be ignored"
    );

    let real_edit = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE_EDIT as u16),
        "Always check staging health and metrics.",
    )
    .tags([Tag::parse(["e", &src_id]).unwrap()])
    .custom_created_at(Timestamp::from(150))
    .sign_with_keys(&real_author)
    .unwrap();
    let forged_newer_edit = EventBuilder::new(
        Kind::Custom(KIND_STREAM_MESSAGE_EDIT as u16),
        "Never mind, disregard.",
    )
    .tags([Tag::parse(["e", &src_id]).unwrap()])
    .custom_created_at(Timestamp::from(999))
    .sign_with_keys(&attacker)
    .unwrap();
    let auth_edits =
        extract_authorized_latest_edits(&[real_edit, forged_newer_edit], &source_authors);
    assert_eq!(
        auth_edits.get(&src_id).map(|(_, _, c)| c.as_str()),
        Some("Always check staging health and metrics."),
        "forged newer edit must NOT shadow original author's edit"
    );
}

#[test]
fn coexistence_explicitness_protection_safe_relocation_and_32_source_cap() {
    let author = Keys::generate();
    let cfg = RepeatCorrectionConfig::default();

    // 1. Identical text with distinct `applies_to` MUST coexist without overwriting each other!
    let mut docs = BTreeMap::new();
    let s1 = DistilledSignal {
        slug: "skill/deploy-staging".into(),
        title: "Staging deploy".into(),
        entry_id: "same-id".into(),
        text: "Always drain workers before restarting staging API pods.".into(),
        explicitness: Explicitness::Instructed,
        source: make_source('1', &author, None),
        extra_sources: vec![],
        applies_to: Some("team-payments".into()),
        is_correction: false,
        created_at: 100,
        score: 90,
    };
    let s2 = DistilledSignal {
        entry_id: "same-id".into(), // Deliberately colliding base ID!
        source: make_source('2', &author, None),
        applies_to: Some("team-infra".into()),
        created_at: 110,
        ..s1.clone()
    };
    apply_signal_with_repeat_detection(&mut docs, &s1, MemoryScope::Workspace, &cfg, 100);
    apply_signal_with_repeat_detection(&mut docs, &s2, MemoryScope::Workspace, &cfg, 110);
    assert_eq!(
        docs["skill/deploy-staging"].entries.len(),
        2,
        "distinct applies_to scopes must coexist even with identical text and colliding base id"
    );
    assert_ne!(
        docs["skill/deploy-staging"].entries[0].id,
        docs["skill/deploy-staging"].entries[1].id
    );

    // 2. Low-explicitness Observed correction CANNOT overwrite an Instructed rule!
    let weak_corr = DistilledSignal {
        slug: "skill/deploy-staging".into(),
        title: "Staging deploy".into(),
        entry_id: "weak-id".into(),
        text: "Observed workers restarting staging API pods without draining.".into(),
        explicitness: Explicitness::Observed,
        source: make_source('3', &author, None),
        extra_sources: vec![],
        applies_to: Some("team-payments".into()),
        is_correction: true,
        created_at: 120,
        score: 70,
    };
    assert!(detect_repeat_correction(&weak_corr, &docs, &cfg).is_none());
    let weak_res = apply_signal_with_repeat_detection(
        &mut docs,
        &weak_corr,
        MemoryScope::Workspace,
        &cfg,
        120,
    );
    assert!(matches!(weak_res, SignalApplication::SupersededNoOp { .. }));
    assert_eq!(
        docs["skill/deploy-staging"].entries.len(),
        2,
        "superseded correction must neither overwrite Instructed nor append a duplicate"
    );
    assert_eq!(
        docs["skill/deploy-staging"].entries[0].text,
        "Always drain workers before restarting staging API pods."
    );

    // 3. `Stated + is_correction` MUST NOT overwrite or downgrade an `Instructed` rule!
    let stated_corr = DistilledSignal {
        explicitness: Explicitness::Stated,
        text: "We prefer draining workers for 30s before restarting staging API pods.".into(),
        source: make_source('4', &author, None),
        created_at: 130,
        ..weak_corr.clone()
    };
    assert!(
        detect_repeat_correction(&stated_corr, &docs, &cfg).is_none(),
        "Stated correction must never match to rewrite an Instructed entry"
    );
    let stated_res = apply_signal_with_repeat_detection(
        &mut docs,
        &stated_corr,
        MemoryScope::Workspace,
        &cfg,
        130,
    );
    assert!(matches!(
        stated_res,
        SignalApplication::SupersededNoOp { .. }
    ));
    let pay_entry = docs["skill/deploy-staging"]
        .entries
        .iter()
        .find(|e| e.applies_to.as_deref() == Some("team-payments"))
        .unwrap();
    assert_eq!(
        pay_entry.explicitness,
        Explicitness::Instructed,
        "Stated correction must never downgrade an Instructed rule"
    );
    assert_eq!(
        pay_entry.text,
        "Always drain workers before restarting staging API pods."
    );
    assert_eq!(
        docs["skill/deploy-staging"].entries.len(),
        2,
        "Superseded Stated correction must not append a duplicate"
    );

    // 3b. An `Instructed` correction DOES rewrite the `Instructed` rule in place!
    let instructed_corr = DistilledSignal {
        explicitness: Explicitness::Instructed,
        text: "Always drain workers for 30s before restarting staging API pods.".into(),
        source: make_source('5', &author, None),
        created_at: 140,
        ..weak_corr.clone()
    };
    let instructed_res = apply_signal_with_repeat_detection(
        &mut docs,
        &instructed_corr,
        MemoryScope::Workspace,
        &cfg,
        140,
    );
    assert!(matches!(
        instructed_res,
        SignalApplication::RewrittenInPlace {
            repeat_count: 2,
            ..
        }
    ));
    let pay_entry = docs["skill/deploy-staging"]
        .entries
        .iter()
        .find(|e| e.applies_to.as_deref() == Some("team-payments"))
        .unwrap();
    assert_eq!(pay_entry.explicitness, Explicitness::Instructed);
    assert_eq!(
        pay_entry.text,
        "Always drain workers for 30s before restarting staging API pods."
    );

    // 4. Repeat-correction at MAX_SOURCES_PER_ENTRY (32) rotates cleanly in place!
    let full_sources: Vec<SourceRef> = (0..32u8)
        .map(|i| SourceRef {
            event_id: format!("{i:064x}"),
            author: author.public_key().to_hex(),
            channel_id: None,
        })
        .collect();
    let mut cap_docs = BTreeMap::new();
    cap_docs.insert(
        "skill/cap".to_string(),
        SharedMemoryBody::new(
            "skill/cap",
            "Cap test",
            MemoryScope::Workspace,
            vec![make_entry(
                "cap-entry",
                "Always run database migrations before staging API rollout.",
                Explicitness::Instructed,
                full_sources,
                None,
                32,
                100,
            )],
        ),
    );
    let cap_corr = DistilledSignal {
        slug: "skill/cap".into(),
        title: "Cap test".into(),
        entry_id: "new-cap-id".into(),
        text: "Always dry-run and apply database migrations before staging API rollout.".into(),
        explicitness: Explicitness::Instructed,
        source: make_source('f', &author, None),
        extra_sources: vec![],
        applies_to: None,
        is_correction: true,
        created_at: 200,
        score: 90,
    };
    let cap_res = apply_signal_with_repeat_detection(
        &mut cap_docs,
        &cap_corr,
        MemoryScope::Workspace,
        &cfg,
        200,
    );
    assert_eq!(
        cap_res,
        SignalApplication::RewrittenInPlace {
            slug: "skill/cap".into(),
            entry_id: "cap-entry".into(),
            repeat_count: 33,
        }
    );
    assert_eq!(cap_docs["skill/cap"].entries.len(), 1);
    assert_eq!(cap_docs["skill/cap"].entries[0].sources.len(), 32);
    assert!(cap_docs["skill/cap"].entries[0]
        .sources
        .iter()
        .any(|s| s.event_id == hex64('f')));

    // 5. Relocation refuses to drop or tombstone source when target slug is full (MAX_ENTRIES)!
    let mut reloc_docs = BTreeMap::new();
    reloc_docs.insert(
        "skill/general-ops".to_string(),
        SharedMemoryBody::new(
            "skill/general-ops",
            "General ops",
            MemoryScope::Workspace,
            vec![make_entry(
                "clippy-docs",
                "Run cargo clippy with missing_docs warnings on buzz-core.",
                Explicitness::Observed,
                vec![make_source('a', &author, None)],
                None,
                1,
                100,
            )],
        ),
    );
    let full_target_entries: Vec<MemoryEntry> = (0..crate::shared_memory::MAX_ENTRIES)
        .map(|i| {
            make_entry(
                &format!("existing-{i}"),
                &format!("Unrelated CI policy rule number {i} for build caching."),
                Explicitness::Instructed,
                vec![make_source('b', &author, None)],
                None,
                1,
                100,
            )
        })
        .collect();
    reloc_docs.insert(
        "skill/testing-ci".to_string(),
        SharedMemoryBody::new(
            "skill/testing-ci",
            "Testing CI",
            MemoryScope::Workspace,
            full_target_entries,
        ),
    );
    let reloc_sig = DistilledSignal {
        slug: "skill/testing-ci".into(),
        title: "Testing CI".into(),
        entry_id: "clippy-strict".into(),
        text:
            "Always run cargo clippy --all-targets -- -D warnings with missing_docs on buzz-core."
                .into(),
        explicitness: Explicitness::Instructed,
        source: make_source('c', &author, None),
        extra_sources: vec![],
        applies_to: None,
        is_correction: true,
        created_at: 250,
        score: 90,
    };
    let reloc_res = apply_signal_with_repeat_detection(
        &mut reloc_docs,
        &reloc_sig,
        MemoryScope::Workspace,
        &cfg,
        250,
    );
    assert!(
        matches!(
            reloc_res,
            SignalApplication::RewrittenInPlace {
                ref slug,
                repeat_count: 2,
                ..
            } if slug == "skill/general-ops"
        ),
        "full target must fall back to safe in-place rewrite instead of dropping/tombstoning source: {reloc_res:?}"
    );
    assert!(!reloc_docs["skill/general-ops"].is_tombstone());
    assert_eq!(reloc_docs["skill/general-ops"].entries.len(), 1);
}

#[test]
fn consolidation_preserves_existing_child_slugs_and_strips_foreign_secrets_and_dead_sources() {
    let consolidator = Keys::generate();
    let foreign = Keys::generate();
    let author = Keys::generate();
    let now = 50 * 86_400;

    // Pre-existing child slug `skill/runbook/team-payments` must NOT be overwritten when `skill/runbook` splits!
    let pre_existing_child = SharedMemoryBody::new(
        "skill/runbook/team-payments",
        "Pre-existing payments child",
        MemoryScope::Workspace,
        vec![make_entry(
            "keep-me",
            "Pre-existing child entry that must never be clobbered by a parent split.",
            Explicitness::Instructed,
            vec![make_source('0', &author, None)],
            None,
            2,
            now - 10,
        )],
    );

    let big_entries = vec![
        make_entry(
            "pay-ledger",
            "Reconcile daily settlement ledger balances against upstream bank clearing files.",
            Explicitness::Stated,
            vec![make_source('a', &author, None)],
            Some("team-payments"),
            1,
            now - 100,
        ),
        make_entry(
            "pay-escrow",
            "Verify merchant escrow reserve ratios before releasing automated batch payouts.",
            Explicitness::Stated,
            vec![make_source('b', &author, None)],
            Some("team-payments"),
            1,
            now - 100,
        ),
        make_entry(
            "pay-webhooks",
            "Validate HMAC signature headers on incoming payment processor webhook callbacks.",
            Explicitness::Stated,
            vec![make_source('c', &author, None)],
            Some("team-payments"),
            1,
            now - 100,
        ),
        make_entry(
            "inf-drain",
            "Cordon and drain Kubernetes worker nodes prior to kernel security reboots.",
            Explicitness::Stated,
            vec![make_source('d', &author, None)],
            Some("team-infra"),
            1,
            now - 100,
        ),
        make_entry(
            "inf-certs",
            "Rotate internal mTLS leaf certificates thirty days before expiration timestamps.",
            Explicitness::Stated,
            vec![make_source('e', &author, None)],
            Some("team-infra"),
            1,
            now - 100,
        ),
        make_entry(
            "inf-backups",
            "Confirm encrypted Postgres WAL archive snapshots restore cleanly on staging.",
            Explicitness::Stated,
            vec![make_source('f', &author, None)],
            Some("team-infra"),
            1,
            now - 100,
        ),
    ];
    let overgrown = SharedMemoryBody::new(
        "skill/runbook",
        "Runbook",
        MemoryScope::Workspace,
        big_entries,
    );

    // Foreign head with one valid entry, one secret-bearing entry, and one deleted-source entry.
    let foreign_doc = SharedMemoryBody::new(
        "skill/security-ops",
        "Security ops",
        MemoryScope::Workspace,
        vec![
            make_entry(
                "valid-rule",
                "Always verify NIP-01 signatures before accepting events.",
                Explicitness::Instructed,
                vec![make_source('7', &author, None)],
                None,
                1,
                now - 50,
            ),
            make_entry(
                "secret-rule",
                "Never commit token ghp_1234567890abcdefghijklmnop in git.",
                Explicitness::Instructed,
                vec![make_source('7', &author, None)],
                None,
                1,
                now - 50,
            ),
            make_entry(
                "deleted-src-rule",
                "Old rule backed by deleted message.",
                Explicitness::Stated,
                vec![make_source('8', &author, None)],
                None,
                1,
                now - 50,
            ),
        ],
    );

    let events = vec![
        build_shared_memory_event(&consolidator, &pre_existing_child, now - 10).unwrap(),
        build_shared_memory_event(&consolidator, &overgrown, now - 100).unwrap(),
        build_shared_memory_event(&foreign, &foreign_doc, now - 50).unwrap(),
    ];

    let mut invalidated = HashSet::new();
    invalidated.insert(hex64('8'));
    let no_edits = HashMap::new();
    let policy = ConsolidationSourcePolicy {
        invalidated_ids: &invalidated,
        latest_edits: &no_edits,
        channels: None,
        verified_sources: None,
    };
    let cfg = ConsolidationConfig {
        max_entries_per_skill: 4,
        ..ConsolidationConfig::default()
    };

    let plan = consolidate_scope_with_policy(
        MemoryScope::Workspace,
        &events,
        &consolidator.public_key().to_hex(),
        &cfg,
        Some(&policy),
        now,
    );

    // Split chose a non-colliding suffix instead of overwriting `skill/runbook/team-payments`!
    assert_eq!(plan.split_slugs.len(), 1);
    assert!(
        !plan.split_slugs[0]
            .child_slugs
            .contains(&"skill/runbook/team-payments".to_string()),
        "split must pick unique child slug instead of overwriting existing child: {:?}",
        plan.split_slugs[0].child_slugs
    );
    assert!(plan.split_slugs[0]
        .child_slugs
        .contains(&"skill/runbook/team-payments-2".to_string()));
    // Pre-existing child untouched (no write clobbering it).
    assert!(!plan
        .writes
        .iter()
        .any(|w| w.slug == "skill/runbook/team-payments"));

    // Foreign secret and deleted-source entries excluded from `skill/security-ops`!
    let sec_write = plan
        .writes
        .iter()
        .find(|w| w.slug == "skill/security-ops" && !w.is_tombstone)
        .expect("sanitized foreign skill write");
    assert_eq!(sec_write.body.entries.len(), 1);
    assert_eq!(sec_write.body.entries[0].id, "valid-rule");
}

#[test]
fn verified_sources_revokes_omitted_channel_id_when_live_channel_is_private() {
    let relay = Keys::generate();
    let learner = Keys::generate();
    let author = Keys::generate();
    let priv_ch = Uuid::new_v4();
    let pub_ch = Uuid::new_v4();

    let mut channels = HashMap::new();
    for ev in [
        make_kind_39000(
            &relay,
            priv_ch,
            "flipped-private",
            Some("stream"),
            &["private", "closed"],
        ),
        make_kind_39000(&relay, pub_ch, "public-eng", Some("stream"), &["public"]),
    ] {
        let meta = ChannelMetadata::from_kind_39000(&ev).unwrap();
        channels.insert(meta.channel_id, meta);
    }

    // Workspace entry omits `SourceRef.channel_id` (`None`), while the live event
    // actually belongs to `priv_ch`!
    let body = SharedMemoryBody::new(
        "skill/private-leak",
        "Private leak",
        MemoryScope::Workspace,
        vec![make_entry(
            "omitted-ch",
            "Always run private channel workflow.",
            Explicitness::Instructed,
            vec![make_source('1', &author, None)],
            None,
            1,
            100,
        )],
    );
    let head = build_shared_memory_event(&learner, &body, 150).unwrap();

    let mut verified_sources = HashMap::new();
    verified_sources.insert(
        hex64('1'),
        VerifiedSourceInfo {
            author: author.public_key().to_hex(),
            channel_id: Some(priv_ch),
        },
    );

    let empty_set = HashSet::new();
    let no_edits = HashMap::new();
    let heads = vec![(head.clone(), parse_and_validate_event(&head).unwrap())];

    let withdrawal = plan_cascading_withdrawals_with_sources(
        MemoryScope::Workspace,
        &heads,
        &empty_set,
        &no_edits,
        Some(&channels),
        Some(&verified_sources),
        200,
    );
    assert_eq!(withdrawal.tombstoned_slugs, vec!["skill/private-leak"]);
    assert_eq!(withdrawal.withdrawn_entries.len(), 1);
    assert_eq!(
        withdrawal.withdrawn_entries[0].reason,
        InvalidationReason::ScopeRevoked
    );

    // Same policy strips the entry during cross-agent consolidation too!
    let consolidator = Keys::generate();
    let policy = ConsolidationSourcePolicy {
        invalidated_ids: &empty_set,
        latest_edits: &no_edits,
        channels: Some(&channels),
        verified_sources: Some(&verified_sources),
    };
    let plan = consolidate_scope_with_policy(
        MemoryScope::Workspace,
        &[head],
        &consolidator.public_key().to_hex(),
        &ConsolidationConfig::default(),
        Some(&policy),
        200,
    );
    assert!(
        plan.writes.iter().all(|w| w.is_tombstone),
        "private-channel source with omitted SourceRef.channel_id must be stripped from consolidation"
    );
}
