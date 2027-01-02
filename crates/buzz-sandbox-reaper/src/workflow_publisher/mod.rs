//! Isolated trusted workflow draft publisher HTTP service (`POST /v1/workflow-proposals/publish`).
//!
//! Runs outside worker processes and worker images, disabled by default, with
//! dedicated service bearer authentication and isolated signing/push/draft-PR
//! authority.

pub mod backends;
pub mod config;
pub mod contract;
pub mod git_check;
pub mod service;
pub mod store;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use clap::Args as ClapArgs;
use tokio::net::TcpListener;

use crate::shutdown;
use backends::{GitHubForgeClient, GitSshCommitSigner};
use config::{read_private_token, PublisherConfig};
use service::WorkflowPublisherService;
use store::StateStore;

/// CLI arguments for `buzz-sandbox-reaper workflow-publisher`.
#[derive(ClapArgs)]
pub struct Args {
    /// Path to the trusted workflow publisher JSON config (`enabled` defaults to false).
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_CONFIG")]
    pub config: PathBuf,
    /// Listen address for `POST /v1/workflow-proposals/publish`.
    #[arg(
        long,
        env = "BUZZ_WORKFLOW_PUBLISHER_LISTEN",
        default_value = "127.0.0.1:8089"
    )]
    pub listen: SocketAddr,
    /// Private bearer token file authenticating Order Up -> publisher requests.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_BEARER_TOKEN_FILE")]
    pub bearer_token_file: PathBuf,
    /// Private scoped GitHub token file isolated to the trusted publisher.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_GITHUB_TOKEN_FILE")]
    pub github_token_file: PathBuf,
    /// Private SSH signing key file used to sign workflow draft commits.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_SSH_SIGNING_KEY_FILE")]
    pub ssh_signing_key_file: PathBuf,
    /// Git commit author/committer name.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_GIT_AUTHOR_NAME")]
    pub git_author_name: String,
    /// Git commit author/committer email.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_GIT_AUTHOR_EMAIL")]
    pub git_author_email: String,
    /// Durable state directory (`0700`) for replay markers, journals, and audit log.
    #[arg(long, env = "BUZZ_WORKFLOW_PUBLISHER_STATE_DIR")]
    pub state_dir: PathBuf,
    /// GitHub REST API base URL.
    #[arg(
        long,
        env = "BUZZ_WORKFLOW_PUBLISHER_GITHUB_API_URL",
        default_value = "https://api.github.com"
    )]
    pub github_api_url: String,
    /// GitHub HTTPS git base URL.
    #[arg(
        long,
        env = "BUZZ_WORKFLOW_PUBLISHER_GITHUB_GIT_URL",
        default_value = "https://github.com"
    )]
    pub github_git_url: String,
}

/// Run the isolated trusted workflow draft publisher HTTP service.
pub async fn run(args: Args) -> Result<()> {
    let text = std::fs::read_to_string(&args.config)
        .with_context(|| format!("read workflow publisher config {}", args.config.display()))?;
    let config = PublisherConfig::parse(&text)?;
    ensure!(
        config.enabled,
        "workflow publisher is disabled by default; set enabled=true in config to opt in"
    );

    let bearer_tok = read_private_token(&args.bearer_token_file)
        .context("validating workflow publisher bearer token file")?;
    let signer = Arc::new(GitSshCommitSigner::new(
        args.ssh_signing_key_file,
        args.git_author_name,
        args.git_author_email,
    )?);
    let forge = Arc::new(GitHubForgeClient::new(
        args.github_api_url,
        args.github_git_url,
        args.github_token_file,
        &[bearer_tok.as_str()],
    )?);
    let store = StateStore::open(args.state_dir)?;
    let svc = WorkflowPublisherService::new(config, args.bearer_token_file, store, signer, forge);

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind workflow publisher listener {}", args.listen))?;
    tracing::info!(
        listen = %listener.local_addr().unwrap_or(args.listen),
        "trusted workflow draft publisher HTTP service started"
    );
    axum::serve(listener, svc.router())
        .with_graceful_shutdown(shutdown())
        .await
        .context("workflow publisher HTTP server failed")
}
