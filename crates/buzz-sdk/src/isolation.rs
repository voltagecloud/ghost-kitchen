//! Shared isolation layout constants for two-container (`agent` + `tools`)
//! Kubernetes Sandboxes and managed NIP-JE job journals.
//!
//! Keeping UIDs, GIDs, mount paths, socket paths, and environment prefixes in
//! one crate prevents silent drift across `buzz-backend-kubernetes`,
//! `buzz-sandbox-reaper`, `buzz-dev-mcp`, and `buzz-acp`.

/// Fixed non-root UID of the provider (`agent`) container.
pub const PROVIDER_UID: u32 = 10001;
/// Fixed non-root GID (and pod `fsGroup`) shared between `agent` and `tools`.
pub const PROVIDER_GID: u32 = 10001;
/// Fixed non-root UID of the isolated `tools` container (`buzz-tools-bridge`).
pub const TOOLS_UID: u32 = 10002;
/// Fixed primary GID of the isolated `tools` container (supplemental group is [`PROVIDER_GID`]).
pub const TOOLS_GID: u32 = 10002;

/// Shared writable workspace mount path (`HOME` of `tools`, and `HOME` of `agent` without isolation).
pub const WORKSPACE_PATH: &str = "/home/agent";
/// Provider-private `HOME` mount path under `pod_options.tool_isolation`.
pub const PROVIDER_HOME_PATH: &str = "/home/agent-provider";

/// Shared `emptyDir` holding the tools bridge Unix socket.
pub const TOOLS_SOCKET_DIR: &str = "/run/buzz-tools";
/// Unix domain socket path for `buzz-tools-bridge`.
pub const TOOLS_SOCKET_PATH: &str = "/run/buzz-tools/tools.sock";

/// Provider-only Memory `emptyDir` mount path for a managed job's NIP-JE journal.
pub const JOB_JOURNAL_DIR: &str = "/run/buzz-job";
/// Provider-only Unix socket path inside the managed job journal directory.
pub const JOB_JOURNAL_SOCKET: &str = "/run/buzz-job/private/events.sock";

/// Provider-only read-only Secret mount directory for direct HTTP job-event ingest credentials.
pub const JOB_INGEST_DIR: &str = "/run/buzz-job-ingest";
/// Secret key holding the direct HTTP job-event ingest bearer token.
pub const JOB_INGEST_TOKEN_KEY: &str = "token";
/// Provider-only (`0400`, UID 10001) file path for the direct HTTP job-event ingest bearer token.
pub const JOB_INGEST_TOKEN_PATH: &str = "/run/buzz-job-ingest/token";

/// Provider-side read-write mount path for isolated job observations.
pub const OBSERVATIONS_DIR: &str = "/run/buzz-observations";
/// Tools-side read-only mount path for isolated job observations.
pub const TOOLS_OBSERVATIONS_DIR: &str = "/run/buzz-tools-observations";
/// Filename of the isolated job observation submission Unix socket.
pub const OBSERVATIONS_SOCKET_NAME: &str = "submit.sock";

/// Environment variable prefix reserved for manager-injected NIP-JE settings.
pub const JOB_EVENT_ENV_PREFIX: &str = "BUZZ_JOB_EVENT_";

/// Environment variable carrying the manager-verified, normalized workflow draft
/// scope (delivered exclusively to the `agent` provider container, never `tools`).
pub const JOB_WORKFLOW_DRAFT_ENV: &str = "BUZZ_JOB_EVENT_WORKFLOW_DRAFT";

/// Environment variable carrying the manager-verified, normalized proposal-only
/// workflow launch scope (delivered exclusively to the `agent` provider container,
/// never `tools` or harness/MCP children).
pub const JOB_WORKFLOW_PROPOSAL_ENV: &str = "BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL";

/// Provider-only read-only mount path for a projected developer profile Secret
/// (mounted with mode `0400` exclusively on `agent`, never on `tools`).
pub const PROFILE_MOUNT_PATH: &str = "/run/buzz-profile";
/// Default filename inside [`PROFILE_MOUNT_PATH`] holding the profile JSON.
pub const PROFILE_FILE_PATH: &str = "/run/buzz-profile/profile.json";
/// Environment variable pointing `buzz-agent-profile` at the projected file.
pub const PROFILE_FILE_ENV: &str = "BUZZ_DEVELOPER_PROFILE_FILE";

/// Provider-only read-only mount path for a cluster-local bare Git mirror PVC
/// (mounted exclusively on `agent`, never on `tools`).
pub const GIT_MIRROR_MOUNT_PATH: &str = "/var/lib/buzz-git-mirror";
/// Environment variable pointing `buzz-job-git` at the bare Git mirror root.
pub const GIT_MIRROR_DIR_ENV: &str = "BUZZ_GIT_MIRROR_DIR";
