//! Owner-signed, single-use workflow draft authorization for isolated direct jobs.
//!
//! Direct HTTP job launches (`POST /v1/jobs/start`) use HTTP ingest with
//! `job_events.owner`/`grant` absent, so neither bearer access, ingest settings,
//! `auth_tag`, an ordinary controller grant, nor untrusted env/job text proves
//! exact owner approval of a workflow draft PR.
//!
//! This module defines the purpose-specific Nostr event contract (kind `24212`):
//! - **v1** (`purpose = "buzz:workflow-draft:v1"`, `version = 1`): single-file
//!   `.github/workflows/*.y(a)ml` authorization (`#278` / `#281`).
//! - **v2** (`purpose = "buzz:workflow-draft:v2"`, `version = 2`): two-phase
//!   isolated workflow proposal authorization binding sorted unique exact ASCII
//!   repo-relative `paths`, `candidate_tree`, `patch_sha256`, and
//!   `draft_only = true`, issued by the enrolled owner after proposal review
//!   and independent of worker text.
//!
//! Both versions enforce strict verification bound to the enrolled
//! `developer.owner` and exact direct-job launch scope, and use linear
//! consuming typestates so single-use replay protection must be durably
//! recorded before emitting `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.

use std::collections::HashSet;

use nostr::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::job_events::{ScopeIds, MAX_CREATED_AT_SKEW_SECS, MAX_GRANT_LIFETIME_SECS};

/// Ephemeral Nostr event kind for owner-signed workflow draft authorizations.
pub const KIND: u16 = 24212;

/// Domain-separating purpose string for v1 single-file workflow drafts.
pub const PURPOSE: &str = "buzz:workflow-draft:v1";

/// Supported v1 payload schema version.
pub const VERSION: u32 = 1;

/// Domain-separating purpose string for v2 two-phase workflow draft proposals.
pub const PURPOSE_V2: &str = "buzz:workflow-draft:v2";

/// Supported v2 payload schema version.
pub const VERSION_V2: u32 = 2;

/// Maximum number of paths permitted in a v2 workflow draft payload.
pub const MAX_V2_PATHS: usize = 64;

/// Maximum byte length of any single repo-relative path in a v2 payload.
const MAX_V2_PATH_BYTES: usize = 256;

/// Only supported merge mode for owner-authorized workflow drafts (#278).
pub const MERGE_MODE: &str = "human_manual";

/// Maximum accepted byte length of the signed JSON content.
pub const MAX_CONTENT_BYTES: usize = 16 * 1024;

/// Maximum remaining lifetime accepted on a workflow draft authorization (4 hours).
pub const MAX_LIFETIME_SECS: u64 = MAX_GRANT_LIFETIME_SECS;

/// Maximum accepted repository string length.
const MAX_REPOSITORY_BYTES: usize = 256;

/// Why an owner-signed workflow draft authorization was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkflowDraftError {
    /// The Nostr event is not kind `24212`.
    #[error("workflow draft event has wrong kind")]
    WrongKind,
    /// Event ID or BIP-340 Schnorr signature verification failed.
    #[error("workflow draft signature verification failed")]
    InvalidSignature,
    /// The event signer or payload owner does not match the enrolled developer owner.
    #[error("workflow draft signer does not match enrolled developer owner")]
    OwnerMismatch,
    /// Event tags are missing, duplicated, malformed, or outside the allowlist.
    #[error("workflow draft event tags are invalid")]
    BadTag,
    /// Event content exceeds [`MAX_CONTENT_BYTES`].
    #[error("workflow draft payload exceeds maximum size")]
    ContentTooLarge,
    /// Event content is not valid JSON matching the expected payload schema.
    #[error("workflow draft payload is malformed")]
    MalformedPayload,
    /// Payload schema version is not supported for the event purpose.
    #[error("workflow draft payload version is unsupported")]
    UnsupportedVersion,
    /// Payload purpose does not match the event purpose tag.
    #[error("workflow draft payload purpose is invalid")]
    WrongPurpose,
    /// Signed payload does not match the exact direct-job launch scope.
    #[error("workflow draft payload does not match launch scope")]
    ScopeMismatch,
    /// One of the workflow draft fields failed strict format validation.
    #[error("workflow draft field is invalid: {0}")]
    InvalidField(&'static str),
    /// The authorization has expired or `created_at` is at/after `expires`.
    #[error("workflow draft authorization is expired")]
    Expired,
    /// `created_at` is too far in the future relative to `now`.
    #[error("workflow draft created_at exceeds allowed clock skew")]
    Stale,
    /// Remaining lifetime exceeds [`MAX_LIFETIME_SECS`] or the outer grant expiry.
    #[error("workflow draft expiry exceeds maximum allowed lifetime")]
    ExpiryTooLong,
    /// Signing or serialization failed.
    #[error("could not build workflow draft event")]
    Build,
}

fn deserialize_non_null_opt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// Purpose-specific v1 JSON payload signed in `event.content` by `developer.owner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedWorkflowDraftPayload {
    /// Schema version; must be [`VERSION`] (`1`).
    pub version: u32,
    /// Domain-separating purpose; must be [`PURPOSE`] (`"buzz:workflow-draft:v1"`).
    pub purpose: String,
    /// Enrolled developer ID in the manager config.
    pub developer: String,
    /// Lowercase 64-hex public key of the authorizing `developer.owner`.
    pub owner: String,
    /// Lowercase 64-hex public key of the assigned agent.
    pub agent: String,
    /// Non-nil channel UUID of the direct job thread.
    pub channel_id: Uuid,
    /// Lowercase 64-hex event ID of the direct job thread root.
    pub thread_root: String,
    /// Exact job scope (`kitchen`, `run`, `session`, `attempt`, `project`).
    pub scope: ScopeIds,
    /// Target `OWNER/REPO` repository.
    pub repository: String,
    /// Target base branch/ref name (e.g., `"main"`).
    pub base_ref: String,
    /// Pinned 40-char lowercase hex base commit SHA.
    pub base: String,
    /// Exact workflow file path directly under `.github/workflows/*.y(a)ml`.
    pub path: String,
    /// Exact 64-char lowercase hex SHA-256 of the authorized workflow file bytes.
    pub content_sha256: String,
    /// Optional inert template path in `base` that the workflow must match byte-for-byte.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_opt"
    )]
    pub template_path: Option<String>,
    /// Assigned Order Up branch (`order-up/pa-<run[:8]>-<run[:8]>`).
    pub branch: String,
    /// Wall-clock expiry in Unix seconds (strictly in the future, bounded).
    pub expires: u64,
    /// Required merge mode; must be [`MERGE_MODE`] (`"human_manual"`).
    pub merge_mode: String,
}

/// Purpose-specific v2 JSON payload signed in `event.content` by `developer.owner`
/// after inspecting a retained two-phase workflow proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedWorkflowDraftPayloadV2 {
    /// Schema version; must be [`VERSION_V2`] (`2`).
    pub version: u32,
    /// Domain-separating purpose; must be [`PURPOSE_V2`] (`"buzz:workflow-draft:v2"`).
    pub purpose: String,
    /// Enrolled developer ID in the manager config.
    pub developer: String,
    /// Lowercase 64-hex public key of the authorizing `developer.owner`.
    pub owner: String,
    /// Lowercase 64-hex public key of the assigned agent.
    pub agent: String,
    /// Non-nil channel UUID of the direct job thread.
    pub channel_id: Uuid,
    /// Lowercase 64-hex event ID of the direct job thread root.
    pub thread_root: String,
    /// Exact job scope (`kitchen`, `run`, `session`, `attempt`, `project`).
    pub scope: ScopeIds,
    /// Target `OWNER/REPO` repository.
    pub repository: String,
    /// Target base branch/ref name (e.g., `"main"`).
    pub base_ref: String,
    /// Pinned 40-char lowercase hex base commit SHA.
    pub base: String,
    /// Sorted unique exact ASCII repo-relative paths approved for this candidate.
    pub paths: Vec<String>,
    /// Exact 40-char lowercase hex Git tree OID of the verified candidate tree.
    pub candidate_tree: String,
    /// Exact 64-char lowercase hex SHA-256 of the privately retained patch bytes.
    pub patch_sha256: String,
    /// Must be `true`; only draft PR publication is permitted.
    pub draft_only: bool,
    /// Assigned Order Up branch (`order-up/pa-<run[:8]>-<run[:8]>`).
    pub branch: String,
    /// Wall-clock expiry in Unix seconds (strictly in the future, bounded).
    pub expires: u64,
    /// Required merge mode; must be [`MERGE_MODE`] (`"human_manual"`).
    pub merge_mode: String,
}

/// Normalized #278 v1 workflow draft scope delivered to the provider container via
/// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT` (never to `tools`).
///
/// Matches `parse_workflow_draft` in `voltage/images/buzz-agent/job-git.py`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedWorkflowDraft {
    /// Target `OWNER/REPO` repository.
    pub repository: String,
    /// Target base branch/ref name.
    pub base_ref: String,
    /// Pinned 40-char lowercase hex base commit SHA.
    pub base: String,
    /// Exact workflow file path directly under `.github/workflows/*.y(a)ml`.
    pub path: String,
    /// Exact 64-char lowercase hex SHA-256 of the authorized workflow file bytes.
    pub content_sha256: String,
    /// Optional inert template path in `base`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_non_null_opt"
    )]
    pub template_path: Option<String>,
    /// Full lowercase run UUID.
    pub run: String,
    /// Assigned Order Up branch (`order-up/pa-<run[:8]>-<run[:8]>`).
    pub branch: String,
    /// Lowercase 64-hex public key of the authorizing `developer.owner`.
    pub owner: String,
    /// Wall-clock expiry in Unix seconds.
    pub expires: u64,
    /// Required merge mode (`"human_manual"`).
    pub merge_mode: String,
}

impl NormalizedWorkflowDraft {
    /// Re-validate every field of a normalized v1 scope against expected launch
    /// invariants (used fail-closed by `buzz-backend-kubernetes::job_journal`).
    pub fn validate(
        &self,
        expected_owner: &PublicKey,
        expected_run: &str,
        expected_repository: &str,
        max_expires: Option<u64>,
        now: u64,
    ) -> Result<(), WorkflowDraftError> {
        if self.owner != expected_owner.to_hex() {
            return Err(WorkflowDraftError::OwnerMismatch);
        }
        if !is_valid_repository(&self.repository) || self.repository != expected_repository {
            return Err(WorkflowDraftError::InvalidField("repository"));
        }
        if !is_valid_base_ref(&self.base_ref) {
            return Err(WorkflowDraftError::InvalidField("base_ref"));
        }
        if !is_valid_oid(&self.base) {
            return Err(WorkflowDraftError::InvalidField("base"));
        }
        if !is_valid_workflow_path(&self.path) {
            return Err(WorkflowDraftError::InvalidField("path"));
        }
        if !is_valid_sha256(&self.content_sha256) {
            return Err(WorkflowDraftError::InvalidField("content_sha256"));
        }
        if let Some(tpl) = self.template_path.as_deref() {
            if !is_valid_template_path(tpl) || tpl == self.path {
                return Err(WorkflowDraftError::InvalidField("template_path"));
            }
        }
        if !is_valid_run_id(&self.run) || self.run != expected_run {
            return Err(WorkflowDraftError::InvalidField("run"));
        }
        let expected_branch = expected_branch_for_run(&self.run);
        if !is_valid_branch(&self.branch) || self.branch != expected_branch {
            return Err(WorkflowDraftError::InvalidField("branch"));
        }
        if self.merge_mode != MERGE_MODE {
            return Err(WorkflowDraftError::InvalidField("merge_mode"));
        }
        check_expiry(self.expires, max_expires, now)?;
        Ok(())
    }
}

/// Normalized v2 two-phase workflow draft scope delivered to the trusted
/// publisher / provider container via `BUZZ_JOB_EVENT_WORKFLOW_DRAFT` (never to `tools`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedWorkflowDraftV2 {
    /// Schema version (`2`).
    pub version: u32,
    /// Domain-separating purpose (`"buzz:workflow-draft:v2"`).
    pub purpose: String,
    /// Target `OWNER/REPO` repository.
    pub repository: String,
    /// Target base branch/ref name.
    pub base_ref: String,
    /// Pinned 40-char lowercase hex base commit SHA.
    pub base: String,
    /// Sorted unique exact ASCII repo-relative paths.
    pub paths: Vec<String>,
    /// Exact 40-char lowercase hex Git tree OID of the candidate tree.
    pub candidate_tree: String,
    /// Exact 64-char lowercase hex SHA-256 of the privately retained patch bytes.
    pub patch_sha256: String,
    /// Must be `true`; only draft PR publication is permitted.
    pub draft_only: bool,
    /// Full lowercase run UUID.
    pub run: String,
    /// Assigned Order Up branch (`order-up/pa-<run[:8]>-<run[:8]>`).
    pub branch: String,
    /// Lowercase 64-hex public key of the authorizing `developer.owner`.
    pub owner: String,
    /// Wall-clock expiry in Unix seconds.
    pub expires: u64,
    /// Required merge mode (`"human_manual"`).
    pub merge_mode: String,
}

impl NormalizedWorkflowDraftV2 {
    /// Re-validate every field of a normalized v2 scope against expected launch
    /// invariants.
    pub fn validate(
        &self,
        expected_owner: &PublicKey,
        expected_run: &str,
        expected_repository: &str,
        max_expires: Option<u64>,
        now: u64,
    ) -> Result<(), WorkflowDraftError> {
        if self.version != VERSION_V2 {
            return Err(WorkflowDraftError::UnsupportedVersion);
        }
        if self.purpose != PURPOSE_V2 {
            return Err(WorkflowDraftError::WrongPurpose);
        }
        if self.owner != expected_owner.to_hex() {
            return Err(WorkflowDraftError::OwnerMismatch);
        }
        if !is_valid_repository(&self.repository) || self.repository != expected_repository {
            return Err(WorkflowDraftError::InvalidField("repository"));
        }
        if !is_valid_base_ref(&self.base_ref) {
            return Err(WorkflowDraftError::InvalidField("base_ref"));
        }
        if !is_valid_oid(&self.base) {
            return Err(WorkflowDraftError::InvalidField("base"));
        }
        validate_v2_paths(&self.paths)?;
        if !is_valid_oid(&self.candidate_tree) {
            return Err(WorkflowDraftError::InvalidField("candidate_tree"));
        }
        if !is_valid_sha256(&self.patch_sha256) {
            return Err(WorkflowDraftError::InvalidField("patch_sha256"));
        }
        if !self.draft_only {
            return Err(WorkflowDraftError::InvalidField("draft_only"));
        }
        if !is_valid_run_id(&self.run) || self.run != expected_run {
            return Err(WorkflowDraftError::InvalidField("run"));
        }
        let expected_branch = expected_branch_for_run(&self.run);
        if !is_valid_branch(&self.branch) || self.branch != expected_branch {
            return Err(WorkflowDraftError::InvalidField("branch"));
        }
        if self.merge_mode != MERGE_MODE {
            return Err(WorkflowDraftError::InvalidField("merge_mode"));
        }
        check_expiry(self.expires, max_expires, now)?;
        Ok(())
    }
}

/// Wrapped enum of normalized workflow draft scopes (v1 or v2) carried in
/// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NormalizedWorkflowDraftScope {
    /// V2 two-phase workflow draft proposal authorization.
    V2(NormalizedWorkflowDraftV2),
    /// V1 single-file workflow draft authorization (#278/#281).
    V1(NormalizedWorkflowDraft),
}

impl NormalizedWorkflowDraftScope {
    /// Wall-clock expiry in Unix seconds.
    pub fn expires(&self) -> u64 {
        match self {
            Self::V1(v1) => v1.expires,
            Self::V2(v2) => v2.expires,
        }
    }

    /// Re-validate every field against expected launch invariants.
    pub fn validate(
        &self,
        expected_owner: &PublicKey,
        expected_run: &str,
        expected_repository: &str,
        max_expires: Option<u64>,
        now: u64,
    ) -> Result<(), WorkflowDraftError> {
        match self {
            Self::V1(v1) => v1.validate(
                expected_owner,
                expected_run,
                expected_repository,
                max_expires,
                now,
            ),
            Self::V2(v2) => v2.validate(
                expected_owner,
                expected_run,
                expected_repository,
                max_expires,
                now,
            ),
        }
    }

    /// Serialize into canonical normalized JSON for `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
    pub fn to_env_json(&self) -> Result<String, WorkflowDraftError> {
        serde_json::to_string(self).map_err(|_| WorkflowDraftError::Build)
    }
}

/// Wire request payload for `job_events.workflow_proposal` on `POST /v1/jobs/start`
/// (Order Up `#402` proposal-only launch contract; no owner approval event yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowProposalRequest {
    /// Pinned full lowercase 40-hex Git base commit OID.
    pub base: String,
    /// Non-empty exact ASCII repo-relative paths permitted for this proposal launch.
    pub paths: Vec<String>,
    /// Wall-clock expiry in Unix seconds.
    pub expires_at: u64,
}

/// Manager-verified, normalized proposal-only workflow launch scope delivered to
/// the `agent` provider container via `BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL`
/// (never to `tools`, harness, adapters, or MCP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedWorkflowProposal {
    /// Enrolled developer ID in the manager config.
    pub developer: String,
    /// Lowercase 64-hex public key of the enrolled `developer.owner`.
    pub owner: String,
    /// Lowercase 64-hex public key of the assigned agent.
    pub agent: String,
    /// Non-nil channel UUID of the direct job thread.
    pub channel_id: Uuid,
    /// Lowercase 64-hex event ID of the direct job thread root.
    pub thread_root: String,
    /// Exact job scope (`kitchen`, `run`, `session`, `attempt`, `project`).
    pub scope: ScopeIds,
    /// Target `OWNER/REPO` repository.
    pub repository: String,
    /// Assigned Order Up branch (`order-up/pa-<run[:8]>-<run[:8]>`).
    pub branch: String,
    /// Pinned full lowercase 40-hex Git base commit OID.
    pub base: String,
    /// Strictly sorted, unique, case-collision-free exact ASCII repo-relative paths.
    pub paths: Vec<String>,
    /// Wall-clock expiry in Unix seconds.
    pub expires_at: u64,
}

impl NormalizedWorkflowProposal {
    /// Re-validate every field of a normalized proposal-only launch scope against
    /// the expected launch context (used fail-closed by `buzz-backend-kubernetes::job_journal`).
    pub fn validate(&self, expected: &ExpectedLaunch<'_>) -> Result<(), WorkflowDraftError> {
        if expected.developer.trim().is_empty()
            || expected.channel_id.is_nil()
            || expected.agent == expected.owner
            || expected.scope.validate().is_err()
            || !is_valid_run_id(&expected.scope.run)
            || !is_valid_repository(expected.repository)
        {
            return Err(WorkflowDraftError::ScopeMismatch);
        }
        if self.developer != expected.developer
            || self.owner != expected.owner.to_hex()
            || self.agent != expected.agent.to_hex()
            || self.channel_id != expected.channel_id
            || self.thread_root != expected.thread_root.to_hex()
            || self.scope != *expected.scope
            || self.repository != expected.repository
        {
            return Err(WorkflowDraftError::ScopeMismatch);
        }
        let expected_branch = expected_branch_for_run(&expected.scope.run);
        if !is_valid_branch(&expected_branch) || self.branch != expected_branch {
            return Err(WorkflowDraftError::InvalidField("branch"));
        }
        if !is_valid_oid(&self.base) {
            return Err(WorkflowDraftError::InvalidField("base"));
        }
        validate_v2_paths(&self.paths)?;
        if self.expires_at <= expected.now {
            return Err(WorkflowDraftError::Expired);
        }
        if self.expires_at.saturating_sub(expected.now) > MAX_LIFETIME_SECS {
            return Err(WorkflowDraftError::ExpiryTooLong);
        }
        if let Some(max) = expected.max_expires {
            if self.expires_at > max {
                return Err(WorkflowDraftError::ExpiryTooLong);
            }
        }
        Ok(())
    }

    /// Serialize into canonical JSON for `BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL`.
    pub fn to_env_json(&self) -> Result<String, WorkflowDraftError> {
        serde_json::to_string(self).map_err(|_| WorkflowDraftError::Build)
    }
}

/// Validator-issued proof that a `job_events.workflow_proposal` launch request
/// passed all scope, path, OID, and expiry checks.
///
/// Intentionally non-`Clone` and non-`Copy` so it is consumed once when emitting
/// `BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL`.
#[derive(Debug)]
pub struct ValidatedWorkflowProposal {
    normalized: NormalizedWorkflowProposal,
}

impl ValidatedWorkflowProposal {
    /// Inspect the normalized proposal scope (e.g., to bind into the journal pin).
    pub fn normalized(&self) -> &NormalizedWorkflowProposal {
        &self.normalized
    }

    /// Consume the proof and emit the canonical JSON for `BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL`.
    pub fn into_env_json(self) -> Result<String, WorkflowDraftError> {
        self.normalized.to_env_json()
    }
}

/// Validate a `job_events.workflow_proposal` request against the trusted direct-job
/// launch context and return a single-use [`ValidatedWorkflowProposal`] proof.
pub fn validate_workflow_proposal(
    request: &WorkflowProposalRequest,
    expected: &ExpectedLaunch<'_>,
) -> Result<ValidatedWorkflowProposal, WorkflowDraftError> {
    if expected.developer.trim().is_empty()
        || expected.channel_id.is_nil()
        || expected.agent == expected.owner
        || expected.scope.validate().is_err()
        || !is_valid_run_id(&expected.scope.run)
        || !is_valid_repository(expected.repository)
    {
        return Err(WorkflowDraftError::ScopeMismatch);
    }
    if !is_valid_oid(&request.base) {
        return Err(WorkflowDraftError::InvalidField("base"));
    }
    if request.paths.is_empty() || request.paths.len() > MAX_V2_PATHS {
        return Err(WorkflowDraftError::InvalidField("paths"));
    }
    let mut lower_seen: HashSet<String> = HashSet::with_capacity(request.paths.len());
    for path in &request.paths {
        if !is_valid_v2_repo_path(path) {
            return Err(WorkflowDraftError::InvalidField("paths"));
        }
        if !lower_seen.insert(path.to_ascii_lowercase()) {
            return Err(WorkflowDraftError::InvalidField("paths"));
        }
    }
    let mut sorted_paths = request.paths.clone();
    sorted_paths.sort();

    if request.expires_at <= expected.now {
        return Err(WorkflowDraftError::Expired);
    }
    if request.expires_at.saturating_sub(expected.now) > MAX_LIFETIME_SECS {
        return Err(WorkflowDraftError::ExpiryTooLong);
    }
    if let Some(max) = expected.max_expires {
        if request.expires_at > max {
            return Err(WorkflowDraftError::ExpiryTooLong);
        }
    }
    let branch = expected_branch_for_run(&expected.scope.run);
    if !is_valid_branch(&branch) {
        return Err(WorkflowDraftError::InvalidField("branch"));
    }
    let normalized = NormalizedWorkflowProposal {
        developer: expected.developer.to_owned(),
        owner: expected.owner.to_hex(),
        agent: expected.agent.to_hex(),
        channel_id: expected.channel_id,
        thread_root: expected.thread_root.to_hex(),
        scope: expected.scope.clone(),
        repository: expected.repository.to_owned(),
        branch,
        base: request.base.clone(),
        paths: sorted_paths,
        expires_at: request.expires_at,
    };
    normalized.validate(expected)?;
    Ok(ValidatedWorkflowProposal { normalized })
}

/// Trusted launch context against which a signed workflow draft event is verified.
#[derive(Debug, Clone, Copy)]
pub struct ExpectedLaunch<'a> {
    /// Enrolled developer ID.
    pub developer: &'a str,
    /// Enrolled `developer.owner` public key.
    pub owner: PublicKey,
    /// Assigned agent public key (distinct from `owner`).
    pub agent: PublicKey,
    /// Direct-job channel UUID.
    pub channel_id: Uuid,
    /// Direct-job thread root event ID.
    pub thread_root: EventId,
    /// Direct-job scope IDs (`kitchen`, `run`, `session`, `attempt`, `project`).
    pub scope: &'a ScopeIds,
    /// Normalized direct-job target repository (`OWNER/REPO`).
    pub repository: &'a str,
    /// Optional upper bound on expiry (e.g. outer Nostr `ScopeGrant::expires_at`).
    pub max_expires: Option<u64>,
    /// Current Unix wall-clock timestamp in seconds.
    pub now: u64,
}

/// Validator-issued proof that an owner-signed v1 workflow draft event matched
/// every cryptographic, scope, and policy invariant.
///
/// This type is intentionally non-`Clone` and non-`Copy` and must be consumed
/// once through [`VerifiedWorkflowDraft::consume_with`] (recording durable
/// replay protection) before the normalized environment value can be emitted.
///
/// ```compile_fail
/// use buzz_sdk::workflow_draft::{ConsumedWorkflowDraft, VerifiedWorkflowDraft};
///
/// fn reuse(proof: VerifiedWorkflowDraft) {
///     let _a = proof.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
///     let _b = proof.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
/// }
/// ```
#[derive(Debug)]
pub struct VerifiedWorkflowDraft {
    event_id: EventId,
    normalized: NormalizedWorkflowDraft,
}

impl VerifiedWorkflowDraft {
    /// The verified Nostr event ID (used as the durable single-use replay key).
    pub fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Wall-clock expiry in Unix seconds.
    pub fn expires(&self) -> u64 {
        self.normalized.expires
    }

    /// Borrow the validated, normalized #278 v1 scope (e.g. for journal pin binding).
    pub fn normalized(&self) -> &NormalizedWorkflowDraft {
        &self.normalized
    }

    /// Synchronously consume this proof by recording single-use replay protection.
    pub fn into_consumed<E>(
        self,
        record_use: impl FnOnce(EventId, u64) -> Result<(), E>,
    ) -> Result<ConsumedWorkflowDraft, E> {
        record_use(self.event_id, self.normalized.expires)?;
        Ok(ConsumedWorkflowDraft {
            normalized: self.normalized,
        })
    }

    /// Asynchronously consume this proof by recording single-use replay protection.
    pub async fn consume_with<F, Fut, E>(self, record_use: F) -> Result<ConsumedWorkflowDraft, E>
    where
        F: FnOnce(EventId, u64) -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        record_use(self.event_id, self.normalized.expires).await?;
        Ok(ConsumedWorkflowDraft {
            normalized: self.normalized,
        })
    }
}

/// Proof that a [`VerifiedWorkflowDraft`] has been durably consumed for
/// single-use replay protection and may now be serialized once into
/// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
///
/// ```compile_fail
/// use buzz_sdk::workflow_draft::ConsumedWorkflowDraft;
///
/// fn reuse(consumed: ConsumedWorkflowDraft) {
///     let _a = consumed.into_env_json().unwrap();
///     let _b = consumed.into_env_json().unwrap();
/// }
/// ```
#[derive(Debug)]
pub struct ConsumedWorkflowDraft {
    normalized: NormalizedWorkflowDraft,
}

impl ConsumedWorkflowDraft {
    /// Consume this proof once to produce the normalized JSON value for
    /// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
    pub fn into_env_json(self) -> Result<String, WorkflowDraftError> {
        serde_json::to_string(&self.normalized).map_err(|_| WorkflowDraftError::Build)
    }
}

/// Validator-issued proof that an owner-signed v1 or v2 workflow draft event
/// matched every cryptographic, scope, and policy invariant.
///
/// Non-`Clone` and non-`Copy`: must be consumed once via
/// [`VerifiedWorkflowDraftAny::consume_with`] or
/// [`VerifiedWorkflowDraftAny::into_consumed`].
///
/// ```compile_fail
/// use buzz_sdk::workflow_draft::VerifiedWorkflowDraftAny;
///
/// fn reuse(proof: VerifiedWorkflowDraftAny) {
///     let _a = proof.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
///     let _b = proof.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
/// }
/// ```
#[derive(Debug)]
pub struct VerifiedWorkflowDraftAny {
    event_id: EventId,
    normalized: NormalizedWorkflowDraftScope,
}

impl VerifiedWorkflowDraftAny {
    /// The verified Nostr event ID (used as the durable single-use replay key).
    pub fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Wall-clock expiry in Unix seconds.
    pub fn expires(&self) -> u64 {
        self.normalized.expires()
    }

    /// Borrow the validated, normalized scope (v1 or v2).
    pub fn normalized(&self) -> &NormalizedWorkflowDraftScope {
        &self.normalized
    }

    /// Synchronously consume this proof by recording single-use replay protection.
    pub fn into_consumed<E>(
        self,
        record_use: impl FnOnce(EventId, u64) -> Result<(), E>,
    ) -> Result<ConsumedWorkflowDraftAny, E> {
        record_use(self.event_id, self.normalized.expires())?;
        Ok(ConsumedWorkflowDraftAny {
            normalized: self.normalized,
        })
    }

    /// Asynchronously consume this proof by recording single-use replay protection.
    pub async fn consume_with<F, Fut, E>(self, record_use: F) -> Result<ConsumedWorkflowDraftAny, E>
    where
        F: FnOnce(EventId, u64) -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        record_use(self.event_id, self.normalized.expires()).await?;
        Ok(ConsumedWorkflowDraftAny {
            normalized: self.normalized,
        })
    }
}

/// Proof that a [`VerifiedWorkflowDraftAny`] has been durably consumed once for
/// replay protection and may now be serialized once into
/// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
///
/// ```compile_fail
/// use buzz_sdk::workflow_draft::ConsumedWorkflowDraftAny;
///
/// fn reuse(consumed: ConsumedWorkflowDraftAny) {
///     let _a = consumed.into_env_json().unwrap();
///     let _b = consumed.into_env_json().unwrap();
/// }
/// ```
#[derive(Debug)]
pub struct ConsumedWorkflowDraftAny {
    normalized: NormalizedWorkflowDraftScope,
}

impl ConsumedWorkflowDraftAny {
    /// Consume this proof once to produce the normalized JSON value for
    /// `BUZZ_JOB_EVENT_WORKFLOW_DRAFT`.
    pub fn into_env_json(self) -> Result<String, WorkflowDraftError> {
        self.normalized.to_env_json()
    }
}

/// Sign a v1 [`SignedWorkflowDraftPayload`] as `owner` into a kind [`KIND`] Nostr event.
pub fn sign_event(
    owner: &Keys,
    payload: &SignedWorkflowDraftPayload,
    created_at: Timestamp,
) -> Result<Event, WorkflowDraftError> {
    sign_with_purpose(owner, payload, PURPOSE, payload.expires, created_at)
}

/// Sign a v2 [`SignedWorkflowDraftPayloadV2`] as `owner` into a kind [`KIND`] Nostr event.
pub fn sign_event_v2(
    owner: &Keys,
    payload: &SignedWorkflowDraftPayloadV2,
    created_at: Timestamp,
) -> Result<Event, WorkflowDraftError> {
    sign_with_purpose(owner, payload, PURPOSE_V2, payload.expires, created_at)
}

fn sign_with_purpose<T: Serialize>(
    owner: &Keys,
    payload: &T,
    purpose: &str,
    expires: u64,
    created_at: Timestamp,
) -> Result<Event, WorkflowDraftError> {
    let content = serde_json::to_string(payload).map_err(|_| WorkflowDraftError::Build)?;
    if content.len() > MAX_CONTENT_BYTES {
        return Err(WorkflowDraftError::ContentTooLarge);
    }
    let purpose_tag = Tag::parse(["purpose", purpose]).map_err(|_| WorkflowDraftError::Build)?;
    let exp_tag =
        Tag::parse(["expiration", &expires.to_string()]).map_err(|_| WorkflowDraftError::Build)?;
    EventBuilder::new(Kind::Custom(KIND), content)
        .tags([purpose_tag, exp_tag])
        .custom_created_at(created_at)
        .sign_with_keys(owner)
        .map_err(|_| WorkflowDraftError::Build)
}

fn verify_outer_envelope<'a>(
    event: &'a Event,
    expected: &ExpectedLaunch<'_>,
) -> Result<(&'a str, u64), WorkflowDraftError> {
    if event.kind != Kind::Custom(KIND) {
        return Err(WorkflowDraftError::WrongKind);
    }
    if event.pubkey != expected.owner {
        return Err(WorkflowDraftError::OwnerMismatch);
    }
    if expected.agent == expected.owner || expected.channel_id.is_nil() {
        return Err(WorkflowDraftError::ScopeMismatch);
    }
    event
        .verify()
        .map_err(|_| WorkflowDraftError::InvalidSignature)?;

    if event.content.len() > MAX_CONTENT_BYTES {
        return Err(WorkflowDraftError::ContentTooLarge);
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut purpose: Option<&'a str> = None;
    let mut tag_expiration: Option<u64> = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let name = parts.first().map(String::as_str).unwrap_or_default();
        if !seen.insert(name) {
            return Err(WorkflowDraftError::BadTag);
        }
        match parts {
            [k, v] if k == "purpose" && (v == PURPOSE || v == PURPOSE_V2) => {
                purpose = Some(v.as_str());
            }
            [k, v] if k == "expiration" => {
                let canonical = v == "0" || (!v.starts_with('0') && !v.starts_with('+'));
                let parsed = v
                    .parse::<u64>()
                    .ok()
                    .filter(|_| canonical)
                    .ok_or(WorkflowDraftError::BadTag)?;
                tag_expiration = Some(parsed);
            }
            _ => return Err(WorkflowDraftError::BadTag),
        }
    }
    let Some(purpose) = purpose else {
        return Err(WorkflowDraftError::BadTag);
    };
    let Some(tag_exp) = tag_expiration else {
        return Err(WorkflowDraftError::BadTag);
    };
    Ok((purpose, tag_exp))
}

#[allow(clippy::too_many_arguments)]
fn verify_common_bindings(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
    tag_exp: u64,
    owner: &str,
    developer: &str,
    agent: &str,
    channel_id: Uuid,
    thread_root: &str,
    scope: &ScopeIds,
    expires: u64,
) -> Result<(), WorkflowDraftError> {
    if owner != expected.owner.to_hex() {
        return Err(WorkflowDraftError::OwnerMismatch);
    }
    if expires != tag_exp {
        return Err(WorkflowDraftError::BadTag);
    }

    let created_at = event.created_at.as_secs();
    if created_at > expected.now.saturating_add(MAX_CREATED_AT_SKEW_SECS) {
        return Err(WorkflowDraftError::Stale);
    }
    if created_at >= expires {
        return Err(WorkflowDraftError::Expired);
    }
    check_expiry(expires, expected.max_expires, expected.now)?;

    expected
        .scope
        .validate()
        .map_err(|_| WorkflowDraftError::ScopeMismatch)?;
    scope
        .validate()
        .map_err(|_| WorkflowDraftError::ScopeMismatch)?;
    if developer != expected.developer
        || agent != expected.agent.to_hex()
        || channel_id != expected.channel_id
        || thread_root != expected.thread_root.to_hex()
        || scope != expected.scope
    {
        return Err(WorkflowDraftError::ScopeMismatch);
    }
    Ok(())
}

/// Verify an owner-signed v1 workflow draft Nostr event against the exact
/// direct-job launch context.
pub fn verify_event(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
) -> Result<VerifiedWorkflowDraft, WorkflowDraftError> {
    let (purpose, tag_exp) = verify_outer_envelope(event, expected)?;
    if purpose != PURPOSE {
        return Err(WorkflowDraftError::BadTag);
    }
    let normalized = verify_v1_content(event, expected, tag_exp)?;
    Ok(VerifiedWorkflowDraft {
        event_id: event.id,
        normalized,
    })
}

/// Verify an owner-signed v2 two-phase workflow draft Nostr event against the
/// exact direct-job launch context.
pub fn verify_event_v2(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
) -> Result<VerifiedWorkflowDraftAny, WorkflowDraftError> {
    let (purpose, tag_exp) = verify_outer_envelope(event, expected)?;
    if purpose != PURPOSE_V2 {
        return Err(WorkflowDraftError::BadTag);
    }
    let normalized = verify_v2_content(event, expected, tag_exp)?;
    Ok(VerifiedWorkflowDraftAny {
        event_id: event.id,
        normalized: NormalizedWorkflowDraftScope::V2(normalized),
    })
}

/// Verify either a v1 (`buzz:workflow-draft:v1`) or v2 (`buzz:workflow-draft:v2`)
/// owner-signed workflow draft Nostr event against the exact direct-job launch context.
pub fn verify_event_any(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
) -> Result<VerifiedWorkflowDraftAny, WorkflowDraftError> {
    let (purpose, tag_exp) = verify_outer_envelope(event, expected)?;
    let normalized = match purpose {
        PURPOSE => NormalizedWorkflowDraftScope::V1(verify_v1_content(event, expected, tag_exp)?),
        PURPOSE_V2 => {
            NormalizedWorkflowDraftScope::V2(verify_v2_content(event, expected, tag_exp)?)
        }
        _ => return Err(WorkflowDraftError::BadTag),
    };
    Ok(VerifiedWorkflowDraftAny {
        event_id: event.id,
        normalized,
    })
}

fn verify_v1_content(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
    tag_exp: u64,
) -> Result<NormalizedWorkflowDraft, WorkflowDraftError> {
    let payload: SignedWorkflowDraftPayload =
        serde_json::from_str(&event.content).map_err(|_| WorkflowDraftError::MalformedPayload)?;
    if payload.version != VERSION {
        return Err(WorkflowDraftError::UnsupportedVersion);
    }
    if payload.purpose != PURPOSE {
        return Err(WorkflowDraftError::WrongPurpose);
    }
    verify_common_bindings(
        event,
        expected,
        tag_exp,
        &payload.owner,
        &payload.developer,
        &payload.agent,
        payload.channel_id,
        &payload.thread_root,
        &payload.scope,
        payload.expires,
    )?;

    let normalized = NormalizedWorkflowDraft {
        repository: payload.repository,
        base_ref: payload.base_ref,
        base: payload.base,
        path: payload.path,
        content_sha256: payload.content_sha256,
        template_path: payload.template_path,
        run: payload.scope.run,
        branch: payload.branch,
        owner: payload.owner,
        expires: payload.expires,
        merge_mode: payload.merge_mode,
    };
    normalized.validate(
        &expected.owner,
        &expected.scope.run,
        expected.repository,
        expected.max_expires,
        expected.now,
    )?;
    Ok(normalized)
}

fn verify_v2_content(
    event: &Event,
    expected: &ExpectedLaunch<'_>,
    tag_exp: u64,
) -> Result<NormalizedWorkflowDraftV2, WorkflowDraftError> {
    let payload: SignedWorkflowDraftPayloadV2 =
        serde_json::from_str(&event.content).map_err(|_| WorkflowDraftError::MalformedPayload)?;
    if payload.version != VERSION_V2 {
        return Err(WorkflowDraftError::UnsupportedVersion);
    }
    if payload.purpose != PURPOSE_V2 {
        return Err(WorkflowDraftError::WrongPurpose);
    }
    verify_common_bindings(
        event,
        expected,
        tag_exp,
        &payload.owner,
        &payload.developer,
        &payload.agent,
        payload.channel_id,
        &payload.thread_root,
        &payload.scope,
        payload.expires,
    )?;

    let normalized = NormalizedWorkflowDraftV2 {
        version: payload.version,
        purpose: payload.purpose,
        repository: payload.repository,
        base_ref: payload.base_ref,
        base: payload.base,
        paths: payload.paths,
        candidate_tree: payload.candidate_tree,
        patch_sha256: payload.patch_sha256,
        draft_only: payload.draft_only,
        run: payload.scope.run,
        branch: payload.branch,
        owner: payload.owner,
        expires: payload.expires,
        merge_mode: payload.merge_mode,
    };
    normalized.validate(
        &expected.owner,
        &expected.scope.run,
        expected.repository,
        expected.max_expires,
        expected.now,
    )?;
    Ok(normalized)
}

fn check_expiry(
    expires: u64,
    max_expires: Option<u64>,
    now: u64,
) -> Result<(), WorkflowDraftError> {
    if expires == 0 || now >= expires {
        return Err(WorkflowDraftError::Expired);
    }
    if expires.saturating_sub(now) > MAX_LIFETIME_SECS {
        return Err(WorkflowDraftError::ExpiryTooLong);
    }
    if let Some(bound) = max_expires {
        if expires > bound {
            return Err(WorkflowDraftError::ExpiryTooLong);
        }
    }
    Ok(())
}

/// Derive the exact assigned Order Up branch for a lowercase run UUID.
pub fn expected_branch_for_run(run: &str) -> String {
    let short = run.get(..8).unwrap_or_default();
    format!("order-up/pa-{short}-{short}")
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_oid(s: &str) -> bool {
    is_lower_hex(s, 40)
}

fn is_valid_sha256(s: &str) -> bool {
    is_lower_hex(s, 64)
}

fn is_valid_run_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, &b)| {
        if matches!(idx, 8 | 13 | 18 | 23) {
            b == b'-'
        } else {
            b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
        }
    })
}

fn is_valid_repository(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_REPOSITORY_BYTES {
        return false;
    }
    let Some((owner, repo)) = s.split_once('/') else {
        return false;
    };
    if repo.contains('/') || owner.is_empty() || repo.is_empty() {
        return false;
    }
    if matches!(owner, "." | "..") || matches!(repo, "." | "..") {
        return false;
    }
    [owner, repo].iter().all(|part| {
        part.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

fn is_valid_base_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    if !(1..=100).contains(&bytes.len()) || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if s.contains("..") || s.contains("//") || s.ends_with('/') || s.ends_with(".lock") {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

fn is_valid_branch(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("order-up/") else {
        return false;
    };
    let bytes = rest.as_bytes();
    (1..=151).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_valid_workflow_path(path: &str) -> bool {
    if path.contains("..") {
        return false;
    }
    let Some(filename) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    let Some(stem) = filename
        .strip_suffix(".yml")
        .or_else(|| filename.strip_suffix(".yaml"))
    else {
        return false;
    };
    let bytes = stem.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_template_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !(1..=256).contains(&bytes.len())
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return false;
    }
    let mut parts = path.split('/');
    let Some(first) = parts.next() else {
        return false;
    };
    if matches!(first, "" | "." | "..") {
        return false;
    }
    let lower_first = first.to_ascii_lowercase();
    if matches!(lower_first.as_str(), ".git" | ".github" | ".gitmodules") {
        return false;
    }
    parts.all(|part| !matches!(part, "" | "." | ".."))
}

/// Validate a single exact ASCII repo-relative path for a v2 workflow draft.
pub fn is_valid_v2_repo_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !(1..=MAX_V2_PATH_BYTES).contains(&bytes.len())
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
        || path.contains('\\')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return false;
    }
    let mut parts = path.split('/');
    let Some(first) = parts.next() else {
        return false;
    };
    if matches!(first, "" | "." | "..") {
        return false;
    }
    let lower_first = first.to_ascii_lowercase();
    if matches!(lower_first.as_str(), ".git" | ".gitmodules") {
        return false;
    }
    if lower_first == ".github" {
        return is_valid_workflow_path(path);
    }
    parts.all(|part| !matches!(part, "" | "." | ".."))
}

fn validate_v2_paths(paths: &[String]) -> Result<(), WorkflowDraftError> {
    if paths.is_empty() || paths.len() > MAX_V2_PATHS {
        return Err(WorkflowDraftError::InvalidField("paths"));
    }
    let mut lower_seen: HashSet<String> = HashSet::with_capacity(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        if !is_valid_v2_repo_path(path) {
            return Err(WorkflowDraftError::InvalidField("paths"));
        }
        if idx > 0 && paths[idx - 1] >= *path {
            // Must be strictly ascending (sorted + unique).
            return Err(WorkflowDraftError::InvalidField("paths"));
        }
        if !lower_seen.insert(path.to_ascii_lowercase()) {
            return Err(WorkflowDraftError::InvalidField("paths"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        Keys,
        Keys,
        Uuid,
        EventId,
        ScopeIds,
        SignedWorkflowDraftPayload,
        u64,
    ) {
        let owner = Keys::generate();
        let agent = Keys::generate();
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x42; 32]);
        let run = "6dc176ae-7aa3-43b0-bcbf-bcd382b55819".to_owned();
        let now = 1_800_000_000;
        let scope = ScopeIds {
            kitchen: "kitchen-1".into(),
            run: run.clone(),
            session: "session-1".into(),
            attempt: "attempt-1".into(),
            project: "ghost-kitchen".into(),
        };
        let payload = SignedWorkflowDraftPayload {
            version: VERSION,
            purpose: PURPOSE.into(),
            developer: "dev".into(),
            owner: owner.public_key().to_hex(),
            agent: agent.public_key().to_hex(),
            channel_id,
            thread_root: thread_root.to_hex(),
            scope: scope.clone(),
            repository: "voltagecloud/ghost-kitchen".into(),
            base_ref: "main".into(),
            base: "0".repeat(40),
            path: ".github/workflows/order-up-check.yml".into(),
            content_sha256: "a".repeat(64),
            template_path: Some("templates/order-up-check.yml".into()),
            branch: expected_branch_for_run(&run),
            expires: now + 1800,
            merge_mode: MERGE_MODE.into(),
        };
        (owner, agent, channel_id, thread_root, scope, payload, now)
    }

    fn fixture_v2() -> (
        Keys,
        Keys,
        Uuid,
        EventId,
        ScopeIds,
        SignedWorkflowDraftPayloadV2,
        u64,
    ) {
        let owner = Keys::new(nostr::SecretKey::from_slice(&[0x11; 32]).unwrap());
        let agent = Keys::new(nostr::SecretKey::from_slice(&[0x22; 32]).unwrap());
        let channel_id = Uuid::from_bytes([0x33; 16]);
        let thread_root = EventId::from_byte_array([0x44; 32]);
        let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
        let now = 1_800_000_000;
        let scope = ScopeIds {
            kitchen: "kitchen-1".into(),
            run: run.clone(),
            session: "session-1".into(),
            attempt: "attempt-1".into(),
            project: "ghost-kitchen".into(),
        };
        let payload = SignedWorkflowDraftPayloadV2 {
            version: VERSION_V2,
            purpose: PURPOSE_V2.into(),
            developer: "dev".into(),
            owner: owner.public_key().to_hex(),
            agent: agent.public_key().to_hex(),
            channel_id,
            thread_root: thread_root.to_hex(),
            scope: scope.clone(),
            repository: "voltagecloud/ghost-kitchen".into(),
            base_ref: "main".into(),
            base: "da95a2b7c79bd3d4591da31a599fd87e2add8ac0".into(),
            paths: vec![
                ".github/workflows/ci.yml".into(),
                "voltage/images/buzz-agent/test-job-git-workflow.py".into(),
            ],
            candidate_tree: "b".repeat(40),
            patch_sha256: "c".repeat(64),
            draft_only: true,
            branch: expected_branch_for_run(&run),
            expires: now + 1800,
            merge_mode: MERGE_MODE.into(),
        };
        (owner, agent, channel_id, thread_root, scope, payload, now)
    }

    #[test]
    fn valid_signed_event_verifies_and_consumes_once() {
        let (owner, agent, channel_id, thread_root, scope, payload, now) = fixture();
        let event = sign_event(&owner, &payload, Timestamp::from(now)).unwrap();
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: owner.public_key(),
            agent: agent.public_key(),
            channel_id,
            thread_root,
            scope: &scope,
            repository: "voltagecloud/ghost-kitchen",
            max_expires: None,
            now,
        };
        let verified = verify_event(&event, &expected).unwrap();
        assert_eq!(verified.event_id(), event.id);
        assert_eq!(verified.normalized().merge_mode, "human_manual");
        assert_eq!(
            verified.normalized().template_path.as_deref(),
            Some("templates/order-up-check.yml")
        );
        let consumed = verified.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
        let encoded = consumed.into_env_json().unwrap();
        let roundtrip: NormalizedWorkflowDraft = serde_json::from_str(&encoded).unwrap();
        assert_eq!(roundtrip.repository, "voltagecloud/ghost-kitchen");
        assert_eq!(roundtrip.path, ".github/workflows/order-up-check.yml");
    }

    #[test]
    fn valid_signed_v2_event_verifies_and_consumes_once() {
        let (owner, agent, channel_id, thread_root, scope, payload, now) = fixture_v2();
        let event = sign_event_v2(&owner, &payload, Timestamp::from(now)).unwrap();
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: owner.public_key(),
            agent: agent.public_key(),
            channel_id,
            thread_root,
            scope: &scope,
            repository: "voltagecloud/ghost-kitchen",
            max_expires: None,
            now,
        };
        // V1 verifier refuses v2 event.
        assert_eq!(
            verify_event(&event, &expected).unwrap_err(),
            WorkflowDraftError::BadTag
        );
        // V2 and any verifiers accept it.
        let verified = verify_event_any(&event, &expected).unwrap();
        assert_eq!(verified.event_id(), event.id);
        let consumed = verified.into_consumed(|_, _| Ok::<(), ()>(())).unwrap();
        let encoded = consumed.into_env_json().unwrap();
        let roundtrip: NormalizedWorkflowDraftScope = serde_json::from_str(&encoded).unwrap();
        match roundtrip {
            NormalizedWorkflowDraftScope::V2(v2) => {
                assert_eq!(v2.version, VERSION_V2);
                assert_eq!(v2.purpose, PURPOSE_V2);
                assert!(v2.draft_only);
                assert_eq!(v2.paths, payload.paths);
                assert_eq!(v2.candidate_tree, payload.candidate_tree);
                assert_eq!(v2.patch_sha256, payload.patch_sha256);
            }
            NormalizedWorkflowDraftScope::V1(_) => panic!("expected V2 normalized scope"),
        }
    }

    #[test]
    fn v2_rejects_unsorted_duplicate_unknown_draft_false_and_bad_paths() {
        let (owner, agent, channel_id, thread_root, scope, payload, now) = fixture_v2();
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: owner.public_key(),
            agent: agent.public_key(),
            channel_id,
            thread_root,
            scope: &scope,
            repository: "voltagecloud/ghost-kitchen",
            max_expires: None,
            now,
        };

        // draft_only = false is refused.
        let mut p = payload.clone();
        p.draft_only = false;
        let ev = sign_event_v2(&owner, &p, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event_v2(&ev, &expected).unwrap_err(),
            WorkflowDraftError::InvalidField("draft_only")
        );

        // Unsorted paths are refused.
        let mut p = payload.clone();
        p.paths.reverse();
        let ev = sign_event_v2(&owner, &p, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event_v2(&ev, &expected).unwrap_err(),
            WorkflowDraftError::InvalidField("paths")
        );

        // Duplicate paths are refused.
        let mut p = payload.clone();
        p.paths = vec![
            ".github/workflows/ci.yml".into(),
            ".github/workflows/ci.yml".into(),
        ];
        let ev = sign_event_v2(&owner, &p, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event_v2(&ev, &expected).unwrap_err(),
            WorkflowDraftError::InvalidField("paths")
        );

        // Case-colliding paths are refused.
        let mut p = payload.clone();
        p.paths = vec![
            ".github/workflows/CI.yml".into(),
            ".github/workflows/ci.yml".into(),
        ];
        let ev = sign_event_v2(&owner, &p, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event_v2(&ev, &expected).unwrap_err(),
            WorkflowDraftError::InvalidField("paths")
        );

        // Bad paths (traversal, .git, non-workflow under .github, empty).
        for bad in [
            vec![],
            vec![".git/config".into()],
            vec![".gitmodules".into()],
            vec![".github/CODEOWNERS".into()],
            vec!["../escape.yml".into()],
            vec!["/abs/path.yml".into()],
        ] {
            let mut p = payload.clone();
            p.paths = bad;
            let ev = sign_event_v2(&owner, &p, Timestamp::from(now)).unwrap();
            assert_eq!(
                verify_event_v2(&ev, &expected).unwrap_err(),
                WorkflowDraftError::InvalidField("paths")
            );
        }

        // Unknown field in JSON content is refused.
        let mut val = serde_json::to_value(&payload).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("extra".into(), serde_json::json!(true));
        let content = serde_json::to_string(&val).unwrap();
        let ev = EventBuilder::new(Kind::Custom(KIND), content)
            .tags([
                Tag::parse(["purpose", PURPOSE_V2]).unwrap(),
                Tag::parse(["expiration", &payload.expires.to_string()]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(now))
            .sign_with_keys(&owner)
            .unwrap();
        assert_eq!(
            verify_event_v2(&ev, &expected).unwrap_err(),
            WorkflowDraftError::MalformedPayload
        );
    }

    #[test]
    fn rejects_owner_mismatch_tamper_expiry_and_scope_substitution() {
        let (owner, agent, channel_id, thread_root, scope, payload, now) = fixture();
        let stranger = Keys::generate();
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: owner.public_key(),
            agent: agent.public_key(),
            channel_id,
            thread_root,
            scope: &scope,
            repository: "voltagecloud/ghost-kitchen",
            max_expires: None,
            now,
        };

        // Signed by stranger (even if payload.owner claims developer.owner).
        let stranger_event = sign_event(&stranger, &payload, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event(&stranger_event, &expected).unwrap_err(),
            WorkflowDraftError::OwnerMismatch
        );

        // Tampered content fails signature verification.
        let mut tampered = sign_event(&owner, &payload, Timestamp::from(now)).unwrap();
        tampered.content = tampered
            .content
            .replace("order-up-check.yml", "evil-check.yml");
        assert_eq!(
            verify_event(&tampered, &expected).unwrap_err(),
            WorkflowDraftError::InvalidSignature
        );

        // Expired at and after `expires`.
        let valid_event = sign_event(&owner, &payload, Timestamp::from(now)).unwrap();
        let expired_expected = ExpectedLaunch {
            now: payload.expires,
            ..expected
        };
        assert_eq!(
            verify_event(&valid_event, &expired_expected).unwrap_err(),
            WorkflowDraftError::Expired
        );

        // Over-long expiry (> 4 hours).
        let mut long_payload = payload.clone();
        long_payload.expires = now + MAX_LIFETIME_SECS + 1;
        let long_event = sign_event(&owner, &long_payload, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event(&long_event, &expected).unwrap_err(),
            WorkflowDraftError::ExpiryTooLong
        );

        // Session substitution fails scope binding.
        let mut other_scope = scope.clone();
        other_scope.session = "session-2".into();
        let sub_expected = ExpectedLaunch {
            scope: &other_scope,
            ..expected
        };
        assert_eq!(
            verify_event(&valid_event, &sub_expected).unwrap_err(),
            WorkflowDraftError::ScopeMismatch
        );

        // Invalid workflow path (subdirectory, traversal, non-yaml).
        for bad_path in [
            ".github/workflows/sub/ci.yml",
            ".github/workflows/../ci.yml",
            ".github/workflows/.hidden.yml",
            ".github/workflows/ci.txt",
            "other/ci.yml",
        ] {
            let mut p = payload.clone();
            p.path = bad_path.into();
            let ev = sign_event(&owner, &p, Timestamp::from(now)).unwrap();
            assert_eq!(
                verify_event(&ev, &expected).unwrap_err(),
                WorkflowDraftError::InvalidField("path"),
                "path={bad_path}"
            );
        }

        // Invalid template path (inside .github or .git).
        for bad_tpl in [
            ".github/templates/ci.yml",
            ".git/config",
            "../outside.yml",
            "/abs/path.yml",
        ] {
            let mut p = payload.clone();
            p.template_path = Some(bad_tpl.into());
            let ev = sign_event(&owner, &p, Timestamp::from(now)).unwrap();
            assert_eq!(
                verify_event(&ev, &expected).unwrap_err(),
                WorkflowDraftError::InvalidField("template_path"),
                "tpl={bad_tpl}"
            );
        }

        // Unsupported merge mode.
        let mut auto_payload = payload.clone();
        auto_payload.merge_mode = "auto".into();
        let auto_ev = sign_event(&owner, &auto_payload, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event(&auto_ev, &expected).unwrap_err(),
            WorkflowDraftError::InvalidField("merge_mode")
        );
    }

    #[test]
    fn enforces_max_expires_boundary_and_rejects_excess() {
        let owner = Keys::new(nostr::SecretKey::from_slice(&[0x11; 32]).unwrap());
        let agent = Keys::new(nostr::SecretKey::from_slice(&[0x22; 32]).unwrap());
        let channel_id = Uuid::from_bytes([0x33; 16]);
        let thread_root = EventId::from_byte_array([0x44; 32]);
        let run = "6dc176ae-7aa3-43b0-bcbf-bcd382b55819".to_owned();
        let now = 1_800_000_000;
        let bound = now + 1800;
        let scope = ScopeIds {
            kitchen: "kitchen-1".into(),
            run: run.clone(),
            session: "session-1".into(),
            attempt: "attempt-1".into(),
            project: "ghost-kitchen".into(),
        };
        let mut payload = SignedWorkflowDraftPayload {
            version: VERSION,
            purpose: PURPOSE.into(),
            developer: "dev".into(),
            owner: owner.public_key().to_hex(),
            agent: agent.public_key().to_hex(),
            channel_id,
            thread_root: thread_root.to_hex(),
            scope: scope.clone(),
            repository: "voltagecloud/ghost-kitchen".into(),
            base_ref: "main".into(),
            base: "0".repeat(40),
            path: ".github/workflows/order-up-check.yml".into(),
            content_sha256: "a".repeat(64),
            template_path: None,
            branch: expected_branch_for_run(&run),
            expires: bound,
            merge_mode: MERGE_MODE.into(),
        };
        let expected = ExpectedLaunch {
            developer: "dev",
            owner: owner.public_key(),
            agent: agent.public_key(),
            channel_id,
            thread_root,
            scope: &scope,
            repository: "voltagecloud/ghost-kitchen",
            max_expires: Some(bound),
            now,
        };

        // At the exact max_expires boundary: accepted by both verify_event and validate.
        let at_bound = sign_event(&owner, &payload, Timestamp::from(now)).unwrap();
        let verified = verify_event(&at_bound, &expected).unwrap();
        assert_eq!(verified.expires(), bound);
        assert_eq!(
            verified.normalized().validate(
                &owner.public_key(),
                &scope.run,
                &payload.repository,
                Some(bound),
                now,
            ),
            Ok(())
        );
        // NormalizedWorkflowDraft::validate also refuses when max_expires is 1s below expires.
        assert_eq!(
            verified.normalized().validate(
                &owner.public_key(),
                &scope.run,
                &payload.repository,
                Some(bound - 1),
                now,
            ),
            Err(WorkflowDraftError::ExpiryTooLong)
        );

        // Just beyond max_expires (bound + 1, still well within MAX_LIFETIME_SECS): refused.
        payload.expires = bound + 1;
        let beyond_bound = sign_event(&owner, &payload, Timestamp::from(now)).unwrap();
        assert_eq!(
            verify_event(&beyond_bound, &expected).unwrap_err(),
            WorkflowDraftError::ExpiryTooLong
        );
    }
}
