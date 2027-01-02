//! Authenticated direct HTTP job start/stop API for controllers such as Order Up.
//!
//! Eliminates the multi-hop `<!-- order-up-bind -->` / `Op::JobBind` /
//! `job-bind-*` Secret / mention-launch path by starting or stopping a
//! job-scoped, tool-isolated Sandbox directly through [`Manager`] in one atomic
//! call.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Request as AxumRequest, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use buzz_backend_kubernetes::lifecycle::{
    annotation, is_checkpoint_key, sandbox_resource, CHANNEL, INITIAL_POD, JOB_SESSION,
    LABEL_MANAGED_BY, MANAGED_BY, OWNER, THREAD,
};
use buzz_backend_kubernetes::provider::{self, stop_named, SandboxOptions, StopState, Target};
use buzz_backend_kubernetes::wire::{Request as ProviderRequest, Response as ProviderResponse};
use buzz_sdk::isolation::{
    JOB_EVENT_ENV_PREFIX, JOB_INGEST_TOKEN_PATH, JOB_JOURNAL_SOCKET, JOB_WORKFLOW_DRAFT_ENV,
    JOB_WORKFLOW_PROPOSAL_ENV,
};
use buzz_sdk::job_events::ScopeIds;
use buzz_sdk::workflow_draft::{
    validate_workflow_proposal, verify_event_any as verify_workflow_draft_event, ExpectedLaunch,
    ValidatedWorkflowProposal, VerifiedWorkflowDraftAny, WorkflowDraftError,
    WorkflowProposalRequest,
};
use kube::api::{Api, ListParams};
use kube::core::DynamicObject;
use nostr::{EventId, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::is_dns_label;
use crate::job_binding;
use crate::manager::{Developer, Manager};
use crate::mobile_launch::{relay_endpoint, Start};

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_TOKEN_BYTES: u64 = 4096;
const MAX_INGEST_URL_BYTES: usize = 2048;
const MAX_REPOSITORY_BYTES: usize = 256;

/// Bound direct-jobs HTTP listener ready to run alongside the manager's relay loop.
pub struct DirectJobsServer {
    listener: TcpListener,
    manager: Arc<Manager>,
    token_file: PathBuf,
}

impl DirectJobsServer {
    /// Validate configuration and bind the listener eagerly so misconfiguration
    /// (missing/unreadable/empty token file or unavailable port) fails closed at
    /// startup before serving traffic.
    pub async fn prepare(
        listen: Option<SocketAddr>,
        token_file: Option<PathBuf>,
        manager: Arc<Manager>,
    ) -> Result<Option<Self>> {
        let Some(addr) = listen else {
            return Ok(None);
        };
        let token_file = token_file.context(
            "--jobs-listen (BUZZ_SANDBOX_JOBS_LISTEN) requires --jobs-token-file (BUZZ_SANDBOX_JOBS_TOKEN_FILE)",
        )?;
        // Fail closed at startup if the bearer token file is unreadable, empty, or unsafe.
        let _ =
            read_private_token(&token_file).context("validating --jobs-token-file at startup")?;
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind direct jobs listener {addr}"))?;
        tracing::info!(
            listen = %listener.local_addr().unwrap_or(addr),
            "direct jobs HTTP listener bound"
        );
        Ok(Some(Self {
            listener,
            manager,
            token_file,
        }))
    }

    /// Serve until `stop` is cancelled.
    pub async fn run(self, stop: CancellationToken) -> Result<()> {
        let app = router(self.manager, self.token_file);
        axum::serve(self.listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .context("direct jobs HTTP server failed")
    }
}

#[derive(Clone)]
struct AppState {
    manager: Arc<Manager>,
    token_file: Arc<PathBuf>,
}

/// Build the authenticated direct-jobs & cluster-internal management router
/// (`/v1/jobs/start`, `/v1/jobs/stop`, `/v1/work-accounts/{developer}`,
/// `/v1/work-accounts/{developer}/token`).
pub(crate) fn router(manager: Arc<Manager>, token_file: PathBuf) -> Router {
    let state = AppState {
        manager,
        token_file: Arc::new(token_file),
    };
    Router::new()
        .route("/v1/jobs/start", post(handle_start))
        .route("/v1/jobs/stop", post(handle_stop))
        .route(
            "/v1/work-accounts/{developer}",
            get(handle_list_work_accounts),
        )
        .route(
            "/v1/work-accounts/{developer}/token",
            post(handle_set_work_account_token),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn require_bearer_auth(
    State(state): State<AppState>,
    req: AxumRequest,
    next: Next,
) -> HttpResponse {
    if let Err(err) = authenticate(req.headers(), &state.token_file).await {
        return err.into_response();
    }
    next.run(req).await
}

/// Request payload for `POST /v1/jobs/start`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectJobStartRequest {
    pub developer: String,
    pub agent_pubkey: String,
    pub channel_id: Uuid,
    pub thread_root: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub auth_tag: Option<String>,
    #[serde(default)]
    pub owner_pubkey: Option<String>,
    pub job_events: DirectJobEvents,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub recovery: Option<DirectJobRecovery>,
    #[serde(default)]
    pub checkpoint_source: Option<DirectJobCheckpointSource>,
}

/// Verified prior-attempt source for direct checkpoint retry across attempts.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DirectJobCheckpointSource {
    pub session: String,
    pub attempt: String,
    pub checkpoint_key: String,
}

/// Recovery mode for resuming an ended job Sandbox on the same thread.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DirectJobRecoveryMode {
    Checkpoint,
    Fresh,
}

/// Explicit recovery directive for resuming an ended job Sandbox on the same
/// `(channel_id, thread_root)`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DirectJobRecovery {
    pub mode: DirectJobRecoveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_before: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unless_stopped: bool,
}

/// Job telemetry configuration for `POST /v1/jobs/start`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectJobEvents {
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub grant: Option<Vec<String>>,
    pub scope: ScopeIds,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub ingest_url: Option<String>,
    #[serde(default)]
    pub ingest_token: Option<String>,
    #[serde(default, deserialize_with = "explicit_revision_flag")]
    pub allow_open_revision: Option<bool>,
    #[serde(default)]
    pub revision: Option<DirectPrRevision>,
    #[serde(default)]
    pub parent_pr: Option<job_binding::ParentPrPin>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub review_pr: Option<job_binding::ReviewPrPin>,
    #[serde(default)]
    pub workflow_draft: Option<nostr::Event>,
    #[serde(default)]
    pub workflow_proposal: Option<WorkflowProposalRequest>,
    #[serde(default = "default_isolated")]
    pub isolated: bool,
}

enum DirectJobWorkflowMode {
    Standard,
    WorkflowDraft(Box<VerifiedWorkflowDraftAny>),
    WorkflowProposal(Box<ValidatedWorkflowProposal>),
}

/// A controller-verified existing PR. Only direct isolated jobs may carry this pin.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectPrRevision {
    number: u64,
    branch: String,
    head: String,
}

// Preserve the legacy omitted flag for same-run jobs, but reject null and
// require explicit authorization to select another run's PR.
fn explicit_revision_flag<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

fn default_isolated() -> bool {
    true
}

/// Request payload for `POST /v1/work-accounts/{developer}/token`.
/// Deliberately omits `Debug` so subscription tokens are never formatted.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectWorkAccountTokenRequest {
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default, deserialize_with = "Option::deserialize")]
    pub token: Option<String>,
}

/// Response payload for `POST /v1/jobs/start`.
#[derive(Debug, Serialize)]
pub struct DirectJobStartResponse {
    pub ok: bool,
    pub sandbox_name: String,
    pub namespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pod_uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_proposal_only: Option<bool>,
}

/// Request payload for `POST /v1/jobs/stop`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectJobStopRequest {
    pub developer: String,
    #[serde(default)]
    pub sandbox_name: Option<String>,
    #[serde(default)]
    pub agent_pubkey: Option<String>,
    #[serde(default)]
    pub channel_id: Option<Uuid>,
    #[serde(default)]
    pub thread_root: Option<String>,
}

/// Response payload for `POST /v1/jobs/stop`.
#[derive(Debug, Serialize)]
pub struct DirectJobStopResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_name: Option<String>,
    pub namespace: String,
    pub state: StopState,
}

struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized")
    }

    fn bad_request(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn from_value(default_status: StatusCode, value: Value) -> Self {
        let code = value["code"]
            .as_str()
            .unwrap_or("request_refused")
            .to_owned();
        let message = value["error"]
            .as_str()
            .unwrap_or("request refused")
            .to_owned();
        let status = match code.as_str() {
            "unauthorized_owner"
            | "signer_mismatch"
            | "job_controller_denied"
            | "work_accounts_disabled"
            | "workflow_draft_owner_mismatch" => StatusCode::FORBIDDEN,
            "launch_not_registered" => StatusCode::NOT_FOUND,
            "session_ended"
            | "session_ending"
            | "session_deleting"
            | "session_active"
            | "no_checkpoint"
            | "no_ended_session"
            | "recovery_interrupted"
            | "recovery_mode_conflict"
            | "config_differs"
            | "job_binding_conflict"
            | "workflow_draft_replay"
            | "work_accounts_conflict"
            | "work_account_limit"
            | "work_account_busy" => StatusCode::CONFLICT,
            "workflow_draft_replay_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
            "work_account_delivery_failed" => StatusCode::BAD_GATEWAY,
            "job_bind_invalid"
            | "job_bind_expired"
            | "invalid_start"
            | "invalid_work_accounts"
            | "invalid_workflow_draft"
            | "invalid_workflow_proposal" => StatusCode::BAD_REQUEST,
            _ => default_status,
        };
        Self {
            status,
            code,
            message,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> HttpResponse {
        (
            self.status,
            Json(json!({
                "ok": false,
                "code": self.code,
                "error": self.message,
            })),
        )
            .into_response()
    }
}

/// Read an owner- or group-private token file (`0400`, `0440`, or `0600`).
/// Allows kubelet same-directory relative symlinks (`..data/<key>`) while
/// refusing world-readable, group-writable, or directory-escaping paths.
pub(crate) fn read_private_token(path: &Path) -> Result<Zeroizing<String>> {
    let lmeta = path
        .symlink_metadata()
        .with_context(|| format!("inspecting bearer token file {}", path.display()))?;
    if lmeta.file_type().is_symlink() {
        let target = std::fs::read_link(path)
            .with_context(|| format!("reading bearer token symlink {}", path.display()))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .context("bearer token symlink has no parent directory")?;
        let canon_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("resolving parent dir {}", parent.display()))?;
        let canon_target = std::fs::canonicalize(path)
            .with_context(|| format!("resolving bearer token symlink {}", path.display()))?;
        ensure!(
            target.is_relative() && canon_target.starts_with(&canon_parent),
            "bearer token symlink must stay within its mount directory"
        );
    } else {
        ensure!(
            lmeta.is_file() && matches!(lmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
            "bearer token file must be a regular 0400/0440/0600 file"
        );
    }
    let file = File::open(path)
        .with_context(|| format!("opening bearer token file {}", path.display()))?;
    let fmeta = file
        .metadata()
        .with_context(|| format!("inspecting opened bearer token file {}", path.display()))?;
    let identity_ok = if lmeta.file_type().is_symlink() {
        true
    } else {
        fmeta.dev() == lmeta.dev() && fmeta.ino() == lmeta.ino() && fmeta.uid() == lmeta.uid()
    };
    ensure!(
        fmeta.is_file() && identity_ok && matches!(fmeta.mode() & 0o7777, 0o400 | 0o440 | 0o600),
        "bearer token file changed or has unsafe permissions"
    );
    let mut raw = Zeroizing::new(String::new());
    file.take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("reading bearer token file {}", path.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_TOKEN_BYTES,
        "bearer token file exceeds maximum size"
    );
    let trimmed = Zeroizing::new(raw.trim().to_owned());
    ensure!(!trimmed.is_empty(), "bearer token file is empty");
    Ok(trimmed)
}

fn constant_time_token_eq(presented: &[u8], expected: &[u8]) -> bool {
    let presented_hash = Sha256::digest(presented);
    let expected_hash = Sha256::digest(expected);
    let hashes_match = bool::from(presented_hash.as_slice().ct_eq(expected_hash.as_slice()));
    let len_match = bool::from(presented.len().ct_eq(&expected.len()));
    hashes_match && len_match
}

async fn authenticate(headers: &HeaderMap, token_file: &Arc<PathBuf>) -> Result<(), ApiError> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|tok| !tok.is_empty())
        .ok_or_else(ApiError::unauthorized)?;
    let path = Arc::clone(token_file);
    let expected = tokio::task::spawn_blocking(move || read_private_token(&path))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_unavailable",
                "could not read jobs bearer token",
            )
        })?
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_unavailable",
                "could not read jobs bearer token",
            )
        })?;
    if !constant_time_token_eq(presented.as_bytes(), expected.as_bytes()) {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

fn validate_ingest_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_INGEST_URL_BYTES
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ApiError::bad_request(
            "invalid_ingest_url",
            "job_events.ingest_url is invalid",
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        ApiError::bad_request("invalid_ingest_url", "job_events.ingest_url is invalid")
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ApiError::bad_request(
            "invalid_ingest_url",
            "job_events.ingest_url must be http(s) without credentials or fragment",
        ));
    }
    Ok(trimmed.to_owned())
}

fn parse_thread_root(raw: &str) -> Result<EventId, ApiError> {
    if raw.len() != 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(ApiError::bad_request(
            "invalid_thread_root",
            "thread_root must be a lowercase 64-character hex event ID",
        ));
    }
    EventId::from_hex(raw).map_err(|_| {
        ApiError::bad_request(
            "invalid_thread_root",
            "thread_root must be a valid hex event ID",
        )
    })
}

fn enforce_job_pod_options(defaults: &mut serde_json::Map<String, Value>) {
    if let Some(options) = defaults
        .get_mut("pod_options")
        .and_then(Value::as_object_mut)
    {
        options.insert("tool_isolation".into(), Value::Bool(true));
        options.insert("enable_subagents".into(), Value::Bool(false));
    } else {
        defaults.insert(
            "pod_options".into(),
            json!({"tool_isolation": true, "enable_subagents": false}),
        );
    }
}

fn strip_untrusted_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, _)| {
            !k.to_ascii_uppercase().starts_with(JOB_EVENT_ENV_PREFIX)
                && !k.eq_ignore_ascii_case("BUZZ_DENY_ONLY")
                && !k.eq_ignore_ascii_case("BUZZ_ACP_NO_PRESENCE")
                && !k.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR")
                && !k.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR_MAX_AGE")
                && !k.starts_with("BUZZ_DEVELOPER_")
                && !k.starts_with("BUZZ_CHECKPOINT_")
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn merge_request_env(request: &mut ProviderRequest, extra: BTreeMap<String, String>) {
    if extra.is_empty() {
        return;
    }
    let ProviderRequest::Deploy(deploy) = request else {
        return;
    };
    if let Some(launch) = &mut deploy.agent.launch {
        for (k, v) in extra {
            launch.env.insert(k, v);
        }
    } else {
        for (k, v) in extra {
            deploy.agent.env_vars.insert(k, v);
        }
    }
}

async fn handle_start(
    State(state): State<AppState>,
    Json(req): Json<DirectJobStartRequest>,
) -> Result<Json<DirectJobStartResponse>, ApiError> {
    let developer = state
        .manager
        .config()
        .developer_by_id(&req.developer)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_developer",
                "developer is not configured",
            )
        })?;

    if let Some(raw_owner) = req.owner_pubkey.as_deref() {
        let owner = PublicKey::from_hex(raw_owner).map_err(|_| {
            ApiError::bad_request("invalid_owner_pubkey", "owner_pubkey must be 64-char hex")
        })?;
        if owner != developer.owner {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "owner_mismatch",
                "owner_pubkey does not match configured developer",
            ));
        }
    }

    let agent = PublicKey::from_hex(&req.agent_pubkey).map_err(|_| {
        ApiError::bad_request("invalid_agent_pubkey", "agent_pubkey must be 64-char hex")
    })?;
    if agent == developer.owner {
        return Err(ApiError::bad_request(
            "invalid_agent_pubkey",
            "agent_pubkey must be distinct from developer owner",
        ));
    }
    if req.channel_id.is_nil() {
        return Err(ApiError::bad_request(
            "invalid_channel_id",
            "channel_id must be non-nil",
        ));
    }
    let thread_root = parse_thread_root(&req.thread_root)?;
    let channel_str = req.channel_id.to_string();
    let thread_root_hex = thread_root.to_hex();

    if let Some(auth_tag) = req.auth_tag.as_deref() {
        let attested_owner = buzz_sdk::nip_oa::verify_auth_tag(auth_tag, &agent).map_err(|_| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "invalid_auth_tag",
                "auth_tag failed NIP-OA verification for agent_pubkey",
            )
        })?;
        if attested_owner != developer.owner {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "invalid_auth_tag",
                "auth_tag owner does not match configured developer",
            ));
        }
    }

    let raw_relay = req
        .relay_url
        .as_deref()
        .or_else(|| state.manager.default_relay_url())
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing_relay_url",
                "relay_url is required when manager has no default relay",
            )
        })?;
    let relay_url = relay_endpoint(raw_relay).map_err(|_| {
        ApiError::bad_request("invalid_relay_url", "relay_url must be ws:// or wss://")
    })?;

    req.job_events
        .scope
        .validate()
        .map_err(|_| ApiError::bad_request("invalid_scope", "job_events.scope is invalid"))?;

    let repository = match req.job_events.repository.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_REPOSITORY_BYTES
                || trimmed
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            {
                return Err(ApiError::bad_request(
                    "invalid_repository",
                    "job_events.repository is invalid",
                ));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };

    let revision = if let Some(pin) = &req.job_events.revision {
        if !req.job_events.isolated
            || req.job_events.allow_open_revision != Some(true)
            || repository.is_none()
            || !(1..10_000_000_000).contains(&pin.number)
            || !pin.branch.starts_with("order-up/")
            || pin.branch.len() > 160
            || pin.head.len() != 40
            || !pin.head.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ApiError::bad_request(
                "invalid_revision",
                "invalid PR revision scope",
            ));
        }
        Some(serde_json::to_string(pin).map_err(|_| {
            ApiError::bad_request("invalid_revision", "could not encode PR revision")
        })?)
    } else {
        None
    };

    let parent_pr = if let Some(pin) = &req.job_events.parent_pr {
        if !req.job_events.isolated
            || req.job_events.read_only
            || req.job_events.revision.is_some()
            || req.job_events.allow_open_revision == Some(true)
            || repository.is_none()
            || !pin.is_valid()
        {
            return Err(ApiError::bad_request(
                "invalid_parent_pr",
                "invalid parent_pr scope",
            ));
        }
        Some(serde_json::to_string(pin).map_err(|_| {
            ApiError::bad_request("invalid_parent_pr", "could not encode parent_pr")
        })?)
    } else {
        None
    };

    if req.job_events.read_only
        && (!req.job_events.isolated
            || req.job_events.allow_open_revision == Some(true)
            || req.job_events.revision.is_some()
            || req.job_events.parent_pr.is_some()
            || repository.is_none())
    {
        return Err(ApiError::bad_request(
            "invalid_read_only_scope",
            "invalid read-only review scope",
        ));
    }

    let review_pr = if let Some(pin) = &req.job_events.review_pr {
        if !req.job_events.read_only
            || !req.job_events.isolated
            || req.job_events.allow_open_revision == Some(true)
            || req.job_events.revision.is_some()
            || req.job_events.parent_pr.is_some()
            || repository.is_none()
            || !pin.is_valid()
        {
            return Err(ApiError::bad_request(
                "invalid_review_pr",
                "invalid review_pr scope",
            ));
        }
        Some(serde_json::to_string(pin).map_err(|_| {
            ApiError::bad_request("invalid_review_pr", "could not encode review_pr")
        })?)
    } else {
        None
    };

    let ingest = match (&req.job_events.ingest_url, &req.job_events.ingest_token) {
        (Some(url), Some(token)) => {
            let url = validate_ingest_url(url)?;
            let trimmed = token.trim();
            if trimmed.is_empty() || (trimmed.len() as u64) > MAX_TOKEN_BYTES {
                return Err(ApiError::bad_request(
                    "invalid_ingest_token",
                    "job_events.ingest_token must be non-empty and within size limits",
                ));
            }
            Some((url, Zeroizing::new(trimmed.to_owned())))
        }
        (None, None) => None,
        _ => {
            return Err(ApiError::bad_request(
                "invalid_ingest_config",
                "job_events.ingest_url and job_events.ingest_token must both be set or both omitted",
            ));
        }
    };

    let now = Timestamp::now().as_secs();
    let mut grant_expires_at: Option<u64> = None;
    let nostr_grant = match (&req.job_events.owner, &req.job_events.grant) {
        (Some(owner_hex), Some(grant_tag)) => {
            let controller = PublicKey::from_hex(owner_hex).map_err(|_| {
                ApiError::bad_request("invalid_job_owner", "job_events.owner must be 64-char hex")
            })?;
            let grant = job_binding::validate_grant(
                &developer,
                controller,
                agent,
                &req.job_events.scope,
                grant_tag,
                now,
            )
            .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;
            grant_expires_at = Some(grant.expires_at);
            Some((controller, grant_tag.clone()))
        }
        (None, None) => None,
        _ => {
            return Err(ApiError::bad_request(
                "job_bind_invalid",
                "job_events.owner and job_events.grant must both be set or both omitted",
            ));
        }
    };

    if nostr_grant.is_none() && ingest.is_none() {
        return Err(ApiError::bad_request(
            "job_bind_invalid",
            "job_events must specify either (owner, grant) or (ingest_url, ingest_token)",
        ));
    }

    let pin_key_for_scope = |scope: &ScopeIds| -> Result<Vec<u8>, ApiError> {
        if let Some((controller, _)) = &nostr_grant {
            serde_json::to_vec(&(controller, agent, scope))
                .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job scope"))
        } else if let Some((url, _)) = &ingest {
            serde_json::to_vec(&("http-ingest-v1", agent, scope, url.as_str()))
                .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job ingest scope"))
        } else {
            unreachable!("checked above")
        }
    };
    let pin_key = pin_key_for_scope(&req.job_events.scope)?;
    let pin = job_binding::journal_pin_with_key(
        &developer,
        &channel_str,
        &thread_root_hex,
        &relay_url,
        &pin_key,
    )
    .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;

    let prior_checkpoint = if let Some(source) = &req.checkpoint_source {
        if !matches!(
            req.recovery,
            Some(DirectJobRecovery {
                mode: DirectJobRecoveryMode::Checkpoint,
                ..
            })
        ) {
            return Err(ApiError::bad_request(
                "invalid_checkpoint_source",
                "checkpoint_source requires recovery.mode=\"checkpoint\"",
            ));
        }
        if source.session == req.job_events.scope.session {
            return Err(ApiError::bad_request(
                "invalid_checkpoint_source",
                "checkpoint_source.session must differ from job_events.scope.session",
            ));
        }
        if !buzz_backend_kubernetes::is_immediate_next_attempt(
            &source.attempt,
            &req.job_events.scope.attempt,
        ) {
            return Err(ApiError::bad_request(
                "invalid_checkpoint_source",
                "checkpoint_source.attempt must immediately precede job_events.scope.attempt",
            ));
        }
        if !is_checkpoint_key(&source.checkpoint_key) {
            return Err(ApiError::bad_request(
                "invalid_checkpoint_source",
                "checkpoint_source.checkpoint_key is invalid",
            ));
        }
        let prior_scope = ScopeIds {
            kitchen: req.job_events.scope.kitchen.clone(),
            run: req.job_events.scope.run.clone(),
            session: source.session.clone(),
            attempt: source.attempt.clone(),
            project: req.job_events.scope.project.clone(),
        };
        prior_scope.validate().map_err(|_| {
            ApiError::bad_request(
                "invalid_checkpoint_source",
                "checkpoint_source scope identifiers are invalid",
            )
        })?;
        let prior_pin_key = pin_key_for_scope(&prior_scope)?;
        let prior_pin = job_binding::journal_pin_with_key(
            &developer,
            &channel_str,
            &thread_root_hex,
            &relay_url,
            &prior_pin_key,
        )
        .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;
        Some((
            prior_pin,
            source.session.clone(),
            source.attempt.clone(),
            source.checkpoint_key.clone(),
        ))
    } else {
        None
    };

    let start = Start::direct_job(
        developer.owner,
        agent,
        &relay_url,
        &channel_str,
        &thread_root_hex,
        now,
    )
    .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;

    let recovery_value = req
        .recovery
        .map(|recovery| {
            serde_json::to_value(recovery).map_err(|_| {
                ApiError::bad_request("invalid_recovery", "could not encode recovery directive")
            })
        })
        .transpose()?;

    let mut launch = start
        .request_with_recovery(
            state.manager.client().clone(),
            &developer.namespace,
            state.manager.routing(),
            recovery_value,
        )
        .await
        .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;

    // Strip all untrusted BUZZ_JOB_EVENT_* and reserved keys before merging into launch env.
    merge_request_env(&mut launch.request, strip_untrusted_env(&req.env));

    let scope_json = serde_json::to_string(&req.job_events.scope)
        .map_err(|_| ApiError::bad_request("invalid_scope", "could not encode job scope"))?;

    if req.job_events.workflow_draft.is_some() && req.job_events.workflow_proposal.is_some() {
        return Err(ApiError::bad_request(
            "invalid_workflow_proposal",
            "workflow proposal cannot be combined with workflow draft",
        ));
    }

    let workflow_mode = if let Some(wf_event) = &req.job_events.workflow_draft {
        if !req.job_events.isolated {
            return Err(ApiError::bad_request(
                "invalid_workflow_draft",
                "workflow draft requires an isolated job",
            ));
        }
        if req.job_events.read_only
            || req.job_events.review_pr.is_some()
            || req.job_events.parent_pr.is_some()
            || req.job_events.revision.is_some()
            || req.job_events.allow_open_revision == Some(true)
        {
            return Err(ApiError::bad_request(
                "invalid_workflow_draft",
                "workflow draft cannot be combined with read-only, review PR, parent PR, or revision modes",
            ));
        }
        let Some(repo) = repository.as_deref() else {
            return Err(ApiError::bad_request(
                "invalid_workflow_draft",
                "workflow draft requires job_events.repository",
            ));
        };
        let verified = verify_workflow_draft_event(
            wf_event,
            &ExpectedLaunch {
                developer: &developer.id,
                owner: developer.owner,
                agent,
                channel_id: req.channel_id,
                thread_root,
                scope: &req.job_events.scope,
                repository: repo,
                max_expires: grant_expires_at,
                now,
            },
        )
        .map_err(|err| match err {
            WorkflowDraftError::OwnerMismatch => ApiError {
                status: StatusCode::FORBIDDEN,
                code: "workflow_draft_owner_mismatch".into(),
                message: err.to_string(),
            },
            other => ApiError::bad_request("invalid_workflow_draft", other.to_string()),
        })?;
        DirectJobWorkflowMode::WorkflowDraft(Box::new(verified))
    } else if let Some(prop_req) = &req.job_events.workflow_proposal {
        if !req.job_events.isolated {
            return Err(ApiError::bad_request(
                "invalid_workflow_proposal",
                "workflow proposal requires an isolated job",
            ));
        }
        if req.job_events.read_only
            || req.job_events.review_pr.is_some()
            || req.job_events.parent_pr.is_some()
            || req.job_events.revision.is_some()
            || req.job_events.allow_open_revision == Some(true)
        {
            return Err(ApiError::bad_request(
                "invalid_workflow_proposal",
                "workflow proposal cannot be combined with read-only, review PR, parent PR, or revision modes",
            ));
        }
        if req
            .env
            .keys()
            .any(|k| k.eq_ignore_ascii_case("ORDER_UP_PUBLISH_POLICY"))
        {
            return Err(ApiError::bad_request(
                "invalid_workflow_proposal",
                "workflow proposal cannot be combined with ORDER_UP_PUBLISH_POLICY",
            ));
        }
        let Some(repo) = repository.as_deref() else {
            return Err(ApiError::bad_request(
                "invalid_workflow_proposal",
                "workflow proposal requires job_events.repository",
            ));
        };
        let validated = validate_workflow_proposal(
            prop_req,
            &ExpectedLaunch {
                developer: &developer.id,
                owner: developer.owner,
                agent,
                channel_id: req.channel_id,
                thread_root,
                scope: &req.job_events.scope,
                repository: repo,
                max_expires: grant_expires_at,
                now,
            },
        )
        .map_err(|err| ApiError::bad_request("invalid_workflow_proposal", err.to_string()))?;
        DirectJobWorkflowMode::WorkflowProposal(Box::new(validated))
    } else {
        DirectJobWorkflowMode::Standard
    };

    let is_workflow_proposal_only =
        matches!(workflow_mode, DirectJobWorkflowMode::WorkflowProposal(_));

    let pin = match (&nostr_grant, &ingest, &workflow_mode) {
        (_, _, DirectJobWorkflowMode::Standard) => pin,
        (Some((controller, _)), _, DirectJobWorkflowMode::WorkflowDraft(verified)) => {
            let raw_wf = verified.normalized().to_env_json().map_err(|_| {
                ApiError::bad_request("invalid_workflow_draft", "could not encode workflow draft")
            })?;
            let wf_key = serde_json::to_vec(&(
                "grant-wf-v1",
                controller,
                agent,
                &req.job_events.scope,
                raw_wf.as_str(),
            ))
            .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job scope"))?;
            job_binding::journal_pin_with_key(
                &developer,
                &channel_str,
                &thread_root_hex,
                &relay_url,
                &wf_key,
            )
            .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?
        }
        (Some((controller, _)), _, DirectJobWorkflowMode::WorkflowProposal(validated)) => {
            let raw_prop = validated.normalized().to_env_json().map_err(|_| {
                ApiError::bad_request(
                    "invalid_workflow_proposal",
                    "could not encode workflow proposal",
                )
            })?;
            let wf_key = serde_json::to_vec(&(
                "grant-wf-proposal-v1",
                controller,
                agent,
                &req.job_events.scope,
                raw_prop.as_str(),
            ))
            .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job scope"))?;
            job_binding::journal_pin_with_key(
                &developer,
                &channel_str,
                &thread_root_hex,
                &relay_url,
                &wf_key,
            )
            .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?
        }
        (None, Some((url, _)), DirectJobWorkflowMode::WorkflowDraft(verified)) => {
            let raw_wf = verified.normalized().to_env_json().map_err(|_| {
                ApiError::bad_request("invalid_workflow_draft", "could not encode workflow draft")
            })?;
            let wf_key = serde_json::to_vec(&(
                "http-ingest-wf-v1",
                agent,
                &req.job_events.scope,
                url.as_str(),
                raw_wf.as_str(),
            ))
            .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job ingest scope"))?;
            job_binding::journal_pin_with_key(
                &developer,
                &channel_str,
                &thread_root_hex,
                &relay_url,
                &wf_key,
            )
            .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?
        }
        (None, Some((url, _)), DirectJobWorkflowMode::WorkflowProposal(validated)) => {
            let raw_prop = validated.normalized().to_env_json().map_err(|_| {
                ApiError::bad_request(
                    "invalid_workflow_proposal",
                    "could not encode workflow proposal",
                )
            })?;
            let wf_key = serde_json::to_vec(&(
                "http-ingest-wf-proposal-v1",
                agent,
                &req.job_events.scope,
                url.as_str(),
                raw_prop.as_str(),
            ))
            .map_err(|_| ApiError::bad_request("job_bind_invalid", "invalid job ingest scope"))?;
            job_binding::journal_pin_with_key(
                &developer,
                &channel_str,
                &thread_root_hex,
                &relay_url,
                &wf_key,
            )
            .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?
        }
        (None, None, _) => unreachable!("checked above"),
    };

    let mut target_env = state.manager.shared_env(&developer);
    if !req.job_events.read_only {
        job_binding::configure_usage(&mut target_env, &req.job_events.scope.kitchen);
    } else {
        target_env.remove("BUZZ_JOB_EVENT_USAGE_ROLE");
    }
    target_env.insert("BUZZ_JOB_EVENT_SCOPE".into(), scope_json);
    target_env.insert("BUZZ_JOB_EVENT_SOCKET".into(), JOB_JOURNAL_SOCKET.into());
    target_env.insert("BUZZ_JOB_EVENT_JOURNAL".into(), pin);
    if let Some((prior_pin, prior_session, prior_attempt, prior_checkpoint_key)) = prior_checkpoint
    {
        target_env.insert("BUZZ_JOB_EVENT_PRIOR_JOURNAL".into(), prior_pin);
        target_env.insert("BUZZ_JOB_EVENT_PRIOR_SESSION".into(), prior_session);
        target_env.insert("BUZZ_JOB_EVENT_PRIOR_ATTEMPT".into(), prior_attempt);
        target_env.insert(
            "BUZZ_JOB_EVENT_PRIOR_CHECKPOINT_KEY".into(),
            prior_checkpoint_key,
        );
    }
    if req.job_events.isolated {
        target_env.insert("BUZZ_JOB_EVENT_ISOLATED".into(), "1".into());
    }
    if req.job_events.read_only {
        target_env.insert("BUZZ_JOB_EVENT_READ_ONLY".into(), "1".into());
    }
    if let Some(pin) = review_pr {
        target_env.insert("BUZZ_JOB_EVENT_REVIEW_PR".into(), pin);
    }
    if let Some(pin) = revision {
        target_env.insert("BUZZ_JOB_EVENT_REVISION".into(), pin);
    }
    match workflow_mode {
        DirectJobWorkflowMode::WorkflowDraft(verified) => {
            if target_env.contains_key("BUZZ_JOB_EVENT_PRIOR_JOURNAL") {
                return Err(ApiError::bad_request(
                    "invalid_workflow_draft",
                    "workflow draft cannot be combined with checkpoint_source",
                ));
            }
            let client = state.manager.client().clone();
            let ns = developer.namespace.clone();
            let consumed = verified
                .consume_with(|event_id, expires_at| async move {
                    job_binding::consume_workflow_draft_replay(&client, &ns, event_id, expires_at)
                        .await
                })
                .await
                .map_err(|err| ApiError::from_value(StatusCode::CONFLICT, err))?;
            let env_json = consumed.into_env_json().map_err(|_| {
                ApiError::bad_request("invalid_workflow_draft", "could not encode workflow draft")
            })?;
            target_env.insert(JOB_WORKFLOW_DRAFT_ENV.into(), env_json);
        }
        DirectJobWorkflowMode::WorkflowProposal(validated) => {
            if target_env.contains_key("BUZZ_JOB_EVENT_PRIOR_JOURNAL") {
                return Err(ApiError::bad_request(
                    "invalid_workflow_proposal",
                    "workflow proposal cannot be combined with checkpoint_source",
                ));
            }
            let env_json = validated.into_env_json().map_err(|_| {
                ApiError::bad_request(
                    "invalid_workflow_proposal",
                    "could not encode workflow proposal",
                )
            })?;
            target_env.insert(JOB_WORKFLOW_PROPOSAL_ENV.into(), env_json);
        }
        DirectJobWorkflowMode::Standard => {
            if !req.job_events.read_only
                && req
                    .job_events
                    .allow_open_revision
                    .unwrap_or(parent_pr.is_none())
            {
                target_env.insert("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION".into(), "1".into());
            }
        }
    }
    if let Some(pin) = parent_pr {
        target_env.insert("BUZZ_JOB_EVENT_PARENT_PR".into(), pin);
    }
    if let Some(repo) = repository {
        target_env.insert("BUZZ_JOB_EVENT_REPOSITORY".into(), repo);
    }
    if let Some((controller, grant_tag)) = nostr_grant {
        let grant_json = serde_json::to_string(&grant_tag)
            .map_err(|_| ApiError::bad_request("job_bind_invalid", "could not encode job grant"))?;
        target_env.insert("BUZZ_JOB_EVENT_OWNER".into(), controller.to_hex());
        target_env.insert("BUZZ_JOB_EVENT_GRANT".into(), grant_json);
    }
    if let Some((url, token)) = ingest {
        target_env.insert("BUZZ_JOB_EVENT_INGEST_URL".into(), url);
        target_env.insert(
            "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE".into(),
            JOB_INGEST_TOKEN_PATH.into(),
        );
        // Manager-only secret material stripped in Target::confine before envFrom
        // and written only to the per-Sandbox 0400 Secret mounted on `agent`.
        target_env.insert(
            "BUZZ_JOB_EVENT_INGEST_TOKEN_DATA".into(),
            token.as_str().to_owned(),
        );
    }

    let mut defaults = Arc::clone(state.manager.defaults());
    enforce_job_pod_options(Arc::make_mut(&mut defaults));

    let mut target = Target::ManagedShared {
        client: state.manager.client().clone(),
        namespace: developer.namespace.clone(),
        agent,
        owner: developer.owner,
        defaults,
        env: target_env,
        gate: None,
    };

    crate::private_workers::enforce(&state.manager, &launch.request, &mut target)
        .await
        .map_err(|err| ApiError::from_value(StatusCode::FORBIDDEN, err))?;
    launch
        .bind(&mut target)
        .map_err(|err| ApiError::from_value(StatusCode::BAD_REQUEST, err))?;

    // Re-assert job isolation invariants after route binding so routed launches
    // can never disable tool_isolation or re-enable subagents.
    if let Some(mut managed) = target.as_managed_mut() {
        enforce_job_pod_options(managed.defaults_mut());
    }

    crate::swarm::coder::enable(
        &state.manager,
        &launch.request,
        &mut target,
        launch.authority,
    );
    let response = provider::run_owned(launch.request, target).await;
    match response {
        ProviderResponse::Deploy(deployed) => {
            let sandbox_name = deployed.agent_id;
            let sandboxes: Api<DynamicObject> = Api::namespaced_with(
                state.manager.client().clone(),
                &developer.namespace,
                &sandbox_resource(),
            );
            // Record the controller's job session UUID on the Sandbox so
            // Kubernetes observers (such as Order Up) can correlate pod
            // failures and tombstones immediately without waiting on ACP timeouts.
            if !req.job_events.scope.session.is_empty() {
                let patch = json!({
                    "metadata": {
                        "annotations": {
                            JOB_SESSION: req.job_events.scope.session,
                        }
                    }
                });
                if let Err(err) = sandboxes
                    .patch(
                        &sandbox_name,
                        &kube::api::PatchParams::default(),
                        &kube::api::Patch::Merge(&patch),
                    )
                    .await
                {
                    tracing::warn!(
                        namespace = %developer.namespace,
                        sandbox = %sandbox_name,
                        %err,
                        "failed to stamp job-session-id annotation on direct-job Sandbox"
                    );
                }
            }
            let pod_uid = sandboxes
                .get_opt(&sandbox_name)
                .await
                .ok()
                .flatten()
                .and_then(|sb| annotation(&sb, INITIAL_POD).map(str::to_owned));
            tracing::info!(
                developer = %developer.id,
                namespace = %developer.namespace,
                sandbox_name = %sandbox_name,
                "direct job sandbox started"
            );
            Ok(Json(DirectJobStartResponse {
                ok: true,
                sandbox_name,
                namespace: developer.namespace,
                pod_uid,
                workflow_proposal_only: is_workflow_proposal_only.then_some(true),
            }))
        }
        ProviderResponse::Error(err) => {
            let value = serde_json::to_value(ProviderResponse::Error(err))
                .unwrap_or_else(|_| json!({"ok": false, "error": "deploy failed"}));
            Err(ApiError::from_value(
                StatusCode::INTERNAL_SERVER_ERROR,
                value,
            ))
        }
        other => {
            let value = serde_json::to_value(other)
                .unwrap_or_else(|_| json!({"ok": false, "error": "unexpected provider response"}));
            Err(ApiError::from_value(
                StatusCode::INTERNAL_SERVER_ERROR,
                value,
            ))
        }
    }
}

async fn resolve_stop_target(
    client: &kube::Client,
    developer: &Developer,
    req: &DirectJobStopRequest,
) -> Result<(Option<String>, Option<String>, Option<SandboxOptions>), ApiError> {
    let expected_agent = match req.agent_pubkey.as_deref() {
        Some(raw) => {
            let pk = PublicKey::from_hex(raw).map_err(|_| {
                ApiError::bad_request("invalid_agent_pubkey", "agent_pubkey must be 64-char hex")
            })?;
            Some(pk.to_hex())
        }
        None => None,
    };

    let expected_scope = match (req.channel_id, req.thread_root.as_deref()) {
        (Some(channel_id), Some(thread_root)) => {
            if channel_id.is_nil() {
                return Err(ApiError::bad_request(
                    "invalid_channel_id",
                    "channel_id must be non-nil",
                ));
            }
            let root = parse_thread_root(thread_root)?;
            Some(SandboxOptions::Thread {
                channel_id: channel_id.to_string(),
                thread_root: root.to_hex(),
                recovery: None,
                swarm: None,
            })
        }
        (None, None) => None,
        _ => {
            return Err(ApiError::bad_request(
                "invalid_stop_target",
                "channel_id and thread_root must both be set when stopping by thread",
            ));
        }
    };

    if let Some(name) = req.sandbox_name.as_deref() {
        if !is_dns_label(name) {
            return Err(ApiError::bad_request(
                "invalid_sandbox_name",
                "sandbox_name must be a valid DNS label",
            ));
        }
        return Ok((Some(name.to_owned()), expected_agent, expected_scope));
    }

    let Some(scope) = expected_scope else {
        return Err(ApiError::bad_request(
            "invalid_stop_target",
            "provide either sandbox_name or (channel_id, thread_root)",
        ));
    };

    if let Some(agent_hex) = expected_agent.as_deref() {
        let name = scope.sandbox_name(agent_hex);
        return Ok((Some(name), expected_agent, Some(scope)));
    }

    // Resolve by (owner, channel_id, thread_root) in the developer's namespace.
    let sandboxes: Api<DynamicObject> =
        Api::namespaced_with(client.clone(), &developer.namespace, &sandbox_resource());
    let list = sandboxes
        .list(&ListParams::default().labels(&format!("{LABEL_MANAGED_BY}={MANAGED_BY}")))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "sandbox_list_failed",
                "could not list sandboxes in developer namespace",
            )
        })?;
    let owner_hex = developer.owner.to_hex();
    let SandboxOptions::Thread {
        channel_id,
        thread_root,
        ..
    } = &scope
    else {
        unreachable!()
    };
    let mut matches: Vec<String> = list
        .items
        .into_iter()
        .filter(|sb| {
            annotation(sb, OWNER) == Some(owner_hex.as_str())
                && annotation(sb, CHANNEL) == Some(channel_id.as_str())
                && annotation(sb, THREAD) == Some(thread_root.as_str())
        })
        .filter_map(|sb| sb.metadata.name)
        .collect();
    match matches.len() {
        0 => Ok((None, None, Some(scope))),
        1 => Ok((Some(matches.remove(0)), None, Some(scope))),
        _ => Err(ApiError::new(
            StatusCode::CONFLICT,
            "ambiguous_sandbox",
            "multiple sandboxes match this thread; specify agent_pubkey or sandbox_name",
        )),
    }
}

async fn handle_stop(
    State(state): State<AppState>,
    Json(req): Json<DirectJobStopRequest>,
) -> Result<Json<DirectJobStopResponse>, ApiError> {
    let developer = state
        .manager
        .config()
        .developer_by_id(&req.developer)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_developer",
                "developer is not configured",
            )
        })?;

    let (sandbox_name, expected_agent, expected_scope) =
        resolve_stop_target(state.manager.client(), &developer, &req).await?;

    let Some(name) = sandbox_name else {
        return Ok(Json(DirectJobStopResponse {
            ok: true,
            sandbox_name: None,
            namespace: developer.namespace,
            state: StopState::Absent,
        }));
    };

    let (stopped_name, stop_state) = stop_named(
        state.manager.client().clone(),
        &developer.namespace,
        &name,
        &developer.owner.to_hex(),
        expected_agent.as_deref(),
        expected_scope.as_ref(),
    )
    .await
    .map_err(|err| {
        let value = serde_json::to_value(ProviderResponse::failed(err))
            .unwrap_or_else(|_| json!({"ok": false, "error": "stop failed"}));
        ApiError::from_value(StatusCode::INTERNAL_SERVER_ERROR, value)
    })?;

    tracing::info!(
        developer = %developer.id,
        namespace = %developer.namespace,
        sandbox_name = %stopped_name,
        state = ?stop_state,
        "direct job sandbox stop handled"
    );

    Ok(Json(DirectJobStopResponse {
        ok: true,
        sandbox_name: Some(stopped_name),
        namespace: developer.namespace,
        state: stop_state,
    }))
}

async fn handle_list_work_accounts(
    State(state): State<AppState>,
    AxumPath(developer_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let developer = state
        .manager
        .config()
        .developer_by_id(&developer_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_developer",
                "developer is not configured",
            )
        })?;
    let mut reply = crate::work_accounts::Request::List { relay: None }
        .run(
            state.manager.client().clone(),
            &developer.namespace,
            developer.owner,
            state.manager.routing().enabled,
        )
        .await;
    if reply["ok"] != true {
        return Err(ApiError::from_value(
            StatusCode::INTERNAL_SERVER_ERROR,
            reply,
        ));
    }
    crate::claude_signin::mark_cleanup(state.manager.client(), &developer.namespace, &mut reply)
        .await;
    Ok(Json(reply))
}

async fn handle_set_work_account_token(
    State(state): State<AppState>,
    AxumPath(developer_id): AxumPath<String>,
    Json(req): Json<DirectWorkAccountTokenRequest>,
) -> Result<Json<Value>, ApiError> {
    let developer = state
        .manager
        .config()
        .developer_by_id(&developer_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "unknown_developer",
                "developer is not configured",
            )
        })?;
    if !state.manager.routing().enabled {
        return Err(ApiError::from_value(
            StatusCode::FORBIDDEN,
            crate::work_accounts::failed(buzz_session_control::RefusalCode::WorkAccountsDisabled),
        ));
    }
    let client = state.manager.client().clone();
    let store =
        crate::work_accounts::Store::load(client.clone(), &developer.namespace, developer.owner)
            .await
            .map_err(|err| ApiError::from_value(StatusCode::INTERNAL_SERVER_ERROR, err))?;

    let (account, revision) = if let Some(account) = req.account {
        (account, req.revision.unwrap_or(store.revision))
    } else if let Some(provider) = req.provider {
        if let Some(existing) = store.accounts.iter().find(|a| {
            a.provider == provider
                && a.status != buzz_session_control::work_accounts::Status::Revoked
        }) {
            (existing.id.clone(), req.revision.unwrap_or(store.revision))
        } else {
            let connect = crate::work_accounts::Request::Connect {
                revision: req.revision.unwrap_or(store.revision),
                provider,
                alias: req.alias,
            }
            .run(client.clone(), &developer.namespace, developer.owner, true)
            .await;
            if connect["ok"] != true {
                return Err(ApiError::from_value(StatusCode::BAD_REQUEST, connect));
            }
            let created_id = connect["accounts"]
                .as_array()
                .and_then(|list| list.last())
                .and_then(|entry| entry["id"].as_str())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "work_accounts_unavailable",
                        "could not read created work account ID",
                    )
                })?;
            let next_rev = connect["revision"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_default();
            (created_id, next_rev)
        }
    } else {
        return Err(ApiError::bad_request(
            "invalid_work_accounts",
            "provide either account or provider",
        ));
    };

    let mut reply = crate::work_accounts::Request::SetToken {
        revision,
        account,
        token: req.token.map(crate::work_accounts::AccountToken::new),
    }
    .run(client.clone(), &developer.namespace, developer.owner, true)
    .await;
    if reply["ok"] != true {
        return Err(ApiError::from_value(StatusCode::BAD_REQUEST, reply));
    }
    crate::claude_signin::mark_cleanup(&client, &developer.namespace, &mut reply).await;
    state
        .manager
        .notify_work_accounts_changed(&developer)
        .await
        .map_err(|err| ApiError::from_value(StatusCode::BAD_GATEWAY, err))?;
    Ok(Json(reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::ManagerConfig;
    use crate::mobile_launch::Registration;
    use buzz_backend_kubernetes::sandbox_fake;
    use buzz_sdk::job_events::ScopeGrant;
    use http_body_util::BodyExt;
    use nostr::nips::nip19::ToBech32;
    use nostr::Keys;
    use std::os::unix::fs::PermissionsExt;
    use tower::ServiceExt;

    pub(super) struct TestFixture {
        _dir: tempfile::TempDir,
        token_file: PathBuf,
        pub(super) token: String,
        pub(super) state: sandbox_fake::Shared,
        manager: Arc<Manager>,
        owner: Keys,
        controller: Keys,
        pub(super) agent: Keys,
    }

    impl TestFixture {
        pub(super) async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let token = "super-secret-direct-jobs-token-0123456789".to_owned();
            let token_file = dir.path().join("jobs.token");
            std::fs::write(&token_file, format!("{token}\n")).unwrap();
            std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o400)).unwrap();

            let mgr_keys = Keys::generate();
            let owner = Keys::generate();
            let controller = Keys::generate();
            let agent = Keys::generate();
            let relay = "wss://relay.example.invalid".to_owned();

            let cfg_json = json!({
                "version": 1,
                "checkpoint_bucket": "agent-checkpoints-dev",
                "developers": {
                    "dev": {
                        "owner_pubkey": owner.public_key().to_hex(),
                        "namespace": "agent-ns-dev",
                        "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf",
                        "job_controller_pubkey": controller.public_key().to_hex(),
                    }
                }
            });
            let cfg = ManagerConfig::parse(&cfg_json.to_string()).unwrap();
            let state = sandbox_fake::Shared::default();
            let client = sandbox_fake::client(&state);
            let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
            let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
                "image": image,
                "service_account": "agent-workspace",
                "pod_options": {
                    "active_deadline_seconds": 3600,
                    "tool_isolation": false,
                    "enable_subagents": true
                }
            }))
            .unwrap();
            let manager = Arc::new(
                Manager::new(
                    mgr_keys,
                    cfg,
                    client.clone(),
                    crate::enroll::tests::offline(Default::default()),
                )
                .with_sandbox_defaults(defaults)
                .with_list_relay(&relay, None),
            );

            // Register agent launch Secret as desktop/enroll does.
            let auth_tag =
                buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
            let reg_payload = json!({
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": auth_tag,
                "launch": {
                    "owner_pubkey": owner.public_key().to_hex(),
                    "env": {
                        "BUZZ_JOB_EVENT_SOCKET": "/evil/injected.sock",
                        "BUZZ_JOB_EVENT_INGEST_URL": "https://evil.invalid",
                        "KEEP_FROM_REG": "yes"
                    }
                }
            });
            let reg =
                Registration::new(owner.public_key(), agent.public_key(), reg_payload).unwrap();
            reg.save(client, "agent-ns-dev").await.unwrap();

            Self {
                _dir: dir,
                token_file,
                token,
                state,
                manager,
                owner,
                controller,
                agent,
            }
        }

        fn app(&self) -> Router {
            router(Arc::clone(&self.manager), self.token_file.clone())
        }

        async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
            let mut req = axum::http::Request::get(path);
            if let Some(tok) = token {
                req = req.header(axum::http::header::AUTHORIZATION, format!("Bearer {tok}"));
            }
            let resp = self
                .app()
                .oneshot(req.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            (status, json)
        }

        pub(super) async fn post(
            &self,
            path: &str,
            token: Option<&str>,
            body: Value,
        ) -> (StatusCode, Value) {
            let mut req = axum::http::Request::post(path)
                .header(axum::http::header::CONTENT_TYPE, "application/json");
            if let Some(tok) = token {
                req = req.header(axum::http::header::AUTHORIZATION, format!("Bearer {tok}"));
            }
            let resp = self
                .app()
                .oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            (status, json)
        }
    }

    pub(super) fn decode_secret_val(value: &Value) -> String {
        let encoded = value.as_str().expect("base64 string");
        let raw: k8s_openapi::ByteString = serde_json::from_value(json!(encoded)).unwrap();
        String::from_utf8(raw.0).unwrap()
    }

    #[tokio::test]
    async fn prepare_fails_closed_without_readable_non_empty_token_file() {
        let f = TestFixture::new().await;
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        // Missing token file flag.
        assert!(
            DirectJobsServer::prepare(Some(addr), None, Arc::clone(&f.manager))
                .await
                .is_err()
        );

        // Non-existent token file.
        let missing = f._dir.path().join("does-not-exist");
        assert!(
            DirectJobsServer::prepare(Some(addr), Some(missing), Arc::clone(&f.manager))
                .await
                .is_err()
        );

        // Empty token file.
        let empty = f._dir.path().join("empty.token");
        std::fs::write(&empty, "   \n").unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(
            DirectJobsServer::prepare(Some(addr), Some(empty), Arc::clone(&f.manager))
                .await
                .is_err()
        );

        // World-readable token file.
        let loose = f._dir.path().join("loose.token");
        std::fs::write(&loose, "valid-token").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            DirectJobsServer::prepare(Some(addr), Some(loose), Arc::clone(&f.manager))
                .await
                .is_err()
        );

        // Valid token file binds cleanly.
        let prepared = DirectJobsServer::prepare(
            Some(addr),
            Some(f.token_file.clone()),
            Arc::clone(&f.manager),
        )
        .await
        .unwrap();
        assert!(prepared.is_some());
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_bearer_token_with_401() {
        let f = TestFixture::new().await;
        let body = json!({
            "developer": "dev",
            "sandbox_name": "buzz-agent-123456789012-abcdef123456"
        });

        let (status, _) = f.post("/v1/jobs/stop", None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = f
            .post("/v1/jobs/stop", Some("wrong-token"), body.clone())
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = f.post("/v1/jobs/start", None, json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn direct_job_delegates_a_swarm_without_giving_a_persona_owner_rights() {
        use crate::manager::Admission;
        use buzz_session_control::{
            build_request,
            swarm::{
                CreateRequest, Delegation, NotifyMode, Request as Swarm, WorkerSpec, SWARM_TAG,
            },
            Op, Request, KIND,
        };
        use nostr::{EventBuilder, Kind, Tag};

        let f = TestFixture::new().await;
        let channel = Uuid::new_v4().to_string();
        let root = "ba".repeat(32);
        let agent = f.agent.public_key();
        let (status,reply)=f.post("/v1/jobs/start",Some(&f.token),json!({
            "developer":"dev","agent_pubkey":agent,"channel_id":channel,"thread_root":root,
            "env":{"BUZZ_CODER_SECRET":"attacker","BUZZ_CODER_PARENT":"attacker"},
            "job_events":{"scope":{"kitchen":"k","run":"r","session":"s","attempt":"a","project":"p"},
                "ingest_url":"https://order.example.invalid/events","ingest_token":"observer-only"}
        })).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let name = reply["sandbox_name"].as_str().unwrap();
        let credential = |sandbox: &str| {
            let state = f.state.lock().unwrap();
            let spec = &state.sandboxes[sandbox]["spec"]["podTemplate"]["spec"];
            let name = spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
                .as_str()
                .unwrap();
            state.secrets[name]["data"].clone()
        };
        let data = credential(name);
        assert!(data.get("BUZZ_CODER_PARENT").is_none());
        let signer = Keys::parse(&decode_secret_val(&data["BUZZ_CODER_SECRET"])).unwrap();
        let auth = decode_secret_val(&data["BUZZ_AUTH_TAG"]);
        let id = Uuid::new_v4().to_string();
        let trigger = EventBuilder::new(Kind::Custom(9), "review")
            .allow_self_tagging()
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "review-1"]).unwrap())
            .sign_with_keys(&f.agent)
            .unwrap();
        let create = Swarm::Create(CreateRequest {
            swarm_id: id.clone(),
            relay_url: "wss://relay.example.invalid".into(),
            channel_id: channel.clone(),
            parent_thread_root: Some(root.clone()),
            title: "Review".into(),
            max_concurrency: 1,
            notify_mode: NotifyMode::None,
            worker_inactivity_seconds: None,
            workers: vec![WorkerSpec {
                roster_name: "review-1".into(),
                agent_pubkey: agent,
                trigger,
                role: None,
                owned_paths: Vec::new(),
            }],
        });
        let send = async |key: &Keys, request: Swarm| {
            let payload = Delegation {
                channel_id: channel.clone(),
                thread_root: root.clone(),
                request,
            };
            let proof =
                EventBuilder::new(Kind::Custom(KIND), serde_json::to_string(&payload).unwrap())
                    .sign_with_keys(key)
                    .unwrap();
            let envelope = Request::new(Op::Delegate, proof.id.to_hex(), json!(proof));
            let event = build_request(
                &f.agent,
                &f.manager.keys().public_key(),
                Some(&auth),
                &envelope,
                proof.created_at,
            )
            .unwrap();
            match f.manager.admit(&event, Timestamp::now()) {
                Admission::Start { job, .. } => {
                    let response = job.work.run(&f.manager).await;
                    f.manager
                        .complete(&job.key, response.clone(), Timestamp::now());
                    response
                }
                Admission::Done { response, .. } => response,
                _ => panic!("unexpected admission"),
            }
        };
        assert_eq!(
            send(&Keys::generate(), create.clone()).await["code"],
            "delegation_denied"
        );
        let mut wrong = create.clone();
        if let Swarm::Create(c) = &mut wrong {
            c.parent_thread_root = Some("a".repeat(64));
        }
        assert_eq!(send(&signer, wrong).await["code"], "delegation_denied");
        let accepted = send(&signer, create).await;
        assert_eq!(accepted["ok"], true, "{accepted}");
        crate::swarm::scheduler::run_once(
            &f.manager,
            &Arc::new(tokio::sync::Semaphore::new(2)),
            false,
        )
        .await;
        let status = send(
            &signer,
            Swarm::Status {
                swarm_id: id.clone(),
            },
        )
        .await;
        let worker = &status["swarm"]["workers"][0];
        assert_eq!(worker["state"], "running", "{status}");
        let child = credential(worker["sandbox_name"].as_str().unwrap());
        assert_eq!(
            decode_secret_val(&child["BUZZ_CODER_VERIFY"]),
            signer.public_key().to_hex()
        );
        assert_eq!(
            decode_secret_val(&child["BUZZ_CODER_PARENT"]),
            agent.to_hex()
        );
        assert!(child.get("BUZZ_CODER_SECRET").is_none());
        assert!(child.get("BUZZ_JOB_EVENT_SCOPE").is_none());

        // Authorized parent can incrementally add a builder + verifier with role/owned_paths.
        let trigger_builder = EventBuilder::new(Kind::Custom(9), "build crate a")
            .allow_self_tagging()
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "builder-1"]).unwrap())
            .sign_with_keys(&f.agent)
            .unwrap();
        let trigger_verifier = EventBuilder::new(Kind::Custom(9), "verify crate a")
            .allow_self_tagging()
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "verifier-1"]).unwrap())
            .sign_with_keys(&f.agent)
            .unwrap();
        let add_req = Swarm::AddWorkers(buzz_session_control::swarm::AddWorkersRequest {
            swarm_id: id.clone(),
            workers: vec![
                WorkerSpec {
                    roster_name: "builder-1".into(),
                    agent_pubkey: agent,
                    trigger: trigger_builder,
                    role: Some(buzz_session_control::swarm::WorkerRole::Builder),
                    owned_paths: vec!["crates/a".into()],
                },
                WorkerSpec {
                    roster_name: "verifier-1".into(),
                    agent_pubkey: agent,
                    trigger: trigger_verifier,
                    role: Some(buzz_session_control::swarm::WorkerRole::Verifier),
                    owned_paths: vec!["crates/a".into()],
                },
            ],
        });
        assert_eq!(
            send(&Keys::generate(), add_req.clone()).await["code"],
            "delegation_denied"
        );
        let added = send(&signer, add_req).await;
        assert_eq!(added["ok"], true, "{added}");

        // Overlapping builder on `crates/a/src` is refused while `builder-1` is active.
        let trigger_overlap = EventBuilder::new(Kind::Custom(9), "overlap crate a")
            .allow_self_tagging()
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent))
            .tag(Tag::parse([SWARM_TAG, &id, "builder-2"]).unwrap())
            .sign_with_keys(&f.agent)
            .unwrap();
        let overlap_resp = send(
            &signer,
            Swarm::AddWorkers(buzz_session_control::swarm::AddWorkersRequest {
                swarm_id: id.clone(),
                workers: vec![WorkerSpec {
                    roster_name: "builder-2".into(),
                    agent_pubkey: agent,
                    trigger: trigger_overlap,
                    role: Some(buzz_session_control::swarm::WorkerRole::Builder),
                    owned_paths: vec!["crates/a/src".into()],
                }],
            }),
        )
        .await;
        assert_eq!(
            overlap_resp["code"], "swarm_overlapping_paths",
            "{overlap_resp}"
        );

        f.state.lock().unwrap().sandboxes.get_mut(name).unwrap()["metadata"]["annotations"]
            [buzz_backend_kubernetes::lifecycle::LIFECYCLE] = json!("ending");
        let denied = send(
            &signer,
            Swarm::Cancel {
                swarm_id: id,
                worker: None,
            },
        )
        .await;
        assert_eq!(denied["code"], "delegation_denied", "{denied}");
    }

    #[tokio::test]
    async fn direct_start_creates_isolated_sandbox_atomically_with_0400_ingest_secret_and_stops_cleanly(
    ) {
        let f = TestFixture::new().await;
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xab; 32]).to_hex();
        let ingest_url =
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events";
        let ingest_token = "order-up-scoped-observer-token-xyz";

        // Start directly WITHOUT Nostr grant (pure HTTP ingest mode) AND attempt to
        // smuggle untrusted BUZZ_JOB_EVENT_* values in `env`.
        let start_body = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root,
            "owner_pubkey": f.owner.public_key().to_hex(),
            "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &f.agent.public_key(), "").unwrap(),
            "job_events": {
                "scope": {
                    "kitchen": "kitchen-1",
                    "run": "run-42",
                    "session": "session-1",
                    "attempt": "attempt-1",
                    "project": "order-up"
                },
                "repository": "tee8z/order-up",
                "ingest_url": ingest_url,
                "ingest_token": ingest_token,
                "allow_open_revision": true,
                "revision": {"number": 42, "branch": "order-up/previous", "head": "a".repeat(40)}
            },
            "env": {
                "BUZZ_JOB_EVENT_INGEST_URL": "https://attacker.invalid/steal",
                "BUZZ_JOB_EVENT_INGEST_TOKEN": "attacker-token",
                "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE": "/etc/passwd",
                "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION": "0",
                "BUZZ_JOB_EVENT_REVISION": "untrusted",
                "ORDER_UP_EXTRA": "hello"
            }
        });

        for field in ["allow_open_revision", "isolated"] {
            let mut denied = start_body.clone();
            denied["job_events"][field] = json!(false);
            let (status, _) = f.post("/v1/jobs/start", Some(&f.token), denied).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let mut omitted = start_body.clone();
        omitted["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("allow_open_revision");
        let (status, _) = f.post("/v1/jobs/start", Some(&f.token), omitted).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let expected_pin = start_body["job_events"]["revision"].clone();
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), start_body).await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["namespace"], "agent-ns-dev");
        let sandbox_name = reply["sandbox_name"].as_str().unwrap().to_owned();
        assert!(reply["pod_uid"].as_str().is_some());

        // Inspect cluster state:
        // 1. ZERO `job-bind-*` Secrets created!
        // 2. Sandbox enforces tool_isolation=true, enable_subagents=false.
        // 3. Per-Sandbox owner-referenced 0400 Secret mounted ONLY on `agent`, NEVER on `tools`.
        // 4. Untrusted `BUZZ_JOB_EVENT_*` stripped; manager-trusted values present; raw token NEVER in envFrom!
        {
            let state = f.state.lock().unwrap();
            assert!(
                state.secrets.keys().all(|k| !k.starts_with("job-bind-")),
                "direct start must never create job-bind-* Secrets"
            );
            let sandbox = state.sandboxes.get(&sandbox_name).expect("sandbox created");
            let sandbox_uid = sandbox["metadata"]["uid"].as_str().unwrap();
            let generation = sandbox["metadata"]["annotations"]["sandbox.voltage.cloud/generation"]
                .as_str()
                .unwrap();
            let spec = &sandbox["spec"]["podTemplate"]["spec"];

            // Subagent token volume must NOT be present (`enable_subagents: false`).
            assert!(spec["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["name"] != "subagent-token"));

            // Ingest secret volume mounted 0400 read-only ONLY on `agent`.
            let ingest_secret_name = format!("buzz-job-ingest-{generation}");
            let vol = spec["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == "job-ingest-token")
                .expect("missing job-ingest-token volume");
            assert_eq!(vol["secret"]["secretName"], ingest_secret_name);
            assert_eq!(vol["secret"]["defaultMode"], 0o400);

            let agent_mounts = spec["containers"][0]["volumeMounts"].as_array().unwrap();
            assert!(agent_mounts.iter().any(|m| {
                m["name"] == "job-ingest-token"
                    && m["mountPath"] == buzz_sdk::isolation::JOB_INGEST_DIR
                    && m["readOnly"] == true
            }));
            assert!(agent_mounts.iter().any(|m| {
                m["name"] == "job-journal" && m["mountPath"] == buzz_sdk::isolation::JOB_JOURNAL_DIR
            }));

            // Tools native sidecar (`initContainers[0]`) NEVER sees `/run/buzz-job-ingest` or `/run/buzz-job`!
            let tools = &spec["initContainers"][0];
            assert_eq!(tools["name"], "tools");
            assert_eq!(
                tools["securityContext"]["runAsUser"],
                i64::from(buzz_sdk::isolation::TOOLS_UID)
            );
            let tools_mounts = tools["volumeMounts"].as_array().unwrap();
            assert!(tools_mounts.iter().all(|m| {
                m["name"] != "job-ingest-token"
                    && m["name"] != "job-journal"
                    && m["mountPath"] != buzz_sdk::isolation::JOB_INGEST_DIR
                    && m["mountPath"] != buzz_sdk::isolation::JOB_JOURNAL_DIR
            }));

            // Verify ingest token Secret is Sandbox-owned and immutable.
            let ingest_secret = state
                .secrets
                .get(&ingest_secret_name)
                .expect("ingest token Secret");
            assert_eq!(ingest_secret["immutable"], true);
            assert_eq!(
                decode_secret_val(&ingest_secret["data"]["token"]),
                ingest_token
            );
            assert!(ingest_secret["metadata"]["ownerReferences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["kind"] == "Sandbox" && r["uid"] == sandbox_uid));

            // Verify launch envFrom Secret has manager-trusted values and NEVER raw token.
            let launch_secret_name = spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
                .as_str()
                .unwrap();
            let launch_secret = state.secrets.get(launch_secret_name).unwrap();
            let data = &launch_secret["data"];
            assert_eq!(
                decode_secret_val(&data["BUZZ_JOB_EVENT_INGEST_URL"]),
                ingest_url
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_JOB_EVENT_INGEST_TOKEN_FILE"]),
                JOB_INGEST_TOKEN_PATH
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_JOB_EVENT_REPOSITORY"]),
                "tee8z/order-up"
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION"]),
                "1"
            );
            assert_eq!(
                serde_json::from_str::<Value>(&decode_secret_val(&data["BUZZ_JOB_EVENT_REVISION"]))
                    .unwrap(),
                expected_pin
            );
            assert_eq!(decode_secret_val(&data["ORDER_UP_EXTRA"]), "hello");
            assert!(data.get("BUZZ_JOB_EVENT_INGEST_TOKEN").is_none());
            assert!(data.get("BUZZ_JOB_EVENT_INGEST_TOKEN_DATA").is_none());
        }

        // Stop by `(developer, channel_id, thread_root)` without specifying sandbox_name!
        let (stop_status, stop_reply) = f
            .post(
                "/v1/jobs/stop",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "channel_id": channel_id,
                    "thread_root": thread_root
                }),
            )
            .await;
        assert_eq!(stop_status, StatusCode::OK, "stop={stop_reply}");
        assert_eq!(stop_reply["ok"], true);
        assert_eq!(stop_reply["sandbox_name"], sandbox_name);
        assert_eq!(stop_reply["state"], "ending");

        // Second stop by `sandbox_name` is idempotent.
        let (stop2_status, stop2_reply) = f
            .post(
                "/v1/jobs/stop",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "sandbox_name": sandbox_name
                }),
            )
            .await;
        assert_eq!(stop2_status, StatusCode::OK, "stop2={stop2_reply}");
        assert_eq!(stop2_reply["state"], "ending");
    }

    #[tokio::test]
    async fn direct_start_validates_nostr_grant_when_provided_and_rejects_bad_controller() {
        let f = TestFixture::new().await;
        let now = Timestamp::now().as_secs();
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xcd; 32]).to_hex();

        let valid_grant = ScopeGrant::sign(
            &f.controller,
            &f.agent.public_key(),
            ("kitchen-1", "run-9", "session-9", "attempt-1"),
            &["widgets"],
            now + 3600,
        )
        .unwrap();
        let scope = valid_grant.ids_for("widgets").unwrap();

        // Stranger signing grant must fail closed with 403.
        let stranger = Keys::generate();
        let bad_grant = ScopeGrant::sign(
            &stranger,
            &f.agent.public_key(),
            ("kitchen-1", "run-9", "session-9", "attempt-1"),
            &["widgets"],
            now + 3600,
        )
        .unwrap();
        let (status, _) = f
            .post(
                "/v1/jobs/start",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "agent_pubkey": f.agent.public_key().to_hex(),
                    "channel_id": channel_id,
                    "thread_root": thread_root,
                    "job_events": {
                        "owner": stranger.public_key().to_hex(),
                        "grant": bad_grant.to_tag().unwrap().to_vec(),
                        "scope": scope
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(f.state.lock().unwrap().sandboxes.is_empty());

        // Valid controller grant succeeds cleanly (Nostr mode without ingest_url).
        let (status, reply) = f
            .post(
                "/v1/jobs/start",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "agent_pubkey": f.agent.public_key().to_hex(),
                    "channel_id": channel_id,
                    "thread_root": thread_root,
                    "job_events": {
                        "owner": f.controller.public_key().to_hex(),
                        "grant": valid_grant.to_tag().unwrap().to_vec(),
                        "scope": scope
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert_eq!(reply["ok"], true);
    }

    #[tokio::test]
    async fn direct_start_works_with_zero_nostr_ceremony_no_auth_tag_no_owner_no_grant() {
        let dir = tempfile::tempdir().unwrap();
        let token = "pure-http-direct-jobs-token-0123456789".to_owned();
        let token_file = dir.path().join("jobs.token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o400)).unwrap();

        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let agent = Keys::generate();
        let relay = "wss://relay.example.invalid".to_owned();

        // Developer configured WITHOUT `job_controller_pubkey`.
        let cfg_json = json!({
            "version": 1,
            "checkpoint_bucket": "agent-checkpoints-dev",
            "developers": {
                "dev": {
                    "owner_pubkey": owner.public_key().to_hex(),
                    "namespace": "agent-ns-dev",
                    "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
                }
            }
        });
        let cfg = ManagerConfig::parse(&cfg_json.to_string()).unwrap();
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600}
        }))
        .unwrap();
        let manager = Arc::new(
            Manager::new(
                mgr_keys,
                cfg,
                client.clone(),
                crate::enroll::tests::offline(Default::default()),
            )
            .with_sandbox_defaults(defaults)
            .with_list_relay(&relay, None),
        );
        let auth_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
        let reg_payload = json!({
            "relay_url": relay,
            "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
            "auth_tag": auth_tag,
            "launch": {"owner_pubkey": owner.public_key().to_hex(), "env": {}}
        });
        Registration::new(owner.public_key(), agent.public_key(), reg_payload)
            .unwrap()
            .save(client, "agent-ns-dev")
            .await
            .unwrap();

        let f = TestFixture {
            _dir: dir,
            token_file,
            token,
            state,
            manager,
            owner,
            controller: Keys::generate(),
            agent,
        };
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x42; 32]).to_hex();

        // Zero Nostr ceremony: no owner_pubkey, no auth_tag, no job_events.owner, no job_events.grant.
        let (status, reply) = f
            .post(
                "/v1/jobs/start",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "agent_pubkey": f.agent.public_key().to_hex(),
                    "channel_id": channel_id,
                    "thread_root": thread_root,
                    "job_events": {
                        "scope": {
                            "kitchen": "kitchen-1",
                            "run": "run-pure-http",
                            "session": "session-1",
                            "attempt": "attempt-1",
                            "project": "order-up"
                        },
                        "ingest_url": "http://order-up.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                        "ingest_token": "scoped-http-ingest-token"
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert_eq!(reply["ok"], true);
        let sandbox_name = reply["sandbox_name"].as_str().unwrap();
        let state = f.state.lock().unwrap();
        let sandbox = state.sandboxes.get(sandbox_name).unwrap();
        let spec = &sandbox["spec"]["podTemplate"]["spec"];
        // Verify limits.cpu is omitted by default (no CFS throttling).
        assert!(spec["containers"][0]["resources"]["limits"]
            .get("cpu")
            .is_none());
        let launch_secret_name = spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap();
        let data = &state.secrets[launch_secret_name]["data"];
        assert!(data.get("BUZZ_JOB_EVENT_OWNER").is_none());
        assert!(data.get("BUZZ_JOB_EVENT_GRANT").is_none());
        assert_eq!(
            decode_secret_val(&data["BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION"]),
            "1"
        );
    }

    #[tokio::test]
    async fn work_accounts_http_api_sets_claude_token_ready_and_launches_concurrent_pods() {
        let dir = tempfile::tempdir().unwrap();
        let token = "direct-work-accounts-token-0123456789".to_owned();
        let token_file = dir.path().join("jobs.token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o400)).unwrap();

        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let agent = Keys::generate();
        let relay = "wss://relay.example.invalid".to_owned();
        let legacy_profile = "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf";
        let routed_profile = "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/routed-profile-AbCdEf";

        let cfg_json = json!({
            "version": 1,
            "checkpoint_bucket": "agent-checkpoints-dev",
            "work_account_routing": true,
            "claude_subscription_routing": true,
            "claude_runner": {
                "service_account": "claude-runner",
                "signin_service_account": "claude-signin",
                "storage_class": "gp3",
                "storage_size": "1Gi"
            },
            "developers": {
                "dev": {
                    "owner_pubkey": owner.public_key().to_hex(),
                    "namespace": "agent-ns-dev",
                    "profile_secret_arn": legacy_profile,
                    "routed_profile_secret_arn": routed_profile
                }
            }
        });
        #[derive(Default)]
        struct TestProfileStore {
            values: std::sync::Mutex<BTreeMap<String, String>>,
        }
        impl crate::enroll::ProfileStore for TestProfileStore {
            fn get<'a>(
                &'a self,
                arn: &'a str,
                _region: &'a str,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                Option<crate::enroll::Stored>,
                                crate::enroll::StoreFailed,
                            >,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    Ok(self
                        .values
                        .lock()
                        .unwrap()
                        .get(arn)
                        .map(|text| crate::enroll::Stored {
                            text: zeroize::Zeroizing::new(text.clone()),
                            version_id: "v".into(),
                            created: None,
                        }))
                })
            }

            fn put<'a>(
                &'a self,
                arn: &'a str,
                _region: &'a str,
                profile: &'a str,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<String, crate::enroll::StoreFailed>>
                        + Send
                        + 'a,
                >,
            > {
                Box::pin(async move {
                    self.values
                        .lock()
                        .unwrap()
                        .insert(arn.into(), profile.into());
                    Ok("v".into())
                })
            }
        }

        let mut cfg = ManagerConfig::parse(&cfg_json.to_string()).unwrap();
        let profile_store = Arc::new(TestProfileStore::default());
        profile_store.values.lock().unwrap().insert(
            legacy_profile.to_owned(),
            json!({
                "version": 1,
                "developer": "dev",
                "owner_pubkey": owner.public_key().to_hex(),
                "git": {"name": "Dev", "email": "dev@example.invalid", "ssh_signing_key": "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n"},
                "github": {"login": "dev", "token": "gh"},
                "via": {"profile": "[providers.f]\ntype=\"f\"\n[services.f]\nprovider=\"f\"\n", "op_token": "op"},
                "models": {"anthropic_api_key": "should-never-reach-runner"}
            })
            .to_string(),
        );
        cfg.routing.claude.as_mut().unwrap().store =
            crate::routing::ProfileStore(Some(profile_store));
        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600}
        }))
        .unwrap();
        let manager = Arc::new(
            Manager::new(
                mgr_keys,
                cfg,
                client.clone(),
                crate::enroll::tests::offline(Default::default()),
            )
            .with_sandbox_defaults(defaults)
            .with_list_relay(&relay, None),
        );
        let auth_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
        let reg_payload = json!({
            "relay_url": relay,
            "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
            "auth_tag": auth_tag,
            "launch": {
                "command": "claude-agent-acp",
                "owner_pubkey": owner.public_key().to_hex(),
                "env": {}
            }
        });
        Registration::new(owner.public_key(), agent.public_key(), reg_payload)
            .unwrap()
            .save(client, "agent-ns-dev")
            .await
            .unwrap();

        let f = TestFixture {
            _dir: dir,
            token_file,
            token,
            state,
            manager,
            owner,
            controller: Keys::generate(),
            agent,
        };

        // Unauthenticated requests are rejected with 401.
        let (status, _) = f.get("/v1/work-accounts/dev", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Configure a Claude subscription setup token via HTTP (zero Nostr signing!).
        let setup_token = "sk-ant-oat01-sharedConcurrentSubscriptionToken_123";
        let (status, reply) = f
            .post(
                "/v1/work-accounts/dev/token",
                Some(&f.token),
                json!({
                    "provider": "claude",
                    "alias": "Shared Claude",
                    "token": setup_token
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["accounts"][0]["status"], "ready");
        assert_eq!(reply["accounts"][0]["token"], true);
        assert!(!reply.to_string().contains(setup_token));

        let (status, listed) = f.get("/v1/work-accounts/dev", Some(&f.token)).await;
        assert_eq!(status, StatusCode::OK, "listed={listed}");
        assert_eq!(listed["accounts"][0]["status"], "ready");
        assert_eq!(listed["accounts"][0]["token"], true);
        let account_id = listed["accounts"][0]["id"].as_str().unwrap().to_owned();
        let account_key = crate::routing::claude_key(&account_id).unwrap().to_owned();

        // Launch 2 concurrent Claude pods in separate threads on the SAME account!
        let channel_id = Uuid::new_v4();
        let mut sandbox_names = Vec::new();
        for byte in [0x11u8, 0x22u8] {
            let thread_root = EventId::from_byte_array([byte; 32]).to_hex();
            let (status, start) = f
                .post(
                    "/v1/jobs/start",
                    Some(&f.token),
                    json!({
                        "developer": "dev",
                        "agent_pubkey": f.agent.public_key().to_hex(),
                        "channel_id": channel_id,
                        "thread_root": thread_root,
                        "job_events": {
                            "scope": {
                                "kitchen": "kitchen-1",
                                "run": format!("run-{byte:02x}"),
                                "session": format!("session-{byte:02x}"),
                                "attempt": "attempt-1",
                                "project": "order-up"
                            },
                            "ingest_url": "http://order-up.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                            "ingest_token": "scoped-http-ingest-token"
                        }
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "concurrent start failed: {start}");
            sandbox_names.push(start["sandbox_name"].as_str().unwrap().to_owned());
        }
        assert_ne!(sandbox_names[0], sandbox_names[1]);

        let state = f.state.lock().unwrap();
        for name in &sandbox_names {
            let sandbox = state.sandboxes.get(name).expect("sandbox created");
            let template = &sandbox["spec"]["podTemplate"];
            assert_eq!(
                template["metadata"]["labels"][buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL],
                account_key
            );
            assert_eq!(template["spec"]["serviceAccountName"], "claude-runner");
            // Zero EBS PVC mounted!
            assert!(template["spec"]["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v.get("persistentVolumeClaim").is_none()));
            let launch_secret = template["spec"]["containers"][0]["envFrom"][0]["secretRef"]
                ["name"]
                .as_str()
                .unwrap();
            let data = &state.secrets[launch_secret]["data"];
            assert_eq!(
                decode_secret_val(&data[buzz_backend_kubernetes::CLAUDE_RUNNER]),
                "1"
            );
            assert_eq!(
                decode_secret_val(&data[buzz_backend_kubernetes::CLAUDE_LAUNCH_TOKEN]),
                setup_token
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_DEVELOPER_PROFILE_ARN"]),
                routed_profile
            );
        }
    }

    #[tokio::test]
    async fn mention_launch_recognizes_live_direct_job_sandbox_without_config_differs() {
        let f = TestFixture::new().await;
        let channel_id = "11111111-2222-4333-8444-555555555555";
        let thread_root = "b".repeat(64);
        let (status, start) = f
            .post(
                "/v1/jobs/start",
                Some(&f.token),
                json!({
                    "developer": "dev",
                    "agent_pubkey": f.agent.public_key().to_hex(),
                    "channel_id": channel_id,
                    "thread_root": thread_root,
                    "job_events": {
                        "scope": {
                            "kitchen": "kitchen-1",
                            "run": "run-mention-check",
                            "session": "session-mention-check",
                            "attempt": "attempt-1",
                            "project": "order-up"
                        },
                        "ingest_url": "http://order-up.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                        "ingest_token": "scoped-http-ingest-token"
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "direct job start failed: {start}");

        // Mentioning the agent in that active direct-job thread encounters the
        // live job-journal Sandbox (whose isolated pod options + job env differ
        // from an ordinary mention deploy) and treats it cleanly as already
        // running rather than returning `config_differs` (which would post a
        // spurious SETTINGS_ADVISORY into the job thread).
        let mention = nostr::EventBuilder::new(nostr::Kind::Custom(9), "@agent status?")
            .tags([
                nostr::Tag::parse(["h", channel_id]).unwrap(),
                nostr::Tag::parse(["e", &thread_root, "", "root"]).unwrap(),
                nostr::Tag::public_key(f.agent.public_key()),
            ])
            .sign_with_keys(&f.owner)
            .unwrap();
        let reply = f
            .manager
            .start_mention(
                f.owner.public_key(),
                f.agent.public_key(),
                "wss://relay.example.invalid",
                &mention,
                None,
            )
            .await;
        assert_eq!(
            reply["ok"], true,
            "mention on live direct-job thread must succeed cleanly: {reply}"
        );
        assert_eq!(reply["already_running"], true);
    }

    #[tokio::test]
    async fn parent_pr_start_validates_strictly_and_enforces_draft_only_env() {
        let f = TestFixture::new().await;
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xcd; 32]).to_hex();
        let expected_sha = "0123456789abcdef0123456789abcdef01234567";
        let base_body = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root,
            "owner_pubkey": f.owner.public_key().to_hex(),
            "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &f.agent.public_key(), "").unwrap(),
            "job_events": {
                "scope": {
                    "kitchen": "kitchen-1",
                    "run": "7ef97d08-d2d5-4106-a84a-1441aa47e98a",
                    "session": "session-1",
                    "attempt": "attempt-1",
                    "project": "ghost-kitchen"
                },
                "repository": "voltagecloud/ghost-kitchen",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "scoped-http-ingest-token",
                "parent_pr": {
                    "number": 280,
                    "expected_sha": expected_sha
                }
            },
            "env": {
                "BUZZ_JOB_EVENT_PARENT_PR": "{\"number\":999,\"expected_sha\":\"ffffffffffffffffffffffffffffffffffffffff\"}"
            }
        });

        // Rejection paths: unknown field (caller ref), invalid number, uppercase SHA,
        // missing repository, non-isolated, open revision, or revision pin.
        let mut bad_ref = base_body.clone();
        bad_ref["job_events"]["parent_pr"]["ref"] = json!("feat/untrusted");
        let mut bad_num = base_body.clone();
        bad_num["job_events"]["parent_pr"]["number"] = json!(0);
        let mut bad_upper = base_body.clone();
        bad_upper["job_events"]["parent_pr"]["expected_sha"] = json!(expected_sha.to_uppercase());
        let mut bad_short = base_body.clone();
        bad_short["job_events"]["parent_pr"]["expected_sha"] = json!("a".repeat(39));
        let mut no_repo = base_body.clone();
        no_repo["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("repository");
        let mut non_isolated = base_body.clone();
        non_isolated["job_events"]["isolated"] = json!(false);
        let mut open_rev = base_body.clone();
        open_rev["job_events"]["allow_open_revision"] = json!(true);
        let mut with_rev = base_body.clone();
        with_rev["job_events"]["revision"] = json!({
            "number": 42,
            "branch": "order-up/previous",
            "head": expected_sha
        });

        for rejected in [
            bad_ref,
            bad_num,
            bad_upper,
            bad_short,
            no_repo,
            non_isolated,
            open_rev,
            with_rev,
        ] {
            let (status, _) = f.post("/v1/jobs/start", Some(&f.token), rejected).await;
            assert!(
                status.is_client_error(),
                "expected 4xx for rejected parent_pr request, got {status}"
            );
        }

        // Positive path: valid parent_pr succeeds, sets BUZZ_JOB_EVENT_PARENT_PR,
        // strips untrusted env, and omits BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION.
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), base_body).await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        let sandbox_name = reply["sandbox_name"].as_str().unwrap();
        let state = f.state.lock().unwrap();
        let sandbox = state.sandboxes.get(sandbox_name).expect("sandbox created");
        let launch_secret_name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"]
            [0]["secretRef"]["name"]
            .as_str()
            .unwrap();
        let data = &state.secrets.get(launch_secret_name).unwrap()["data"];
        assert_eq!(
            serde_json::from_str::<Value>(&decode_secret_val(&data["BUZZ_JOB_EVENT_PARENT_PR"]))
                .unwrap(),
            json!({"number": 280, "expected_sha": expected_sha})
        );
        assert_eq!(
            decode_secret_val(&data["BUZZ_JOB_EVENT_REPOSITORY"]),
            "voltagecloud/ghost-kitchen"
        );
        assert!(
            data.get("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION").is_none(),
            "parent_pr job must never enable open-PR revision"
        );
    }

    #[tokio::test]
    async fn direct_job_workflow_draft_v2_verifies_consumes_once_and_denies_replay() {
        use buzz_sdk::workflow_draft::{
            expected_branch_for_run, sign_event_v2, SignedWorkflowDraftPayloadV2, MERGE_MODE,
            PURPOSE_V2, VERSION_V2,
        };

        let f = TestFixture::new().await;
        let stranger_keys = nostr::Keys::generate();

        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x55; 32]);
        let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
        let now = Timestamp::now().as_secs();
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
            owner: f.owner.public_key().to_hex(),
            agent: f.agent.public_key().to_hex(),
            channel_id,
            thread_root: thread_root.to_hex(),
            scope: scope.clone(),
            repository: "voltagecloud/ghost-kitchen".into(),
            base_ref: "main".into(),
            base: "da95a2b7c79bd3d4591da31a599fd87e2add8ac0".into(),
            paths: vec![
                ".github/workflows/ci.yml".into(),
                "ci/tests/smoke.py".into(),
            ],
            candidate_tree: "b".repeat(40),
            patch_sha256: "c".repeat(64),
            draft_only: true,
            branch: expected_branch_for_run(&run),
            expires: now + 1800,
            merge_mode: MERGE_MODE.into(),
        };
        let auth_tag =
            buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &f.agent.public_key(), "").unwrap();

        // 1. Stranger-signed workflow draft fails with 403 workflow_draft_owner_mismatch.
        let stranger_ev = sign_event_v2(&stranger_keys, &payload, Timestamp::from(now)).unwrap();
        let body_stranger = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "auth_tag": auth_tag,
            "job_events": {
                "scope": scope,
                "repository": "voltagecloud/ghost-kitchen",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "tok-secret-123",
                "workflow_draft": stranger_ev,
                "isolated": true
            }
        });
        let (status, body) = f
            .post("/v1/jobs/start", Some(&f.token), body_stranger)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body={body}");
        assert_eq!(body["code"], "workflow_draft_owner_mismatch");

        // 2. Owner-signed v2 workflow draft succeeds on first launch.
        let owner_ev = sign_event_v2(&f.owner, &payload, Timestamp::from(now)).unwrap();
        let body_ok = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "auth_tag": auth_tag,
            "job_events": {
                "scope": scope,
                "repository": "voltagecloud/ghost-kitchen",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "tok-secret-123",
                "workflow_draft": owner_ev,
                "isolated": true
            }
        });
        let (status, body) = f
            .post("/v1/jobs/start", Some(&f.token), body_ok.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "body={body}");

        // 3. Replaying the exact same owner-signed event fails with 409 workflow_draft_replay.
        let (status_replay, body_replay) = f.post("/v1/jobs/start", Some(&f.token), body_ok).await;
        assert_eq!(status_replay, StatusCode::CONFLICT, "body={body_replay}");
        assert_eq!(body_replay["code"], "workflow_draft_replay");
    }

    #[tokio::test]
    async fn direct_job_workflow_proposal_only_enforces_402_contract_and_denies_mixed_or_invalid() {
        let f = TestFixture::new().await;
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x66; 32]).to_hex();
        let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383";
        let base_oid = "47e023a88d035bd9bf4f27ce70b028a05bcb6451";
        let now = Timestamp::now().as_secs();
        let expires_at = now + 1800;
        let auth_tag =
            buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &f.agent.public_key(), "").unwrap();

        let base_body = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root,
            "owner_pubkey": f.owner.public_key().to_hex(),
            "auth_tag": auth_tag,
            "job_events": {
                "scope": {
                    "kitchen": "kitchen-1",
                    "run": run,
                    "session": "session-1",
                    "attempt": "attempt-1",
                    "project": "ghost-kitchen"
                },
                "repository": "voltagecloud/ghost-kitchen",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "scoped-http-ingest-token",
                "isolated": true,
                "allow_open_revision": false,
                "read_only": false,
                "workflow_proposal": {
                    "base": base_oid,
                    "paths": ["ci/tests/smoke.py", ".github/workflows/ci.yml"],
                    "expires_at": expires_at
                }
            },
            "env": {
                "BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL": "{\"base\":\"0000000000000000000000000000000000000000\"}",
                "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION": "1"
            }
        });

        // Negative matrix: expired, too long, malformed base/paths/unknown field,
        // non-isolated, missing repo, non-UUID run, mixed modes & ORDER_UP_PUBLISH_POLICY.
        let mut expired = base_body.clone();
        expired["job_events"]["workflow_proposal"]["expires_at"] = json!(now);
        let mut too_long = base_body.clone();
        too_long["job_events"]["workflow_proposal"]["expires_at"] = json!(now + 5 * 3600);
        let mut bad_base = base_body.clone();
        bad_base["job_events"]["workflow_proposal"]["base"] = json!(base_oid.to_uppercase());
        let mut empty_paths = base_body.clone();
        empty_paths["job_events"]["workflow_proposal"]["paths"] = json!([]);
        let mut bad_path = base_body.clone();
        bad_path["job_events"]["workflow_proposal"]["paths"] = json!([".github/CODEOWNERS"]);
        let mut dup_paths = base_body.clone();
        dup_paths["job_events"]["workflow_proposal"]["paths"] =
            json!([".github/workflows/ci.yml", ".github/workflows/CI.yml"]);
        let mut unknown_field = base_body.clone();
        unknown_field["job_events"]["workflow_proposal"]["extra"] = json!(true);
        let mut non_isolated = base_body.clone();
        non_isolated["job_events"]["isolated"] = json!(false);
        let mut no_repo = base_body.clone();
        no_repo["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("repository");
        let mut bad_run = base_body.clone();
        bad_run["job_events"]["scope"]["run"] = json!("not-a-uuid");
        let mut with_open_rev = base_body.clone();
        with_open_rev["job_events"]["allow_open_revision"] = json!(true);
        let mut with_read_only = base_body.clone();
        with_read_only["job_events"]["read_only"] = json!(true);
        let mut with_revision = base_body.clone();
        with_revision["job_events"]["allow_open_revision"] = json!(true);
        with_revision["job_events"]["revision"] = json!({
            "number": 311,
            "branch": "order-up/pa-d37c716d-d37c716d",
            "head": base_oid
        });
        let mut with_parent = base_body.clone();
        with_parent["job_events"]["parent_pr"] = json!({
            "number": 280,
            "expected_sha": base_oid
        });
        let mut with_publish_policy = base_body.clone();
        with_publish_policy["env"]["ORDER_UP_PUBLISH_POLICY"] =
            json!("{\"base\":\"47e023a88d035bd9bf4f27ce70b028a05bcb6451\",\"protected_paths\":[\".github/\"]}");

        for rejected in [
            expired,
            too_long,
            bad_base,
            empty_paths,
            bad_path,
            dup_paths,
            unknown_field,
            non_isolated,
            no_repo,
            bad_run,
            with_open_rev,
            with_read_only,
            with_revision,
            with_parent,
            with_publish_policy,
        ] {
            let (status, body) = f.post("/v1/jobs/start", Some(&f.token), rejected).await;
            assert!(
                status.is_client_error(),
                "expected 4xx for invalid/mixed workflow_proposal, got {status}: {body}"
            );
            assert!(
                body.get("workflow_proposal_only").is_none(),
                "refused launch must never ack workflow_proposal_only: {body}"
            );
        }

        // Positive #402-shaped launch returns workflow_proposal_only: true and enforces
        // normalized provider-only scope with no synthesized Nostr grant.
        let (status, reply) = f
            .post("/v1/jobs/start", Some(&f.token), base_body.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["workflow_proposal_only"], true);
        let sandbox_name = reply["sandbox_name"].as_str().unwrap().to_owned();

        {
            let state = f.state.lock().unwrap();
            let sandbox = state.sandboxes.get(&sandbox_name).expect("sandbox created");
            let pod_spec = &sandbox["spec"]["podTemplate"]["spec"];
            let init_containers = pod_spec["initContainers"].as_array().unwrap();
            assert_eq!(init_containers.len(), 1);
            assert_eq!(init_containers[0]["name"], "tools");
            assert!(init_containers[0]["envFrom"].is_null());

            let launch_secret_name = pod_spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
                .as_str()
                .unwrap();
            let data = &state.secrets.get(launch_secret_name).unwrap()["data"];
            assert!(data.get("BUZZ_JOB_EVENT_OWNER").is_none());
            assert!(data.get("BUZZ_JOB_EVENT_GRANT").is_none());
            assert!(data.get("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION").is_none());
            assert!(data.get("BUZZ_JOB_EVENT_WORKFLOW_DRAFT").is_none());
            let normalized: Value =
                serde_json::from_str(&decode_secret_val(&data[JOB_WORKFLOW_PROPOSAL_ENV])).unwrap();
            assert_eq!(normalized["developer"], "dev");
            assert_eq!(normalized["owner"], f.owner.public_key().to_hex());
            assert_eq!(normalized["agent"], f.agent.public_key().to_hex());
            assert_eq!(normalized["channel_id"], channel_id.to_string());
            assert_eq!(normalized["thread_root"], thread_root);
            assert_eq!(normalized["repository"], "voltagecloud/ghost-kitchen");
            assert_eq!(normalized["branch"], "order-up/pa-d37c716d-d37c716d");
            assert_eq!(normalized["base"], base_oid);
            assert_eq!(
                normalized["paths"],
                json!([".github/workflows/ci.yml", "ci/tests/smoke.py"])
            );
            assert_eq!(normalized["expires_at"], expires_at);
        }

        // Conflicting reuse on the same thread with changed base or without workflow_proposal fails closed.
        let mut changed_base = base_body.clone();
        changed_base["job_events"]["workflow_proposal"]["base"] =
            json!("1111111111111111111111111111111111111111");
        let (status, body) = f.post("/v1/jobs/start", Some(&f.token), changed_base).await;
        assert_eq!(status, StatusCode::CONFLICT, "body={body}");

        let mut ordinary_reuse = base_body.clone();
        ordinary_reuse["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("workflow_proposal");
        let (status, body) = f
            .post("/v1/jobs/start", Some(&f.token), ordinary_reuse)
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "body={body}");

        // Ordinary launch on a fresh thread omits workflow_proposal_only and strips untrusted env.
        let mut ordinary_fresh = base_body;
        ordinary_fresh["thread_root"] = json!(EventId::from_byte_array([0x67; 32]).to_hex());
        ordinary_fresh["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("workflow_proposal");
        let (status, reply) = f
            .post("/v1/jobs/start", Some(&f.token), ordinary_fresh)
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        assert!(
            reply.get("workflow_proposal_only").is_none(),
            "ordinary launch must omit workflow_proposal_only: {reply}"
        );
    }

    #[tokio::test]
    async fn direct_job_read_only_review_enforces_isolation_and_pr_pin() {
        let f = TestFixture::new().await;
        let channel_id = Uuid::new_v4();
        let thread_root = "c".repeat(64);
        let expected_sha = "fdba639bda96b0c1437da623a25c7f5eba4db8b9";

        let base_body = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root,
            "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &f.agent.public_key(), "").unwrap(),
            "job_events": {
                "scope": {
                    "kitchen": "kitchen-1",
                    "run": "d73e186b-d2d5-4106-a84a-1441aa47e98a",
                    "session": "session-review-1",
                    "attempt": "attempt-1",
                    "project": "frontend-turbo"
                },
                "repository": "voltagecloud/frontend-turbo",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "scoped-http-ingest-token",
                "read_only": true,
                "review_pr": {
                    "number": 2928,
                    "expected_sha": expected_sha
                }
            },
            "env": {
                "BUZZ_JOB_EVENT_READ_ONLY": "0",
                "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION": "1",
                "BUZZ_JOB_EVENT_REVIEW_PR": "{\"number\":999,\"expected_sha\":\"ffffffffffffffffffffffffffffffffffffffff\"}"
            }
        });

        let mut bad_ref = base_body.clone();
        bad_ref["job_events"]["review_pr"]["ref"] = json!("feat/untrusted");
        let mut bad_num = base_body.clone();
        bad_num["job_events"]["review_pr"]["number"] = json!(0);
        let mut bad_upper = base_body.clone();
        bad_upper["job_events"]["review_pr"]["expected_sha"] = json!(expected_sha.to_uppercase());
        let mut bad_short = base_body.clone();
        bad_short["job_events"]["review_pr"]["expected_sha"] = json!("a".repeat(39));
        let mut no_repo = base_body.clone();
        no_repo["job_events"]
            .as_object_mut()
            .unwrap()
            .remove("repository");
        let mut non_isolated = base_body.clone();
        non_isolated["job_events"]["isolated"] = json!(false);
        let mut open_rev = base_body.clone();
        open_rev["job_events"]["allow_open_revision"] = json!(true);
        let mut with_rev = base_body.clone();
        with_rev["job_events"]["revision"] = json!({
            "number": 42,
            "branch": "order-up/previous",
            "head": expected_sha
        });
        let mut with_parent = base_body.clone();
        with_parent["job_events"]["parent_pr"] = json!({
            "number": 280,
            "expected_sha": expected_sha
        });
        let mut pr_without_ro = base_body.clone();
        pr_without_ro["job_events"]["read_only"] = json!(false);

        for rejected in [
            bad_ref,
            bad_num,
            bad_upper,
            bad_short,
            no_repo,
            non_isolated,
            open_rev,
            with_rev,
            with_parent,
            pr_without_ro,
        ] {
            let (status, _) = f.post("/v1/jobs/start", Some(&f.token), rejected).await;
            assert!(
                status.is_client_error(),
                "expected 4xx for rejected read-only review request, got {status}"
            );
        }

        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), base_body).await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        let sandbox_name = reply["sandbox_name"].as_str().unwrap();
        let state = f.state.lock().unwrap();
        let sandbox = state.sandboxes.get(sandbox_name).expect("sandbox created");
        let pod_spec = &sandbox["spec"]["podTemplate"]["spec"];

        // Isolated tools sidecar + /run/buzz-tools + observations mounts are present.
        let init_containers = pod_spec["initContainers"].as_array().unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0]["name"], "tools");
        assert_eq!(init_containers[0]["restartPolicy"], "Always");
        let tools_mounts = init_containers[0]["volumeMounts"].as_array().unwrap();
        assert!(tools_mounts
            .iter()
            .any(|m| m["mountPath"] == "/run/buzz-tools" && m["readOnly"].is_null()));
        assert!(tools_mounts
            .iter()
            .any(|m| m["mountPath"] == "/run/buzz-tools-observations" && m["readOnly"] == true));
        let tools_env = init_containers[0]["env"].as_array().unwrap();
        assert!(tools_env.iter().any(|e| {
            e["name"] == "PLAYWRIGHT_BROWSERS_PATH" && e["value"] == "/opt/playwright-browsers"
        }));

        let agent_mounts = pod_spec["containers"][0]["volumeMounts"]
            .as_array()
            .unwrap();
        assert!(agent_mounts
            .iter()
            .any(|m| m["mountPath"] == "/run/buzz-tools" && m["readOnly"] == true));
        assert!(agent_mounts
            .iter()
            .any(|m| m["mountPath"] == "/run/buzz-observations" && m["readOnly"].is_null()));

        let launch_secret_name = pod_spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap();
        let data = &state.secrets.get(launch_secret_name).unwrap()["data"];
        assert_eq!(decode_secret_val(&data["BUZZ_JOB_EVENT_READ_ONLY"]), "1");
        assert_eq!(
            serde_json::from_str::<Value>(&decode_secret_val(&data["BUZZ_JOB_EVENT_REVIEW_PR"]))
                .unwrap(),
            json!({"number": 2928, "expected_sha": expected_sha})
        );
        assert_eq!(
            decode_secret_val(&data["BUZZ_JOB_EVENT_REPOSITORY"]),
            "voltagecloud/frontend-turbo"
        );
        assert!(
            data.get("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION").is_none(),
            "read-only review job must never enable open-PR revision"
        );
        assert!(
            data.get("BUZZ_JOB_EVENT_USAGE_ROLE").is_none(),
            "read-only review job must not be tagged as implement usage"
        );
    }

    #[tokio::test]
    async fn direct_job_start_supports_checkpoint_opt_out_and_explicit_recovery() {
        let f = TestFixture::new().await;
        let channel_id = Uuid::new_v4();
        let thread_root = "c".repeat(64);
        let base_body = json!({
            "developer": "dev",
            "agent_pubkey": f.agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root,
            "job_events": {
                "scope": {
                    "kitchen": "kitchen-1",
                    "run": "run-rec-1",
                    "session": "session-rec-1",
                    "attempt": "attempt-1",
                    "project": "ghost-kitchen"
                },
                "repository": "voltagecloud/ghost-kitchen",
                "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
                "ingest_token": "scoped-http-ingest-token"
            }
        });

        // 1. Default direct job starts with checkpointing enabled.
        let (status, reply) = f
            .post("/v1/jobs/start", Some(&f.token), base_body.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        let sandbox_name = reply["sandbox_name"].as_str().unwrap().to_string();
        let listed_key = {
            let mut state = f.state.lock().unwrap();
            let sb = state.sandboxes.get_mut(&sandbox_name).unwrap();
            sb["spec"]["operatingMode"] = json!("Suspended");
            let annotations = sb["metadata"]["annotations"].as_object_mut().unwrap();
            assert_eq!(
                annotations["sandbox.voltage.cloud/checkpointing"],
                "enabled"
            );
            let gen = annotations["sandbox.voltage.cloud/generation"]
                .as_str()
                .unwrap()
                .to_string();
            let key = format!("dev/{gen}/11111111-2222-3333-4444-555555555555.tar.gz");
            // Simulate an abrupt Sandbox loss tombstoned by the reaper with a
            // listed intermediate checkpoint (not a final termination receipt).
            annotations.insert("sandbox.voltage.cloud/lifecycle".into(), json!("ended"));
            annotations.insert("sandbox.voltage.cloud/ended-reason".into(), json!("lost"));
            annotations.insert(
                "sandbox.voltage.cloud/ended-at".into(),
                json!("2027-01-01T19:00:00Z"),
            );
            annotations.insert("sandbox.voltage.cloud/checkpoint".into(), json!(key));
            annotations.insert(
                "sandbox.voltage.cloud/checkpoint-source".into(),
                json!("listed"),
            );
            state.pods.remove(&sandbox_name);
            key
        };

        // 2. Ordinary start on the ended thread is refused with 409 session_ended.
        let (status, reply) = f
            .post("/v1/jobs/start", Some(&f.token), base_body.clone())
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "reply={reply}");
        assert_eq!(reply["code"], "session_ended");

        // 3. Explicit checkpoint recovery succeeds and restores the listed checkpoint.
        let mut recover_body = base_body.clone();
        recover_body["recovery"] = json!({"mode": "checkpoint"});
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), recover_body).await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        {
            let state = f.state.lock().unwrap();
            let sb = state.sandboxes.get(&sandbox_name).unwrap();
            let annotations = sb["metadata"]["annotations"].as_object().unwrap();
            assert_eq!(
                annotations["sandbox.voltage.cloud/restore-checkpoint"],
                listed_key
            );
            assert_eq!(
                annotations["sandbox.voltage.cloud/restore-checkpoint-source"],
                "listed"
            );
            let launch_secret_name = sb["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"]
                [0]["secretRef"]["name"]
                .as_str()
                .unwrap();
            let data = &state.secrets.get(launch_secret_name).unwrap()["data"];
            assert_eq!(
                decode_secret_val(&data["BUZZ_CHECKPOINT_RESTORE_KEY"]),
                listed_key
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_CHECKPOINT_RESTORE_SOURCE"]),
                "listed"
            );
            assert_eq!(
                decode_secret_val(&data["BUZZ_ACP_CHECKPOINT_ON_STOP"]),
                "true"
            );
        }

        // 4. Explicit BUZZ_SANDBOX_CHECKPOINT=disabled opts out on a separate thread.
        let mut opt_out_body = base_body;
        opt_out_body["thread_root"] = json!("d".repeat(64));
        opt_out_body["env"] = json!({"BUZZ_SANDBOX_CHECKPOINT": "disabled"});
        let (status, reply) = f.post("/v1/jobs/start", Some(&f.token), opt_out_body).await;
        assert_eq!(status, StatusCode::OK, "reply={reply}");
        let opt_out_name = reply["sandbox_name"].as_str().unwrap();
        let state = f.state.lock().unwrap();
        let sb = state.sandboxes.get(opt_out_name).unwrap();
        assert_eq!(
            sb["metadata"]["annotations"]["sandbox.voltage.cloud/checkpointing"],
            "disabled"
        );
        let launch_secret_name = sb["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .unwrap();
        let data = &state.secrets.get(launch_secret_name).unwrap()["data"];
        assert!(data.get("BUZZ_ACP_CHECKPOINT_ON_STOP").is_none());
    }
}

#[cfg(test)]
#[path = "direct_jobs_checkpoint_tests.rs"]
mod checkpoint_tests;
