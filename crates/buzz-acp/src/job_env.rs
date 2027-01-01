//! The harness owns job authorization. Only the observation socket is for tools.
use std::ffi::OsStr;
use tokio::process::Command;

pub(super) const USAGE_ROLE: &str = "BUZZ_JOB_EVENT_USAGE_ROLE";
pub(super) const SOCKET: &str = "BUZZ_JOB_EVENT_SOCKET";
pub(super) const OWNER: &str = "BUZZ_JOB_EVENT_OWNER";
pub(super) const SCOPE: &str = "BUZZ_JOB_EVENT_SCOPE";
pub(super) const GRANT: &str = "BUZZ_JOB_EVENT_GRANT";
pub(super) const ALLOW_OPEN_REVISION: &str = "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION";
pub(super) const INGEST_URL: &str = "BUZZ_JOB_EVENT_INGEST_URL";
pub(super) const INGEST_TOKEN_FILE: &str = "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE";
pub(super) const INGEST_TOKEN: &str = "BUZZ_JOB_EVENT_INGEST_TOKEN";
pub(super) const REPOSITORY: &str = "BUZZ_JOB_EVENT_REPOSITORY";
pub(super) const PARENT_PR: &str = "BUZZ_JOB_EVENT_PARENT_PR";
pub(super) const READ_ONLY: &str = "BUZZ_JOB_EVENT_READ_ONLY";
pub(super) const REVIEW_PR: &str = "BUZZ_JOB_EVENT_REVIEW_PR";
pub(super) const WORKFLOW_DRAFT: &str = buzz_sdk::isolation::JOB_WORKFLOW_DRAFT_ENV;
pub(super) const WORKFLOW_PROPOSAL: &str = buzz_sdk::isolation::JOB_WORKFLOW_PROPOSAL_ENV;

pub(super) fn remove_private_settings(command: &mut Command) {
    command
        .env_remove(USAGE_ROLE)
        .env_remove(OWNER)
        .env_remove(SCOPE)
        .env_remove(GRANT)
        .env_remove(ALLOW_OPEN_REVISION)
        .env_remove("BUZZ_JOB_EVENT_REVISION")
        .env_remove(PARENT_PR)
        .env_remove(READ_ONLY)
        .env_remove(REVIEW_PR)
        .env_remove(INGEST_URL)
        .env_remove(INGEST_TOKEN_FILE)
        .env_remove(INGEST_TOKEN)
        .env_remove(REPOSITORY)
        .env_remove(WORKFLOW_DRAFT)
        .env_remove(WORKFLOW_PROPOSAL);
}

pub(super) fn helper(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    remove_private_settings(&mut command);
    command.env_remove(SOCKET);
    command
}
