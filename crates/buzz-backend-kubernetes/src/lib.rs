//! Library surface of the Kubernetes provider: the provider protocol
//! operations and the Agent Sandbox session lifecycle, shared by the provider
//! binary and the in-cluster `buzz-sandbox-reaper` (reaper and session
//! manager).
//!
//! The provider binary ships inside the desktop app, so anything only a
//! consumer of this library needs (S3, HTTP servers, metrics, relay
//! connections) must live in that consumer, never here.

pub mod lifecycle;
pub mod provider;
pub mod watch;
pub mod wire;

pub use config::{
    is_claude_account_key, CLAUDE_ACCOUNT_CLAIM_PREFIX, CLAUDE_ACCOUNT_LABEL, CLAUDE_ACCOUNT_PATH,
    CLAUDE_LAUNCH_TOKEN, CLAUDE_RUNNER, CODEX_ACCOUNT_LABEL, CODEX_LAUNCH_GRANT,
    CODEX_LAUNCH_TOKEN, CODEX_RUNNER, GEMINI_ACCOUNT_LABEL, GEMINI_LAUNCH_LOGIN,
    GIT_MIRROR_DIR_ENV, GIT_MIRROR_MOUNT_PATH, GROK_ACCOUNT_LABEL, GROK_LAUNCH_LOGIN,
    PROFILE_FILE_ENV, PROFILE_FILE_PATH, PROFILE_MOUNT_PATH,
};

pub use job_journal::is_immediate_next_attempt;

mod classify;
mod client;
mod cluster;
mod config;
mod diagnostics;
mod env;
mod gc;
mod identity;
mod image;
mod intent;
mod irsa;
mod job_journal;
mod naming;
mod observe;
mod pod;
mod reconcile;
mod sandbox;

/// The in-memory apiserver the Sandbox tests drive, for consumers' tests.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub mod sandbox_fake;
