//! Strict `#402` HTTP wire contract for `POST /v1/workflow-proposals/publish`.
//!
//! All request structs use `#[serde(deny_unknown_fields)]` and redact sensitive
//! fields from `Debug` output so credentials and private patch bytes are never
//! logged.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use buzz_sdk::job_events::ScopeIds;
use buzz_sdk::workflow_draft::MERGE_MODE;
use nostr::{Event, EventId, PublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Maximum accepted raw patch size (16 MiB).
pub const MAX_PATCH_BYTES: usize = 16 * 1024 * 1024;
/// Maximum HTTP request body size (36 MiB to accommodate 16 MiB hex-encoded patch + JSON metadata).
pub const MAX_REQUEST_BODY_BYTES: usize = 36 * 1024 * 1024;
/// Maximum commit message byte length.
pub const MAX_COMMIT_MESSAGE_BYTES: usize = 64 * 1024;
/// Maximum PR title byte length.
pub const MAX_PR_TITLE_BYTES: usize = 256;
/// Maximum PR body byte length.
pub const MAX_PR_BODY_BYTES: usize = 64 * 1024;

/// Exact typed error codes returned in `{code, error, pushed_head}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    PolicyDenied,
    PermissionDenied,
    SignFailed,
    PushFailed,
    PrFailed,
    AmbiguousOutcome,
}

/// Typed error body returned on any non-200 response from `POST /v1/workflow-proposals/publish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishErrorBody {
    pub code: ErrorCode,
    pub error: String,
    pub pushed_head: Option<String>,
}

/// HTTP response wrapper for typed publisher errors.
#[derive(Debug, Clone)]
pub struct PublishApiError {
    pub status: StatusCode,
    pub body: PublishErrorBody,
}

impl PublishApiError {
    pub fn new(
        status: StatusCode,
        code: ErrorCode,
        error: impl Into<String>,
        pushed_head: Option<String>,
    ) -> Self {
        Self {
            status,
            body: PublishErrorBody {
                code,
                error: sanitize_error_text(&error.into(), &[]),
                pushed_head,
            },
        }
    }

    pub fn sanitized(
        status: StatusCode,
        code: ErrorCode,
        error: impl Into<String>,
        pushed_head: Option<String>,
        secrets: &[&str],
    ) -> Self {
        Self {
            status,
            body: PublishErrorBody {
                code,
                error: sanitize_error_text(&error.into(), secrets),
                pushed_head,
            },
        }
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            ErrorCode::PermissionDenied,
            "unauthorized",
            None,
        )
    }

    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            ErrorCode::PermissionDenied,
            msg,
            None,
        )
    }

    pub fn policy_denied(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, ErrorCode::PolicyDenied, msg, None)
    }

    pub fn policy_conflict(msg: impl Into<String>, pushed_head: Option<String>) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            ErrorCode::PolicyDenied,
            msg,
            pushed_head,
        )
    }

    pub fn ambiguous(
        status: StatusCode,
        msg: impl Into<String>,
        pushed_head: Option<String>,
        secrets: &[&str],
    ) -> Self {
        Self::sanitized(
            status,
            ErrorCode::AmbiguousOutcome,
            msg,
            pushed_head,
            secrets,
        )
    }
}

impl IntoResponse for PublishApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

/// Trusted controller launch expectations sent alongside the original signed
/// kind `24212` v2 approval event. Field types match the v2 golden fixture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedLaunchPayload {
    pub developer: String,
    pub owner: String,
    pub agent: String,
    pub channel_id: Uuid,
    pub thread_root: String,
    pub scope: ScopeIds,
    pub repository: String,
    pub base_ref: String,
    pub base: String,
    pub branch: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub max_expires: Option<u64>,
}

/// Strict request body for `POST /v1/workflow-proposals/publish`.
///
/// Custom `Debug` omits `patch_hex` so private patch data never enters logs.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishWorkflowProposalRequest {
    pub proposal_id: String,
    pub candidate_ref: String,
    pub candidate_tree: String,
    pub patch_sha256: String,
    pub patch_hex: String,
    pub approval_event: Event,
    pub commit_message: String,
    pub pr_title: String,
    pub pr_body: String,
    pub draft_only: bool,
    pub merge_mode: String,
    pub proposal_created_at: u64,
    pub expected_launch: ExpectedLaunchPayload,
}

impl std::fmt::Debug for PublishWorkflowProposalRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishWorkflowProposalRequest")
            .field("proposal_id", &self.proposal_id)
            .field("candidate_ref", &self.candidate_ref)
            .field("candidate_tree", &self.candidate_tree)
            .field("patch_sha256", &self.patch_sha256)
            .field("patch_hex_len", &self.patch_hex.len())
            .field("approval_event_id", &self.approval_event.id)
            .field("draft_only", &self.draft_only)
            .field("merge_mode", &self.merge_mode)
            .field("proposal_created_at", &self.proposal_created_at)
            .field("expected_launch", &self.expected_launch)
            .finish()
    }
}

/// HTTP 200 response body for `POST /v1/workflow-proposals/publish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishWorkflowProposalResponse {
    pub head_commit: String,
    pub pr_url: String,
    pub draft_only: bool,
    pub merge_mode: String,
}

/// Parsed and format-validated request fields prior to trust/git verification.
pub struct ValidatedRequest {
    pub proposal_id: String,
    pub candidate_tree: String,
    pub patch_sha256: String,
    pub patch_bytes: Vec<u8>,
    pub approval_event: Event,
    pub commit_message: String,
    pub pr_title: String,
    pub pr_body: String,
    pub proposal_created_at: u64,
    pub expected_launch: ExpectedLaunchPayload,
    pub expected_owner: PublicKey,
    pub expected_agent: PublicKey,
    pub expected_thread_root: EventId,
}

/// Validate strict request format, digests, and invariants without logging
/// patch bytes or credentials.
pub fn validate_request(
    req: PublishWorkflowProposalRequest,
) -> Result<ValidatedRequest, PublishApiError> {
    if !req.draft_only {
        return Err(PublishApiError::policy_denied("draft_only must be true"));
    }
    if req.merge_mode != MERGE_MODE {
        return Err(PublishApiError::policy_denied(
            "merge_mode must be human_manual",
        ));
    }
    if !is_valid_proposal_id(&req.proposal_id) {
        return Err(PublishApiError::policy_denied(
            "proposal_id must match wfp-<32 lowercase hex>",
        ));
    }
    let expected_ref = format!(
        "refs/order-up/private/workflow-proposals/{}",
        req.proposal_id
    );
    if req.candidate_ref != expected_ref {
        return Err(PublishApiError::policy_denied(
            "candidate_ref must match refs/order-up/private/workflow-proposals/<proposal_id>",
        ));
    }
    if !is_lower_hex(&req.candidate_tree, 40) {
        return Err(PublishApiError::policy_denied(
            "candidate_tree must be 40 lowercase hex characters",
        ));
    }
    if !is_lower_hex(&req.patch_sha256, 64) {
        return Err(PublishApiError::policy_denied(
            "patch_sha256 must be 64 lowercase hex characters",
        ));
    }
    if req.proposal_created_at == 0 {
        return Err(PublishApiError::policy_denied(
            "proposal_created_at must be a positive Unix timestamp",
        ));
    }
    validate_commit_message(&req.commit_message)?;
    validate_pr_title(&req.pr_title)?;
    validate_pr_body(&req.pr_body)?;

    let patch_bytes = decode_strict_patch_hex(&req.patch_hex, &req.patch_sha256)?;

    if !is_lower_hex(&req.expected_launch.owner, 64) {
        return Err(PublishApiError::policy_denied(
            "expected_launch.owner must be 64 lowercase hex characters",
        ));
    }
    let expected_owner = PublicKey::from_hex(&req.expected_launch.owner).map_err(|_| {
        PublishApiError::policy_denied("expected_launch.owner is not a valid public key")
    })?;

    if !is_lower_hex(&req.expected_launch.agent, 64) {
        return Err(PublishApiError::policy_denied(
            "expected_launch.agent must be 64 lowercase hex characters",
        ));
    }
    let expected_agent = PublicKey::from_hex(&req.expected_launch.agent).map_err(|_| {
        PublishApiError::policy_denied("expected_launch.agent is not a valid public key")
    })?;

    if req.expected_launch.channel_id.is_nil() {
        return Err(PublishApiError::policy_denied(
            "expected_launch.channel_id must be non-nil",
        ));
    }
    if !is_lower_hex(&req.expected_launch.thread_root, 64) {
        return Err(PublishApiError::policy_denied(
            "expected_launch.thread_root must be 64 lowercase hex characters",
        ));
    }
    let expected_thread_root =
        EventId::from_hex(&req.expected_launch.thread_root).map_err(|_| {
            PublishApiError::policy_denied("expected_launch.thread_root is not a valid event id")
        })?;
    if !is_lower_hex(&req.expected_launch.base, 40) {
        return Err(PublishApiError::policy_denied(
            "expected_launch.base must be 40 lowercase hex characters",
        ));
    }
    req.expected_launch
        .scope
        .validate()
        .map_err(|_| PublishApiError::policy_denied("expected_launch.scope is invalid"))?;

    Ok(ValidatedRequest {
        proposal_id: req.proposal_id,
        candidate_tree: req.candidate_tree,
        patch_sha256: req.patch_sha256,
        patch_bytes,
        approval_event: req.approval_event,
        commit_message: req.commit_message,
        pr_title: req.pr_title,
        pr_body: req.pr_body,
        proposal_created_at: req.proposal_created_at,
        expected_launch: req.expected_launch,
        expected_owner,
        expected_agent,
        expected_thread_root,
    })
}

/// Check `proposal_id` matches `^wfp-[0-9a-f]{32}$`.
pub fn is_valid_proposal_id(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("wfp-") else {
        return false;
    };
    is_lower_hex(rest, 32)
}

/// Check exact lowercase hex string length.
pub fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_commit_message(msg: &str) -> Result<(), PublishApiError> {
    if msg.is_empty()
        || msg.len() > MAX_COMMIT_MESSAGE_BYTES
        || msg.as_bytes().contains(&0)
        || msg.lines().next().map(str::trim).unwrap_or("").is_empty()
    {
        return Err(PublishApiError::policy_denied(
            "commit_message must be non-empty, bounded, and contain no NUL bytes",
        ));
    }
    Ok(())
}

fn validate_pr_title(title: &str) -> Result<(), PublishApiError> {
    if title.trim().is_empty()
        || title.len() > MAX_PR_TITLE_BYTES
        || title
            .bytes()
            .any(|b| b == 0 || b == b'\n' || b == b'\r' || b.is_ascii_control())
    {
        return Err(PublishApiError::policy_denied(
            "pr_title must be a single non-empty line without control characters",
        ));
    }
    Ok(())
}

fn validate_pr_body(body: &str) -> Result<(), PublishApiError> {
    if body.len() > MAX_PR_BODY_BYTES || body.as_bytes().contains(&0) {
        return Err(PublishApiError::policy_denied(
            "pr_body exceeds maximum length or contains NUL bytes",
        ));
    }
    Ok(())
}

fn decode_strict_patch_hex(
    patch_hex: &str,
    expected_sha256: &str,
) -> Result<Vec<u8>, PublishApiError> {
    if patch_hex.is_empty()
        || !patch_hex.len().is_multiple_of(2)
        || patch_hex.len() > MAX_PATCH_BYTES * 2
        || !patch_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(PublishApiError::policy_denied(
            "patch_hex must be non-empty bounded lowercase hex",
        ));
    }
    let bytes = hex::decode(patch_hex)
        .map_err(|_| PublishApiError::policy_denied("patch_hex is not valid hex"))?;
    let actual_sha256 = hex::encode(Sha256::digest(&bytes));
    if actual_sha256 != expected_sha256 {
        return Err(PublishApiError::policy_denied(
            "patch_sha256 does not match decoded patch_hex",
        ));
    }
    Ok(bytes)
}

/// Redact bearer tokens, GitHub tokens, and explicit secret values from error
/// and audit strings before returning or persisting them.
pub fn sanitize_error_text(raw: &str, secrets: &[&str]) -> String {
    let mut out = raw.to_owned();
    for secret in secrets {
        if secret.len() >= 6 {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out = redact_prefixed_tokens(&out);
    out = redact_bearer_phrases(&out);
    // Keep error strings bounded and single-line safe without splitting UTF-8 codepoints.
    if out.len() > 512 {
        let mut end = 512;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while idx < bytes.len() {
        if let Some(prefix) = PREFIXES.iter().find(|p| input[idx..].starts_with(**p)) {
            let start = idx;
            idx += prefix.len();
            while idx < bytes.len() && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_') {
                idx += 1;
            }
            if idx > start + prefix.len() {
                out.push_str("[REDACTED]");
                continue;
            }
            out.push_str(&input[start..idx]);
        } else {
            let ch = input[idx..].chars().next().unwrap_or('\0');
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    out
}

fn redact_bearer_phrases(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while idx < bytes.len() {
        if bytes.len().saturating_sub(idx) >= 7
            && bytes[idx..idx + 6].eq_ignore_ascii_case(b"bearer")
            && bytes[idx + 6].is_ascii_whitespace()
        {
            out.push_str(&input[idx..idx + 6]);
            idx += 6;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                out.push(bytes[idx] as char);
                idx += 1;
            }
            let tok_start = idx;
            while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx > tok_start {
                out.push_str("[REDACTED]");
            }
        } else {
            let ch = input[idx..].chars().next().unwrap_or('\0');
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sanitize_error_text;

    #[test]
    fn sanitize_error_text_truncates_safely_on_multibyte_utf8_boundary() {
        // Place a 4-byte emoji across byte offset 512 (bytes 511..515) and
        // include a multi-byte character 5 bytes after 'b' so redact_bearer_phrases
        // also encounters non-ASCII across its 6-byte lookahead window.
        let mut raw = "a".repeat(500);
        raw.push_str("beare🚀");
        raw.push_str("zz");
        raw.push('🚀');
        raw.push_str("trailing");

        let sanitized = sanitize_error_text(&raw, &[]);
        assert_eq!(sanitized.len(), 511);
        assert!(sanitized.is_char_boundary(sanitized.len()));
    }
}
