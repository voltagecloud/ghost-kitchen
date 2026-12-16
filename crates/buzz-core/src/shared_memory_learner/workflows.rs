//! Scheduled workflow YAML builders (`kind:30620`) for the NIP-SM Learner and
//! Nightly Cross-Agent Consolidation.
//!
//! Every generated YAML targets Buzz's existing `buzz-workflow` scheduler:
//! - `trigger.on = schedule` with a UTC `cron` expression,
//! - a single `send_message` step with `reply_in_thread` omitted (`false`),
//! - a **pure literal** prompt text containing zero `{{` placeholders so
//!   `MessageAuthorship::for_step(..., true).is_scheduled_literal()` holds,
//! - an explicit `@<agent>` mention in the stored template so the relay emits
//!   `buzz:workflow-mention` and wakes the target agent,
//! - explicit trust-scope arguments (`--workspace` vs. `--channel <uuid>`) so
//!   workspace and restricted-channel schedules never cross-pollute.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::shared_memory::{is_lower_hex_64, MemoryScope};

use super::LearnerError;

/// Default UTC cron schedule for periodic workspace-public Learner runs (every 6h).
pub const DEFAULT_WORKSPACE_LEARN_CRON: &str = "0 */6 * * *";

/// Default UTC cron schedule for periodic per-channel Learner runs (every 6h, offset :30).
pub const DEFAULT_CHANNEL_LEARN_CRON: &str = "30 */6 * * *";

/// Default UTC cron schedule for nightly workspace cross-agent consolidation (04:15 UTC).
pub const DEFAULT_WORKSPACE_CONSOLIDATE_CRON: &str = "15 4 * * *";

/// Default UTC cron schedule for nightly per-channel cross-agent consolidation (04:45 UTC).
pub const DEFAULT_CHANNEL_CONSOLIDATE_CRON: &str = "45 4 * * *";

/// Operating mode of a scheduled NIP-SM workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LearnerWorkflowMode {
    /// Periodic trust-scope Learner + cascading withdrawal reconciliation.
    Learn,
    /// Nightly cross-agent consolidation (merge duplicates, split overgrown, retire stale).
    Consolidate,
}

/// Specification for generating a Buzz `kind:30620` scheduled workflow YAML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnerWorkflowSpec {
    /// Whether this schedule runs periodic Learning or Nightly Consolidation.
    pub mode: LearnerWorkflowMode,
    /// Trust scope bound into the workflow name and CLI flags.
    pub scope: MemoryScope,
    /// Channel display name of the agent to wake (without leading `@`, e.g. `"Learner"`).
    pub agent_name: String,
    /// UTC cron expression (5, 6, or 7 fields).
    pub cron: String,
    /// Lookback window in hours for `Learn` mode (clamped to `1..=720`).
    pub window_hours: u64,
    /// Whether `Learn` mode passes `--include-transcripts` (requires non-empty `transcript_agents`).
    pub include_transcripts: bool,
    /// Agent pubkeys (64-char lowercase hex) whose `NIP-AT` transcripts are decrypted when
    /// `include_transcripts` is `true`.
    #[serde(default)]
    pub transcript_agents: Vec<String>,
    /// Whether the workflow is enabled when created (`true` by default).
    pub enabled: bool,
}

impl LearnerWorkflowSpec {
    /// Create a specification with canonical defaults for `(mode, scope, agent_name)`.
    pub fn with_defaults(
        mode: LearnerWorkflowMode,
        scope: MemoryScope,
        agent_name: impl Into<String>,
    ) -> Self {
        let cron = match (mode, scope) {
            (LearnerWorkflowMode::Learn, MemoryScope::Workspace) => DEFAULT_WORKSPACE_LEARN_CRON,
            (LearnerWorkflowMode::Learn, MemoryScope::Channel { .. }) => DEFAULT_CHANNEL_LEARN_CRON,
            (LearnerWorkflowMode::Consolidate, MemoryScope::Workspace) => {
                DEFAULT_WORKSPACE_CONSOLIDATE_CRON
            }
            (LearnerWorkflowMode::Consolidate, MemoryScope::Channel { .. }) => {
                DEFAULT_CHANNEL_CONSOLIDATE_CRON
            }
        };
        Self {
            mode,
            scope,
            agent_name: agent_name.into(),
            cron: cron.to_string(),
            window_hours: 24,
            include_transcripts: false,
            transcript_agents: Vec::new(),
            enabled: true,
        }
    }

    /// Return the canonical workflow `name` produced for this `(mode, scope)`.
    pub fn workflow_name(&self) -> String {
        match (self.mode, self.scope) {
            (LearnerWorkflowMode::Learn, MemoryScope::Workspace) => {
                "shared-memory-learner-workspace".to_string()
            }
            (LearnerWorkflowMode::Learn, MemoryScope::Channel { channel_id }) => {
                format!(
                    "shared-memory-learner-channel-{}",
                    &channel_id.to_string()[..8]
                )
            }
            (LearnerWorkflowMode::Consolidate, MemoryScope::Workspace) => {
                "shared-memory-consolidate-workspace".to_string()
            }
            (LearnerWorkflowMode::Consolidate, MemoryScope::Channel { channel_id }) => {
                format!(
                    "shared-memory-consolidate-channel-{}",
                    &channel_id.to_string()[..8]
                )
            }
        }
    }

    /// Validate all fields fail-closed before rendering YAML.
    pub fn validate(&self) -> Result<(), LearnerError> {
        let name = self.agent_name.trim();
        if name.is_empty() || name.len() > 64 {
            return Err(LearnerError::InvalidWorkflowConfig(
                "agent_name must be 1..=64 bytes".into(),
            ));
        }
        if name.starts_with('@')
            || name.contains("{{")
            || name.contains("}}")
            || name
                .chars()
                .any(|c| c.is_control() || c == '\'' || c == '"')
        {
            return Err(LearnerError::InvalidWorkflowConfig(
                "agent_name must not start with '@' or contain quotes, control chars, or template braces".into(),
            ));
        }

        validate_cron_expression(&self.cron)?;

        if self.mode == LearnerWorkflowMode::Learn && !(1..=720).contains(&self.window_hours) {
            return Err(LearnerError::InvalidWorkflowConfig(
                "window_hours must be between 1 and 720".into(),
            ));
        }

        if self.include_transcripts {
            if self.mode != LearnerWorkflowMode::Learn {
                return Err(LearnerError::InvalidWorkflowConfig(
                    "include_transcripts is only valid for learn mode".into(),
                ));
            }
            if self.transcript_agents.is_empty() {
                return Err(LearnerError::InvalidWorkflowConfig(
                    "include_transcripts requires at least one transcript_agent pubkey".into(),
                ));
            }
        }
        for pk in &self.transcript_agents {
            if !is_lower_hex_64(pk) {
                return Err(LearnerError::InvalidWorkflowConfig(format!(
                    "transcript_agent must be a 64-char lowercase hex pubkey: {pk:?}"
                )));
            }
        }

        Ok(())
    }
}

/// Validate a 5-, 6-, or 7-field UTC cron expression including field syntax and numeric ranges.
fn validate_cron_expression(raw: &str) -> Result<(), LearnerError> {
    let cron = raw.trim();
    if cron.is_empty()
        || cron.contains("{{")
        || cron.contains("}}")
        || cron
            .chars()
            .any(|c| c.is_control() || c == '\'' || c == '"')
    {
        return Err(LearnerError::InvalidWorkflowConfig(
            "cron must be non-empty and must not contain quotes, control chars, or template braces"
                .into(),
        ));
    }

    let fields: Vec<&str> = cron.split_whitespace().collect();
    let ranges: &[(u32, u32)] = match fields.len() {
        5 => &[(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)],
        6 => &[(0, 59), (0, 59), (0, 23), (1, 31), (1, 12), (0, 7)],
        7 => &[
            (0, 59),
            (0, 59),
            (0, 23),
            (1, 31),
            (1, 12),
            (0, 7),
            (1970, 3000),
        ],
        n => {
            return Err(LearnerError::InvalidWorkflowConfig(format!(
                "cron must have 5, 6, or 7 fields (got {n}): {cron:?}"
            )));
        }
    };

    for (field, &(min, max)) in fields.iter().zip(ranges.iter()) {
        validate_cron_field(field, min, max)?;
    }
    Ok(())
}

fn validate_cron_field(field: &str, min: u32, max: u32) -> Result<(), LearnerError> {
    if field.is_empty() {
        return Err(LearnerError::InvalidWorkflowConfig(
            "empty cron field".into(),
        ));
    }
    for item in field.split(',') {
        if item.is_empty() {
            return Err(LearnerError::InvalidWorkflowConfig(format!(
                "malformed cron list in field {field:?}"
            )));
        }
        let mut slash_parts = item.split('/');
        let base = slash_parts.next().unwrap_or_default();
        if let Some(step_raw) = slash_parts.next() {
            if slash_parts.next().is_some() {
                return Err(LearnerError::InvalidWorkflowConfig(format!(
                    "invalid cron step syntax in {field:?}"
                )));
            }
            let step = parse_cron_uint(step_raw).ok_or_else(|| {
                LearnerError::InvalidWorkflowConfig(format!("invalid cron step {step_raw:?}"))
            })?;
            if step == 0 || step > max.saturating_sub(min).saturating_add(1) {
                return Err(LearnerError::InvalidWorkflowConfig(format!(
                    "cron step {step} out of range for {min}..={max}"
                )));
            }
        }

        if base == "*" {
            continue;
        }
        if let Some((start_raw, end_raw)) = base.split_once('-') {
            let start = parse_cron_uint(start_raw).ok_or_else(|| {
                LearnerError::InvalidWorkflowConfig(format!(
                    "invalid cron range start {start_raw:?}"
                ))
            })?;
            let end = parse_cron_uint(end_raw).ok_or_else(|| {
                LearnerError::InvalidWorkflowConfig(format!("invalid cron range end {end_raw:?}"))
            })?;
            if start < min || end > max || start > end {
                return Err(LearnerError::InvalidWorkflowConfig(format!(
                    "cron range {start}-{end} out of bounds for {min}..={max}"
                )));
            }
        } else {
            let val = parse_cron_uint(base).ok_or_else(|| {
                LearnerError::InvalidWorkflowConfig(format!("invalid cron value {base:?}"))
            })?;
            if val < min || val > max {
                return Err(LearnerError::InvalidWorkflowConfig(format!(
                    "cron value {val} out of bounds for {min}..={max}"
                )));
            }
        }
    }
    Ok(())
}

fn parse_cron_uint(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn format_transcript_flags(spec: &LearnerWorkflowSpec) -> String {
    if !spec.include_transcripts || spec.transcript_agents.is_empty() {
        return String::new();
    }
    let unique: BTreeSet<&str> = spec.transcript_agents.iter().map(String::as_str).collect();
    let mut out = String::from(" --include-transcripts");
    for pk in unique {
        out.push_str(" --transcript-agent ");
        out.push_str(pk);
    }
    out
}

/// Render a validated Buzz `kind:30620` scheduled workflow YAML definition.
///
/// The emitted YAML uses single-quoted scalars for all literal text, contains
/// zero `{{` template syntax (preserving `scheduled_literal` authority), and
/// binds the exact trust scope (`--workspace` vs. `--channel <uuid>`).
pub fn build_scheduled_workflow_yaml(spec: &LearnerWorkflowSpec) -> Result<String, LearnerError> {
    spec.validate()?;

    let agent = spec.agent_name.trim();
    let cron = spec.cron.trim();
    let name = spec.workflow_name();
    let transcripts_flag = format_transcript_flags(spec);

    let (description, step_id, step_name, prompt) = match (spec.mode, spec.scope) {
        (LearnerWorkflowMode::Learn, MemoryScope::Workspace) => (
            "Periodic NIP-SM shared-memory learner for open public workspace channels only"
                .to_string(),
            "run_workspace_learner",
            "Run workspace shared-memory learner",
            format!(
                "@{agent} Run the workspace-public NIP-SM shared-memory learner: execute `buzz mem shared learn --workspace --window-hours {}{transcripts_flag} --json`. Process only open, listed, non-DM, non-system workspace channels. Never read, cite, or cross-pollute private DMs or restricted channels. Reconcile NIP-09 deletions and edited sources first, filter low-signal chatter, rewrite repeat corrections in place, and report the summary.",
                spec.window_hours
            ),
        ),
        (LearnerWorkflowMode::Learn, MemoryScope::Channel { channel_id }) => (
            format!(
                "Periodic NIP-SM shared-memory learner isolated strictly to channel {channel_id}"
            ),
            "run_channel_learner",
            "Run restricted-channel shared-memory learner",
            format!(
                "@{agent} Run the channel-isolated NIP-SM shared-memory learner for channel {channel_id}: execute `buzz mem shared learn --channel {channel_id} --window-hours {}{transcripts_flag} --json`. Read only this non-DM channel; never read, cite, or leak DMs or other channels into workspace or foreign scopes. Reconcile deletions and edits first, filter low-signal chatter, rewrite repeat corrections in place, and report the summary.",
                spec.window_hours
            ),
        ),
        (LearnerWorkflowMode::Consolidate, MemoryScope::Workspace) => (
            "Nightly cross-agent NIP-SM consolidation for workspace-scoped shared memory"
                .to_string(),
            "run_workspace_consolidation",
            "Run nightly workspace shared-memory consolidation",
            format!(
                "@{agent} Run nightly cross-agent NIP-SM consolidation for workspace scope: execute `buzz mem shared reconcile --workspace --json` followed by `buzz mem shared consolidate --workspace --json`. Merge duplicate skills across agents, split overgrown skills into focused sub-skills, retire stale unreinforced entries, never touch restricted channels or DMs, and report the consolidation summary."
            ),
        ),
        (LearnerWorkflowMode::Consolidate, MemoryScope::Channel { channel_id }) => (
            format!(
                "Nightly cross-agent NIP-SM consolidation isolated strictly to channel {channel_id}"
            ),
            "run_channel_consolidation",
            "Run nightly restricted-channel consolidation",
            format!(
                "@{agent} Run nightly cross-agent NIP-SM consolidation for channel {channel_id}: execute `buzz mem shared reconcile --channel {channel_id} --json` followed by `buzz mem shared consolidate --channel {channel_id} --json`. Merge duplicate skills across agents within this channel only, split overgrown skills, retire stale entries, never cross-pollute workspace or other channels, and report the summary."
            ),
        ),
    };

    // Defensive invariant: literal scheduled prompts must never contain `{{`.
    if prompt.contains("{{") {
        return Err(LearnerError::InvalidWorkflowConfig(
            "rendered scheduled prompt must remain literal (no template braces)".into(),
        ));
    }

    let enabled = if spec.enabled { "true" } else { "false" };
    Ok(format!(
        "name: '{name}'\n\
         description: '{description}'\n\
         enabled: {enabled}\n\
         trigger:\n\
         \x20\x20on: schedule\n\
         \x20\x20cron: '{cron}'\n\
         steps:\n\
         \x20\x20- id: {step_id}\n\
         \x20\x20\x20\x20name: '{step_name}'\n\
         \x20\x20\x20\x20action: send_message\n\
         \x20\x20\x20\x20text: '{prompt}'\n"
    ))
}
