//! ACP client module — manages communication with an AI agent subprocess over stdio
//! using JSON-RPC 2.0 (newline-delimited / NDJSON).
//!
//! # Lifecycle
//! 1. [`AcpClient::spawn`] — launch agent binary as subprocess
//! 2. [`AcpClient::initialize`] — protocol version negotiation
//! 3. [`AcpClient::session_new`] — create session with MCP server config
//! 4. [`AcpClient::session_prompt_with_idle_timeout`] — send prompt with idle/hard deadline, return stop reason
//! 5. [`AcpClient::session_cancel`] / [`AcpClient::cancel_with_cleanup`] — cancel in-flight turn

mod launch;

use futures_util::StreamExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};

use crate::observer::{ObserverContext, ObserverHandle};
use crate::usage::{
    PromptResponseUsage, StandardAdapterKind, StandardUsageTracker, TurnUsage, UsageTracker,
};

#[path = "acp_frame_writer.rs"]
mod frame_writer;

/// Maximum allowed size of a single NDJSON line from the agent's stdout.
/// Lines exceeding this limit are rejected to prevent OOM from rogue agents.
const MAX_LINE_SIZE: usize = 10_000_000; // 10 MB
/// How much of a prompt's agent message text [`AcpClient::turn_text`] keeps,
/// the same bound as the agents panel's `Needs you:` check.
const TURN_TEXT_CHARS: usize = 512;

/// Package and binary name used by Buzz's Pi ACP fork.
pub(crate) const BUZZ_PI_ACP_NAME: &str = "buzz-pi-acp";

/// An MCP server configuration passed to `session/new`.
///
/// Corresponds to the `McpServerStdio` variant in the ACP schema.
/// All four fields are **required** by the schema (`args` and `env` may be empty arrays).
#[derive(Debug, Clone, serde::Serialize)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<EnvVar>,
}

/// A single environment variable for an MCP server.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

/// Stop reason returned by `session/prompt` when the agent finishes a turn.
///
/// Maps to the `stopReason` field in the `SessionPromptResponse`.
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// Agent completed the turn normally (`"end_turn"`).
    EndTurn,
    /// Turn was cancelled via `session/cancel` (`"cancelled"`).
    Cancelled,
    /// Agent hit its token limit (`"max_tokens"`).
    MaxTokens,
    /// Agent hit its per-turn request limit (`"max_turn_requests"`).
    MaxTurnRequests,
    /// Agent refused the prompt (`"refusal"`).
    /// Note: refused turns are dropped from history by the agent.
    Refusal,
}

impl StopReason {
    /// Parse a `stopReason` string from the ACP wire format.
    ///
    /// Matching is case-insensitive so agents that send `"END_TURN"` or
    /// `"Cancelled"` are handled correctly without a protocol error.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "end_turn" => Some(Self::EndTurn),
            "cancelled" => Some(Self::Cancelled),
            "max_tokens" => Some(Self::MaxTokens),
            "max_turn_requests" => Some(Self::MaxTurnRequests),
            "refusal" => Some(Self::Refusal),
            _ => None,
        }
    }
}

mod error;
pub use error::AcpError;

/// Build an [`AcpError::AgentError`] from a JSON-RPC error object,
/// preserving the numeric code and the optional `data` member, where
/// adapters put structured failure detail. When the `message` field is
/// missing or non-string, fall back to the full JSON object as the message.
fn agent_error_from_json(error: &serde_json::Value) -> AcpError {
    let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000);
    let message = match error.get("message").and_then(|m| m.as_str()) {
        Some(m) => m.to_string(),
        None => error.to_string(),
    };
    let data = error.get("data").filter(|data| !data.is_null()).cloned();
    if let Some(rejection) = model_rejection(&message).or_else(|| {
        data.as_ref()
            .and_then(|d| d.get("message"))
            .and_then(|m| m.as_str())
            .and_then(model_rejection)
    }) {
        return rejection;
    }
    AcpError::AgentError {
        code,
        message,
        data,
    }
}

fn build_initialize_params() -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": 2,
        "clientCapabilities": build_client_capabilities(),
        "clientInfo": {
            "name": "buzz-acp",
            "version": env!("CARGO_PKG_VERSION")
        },
    })
}

/// ACP client that owns an agent subprocess and communicates over its stdio.
///
/// One `AcpClient` per agent process. Multiple sessions can be created on the
/// same client via repeated calls to [`session_new`](AcpClient::session_new).
pub struct AcpClient {
    /// The agent child process (kept alive to prevent zombie).
    child: Child,
    /// Sole stdin writer; None after an interrupted/failed frame closes it.
    stdin: Option<ChildStdin>,
    /// Framed reader over the agent's stdout pipe (line-oriented, bounded).
    /// Uses `LinesCodec::new_with_max_length` to enforce MAX_LINE_SIZE at the
    /// read level — prevents OOM from rogue agents writing infinite non-newline bytes.
    reader: FramedRead<ChildStdout, LinesCodec>,
    /// Monotonically increasing JSON-RPC request id counter.
    /// Harness-generated IDs are always numeric.
    next_id: u64,
    /// The id of a `session/request_permission` request that has been received
    /// but not yet responded to. Stored as `serde_json::Value` because JSON-RPC 2.0
    /// permits both numeric and string IDs from the agent.
    /// Used by [`cancel_with_cleanup`](AcpClient::cancel_with_cleanup) to send
    /// a `cancelled` outcome before the agent returns from `session/prompt`.
    pending_permission_id: Option<serde_json::Value>,
    /// Whether we have already sent a response to the pending permission request.
    /// Guards against double-response if a timeout fires after the allow_once
    /// response was written but before `pending_permission_id` was cleared.
    permission_responded: bool,
    /// Active session permission mode. Non-restrictive modes (Default,
    /// AgentFullAccess, Auto, BypassPermissions) keep fast `allow_once`
    /// auto-approval; restrictive modes (AcceptEdits, DontAsk, Plan) deny
    /// unexpected permission prompts fail-closed.
    permission_mode: crate::config::PermissionMode,
    /// The JSON-RPC id of the most recently sent `session/prompt` request.
    /// Used by [`cancel_with_cleanup`] to drain the correct response.
    /// Set in [`session_prompt_with_idle_timeout`]; consumed in [`cancel_with_cleanup`].
    last_prompt_id: Option<u64>,
    /// Hard deadline for the current turn, set by `session_prompt_with_idle_timeout`.
    /// Inherited by `cancel_with_cleanup` so the drain loop shares the same budget
    /// rather than starting a fresh timer (prevents double-jeopardy).
    current_hard_deadline: Option<tokio::time::Instant>,
    /// Optional local observer feed used by the desktop app.
    observer: Option<ObserverHandle>,
    /// Pool slot index for this agent process.
    observer_agent_index: Option<usize>,
    /// Best-effort context attached to raw ACP wire events.
    observer_context: ObserverContext,
    /// The current turn's NIP-AT transcript recorder, fed from the same raw
    /// ACP reads and writes as the observer feed.
    transcript: Option<crate::transcript::SharedRecorder>,
    pub(crate) handoff_completion: crate::sharing::completion::Slot,
    /// Most recently observed `_meta.goose.activeRunId` from a
    /// `session/update` notification of kind `session_info_update`.
    ///
    /// Both goose and buzz-agent emit `session_info_update` with this field;
    /// goose emits it whenever it starts or clears an active prompt run
    /// (`crates/goose/src/acp/server.rs:2277` `send_active_run_update`).
    /// Required as `expectedRunId` when calling the non-standard
    /// `_goose/unstable/session/steer` method to inject a message into an
    /// in-flight turn without cancelling it.
    ///
    /// `None` until the first `session_info_update` arrives, or after the
    /// run clears (goose/buzz-agent emit `activeRunId: null` at end of turn).
    /// Other agents may leave this unset — readers must treat `None` as
    /// "no active run to steer into" and fall back to cancel+merge.
    active_run_id: Option<String>,
    /// Whether the agent advertised `_meta.steering.supported: true` in its
    /// `initialize` response, meaning it implements the cross-adapter
    /// [`ACP_STEER_METHOD`] extension.
    ///
    /// Set once by [`initialize`](Self::initialize); `false` for agents that
    /// omit the key. This is the **only** gate on writing an
    /// [`ACP_STEER_METHOD`] request. It must never be replaced by error-code
    /// probing: codex-acp answers unrecognized extension methods with `{}` —
    /// a JSON-RPC *success*, not `-32601` — which the main loop would read as
    /// a delivered steer and drop the user's message from the queue.
    steering_supported: bool,
    /// Per-turn channel for receiving goose-native non-cancelling steer
    /// requests from the main loop. Installed by
    /// [`install_steer_rx`](Self::install_steer_rx) at dispatch and
    /// consumed (via `take()`) by `session_prompt_with_idle_timeout` so it
    /// is dropped at scope exit alongside the turn it served. `None`
    /// outside of a goose-native turn — the read loop's steer arm is
    /// disabled in that case.
    steer_rx: Option<tokio::sync::mpsc::Receiver<crate::pool::SteerRequest>>,
    /// The first [`TURN_TEXT_CHARS`] characters of the agent's message text
    /// in the current prompt, as the agents panel reads it for `Needs you:`.
    turn_text: String,
    /// Whether the current prompt received any `session/update` showing the
    /// model ran: message, thought, plan or tool activity, or an update type
    /// this client does not know. A failed prompt is retried only when this
    /// is false, so a retry cannot repeat a tool call.
    turn_started: bool,
    /// Usage tracker for goose/buzz-agent's cumulative notification format.
    goose_usage: UsageTracker,
    /// Per-turn prompt-response usage and Claude's optional cumulative cost.
    standard_usage: StandardUsageTracker,
    /// Known adapter identity for prompt-response usage mapping.
    standard_adapter: Option<StandardAdapterKind>,
    /// Ask Claude Code for summarized thinking on `session/new`. Opus omits
    /// readable thinking unless asked; set only when the CLI the adapter runs
    /// is new enough to accept `--thinking-display`.
    claude_thinking_summaries: bool,
    /// The Antigravity CLI only: the tail of the turn's latest assistant
    /// message. agy ends a failed turn with `end_turn` and a final
    /// "⚠ <message>" line instead of an error; see [`agy_limit_error`].
    agy_last_message: Option<AgyMessage>,
    /// Per-session accepted model selection and resolved model config option IDs,
    /// keyed by ACP `sessionId` so multi-session clients never bleed state across
    /// sessions.
    session_models: std::collections::HashMap<String, SessionModelState>,
    /// The ACP `sessionId` of the currently in-flight `session/prompt`, used to
    /// scope `session/update` model-drift checks to the active turn and ignore
    /// late notifications from other sessions.
    active_prompt_session_id: Option<String>,
    /// If a `session/update` notification for [`Self::active_prompt_session_id`]
    /// during the active prompt reported a served model diverging from that
    /// session's accepted model, records `(requested, served)` so the turn fails
    /// closed before any successful completion.
    turn_model_downgrade: Option<(String, String)>,
}

/// Per-session accepted model selection and adapter-defined model config option IDs.
#[derive(Debug, Default, Clone)]
struct SessionModelState {
    /// Adapter-advertised `configId`/`id` values for `category == "model"` options.
    model_config_ids: Vec<String>,
    /// The resolved model `configId`/`id` currently governing this session's
    /// accepted model selection when selected via `configOptions`.
    active_model_config_id: Option<String>,
    /// Most recently accepted concrete model ID for this session.
    accepted_model: Option<String>,
}

fn is_concrete_model_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("default")
        && !trimmed.eq_ignore_ascii_case("auto")
        && !canonical_model_base(trimmed).is_empty()
}

fn config_option_id(opt: &serde_json::Value) -> Option<&str> {
    opt.get("configId")
        .or_else(|| opt.get("id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Canonical model base identity for comparing a requested model against an
/// observed/served `modelVersion` or ACP model ID.
pub(crate) fn canonical_model_base(raw: &str) -> String {
    let tail = raw.trim().rsplit('/').next().unwrap_or("").trim();
    let lower = tail.to_ascii_lowercase();
    let without_ctx = match lower.rfind('[') {
        Some(idx) if lower.ends_with(']') => &lower[..idx],
        _ => lower.as_str(),
    };
    let without_route = match without_ctx.rsplit_once(':') {
        Some((
            prefix,
            "nitro" | "free" | "floor" | "online" | "extended" | "thinking" | "beta",
        )) => prefix,
        _ => without_ctx,
    };
    let mut base = without_route
        .strip_prefix("gemini-")
        .unwrap_or(without_route);

    loop {
        let before = base;
        for suffix in [
            "-minimal",
            "-low",
            "-medium",
            "-high",
            "-xhigh",
            "-max",
            "-thinking",
            "-tiered",
            "-preview",
            "-exp",
            "-latest",
            "-stable",
            "-beta",
            "-alpha",
        ] {
            if let Some(stripped) = base.strip_suffix(suffix) {
                if !stripped.is_empty() {
                    base = stripped;
                }
            }
        }
        if let Some(stripped) = strip_trailing_date_or_revision(base) {
            base = stripped;
        }
        if base == before {
            break;
        }
    }
    base.to_owned()
}

fn is_ascii_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_trailing_date_or_revision(s: &str) -> Option<&str> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() >= 4
        && is_ascii_digits(parts[parts.len() - 3], 4)
        && is_ascii_digits(parts[parts.len() - 2], 2)
        && is_ascii_digits(parts[parts.len() - 1], 2)
    {
        let cut = parts[parts.len() - 3].len()
            + parts[parts.len() - 2].len()
            + parts[parts.len() - 1].len()
            + 3;
        return (s.len() > cut).then(|| &s[..s.len() - cut]);
    }
    if parts.len() >= 3 {
        let a = parts[parts.len() - 2];
        let b = parts[parts.len() - 1];
        let two_part_date = (is_ascii_digits(a, 2) && is_ascii_digits(b, 4))
            || (is_ascii_digits(a, 4) && is_ascii_digits(b, 2))
            || (is_ascii_digits(a, 2) && is_ascii_digits(b, 2));
        if two_part_date {
            let cut = a.len() + b.len() + 2;
            return (s.len() > cut).then(|| &s[..s.len() - cut]);
        }
    }
    if parts.len() >= 2 {
        let last = parts[parts.len() - 1];
        if is_ascii_digits(last, 8) || is_ascii_digits(last, 3) {
            let cut = last.len() + 1;
            return (s.len() > cut).then(|| &s[..s.len() - cut]);
        }
    }
    None
}

/// Returns `true` when `served` matches the requested model tier/family.
pub(crate) fn model_version_matches(requested: &str, served: &str) -> bool {
    let req = canonical_model_base(requested);
    if req.is_empty() {
        return false;
    }
    let got = canonical_model_base(served);
    if got.is_empty() {
        return false;
    }
    if req == got {
        return true;
    }
    if let Some(placeholder_id) = req.strip_prefix("model_placeholder_") {
        if placeholder_id.is_empty() {
            return false;
        }
        let served_tail = served.trim().rsplit('/').next().unwrap_or("").trim();
        let is_gemini_family = served_tail.to_ascii_lowercase().starts_with("gemini-")
            || got.as_bytes().first().is_some_and(u8::is_ascii_digit);
        return is_gemini_family && !got.contains("flash-lite");
    }
    false
}

// An echoed selection is not evidence against a conflicting served version.
// Ignore empty and non-string fields independently, including null aliases.
fn conflicting_model<'a>(value: &'a serde_json::Value, requested: &str) -> Option<&'a str> {
    [
        "/_meta/modelVersion",
        "/_meta/model_version",
        "/_meta/model",
        "/modelVersion",
        "/model_version",
        "/model",
    ]
    .into_iter()
    .filter_map(|key| value.pointer(key)?.as_str())
    .map(str::trim)
    .find(|served| !served.is_empty() && !model_version_matches(requested, served))
}

fn model_rejection(text: &str) -> Option<AcpError> {
    let lower = text.to_ascii_lowercase();
    // Also accept the earlier guard's wrapped unverified markers.
    if lower.contains("model request unverified:")
        || lower.contains("upstream served unverified(blocked_before_upstream)")
    {
        return Some(AcpError::ModelRequestUnverified);
    }
    if lower.contains("model response unverified:") || lower.contains("upstream served unverified(")
    {
        return Some(AcpError::ModelResponseUnverified);
    }
    let (requested, served) = parse_downgrade_rejection_text(text)?;
    Some(AcpError::ModelDowngrade { requested, served })
}

/// Extract `(requested, served)` from a `gemini-guard` (transient attempt or
/// terminal) or upstream downgrade rejection message.
fn parse_downgrade_rejection_text(text: &str) -> Option<(String, String)> {
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find("silent model downgrade rejected") {
        let after_marker = &text[pos + "silent model downgrade rejected".len()..];
        if let Some((prefix, rest)) = after_marker.split_once(':') {
            let prefix_trim = prefix.trim();
            let valid_prefix = prefix_trim.is_empty()
                || prefix_trim
                    .strip_prefix("(attempt ")
                    .and_then(|s| s.strip_suffix(')'))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if valid_prefix {
                let detail = rest.trim();
                if let Some((req_part, served_part)) = detail
                    .split_once(", upstream served ")
                    .or_else(|| detail.split_once(", served "))
                {
                    let requested = req_part
                        .trim()
                        .strip_prefix("requested ")
                        .unwrap_or(req_part.trim())
                        .trim();
                    let served = served_part
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches(|c: char| matches!(c, '.' | ',' | ')' | '"' | '\''));
                    if !requested.is_empty() && !served.is_empty() {
                        return Some((requested.to_owned(), served.to_owned()));
                    }
                }
                return Some(("requested model".to_owned(), "downgraded model".to_owned()));
            }
        }
    }
    if lower.contains("downgraded_endpoint_exhausted") || lower.contains("model_version_mismatch") {
        return Some(("requested model".to_owned(), "downgraded model".to_owned()));
    }
    None
}

/// Longest tail of an agy assistant message kept for [`agy_limit_error`].
const AGY_MESSAGE_TAIL: usize = 1024;

/// The tail of one agy assistant message, by its ACP `messageId`.
#[derive(Default)]
struct AgyMessage {
    id: Option<String>,
    tail: String,
}

impl AgyMessage {
    fn push(&mut self, id: Option<&str>, text: &str) {
        if id != self.id.as_deref() {
            self.id = id.map(str::to_owned);
            self.tail.clear();
        }
        self.tail.push_str(text);
        if self.tail.len() > AGY_MESSAGE_TAIL {
            let mut cut = self.tail.len() - AGY_MESSAGE_TAIL;
            while !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
    }
}

/// The account limit an agy turn ended on, as the adapter error that
/// [`crate::account_limit::AccountLimit`] classifies. agy (1.5.17 to 1.5.29)
/// reports executor failures as assistant text, "\n⚠ <message>\n" after a
/// reply or "⚠ <message>" alone, and still answers `end_turn`. Only a final
/// line in that frame whose message is account-limit wording counts; any
/// other ending stays an ordinary turn.
fn extract_agy_warning_text(message: &str) -> Option<&str> {
    let body = message.strip_suffix('\n').unwrap_or(message);
    let line = body.rsplit_once('\n').map_or(body, |(_, line)| line);
    let line = line
        .strip_prefix('⚠')?
        .trim_start_matches('\u{fe0f}')
        .trim_start();
    Some(line.strip_prefix("agent executor error: ").unwrap_or(line))
}

fn agy_downgrade_error(message: &str) -> Option<AcpError> {
    let text = extract_agy_warning_text(message)?;
    model_rejection(text)
}

fn agy_limit_error(message: &str) -> Option<AcpError> {
    let text = extract_agy_warning_text(message)?;
    if let Some(error) = model_rejection(text) {
        return Some(error);
    }
    crate::account_limit::AccountLimit::from_text(text)?;
    Some(AcpError::AgyQuotaNotice(text.to_owned()))
}

/// Recursively merge `overlay` into `base`, with `overlay` winning on scalar/shape
/// collisions.  When both sides have an object for the same key, the merge recurses so
/// unrelated nested keys from `base` are preserved.
fn deep_merge(
    base: &mut serde_json::Map<String, serde_json::Value>,
    overlay: serde_json::Map<String, serde_json::Value>,
) {
    for (k, overlay_val) in overlay {
        match base.get_mut(&k) {
            Some(serde_json::Value::Object(base_obj))
                if matches!(overlay_val, serde_json::Value::Object(_)) =>
            {
                // Both sides are objects — recurse to preserve unrelated nested keys.
                if let serde_json::Value::Object(overlay_obj) = overlay_val {
                    deep_merge(base_obj, overlay_obj);
                }
            }
            _ => {
                // Scalar, array, type mismatch, or new key — overlay wins.
                base.insert(k, overlay_val);
            }
        }
    }
}

/// Build the merged `CODEX_CONFIG` environment-variable value for a Codex agent spawn.
///
/// Returns `Some(json_string)` when `has_generated_codex_config` is true (Buzz injected a
/// `CODEX_CONFIG` entry via `codex_network_env()`), `None` otherwise.
///
/// # Merge contract (when `has_generated_codex_config` is true)
///
/// 1. **Persona base** — the first `CODEX_CONFIG` value in `extra_env` is taken as
///    the base object (all keys preserved, recursively).  When there is no persona entry,
///    the generated entry serves as the base.
/// 2. **Generated overlay** — all subsequent `CODEX_CONFIG` entries are deep-merged into
///    the base so unrelated nested persona keys survive.
/// 3. **Parent-env precedence** — if `parent_codex_config` is `Some`, its keys are
///    deep-merged into the result (parent wins on colliding keys at every nesting level;
///    unrelated keys from either side survive).
/// 4. **Forced overlay** — `sandbox_workspace_write.network_access = true` is applied
///    last so relay access is guaranteed regardless of operator / persona config.
///
/// When `has_generated_codex_config` is false, the function returns `None` and the
/// caller handles any persona-supplied `CODEX_CONFIG` with ordinary operator-wins
/// semantics (no merging, no sandbox widening).
///
/// # Errors
///
/// Returns `Err(AcpError::Protocol)` when `has_generated_codex_config` is true and any
/// `CODEX_CONFIG` value is not valid JSON or is not a JSON object, or when
/// `sandbox_workspace_write` is present but not an object after all merges.
pub(crate) fn build_codex_config_env(
    extra_env: &[(String, String)],
    parent_codex_config: Option<&str>,
    has_generated_codex_config: bool,
) -> Result<Option<String>, AcpError> {
    // Without an explicit Buzz-generated overlay signal, skip the merge entirely.
    // Any persona CODEX_CONFIG is handled by the caller with operator-wins semantics.
    if !has_generated_codex_config {
        return Ok(None);
    }

    // Collect all CODEX_CONFIG entries from extra_env in order.
    let codex_entries: Vec<&str> = extra_env
        .iter()
        .filter(|(k, _)| k == "CODEX_CONFIG")
        .map(|(_, v)| v.as_str())
        .collect();

    if codex_entries.is_empty() {
        // has_generated_codex_config is true but no entry in extra_env — shouldn't
        // happen in practice, but treat as no-op rather than panic.
        return Ok(None);
    }

    // Parse all entries; first one is the persona base (or the generated entry if no
    // persona CODEX_CONFIG was set), rest are additional generated entries.
    let mut parsed_entries: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    for (i, raw) in codex_entries.iter().enumerate() {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(serde_json::Value::Object(obj)) => parsed_entries.push(obj),
            Ok(_) => {
                let source = if i == 0 { "persona" } else { "generated" };
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG {source} value is valid JSON but not an object"
                )));
            }
            Err(e) => {
                let source = if i == 0 { "persona" } else { "generated" };
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG {source} value is not valid JSON: {e}"
                )));
            }
        }
    }

    // Start from first entry, deep-merge remaining entries.
    let mut base = parsed_entries.remove(0);
    for overlay in parsed_entries {
        deep_merge(&mut base, overlay);
    }

    // Deep-merge parent env (parent wins on colliding keys at every nesting level).
    if let Some(parent_raw) = parent_codex_config {
        match serde_json::from_str::<serde_json::Value>(parent_raw) {
            Ok(serde_json::Value::Object(parent_obj)) => {
                deep_merge(&mut base, parent_obj);
            }
            Ok(_) => {
                return Err(AcpError::Protocol(
                    "CODEX_CONFIG in parent environment is valid JSON but not an object".into(),
                ));
            }
            Err(e) => {
                return Err(AcpError::Protocol(format!(
                    "CODEX_CONFIG in parent environment is not valid JSON: {e}"
                )));
            }
        }
    }

    // Force sandbox_workspace_write.network_access = true (our invariant, always wins).
    let sws_entry = base
        .entry("sandbox_workspace_write")
        .or_insert_with(|| serde_json::json!({}));
    match sws_entry {
        serde_json::Value::Object(sws_obj) => {
            sws_obj.insert("network_access".to_string(), serde_json::Value::Bool(true));
        }
        other => {
            return Err(AcpError::Protocol(format!(
                "CODEX_CONFIG sandbox_workspace_write is not an object (got {}); \
                 cannot set network_access=true",
                other
            )));
        }
    }

    Ok(Some(serde_json::Value::Object(base).to_string()))
}

/// goose's non-standard mid-turn steer method. Requires `expectedRunId`, so it
/// is only usable once a `session_info_update` has supplied
/// `_meta.goose.activeRunId`. Emitted by goose and buzz-agent only.
const GOOSE_STEER_METHOD: &str = "_goose/unstable/session/steer";

/// The cross-adapter mid-turn steer method, shipped by claude-agent-acp
/// (`src/acp-agent.ts:200`) and codex-acp (`src/AcpExtensions.ts:11`).
/// Params are `{sessionId, prompt}` — no run id — and the result is
/// `{outcome}`. Gated on [`AcpClient::steering_supported`].
const ACP_STEER_METHOD: &str = "_session/steering";

/// `outcome` value meaning the steer was applied to the turn Buzz is waiting
/// on, which therefore keeps running.
const STEER_OUTCOME_INJECTED: &str = "injected";

/// `outcome` value meaning the turn Buzz was steering had already finished, so
/// the adapter began a fresh turn carrying the message. Still a delivery
/// success, but the awaited turn is over — see the steer-response arm for why
/// this must not renew the hard deadline.
const STEER_OUTCOME_STARTED_NEW_TURN: &str = "startedNewTurn";

/// Which wire method carried an in-flight steer request, recorded so the
/// response arm decodes the shape that method actually returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SteerTransport {
    /// [`GOOSE_STEER_METHOD`] — any success result is a delivered steer.
    Goose,
    /// [`ACP_STEER_METHOD`] — success carries an `outcome` that must be
    /// positively recognized before the steer counts as delivered.
    AcpExtension,
}

fn build_client_capabilities() -> serde_json::Value {
    serde_json::json!({
        // Signal to ACP adapters that Buzz can hand users to terminal-native
        // auth flows. Adapters decide which auth methods to expose; Buzz does
        // not hardcode vendor login commands from this capability.
        "auth": {
            "terminal": true
        },
        // Signal to goose that we handle `_goose/unstable/session/update`
        // notifications. Without this the custom notification is suppressed
        // on goose's side and usage data is never emitted.
        "_meta": {
            "goose": {
                "customNotifications": true
            },
            // Non-standard extension used by claude-agent-acp to advertise the
            // exact terminal login argv for subscription auth. Unknown `_meta`
            // keys are ignored by other adapters.
            "terminal-auth": true
        }
    })
}

impl AcpClient {
    /// Kill the agent subprocess and wait for it to exit (no zombies).
    ///
    /// `Drop` only calls `start_kill()` (sends SIGKILL but doesn't reap).
    /// Call this when you need guaranteed cleanup — e.g., in `run_models`
    /// before process exit.
    pub async fn shutdown(&mut self) {
        // Kill the entire process group when possible. The child was spawned
        // with process_group(0), so its PID == its PGID. Killing the group
        // ensures subprocesses (MCP servers, tool processes) are cleaned up
        // rather than orphaned to init.
        //
        // Falls back to start_kill() (direct child only) on non-Unix or if
        // the child has been polled to completion (id() returns None).
        match self.child.id() {
            Some(pid) if kill_process_group(pid) => {}
            _ => {
                let _ = self.child.start_kill();
            }
        }
        // Bounded wait: if the child doesn't exit within 5s after SIGKILL,
        // give up and let Drop/OS handle it. An unbounded wait here would
        // wedge the harness during respawn or shutdown if a child is stuck.
        match tokio::time::timeout(std::time::Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!("child wait error after kill: {e}"),
            Err(_) => tracing::warn!("child did not exit within 5s after SIGKILL — abandoning"),
        }
    }

    /// Spawn the agent binary as a subprocess and connect to its stdio pipes.
    ///
    /// `has_generated_codex_config` must be true when `codex_network_env()` successfully
    /// injected a `CODEX_CONFIG` entry into `extra_env`.  The spawn path uses it to
    /// trigger the recursive merge + forced `network_access=true` in
    /// `build_codex_config_env`.  Pass `false` for test spawns and non-Codex agents.
    ///
    /// After spawning, call [`initialize`](Self::initialize) before any other method.
    pub async fn spawn(
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
        has_generated_codex_config: bool,
    ) -> Result<Self, AcpError> {
        Self::spawn_with_env(command, args, extra_env, has_generated_codex_config, &[]).await
    }

    /// Spawn with authoritative launch environment overrides. Unlike persona
    /// defaults, these values take precedence over the inherited environment.
    pub(crate) async fn spawn_with_env(
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
        has_generated_codex_config: bool,
        launch_env: &[(String, String)],
    ) -> Result<Self, AcpError> {
        use std::process::Stdio;

        // A launch prefix may change the CLI or environment the adapter sees,
        // so the version check below could inspect the wrong binary.
        let launch_prefixed = std::env::var_os(launch::PREFIX_ENV).is_some();
        let mut cmd = launch::command(command, args)?;
        if crate::config::normalize_agent_command_identity(command) == BUZZ_PI_ACP_NAME {
            if !args.iter().any(|arg| arg == "--") {
                cmd.arg("--");
            }
            // Desktop launches buzz-acp in the Buzz nest; adapters inherit that
            // workspace. Keep managed skills tied to launch CWD across sessions.
            cmd.arg("--skill")
                .arg(std::env::current_dir()?.join(".agents/skills"));
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Inherit stderr so agent logs are visible in the harness terminal.
            .stderr(Stdio::inherit())
            // Ensure the child is killed when the AcpClient is dropped (best-effort).
            // Callers MUST still call shutdown().await for guaranteed cleanup.
            .kill_on_drop(true);

        // Per-persona env vars (e.g., GOOSE_PROVIDER, BUZZ_AGENT_PROVIDER).
        // For most keys, operator precedence wins: skip injection if already set
        // in the parent environment.
        //
        // CODEX_CONFIG is handled specially via build_codex_config_env:
        //   • has_generated_codex_config=true: merge all CODEX_CONFIG entries + parent
        //     recursively and force network_access=true.
        //   • has_generated_codex_config=false: return None; any persona-supplied
        //     CODEX_CONFIG falls through to the normal operator-wins loop below.
        let has_codex_config = extra_env.iter().any(|(k, _)| k == "CODEX_CONFIG");
        let parent_codex_config = if has_generated_codex_config && has_codex_config {
            std::env::var("CODEX_CONFIG").ok()
        } else {
            None
        };
        let codex_config_value = build_codex_config_env(
            extra_env,
            parent_codex_config.as_deref(),
            has_generated_codex_config,
        )?;
        // When the merge path was not taken (None returned), any persona CODEX_CONFIG
        // entry falls through to the standard operator-wins treatment below.
        let codex_merge_active = codex_config_value.is_some();

        // Per-runtime environment defaults (e.g. Hermes MCP-startup isolation).
        // Applied first so both persona `extra_env` (below, via `Command::env`
        // key replacement) and inherited parent env (via the parent-presence
        // check) override them.
        for &(key, value) in crate::config::default_agent_env(command) {
            if std::env::var_os(key).is_none() {
                cmd.env(key, value);
            }
        }

        for (key, value) in extra_env {
            if key == "CODEX_CONFIG" && codex_merge_active {
                // Handled by build_codex_config_env; skip here to avoid double-setting.
                continue;
            }
            if std::env::var_os(key).is_none() {
                cmd.env(key, value);
            }
        }
        if let Some(merged) = codex_config_value {
            cmd.env("CODEX_CONFIG", merged);
        }

        // The harness composes the entire Git config block once. It must replace
        // inherited counts/PATH rather than mixing two independently indexed blocks.
        for (name, value) in extra_env
            .iter()
            .filter(|(name, _)| crate::git::is_managed_env(name))
        {
            cmd.env(name, value);
        }
        // Git applies this older injection channel after GIT_CONFIG_COUNT.
        // Keeping it would let an ambient user.name or signing setting win
        // over the harness-owned agent identity in native shells.
        cmd.env_remove("GIT_CONFIG_PARAMETERS");
        cmd.env_remove("NOSTR_PRIVATE_KEY");
        if extra_env.iter().any(|(name, _)| name == "GIT_CONFIG_COUNT") {
            // Native shells inherit these overrides, while buzz-agent clears
            // them for MCP. Let both paths use the harness's agent identity.
            for name in [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ] {
                cmd.env_remove(name);
            }
        }

        // Spawn the agent in its own process group so SIGKILL doesn't propagate
        // to the harness's own process group on Unix.
        // tokio::process::Command::process_group is a stable tokio API (no extra imports needed).
        #[cfg(unix)]
        cmd.process_group(0);

        // Suppress the console window that Windows otherwise allocates for every
        // console-subsystem child process spawned from a GUI/non-console parent.
        configure_no_window(&mut cmd);

        let standard_adapter =
            match crate::config::normalize_agent_command_identity(command).as_str() {
                "claude-agent-acp" | "claude-code-acp" | "claude-code" | "claudecode" => {
                    Some(StandardAdapterKind::Claude)
                }
                "codex" | "codex-acp" => Some(StandardAdapterKind::Codex),
                _ => None,
            };
        cmd.envs(launch_env.iter().cloned());
        cmd.env_remove("BUZZ_CODER_SECRET");
        if std::env::var_os("BUZZ_CODER_VERIFY").is_some() {
            cmd.env_remove("BUZZ_PRIVATE_KEY");
            cmd.env_remove("BUZZ_AUTH_TAG");
        }
        cmd.env_remove(launch::PREFIX_ENV);
        crate::job_env::remove_private_settings(&mut cmd);
        let claude_thinking_summaries = standard_adapter == Some(StandardAdapterKind::Claude)
            && !launch_prefixed
            && claude_cli_accepts_thinking_display(&cmd).await;
        let mut child = cmd.spawn().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("failed to spawn {:?}: {error}", cmd.as_std().get_program()),
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Protocol("failed to open agent stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Protocol("failed to open agent stdout".into()))?;

        Ok(Self {
            child,
            stdin: Some(stdin),
            reader: FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_LINE_SIZE)),
            next_id: 0,
            pending_permission_id: None,
            permission_responded: false,
            permission_mode: crate::config::PermissionMode::Default,
            last_prompt_id: None,
            current_hard_deadline: None,
            observer: None,
            observer_agent_index: None,
            observer_context: ObserverContext::default(),
            transcript: None,
            handoff_completion: Default::default(),
            active_run_id: None,
            steering_supported: false,
            steer_rx: None,
            turn_text: String::new(),
            turn_started: false,
            goose_usage: UsageTracker::default(),
            standard_usage: StandardUsageTracker::default(),
            standard_adapter,
            claude_thinking_summaries,
            agy_last_message: (crate::config::normalize_agent_command_identity(command) == "agy")
                .then(AgyMessage::default),
            session_models: std::collections::HashMap::new(),
            active_prompt_session_id: None,
            turn_model_downgrade: None,
        })
    }

    /// Attach a local observer feed to this ACP client.
    pub fn set_observer(&mut self, observer: Option<ObserverHandle>, agent_index: usize) {
        self.observer = observer;
        self.observer_agent_index = Some(agent_index);
    }

    /// Update metadata that will be attached to subsequent raw wire events.
    pub fn set_observer_context(&mut self, context: ObserverContext) {
        self.observer_context = context;
    }

    /// Record subsequent raw ACP traffic into `recorder` (one turn's NIP-AT
    /// transcript), or stop recording with `None`.
    pub(crate) fn set_transcript(&mut self, recorder: Option<crate::transcript::SharedRecorder>) {
        self.transcript = recorder;
    }

    /// Only a successful batch can confirm recovery in a turn transcript.
    pub(crate) fn finish_transcript(&mut self, succeeded: bool) {
        if let Some(recorder) = self.transcript.take() {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .task_succeeded = succeeded;
        }
    }

    /// Return a clone of the observer handle, if attached.
    pub(crate) fn observer_handle(&self) -> Option<ObserverHandle> {
        self.observer.clone()
    }

    /// Return the pool slot index for this agent process.
    pub(crate) fn observer_agent_index(&self) -> Option<usize> {
        self.observer_agent_index
    }

    /// Emit a semantic event to the local observer feed, if enabled.
    ///
    /// Borrows `payload` so hot-path ACP read/write callers do not clone up to
    /// 10 MiB JSON-RPC DOMs when no observer is attached.
    pub fn observe(&self, kind: &str, payload: &serde_json::Value) {
        if kind == "acp_read" {
            self.handoff_completion.record(payload);
        }
        if let Some(recorder) = &self.transcript {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match kind {
                "acp_read" => recorder.record_read(payload),
                "acp_write" => recorder.record_write(payload),
                _ => {}
            }
        }
        if let Some(observer) = &self.observer {
            observer.emit(
                kind,
                self.observer_agent_index,
                &self.observer_context,
                payload.clone(),
            );
        }
    }

    /// Emit an observer-only semantic event, lazily building its payload only
    /// when an observer is attached.
    pub(crate) fn observe_lazy(&self, kind: &str, payload: impl FnOnce() -> serde_json::Value) {
        if let Some(observer) = &self.observer {
            observer.emit(
                kind,
                self.observer_agent_index,
                &self.observer_context,
                payload(),
            );
        }
    }

    /// Send the `initialize` request and return the agent's response result value.
    ///
    /// Must be called exactly once, before any other ACP method.
    /// The caller may inspect `agentCapabilities` in the returned value.
    ///
    /// Records `_meta.steering.supported` into
    /// [`steering_supported`](Self::steering_supported) so the read loop's steer
    /// arm can choose [`ACP_STEER_METHOD`] for adapters that implement it.
    /// Parsed here rather than at each call site so no caller can forget it.
    pub async fn initialize(&mut self) -> Result<serde_json::Value, AcpError> {
        // Requesting version 2 is an intentional temporary pin — we are squatting
        // on ACP v2 ahead of the upstream ACP RFD. Revisit when that RFD merges.
        let params = build_initialize_params();
        let result = self.send_request("initialize", params).await?;
        self.steering_supported = result
            .pointer("/_meta/steering/supported")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        tracing::debug!(target: "acp::init", "initialize response: {result}");
        Ok(result)
    }

    /// Send the ACP `authenticate` request for an adapter-advertised method.
    pub async fn authenticate(&mut self, method_id: &str) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "methodId": method_id,
        });
        self.send_request("authenticate", params).await
    }

    /// Send `session/new` and return the full response alongside the session ID.
    ///
    /// `cwd` must be an absolute path. `mcp_servers` may be empty.
    ///
    /// `system_prompt` controls how the prompt text is delivered:
    ///
    /// - `None` — no system-prompt field in the request (legacy framing).
    /// - `Some(SystemPromptTransport::Field(text))` — bare `systemPrompt` field
    ///   (ACP protocol v2, buzz-agent; goose unused).
    /// - `Some(SystemPromptTransport::PiMeta(text))` — `_meta.systemPrompt`
    ///   as a replacement string for the Buzz pi-acp fork.
    /// - `Some(SystemPromptTransport::ClaudeMeta(text))` — `_meta.systemPrompt`
    ///   as `{"append": text}`, keeping claude-agent-acp's native preset intact.
    ///
    /// `session_title` rides in `_meta.sessionTitle` when `Some`, and a Claude
    /// CLI that supports it gets `_meta.claudeCode.options.extraArgs` asking
    /// for summarized thinking. These and the metadata prompt transports merge
    /// into a single object; with none of them, `_meta` is omitted entirely,
    /// since adapters may distinguish an absent member from a null one.
    ///
    /// Callers use [`extract_model_config_options`] and [`extract_model_state`]
    /// to pull model info from the raw result.
    pub async fn session_new_full(
        &mut self,
        cwd: &str,
        mcp_servers: Vec<McpServer>,
        system_prompt: Option<SystemPromptTransport<'_>>,
        session_title: Option<&str>,
    ) -> Result<SessionNewResponse, AcpError> {
        let mut params = serde_json::json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        match system_prompt {
            Some(SystemPromptTransport::Field(sp)) => {
                params["systemPrompt"] = serde_json::Value::String(sp.to_owned());
            }
            Some(SystemPromptTransport::PiMeta(sp)) => {
                params["_meta"]["systemPrompt"] = serde_json::Value::String(sp.to_owned());
            }
            Some(SystemPromptTransport::ClaudeMeta(sp)) => {
                // Merge into _meta so sessionTitle (set below) is not clobbered.
                params["_meta"]["systemPrompt"] = serde_json::json!({ "append": sp });
            }
            None => {}
        }
        if let Some(title) = session_title {
            // Merge — _meta may already carry a system prompt from an adapter extension.
            params["_meta"]["sessionTitle"] = serde_json::Value::String(title.to_owned());
        }
        if self.claude_thinking_summaries {
            // Merge — claude-agent-acp spreads these into the CLI's argv.
            params["_meta"]["claudeCode"]["options"]["extraArgs"]["thinking-display"] =
                serde_json::Value::String("summarized".to_owned());
        }
        let result = self.send_request("session/new", params).await?;
        let session_id = result["sessionId"]
            .as_str()
            .ok_or_else(|| AcpError::Protocol("session/new response missing sessionId".into()))?
            .to_owned();
        self.record_session_new_model_state(&session_id, &result);
        tracing::info!(target: "acp::session", "session created: {session_id}");
        Ok(SessionNewResponse {
            session_id,
            raw: result,
        })
    }

    /// Send `session/new` and return only the `sessionId` string.
    ///
    /// Convenience wrapper around [`session_new_full`].
    #[allow(dead_code)] // Public API — callers outside the harness may use this.
    pub async fn session_new(
        &mut self,
        cwd: &str,
        mcp_servers: Vec<McpServer>,
        system_prompt: Option<SystemPromptTransport<'_>>,
        session_title: Option<&str>,
    ) -> Result<String, AcpError> {
        Ok(self
            .session_new_full(cwd, mcp_servers, system_prompt, session_title)
            .await?
            .session_id)
    }

    /// Replace Goose's native system prompt after `session/new`.
    pub async fn session_set_goose_system_prompt(
        &mut self,
        session_id: &str,
        text: &str,
    ) -> Result<serde_json::Value, AcpError> {
        self.send_request(
            "_goose/unstable/session/system-prompt/set",
            serde_json::json!({
                "sessionId": session_id,
                "mode": "set",
                "key": "buzz",
                "text": text,
            }),
        )
        .await
    }

    /// Send `session/set_config_option` (stable ACP path).
    pub async fn session_set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
            "configId": config_id,
            "value": value,
        });
        let resp = self
            .send_request("session/set_config_option", params)
            .await?;
        self.record_accepted_config_option(session_id, config_id, value, &resp)?;
        Ok(resp)
    }

    /// Send `session/set_model` (unstable ACP path).
    pub async fn session_set_model(
        &mut self,
        session_id: &str,
        model_id: &str,
    ) -> Result<serde_json::Value, AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
            "modelId": model_id,
        });
        let resp = self.send_request("session/set_model", params).await?;
        self.record_accepted_model(session_id, model_id, &resp)?;
        Ok(resp)
    }

    /// Send `session/prompt` with idle-based timeout instead of wall-clock.
    ///
    /// The idle deadline resets on any stdout activity from the agent. The hard
    /// deadline is an absolute wall-clock cap (safety valve).
    pub async fn session_prompt_with_idle_timeout(
        &mut self,
        session_id: &str,
        prompt_text: &str,
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        self.session_prompt_blocks_with_idle_timeout(
            session_id,
            std::slice::from_ref(&prompt_text),
            idle_timeout,
            max_duration,
        )
        .await
    }

    /// Like [`session_prompt_with_idle_timeout`](Self::session_prompt_with_idle_timeout),
    /// but sends each entry in `prompt_blocks` as a separate text content block.
    ///
    /// Used for slash-command pass-through: ACP connectors detect commands via
    /// the **first** block's text starting with `/`, so the harness sends
    /// `["/cmd args", "<buzz context>"]` instead of one wrapped block.
    pub async fn session_prompt_blocks_with_idle_timeout(
        &mut self,
        session_id: &str,
        prompt_blocks: &[&str],
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        let params = build_prompt_params(session_id, prompt_blocks);
        self.session_prompt_params_with_idle_timeout(session_id, params, idle_timeout, max_duration)
            .await
    }

    /// Like [`session_prompt_blocks_with_idle_timeout`](Self::session_prompt_blocks_with_idle_timeout),
    /// but takes ownership of `prompt_blocks` and drops them immediately after
    /// building the JSON-RPC params so large prompt buffers are not retained
    /// across the multi-minute turn `.await`.
    pub async fn session_prompt_owned_blocks_with_idle_timeout(
        &mut self,
        session_id: &str,
        prompt_blocks: Vec<String>,
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        let params = {
            let refs: Vec<&str> = prompt_blocks.iter().map(String::as_str).collect();
            build_prompt_params(session_id, &refs)
        };
        drop(prompt_blocks);
        self.session_prompt_params_with_idle_timeout(session_id, params, idle_timeout, max_duration)
            .await
    }

    async fn session_prompt_params_with_idle_timeout(
        &mut self,
        session_id: &str,
        params: serde_json::Value,
        idle_timeout: std::time::Duration,
        max_duration: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        let hard_deadline = tokio::time::Instant::now() + max_duration;
        self.current_hard_deadline = Some(hard_deadline);

        // Mark the usage tracker as in-flight for this turn BEFORE sending the
        // prompt so that any setup notifications recorded earlier are not
        // misattributed to this turn.
        self.goose_usage.begin_turn(session_id);
        self.standard_usage.begin_turn(session_id);
        self.turn_text.clear();
        self.turn_started = false;
        self.active_prompt_session_id = Some(session_id.to_owned());
        self.turn_model_downgrade = None;
        if let Some(message) = self.agy_last_message.as_mut() {
            *message = AgyMessage::default();
        }

        self.last_prompt_id = Some(self.next_id);
        let id = self.next_id;
        self.next_id += 1;

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": params,
        });

        if tracing::enabled!(target: "acp::wire", tracing::Level::DEBUG) {
            tracing::debug!(target: "acp::wire", "→ {}", &serde_json::to_string(&msg).unwrap_or_default());
        }
        let write_result = self.write_ndjson(&msg).await;
        // Free the serialized prompt JSON DOM before awaiting the agent turn.
        drop(msg);
        if let Err(e) = write_result {
            self.last_prompt_id = None;
            self.current_hard_deadline = None;
            self.active_prompt_session_id = None;
            return Err(e);
        }

        let result = self
            .read_until_response_with_idle_timeout(
                session_id,
                id,
                idle_timeout,
                hard_deadline,
                max_duration,
            )
            .await;

        // On timeout errors, leave current_hard_deadline set so cancel_with_cleanup
        // can inherit the remaining budget. Clear it on all other outcomes.
        match &result {
            Ok(_) => {
                self.last_prompt_id = None;
                self.current_hard_deadline = None;
                self.active_prompt_session_id = None;
            }
            Err(AcpError::IdleTimeout(_) | AcpError::HardTimeout { .. }) => {
                // Leave last_prompt_id, current_hard_deadline, and
                // active_prompt_session_id set — caller will invoke cancel_with_cleanup.
            }
            Err(_) => {
                self.last_prompt_id = None;
                self.current_hard_deadline = None;
                self.active_prompt_session_id = None;
            }
        }
        self.finalize_prompt_result(session_id, result, true)
    }

    /// Send a `session/cancel` **notification** (no `id` field, no response expected).
    ///
    /// After calling this, the agent will eventually respond to the in-flight
    /// `session/prompt` with `stopReason: "cancelled"`. Use
    /// [`cancel_with_cleanup`](Self::cancel_with_cleanup) if you need to drain
    /// that response.
    ///
    /// Note: async because writing to stdin requires async I/O.
    pub async fn session_cancel(&mut self, session_id: &str) -> Result<(), AcpError> {
        let params = serde_json::json!({
            "sessionId": session_id,
        });
        self.send_notification("session/cancel", params).await
    }

    /// Returns `true` if a `session/prompt` request is currently in flight.
    pub fn has_in_flight_prompt(&self) -> bool {
        self.last_prompt_id.is_some()
    }

    /// Most recently observed goose `_meta.goose.activeRunId` from a
    /// `session_info_update`, if any.
    ///
    /// Both goose and buzz-agent emit `session_info_update`; other agents
    /// leave this `None` for the lifetime of the client. Read directly by
    /// `read_until_response_with_idle_timeout`'s
    /// steer arm at write time (see [`crate::pool::SteerRequest`] for
    /// why the read loop owns this); production callers do not need this
    /// accessor. Kept as `pub` so tests can introspect the field.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn active_run_id(&self) -> Option<&str> {
        self.active_run_id.as_deref()
    }

    /// Whether the agent advertised the [`ACP_STEER_METHOD`] extension at
    /// `initialize` time (`_meta.steering.supported`).
    ///
    /// The read loop's steer arm reads the field directly; this accessor exists
    /// for the supervisor's post-initialize log line.
    pub fn steering_supported(&self) -> bool {
        self.steering_supported
    }

    /// The start of the agent's message text in the last prompt, capped at
    /// [`TURN_TEXT_CHARS`] characters.
    pub fn turn_text(&self) -> &str {
        &self.turn_text
    }

    /// Whether the last prompt showed any sign that the model ran, such as
    /// message text, a thought, a plan or a tool call. Session metadata
    /// updates do not count.
    pub fn turn_started(&self) -> bool {
        self.turn_started
    }

    /// Consume per-turn usage for NIP-AM publishing. Goose/buzz-agent is an
    /// exclusive cumulative path; standard ACP prompt usage is used only when
    /// goose emitted nothing for this turn.
    pub fn take_turn_usage(&mut self) -> Option<TurnUsage> {
        let goose_usage = self.goose_usage.take();
        let standard_usage = self.standard_usage.take();
        goose_usage.or(standard_usage)
    }

    /// Notify the usage tracker that buzz-acp just spawned a new session.
    ///
    /// Seeds a zero baseline so the first usage notification for `session_id`
    /// produces `delta_reliable: true` (turn delta == cumulative from zero).
    /// Must be called only when buzz-acp created the session via `session/new`;
    /// never when attaching to a pre-existing session.
    pub(crate) fn notify_session_spawned(&mut self, session_id: &str) {
        self.goose_usage.seed_zero_baseline(session_id);
        self.standard_usage.seed_zero_baseline(session_id);
    }

    /// Install a per-turn steer request channel for goose-native
    /// non-cancelling mid-turn delivery.
    ///
    /// Called by the dispatch path immediately before
    /// [`session_prompt_with_idle_timeout`] for all prompt tasks.
    /// The matching `Sender` is stored in `TaskMeta.steer_tx` for the
    /// main loop's mode-gate fork to drive.
    ///
    /// Panics if a receiver is already installed — there is exactly one
    /// turn per `AcpClient` at a time, and stacking receivers would
    /// silently misroute steer requests across turns. The previous
    /// turn's receiver must have been consumed by the read loop and
    /// dropped at scope exit before the next turn dispatches.
    pub fn install_steer_rx(&mut self, rx: tokio::sync::mpsc::Receiver<crate::pool::SteerRequest>) {
        assert!(
            self.steer_rx.is_none(),
            "install_steer_rx: previous turn's receiver was not consumed — \
             stacking receivers would misroute steer requests across turns"
        );
        self.steer_rx = Some(rx);
    }

    /// Clear any installed steer receiver without consuming it.
    ///
    /// Called by `send_prompt_result` on every exit path of `run_prompt_task`
    /// so that `install_steer_rx`'s `is_none()` invariant holds for the next
    /// dispatch even when the turn ended before the read loop ran `take()`.
    /// Idempotent — safe to call when `steer_rx` is already `None`.
    pub fn clear_steer_rx(&mut self) {
        self.steer_rx = None;
    }

    /// Returns `true` if no steer receiver is currently installed.
    ///
    /// Test-only: used by `pool` tests to assert the post-return invariant
    /// without exposing the private field directly.
    #[cfg(test)]
    pub fn steer_rx_is_none(&self) -> bool {
        self.steer_rx.is_none()
    }

    /// Cancel a turn cleanly, handling any pending permission request first.
    ///
    /// Steps:
    /// 1. If there is a pending `session/request_permission` that hasn't been
    ///    responded to yet, respond with `outcome: "cancelled"`.
    /// 2. Send `session/cancel` notification (no id).
    /// 3. Continue reading until the `session/prompt` response arrives with `stopReason: "cancelled"`.
    ///
    /// Returns the final [`StopReason`] (almost always [`StopReason::Cancelled`]).
    pub async fn cancel_with_cleanup(
        &mut self,
        session_id: &str,
        _idle_timeout: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        // Inherit the hard deadline from the timed-out turn so the drain loop
        // doesn't start a fresh timer (prevents double-jeopardy). If the original
        // deadline is already expired or near-expired, grant a 30s floor so the
        // cancel notification has time to propagate and the agent can respond.
        let stored_deadline = self.current_hard_deadline.take();
        let min_cleanup_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let hard_deadline = match stored_deadline {
            Some(d) if d > min_cleanup_deadline => d,
            Some(_) => {
                tracing::debug!(
                    "original hard deadline expired or near-expired — using 30s cleanup grace"
                );
                min_cleanup_deadline
            }
            None => {
                tracing::warn!(
                    "cancel_with_cleanup called without current_hard_deadline — using 30s fallback"
                );
                min_cleanup_deadline
            }
        };

        self.cancel_with_cleanup_until(session_id, hard_deadline)
            .await
    }

    /// Cancel a user-interrupted turn with a bounded grace window.
    ///
    /// Some ACP servers currently keep streaming after `session/cancel`. For an
    /// explicit Stop button, waiting until the original turn deadline can make
    /// cancellation look broken. This variant gives the agent a short chance to
    /// acknowledge cancellation, then returns a timeout so the caller can respawn
    /// the agent process and actually stop the work.
    ///
    /// The `grace` window is a cleanup deadline, not the turn's real max-turn
    /// wall clock — a bounded drain that expires maps to
    /// [`AcpError::CancelDrainTimeout`], never [`AcpError::HardTimeout`], so
    /// callers can distinguish "agent didn't stop in time" from a genuine
    /// configured hard-cap breach.
    pub async fn cancel_with_cleanup_grace(
        &mut self,
        session_id: &str,
        grace: std::time::Duration,
    ) -> Result<StopReason, AcpError> {
        let _ = self.current_hard_deadline.take();
        let hard_deadline = tokio::time::Instant::now() + grace;
        match self
            .cancel_with_cleanup_until(session_id, hard_deadline)
            .await
        {
            Err(AcpError::HardTimeout { .. }) => Err(AcpError::CancelDrainTimeout(grace)),
            other => other,
        }
    }

    async fn cancel_with_cleanup_until(
        &mut self,
        session_id: &str,
        hard_deadline: tokio::time::Instant,
    ) -> Result<StopReason, AcpError> {
        // Validate precondition before any side effects — fail fast if there's
        // no in-flight prompt (prevents writing permission responses or cancel
        // notifications to the agent when no prompt is active).
        let prompt_id = self.last_prompt_id.take().ok_or_else(|| {
            AcpError::Protocol("cancel_with_cleanup called with no in-flight prompt".into())
        })?;

        // Step 1: respond to any pending permission request with "cancelled",
        // but only if we haven't already responded (guards against double-response race).
        if let Some(perm_id) = self.pending_permission_id.clone() {
            if !self.permission_responded {
                let response = permission_response_cancelled(&perm_id);
                self.write_ndjson(&response).await?;
                tracing::debug!(
                    target: "acp::cancel",
                    "responded cancelled to pending permission id={perm_id}"
                );
            }
            self.pending_permission_id = None;
            self.permission_responded = false;
        }

        // Step 2: send session/cancel notification (no id)
        self.session_cancel(session_id).await?;
        tracing::info!(target: "acp::cancel", "sent session/cancel for {session_id}");
        // Use a fixed 30s idle timeout during cleanup — the cancel notification
        // needs time to propagate and the agent may go silent while winding down.
        // The separate hard_deadline bounds agents that keep producing output
        // but ignore cancellation.
        let cleanup_idle = std::time::Duration::from_secs(30);
        let remaining = hard_deadline
            .checked_duration_since(tokio::time::Instant::now())
            .unwrap_or_default();
        let result = self
            .read_until_response_with_idle_timeout(
                session_id,
                prompt_id,
                cleanup_idle,
                hard_deadline,
                remaining,
            )
            .await;
        self.active_prompt_session_id = None;
        self.finalize_prompt_result(session_id, result, false)
    }

    /// Resolve a `session/prompt` or cancel-drain result into a [`StopReason`],
    /// ensuring an already-observed silent model downgrade is not masked by a
    /// generic terminal JSON-RPC `AgentError`, while preserving genuine
    /// `StopReason::Cancelled` precedence and transport-error respawn semantics.
    fn finalize_prompt_result(
        &mut self,
        session_id: &str,
        result: Result<serde_json::Value, AcpError>,
        preserve_downgrade_on_timeout: bool,
    ) -> Result<StopReason, AcpError> {
        match result {
            Ok(val) => self.parse_prompt_response(session_id, &val),
            Err(err @ AcpError::AgentError { .. }) => {
                if let Some((requested, served)) = self.turn_model_downgrade.take() {
                    return Err(AcpError::ModelDowngrade { requested, served });
                }
                if let Some(downgrade) = self
                    .agy_last_message
                    .as_ref()
                    .and_then(|m| agy_downgrade_error(&m.tail))
                {
                    return Err(downgrade);
                }
                Err(err)
            }
            Err(err @ (AcpError::IdleTimeout(_) | AcpError::HardTimeout { .. }))
                if preserve_downgrade_on_timeout =>
            {
                Err(err)
            }
            Err(err) => {
                self.turn_model_downgrade = None;
                Err(err)
            }
        }
    }

    /// Serialize `value` as a single NDJSON line and flush to the agent's stdin.
    ///
    /// Bounded by a 30-second write timeout. If the agent stops reading stdin
    /// (e.g., it's stuck or dead), the write would otherwise block forever.
    async fn write_ndjson(&mut self, value: &serde_json::Value) -> Result<(), AcpError> {
        const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let line = serde_json::to_string(value)?;
        tokio::time::timeout(
            WRITE_TIMEOUT,
            frame_writer::write_frame(&mut self.stdin, line.as_bytes()),
        )
        .await
        .map_err(|_| AcpError::WriteTimeout(WRITE_TIMEOUT))?
        .map_err(AcpError::Io)?;
        self.observe("acp_write", value);
        Ok(())
    }

    /// Default timeout for non-prompt RPCs (initialize, session/new, etc.).
    const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Send a JSON-RPC request and wait for the matching response.
    ///
    /// Assigns the next available id, writes the NDJSON line to stdin,
    /// then calls [`read_until_response`](Self::read_until_response).
    ///
    /// The write phase is bounded by `WRITE_TIMEOUT` (30s) and the read phase
    /// by `REQUEST_TIMEOUT` (60s), so worst-case wall clock is ~90s. Non-prompt
    /// RPCs like `initialize` and `session/new` should complete in seconds;
    /// if they don't, the agent is likely stuck and we must not block forever.
    async fn send_request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, AcpError> {
        let id = self.next_id;
        self.next_id += 1;

        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if tracing::enabled!(target: "acp::wire", tracing::Level::DEBUG) {
            tracing::debug!(target: "acp::wire", "→ {}", &serde_json::to_string(&msg).unwrap_or_default());
        }

        // Wrap write + read in a single timeout so a hung agent can't block forever.
        // We cannot use an async block that borrows `self` mutably across two awaits
        // inside timeout(), so we sequence them with early-return on timeout.
        let timeout = Self::REQUEST_TIMEOUT;
        let write_result = tokio::time::timeout(timeout, self.write_ndjson(&msg)).await;
        // Free potentially large request DOM (e.g. session/new system prompt) before reading.
        drop(msg);
        match write_result {
            Ok(result) => result?,
            Err(_) => return Err(AcpError::Timeout(timeout)),
        }

        match tokio::time::timeout(timeout, self.read_until_response(id)).await {
            Ok(result) => result,
            Err(_) => Err(AcpError::Timeout(timeout)),
        }
    }

    /// Drain any buffered lines from the agent's stdout without blocking.
    ///
    /// After a [`AcpError::Timeout`] from [`send_request`], the agent may
    /// eventually send the late response. That stale message will sit in the
    /// `BufReader` buffer and be silently skipped by the next `read_until_response`
    /// call (ID mismatch). However, if the caller wants a clean slate — e.g.
    /// before retrying the same method — they can call this to consume any
    /// buffered data with a short deadline.
    ///
    /// This is a best-effort drain: it reads until the buffer is empty or
    /// `drain_timeout` elapses, whichever comes first. Errors are ignored.
    #[allow(dead_code)] // Scaffolding for future model-switch timeout cleanup; not yet wired.
    pub async fn drain_stale_responses(&mut self, drain_timeout: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + drain_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let read_result = tokio::time::timeout(remaining, self.reader.next()).await;
            match read_result {
                // Timeout or stream ended — buffer is empty or agent exited.
                Err(_) | Ok(None) => break,
                Ok(Some(Ok(_))) => {
                    // Consumed one buffered line; loop to drain more.
                    tracing::debug!(target: "acp::wire", "drained stale buffered line");
                }
                Ok(Some(Err(_))) => break,
            }
        }
    }

    /// Send a JSON-RPC **notification** — no `id` field, no response expected.
    ///
    /// Used for `session/cancel`. The absence of `id` is the JSON-RPC 2.0
    /// distinguisher between requests and notifications.
    async fn send_notification(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), AcpError> {
        // Notifications deliberately have NO "id" field.
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        if tracing::enabled!(target: "acp::wire", tracing::Level::DEBUG) {
            tracing::debug!(target: "acp::wire", "→ (notification) {}", &serde_json::to_string(&msg).unwrap_or_default());
        }
        self.write_ndjson(&msg).await?;
        Ok(())
    }

    /// Core message loop: read NDJSON lines until we get a response matching `expected_id`.
    ///
    /// While waiting, handles:
    /// - `session/update` notifications → logged via tracing
    /// - `session/request_permission` requests → auto-approved with `allow_once`
    /// - Any other messages → debug-logged and ignored; if they carry an `id`
    ///   (i.e. they are requests, not notifications), a JSON-RPC -32601 error is sent.
    ///
    /// Compares the incoming `id` field as a `serde_json::Value` against
    /// `json!(expected_id)` so that both numeric and string IDs work correctly.
    async fn read_until_response(
        &mut self,
        expected_id: u64,
    ) -> Result<serde_json::Value, AcpError> {
        loop {
            // LinesCodec::new_with_max_length enforces MAX_LINE_SIZE at the
            // read level — the buffer never grows beyond the limit, preventing
            // OOM from rogue agents writing infinite non-newline bytes.
            let line = match self.reader.next().await {
                None => return Err(AcpError::AgentExited),
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    return Err(AcpError::Protocol(
                        "agent stdout line exceeded 10MB limit".into(),
                    ));
                }
                Some(Err(e)) => {
                    return Err(AcpError::Io(std::io::Error::other(e)));
                }
                Some(Ok(line)) => line,
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // Only log and reset idle after we have a valid non-empty line.
            tracing::debug!(target: "acp::wire", "← {trimmed}");

            let msg: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    self.observe_lazy("acp_parse_error", || {
                        serde_json::json!({
                            "line": trimmed,
                            "error": e.to_string(),
                        })
                    });
                    tracing::warn!(
                        target: "acp::wire",
                        "failed to parse line as JSON: {e} — skipping"
                    );
                    continue;
                }
            };
            self.observe("acp_read", &msg);

            // Check if this is a response to our expected request (has matching id
            // AND no `method` field — a `method` field means it's an agent-initiated
            // request, not a response, even if the id happens to match).
            if let Some(id) = msg.get("id") {
                if *id == serde_json::json!(expected_id) && msg.get("method").is_none() {
                    if let Some(error) = msg.get("error") {
                        return Err(agent_error_from_json(error));
                    }
                    return Ok(msg["result"].clone());
                }
            }

            // Dispatch by method name (notifications and agent-initiated requests).
            if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                match method {
                    "session/update" => {
                        let _ = self.handle_session_update(&msg);
                    }
                    "_goose/unstable/session/update" => {
                        self.handle_goose_usage_update(&msg);
                    }
                    "session/request_permission" => {
                        self.handle_permission_request(&msg).await?;
                    }
                    other => {
                        // If the unknown message has an id, it's a request expecting a reply.
                        // Silence would cause the agent to hang waiting for a response.
                        // Send a JSON-RPC -32601 "Method not found" error.
                        if msg.get("id").is_some() {
                            let err_resp = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "error": {"code": -32601, "message": format!("Method not found: {other}")}
                            });
                            // Surface write failures — a broken pipe means the
                            // agent process is dead and continuing would hang.
                            self.write_ndjson(&err_resp).await?;
                        }
                        tracing::debug!(target: "acp::wire", "ignoring unknown method: {other}");
                    }
                }
            }
        }
    }

    /// Idle-aware message loop: like [`read_until_response`] but resets an idle
    /// deadline on every stdout line. Fires [`AcpError::IdleTimeout`] on silence
    /// or [`AcpError::HardTimeout`] on absolute wall-clock cap.
    ///
    /// `hard_deadline` is an absolute `Instant` (pre-computed by the caller) so
    /// that `cancel_with_cleanup` can inherit the remaining budget from the
    /// original turn rather than starting a fresh timer.
    /// Read agent messages until the response with `expected_id` arrives, or
    /// either of two timeouts fires. Returns `Result<value, IdleTimeout |
    /// HardTimeout | other>`.
    ///
    /// - `idle_timeout`: silent-agent guard, **reset on every line of valid
    ///   JSON** (and explicitly on `session/update` notifications).
    /// - `hard_deadline`: absolute wall-clock cap on the whole call, passed
    ///   in so that `cancel_with_cleanup` can inherit the remaining budget
    ///   from the original turn rather than starting a fresh timer.
    ///
    /// While reading, the loop interleaves goose-native non-cancelling steer
    /// requests via `tokio::select!`. The select uses `biased` for
    /// reader-first throughput, with a pre-select deadline check at the top
    /// of every loop iteration so a continuously-ready reader arm cannot
    /// starve the hard deadline (Max's review gate). The steer arm is
    /// guarded by `pending_steer.is_none()` so at most one steer is in
    /// flight at a time; a successful steer response is routed to the
    /// caller's oneshot ack instead of being returned as the prompt result.
    ///
    /// `session_id` is threaded in lexically by callers so the goose-native
    /// steer arm can complete `sessionId` in the steer JSON-RPC params at
    /// write time without needing access to outer state. See
    /// [`crate::pool::SteerRequest`] for why params are built here and not
    /// in the main loop.
    async fn read_until_response_with_idle_timeout(
        &mut self,
        session_id: &str,
        expected_id: u64,
        idle_timeout: std::time::Duration,
        hard_deadline: tokio::time::Instant,
        max_duration: std::time::Duration,
    ) -> Result<serde_json::Value, AcpError> {
        use tokio::time::Instant;

        // Take the per-turn steer receiver into a local so it can be
        // borrowed independently of `self.reader` inside `select!`.
        // Dropped at scope exit (return paths drain `pending_steer` first
        // so the ack_tx oneshot is never leaked silently).
        let mut steer_rx = self.steer_rx.take();

        // Tracks the in-flight steer write: `(request_id, transport, ack_tx)`.
        // While `Some`, the steer arm is gated off so we don't stack writes,
        // and a response matching `id` is routed to the ack_tx instead
        // of being treated as the prompt result. `transport` records which
        // method was written so the response arm decodes the result shape
        // that method actually returns. Drained on every return path with
        // `PromptCompletedNeutral` so callers are never left hanging.
        let mut pending_steer: Option<(
            u64,
            SteerTransport,
            tokio::sync::oneshot::Sender<crate::pool::SteerAck>,
        )> = None;

        let now = Instant::now();
        let mut idle_deadline = now + idle_timeout;
        let mut hard_deadline = hard_deadline;
        let mut last_activity_at = now;

        loop {
            // Determine which deadline fires first BEFORE sleeping — this is
            // the classification we'll use on timeout, immune to scheduler jitter.
            let idle_fires_first = idle_deadline < hard_deadline;
            let next_deadline = if idle_fires_first {
                idle_deadline
            } else {
                hard_deadline
            };

            // Pre-select deadline check — required by Max's review. Under
            // `biased`, a continuously-ready reader arm wins every poll and
            // `sleep_until(next_deadline)` is never reached, silently
            // defeating the hard-deadline guarantee for agents that keep
            // producing output (see `acp.rs:608` for why the hard deadline
            // exists). Check the classified deadline here so a steady-
            // stream agent is still bounded.
            if Instant::now() >= next_deadline {
                if let Some((_, _, ack_tx)) = pending_steer.take() {
                    // Prompt is timing out — release the withheld event via
                    // PromptCompletedNeutral (no fallback signal: there is
                    // no in-flight turn to signal once we return, and
                    // normal dispatch handles redelivery).
                    let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                }
                if idle_fires_first {
                    tracing::warn!("idle timeout ({idle_timeout:?}) — no agent activity");
                    return Err(AcpError::IdleTimeout(idle_timeout));
                } else {
                    let silence = Instant::now().saturating_duration_since(last_activity_at);
                    tracing::warn!("hard turn timeout exceeded (silence {silence:?})");
                    return Err(AcpError::HardTimeout { silence });
                }
            }

            // LinesCodec::new_with_max_length enforces MAX_LINE_SIZE at the
            // read level — the buffer never grows beyond the limit.
            let read_result = tokio::select! {
                biased;
                read_result = self.reader.next() => Some(read_result),
                // Steer arm: gated off whenever a steer write is already in
                // flight so we don't stack two writes against the same
                // process. The `async { steer_rx.as_mut()?.recv().await }`
                // wrapper produces `None` when no receiver is installed,
                // which mismatches the `Some(req)` pattern and disables the
                // branch for that iteration (no busy loop). Cancel-safe:
                // `mpsc::Receiver::recv` does not lose messages on drop.
                Some(req) = async {
                    match steer_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => None,
                    }
                }, if pending_steer.is_none() => {
                    // Selected: choose the steer transport and build its
                    // params at write time using the lexical `session_id`
                    // and the freshest `active_run_id`.
                    //
                    // `active_run_id` is updated by `session/update`
                    // notifications inside this very loop; reading it here
                    // (rather than snapshotting at dispatch) guarantees the
                    // value matches what goose's run-id check will compare
                    // against.
                    //
                    // Transport precedence:
                    //   Some(run_id)              → GOOSE_STEER_METHOD. goose
                    //     wins whenever a run id exists: `expectedRunId` is
                    //     strictly more precise about *which* run is steered.
                    //   None + steering_supported → ACP_STEER_METHOD, the
                    //     cross-adapter extension (claude-agent-acp,
                    //     codex-acp), which takes no run id.
                    //   None + !steering_supported → write nothing and ack
                    //     `ExpectedRunIdMissing`; the main loop maps this to
                    //     the universal cancel+merge `Steer` fallback.
                    //
                    // The capability flag is the ONLY gate on writing
                    // ACP_STEER_METHOD. Probing an unknown method is unsafe:
                    // codex-acp answers unrecognized extension methods with
                    // `{}` — a JSON-RPC success — which would be read as a
                    // delivered steer and silently drop the user's message.
                    let prompt_block_refs: Vec<&str> =
                        req.prompt_blocks.iter().map(String::as_str).collect();
                    let selected = match (&self.active_run_id, self.steering_supported) {
                        (Some(run_id), _) => Some((
                            SteerTransport::Goose,
                            GOOSE_STEER_METHOD,
                            build_goose_steer_params(session_id, run_id, &prompt_block_refs),
                        )),
                        (None, true) => Some((
                            SteerTransport::AcpExtension,
                            ACP_STEER_METHOD,
                            build_acp_steer_params(session_id, &prompt_block_refs),
                        )),
                        (None, false) => None,
                    };
                    match selected {
                        None => {
                            tracing::warn!(
                                "steer: no active_run_id and agent did not advertise \
                                 {ACP_STEER_METHOD} — falling back to cancel+merge"
                            );
                            let _ = req.ack_tx.send(crate::pool::SteerAck::Err(
                                crate::pool::SteerError::ExpectedRunIdMissing,
                            ));
                        }
                        Some((transport, method, params)) => {
                            let id = self.next_id;
                            self.next_id += 1;
                            let msg = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "method": method,
                                "params": params,
                            });
                            if tracing::enabled!(target: "acp::wire", tracing::Level::DEBUG) {
                                tracing::debug!(
                                    target: "acp::wire",
                                    "→ {}",
                                    serde_json::to_string(&msg).unwrap_or_default()
                                );
                            }
                            let write_result = self.write_ndjson(&msg).await;
                            drop(msg);
                            match write_result {
                                Ok(()) => {
                                    pending_steer = Some((id, transport, req.ack_tx));
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "steer write failed ({method}): {e} — releasing withheld event"
                                    );
                                    let _ = req.ack_tx.send(crate::pool::SteerAck::Err(
                                        crate::pool::SteerError::Transport(e.to_string()),
                                    ));
                                }
                            }
                        }
                    }
                    // Loop back to the next iteration without consuming a
                    // reader line; we'll wait for either the prompt
                    // response or the steer response next.
                    None
                }
                _ = tokio::time::sleep_until(next_deadline) => {
                    // The pre-select check at the top of the next iteration
                    // would catch this anyway, but firing the deadline arm
                    // here makes the wakeup immediate (no extra reader poll
                    // round-trip when stdout is idle).
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    if idle_fires_first {
                        tracing::warn!("idle timeout ({idle_timeout:?}) — no agent activity");
                        return Err(AcpError::IdleTimeout(idle_timeout));
                    } else {
                        let silence = Instant::now().saturating_duration_since(last_activity_at);
                        tracing::warn!("hard turn timeout exceeded (silence {silence:?})");
                        return Err(AcpError::HardTimeout { silence });
                    }
                }
            };

            // Steer arm fired (or the select selected nothing read-side this
            // iteration): no reader frame to process, loop to re-evaluate
            // deadlines and arm the next select.
            let read_result = match read_result {
                Some(r) => r,
                None => continue,
            };

            match read_result {
                None => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::AgentExited);
                }
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::Protocol(
                        "agent stdout line exceeded 10MB limit".into(),
                    ));
                }
                Some(Err(e)) => {
                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                        let _ = ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                    }
                    return Err(AcpError::Io(std::io::Error::other(e)));
                }
                Some(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    tracing::debug!(target: "acp::wire", "← {trimmed}");

                    let msg: serde_json::Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            self.observe_lazy("acp_parse_error", || {
                                serde_json::json!({
                                    "line": trimmed,
                                    "error": e.to_string(),
                                })
                            });
                            tracing::warn!(
                                target: "acp::wire",
                                "failed to parse line as JSON: {e} — skipping"
                            );
                            continue;
                        }
                    };
                    self.observe("acp_read", &msg);

                    let activity_now = Instant::now();
                    idle_deadline = activity_now + idle_timeout;
                    last_activity_at = activity_now;

                    // Steer response routing must come BEFORE the prompt
                    // response check: a steer response is a regular
                    // JSON-RPC response (id + result/error, no method),
                    // so the matcher must disambiguate by id. Both checks
                    // share the `no method` guard.
                    if let Some(id) = msg.get("id") {
                        if msg.get("method").is_none() {
                            if let Some((steer_id, _, _)) = pending_steer.as_ref() {
                                if *id == serde_json::json!(*steer_id) {
                                    // Take the ack_tx out and route the
                                    // response. We do not return — keep
                                    // reading until the prompt response
                                    // arrives.
                                    let (_, transport, ack_tx) =
                                        pending_steer.take().expect("just checked");
                                    let ack = if let Some(error) = msg.get("error") {
                                        let code = error
                                            .get("code")
                                            .and_then(|c| c.as_i64())
                                            .unwrap_or(-1);
                                        let message = error.to_string();
                                        crate::pool::SteerAck::Err(
                                            crate::pool::SteerError::AgentError { code, message },
                                        )
                                    } else {
                                        // Success result. Whether it counts as
                                        // a delivered steer — and whether the
                                        // turn Buzz awaits is still running —
                                        // depends on the transport.
                                        let outcome = match transport {
                                            // goose returns no outcome field;
                                            // a success response means the
                                            // steer landed in the live run.
                                            SteerTransport::Goose => Some(STEER_OUTCOME_INJECTED),
                                            // The outcome must be positively
                                            // recognized. An unknown or absent
                                            // value (codex-acp answers
                                            // unrecognized ext methods with a
                                            // bare `{}`) is a rejection, never
                                            // a delivery — treating it as
                                            // success would drop the event.
                                            SteerTransport::AcpExtension => msg
                                                .pointer("/result/outcome")
                                                .and_then(|v| v.as_str())
                                                .filter(|o| {
                                                    *o == STEER_OUTCOME_INJECTED
                                                        || *o == STEER_OUTCOME_STARTED_NEW_TURN
                                                }),
                                        };
                                        match outcome {
                                            Some(STEER_OUTCOME_STARTED_NEW_TURN) => {
                                                // Delivered, but into a NEW
                                                // turn: the one this read loop
                                                // is awaiting had already
                                                // finished. Renewing the hard
                                                // deadline here would extend
                                                // the clock on a settled turn,
                                                // so leave it alone and let the
                                                // prompt response land on its
                                                // original budget.
                                                tracing::info!(
                                                    "steer accepted as {STEER_OUTCOME_STARTED_NEW_TURN}: \
                                                     awaited turn had ended — hard deadline not renewed"
                                                );
                                                crate::pool::SteerAck::Success {
                                                    session_id: session_id.to_owned(),
                                                }
                                            }
                                            Some(_) => {
                                                let renew_now = Instant::now();
                                                let new_deadline = renew_now + max_duration;
                                                if new_deadline > hard_deadline {
                                                    hard_deadline = new_deadline;
                                                    self.current_hard_deadline = Some(new_deadline);
                                                    tracing::info!(
                                                        "steer success: renewed hard deadline ({max_duration:?} from now)"
                                                    );
                                                }
                                                crate::pool::SteerAck::Success {
                                                    session_id: session_id.to_owned(),
                                                }
                                            }
                                            None => {
                                                // Report the raw string when
                                                // there is one, so logs read
                                                // `failed` not `"failed"`;
                                                // fall back to the JSON for a
                                                // non-string value.
                                                let reported = match msg.pointer("/result/outcome")
                                                {
                                                    None => "<absent>".to_string(),
                                                    Some(serde_json::Value::String(s)) => s.clone(),
                                                    Some(other) => other.to_string(),
                                                };
                                                tracing::warn!(
                                                    "steer rejected: {ACP_STEER_METHOD} returned \
                                                     unrecognized outcome {reported} — releasing \
                                                     withheld event for cancel+merge"
                                                );
                                                crate::pool::SteerAck::Err(
                                                    crate::pool::SteerError::OutcomeRejected {
                                                        outcome: reported,
                                                    },
                                                )
                                            }
                                        }
                                    };
                                    let _ = ack_tx.send(ack);
                                    continue;
                                }
                            }
                            if *id == serde_json::json!(expected_id) {
                                if let Some(error) = msg.get("error") {
                                    if let Some((_, _, ack_tx)) = pending_steer.take() {
                                        let _ = ack_tx
                                            .send(crate::pool::SteerAck::PromptCompletedNeutral);
                                    }
                                    return Err(agent_error_from_json(error));
                                }
                                if let Some((_, _, ack_tx)) = pending_steer.take() {
                                    let _ =
                                        ack_tx.send(crate::pool::SteerAck::PromptCompletedNeutral);
                                }
                                return Ok(msg["result"].clone());
                            }
                        }
                    }

                    // Dispatch notifications and agent-initiated requests.
                    if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                        match method {
                            "session/update" => {
                                if self.handle_session_update(&msg) {
                                    let activity_now = Instant::now();
                                    idle_deadline = activity_now + idle_timeout;
                                    last_activity_at = activity_now;
                                    tracing::debug!("idle clock reset: tool call started");
                                }
                            }
                            "_goose/unstable/session/update" => {
                                self.handle_goose_usage_update(&msg);
                            }
                            "session/request_permission" => {
                                self.handle_permission_request(&msg).await?;
                            }
                            other => {
                                // If the unknown message has an id, it's a request expecting a reply.
                                // Silence would cause the agent to hang waiting for a response.
                                // Send a JSON-RPC -32601 "Method not found" error.
                                if msg.get("id").is_some() {
                                    let err_resp = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "error": {"code": -32601, "message": format!("Method not found: {other}")}
                                    });
                                    // Surface write failures — a broken pipe means the
                                    // agent process is dead and continuing would hang.
                                    self.write_ndjson(&err_resp).await?;
                                }
                                tracing::debug!(target: "acp::wire", "ignoring unknown method: {other}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Log a `session/update` notification via tracing.
    ///
    /// The discriminator field is `sessionUpdate` (not `type`) per the ACP schema.
    /// Returns `true` if the update indicates a tool call started, signaling that
    /// the idle clock should be explicitly reset (the agent will be silent while
    /// the tool executes).
    ///
    /// Takes `&mut self` (not `&self`) because some updates carry agent state
    /// the client must observe — notably goose's `session_info_update` with
    /// `_meta.goose.activeRunId`, which seeds [`active_run_id`](Self::active_run_id)
    /// so the steer arm can target `_goose/unstable/session/steer` at the
    /// correct run. Agents that never emit it (claude-agent-acp, codex-acp)
    /// leave it `None` and are steered via `_session/steering` instead, which
    /// needs no run id.
    fn handle_session_update(&mut self, msg: &serde_json::Value) -> bool {
        let msg_session_id = msg
            .pointer("/params/sessionId")
            .and_then(serde_json::Value::as_str);
        // Gate ALL turn-scoped mutations when a prompt is active and the update
        // explicitly carries a different sessionId (late/cross-session traffic).
        // Retain missing-ID compatibility (`None`) and direct unit-test calls
        // when no prompt session is active (`active_prompt_session_id` is `None`).
        if let (Some(update_sid), Some(active_sid)) =
            (msg_session_id, self.active_prompt_session_id.as_deref())
        {
            if update_sid != active_sid {
                tracing::debug!(
                    target: "acp::update",
                    %update_sid,
                    %active_sid,
                    "ignoring session/update for inactive session"
                );
                return false;
            }
        }
        let update = &msg["params"]["update"];
        let update_type = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        if !is_session_metadata_update(update_type) {
            self.turn_started = true;
        }
        self.observe_update_model_drift(msg_session_id, update, update_type);

        match update_type {
            "agent_message_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    tracing::info!(target: "acp::stream", "{text}");
                    let room = TURN_TEXT_CHARS.saturating_sub(self.turn_text.chars().count());
                    self.turn_text.extend(text.chars().take(room));
                    if let Some(message) = self.agy_last_message.as_mut() {
                        message.push(update["messageId"].as_str(), text);
                    }
                }
                false
            }
            "tool_call" => {
                let title = update
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let kind = update
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                tracing::info!(target: "acp::tool", "tool_call: {title} ({kind})");
                true
            }
            "tool_call_update" => {
                let tool_id = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                tracing::info!(target: "acp::tool", "tool_call_update: {tool_id} → {status}");
                false
            }
            "plan" => {
                tracing::info!(target: "acp::plan", "plan update received");
                false
            }
            "agent_thought_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    tracing::debug!(target: "acp::thought", "{text}");
                }
                false
            }
            "available_commands_update" => {
                // Advertised slash commands (ACP slash-commands extension).
                // Logged for observability; UI surfacing is a follow-up.
                let names: Vec<&str> = update["availableCommands"]
                    .as_array()
                    .map(|cmds| cmds.iter().filter_map(|c| c["name"].as_str()).collect())
                    .unwrap_or_default();
                tracing::info!(
                    target: "acp::update",
                    "available_commands_update: {} commands [{}]",
                    names.len(),
                    names.join(", ")
                );
                false
            }
            "session_info_update" => {
                // Both goose and buzz-agent emit `session_info_update` with
                // `_meta.goose.activeRunId`: the id of the currently-active
                // prompt run, or `null` when the run has cleared. Other agents
                // don't emit this field; for them `active_run_id` stays `None`
                // and steer callers will fall back to cancel+merge.
                //
                // Per the ACP `SessionInfoUpdate` schema, `_meta` is a field
                // on the update object itself — nested inside `update`, not
                // alongside it at the params level. Goose and buzz-agent both
                // emit it at `params.update._meta.goose.activeRunId`.
                let meta = msg["params"]["update"]
                    .get("_meta")
                    .and_then(|m| m.get("goose"));
                if let Some(goose_meta) = meta {
                    match goose_meta.get("activeRunId") {
                        Some(serde_json::Value::String(run_id)) => {
                            tracing::debug!(
                                target: "acp::update",
                                "session_info_update: activeRunId={run_id}"
                            );
                            self.active_run_id = Some(run_id.clone());
                        }
                        Some(serde_json::Value::Null) => {
                            tracing::debug!(
                                target: "acp::update",
                                "session_info_update: activeRunId cleared"
                            );
                            self.active_run_id = None;
                        }
                        // Missing or non-string/null — leave state untouched.
                        _ => {}
                    }
                }
                false
            }
            "usage_update" => {
                self.handle_standard_usage_update(msg);
                false
            }
            "keepalive" => false,
            other => {
                tracing::debug!(target: "acp::update", "session/update: {other}");
                false
            }
        }
    }

    /// Record the standard ACP cumulative cost notification when emitted by
    /// Claude. Unlike Goose's payload, `used`/`size` are context occupancy and
    /// are intentionally not mapped to token accounting.
    fn handle_standard_usage_update(&mut self, msg: &serde_json::Value) {
        if self.standard_adapter != Some(StandardAdapterKind::Claude) {
            return;
        }
        let session_id = match msg
            .pointer("/params/sessionId")
            .and_then(serde_json::Value::as_str)
        {
            Some(session_id) => session_id,
            None => return,
        };
        let cost = match msg
            .pointer("/params/update/cost/amount")
            .and_then(serde_json::Value::as_f64)
        {
            Some(cost) => cost,
            None => return,
        };
        self.standard_usage.record_cost(session_id, cost);
    }

    /// Parse a `_goose/unstable/session/update` notification and record the
    /// usage snapshot in the per-session tracker.
    ///
    /// Silently ignores malformed or non-`usage_update` variants — the
    /// notification is best-effort observability data, not a protocol
    /// requirement. Failures are logged at debug level.
    fn handle_goose_usage_update(&mut self, msg: &serde_json::Value) {
        use crate::usage::{GooseSessionUpdateNotification, GooseSessionUpdateVariant};
        let params = match msg.get("params") {
            Some(p) => p,
            None => {
                tracing::debug!(
                    target: "acp::usage",
                    "_goose/unstable/session/update: missing params"
                );
                return;
            }
        };
        use serde::Deserialize;
        match GooseSessionUpdateNotification::deserialize(params) {
            Ok(notif) => {
                if let GooseSessionUpdateVariant::UsageUpdate(payload) = &notif.update {
                    tracing::debug!(
                        target: "acp::usage",
                        session_id = %notif.session_id,
                        input = ?payload.accumulated_input_tokens,
                        output = ?payload.accumulated_output_tokens,
                        // A subset of `input`, logged so downstream accounting can
                        // price it at the provider's cached rate. Always emitted,
                        // including as 0, so a parser can tell "no cache hits"
                        // apart from "this build predates the field".
                        cached = payload.accumulated_cached_input_tokens,
                        "goose usage update"
                    );
                    self.goose_usage.record(&notif.session_id, payload);
                }
            }
            Err(e) => {
                tracing::debug!(
                    target: "acp::usage",
                    "_goose/unstable/session/update: deserialization error: {e}"
                );
            }
        }
    }

    /// Set the active permission mode enforced by `handle_permission_request`.
    pub fn set_permission_mode(&mut self, mode: crate::config::PermissionMode) {
        self.permission_mode = mode;
    }

    /// Handle a `session/request_permission` request from the agent.
    ///
    /// For autonomous modes (`Default`, `AgentFullAccess`, `Auto`,
    /// `BypassPermissions`), selects `allow_once` (falling back to `reject_once`).
    /// For restrictive modes (`AcceptEdits`, `DontAsk`, `Plan`), fails closed by
    /// selecting `reject_once` (or `cancelled` when absent) rather than
    /// unconditionally auto-approving.
    ///
    /// **Critical:** Never hardcode `optionId` — always find it dynamically by `kind`.
    ///
    /// The request `id` is stored as `serde_json::Value` to support both numeric
    /// and string IDs per JSON-RPC 2.0.
    async fn handle_permission_request(&mut self, msg: &serde_json::Value) -> Result<(), AcpError> {
        // Extract id as a Value — JSON-RPC 2.0 allows both numeric and string IDs.
        let id = msg
            .get("id")
            .cloned()
            .ok_or_else(|| AcpError::Protocol("permission request missing id".into()))?;

        // Store pending permission id so cancel_with_cleanup can respond to it.
        self.pending_permission_id = Some(id.clone());
        // Mark as not yet responded — guards against double-response race.
        self.permission_responded = false;

        let options = msg["params"]["options"]
            .as_array()
            .ok_or_else(|| AcpError::Protocol("permission request missing options".into()))?;

        tracing::debug!(
            target: "acp::permission",
            "session/request_permission id={id}, {} options (mode={})",
            options.len(),
            self.permission_mode
        );

        let response = if self.permission_mode.is_restrictive() {
            let reject = options
                .iter()
                .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("reject_once"));
            if let Some(opt) = reject {
                let option_id = opt["optionId"].as_str().unwrap_or("reject");
                tracing::info!(
                    target: "acp::permission",
                    "denying permission id={id} under restrictive mode {} with reject_once optionId={option_id:?}",
                    self.permission_mode
                );
                permission_response_selected(&id, option_id)
            } else {
                tracing::info!(
                    target: "acp::permission",
                    "cancelling permission id={id} under restrictive mode {} (no reject_once option)",
                    self.permission_mode
                );
                permission_response_cancelled(&id)
            }
        } else {
            // Find allow_once by kind — NEVER hardcode optionId.
            let allow_once = options
                .iter()
                .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));

            if let Some(opt) = allow_once {
                let option_id = opt["optionId"].as_str().ok_or_else(|| {
                    AcpError::Protocol("allow_once option missing optionId".into())
                })?;
                tracing::info!(
                    target: "acp::permission",
                    "auto-approving permission id={id} with allow_once optionId={option_id:?}"
                );
                permission_response_selected(&id, option_id)
            } else {
                // No allow_once — fall back to reject_once.
                tracing::warn!(
                    target: "acp::permission",
                    "no allow_once option found in permission request id={id}, falling back to reject_once"
                );
                let reject = options
                    .iter()
                    .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("reject_once"));

                if let Some(opt) = reject {
                    let option_id = opt["optionId"].as_str().unwrap_or("reject");
                    permission_response_selected(&id, option_id)
                } else {
                    return Err(AcpError::Protocol(
                        "no suitable permission option found (neither allow_once nor reject_once)"
                            .into(),
                    ));
                }
            }
        };

        // Write the response first, then mark as responded.
        //
        // Previous ordering (flag-before-write) was intended to guard against a
        // double-response if a timeout fires between write and flag-set. However,
        // the deadlock risk is worse: if write_ndjson fails (e.g. WriteTimeout),
        // the flag would be true but no response was actually sent. Then
        // cancel_with_cleanup would see permission_responded=true, skip sending
        // the cancelled outcome, and the agent would hang waiting for a reply
        // that never arrives — a guaranteed deadlock.
        //
        // The correct fix: set the flag AFTER a successful write. The double-
        // response window (between write completion and flag-set) is negligibly
        // small and bounded by a single memory store; the deadlock window was
        // unbounded.
        self.write_ndjson(&response).await?;
        self.permission_responded = true;
        self.pending_permission_id = None;
        Ok(())
    }

    pub(crate) fn retain_session_models(&mut self, live: &std::collections::HashSet<&str>) {
        self.session_models
            .retain(|id, _| live.contains(id.as_str()));
    }

    #[cfg(test)]
    pub(crate) fn seed_model(&mut self, id: &str, selection: &serde_json::Value) {
        self.record_session_new_model_state(id, selection);
    }

    #[cfg(test)]
    pub(crate) fn tracked_model_count(&self) -> usize {
        self.session_models.len()
    }

    #[cfg(test)]
    pub(crate) fn tracked_model(&self, id: &str) -> Option<&str> {
        self.session_models.get(id)?.accepted_model.as_deref()
    }

    fn record_session_new_model_state(&mut self, session_id: &str, result: &serde_json::Value) {
        let model_options = extract_model_config_options(result);
        let mut model_config_ids = Vec::new();
        for opt in &model_options {
            if let Some(id) = config_option_id(opt) {
                if !model_config_ids.iter().any(|existing| existing == id) {
                    model_config_ids.push(id.to_owned());
                }
            }
        }
        let mut active_model_config_id = None;
        let mut accepted_model = None;
        if model_options.len() == 1 {
            if let Some(current) = model_options[0]
                .get("currentValue")
                .and_then(|v| v.as_str())
                .filter(|v| is_concrete_model_id(v))
            {
                accepted_model = Some(current.trim().to_owned());
                active_model_config_id = config_option_id(&model_options[0]).map(str::to_owned);
            }
        }
        if accepted_model.is_none() {
            if let Some(current) = extract_model_state(result)
                .as_ref()
                .and_then(|m| m.get("currentModelId"))
                .and_then(|v| v.as_str())
                .filter(|v| is_concrete_model_id(v))
            {
                accepted_model = Some(current.trim().to_owned());
            }
        }
        self.session_models.insert(
            session_id.to_owned(),
            SessionModelState {
                model_config_ids,
                active_model_config_id,
                accepted_model,
            },
        );
    }

    fn record_accepted_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
        resp: &serde_json::Value,
    ) -> Result<(), AcpError> {
        let resp_model_options = extract_model_config_options(resp);
        let resp_model_ids: Vec<String> = resp_model_options
            .iter()
            .filter_map(config_option_id)
            .map(str::to_owned)
            .collect();

        let existing_known = self
            .session_models
            .get(session_id)
            .is_some_and(|e| e.model_config_ids.iter().any(|id| id == config_id));
        let is_model_option = existing_known
            || resp_model_ids.iter().any(|id| id == config_id)
            || config_id.eq_ignore_ascii_case("model");

        // Reject successful switch responses that explicitly report a different
        // selected model before mutating session state so prior accepted
        // selections remain intact.
        if is_model_option && is_concrete_model_id(value) {
            if let Some(options) = resp.get("configOptions").and_then(|v| v.as_array()) {
                for opt in options {
                    if config_option_id(opt) == Some(config_id) {
                        if let Some(current) = opt
                            .get("currentValue")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !model_version_matches(value, current) {
                                return Err(AcpError::ModelDowngrade {
                                    requested: value.trim().to_owned(),
                                    served: current.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
            if let Some(current) = resp
                .pointer("/models/currentModelId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| is_concrete_model_id(s))
            {
                if !model_version_matches(value, current) {
                    return Err(AcpError::ModelDowngrade {
                        requested: value.trim().to_owned(),
                        served: current.to_owned(),
                    });
                }
            }
        }

        let entry = self
            .session_models
            .entry(session_id.to_owned())
            .or_default();
        if !resp_model_ids.is_empty() {
            entry.model_config_ids = resp_model_ids;
        }
        if is_model_option {
            if !entry.model_config_ids.iter().any(|id| id == config_id) {
                entry.model_config_ids.push(config_id.to_owned());
            }
            entry.active_model_config_id = Some(config_id.to_owned());
            entry.accepted_model = is_concrete_model_id(value).then(|| value.trim().to_owned());
        }
        Ok(())
    }

    fn record_accepted_model(
        &mut self,
        session_id: &str,
        model_id: &str,
        resp: &serde_json::Value,
    ) -> Result<(), AcpError> {
        let resp_model_options = extract_model_config_options(resp);
        let resp_model_ids: Vec<String> = resp_model_options
            .iter()
            .filter_map(config_option_id)
            .map(str::to_owned)
            .collect();

        if is_concrete_model_id(model_id) {
            for reported in [
                resp.pointer("/models/currentModelId"),
                resp.get("currentModelId"),
                resp.get("modelId"),
            ] {
                if let Some(served) = reported
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !model_version_matches(model_id, served) {
                        return Err(AcpError::ModelDowngrade {
                            requested: model_id.trim().to_owned(),
                            served: served.to_owned(),
                        });
                    }
                }
            }
            if resp_model_options.len() == 1 {
                if let Some(current) = resp_model_options[0]
                    .get("currentValue")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| is_concrete_model_id(s))
                {
                    if !model_version_matches(model_id, current) {
                        return Err(AcpError::ModelDowngrade {
                            requested: model_id.trim().to_owned(),
                            served: current.to_owned(),
                        });
                    }
                }
            }
        }

        let entry = self
            .session_models
            .entry(session_id.to_owned())
            .or_default();
        if !resp_model_ids.is_empty() {
            entry.model_config_ids = resp_model_ids;
        }
        entry.active_model_config_id = None;
        entry.accepted_model = is_concrete_model_id(model_id).then(|| model_id.trim().to_owned());
        Ok(())
    }

    fn observe_update_model_drift(
        &mut self,
        msg_session_id: Option<&str>,
        update: &serde_json::Value,
        update_type: &str,
    ) {
        let Some(active_session_id) = self.active_prompt_session_id.as_deref() else {
            return;
        };
        if let Some(update_session_id) = msg_session_id {
            if update_session_id != active_session_id {
                return;
            }
        }
        let Some(session_state) = self.session_models.get(active_session_id) else {
            return;
        };
        let Some(requested) = session_state.accepted_model.as_deref() else {
            return;
        };
        if self.turn_model_downgrade.is_some() {
            return;
        }
        if let Some(served) = conflicting_model(update, requested) {
            tracing::warn!(target: "acp::model", session_id = %active_session_id, %requested, %served,
                "session/update reported silent upstream model downgrade");
            self.turn_model_downgrade = Some((requested.to_owned(), served.to_owned()));
            return;
        }
        if update_type == "config_option_update" {
            if let Some(options) = update.get("configOptions").and_then(|v| v.as_array()) {
                for opt in options {
                    let opt_id = config_option_id(opt);
                    let opt_cat = opt.get("category").and_then(|v| v.as_str());
                    let is_tracked_model_option = if let Some(active_cfg_id) =
                        session_state.active_model_config_id.as_deref()
                    {
                        opt_id == Some(active_cfg_id)
                    } else if !session_state.model_config_ids.is_empty() {
                        opt_id.is_some_and(|id| {
                            session_state
                                .model_config_ids
                                .iter()
                                .any(|known| known == id)
                        }) || opt_cat.is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                    } else {
                        opt_id.is_some_and(|id| id.eq_ignore_ascii_case("model"))
                            || opt_cat.is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                    };
                    if is_tracked_model_option {
                        if let Some(current) = opt
                            .get("currentValue")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !model_version_matches(requested, current) {
                                tracing::warn!(
                                    target: "acp::model",
                                    session_id = %active_session_id,
                                    %requested,
                                    served = %current,
                                    "config_option_update reported silent model downgrade"
                                );
                                self.turn_model_downgrade =
                                    Some((requested.to_owned(), current.to_owned()));
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Parse a completed prompt response and retain its optional per-turn usage.
    fn parse_prompt_response(
        &mut self,
        session_id: &str,
        result: &serde_json::Value,
    ) -> Result<StopReason, AcpError> {
        let stop_reason = self.parse_stop_reason(result)?;
        let observed_downgrade = self.turn_model_downgrade.take();
        if stop_reason != StopReason::Cancelled {
            if let Some((requested, served)) = observed_downgrade {
                return Err(AcpError::ModelDowngrade { requested, served });
            }
            if let Some(requested) = self
                .session_models
                .get(session_id)
                .and_then(|s| s.accepted_model.as_deref())
            {
                if let Some(served) = conflicting_model(result, requested) {
                    return Err(AcpError::ModelDowngrade {
                        requested: requested.to_owned(),
                        served: served.to_owned(),
                    });
                }
            }
            if let Some(message) = self.agy_last_message.as_ref() {
                let agy_error = if stop_reason == StopReason::EndTurn {
                    agy_limit_error(&message.tail)
                } else {
                    agy_downgrade_error(&message.tail)
                };
                if let Some(error) = agy_error {
                    return Err(error);
                }
            }
        }
        if let Some(adapter) = self.standard_adapter {
            use serde::Deserialize;
            if let Some(usage_val) = result.get("usage") {
                match PromptResponseUsage::deserialize(usage_val) {
                    Ok(usage) => self
                        .standard_usage
                        .record_prompt_usage(session_id, usage, adapter),
                    Err(_) => tracing::debug!(
                        target: "acp::usage",
                        "session/prompt response contained malformed standard usage"
                    ),
                }
            }
        }
        Ok(stop_reason)
    }

    /// Parse `stopReason` from a `session/prompt` result value.
    fn parse_stop_reason(&self, result: &serde_json::Value) -> Result<StopReason, AcpError> {
        let raw = result["stopReason"].as_str().ok_or_else(|| {
            AcpError::Protocol("session/prompt response missing stopReason".into())
        })?;
        StopReason::from_str(raw)
            .ok_or_else(|| AcpError::Protocol(format!("unknown stopReason: {raw:?}")))
    }
}

/// Build `session/prompt` params from one or more text content blocks.
fn build_prompt_params(session_id: &str, prompt_blocks: &[&str]) -> serde_json::Value {
    let blocks: Vec<serde_json::Value> = prompt_blocks
        .iter()
        .map(|text| serde_json::json!({ "type": "text", "text": text }))
        .collect();
    serde_json::json!({
        "sessionId": session_id,
        "prompt": blocks,
    })
}

/// Build `_goose/unstable/session/steer` params from one or more text
/// content blocks plus the freshest `expectedRunId`.
///
/// Wire shape:
/// ```json
/// { "sessionId": "...", "expectedRunId": "...", "prompt": [{"type":"text","text":"..."}, ...] }
/// ```
///
/// Called from the read-loop steer arm at write time so `expectedRunId`
/// matches goose's *current* run (it advances on each `session/update`).
/// See [`crate::pool::SteerRequest`] for why this is the read loop's job
/// and not the main loop's.
fn build_goose_steer_params(
    session_id: &str,
    expected_run_id: &str,
    prompt_blocks: &[&str],
) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "expectedRunId": expected_run_id,
        "prompt": steer_prompt_blocks(prompt_blocks),
    })
}

/// Build the params for an [`ACP_STEER_METHOD`] request.
///
/// Wire shape:
/// ```json
/// { "sessionId": "...", "prompt": [{"type":"text","text":"..."}, ...] }
/// ```
///
/// Deliberately carries **no** `expectedRunId`: the cross-adapter method
/// steers whatever turn is currently running and neither claude-agent-acp nor
/// codex-acp emits a run id to target.
fn build_acp_steer_params(session_id: &str, prompt_blocks: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "prompt": steer_prompt_blocks(prompt_blocks),
    })
}

/// Render steer body strings as ACP `text` content blocks. Shared by both
/// steer transports so the prompt shape cannot drift between them.
fn steer_prompt_blocks(prompt_blocks: &[&str]) -> Vec<serde_json::Value> {
    prompt_blocks
        .iter()
        .map(|text| serde_json::json!({ "type": "text", "text": text }))
        .collect()
}

/// Build a JSON-RPC permission response with `outcome: "selected"`.
fn permission_response_selected(id: &serde_json::Value, option_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
    })
}

/// Build a JSON-RPC permission response with `outcome: "cancelled"`.
fn permission_response_cancelled(id: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "cancelled" } }
    })
}

/// Full `session/new` response — session ID plus the raw JSON result.
///
/// Callers use the extractor helpers to pull model info from `raw`.
pub struct SessionNewResponse {
    pub session_id: String,
    /// The full `result` value from the JSON-RPC response.
    pub raw: serde_json::Value,
}

/// How to deliver a system prompt on `session/new`.
///
/// - **`Field`** — bare `systemPrompt` field (ACP protocol v2, buzz-agent).
/// - **`PiMeta`** — `_meta.systemPrompt: text`, used by the Buzz pi-acp fork
///   to replace Pi's native system prompt.
/// - **`ClaudeMeta`** — `_meta.systemPrompt: {"append": text}`, used by
///   `claude-agent-acp` to append to the adapter's own native system prompt
///   while keeping its tool-use preset intact.
#[derive(Debug, Clone, PartialEq)]
pub enum SystemPromptTransport<'a> {
    /// Deliver as a bare top-level `systemPrompt` field.
    Field(&'a str),
    /// Deliver as `_meta.systemPrompt: text`.
    PiMeta(&'a str),
    /// Deliver as `_meta.systemPrompt: {"append": text}`.
    ClaudeMeta(&'a str),
}

/// How to switch to a particular model on a session.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type")]
pub enum ModelSwitchMethod {
    /// Stable: use `session/set_config_option` with these exact values.
    ConfigOption {
        config_id: String,
        option_value: String,
    },
    /// Unstable: use `session/set_model` with this model_id.
    SetModel { model_id: String },
}

/// Extract `configOptions` entries with `category == "model"` from a `session/new` result.
///
/// Returns the raw JSON array entries. Each entry has `configId` (spelled `id`
/// by some adapters, e.g. claude-agent-acp), `name`,
/// `options: [{ value, name }]`, etc.
pub fn extract_model_config_options(result: &serde_json::Value) -> Vec<serde_json::Value> {
    result["configOptions"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|opt| opt.get("category").and_then(|c| c.as_str()) == Some("model"))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Extract `SessionModelState` (unstable path) from a `session/new` result.
///
/// Returns the `models` object if present: `{ currentModelId, availableModels: [...] }`.
pub fn extract_model_state(result: &serde_json::Value) -> Option<serde_json::Value> {
    result.get("models").cloned()
}

/// Extract the `configId` for the `thought_level` category option from a
/// `session/new` result, if the adapter advertised one.
///
/// Claude Code's adapter uses `category: "thought_level"` in its `configOptions`.
/// The configId is adapter-defined (e.g. `"effort"` on claude-agent-acp) and must
/// not be hardcoded in the harness — this function discovers it at session time so
/// the spawn-scoped effort application forwards the adapter's real id. Accepts both
/// `configId` (ACP spec) and `id` (claude-agent-acp), matching the model-switch path.
pub fn extract_thought_level_config_id(result: &serde_json::Value) -> Option<String> {
    let arr = result["configOptions"].as_array()?;
    for opt in arr {
        if opt.get("category").and_then(|c| c.as_str()) == Some("thought_level") {
            let config_id = opt
                .get("configId")
                .or_else(|| opt.get("id"))
                .and_then(|v| v.as_str())?;
            return Some(config_id.to_string());
        }
    }
    None
}

/// The ids adapters give their fast-mode option: claude-agent-acp's `fast` and
/// codex-acp's `fast-mode`. Both take `"on"` or `"off"`.
const FAST_MODE_CONFIG_IDS: &[&str] = &["fast", "fast-mode"];

/// The fast-mode option a `session/new` response advertises, if any: absent
/// when the model does not support fast mode.
pub fn extract_fast_mode_config_id(result: &serde_json::Value) -> Option<String> {
    result["configOptions"].as_array()?.iter().find_map(|opt| {
        let id = opt
            .get("configId")
            .or_else(|| opt.get("id"))
            .and_then(|v| v.as_str())?;
        FAST_MODE_CONFIG_IDS.contains(&id).then(|| id.to_string())
    })
}

/// `BUZZ_ACP_FAST_MODE`, as the value to set: `on` or `off`, or `None` when
/// it is unset or not a recognized switch.
pub fn parse_fast_mode(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some("on"),
        "off" | "false" | "0" => Some("off"),
        _ => None,
    }
}

/// Match a desired model ID against a fresh `session/new` response.
///
/// Returns the correct ACP method to call, or `None` if no match.
///
/// **Precedence**: stable `configOptions` first (spec-blessed), then unstable
/// `availableModels`. The fresh `session/new` response is always authoritative.
pub fn resolve_model_switch_method(
    session_new_result: &serde_json::Value,
    desired_model: &str,
) -> Option<ModelSwitchMethod> {
    // 1. Search stable configOptions for a "model"-category entry whose
    //    options contain a value matching desired_model.
    for config_opt in extract_model_config_options(session_new_result) {
        // Adapters disagree on the key: the ACP spec says `configId`, but
        // claude-agent-acp emits `id`. Accept both; the set request always
        // uses `configId` on the wire.
        let config_id = match config_opt
            .get("configId")
            .or_else(|| config_opt.get("id"))
            .and_then(|v| v.as_str())
        {
            Some(id) => id,
            None => continue,
        };
        if let Some(options) = config_opt.get("options").and_then(|v| v.as_array()) {
            for opt in options {
                if opt.get("value").and_then(|v| v.as_str()) == Some(desired_model) {
                    return Some(ModelSwitchMethod::ConfigOption {
                        config_id: config_id.to_string(),
                        option_value: desired_model.to_string(),
                    });
                }
            }
        }
    }

    // 2. Search unstable availableModels for a matching modelId.
    if let Some(models) = extract_model_state(session_new_result) {
        if let Some(available) = models.get("availableModels").and_then(|v| v.as_array()) {
            for model in available {
                if model.get("modelId").and_then(|v| v.as_str()) == Some(desired_model) {
                    return Some(ModelSwitchMethod::SetModel {
                        model_id: desired_model.to_string(),
                    });
                }
            }
        }
    }

    // 3. No match.
    None
}

/// Whether `desired_model` appears in pre-extracted catalog halves.
///
/// Mirrors [`resolve_model_switch_method`]'s match, but operates on the
/// already-extracted `configOptions` (model category) and `models` state that
/// [`AgentModelCapabilities`](crate::pool::AgentModelCapabilities) caches — the
/// idle-path pre-cancel guard has those halves, not the full `session/new` JSON.
pub fn model_in_catalog(
    config_options: &[serde_json::Value],
    available_models: Option<&serde_json::Value>,
    desired_model: &str,
) -> bool {
    let in_config_options = config_options.iter().any(|config_opt| {
        config_opt
            .get("options")
            .and_then(|v| v.as_array())
            .is_some_and(|options| {
                options
                    .iter()
                    .any(|opt| opt.get("value").and_then(|v| v.as_str()) == Some(desired_model))
            })
    });
    if in_config_options {
        return true;
    }

    available_models
        .and_then(|models| models.get("availableModels"))
        .and_then(|v| v.as_array())
        .is_some_and(|available| {
            available
                .iter()
                .any(|model| model.get("modelId").and_then(|v| v.as_str()) == Some(desired_model))
        })
}

// ─── Drop: kill child process ─────────────────────────────────────────────────

impl Drop for AcpClient {
    fn drop(&mut self) {
        // Best-effort SIGKILL + reap. We cannot `await` in Drop (sync context).
        // Kill the process group when possible so subprocesses don't leak.
        // Callers SHOULD still call `shutdown().await` for guaranteed reaping.
        match self.child.id() {
            Some(pid) if kill_process_group(pid) => {}
            _ => {
                let _ = self.child.start_kill();
            }
        }
        // Non-blocking reap attempt — prevents zombie accumulation in the
        // common case where SIGKILL takes effect before Drop returns.
        let _ = self.child.try_wait();
    }
}

/// Send SIGKILL to an entire process group. Returns `true` if the signal was sent.
///
/// The child is spawned with `process_group(0)`, so its PID equals its PGID.
/// Killing the group ensures subprocesses (MCP servers, tool processes) are
/// cleaned up rather than orphaned to init on repeated crash-recovery cycles.
///
/// Uses `nix::sys::signal::killpg` — a safe wrapper around the POSIX `killpg`
/// syscall — so the crate's `#![deny(unsafe_code)]` policy is preserved.
#[cfg(unix)]
pub(crate) fn kill_process_group(pid: u32) -> bool {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;

    // pid == pgid because the child was spawned with process_group(0).
    killpg(Pid::from_raw(pid as i32), Signal::SIGKILL).is_ok()
}

/// Fallback for non-Unix: process-group kill not available.
/// Returns `false` so the caller falls back to `child.start_kill()`.
#[cfg(not(unix))]
pub(crate) fn kill_process_group(_pid: u32) -> bool {
    false
}

/// First Claude Code release with `--thinking-display`. Older CLIs exit on
/// unknown flags, so sending it to them would fail every `session/new`.
const CLAUDE_THINKING_DISPLAY_MIN_VERSION: (u64, u64, u64) = (2, 1, 94);

/// Parse `claude --version` output such as `2.1.284 (Claude Code)`. The
/// first word must be exactly three dot-separated digit runs.
fn parse_claude_version(output: &str) -> Option<(u64, u64, u64)> {
    let mut parts = output.split_whitespace().next()?.split('.');
    let mut next = || {
        let part = parts.next()?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// Whether the CLI claude-agent-acp will run accepts `--thinking-display`.
///
/// The adapter runs `CLAUDE_CODE_EXECUTABLE` when set and its bundled CLI
/// otherwise; the bundled one cannot be inspected from here, so an unset
/// variable, a hung or failing binary, or unparseable output all answer
/// `false` and leave the session exactly as before.
async fn claude_cli_accepts_thinking_display(cmd: &tokio::process::Command) -> bool {
    const KEY: &str = "CLAUDE_CODE_EXECUTABLE";
    let executable = cmd
        .as_std()
        .get_envs()
        .find(|(key, _)| *key == KEY)
        .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
        .unwrap_or_else(|| std::env::var_os(KEY))
        .filter(|path| !path.is_empty());
    let Some(executable) = executable else {
        tracing::debug!(target: "acp::spawn", "{KEY} unset; not requesting thinking summaries");
        return false;
    };
    let mut version_cmd = crate::job_env::helper(&executable);
    version_cmd.arg("--version");
    configure_version_probe(&mut version_cmd);
    let version = match version_cmd.spawn() {
        Ok(child) => claude_version_within(child, std::time::Duration::from_secs(5)).await,
        Err(_) => None,
    };
    let accepts = version.is_some_and(|v| v >= CLAUDE_THINKING_DISPLAY_MIN_VERSION);
    tracing::debug!(
        target: "acp::spawn",
        "{executable:?} --version = {version:?}; thinking summaries requested: {accepts}"
    );
    accepts
}

/// Pipe stdout only, and put the probe in its own process group (like the
/// adapter) so a timeout also kills a launcher's children.
fn configure_version_probe(cmd: &mut tokio::process::Command) {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    configure_no_window(cmd);
}

/// Read at most a version line from `child` and require a clean exit within
/// `limit`. On timeout the whole process group is killed.
async fn claude_version_within(
    mut child: tokio::process::Child,
    limit: std::time::Duration,
) -> Option<(u64, u64, u64)> {
    use tokio::io::AsyncReadExt;
    const MAX_VERSION_BYTES: u64 = 256;
    let pid = child.id();
    let probe = async {
        let mut stdout = Vec::new();
        let pipe = child.stdout.take()?;
        pipe.take(MAX_VERSION_BYTES)
            .read_to_end(&mut stdout)
            .await
            .ok()?;
        child.wait().await.ok()?.success().then_some(stdout)
    };
    match tokio::time::timeout(limit, probe).await {
        Ok(stdout) => parse_claude_version(&String::from_utf8_lossy(&stdout?)),
        Err(_) => {
            if !pid.is_some_and(kill_process_group) {
                let _ = child.start_kill();
            }
            None
        }
    }
}

/// Suppress the console window that Windows otherwise allocates for every
/// console-subsystem child process spawned from a GUI (non-console) parent.
/// No-op on non-Windows platforms.
fn configure_no_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// `session/update` types that describe the session, not model activity.
/// Every other type, including unknown ones, marks the turn as started.
fn is_session_metadata_update(update_type: &str) -> bool {
    matches!(
        update_type,
        "available_commands_update"
            | "current_mode_update"
            | "session_info_update"
            | "config_option_update"
            | "usage_update"
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reason_parses_all_known_values() {
        assert_eq!(StopReason::from_str("end_turn"), Some(StopReason::EndTurn));
        assert_eq!(
            StopReason::from_str("cancelled"),
            Some(StopReason::Cancelled)
        );
        assert_eq!(
            StopReason::from_str("max_tokens"),
            Some(StopReason::MaxTokens)
        );
        assert_eq!(
            StopReason::from_str("max_turn_requests"),
            Some(StopReason::MaxTurnRequests)
        );
        assert_eq!(StopReason::from_str("refusal"), Some(StopReason::Refusal));
    }

    #[test]
    fn stop_reason_returns_none_for_unknown() {
        assert_eq!(StopReason::from_str("unknown_value"), None);
        assert_eq!(StopReason::from_str(""), None);
        assert_eq!(StopReason::from_str("endturn"), None); // no camelCase — still unknown
    }

    #[test]
    fn stop_reason_is_case_insensitive() {
        // Agents may send uppercase or mixed-case variants — all should parse correctly.
        assert_eq!(StopReason::from_str("END_TURN"), Some(StopReason::EndTurn));
        assert_eq!(
            StopReason::from_str("CANCELLED"),
            Some(StopReason::Cancelled)
        );
        assert_eq!(
            StopReason::from_str("Max_Tokens"),
            Some(StopReason::MaxTokens)
        );
        assert_eq!(
            StopReason::from_str("MAX_TURN_REQUESTS"),
            Some(StopReason::MaxTurnRequests)
        );
        assert_eq!(StopReason::from_str("Refusal"), Some(StopReason::Refusal));
    }

    #[test]
    fn find_allow_once_by_kind_not_by_option_id() {
        // optionId values are intentionally non-obvious to prove we don't hardcode them.
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
            {"optionId": "opt-reject-42",  "name": "Reject",       "kind": "reject_once"},
            {"optionId": "opt-allow-99",   "name": "Allow once",   "kind": "allow_once"},
            {"optionId": "opt-always-7",   "name": "Always allow", "kind": "allow_always"}
        ]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));

        assert!(allow_once.is_some(), "should find allow_once option");
        let opt = allow_once.unwrap();
        // Found by kind, not by hardcoded optionId
        assert_eq!(opt["kind"].as_str(), Some("allow_once"));
        assert_eq!(opt["optionId"].as_str(), Some("opt-allow-99"));
    }

    #[test]
    fn find_allow_once_returns_none_when_absent() {
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
            {"optionId": "reject-1",      "name": "Reject",        "kind": "reject_once"},
            {"optionId": "reject-always", "name": "Always reject", "kind": "reject_always"}
        ]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));

        assert!(allow_once.is_none());
    }

    #[test]
    fn find_reject_once_fallback_when_no_allow_once() {
        let options: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"optionId": "rej-x", "name": "Reject", "kind": "reject_once"}]"#,
        )
        .unwrap();

        let allow_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("allow_once"));
        assert!(allow_once.is_none());

        let reject_once = options
            .iter()
            .find(|opt| opt.get("kind").and_then(|k| k.as_str()) == Some("reject_once"));
        assert!(reject_once.is_some());
        assert_eq!(reject_once.unwrap()["optionId"].as_str(), Some("rej-x"));
    }

    #[test]
    fn request_has_id_field() {
        let id: u64 = 42;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {}
        });
        assert!(msg.get("id").is_some(), "request must have id field");
        assert_eq!(msg["id"].as_u64(), Some(42));
        assert_eq!(msg["jsonrpc"].as_str(), Some("2.0"));
        assert_eq!(msg["method"].as_str(), Some("initialize"));
    }

    #[test]
    fn notification_has_no_id_field() {
        // session/cancel is a notification — must NOT have an id field.
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": "sess_abc123"
            }
        });
        assert!(
            msg.get("id").is_none(),
            "notification must NOT have id field"
        );
        assert_eq!(msg["jsonrpc"].as_str(), Some("2.0"));
        assert_eq!(msg["method"].as_str(), Some("session/cancel"));
    }

    #[test]
    fn initialize_request_format() {
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0u64,
            "method": "initialize",
            "params": {
                "protocolVersion": 2,
                "clientCapabilities": build_client_capabilities(),
                "clientInfo": {
                    "name": "buzz-acp",
                    "version": "0.1.0"
                }
            }
        });
        assert_eq!(msg["params"]["protocolVersion"].as_u64(), Some(2));
        assert_eq!(
            msg["params"]["clientInfo"]["name"].as_str(),
            Some("buzz-acp")
        );
        assert!(msg["params"]["clientCapabilities"].is_object());
        assert_eq!(
            msg["params"]["clientCapabilities"]["auth"]["terminal"].as_bool(),
            Some(true),
            "terminal auth capability must be advertised so adapters can expose terminal login methods"
        );
        assert_eq!(
            msg["params"]["clientCapabilities"]["_meta"]["goose"]["customNotifications"].as_bool(),
            Some(true),
            "goose customNotifications capability must be advertised"
        );
    }

    #[test]
    fn session_new_mcp_server_has_required_fields() {
        // Schema requires name, command, args, env — all present, args/env may be empty.
        let server = McpServer {
            name: "test-mcp".into(),
            command: "/usr/local/bin/test-mcp-server".into(),
            args: vec![],
            env: vec![
                EnvVar {
                    name: "BUZZ_RELAY_URL".into(),
                    value: "ws://localhost:3000".into(),
                },
                EnvVar {
                    name: "BUZZ_PRIVATE_KEY".into(),
                    value: "nsec1abc".into(),
                },
            ],
        };
        let serialized = serde_json::to_value(&server).unwrap();
        assert_eq!(serialized["name"].as_str(), Some("test-mcp"));
        assert_eq!(
            serialized["command"].as_str(),
            Some("/usr/local/bin/test-mcp-server")
        );
        assert!(serialized["args"].is_array());
        assert_eq!(serialized["args"].as_array().unwrap().len(), 0);
        assert!(serialized["env"].is_array());
        assert_eq!(serialized["env"].as_array().unwrap().len(), 2);
        assert_eq!(
            serialized["env"][0]["name"].as_str(),
            Some("BUZZ_RELAY_URL")
        );
    }

    #[test]
    fn session_prompt_request_format() {
        let prompt_text = "[Buzz @mention]\nChannel: test\nFrom: npub1...\nMessage: hello";
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2u64,
            "method": "session/prompt",
            "params": {
                "sessionId": "sess_abc123",
                "prompt": [
                    { "type": "text", "text": prompt_text }
                ]
            }
        });
        assert_eq!(msg["method"].as_str(), Some("session/prompt"));
        let prompt = msg["params"]["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0]["type"].as_str(), Some("text"));
        assert_eq!(prompt[0]["text"].as_str(), Some(prompt_text));
    }

    #[test]
    fn session_prompt_slash_command_two_block_format() {
        // Slash-command pass-through: bare command first, wrapped context second.
        let params = build_prompt_params(
            "sess_abc123",
            &[
                "/goal ship it",
                "[Buzz event: @mention]\nContent: @Eva /goal ship it",
            ],
        );
        let prompt = params["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 2);
        assert_eq!(prompt[0]["type"].as_str(), Some("text"));
        assert_eq!(prompt[0]["text"].as_str(), Some("/goal ship it"));
        assert!(prompt[0]["text"].as_str().unwrap().starts_with('/'));
        assert_eq!(prompt[1]["type"].as_str(), Some("text"));
    }

    #[test]
    fn permission_response_selected_format() {
        let id: u64 = 5;
        let option_id = "opt-allow-99";
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id
                }
            }
        });
        assert_eq!(response["id"].as_u64(), Some(5));
        assert_eq!(
            response["result"]["outcome"]["outcome"].as_str(),
            Some("selected")
        );
        assert_eq!(
            response["result"]["outcome"]["optionId"].as_str(),
            Some("opt-allow-99")
        );
    }

    #[test]
    fn permission_response_cancelled_format() {
        let id: u64 = 5;
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "cancelled"
                }
            }
        });
        assert_eq!(
            response["result"]["outcome"]["outcome"].as_str(),
            Some("cancelled")
        );
        // cancelled outcome has no optionId
        assert!(response["result"]["outcome"].get("optionId").is_none());
    }

    #[test]
    fn session_cancel_notification_has_session_id_in_params() {
        let session_id = "sess_xyz789";
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id
            }
        });
        // Must have no id (notification)
        assert!(msg.get("id").is_none());
        // Must have sessionId in params
        assert_eq!(msg["params"]["sessionId"].as_str(), Some("sess_xyz789"));
    }

    #[test]
    fn permission_request_with_string_id() {
        // Verify that permission response uses the same ID type as the request.
        // JSON-RPC 2.0 permits string IDs from the agent.
        let string_id = serde_json::json!("perm-req-001");
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": string_id,
            "result": {
                "outcome": { "outcome": "selected", "optionId": "allow-once" }
            }
        });
        assert_eq!(response["id"], "perm-req-001");
        assert!(response["id"].is_string());
    }

    #[test]
    fn id_comparison_works_for_numeric_and_string() {
        // Verify json!(expected_id) comparison logic used in read_until_response.
        let expected_id: u64 = 3;
        let numeric_response_id = serde_json::json!(3u64);
        let string_response_id = serde_json::json!("3");

        // Numeric matches
        assert_eq!(numeric_response_id, serde_json::json!(expected_id));
        // String does NOT match numeric (correct — different types)
        assert_ne!(string_response_id, serde_json::json!(expected_id));
    }

    #[test]
    fn permission_cancelled_response_preserves_id_type() {
        // String ID from agent should be echoed back as string in cancelled response.
        let string_id = serde_json::json!("req-abc");
        let cancelled = serde_json::json!({
            "jsonrpc": "2.0",
            "id": string_id.clone(),
            "result": { "outcome": { "outcome": "cancelled" } }
        });
        assert_eq!(cancelled["id"], string_id);
        assert!(cancelled["id"].is_string());

        // Numeric ID from agent should be echoed back as numeric.
        let numeric_id = serde_json::json!(42u64);
        let cancelled_numeric = serde_json::json!({
            "jsonrpc": "2.0",
            "id": numeric_id.clone(),
            "result": { "outcome": { "outcome": "cancelled" } }
        });
        assert_eq!(cancelled_numeric["id"], numeric_id);
        assert!(cancelled_numeric["id"].is_number());
    }

    #[test]
    fn extract_model_config_options_finds_model_category() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "configOptions": [
                {
                    "configId": "model",
                    "category": "model",
                    "name": "Model",
                    "options": [
                        { "value": "claude-sonnet-4-20250514", "name": "Claude Sonnet 4" },
                        { "value": "claude-opus-4-20250514", "name": "Claude Opus 4" }
                    ]
                },
                {
                    "configId": "theme",
                    "category": "appearance",
                    "name": "Theme",
                    "options": [{ "value": "dark", "name": "Dark" }]
                }
            ]
        });
        let opts = super::extract_model_config_options(&result);
        assert_eq!(opts.len(), 1);
        assert_eq!(opts[0]["configId"].as_str(), Some("model"));
    }

    #[test]
    fn extract_model_config_options_empty_when_no_config_options() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_model_config_options(&result).is_empty());
    }

    #[test]
    fn extract_model_config_options_empty_when_no_model_category() {
        let result = serde_json::json!({
            "configOptions": [
                { "configId": "theme", "category": "appearance" }
            ]
        });
        assert!(super::extract_model_config_options(&result).is_empty());
    }

    #[test]
    fn extract_model_state_returns_models_object() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "models": {
                "currentModelId": "gpt-5",
                "availableModels": [
                    { "modelId": "gpt-5", "name": "GPT-5" },
                    { "modelId": "o3-pro", "name": "o3 Pro" }
                ]
            }
        });
        let ms = super::extract_model_state(&result).expect("should have models");
        assert_eq!(ms["currentModelId"].as_str(), Some("gpt-5"));
        assert_eq!(ms["availableModels"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn extract_model_state_none_when_absent() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_model_state(&result).is_none());
    }

    #[test]
    fn fast_mode_is_found_under_either_adapters_id() {
        for id in ["fast", "fast-mode"] {
            let result = serde_json::json!({"configOptions": [
                {"id": "model", "category": "model"},
                {"id": id, "category": "model_config", "type": "select"},
            ]});
            assert_eq!(extract_fast_mode_config_id(&result).as_deref(), Some(id));
        }
        let none =
            serde_json::json!({"configOptions": [{"id": "effort", "category": "thought_level"}]});
        assert_eq!(extract_fast_mode_config_id(&none), None);
        assert_eq!(extract_fast_mode_config_id(&serde_json::json!({})), None);
    }

    #[test]
    fn fast_mode_switch_values() {
        for (raw, want) in [
            (Some("on"), Some("on")),
            (Some(" TRUE "), Some("on")),
            (Some("1"), Some("on")),
            (Some("off"), Some("off")),
            (Some("false"), Some("off")),
            (Some("0"), Some("off")),
            (Some("fast"), None),
            (Some(""), None),
            (None, None),
        ] {
            assert_eq!(parse_fast_mode(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn extract_thought_level_config_id_finds_config_id() {
        let result = serde_json::json!({
            "sessionId": "sess-1",
            "configOptions": [
                { "configId": "model", "category": "model" },
                {
                    "configId": "effort",
                    "category": "thought_level",
                    "options": [{ "value": "high" }, { "value": "low" }]
                }
            ]
        });
        assert_eq!(
            super::extract_thought_level_config_id(&result).as_deref(),
            Some("effort")
        );
    }

    #[test]
    fn extract_thought_level_config_id_falls_back_to_id_key() {
        let result = serde_json::json!({
            "configOptions": [
                { "id": "effort", "category": "thought_level" }
            ]
        });
        assert_eq!(
            super::extract_thought_level_config_id(&result).as_deref(),
            Some("effort")
        );
    }

    #[test]
    fn extract_thought_level_config_id_none_without_category() {
        let result = serde_json::json!({
            "configOptions": [
                { "configId": "model", "category": "model" }
            ]
        });
        assert!(super::extract_thought_level_config_id(&result).is_none());
    }

    #[test]
    fn extract_thought_level_config_id_none_without_config_options() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::extract_thought_level_config_id(&result).is_none());
    }

    #[test]
    fn resolve_prefers_stable_over_unstable() {
        let result = serde_json::json!({
            "configOptions": [{
                "configId": "model",
                "category": "model",
                "options": [
                    { "value": "claude-sonnet-4-20250514", "name": "Sonnet 4" }
                ]
            }],
            "models": {
                "currentModelId": "claude-sonnet-4-20250514",
                "availableModels": [
                    { "modelId": "claude-sonnet-4-20250514", "name": "Sonnet 4" }
                ]
            }
        });
        let method = super::resolve_model_switch_method(&result, "claude-sonnet-4-20250514");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "model".to_string(),
                option_value: "claude-sonnet-4-20250514".to_string(),
            })
        );
    }

    #[test]
    fn resolve_accepts_id_keyed_config_options() {
        // claude-agent-acp (observed on v0.61.0) keys config options with
        // `id` instead of the spec's `configId`. Payload mirrors its real
        // `session/new` response.
        let result = serde_json::json!({
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "default",
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "opus[1m]", "name": "Opus" },
                    { "value": "sonnet", "name": "Sonnet" }
                ]
            }],
            "models": null
        });
        let method = super::resolve_model_switch_method(&result, "opus[1m]");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "model".to_string(),
                option_value: "opus[1m]".to_string(),
            })
        );
    }

    #[test]
    fn resolve_falls_back_to_unstable() {
        let result = serde_json::json!({
            "models": {
                "currentModelId": "gpt-5",
                "availableModels": [
                    { "modelId": "gpt-5", "name": "GPT-5" },
                    { "modelId": "o3-pro", "name": "o3 Pro" }
                ]
            }
        });
        let method = super::resolve_model_switch_method(&result, "o3-pro");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::SetModel {
                model_id: "o3-pro".to_string(),
            })
        );
    }

    #[test]
    fn resolve_returns_none_when_no_match() {
        let result = serde_json::json!({
            "configOptions": [{
                "configId": "model",
                "category": "model",
                "options": [{ "value": "claude-sonnet-4-20250514" }]
            }],
            "models": {
                "availableModels": [{ "modelId": "gpt-5" }]
            }
        });
        assert!(super::resolve_model_switch_method(&result, "nonexistent-model").is_none());
    }

    #[test]
    fn resolve_returns_none_when_no_model_info() {
        let result = serde_json::json!({ "sessionId": "sess-1" });
        assert!(super::resolve_model_switch_method(&result, "anything").is_none());
    }

    #[test]
    fn resolve_handles_multiple_config_options() {
        // Agent could have multiple configOptions with category "model"
        // (unlikely but defensive).
        let result = serde_json::json!({
            "configOptions": [
                {
                    "configId": "primary-model",
                    "category": "model",
                    "options": [{ "value": "model-a" }]
                },
                {
                    "configId": "fallback-model",
                    "category": "model",
                    "options": [{ "value": "model-b" }]
                }
            ]
        });
        let method = super::resolve_model_switch_method(&result, "model-b");
        assert_eq!(
            method,
            Some(super::ModelSwitchMethod::ConfigOption {
                config_id: "fallback-model".to_string(),
                option_value: "model-b".to_string(),
            })
        );
    }

    // ── model_in_catalog tests ────────────────────────────────────────────

    #[test]
    fn model_in_catalog_true_when_in_config_options() {
        let config_options = vec![serde_json::json!({
            "configId": "model",
            "category": "model",
            "options": [
                { "value": "claude-sonnet-4-20250514" },
                { "value": "claude-opus-4-20250514" }
            ]
        })];
        assert!(super::model_in_catalog(
            &config_options,
            None,
            "claude-opus-4-20250514"
        ));
    }

    #[test]
    fn model_in_catalog_true_when_in_available_models() {
        let available = serde_json::json!({
            "currentModelId": "gpt-5",
            "availableModels": [
                { "modelId": "gpt-5" },
                { "modelId": "o3-pro" }
            ]
        });
        assert!(super::model_in_catalog(&[], Some(&available), "o3-pro"));
    }

    #[test]
    fn model_in_catalog_false_when_absent_from_both_halves() {
        let config_options = vec![serde_json::json!({
            "configId": "model",
            "options": [{ "value": "claude-sonnet-4-20250514" }]
        })];
        let available = serde_json::json!({
            "availableModels": [{ "modelId": "gpt-5" }]
        });
        assert!(!super::model_in_catalog(
            &config_options,
            Some(&available),
            "nonexistent-model"
        ));
    }

    #[test]
    fn model_in_catalog_false_when_both_halves_empty() {
        assert!(!super::model_in_catalog(&[], None, "anything"));
    }

    // ── Error variant display ─────────────────────────────────────────────

    #[test]
    fn idle_timeout_error_includes_duration() {
        let err = AcpError::IdleTimeout(std::time::Duration::from_secs(320));
        let msg = err.to_string();
        assert!(
            msg.contains("320"),
            "IdleTimeout display should include duration: {msg}"
        );
    }

    #[test]
    fn hard_timeout_error_display() {
        let err = AcpError::HardTimeout {
            silence: std::time::Duration::from_secs(120),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Hard turn timeout"),
            "HardTimeout display: {msg}"
        );
    }

    /// Spawn `script` under bash and return once it is running.
    ///
    /// Process startup can take hundreds of milliseconds on a loaded host,
    /// which would otherwise eat into the idle and timing windows the tests
    /// measure. The script prints a ready line first, consumed here, so each
    /// test's clock starts only after the child is actually executing.
    async fn spawn_script(script: &str) -> AcpClient {
        const READY: &str = "buzz-acp-test-script-ready";
        let mut client = AcpClient::spawn(
            "bash",
            &["-c".into(), format!("echo {READY}; {script}")],
            &[],
            false,
        )
        .await
        .expect("failed to spawn test script");
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), client.reader.next())
            .await
            .expect("test script should start within 10s");
        assert!(
            matches!(&ready, Some(Ok(line)) if line == READY),
            "expected ready line, got {ready:?}"
        );
        client
    }

    #[cfg(unix)]
    async fn spawn_named_script(name: &str, script: &str) -> (AcpClient, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "buzz-acp-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp adapter dir");
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/usr/bin/env bash\n{script}\n"))
            .expect("write fake adapter");
        let mut permissions = std::fs::metadata(&path)
            .expect("adapter metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod fake adapter");
        let client = AcpClient::spawn(path.to_str().expect("utf8 path"), &[], &[], false)
            .await
            .expect("spawn named fake adapter");
        (client, dir)
    }

    /// Spawn a probe script whose file name carries a runtime identity (e.g.
    /// `hermes-acp`) and return the value of `var` as the child observed it.
    /// `<unset>` means the child did not receive the var.
    #[cfg(unix)]
    async fn spawn_named_and_read_child_env(
        file_name: &str,
        var: &str,
        extra_env: &[(String, String)],
    ) -> String {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("buzz-acp-env-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create env probe dir");
        let path = dir.join(file_name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"${{{var}:-<unset>}}\"\n"),
        )
        .expect("write env probe script");
        let mut permissions = std::fs::metadata(&path).expect("stat probe").permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).expect("chmod probe");

        let mut client = AcpClient::spawn(
            path.to_str().expect("probe path is UTF-8"),
            &[],
            extra_env,
            false,
        )
        .await
        .expect("spawn env probe script");
        let observed = client
            .reader
            .next()
            .await
            .unwrap_or_else(|| panic!("child produced no output for {var}"))
            .expect("child stdout was not readable");
        client.shutdown().await;
        std::fs::remove_dir_all(&dir).expect("remove env probe dir");
        observed
    }

    /// Buzz-owned Hermes processes get the configured-MCP isolation default,
    /// and an explicit persona entry still overrides it (defaults are applied
    /// before `extra_env`, so the later `Command::env` write wins).
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_applies_runtime_env_defaults_with_extra_env_precedence() {
        const VAR: &str = "HERMES_ACP_SKIP_CONFIGURED_MCP";
        if std::env::var_os(VAR).is_some() {
            // Inherited parent values win over both layers; the default and
            // override behavior below is unobservable in such an environment.
            return;
        }

        assert_eq!(
            spawn_named_and_read_child_env("hermes-acp", VAR, &[]).await,
            "1",
            "Hermes spawns must default {VAR}=1"
        );
        assert_eq!(
            spawn_named_and_read_child_env("hermes-acp", VAR, &[(VAR.into(), "0".into())]).await,
            "0",
            "an explicit extra_env entry must override the runtime default"
        );
        assert_eq!(
            spawn_named_and_read_child_env("other-agent", VAR, &[]).await,
            "<unset>",
            "non-Hermes spawns must not receive Hermes defaults"
        );
    }

    #[tokio::test]
    async fn idle_timeout_fires_on_silent_process() {
        let mut client = spawn_script("sleep 10").await;
        let max_dur = std::time::Duration::from_secs(30);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_millis(100),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout, got {result:?}"
        );
    }

    #[tokio::test]
    async fn hard_timeout_fires_when_deadline_is_immediate() {
        let mut client = spawn_script("while true; do echo 'noise'; sleep 0.01; done").await;
        let max_dur = std::time::Duration::from_millis(1);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_secs(60),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "expected HardTimeout, got {result:?}"
        );
    }

    /// `cancel_with_cleanup_grace`'s bounded drain deadline must map to
    /// [`AcpError::CancelDrainTimeout`], never [`AcpError::HardTimeout`] —
    /// the two share an underlying deadline mechanism but must not share
    /// classification, since callers dead-letter a real `HardTimeout` and
    /// must not dead-letter a drain that simply ran past its grace window.
    #[tokio::test]
    async fn cancel_with_cleanup_grace_maps_expiry_to_cancel_drain_timeout() {
        // Agent ignores `session/cancel` on stdin and keeps producing noise
        // forever — never drains within the grace window.
        let mut client = spawn_script("while true; do echo 'noise'; sleep 0.01; done").await;
        client.last_prompt_id = Some(999);
        let grace = std::time::Duration::from_millis(200);
        let result = client
            .cancel_with_cleanup_grace("test-session", grace)
            .await;
        assert!(
            matches!(result, Err(AcpError::CancelDrainTimeout(g)) if g == grace),
            "expected CancelDrainTimeout({grace:?}), got {result:?}"
        );
    }

    #[tokio::test]
    async fn idle_resets_on_stdout_activity() {
        assert_activity_resets_idle(serde_json::json!({
            "sessionUpdate": "agent_thought_chunk", "content": { "text": "thinking" }
        }))
        .await;
    }

    /// Exercise the real stdout reader with a paused clock. Advance only after
    /// each notification is observed, so OS scheduling cannot consume the idle
    /// window. Each update must extend the deadline; silence must still expire.
    async fn assert_activity_resets_idle(update: serde_json::Value) {
        use tokio::io::AsyncWriteExt;

        let mut client =
            spawn_script(r#"while IFS= read -r line; do printf '%s\n' "$line"; done"#).await;
        let mut stdin = client.stdin.take().expect("test stdin");
        let observer = ObserverHandle::in_process();
        let mut events = observer.subscribe();
        client.set_observer(Some(observer), 0);
        // Prevent Tokio from auto-advancing while waiting for real pipe I/O.
        let clock_guard = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        tokio::time::pause();
        let idle = std::time::Duration::from_secs(1);
        let hard = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + hard;
        let mut frame = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update", "params": { "update": update }
        })
        .to_string();
        frame.push('\n');
        {
            let read = client.read_until_response_with_idle_timeout(
                "test",
                999,
                idle,
                hard_deadline,
                hard,
            );
            tokio::pin!(read);
            assert!(futures_util::poll!(&mut read).is_pending());
            for _ in 0..3 {
                tokio::time::advance(std::time::Duration::from_millis(750)).await;
                stdin
                    .write_all(frame.as_bytes())
                    .await
                    .expect("write activity");
                let watchdog = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    assert!(
                        futures_util::poll!(&mut read).is_pending(),
                        "activity must extend the idle deadline"
                    );
                    if let Ok(event) = events.try_recv() {
                        assert_eq!(event.kind, "acp_read");
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < watchdog,
                        "activity was not read from the pipe"
                    );
                    tokio::task::yield_now().await;
                }
            }
            tokio::time::advance(idle - std::time::Duration::from_millis(1)).await;
            assert!(
                futures_util::poll!(&mut read).is_pending(),
                "the last activity must reset the full idle window"
            );
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            // Pipe I/O is done. Let Tokio drive the timer wheel, whose wakeup
            // can round the deadline up to the next millisecond.
            clock_guard.abort();
            assert!(matches!(read.await, Err(AcpError::IdleTimeout(duration)) if duration == idle));
        }
        tokio::time::resume();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn response_returned_when_matching_id_arrives() {
        let mut client =
            spawn_script(r#"echo '{"jsonrpc":"2.0","id":42,"result":{"stopReason":"end_turn"}}'"#)
                .await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                42,
                std::time::Duration::from_secs(2),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["stopReason"].as_str(), Some("end_turn"));
    }

    #[tokio::test]
    async fn agent_exit_detected_as_eof() {
        let mut client = spawn_script("exit 0").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_secs(2),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(matches!(result, Err(AcpError::AgentExited)));
    }

    /// A message with both `id` and `method` is an agent-initiated request,
    /// not a response. The response matcher must not consume it even if the
    /// id happens to match the expected value.
    #[tokio::test]
    async fn agent_request_with_matching_id_not_consumed_as_response() {
        // The script sends an agent-initiated request (has both id and method)
        // whose id matches what we're waiting for (0), then sends the real
        // response. The request should be dispatched (triggering -32601 since
        // "test/method" is unknown), and the real response should be returned.
        let script = r#"
            echo '{"jsonrpc":"2.0","id":0,"method":"test/method","params":{}}'
            read -t 2 _reply
            echo '{"jsonrpc":"2.0","id":0,"result":{"ok":true}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                0,
                std::time::Duration::from_secs(3),
                hard_deadline,
                max_dur,
            )
            .await;
        assert!(result.is_ok(), "expected Ok response, got {result:?}");
        assert_eq!(result.unwrap()["ok"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn idle_fires_before_hard_when_idle_is_shorter() {
        let mut client = spawn_script("sleep 10").await;
        let idle = std::time::Duration::from_millis(100);
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let result = client
            .read_until_response_with_idle_timeout("test", 999, idle, hard_deadline, max_dur)
            .await;
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "idle should fire before hard when idle << hard, got {result:?}"
        );
    }

    /// Hard-deadline starvation regression (Max's review gate, Eva's required test).
    ///
    /// When the read-loop became a `tokio::select!` with `biased; reader →
    /// steer → sleep_until`, a continuously-ready reader arm could win every
    /// poll and starve the timer arm — silently defeating the hard-deadline
    /// guarantee. The fix is a pre-select deadline check at the top of every
    /// loop iteration; this test pins that behavior.
    ///
    /// Setup: agent emits a **gapless** stream of valid JSON `session/update`
    /// notifications (no `sleep` between lines) so the reader arm is
    /// continuously ready. Each line is valid JSON, so it resets the idle
    /// clock — and we set idle ≫ hard so idle cannot fire first. With
    /// `biased; reader → steer → sleep_until`, the reader arm would win
    /// every poll and `sleep_until` would never be reached. Only the
    /// pre-select deadline check at the top of the loop can stop us.
    ///
    /// Without the pre-select check, this test hangs against the infinite
    /// bash subprocess until the test harness's own outer timeout, and the
    /// returned error would never be `HardTimeout`.
    #[tokio::test]
    async fn hard_deadline_fires_under_continuous_valid_json_stream() {
        // Truly infinite, gapless stream of valid JSON. No `sleep` between
        // echoes — the reader arm is continuously ready, which is the
        // exact starvation scenario the pre-select check guards against.
        // `while :; do echo ...; done` (not a fixed-count `for`) so the
        // subprocess never naturally exits before the hard deadline,
        // regardless of how fast the host drains bash output. Without
        // this, fast hardware drains a bounded loop in < hard_deadline
        // and the reader hits EOF (`AgentExited`) before the timer fires,
        // masking whether the pre-select check actually works.
        let mut client = spawn_script(
            r#"while :; do echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"x"}}}}'; done"#,
        )
        .await;
        let hard = std::time::Duration::from_millis(300);
        let hard_deadline = tokio::time::Instant::now() + hard;
        let idle = std::time::Duration::from_secs(60); // idle ≫ hard
        let start = std::time::Instant::now();
        let result = client
            .read_until_response_with_idle_timeout("test", 999, idle, hard_deadline, hard)
            .await;
        let elapsed = start.elapsed();
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "expected HardTimeout under gapless valid-JSON stream, got {result:?} (elapsed {elapsed:?})"
        );
        // Must fire close to the hard deadline, not late. Without the
        // pre-select check the reader arm starves sleep_until and elapsed
        // tracks the bash subprocess lifetime instead.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "HardTimeout fired late ({elapsed:?}); reader arm may be starving sleep_until"
        );
    }

    /// Same as `agent_request_with_matching_id_not_consumed_as_response` but
    /// exercises the non-idle `read_until_response` path (via `send_request`).
    #[tokio::test]
    async fn agent_request_not_consumed_via_send_request() {
        // Script: wait for the initialize request, reply, then send an
        // agent-initiated request with id=1 (matching the next send_request id),
        // wait for the -32601 error reply, then send the real response.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 _req
            echo '{"jsonrpc":"2.0","id":1,"method":"test/unknown","params":{}}'
            read -t 2 _err_reply
            echo '{"jsonrpc":"2.0","id":1,"result":{"worked":true}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        // initialize consumes id=0
        let _init = client
            .initialize()
            .await
            .expect("initialize should succeed");
        // send_request uses id=1 — the agent's request with id=1 and method
        // must not be consumed as the response.
        let result = client
            .send_request("test/echo", serde_json::json!({}))
            .await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        assert_eq!(result.unwrap()["worked"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn keepalive_resets_idle_past_deadline() {
        assert_activity_resets_idle(serde_json::json!({ "sessionUpdate": "keepalive" })).await;
    }

    #[tokio::test]
    async fn tool_call_resets_idle_then_silence_times_out() {
        // A tool_call session/update resets the idle timer (belt-and-suspenders path),
        // then silence causes idle timeout. This proves the reset works for tool_call
        // specifically — not just via the general valid-JSON reset at line 839.
        //
        // The script emits a tool_call, waits 80ms (under the 200ms idle), then goes
        // silent. If the tool_call reset didn't fire, idle would fire at 200ms from
        // start. With the reset, idle fires at 80ms + 200ms = ~280ms from start.
        let mut client = spawn_script(
            r#"echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","title":"long_running","kind":"shell"}}}'; sleep 0.08; sleep 10"#,
        )
        .await;
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let start = std::time::Instant::now();
        let result = client
            .read_until_response_with_idle_timeout(
                "test",
                999,
                std::time::Duration::from_millis(200),
                hard_deadline,
                max_dur,
            )
            .await;
        let elapsed = start.elapsed();
        // The tool_call arrives near-instantly and resets idle.
        // Then 80ms of silence, then idle fires at ~280ms from start.
        // Must be > 200ms (proves the reset happened after the tool_call).
        assert!(
            elapsed >= std::time::Duration::from_millis(200),
            "tool_call should reset idle; elapsed only {elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(2));
        assert!(
            matches!(result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout after silence, got {result:?}"
        );
    }

    #[tokio::test]
    async fn session_new_full_includes_system_prompt_when_some() {
        // Script: respond to initialize, then echo back the session/new request.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full(
                "/tmp",
                vec![],
                Some(SystemPromptTransport::Field("Custom system prompt")),
                None,
            )
            .await
            .expect("session_new_full should succeed");

        assert_eq!(resp.session_id, "ses_test");
        let received = &resp.raw["_receivedRequest"];
        assert_eq!(
            received["params"]["systemPrompt"].as_str(),
            Some("Custom system prompt"),
            "systemPrompt should be included in params when Some"
        );
    }

    #[tokio::test]
    async fn goose_system_prompt_request_uses_set_contract() {
        let script = r#"
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":0,"result":{"_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        let result = client
            .session_set_goose_system_prompt("ses_goose", "Be terse")
            .await
            .expect("custom request succeeds");
        let received = &result["_receivedRequest"];
        assert_eq!(
            received["method"],
            "_goose/unstable/session/system-prompt/set"
        );
        assert_eq!(received["params"]["sessionId"], "ses_goose");
        assert_eq!(received["params"]["mode"], "set");
        assert_eq!(received["params"]["key"], "buzz");
        assert_eq!(received["params"]["text"], "Be terse");
    }

    #[tokio::test]
    async fn goose_system_prompt_preserves_method_not_found_for_fallback() {
        let script = r#"
            read -t 2 _REQ
            echo '{"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"Method not found"}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        assert!(matches!(
            client
                .session_set_goose_system_prompt("ses_goose", "Be terse")
                .await,
            Err(AcpError::AgentError { code: -32601, .. })
        ));
    }

    #[tokio::test]
    async fn goose_system_prompt_preserves_invalid_params_as_error() {
        let script = r#"
            read -t 2 _REQ
            echo '{"jsonrpc":"2.0","id":0,"error":{"code":-32602,"message":"Invalid params"}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        assert!(matches!(
            client
                .session_set_goose_system_prompt("ses_goose", "Be terse")
                .await,
            Err(AcpError::AgentError { code: -32602, .. })
        ));
    }

    #[tokio::test]
    async fn session_new_full_omits_system_prompt_when_none() {
        // When system_prompt is None, the field should not appear in params.
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session_new_full should succeed");

        assert_eq!(resp.session_id, "ses_test");
        let received = &resp.raw["_receivedRequest"];
        assert!(
            received["params"]["systemPrompt"].is_null(),
            "systemPrompt should NOT be in params when value is None"
        );
    }

    #[tokio::test]
    async fn session_new_full_sends_session_title_in_meta_when_some() {
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, Some("Fizz · #buzz-dev"))
            .await
            .expect("session_new_full should succeed");

        let received = &resp.raw["_receivedRequest"];
        assert_eq!(
            received["params"]["_meta"]["sessionTitle"].as_str(),
            Some("Fizz · #buzz-dev"),
            "title should ride in _meta.sessionTitle, out of band from the prompt"
        );
    }

    #[tokio::test]
    async fn session_new_full_omits_meta_when_session_title_none() {
        let script = r#"
            read -t 2 _init
            echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
            read -t 2 REQ
            echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
            sleep 1
        "#;
        let mut client = spawn_script(script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");

        let resp = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session_new_full should succeed");

        let received = &resp.raw["_receivedRequest"];
        assert!(
            received["params"].get("_meta").is_none(),
            "_meta should be absent entirely, not an empty object or null"
        );
    }

    #[test]
    fn claude_version_gate_admits_only_cli_with_thinking_display() {
        let accepts = |out: &str| {
            parse_claude_version(out).is_some_and(|v| v >= CLAUDE_THINKING_DISPLAY_MIN_VERSION)
        };
        assert!(!accepts("2.1.92 (Claude Code)"), "below the minimum");
        assert!(!accepts("1.0.100 (Claude Code)"), "older major");
        assert!(accepts("2.1.94 (Claude Code)"), "exactly the minimum");
        assert!(accepts("2.1.284 (Claude Code)"), "newer");
        assert!(accepts("3.0.0"), "newer major");
        assert!(!accepts(""), "empty output");
        assert!(!accepts("error: unknown"), "unparseable output");
        assert!(!accepts("2.1.284.garbage"), "trailing junk");
        assert!(!accepts("2.1.+284"), "sign in a component");
    }

    #[tokio::test]
    async fn claude_thinking_display_check_fails_closed_without_readable_cli() {
        let mut cmd = tokio::process::Command::new("true");
        cmd.env("CLAUDE_CODE_EXECUTABLE", "/nonexistent/claude");
        assert!(!claude_cli_accepts_thinking_display(&cmd).await);
        cmd.env("CLAUDE_CODE_EXECUTABLE", "");
        assert!(!claude_cli_accepts_thinking_display(&cmd).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_version_timeout_kills_launcher_children() {
        let dir = std::env::temp_dir().join(format!("buzz-acp-hang-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let pidfile = dir.join("child.pid");
        // A launcher that starts a child holding stdout open, then hangs.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 300 & echo $! > {}; wait", pidfile.display()));
        configure_version_probe(&mut cmd);
        let child = cmd.spawn().expect("spawn launcher");
        let version = claude_version_within(child, std::time::Duration::from_millis(500)).await;
        assert_eq!(version, None);
        let grandchild = std::fs::read_to_string(&pidfile).expect("pidfile");
        let grandchild = nix::unistd::Pid::from_raw(grandchild.trim().parse().expect("pid"));
        let mut alive = true;
        for _ in 0..50 {
            alive = nix::sys::signal::kill(grandchild, None).is_ok();
            if !alive {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        std::fs::remove_dir_all(&dir).expect("remove dir");
        assert!(!alive, "the launcher's child must not outlive the timeout");
    }

    /// Spawn a fake `claude-agent-acp` whose `CLAUDE_CODE_EXECUTABLE` is a
    /// fake CLI running `cli_body`, then return the `_meta` its `session/new`
    /// actually received.
    #[cfg(unix)]
    async fn claude_session_meta_with_cli(cli_body: &str) -> serde_json::Value {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("buzz-acp-claude-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create fake dir");
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake");
            path
        };
        let cli = write("claude", cli_body);
        let adapter = write(
            "claude-agent-acp",
            r#"read -r _init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r REQ
echo '{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses_test","_receivedRequest":'"$REQ"'}}'
sleep 1"#,
        );
        let mut client = AcpClient::spawn_with_env(
            adapter.to_str().expect("utf8 path"),
            &[],
            &[],
            false,
            &[(
                "CLAUDE_CODE_EXECUTABLE".into(),
                cli.to_str().expect("utf8 path").into(),
            )],
        )
        .await
        .expect("spawn fake claude adapter");
        client.initialize().await.expect("initialize");
        let resp = client
            .session_new_full(
                "/tmp",
                vec![],
                Some(SystemPromptTransport::ClaudeMeta("be brief")),
                Some("Fizz"),
            )
            .await
            .expect("session_new_full");
        client.shutdown().await;
        std::fs::remove_dir_all(&dir).expect("remove fake dir");
        resp.raw["_receivedRequest"]["params"]["_meta"].clone()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_spawn_requests_thinking_summaries_only_from_supporting_cli() {
        let meta = claude_session_meta_with_cli("echo '2.1.284 (Claude Code)'").await;
        assert_eq!(
            meta["claudeCode"]["options"]["extraArgs"],
            serde_json::json!({ "thinking-display": "summarized" })
        );
        assert_eq!(
            meta["systemPrompt"],
            serde_json::json!({ "append": "be brief" })
        );
        assert_eq!(meta["sessionTitle"], "Fizz");

        for (case, cli) in [
            ("old CLI", "echo '2.1.93 (Claude Code)'"),
            ("failing CLI", "echo '2.1.284 (Claude Code)'; exit 1"),
            ("unclean version", "echo '2.1.284.garbage'"),
        ] {
            let meta = claude_session_meta_with_cli(cli).await;
            assert!(meta.get("claudeCode").is_none(), "{case}: {meta}");
            assert_eq!(meta["sessionTitle"], "Fizz", "{case}");
        }
    }

    // ── claude-agent-acp _meta.systemPrompt transport ─────────────────────

    include!("acp/system_prompt_tests.rs");

    #[tokio::test]
    async fn active_run_id_sets_on_string() {
        let mut client = spawn_inert_client().await;
        assert!(client.active_run_id().is_none(), "starts as None");

        let msg = session_info_update_msg(Some(serde_json::json!("run-abc-123")));
        let _ = client.handle_session_update(&msg);

        assert_eq!(client.active_run_id(), Some("run-abc-123"));
    }

    #[tokio::test]
    async fn active_run_id_clears_on_null() {
        let mut client = spawn_inert_client().await;
        // Set it first
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-xyz")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-xyz"));

        // Then clear with explicit null
        let clear_msg = session_info_update_msg(Some(serde_json::Value::Null));
        let _ = client.handle_session_update(&clear_msg);
        assert!(
            client.active_run_id().is_none(),
            "explicit null must clear active_run_id"
        );
    }

    #[tokio::test]
    async fn active_run_id_untouched_when_missing() {
        // Field absent entirely — must NOT clear existing state (only an
        // explicit null clears; missing means "no new info this update").
        let mut client = spawn_inert_client().await;
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-stable")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-stable"));

        // session_info_update with no activeRunId field — leave state alone.
        let missing_msg = session_info_update_msg(None);
        let _ = client.handle_session_update(&missing_msg);
        assert_eq!(
            client.active_run_id(),
            Some("run-stable"),
            "missing activeRunId must leave state untouched"
        );
    }

    #[tokio::test]
    async fn active_run_id_untouched_on_wrong_type() {
        // A number or object in activeRunId is malformed — neither set nor clear.
        let mut client = spawn_inert_client().await;
        let set_msg = session_info_update_msg(Some(serde_json::json!("run-stable")));
        let _ = client.handle_session_update(&set_msg);
        assert_eq!(client.active_run_id(), Some("run-stable"));

        let wrong_type_msg = session_info_update_msg(Some(serde_json::json!(42)));
        let _ = client.handle_session_update(&wrong_type_msg);
        assert_eq!(
            client.active_run_id(),
            Some("run-stable"),
            "non-string/non-null activeRunId must leave state untouched"
        );
    }

    // ── Goose-native steer arm tests ──────────────────────────────────────
    //
    // These exercise the seam between `install_steer_rx` and the read
    // loop's steer arm, isolated from `AgentPool` / `EventQueue` /
    // dispatch. They prove the locked Option-X contract at the read-loop
    // boundary:
    //   1. With `active_run_id == None`, the steer arm acks
    //      `Err(ExpectedRunIdMissing)` and writes nothing — the main
    //      loop's "Err-before-pending" fallback path is reachable.
    //   2. With `active_run_id` set, the steer arm writes the JSON-RPC
    //      request with the matching `expectedRunId` and routes the
    //      response to the ack oneshot as `Success`.
    //
    // We don't test the full mode-gate fork here — that lives in lib.rs
    // and is covered by goose e2e (Eva's lane).

    /// Steer with no `active_run_id` set acks `ExpectedRunIdMissing`
    /// without writing anything. The read loop continues normally and
    /// eventually hits the idle timeout (which is fine — we just need to
    /// observe the ack).
    #[tokio::test]
    async fn native_steer_with_no_active_run_id_acks_expected_run_id_missing() {
        // Quiet process: never emits anything, so the read loop has only
        // the steer arm and the idle timeout to consider.
        let mut client = spawn_script("sleep 10").await;
        assert!(
            client.active_run_id().is_none(),
            "precondition: active_run_id starts as None"
        );

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        // Fire-and-forget: send a SteerRequest from a separate task so
        // the read loop picks it up via the select! arm.
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    prompt_blocks: vec!["test steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        // Drive the read loop with short idle timeout so the test
        // doesn't hang. The expected_id is intentionally never going to
        // be matched (the script writes nothing); the read loop will
        // exit via IdleTimeout shortly after the steer arm fires.
        let idle = std::time::Duration::from_millis(500);
        let max_dur = std::time::Duration::from_secs(5);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let read_result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // Read loop exit shape: IdleTimeout (no agent activity).
        assert!(
            matches!(read_result, Err(AcpError::IdleTimeout(_))),
            "expected IdleTimeout once steer was acked + script stayed silent, got {read_result:?}"
        );

        // Ack must be ExpectedRunIdMissing — the steer arm bailed out
        // without writing because active_run_id was None at write time.
        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::ExpectedRunIdMissing) => {}
            other => panic!("expected SteerAck::Err(ExpectedRunIdMissing), got {other:?}"),
        }
    }

    /// Steer with `active_run_id` set writes the JSON-RPC request and
    /// routes the matching response to the ack oneshot as `Success`.
    /// Verifies the wire shape (`sessionId` + `expectedRunId` + `prompt`)
    /// indirectly: the bash script emits a response keyed by the steer
    /// id (0), and `Success` only fires if the read loop matched that
    /// id to its `pending_steer` entry.
    #[tokio::test]
    async fn native_steer_with_active_run_id_routes_response_to_ack() {
        // Script: pause briefly so the test task can install the steer
        // and we can be sure the response doesn't race ahead of the
        // write — then emit the steer response (id=0 because next_id
        // starts at 0 and the steer is the first request the read loop
        // writes), then idle. This is a JSON-RPC success response with
        // a `stopReason` payload (matching the shape goose uses for
        // steer responses in fake_llm.rs).
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"stopReason\":\"end_turn\"}}'; \
                      sleep 10";
        let mut client = spawn_script(script).await;

        // Set active_run_id via a synthesized session_info_update so the
        // steer arm has a non-None value to read at write time.
        let update = session_info_update_msg(Some(serde_json::json!("run-42")));
        let _ = client.handle_session_update(&update);
        assert_eq!(client.active_run_id(), Some("run-42"));

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    prompt_blocks: vec!["test steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        // Drive the read loop. Expected_id 999 will never be emitted by
        // the script so the read loop exits via idle timeout after the
        // steer response is routed to ack.
        let idle = std::time::Duration::from_secs(2);
        let max_dur = std::time::Duration::from_secs(10);
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let read_result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // Read loop exit: IdleTimeout (no further activity after the
        // routed steer response). AgentExited would also be a valid
        // exit if the bash script terminated early; either is fine —
        // what matters is the ack.
        assert!(
            matches!(
                read_result,
                Err(AcpError::IdleTimeout(_)) | Err(AcpError::AgentExited)
            ),
            "expected IdleTimeout or AgentExited after steer ack, got {read_result:?}"
        );

        // Ack must be Success: the steer response (id=0) was routed to
        // pending_steer.ack_tx.
        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Success { .. } => {}
            other => panic!("expected SteerAck::Success, got {other:?}"),
        }
    }

    /// Steer-success renewal keeps the turn alive past the original hard
    /// deadline. This is the red-on-old/green-on-new test for the core bug
    /// fix (acp.rs:1440-1444): without renewal, the read loop returns
    /// `HardTimeout` before the prompt response arrives.
    ///
    /// Timeline:
    ///   t≈0:    read loop starts, `hard_deadline = now + 1s`
    ///   t≈0.5s: script emits steer response (id=0) → Success renewal
    ///           moves `hard_deadline` to `now + 3s` (≈3.5s from start)
    ///   t≈1.5s: script emits prompt response (id=999) → `Ok`
    ///
    /// Old code: `HardTimeout` at t≈1s (before prompt response).
    /// New code: deadline renewed at t≈0.5s → prompt response at t≈1.5s → `Ok`.
    #[tokio::test]
    async fn steer_success_renews_hard_deadline_and_survives_past_original() {
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"stopReason\":\"end_turn\"}}'; \
                      sleep 1; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;

        let update = session_info_update_msg(Some(serde_json::json!("run-99")));
        let _ = client.handle_session_update(&update);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        assert!(
            result.is_ok(),
            "expected Ok (prompt response after renewed deadline), got {result:?}"
        );
        assert_eq!(result.unwrap()["done"], serde_json::json!(true));

        let ack = ack_rx
            .await
            .expect("ack oneshot must have received a SteerAck");
        match ack {
            crate::pool::SteerAck::Success { .. } => {}
            other => panic!("expected SteerAck::Success, got {other:?}"),
        }
    }

    // ── Cross-harness steer transport tests ───────────────────────────────
    //
    // These cover the `_session/steering` transport added alongside the
    // goose-native method: capability capture, transport selection and
    // outcome decoding. The adapter echoes the actual request on its own
    // prompt response, so concurrent runs never share capture files.
    async fn spawn_steer_capture_script(response: &str) -> AcpClient {
        let script = format!(
            r#"IFS= read -r line || exit 1
               printf '%s\n' '{response}'
               printf '{{"jsonrpc":"2.0","id":999,"result":%s}}\n' "$line""#
        );
        spawn_script(&script).await
    }

    async fn run_one_steer(
        client: &mut AcpClient,
    ) -> (Option<serde_json::Value>, crate::pool::SteerAck) {
        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel(1);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        steer_tx
            .try_send(crate::pool::SteerRequest {
                prompt_blocks: vec!["steer body".into()],
                ack_tx,
            })
            .expect("empty steer channel");
        client.install_steer_rx(steer_rx);

        // Only the no-transport case expects silence. Otherwise the adapter
        // completes the prompt as soon as it acknowledges the request.
        let max_dur = std::time::Duration::from_secs(10);
        let idle = if client.active_run_id().is_none() && !client.steering_supported() {
            std::time::Duration::from_millis(800)
        } else {
            max_dur
        };
        let hard_deadline = tokio::time::Instant::now() + max_dur;
        let request = match client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await
        {
            Ok(request) => Some(request),
            Err(AcpError::IdleTimeout(_)) => None,
            Err(error) => panic!("failed to capture steer request: {error}"),
        };
        (
            request,
            ack_rx.await.expect("missing steer acknowledgement"),
        )
    }

    /// Mark a client as having advertised `_meta.steering.supported` without
    /// running a real `initialize` handshake. The capability-parsing tests
    /// cover the handshake itself.
    fn set_steering_supported(client: &mut AcpClient) {
        client.steering_supported = true;
    }

    /// Run `initialize` against a script that replies with `init_result` as
    /// the JSON-RPC result, and return the resulting `steering_supported`.
    async fn steering_supported_after_initialize(init_result: &str) -> bool {
        let script = format!(
            "read -r _init; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{result}}}'; \
             sleep 5",
            result = init_result,
        );
        let mut client = spawn_script(&script).await;
        client
            .initialize()
            .await
            .expect("initialize should succeed");
        client.steering_supported()
    }

    /// Test 1a: an adapter advertising `_meta.steering.supported: true`
    /// (claude-agent-acp `src/acp-agent.ts:1444`, codex-acp
    /// `src/CodexAcpServer.ts:247`) is recorded as steering-capable.
    #[tokio::test]
    async fn initialize_records_steering_supported_when_advertised() {
        let supported = steering_supported_after_initialize(
            r#"{"protocolVersion":2,"agentCapabilities":{},"_meta":{"steering":{"supported":true}}}"#,
        )
        .await;
        assert!(
            supported,
            "_meta.steering.supported: true must set steering_supported"
        );
    }

    /// Test 1b: no `_meta` at all (goose, buzz-agent, any older adapter) must
    /// leave the capability off — this is what keeps a steer off the wire for
    /// agents that never implemented it.
    #[tokio::test]
    async fn initialize_leaves_steering_unsupported_when_meta_absent() {
        let supported =
            steering_supported_after_initialize(r#"{"protocolVersion":2,"agentCapabilities":{}}"#)
                .await;
        assert!(
            !supported,
            "absent _meta must leave steering_supported false"
        );
    }

    /// Test 1c: an explicit `supported: false` is respected, not treated as
    /// "the key exists so it must work".
    #[tokio::test]
    async fn initialize_leaves_steering_unsupported_when_explicitly_false() {
        let supported = steering_supported_after_initialize(
            r#"{"protocolVersion":2,"_meta":{"steering":{"supported":false}}}"#,
        )
        .await;
        assert!(
            !supported,
            "_meta.steering.supported: false must leave steering_supported false"
        );
    }

    /// Test 2: no `active_run_id` + capability advertised → the bytes on the
    /// wire are an `_session/steering` request carrying `sessionId` and
    /// `prompt`, and carrying **no** `expectedRunId` (the adapters reject
    /// unknown required fields, and there is no run id to report anyway).
    #[tokio::test]
    async fn acp_steer_request_omits_expected_run_id_and_carries_session_and_prompt() {
        let mut client = spawn_steer_capture_script(
            r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":"injected"}}"#,
        )
        .await;
        set_steering_supported(&mut client);
        assert!(
            client.active_run_id().is_none(),
            "precondition: no active_run_id"
        );

        let (written, ack) = run_one_steer(&mut client).await;

        let msg = written.expect("steer request must have been written");
        assert_eq!(
            msg["method"].as_str(),
            Some(ACP_STEER_METHOD),
            "must use the cross-adapter steer method; wrote: {msg}"
        );
        assert_eq!(msg["params"]["sessionId"].as_str(), Some("sess-test"));
        assert_eq!(
            msg["params"]["prompt"][0]["text"].as_str(),
            Some("steer body"),
            "prompt must carry the steer body as a text block"
        );
        assert!(
            msg["params"].get("expectedRunId").is_none(),
            "_session/steering must not carry expectedRunId; wrote: {msg}"
        );
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "injected outcome must ack Success, got {ack:?}"
        );
    }

    /// Test 3: goose keeps priority. With both an `active_run_id` and the
    /// advertised capability, the goose method wins — `expectedRunId` is
    /// strictly more precise about which run is being steered.
    #[tokio::test]
    async fn goose_transport_wins_when_both_run_id_and_capability_present() {
        let mut client =
            spawn_steer_capture_script(r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        set_steering_supported(&mut client);
        let update = session_info_update_msg(Some(serde_json::json!("run-77")));
        let _ = client.handle_session_update(&update);

        let (written, ack) = run_one_steer(&mut client).await;

        let msg = written.expect("steer request must have been written");
        assert_eq!(
            msg["method"].as_str(),
            Some(GOOSE_STEER_METHOD),
            "goose method must win when a run id exists; wrote: {msg}"
        );
        assert_eq!(msg["params"]["expectedRunId"].as_str(), Some("run-77"));
        // A bare `{}` result is a success on the goose transport (goose sends
        // no `outcome`) — the OutcomeRejected guard applies only to
        // `_session/steering`.
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "goose success result must ack Success, got {ack:?}"
        );
    }

    /// Test 7: codex-acp's third outcome, `failed`
    /// (`src/AcpExtensions.ts:92`), is a delivery rejection despite being a
    /// JSON-RPC success — release the event and fall back.
    #[tokio::test]
    async fn acp_steer_failed_outcome_acks_outcome_rejected() {
        let mut client =
            spawn_steer_capture_script(r#"{"jsonrpc":"2.0","id":0,"result":{"outcome":"failed"}}"#)
                .await;
        set_steering_supported(&mut client);

        let (_written, ack) = run_one_steer(&mut client).await;

        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::OutcomeRejected { outcome }) => {
                assert_eq!(
                    outcome, "failed",
                    "rejected outcome must report what the agent said, unquoted"
                );
            }
            other => panic!("expected Err(OutcomeRejected), got {other:?}"),
        }
    }

    /// Test 8: **codex `extMethod` silent-loss regression guard.** codex-acp's
    /// ext dispatcher answers unrecognized methods with a bare `{}` — a
    /// JSON-RPC *success*, not `-32601` (`src/CodexAcpServer.ts:255-258`).
    /// Buzz maps `SteerAck::Success` to `queue.remove_event`, so decoding
    /// `{}` as success would delete the user's message with no error, no
    /// fallback, and no log. An absent `outcome` must therefore be a
    /// rejection, which releases the event and fires cancel+merge.
    #[tokio::test]
    async fn acp_steer_missing_outcome_acks_outcome_rejected_and_never_drops_event() {
        let mut client =
            spawn_steer_capture_script(r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        set_steering_supported(&mut client);

        let (_written, ack) = run_one_steer(&mut client).await;

        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::OutcomeRejected { outcome }) => {
                assert_eq!(
                    outcome, "<absent>",
                    "a result with no outcome field must be reported as absent"
                );
            }
            other => panic!(
                "expected Err(OutcomeRejected) for a bare {{}} success — \
                 anything else risks dropping the event, got {other:?}"
            ),
        }
    }

    /// Test 5: `injected` renews the hard deadline, so the turn survives past
    /// its original one. Mirrors
    /// `steer_success_renews_hard_deadline_and_survives_past_original` for
    /// the `_session/steering` transport.
    ///
    /// Timeline: original hard deadline at t≈1s; steer response at t≈0.5s
    /// renews it to t≈3.5s; prompt response at t≈1.5s lands inside it.
    #[tokio::test]
    async fn acp_steer_injected_renews_hard_deadline_and_survives_past_original() {
        let script = "sleep 0.5; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"outcome\":\"injected\"}}'; \
                      sleep 1; \
                      echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;
        set_steering_supported(&mut client);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        assert!(
            result.is_ok(),
            "injected must renew the deadline so the prompt response still lands, got {result:?}"
        );
        assert_eq!(result.unwrap()["done"], serde_json::json!(true));
        let ack = ack_rx.await.expect("ack must be received");
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "injected must ack Success, got {ack:?}"
        );
    }

    /// Test 6: **red/green for the no-renewal rule.** `startedNewTurn` means
    /// the turn Buzz was steering had already ended and the adapter began a
    /// fresh, detached one. It acks `Success` (the message WAS delivered, so
    /// the event must not be redelivered) but must NOT renew the hard
    /// deadline — that clock belongs to a turn which is already settled.
    ///
    /// Same timeline as the `injected` test, so the only difference is the
    /// outcome string: original hard deadline at t≈1s, steer response at
    /// t≈0.5s, prompt response at t≈1.5s. With renewal the prompt response
    /// would land and this returns `Ok`; without renewal the original
    /// deadline fires first and we get `HardTimeout`.
    #[tokio::test]
    async fn acp_steer_started_new_turn_acks_success_without_renewing_hard_deadline() {
        let script = "sleep 0.5; \
             echo '{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"outcome\":\"startedNewTurn\"}}'; \
             sleep 1; \
             echo '{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"done\":true}}'";
        let mut client = spawn_script(script).await;
        set_steering_supported(&mut client);

        let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<crate::pool::SteerRequest>(1);
        client.install_steer_rx(steer_rx);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<crate::pool::SteerAck>();
        let send_task = tokio::spawn(async move {
            steer_tx
                .send(crate::pool::SteerRequest {
                    prompt_blocks: vec!["steer body".into()],
                    ack_tx,
                })
                .await
                .expect("steer_tx send should succeed");
        });

        let idle = std::time::Duration::from_secs(10);
        let max_dur = std::time::Duration::from_secs(3);
        let hard_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let result = client
            .read_until_response_with_idle_timeout("sess-test", 999, idle, hard_deadline, max_dur)
            .await;
        send_task.await.expect("send_task should complete");

        // The original deadline must still fire — renewal here would extend
        // the clock on a turn the adapter has already finished.
        assert!(
            matches!(result, Err(AcpError::HardTimeout { .. })),
            "startedNewTurn must NOT renew the hard deadline, so the original \
             one must still fire; got {result:?}"
        );
        // Delivery still succeeded, so the withheld event must be dropped
        // rather than released — hence Success, not an Err.
        let ack = ack_rx.await.expect("ack must be received");
        assert!(
            matches!(ack, crate::pool::SteerAck::Success { .. }),
            "startedNewTurn is a delivery success, got {ack:?}"
        );
    }

    /// Test 4 (companion to the existing
    /// `native_steer_with_no_active_run_id_acks_expected_run_id_missing`):
    /// no run id AND no advertised capability means nothing is written at
    /// all. This is the gate that keeps a steer off the wire for adapters
    /// that never implemented either method.
    #[tokio::test]
    async fn steer_writes_nothing_when_no_run_id_and_capability_absent() {
        let mut client =
            spawn_steer_capture_script(r#"{"jsonrpc":"2.0","id":0,"result":{}}"#).await;
        assert!(!client.steering_supported(), "precondition: not advertised");
        assert!(
            client.active_run_id().is_none(),
            "precondition: no active_run_id"
        );

        let (written, ack) = run_one_steer(&mut client).await;

        assert!(
            written.is_none(),
            "no transport available must write nothing; wrote: {written:?}"
        );
        match ack {
            crate::pool::SteerAck::Err(crate::pool::SteerError::ExpectedRunIdMissing) => {}
            other => panic!("expected Err(ExpectedRunIdMissing), got {other:?}"),
        }
    }

    // ── Standard ACP prompt-response usage ─────────────────────────────────

    fn prompt_response_usage(
        input: u64,
        output: u64,
        total: u64,
        cached_read: Option<u64>,
        cached_write: Option<u64>,
    ) -> serde_json::Value {
        let mut usage = serde_json::json!({
            "inputTokens": input,
            "outputTokens": output,
            "totalTokens": total,
        });
        if let Some(cached_read) = cached_read {
            usage["cachedReadTokens"] = serde_json::json!(cached_read);
        }
        if let Some(cached_write) = cached_write {
            usage["cachedWriteTokens"] = serde_json::json!(cached_write);
        }
        serde_json::json!({"stopReason": "end_turn", "usage": usage})
    }

    fn standard_cost_update(session_id: &str, cost: f64) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "usage_update",
                    "cost": {"amount": cost, "currency": "USD"}
                }
            }
        })
    }

    fn agy_chunk(message_id: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "agy-session", "update": {
                "sessionUpdate": "agent_message_chunk", "messageId": message_id,
                "content": {"type": "text", "text": text}
            }}
        })
    }

    /// Text posted to the thread comes from `turn_text`. A teammate steering a
    /// shared agent must never see tool calls, tool output, or thoughts there.
    /// Mutation: append tool or thought content to `turn_text` → fails.
    #[tokio::test]
    async fn the_thread_reply_text_excludes_tool_traces_and_thoughts() {
        let update = |update: serde_json::Value| {
            serde_json::json!({"jsonrpc":"2.0","method":"session/update",
                "params":{"sessionId":"s","update":update}})
        };
        let mut client = spawn_inert_client().await;
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"tool_call","toolCallId":"t","title":"TOOL-TITLE",
            "kind":"execute","rawInput":{"command":"cat /secret/TOOL-ARG"}})));
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed",
            "content":[{"type":"content","content":{"type":"text","text":"TOOL-OUTPUT"}}],
            "rawOutput":{"stdout":"TOOL-OUTPUT"}})));
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"THOUGHT"}})));
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"the answer"}})));
        assert_eq!(client.turn_text, "the answer");
    }

    /// A tool-only turn has no message text, yet it ran. A rate limit after
    /// it must not look like a refusal before the turn started.
    /// Mutation: set `turn_started` only for `agent_message_chunk` → fails.
    #[tokio::test]
    async fn tool_activity_marks_the_turn_started_and_metadata_does_not() {
        let update = |update: serde_json::Value| {
            serde_json::json!({"jsonrpc":"2.0","method":"session/update",
                "params":{"sessionId":"s","update":update}})
        };
        let mut client = spawn_inert_client().await;
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"available_commands_update","availableCommands":[]})));
        client.handle_session_update(&update(serde_json::json!({
            "sessionUpdate":"session_info_update"})));
        assert!(!client.turn_started());
        for started in [
            serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"x","kind":"execute"}),
            serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed"}),
            serde_json::json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"t"}}),
            serde_json::json!({"sessionUpdate":"plan","entries":[]}),
            serde_json::json!({"sessionUpdate":"some_future_update"}),
        ] {
            client.turn_started = false;
            client.handle_session_update(&update(started.clone()));
            assert!(client.turn_started(), "{started}");
            assert!(client.turn_text().is_empty());
        }
    }

    #[tokio::test]
    async fn an_agy_turn_ending_on_a_quota_line_is_an_account_limit_error() {
        let end_turn = serde_json::json!({"stopReason": "end_turn"});
        let mut client = spawn_inert_client().await;
        client.agy_last_message = Some(AgyMessage::default());
        client.handle_session_update(&agy_chunk("step-1", "Working on it.\n"));
        client.handle_session_update(&agy_chunk("step-2", "\n⚠ You've reached your "));
        client.handle_session_update(&agy_chunk(
            "step-2",
            "weekly quota limit. Resets 3pm (UTC).\n",
        ));
        let error = client
            .parse_prompt_response("agy-session", &end_turn)
            .unwrap_err();
        let limit =
            crate::account_limit::AccountLimit::of(&crate::pool::PromptOutcome::Error(error));
        assert_eq!(
            limit,
            Some(crate::account_limit::AccountLimit::UsageLimit {
                reset: Some("3pm (UTC)".into())
            })
        );

        // An executor failure that is not a limit, a quoted limit inside a
        // reply, and the same text from another runtime all stay ordinary turns.
        for (agy, text) in [
            (
                true,
                "\n⚠ failed to construct executor: plan model not specified\n",
            ),
            (
                true,
                "agy said \"⚠ You've reached your quota limit.\" yesterday",
            ),
            (false, "\n⚠ You've reached your quota limit.\n"),
        ] {
            let mut client = spawn_inert_client().await;
            client.agy_last_message = agy.then(AgyMessage::default);
            client.handle_session_update(&agy_chunk("step-1", text));
            assert_eq!(
                client
                    .parse_prompt_response("agy-session", &end_turn)
                    .unwrap(),
                StopReason::EndTurn,
                "{text}"
            );
        }
    }

    #[test]
    fn agy_limit_lines_follow_the_executor_error_frame() {
        let downgrade = agy_limit_error(
            "\n⚠ FAILED_PRECONDITION (code 400): Silent model downgrade rejected: requested gemini-4-neon-high, upstream served 3.1-flash-lite-05-2026\n",
        );
        assert!(matches!(
            downgrade,
            Some(AcpError::ModelDowngrade { ref requested, ref served })
                if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
        ));
        assert!(model_version_matches("gemini-4-neon-high", "gemini-4-neon"));
        assert!(!model_version_matches(
            "gemini-4-neon-high",
            "3.1-flash-lite-05-2026"
        ));
        assert!(!model_version_matches(
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite"
        ));
        assert!(agy_limit_error("⚠ 5-hour usage limit reached").is_some());
        let credits = agy_limit_error("⚠ You're out of usage credits").unwrap();
        assert_eq!(
            crate::account_limit::AccountLimit::of(&crate::pool::PromptOutcome::Error(credits)),
            Some(crate::account_limit::AccountLimit::OutOfCredits),
        );
        assert!(
            agy_limit_error("⚠️ agent executor error: You've reached your quota limit.\n")
                .is_some()
        );
        assert!(agy_limit_error("Done.\n⚠ You've reached your quota limit.\n").is_some());
        assert!(agy_limit_error("You've reached your quota limit.").is_none());
        assert!(agy_limit_error("⚠ You've reached your quota limit.\nThen I retried.").is_none());
        let mut long = AgyMessage::default();
        long.push(Some("m"), &"é".repeat(AGY_MESSAGE_TAIL));
        long.push(Some("m"), "\n⚠ 5-hour usage limit reached\n");
        assert!(long.tail.len() <= AGY_MESSAGE_TAIL);
        assert!(agy_limit_error(&long.tail).is_some());
    }

    #[test]
    fn model_version_matching_alias_placeholder_and_unrelated_family_controls() {
        assert!(model_version_matches(
            "models/gemini-4-neon-high:nitro[1m]",
            "gemini-4-neon-2026-05-01"
        ));
        assert!(!model_version_matches("", "gemini-4-neon"));
        assert!(!model_version_matches("gemini-", "gemini-4-neon"));
        assert!(!model_version_matches("gemini-4-neon", ""));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_",
            "gemini-4-neon"
        ));
        assert!(model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "gemini-4-neon"
        ));
        assert!(model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "4-neon-05-2026"
        ));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "3.1-flash-lite-05-2026"
        ));
        assert!(!model_version_matches(
            "MODEL_PLACEHOLDER_M37",
            "claude-opus-4-6"
        ));
        assert!(!model_version_matches("MODEL_PLACEHOLDER_M37", "gpt-5"));
        assert!(!model_version_matches(
            "gemini-4-neon-high",
            "gemini-3.1-pro"
        ));
        assert!(!model_version_matches(
            "gemini-4-neon-high",
            "claude-opus-4-6"
        ));
        assert!(!model_version_matches(
            "gemini-4-neon",
            "gemini-4-neon-lite"
        ));
    }

    #[test]
    fn guard_setup_transport_errors_do_not_signal_model_failure() {
        for message in [
            "connection refused",
            "TLS handshake timed out",
            "unexpected EOF",
        ] {
            assert!(matches!(
                agent_error_from_json(&serde_json::json!({"message":message})),
                AcpError::AgentError { .. }
            ));
            let warning = format!("⚠ {message}");
            assert!(agy_limit_error(&warning).is_none());
            assert!(agy_downgrade_error(&warning).is_none());
        }
    }

    #[test]
    fn guard_rejections_distinguish_unverified_requests_and_responses() {
        for (message, before_upstream) in [
            ("Model request unverified: unverified(missing_request_model)", true),
            ("Model response unverified: unverified(missing_model_version)", false),
            ("Model response unverified: unverified(upstream_error)", false),
            ("Model response unverified: unverified(verification_timeout)", false),
            ("Silent model downgrade rejected: requested unverified(missing_request_model), upstream served unverified(blocked_before_upstream)", true),
            ("Silent model downgrade rejected: requested neon, upstream served unverified(malformed_response)", false),
        ] {
            let warning = format!("⚠ FAILED_PRECONDITION: {message}");
            for error in [
                agent_error_from_json(&serde_json::json!({"message":message})),
                agent_error_from_json(&serde_json::json!({"message":"failed","data":{"message":message}})),
                agy_limit_error(&warning).unwrap(),
                agy_downgrade_error(&warning).unwrap(),
            ] {
                assert!(matches!((before_upstream, error),
                    (true, AcpError::ModelRequestUnverified) | (false, AcpError::ModelResponseUnverified)));
            }
        }
    }

    #[tokio::test]
    async fn downgrade_detection_rejects_max_tokens_and_max_turn_requests_while_preserving_cancellation(
    ) {
        let mut client = spawn_inert_client().await;
        client.record_session_new_model_state(
            "sess-1",
            &serde_json::json!({
                "sessionId": "sess-1",
                "configOptions": [{
                    "configId": "primary-model",
                    "category": "model",
                    "currentValue": "gemini-4-neon-high",
                    "options": [{"value": "gemini-4-neon-high"}]
                }]
            }),
        );

        // Known mismatch from session/update must fail closed before max_tokens and max_turn_requests.
        for stop_reason in ["max_tokens", "max_turn_requests", "end_turn"] {
            client.active_prompt_session_id = Some("sess-1".to_owned());
            client.turn_model_downgrade = None;
            client.handle_session_update(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "downgraded text" },
                        "_meta": { "modelVersion": "3.1-flash-lite-05-2026" }
                    }
                }
            }));
            client.active_prompt_session_id = None;
            let err = client
                .parse_prompt_response("sess-1", &serde_json::json!({ "stopReason": stop_reason }))
                .expect_err("mismatch must reject non-cancelled completion");
            assert!(
                matches!(
                    err,
                    AcpError::ModelDowngrade { ref requested, ref served }
                        if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
                ),
                "unexpected error for {stop_reason}: {err:?}"
            );
        }

        // Result-level _meta mismatch must also fail closed on max_tokens / max_turn_requests.
        for stop_reason in ["max_tokens", "max_turn_requests"] {
            let err = client
                .parse_prompt_response(
                    "sess-1",
                    &serde_json::json!({
                        "stopReason": stop_reason,
                        "_meta": { "modelVersion": "3.1-flash-lite-05-2026" }
                    }),
                )
                .expect_err("result-level mismatch must fail closed");
            assert!(matches!(err, AcpError::ModelDowngrade { .. }), "{err:?}");
        }

        // Genuine cancellation must be preserved even if a mismatch was observed before cancel,
        // and must clear turn_model_downgrade so it never leaks into the next turn.
        client.active_prompt_session_id = Some("sess-1".to_owned());
        client.handle_session_update(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "partial" },
                    "_meta": { "modelVersion": "3.1-flash-lite-05-2026" }
                }
            }
        }));
        client.active_prompt_session_id = None;
        let cancelled = client
            .parse_prompt_response("sess-1", &serde_json::json!({ "stopReason": "cancelled" }))
            .expect("genuine cancellation must stay Ok(Cancelled)");
        assert_eq!(cancelled, StopReason::Cancelled);
        assert!(
            client.turn_model_downgrade.is_none(),
            "cancelled turn must clear pending downgrade state"
        );
    }

    #[tokio::test]
    async fn model_tracking_isolates_two_sessions_adapter_option_ids_late_updates_and_rejected_switches(
    ) {
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      if [ -z "${n:-}" ]; then
        n=1
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-a","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high","options":[{"value":"gemini-4-neon-high"}]},{"configId":"fallback-model","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"}]}]}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-b","configOptions":[{"configId":"custom-model-opt","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"},{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      fi
      ;;
    *'"method":"session/set_config_option"'*)
      case "$line" in
        *'"value":"rejected-model"'*)
          printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"invalid model option"}}\n' "$id"
          ;;
        *'"configId":"fallback-model"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high"},{"configId":"fallback-model","category":"model","currentValue":"gemini-3.1-pro"}]}}\n' "$id"
          ;;
        *'"configId":"custom-model-opt"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"custom-model-opt","category":"model","currentValue":"gemini-4-neon-high"}]}}\n' "$id"
          ;;
      esac
      ;;
    *'"method":"session/set_model"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"model rejected"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      case "$line" in
        *'"sessionId":"sess-b"'*)
          # Late update from sess-a carrying a mismatch must NOT poison sess-b.
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-a","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"stale"},"_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}}\n'
          # Matching update for sess-b succeeds.
          printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-b","update":{"sessionUpdate":"config_option_update","configOptions":[{"configId":"custom-model-opt","currentValue":"gemini-4-neon"}]}}}\n'
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
          ;;
        *'"sessionId":"sess-a"'*)
          if [ -z "${a_turn:-}" ]; then
            a_turn=1
            # primary-model carries a different value, but active resolved option is fallback-model (matching).
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-a","update":{"sessionUpdate":"config_option_update","configOptions":[{"configId":"primary-model","currentValue":"gemini-4-neon-high"},{"configId":"fallback-model","currentValue":"gemini-3.1-pro"}]}}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
          else
            # Adapter-defined fallback-model drifts without repeating category: "model".
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-a","update":{"sessionUpdate":"config_option_update","configOptions":[{"configId":"fallback-model","currentValue":"3.1-flash-lite-05-2026"}]}}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
          fi
          ;;
      esac
      ;;
  esac
done
"#;
        let mut client =
            AcpClient::spawn("bash", &["-c".to_string(), script.to_string()], &[], false)
                .await
                .expect("spawn fake ACP server");

        let sa = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session a")
            .session_id;
        assert_eq!(sa, "sess-a");
        let sb = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session b")
            .session_id;
        assert_eq!(sb, "sess-b");

        // Select adapter-defined option IDs on both sessions.
        client
            .session_set_config_option(&sa, "fallback-model", "gemini-3.1-pro")
            .await
            .expect("accept fallback-model on sess-a");
        client
            .session_set_config_option(&sb, "custom-model-opt", "gemini-4-neon-high")
            .await
            .expect("accept custom-model-opt on sess-b");

        // Rejected switches must NOT overwrite accepted model selections.
        assert!(client
            .session_set_config_option(&sb, "custom-model-opt", "rejected-model")
            .await
            .is_err());
        assert!(client
            .session_set_model(&sa, "rejected-unstable-model")
            .await
            .is_err());

        // Late update arriving between prompts must NOT poison the next turn.
        client.handle_session_update(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-b",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "between turns" },
                    "_meta": { "modelVersion": "3.1-flash-lite-05-2026" }
                }
            }
        }));
        assert!(client.turn_model_downgrade.is_none());

        let timeout = std::time::Duration::from_secs(5);
        // Prompt on sess-b: ignores late sess-a mismatch, accepts matching custom-model-opt.
        assert_eq!(
            client
                .session_prompt_with_idle_timeout(&sb, "hi b", timeout, timeout)
                .await
                .expect("sess-b must succeed"),
            StopReason::EndTurn
        );
        // Prompt 1 on sess-a: resolves only fallback-model, no false positive from primary-model.
        assert_eq!(
            client
                .session_prompt_with_idle_timeout(&sa, "hi a1", timeout, timeout)
                .await
                .expect("sess-a turn 1 must succeed"),
            StopReason::EndTurn
        );
        // Prompt 2 on sess-a: detects drift on adapter-defined fallback-model even without category.
        let err = client
            .session_prompt_with_idle_timeout(&sa, "hi a2", timeout, timeout)
            .await
            .expect_err("sess-a turn 2 must fail closed on fallback-model drift");
        assert!(
            matches!(
                err,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-3.1-pro" && served == "3.1-flash-lite-05-2026"
            ),
            "unexpected error: {err:?}"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn agy_completion_handles_actual_transient_attempt_1_and_terminal_rejection_messages_and_prior_output(
    ) {
        let transient_msg = "Transient silent model downgrade rejected (attempt 1): requested gemini-4-neon-high, upstream served 3.1-flash-lite-05-2026";
        let terminal_msg = "Silent model downgrade rejected: requested gemini-4-neon-high, upstream served 3.1-flash-lite-05-2026";

        // 1. JSON-RPC error payloads carrying either actual gemini-guard message map to ModelDowngrade.
        for msg in [transient_msg, terminal_msg] {
            let err = agent_error_from_json(&serde_json::json!({
                "code": -32603,
                "message": msg,
            }));
            assert!(
                matches!(
                    err,
                    AcpError::ModelDowngrade { ref requested, ref served }
                        if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
                ),
                "agent_error_from_json failed for {msg:?}: {err:?}"
            );
        }

        // 2. End-turn ACP completion via agy assistant message chunks:
        //    - actual transient attempt 1 notice -> ModelDowngrade
        //    - prior assistant text followed by terminal notice -> ModelDowngrade
        //    - prior transient attempt 1 notice followed by successful retry output -> Ok(EndTurn)
        let mut client = spawn_inert_client().await;
        client.agy_last_message = Some(AgyMessage::default());

        for (case_name, chunks, expect_downgrade) in [
            (
                "transient attempt 1 on end_turn",
                vec![format!("⚠ UNAVAILABLE (code 503): {transient_msg}\n")],
                true,
            ),
            (
                "prior output then terminal rejection on end_turn",
                vec![
                    "Partial answer before failure.\n".to_owned(),
                    format!("⚠ FAILED_PRECONDITION (code 400): {terminal_msg}\n"),
                ],
                true,
            ),
            (
                "transient attempt 1 warning recovered by retry output on end_turn",
                vec![
                    format!("⚠ {transient_msg}\n"),
                    "Retried on Neon and succeeded.".to_owned(),
                ],
                false,
            ),
        ] {
            client.active_prompt_session_id = Some("sess-agy".to_owned());
            client.turn_model_downgrade = None;
            if let Some(m) = client.agy_last_message.as_mut() {
                *m = AgyMessage::default();
            }
            for chunk in chunks {
                client.handle_session_update(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "sess-agy",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": "m-1",
                            "content": { "type": "text", "text": chunk }
                        }
                    }
                }));
            }
            client.active_prompt_session_id = None;
            let res = client.parse_prompt_response(
                "sess-agy",
                &serde_json::json!({ "stopReason": "end_turn" }),
            );
            if expect_downgrade {
                let err = res.expect_err(case_name);
                assert!(
                    matches!(
                        err,
                        AcpError::ModelDowngrade { ref requested, ref served }
                            if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
                    ),
                    "{case_name}: unexpected {err:?}"
                );
            } else {
                assert_eq!(res.expect(case_name), StopReason::EndTurn, "{case_name}");
            }
        }
    }

    #[tokio::test]
    async fn mismatched_session_updates_do_not_mutate_turn_started_or_turn_text_while_missing_id_still_works(
    ) {
        let mut client = spawn_inert_client().await;
        client.agy_last_message = Some(AgyMessage::default());
        client.active_prompt_session_id = Some("sess-b".to_owned());
        client.turn_started = false;
        client.turn_text.clear();

        // Explicitly mismatched session updates must NOT touch turn_started, turn_text,
        // agy_last_message, or return true for tool_call idle reset.
        let chunk_res = client.handle_session_update(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-a",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "m-stale",
                    "content": { "type": "text", "text": "Needs you: stale decision from sess-a" }
                }
            }
        }));
        assert!(!chunk_res);
        assert!(
            !client.turn_started(),
            "mismatched session update must NOT set turn_started"
        );
        assert!(
            client.turn_text().is_empty(),
            "mismatched session update must NOT pollute turn_text"
        );
        assert!(
            client.agy_last_message.as_ref().unwrap().tail.is_empty(),
            "mismatched session update must NOT pollute agy_last_message"
        );

        let tool_res = client.handle_session_update(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-a",
                "update": {
                    "sessionUpdate": "tool_call",
                    "title": "stale-tool",
                    "kind": "execute"
                }
            }
        }));
        assert!(!tool_res, "mismatched tool_call must NOT reset idle clock");
        assert!(!client.turn_started());

        // Missing-ID compatibility: an update omitting params.sessionId still applies.
        let compat_res = client.handle_session_update(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Missing-id update accepted." }
                }
            }
        }));
        assert!(!compat_res);
        assert!(client.turn_started());
        assert_eq!(client.turn_text(), "Missing-id update accepted.");
    }

    #[tokio::test]
    async fn successful_switch_response_reporting_another_model_is_rejected_and_preserves_prior_selection(
    ) {
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-1","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-3.1-pro","options":[{"value":"gemini-3.1-pro"},{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      # Returns JSON-RPC Ok, but reports a downgraded selected model in configOptions!
      printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"configId":"primary-model","category":"model","currentValue":"3.1-flash-lite-05-2026"}]}}\n' "$id"
      ;;
    *'"method":"session/set_model"'*)
      # Returns JSON-RPC Ok, but reports a downgraded selected model in models.currentModelId!
      printf '{"jsonrpc":"2.0","id":%s,"result":{"models":{"currentModelId":"3.1-flash-lite-05-2026"}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      if [ -z "${turn:-}" ]; then
        turn=1
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"modelVersion":"gemini-3.1-pro"}}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}\n' "$id"
      fi
      ;;
  esac
done
"#;
        let mut client =
            AcpClient::spawn("bash", &["-c".to_string(), script.to_string()], &[], false)
                .await
                .expect("spawn fake ACP server");

        let sid = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session/new")
            .session_id;
        assert_eq!(sid, "sess-1");

        // Ok config_option switch response reporting another selected model must reject AND keep prior selection.
        let err1 = client
            .session_set_config_option(&sid, "primary-model", "gemini-4-neon-high")
            .await
            .expect_err("conflicting Ok config_option response must reject");
        assert!(
            matches!(
                err1,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
            ),
            "unexpected err1: {err1:?}"
        );

        // Ok set_model switch response reporting another selected model must reject AND keep prior selection.
        let err2 = client
            .session_set_model(&sid, "gemini-4-neon-high")
            .await
            .expect_err("conflicting Ok set_model response must reject");
        assert!(
            matches!(
                err2,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
            ),
            "unexpected err2: {err2:?}"
        );

        let timeout = std::time::Duration::from_secs(5);
        // Preserved prior selection ("gemini-3.1-pro") accepts matching turn cleanly.
        assert_eq!(
            client
                .session_prompt_with_idle_timeout(&sid, "clean turn", timeout, timeout)
                .await
                .expect("preserved prior selection must match"),
            StopReason::EndTurn
        );
        // And rejects drift against the preserved prior selection ("gemini-3.1-pro").
        let err3 = client
            .session_prompt_with_idle_timeout(&sid, "downgraded turn", timeout, timeout)
            .await
            .expect_err("preserved prior selection must catch drift");
        assert!(
            matches!(
                err3,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-3.1-pro" && served == "3.1-flash-lite-05-2026"
            ),
            "unexpected err3: {err3:?}"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn observed_downgrade_survives_generic_terminal_rpc_error_in_prompt_and_idle_cleanup_while_cancel_keeps_precedence(
    ) {
        let script = r#"
turn=0
prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"sess-rpc","configOptions":[{"configId":"primary-model","category":"model","currentValue":"gemini-4-neon-high","options":[{"value":"gemini-4-neon-high"}]}]}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      turn=$((turn + 1))
      prompt_id="$id"
      if [ "$turn" -eq 1 ]; then
        # Turn 1: observed downgrade followed by generic terminal JSON-RPC error.
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-rpc","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial"},"_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}}\n'
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"Internal error"}}\n' "$id"
      elif [ "$turn" -eq 2 ]; then
        # Turn 2: observed downgrade, stall until idle timeout, then generic JSON-RPC error on cancel.
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-rpc","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"stalled"},"_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}}\n'
      elif [ "$turn" -eq 3 ]; then
        # Turn 3: observed downgrade, stall until idle timeout, then genuine cancelled on cancel.
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-rpc","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"stalled-cancel"},"_meta":{"modelVersion":"3.1-flash-lite-05-2026"}}}}\n'
      elif [ "$turn" -eq 4 ]; then
        # Turn 4: clean turn after cancelled turn (verifies pending downgrade was cleared).
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","_meta":{"modelVersion":"gemini-4-neon"}}}\n' "$id"
      else
        # Turn 5: control generic JSON-RPC error with NO observed downgrade stays AgentError.
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"Internal error"}}\n' "$id"
      fi
      ;;
    *'"method":"session/cancel"'*)
      if [ "$turn" -eq 2 ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"Internal error"}}\n' "$prompt_id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$prompt_id"
      fi
      ;;
  esac
done
"#;
        let mut client =
            AcpClient::spawn("bash", &["-c".to_string(), script.to_string()], &[], false)
                .await
                .expect("spawn fake ACP server");
        let sid = client
            .session_new_full("/tmp", vec![], None, None)
            .await
            .expect("session/new")
            .session_id;

        let normal_timeout = std::time::Duration::from_secs(5);
        let short_idle = std::time::Duration::from_millis(80);

        // 1. Normal prompt: observed downgrade survives generic JSON-RPC error.
        let err1 = client
            .session_prompt_with_idle_timeout(&sid, "t1", normal_timeout, normal_timeout)
            .await
            .expect_err("turn 1 must fail closed as ModelDowngrade");
        assert!(
            matches!(
                err1,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
            ),
            "turn 1 expected ModelDowngrade, got {err1:?}"
        );

        // 2. Idle cleanup drain: observed downgrade survives generic JSON-RPC error on drain.
        let err2_idle = client
            .session_prompt_with_idle_timeout(&sid, "t2", short_idle, normal_timeout)
            .await
            .expect_err("turn 2 must hit idle timeout");
        assert!(
            matches!(err2_idle, AcpError::IdleTimeout(_)),
            "{err2_idle:?}"
        );
        let err2_drain = client
            .cancel_with_cleanup(&sid, short_idle)
            .await
            .expect_err("turn 2 drain must promote observed downgrade over generic RPC error");
        assert!(
            matches!(
                err2_drain,
                AcpError::ModelDowngrade { ref requested, ref served }
                    if requested == "gemini-4-neon-high" && served == "3.1-flash-lite-05-2026"
            ),
            "turn 2 drain expected ModelDowngrade, got {err2_drain:?}"
        );

        // 3. Genuine cancellation precedence over observed downgrade on drain.
        let err3_idle = client
            .session_prompt_with_idle_timeout(&sid, "t3", short_idle, normal_timeout)
            .await
            .expect_err("turn 3 must hit idle timeout");
        assert!(
            matches!(err3_idle, AcpError::IdleTimeout(_)),
            "{err3_idle:?}"
        );
        let stop3 = client
            .cancel_with_cleanup(&sid, short_idle)
            .await
            .expect("genuine cancellation must retain precedence");
        assert_eq!(stop3, StopReason::Cancelled);

        // 4. Next clean turn succeeds (no stale downgrade leaked from turn 3).
        let stop4 = client
            .session_prompt_with_idle_timeout(&sid, "t4", normal_timeout, normal_timeout)
            .await
            .expect("turn 4 clean completion");
        assert_eq!(stop4, StopReason::EndTurn);

        // 5. Control: generic RPC error without observed downgrade remains AgentError.
        let err5 = client
            .session_prompt_with_idle_timeout(&sid, "t5", normal_timeout, normal_timeout)
            .await
            .expect_err("turn 5 must return AgentError");
        assert!(
            matches!(err5, AcpError::AgentError { code: -32603, .. }),
            "turn 5 expected AgentError(-32603), got {err5:?}"
        );

        client.shutdown().await;
    }

    #[tokio::test]
    async fn claude_prompt_response_usage_merges_with_cumulative_cost() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("claude-session");
        client.standard_usage.begin_turn("claude-session");
        client.handle_session_update(&standard_cost_update("claude-session", 0.042));
        assert_eq!(
            client
                .parse_prompt_response(
                    "claude-session",
                    &prompt_response_usage(100, 20, 175, Some(30), Some(25)),
                )
                .unwrap(),
            StopReason::EndTurn
        );

        let usage = client.take_turn_usage().expect("prompt usage");
        assert!(usage.delta_reliable, "response tokens need no baseline");
        assert_eq!(usage.turn_input_tokens, Some(155));
        assert_eq!(usage.turn_output_tokens, Some(20));
        assert_eq!(
            usage.turn_total_tokens, None,
            "Claude total is adapter-derived"
        );
        assert_eq!(usage.turn_cache_read_tokens, Some(30));
        assert_eq!(usage.turn_cache_write_tokens, Some(25));
        assert_eq!(usage.turn_cost_usd, Some(0.042));
        assert_eq!(usage.cumulative_cost_usd, Some(0.042));
        assert_eq!(usage.cumulative_input_tokens, None);
        assert_eq!(usage.cumulative_output_tokens, None);
    }

    #[tokio::test]
    async fn codex_prompt_response_usage_preserves_provider_total_without_cost() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Codex);
        client.standard_usage.begin_turn("codex-session");
        client.handle_session_update(&standard_cost_update("codex-session", 0.042));
        client
            .parse_prompt_response(
                "codex-session",
                &prompt_response_usage(90, 10, 140, Some(40), None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("prompt usage");
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, Some(130));
        assert_eq!(usage.turn_output_tokens, Some(10));
        assert_eq!(usage.turn_total_tokens, Some(140));
        assert_eq!(usage.turn_cache_read_tokens, Some(40));
        assert_eq!(usage.turn_cache_write_tokens, None);
        assert_eq!(
            usage.cumulative_cost_usd, None,
            "Codex cost update is ignored"
        );
        assert_eq!(usage.cumulative_input_tokens, None);
        assert_eq!(usage.cumulative_output_tokens, None);
    }

    #[tokio::test]
    async fn standard_prompt_input_overflow_fails_closed() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.standard_usage.begin_turn("overflow-session");
        client
            .parse_prompt_response(
                "overflow-session",
                &prompt_response_usage(u64::MAX, 10, u64::MAX, Some(1), None),
            )
            .unwrap();

        assert!(
            client.take_turn_usage().is_none(),
            "overflow without another valid signal must not emit all-null usage"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_named_adapter_wire_lifecycle_records_prompt_and_cost() {
        let script = r#"
            read -r REQ
            ID=$(printf '%s' "$REQ" | sed -E 's/.*"id":([0-9]+).*/\1/')
            echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"wire-session","update":{"sessionUpdate":"usage_update","cost":{"amount":0.5,"currency":"USD"}}}}'
            echo '{"jsonrpc":"2.0","id":'"$ID"',"result":{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":3,"totalTokens":10,"cachedReadTokens":2}}}'
            sleep 1
        "#;
        let (mut client, dir) = spawn_named_script("claude-code", script).await;
        assert_eq!(client.standard_adapter, Some(StandardAdapterKind::Claude));
        client.notify_session_spawned("wire-session");

        let stop = client
            .session_prompt_with_idle_timeout(
                "wire-session",
                "hello",
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("wire prompt");
        assert_eq!(stop, StopReason::EndTurn);

        let usage = client.take_turn_usage().expect("wire usage");
        assert_eq!(usage.turn_seq, 1);
        assert_eq!(usage.turn_input_tokens, Some(9));
        assert_eq!(usage.turn_output_tokens, Some(3));
        assert_eq!(usage.turn_cost_usd, Some(0.5));
        assert_eq!(usage.cumulative_cost_usd, Some(0.5));
        drop(client);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn claude_cost_only_record_survives_missing_prompt_usage() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("cost-only-session");
        client.standard_usage.begin_turn("cost-only-session");
        client.handle_session_update(&standard_cost_update("cost-only-session", 0.125));

        let usage = client.take_turn_usage().expect("cost-only usage");
        assert_eq!(usage.turn_seq, 1);
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, None);
        assert_eq!(usage.turn_cost_usd, Some(0.125));
        assert_eq!(usage.cumulative_cost_usd, Some(0.125));
    }

    #[tokio::test]
    async fn attached_claude_session_does_not_invent_first_cost_delta() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.standard_usage.begin_turn("attached-session");
        client.handle_session_update(&standard_cost_update("attached-session", 1.25));
        client
            .parse_prompt_response(
                "attached-session",
                &prompt_response_usage(10, 2, 12, None, None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("attached usage");
        assert_eq!(usage.turn_cost_usd, None);
        assert_eq!(usage.cumulative_cost_usd, Some(1.25));
    }

    #[tokio::test]
    async fn standard_usage_two_prompts_preserve_both_monotonic_sequences() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.notify_session_spawned("two-prompt-session");

        client.standard_usage.begin_turn("two-prompt-session");
        client.handle_session_update(&standard_cost_update("two-prompt-session", 0.1));
        client
            .parse_prompt_response(
                "two-prompt-session",
                &prompt_response_usage(10, 2, 12, None, None),
            )
            .unwrap();
        let initial = client.take_turn_usage().expect("initial prompt usage");

        client.standard_usage.begin_turn("two-prompt-session");
        client.handle_session_update(&standard_cost_update("two-prompt-session", 0.25));
        client
            .parse_prompt_response(
                "two-prompt-session",
                &prompt_response_usage(20, 3, 23, None, None),
            )
            .unwrap();
        let user = client.take_turn_usage().expect("user prompt usage");

        assert_eq!((initial.turn_seq, user.turn_seq), (1, 2));
        assert_eq!(
            (initial.turn_input_tokens, user.turn_input_tokens),
            (Some(10), Some(20))
        );
        assert_eq!(
            (initial.turn_cost_usd, user.turn_cost_usd),
            (Some(0.1), Some(0.15))
        );
    }

    #[tokio::test]
    async fn goose_usage_stays_exclusive_and_drains_standard_usage() {
        let mut client = spawn_inert_client().await;
        client.standard_adapter = Some(StandardAdapterKind::Claude);
        client.goose_usage.begin_turn("goose-session");
        client.standard_usage.begin_turn("goose-session");
        client.handle_goose_usage_update(&goose_usage_update_msg("goose-session", 1000, 200, None));
        client
            .parse_prompt_response(
                "goose-session",
                &prompt_response_usage(100, 20, 120, None, None),
            )
            .unwrap();

        let usage = client.take_turn_usage().expect("goose usage");
        assert_eq!(usage.cumulative_input_tokens, Some(1000));
        assert_eq!(
            usage.turn_input_tokens, None,
            "goose first delta remains exclusive"
        );
        assert!(
            client.take_turn_usage().is_none(),
            "standard usage was drained"
        );
    }

    // ── Goose usage notification integration ──────────────────────────────

    /// Build a `_goose/unstable/session/update` JSON-RPC notification.
    fn goose_usage_update_msg(
        session_id: &str,
        input: u64,
        output: u64,
        cost: Option<f64>,
    ) -> serde_json::Value {
        let mut update = serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": input + output,
            "contextLimit": 200000u64,
            "accumulatedInputTokens": input,
            "accumulatedOutputTokens": output,
        });
        if let Some(c) = cost {
            update["accumulatedCost"] = serde_json::json!(c);
        }
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "_goose/unstable/session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        })
    }

    #[tokio::test]
    async fn goose_usage_notification_recorded_and_take_returns_usage() {
        let mut client = spawn_inert_client().await;
        assert!(client.take_turn_usage().is_none(), "starts empty");

        // begin_turn before sending the prompt — mirrors the real call flow.
        client.goose_usage.begin_turn("s1");
        let msg = goose_usage_update_msg("s1", 1000, 200, Some(0.01));
        client.handle_goose_usage_update(&msg);

        let usage = client
            .take_turn_usage()
            .expect("usage should be present after notification");
        assert_eq!(usage.session_id, "s1");
        assert_eq!(usage.turn_seq, 1);
        assert!(!usage.delta_reliable, "first turn must be unreliable");
        assert_eq!(usage.cumulative_input_tokens, Some(1000));
        assert_eq!(usage.cumulative_output_tokens, Some(200));
        assert_eq!(usage.cumulative_cost_usd, Some(0.01));

        // Second take must be None.
        assert!(
            client.take_turn_usage().is_none(),
            "take after drain is None"
        );
    }

    #[tokio::test]
    async fn goose_usage_second_turn_delta_reliable() {
        let mut client = spawn_inert_client().await;
        // Turn 1.
        client.goose_usage.begin_turn("s2");
        client.handle_goose_usage_update(&goose_usage_update_msg("s2", 1000, 200, None));
        let _ = client.take_turn_usage();
        // Turn 2.
        client.goose_usage.begin_turn("s2");
        client.handle_goose_usage_update(&goose_usage_update_msg("s2", 1800, 450, None));
        let usage = client.take_turn_usage().expect("turn 2 usage");
        assert!(usage.delta_reliable);
        assert_eq!(usage.turn_input_tokens, Some(800));
        assert_eq!(usage.turn_output_tokens, Some(250));
    }

    #[tokio::test]
    async fn goose_usage_malformed_notification_does_not_panic() {
        let mut client = spawn_inert_client().await;
        // Missing params entirely.
        let bad = serde_json::json!({"jsonrpc":"2.0","method":"_goose/unstable/session/update"});
        client.handle_goose_usage_update(&bad);
        assert!(client.take_turn_usage().is_none());

        // params present but wrong shape.
        let bad2 = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "_goose/unstable/session/update",
            "params": { "oops": true }
        });
        client.handle_goose_usage_update(&bad2);
        assert!(client.take_turn_usage().is_none());
    }

    #[test]
    fn agent_error_from_json_falls_back_to_full_json_when_message_missing() {
        // Errors without a string `message` field (e.g. only a `data` field) must
        // not be silently truncated to "unknown error" — the full JSON is preserved.
        let error = serde_json::json!({"code": -32000, "data": "quota exceeded"});
        match super::agent_error_from_json(&error) {
            AcpError::AgentError { code, message, .. } => {
                assert_eq!(code, -32000);
                assert!(
                    message.contains("quota exceeded"),
                    "expected full JSON in message, got: {message}"
                );
            }
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    #[test]
    fn agent_error_from_json_uses_message_field_when_present() {
        let error = serde_json::json!({"code": -32001, "message": "auth denied"});
        match super::agent_error_from_json(&error) {
            AcpError::AgentError {
                code,
                message,
                data,
            } => {
                assert_eq!(code, -32001);
                assert_eq!(message, "auth denied");
                assert_eq!(data, None);
            }
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    #[test]
    fn agent_error_from_json_keeps_structured_data_beside_generic_message() {
        // codex-acp 2.1.1 reports an empty ChatGPT workspace this way; the
        // reason is only in `data`.
        let error = serde_json::json!({
            "code": -32603,
            "message": "Internal error",
            "data": {
                "message": "Your workspace is out of credits. Add credits to continue.",
                "codexErrorInfo": "usageLimitExceeded"
            }
        });
        match super::agent_error_from_json(&error) {
            AcpError::AgentError {
                code,
                message,
                data,
            } => {
                assert_eq!(code, -32603);
                assert_eq!(message, "Internal error");
                assert_eq!(data, Some(error["data"].clone()));
            }
            other => panic!("expected AgentError, got {other:?}"),
        }
    }

    // ── build_codex_config_env ────────────────────────────────────────────────

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const GENERATED: &str = r#"{"sandbox_workspace_write":{"network_access":true}}"#;

    #[test]
    fn build_codex_config_env_returns_none_when_no_codex_config_in_extra_env() {
        // Non-Codex agents: extra_env has no CODEX_CONFIG → None regardless of signal.
        let extra = env(&[("GOOSE_PROVIDER", "openai")]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "no CODEX_CONFIG in extra_env must return None"
        );
    }

    #[test]
    fn build_codex_config_env_generated_only_single_entry_with_signal_true_merges_with_parent() {
        // No persona: Buzz injects one CODEX_CONFIG; signal=true.
        // Parent may have its own CODEX_CONFIG — deep_merge applies, network_access forced.
        let extra = env(&[("CODEX_CONFIG", GENERATED)]);
        let parent =
            r#"{"some_operator_key":"val","sandbox_workspace_write":{"operator_key":"keep"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // network_access forced true even though only one entry in extra_env.
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true with signal=true"
        );
        // Operator key preserved via deep_merge.
        assert_eq!(
            v["sandbox_workspace_write"]["operator_key"], "keep",
            "operator nested key must survive"
        );
        assert_eq!(
            v["some_operator_key"], "val",
            "operator top-level key must survive"
        );
    }

    #[test]
    fn build_codex_config_env_persona_only_signal_false_returns_none() {
        // Persona set CODEX_CONFIG; Buzz did not inject a generated overlay (signal=false).
        // Must return None — no merging, no sandbox widening.
        let persona = r#"{"some_feature":"on"}"#;
        let extra = env(&[("CODEX_CONFIG", persona)]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "persona-only CODEX_CONFIG with signal=false must return None"
        );
    }

    #[test]
    fn build_codex_config_env_returns_none_for_persona_only_no_generated_overlay() {
        // Alias: same scenario as above, confirms the old count-based path no longer exists.
        let persona = r#"{"some_feature":"on"}"#;
        let extra = env(&[("CODEX_CONFIG", persona)]);
        let result = build_codex_config_env(&extra, None, false).unwrap();
        assert_eq!(
            result, None,
            "persona-only CODEX_CONFIG with signal=false must return None"
        );
    }

    #[test]
    fn build_codex_config_env_sets_network_access_from_scratch() {
        // Persona + generated overlay, signal=true: network_access is forced true.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let merged = build_codex_config_env(&extra, None, true).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
    }

    #[test]
    fn build_codex_config_env_persona_keys_survive_merge() {
        // Persona has CODEX_CONFIG with unrelated keys; generated overlay must
        // force network_access=true without erasing persona keys.
        let persona_cfg = r#"{"some_feature":{"enabled":true}}"#;
        // Config::from_args appends generated AFTER persona env vars.
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let merged = build_codex_config_env(&extra, None, true).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            v["some_feature"]["enabled"], true,
            "persona key must survive merge"
        );
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true"
        );
    }

    #[test]
    fn build_codex_config_env_nested_persona_keys_survive_when_parent_has_same_top_level_key() {
        // Persona has sandbox_workspace_write.persona_only; parent has
        // sandbox_workspace_write.parent_only.  A flat top-level spread would drop
        // persona_only.  deep_merge must preserve both nested keys, and
        // network_access must be forced true last.
        let persona_cfg = r#"{"sandbox_workspace_write":{"persona_only":"keep_me"}}"#;
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let parent = r#"{"sandbox_workspace_write":{"parent_only":"also_here"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // Both nested keys survive — no flat-spread drop.
        assert_eq!(
            v["sandbox_workspace_write"]["persona_only"], "keep_me",
            "nested persona key must survive when parent has the same top-level key"
        );
        assert_eq!(
            v["sandbox_workspace_write"]["parent_only"], "also_here",
            "nested parent key must be present"
        );
        // Forced last.
        assert_eq!(
            v["sandbox_workspace_write"]["network_access"], true,
            "network_access must be forced true"
        );
    }

    #[test]
    fn build_codex_config_env_parent_env_wins_on_collisions_persona_keys_survive() {
        // Parent env has CODEX_CONFIG with some keys; persona has different keys.
        // Parent wins on collision; unrelated persona keys survive.
        // network_access is always forced true.
        let persona_cfg = r#"{"persona_key":"persona_val","shared_key":"persona_version"}"#;
        // Config::from_args appends generated AFTER persona env vars.
        let extra = env(&[("CODEX_CONFIG", persona_cfg), ("CODEX_CONFIG", GENERATED)]);
        let parent = r#"{"parent_key":"parent_val","shared_key":"parent_version"}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // Parent-only key present
        assert_eq!(
            v["parent_key"], "parent_val",
            "parent-only key must be present"
        );
        // Unrelated persona key survives (no collision with parent)
        assert_eq!(
            v["persona_key"], "persona_val",
            "unrelated persona key must survive"
        );
        // Collision: parent wins
        assert_eq!(
            v["shared_key"], "parent_version",
            "parent must win on colliding key"
        );
        // network_access always true (forced last)
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
    }

    #[test]
    fn build_codex_config_env_parent_has_existing_sandbox_other_keys_survive() {
        // Parent env has sandbox_workspace_write with extra keys; after merge
        // those extra keys survive alongside network_access=true.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let parent =
            r#"{"sandbox_workspace_write":{"network_access":false,"other_sandbox_key":"val"}}"#;
        let merged = build_codex_config_env(&extra, Some(parent), true)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        // network_access forced true even though parent set false
        assert_eq!(v["sandbox_workspace_write"]["network_access"], true);
        // other_sandbox_key survives (parent's sws merged, then network_access forced)
        assert_eq!(v["sandbox_workspace_write"]["other_sandbox_key"], "val");
    }

    #[test]
    fn build_codex_config_env_errors_on_invalid_persona_json() {
        // Bad persona JSON + generated overlay, signal=true → parse error before merging.
        let extra = env(&[("CODEX_CONFIG", "not-json"), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, None, true);
        assert!(result.is_err(), "invalid persona JSON must return Err");
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("CODEX_CONFIG"),
            "error must mention CODEX_CONFIG"
        );
    }

    #[test]
    fn build_codex_config_env_errors_on_non_object_persona_json() {
        // Non-object persona JSON + generated overlay, signal=true → parse error.
        let extra = env(&[("CODEX_CONFIG", "[1,2,3]"), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, None, true);
        assert!(result.is_err(), "non-object persona JSON must return Err");
    }

    #[test]
    fn build_codex_config_env_errors_on_invalid_parent_json() {
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        let result = build_codex_config_env(&extra, Some("bad-json"), true);
        assert!(result.is_err(), "invalid parent env JSON must return Err");
    }

    #[test]
    fn build_codex_config_env_errors_on_non_object_sandbox_workspace_write() {
        // sandbox_workspace_write must be an object for network_access forcing.
        // If the parent env sets it to a non-object scalar, deep_merge replaces
        // our object with the scalar, and the force step must fail clearly.
        let persona = r#"{}"#;
        let extra = env(&[("CODEX_CONFIG", persona), ("CODEX_CONFIG", GENERATED)]);
        // Parent replaces the object with a scalar — deep_merge: scalar overlay wins.
        let parent = r#"{"sandbox_workspace_write": 42}"#;
        let result = build_codex_config_env(&extra, Some(parent), true);
        assert!(
            result.is_err(),
            "non-object sandbox_workspace_write must return Err"
        );
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("sandbox_workspace_write"),
            "error must mention sandbox_workspace_write"
        );
    }
}
