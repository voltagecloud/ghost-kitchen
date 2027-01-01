/// Errors that can occur in the ACP client.
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Agent process exited unexpectedly")]
    AgentExited,

    #[error("Idle timeout — no agent activity for {0:?}")]
    IdleTimeout(std::time::Duration),

    #[error("Hard turn timeout exceeded (silence {silence:?})")]
    HardTimeout { silence: std::time::Duration },

    #[error("Agent did not stop within {0:?} after cancellation")]
    CancelDrainTimeout(std::time::Duration),

    #[error("Request timeout — agent did not respond within {0:?}")]
    Timeout(std::time::Duration),

    #[error("Write timeout — agent stopped reading stdin (blocked for {0:?})")]
    WriteTimeout(std::time::Duration),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Shared task permission: {0}")]
    TaskPermission(String),
    /// Retryable, fixed-reason refusal before durable handoff capacity is reserved.
    #[error("shared_task_retry: {0}")]
    HandoffAdmissionRetry(String),

    /// `data` is the JSON-RPC error's optional `data` member. Adapters put
    /// structured failure detail there (for example codex-acp's
    /// `codexErrorInfo` or claude-agent-acp's `errorKind`) while `message`
    /// stays generic.
    #[error("Agent reported error (code {code}): {message}")]
    AgentError {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },

    /// An agy quota notice inferred from assistant text, which is not
    /// authoritative enough to change an account's shared quota state.
    #[error("Antigravity CLI reported a possible quota limit: {0}")]
    AgyQuotaNotice(String),

    /// Upstream silently downgraded the requested model (e.g. `gemini-4-neon-high`
    /// -> `3.1-flash-lite-05-2026`), detected either from ACP metadata or from
    /// the local `gemini-guard` loopback proxy.
    #[error("Silent model downgrade rejected: requested {requested}, served {served}")]
    ModelDowngrade { requested: String, served: String },

    /// The guard refused the request before forwarding it.
    #[error("Requested model could not be verified")]
    ModelRequestUnverified,

    /// The guard withheld the response because the served model was uncertain.
    #[error("Served model could not be verified")]
    ModelResponseUnverified,

    /// The adapter cannot run the permission mode this harness requires.
    /// The pipe is intact, and neither a retry nor a respawn can repair it.
    #[error("Required permission mode unavailable: {0}")]
    PermissionModeUnavailable(String),
}

impl AcpError {
    pub(crate) fn is_model_rejection(&self) -> bool {
        matches!(
            self,
            Self::ModelDowngrade { .. }
                | Self::ModelRequestUnverified
                | Self::ModelResponseUnverified
        )
    }
}
