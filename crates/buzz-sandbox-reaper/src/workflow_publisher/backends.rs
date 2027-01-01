//! Isolated signing and forge backend abstractions.
//!
//! Keeps commit-signing, new-branch-only push, and confirmed draft PR creation
//! isolated inside the trusted publisher service. Offline tests inject
//! simulated implementations without touching GitHub or real signing keys.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::config::read_private_token;
use super::contract::is_lower_hex;

/// Boxed `Send` future alias for async backend traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Error from the isolated commit signer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SignerError(pub String);

/// Error from the isolated forge client distinguishing definitive rejection
/// from uncertain transport/server outcomes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeError {
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Uncertain(String),
}

/// Request to create a draft-only PR on the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDraftPrRequest {
    pub repository: String,
    pub head_branch: String,
    pub base_ref: String,
    pub title: String,
    pub body: String,
}

/// Result of creating a draft PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedPr {
    pub pr_url: String,
}

/// Confirmed PR metadata returned by the forge after draft creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedPr {
    pub pr_url: String,
    pub draft: bool,
    pub branch: String,
    pub base_ref: String,
    pub head_commit: String,
}

/// Isolated commit signer trait.
pub trait CommitSigner: Send + Sync {
    fn sign_commit<'a>(
        &'a self,
        bare_repo: &'a Path,
        tree_oid: &'a str,
        parent_oid: &'a str,
        commit_message: &'a str,
    ) -> BoxFuture<'a, Result<String, SignerError>>;
}

/// Isolated forge client trait (new-branch-only push + confirmed draft PR).
pub trait ForgeClient: Send + Sync {
    /// Return the 40-hex commit OID for `full_ref` (e.g. `refs/heads/main`),
    /// or `Ok(None)` if the ref does not exist.
    fn get_ref_oid<'a>(
        &'a self,
        repository: &'a str,
        full_ref: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ForgeError>>;

    /// Push `commit_oid` to a brand-new remote branch `refs/heads/<branch>`
    /// without force-pushing or updating an existing branch.
    fn push_new_branch<'a>(
        &'a self,
        bare_repo: &'a Path,
        repository: &'a str,
        branch: &'a str,
        commit_oid: &'a str,
    ) -> BoxFuture<'a, Result<(), ForgeError>>;

    /// Open a draft-only pull request (`draft = true`).
    fn create_draft_pr<'a>(
        &'a self,
        req: CreateDraftPrRequest,
    ) -> BoxFuture<'a, Result<CreatedPr, ForgeError>>;

    /// Re-fetch and confirm the created pull request is a draft matching the
    /// exact pushed branch, base ref, and signed head commit.
    fn confirm_draft_pr<'a>(
        &'a self,
        repository: &'a str,
        pr_url: &'a str,
    ) -> BoxFuture<'a, Result<ConfirmedPr, ForgeError>>;

    /// Secret values owned by this backend that must be redacted from any error/audit output.
    fn redact_secrets(&self) -> Vec<Zeroizing<String>> {
        Vec::new()
    }
}

/// Production SSH commit signer running `git commit-tree -S` in the trusted bare repo.
pub struct GitSshCommitSigner {
    signing_key_file: PathBuf,
    author_name: String,
    author_email: String,
}

impl GitSshCommitSigner {
    pub fn new(
        signing_key_file: PathBuf,
        author_name: String,
        author_email: String,
    ) -> Result<Self> {
        // Validate the key file is private and readable at startup.
        let _ = read_private_token(&signing_key_file)
            .context("validating workflow publisher SSH signing key file")?;
        ensure!(!author_name.trim().is_empty(), "author_name is required");
        ensure!(!author_email.trim().is_empty(), "author_email is required");
        Ok(Self {
            signing_key_file,
            author_name,
            author_email,
        })
    }
}

impl CommitSigner for GitSshCommitSigner {
    fn sign_commit<'a>(
        &'a self,
        bare_repo: &'a Path,
        tree_oid: &'a str,
        parent_oid: &'a str,
        commit_message: &'a str,
    ) -> BoxFuture<'a, Result<String, SignerError>> {
        let key_path = self.signing_key_file.clone();
        let author_name = self.author_name.clone();
        let author_email = self.author_email.clone();
        let bare = bare_repo.to_path_buf();
        let tree = tree_oid.to_owned();
        let parent = parent_oid.to_owned();
        let message = commit_message.to_owned();

        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let key_str = key_path
                    .to_str()
                    .ok_or_else(|| SignerError("non-UTF-8 signing key path".into()))?;
                let mut child = Command::new("git")
                    .env_clear()
                    .env(
                        "PATH",
                        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
                    )
                    .env("GIT_DIR", &bare)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_AUTHOR_NAME", &author_name)
                    .env("GIT_AUTHOR_EMAIL", &author_email)
                    .env("GIT_COMMITTER_NAME", &author_name)
                    .env("GIT_COMMITTER_EMAIL", &author_email)
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "gpg.format=ssh",
                        "-c",
                        &format!("user.signingkey={key_str}"),
                        "commit-tree",
                        "-S",
                        &tree,
                        "-p",
                        &parent,
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|_| SignerError("failed to invoke git commit-tree".into()))?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin
                        .write_all(message.as_bytes())
                        .map_err(|_| SignerError("failed to write commit message".into()))?;
                }
                let output = child
                    .wait_with_output()
                    .map_err(|_| SignerError("failed waiting for git commit-tree".into()))?;
                if !output.status.success() {
                    return Err(SignerError("signed commit creation failed".into()));
                }
                let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !is_lower_hex(&oid, 40) {
                    return Err(SignerError("invalid signed commit OID".into()));
                }
                Ok(oid)
            })
            .await
            .map_err(|_| SignerError("signer task panicked".into()))?
        })
    }
}

/// Production GitHub forge client using a dedicated scoped GitHub token file.
/// Never falls back to ordinary worker tokens or ambient environment variables.
pub struct GitHubForgeClient {
    http: reqwest::Client,
    api_base: String,
    git_base: String,
    token_file: PathBuf,
}

impl GitHubForgeClient {
    pub fn new(
        api_base: String,
        git_base: String,
        token_file: PathBuf,
        forbidden_tokens: &[&str],
    ) -> Result<Self> {
        let tok = read_private_token(&token_file)
            .context("validating dedicated workflow publisher GitHub token file")?;
        for forbidden in forbidden_tokens {
            ensure!(
                forbidden.is_empty() || tok.as_str() != *forbidden,
                "workflow publisher GitHub token must be distinct from service/worker tokens"
            );
        }
        let http = reqwest::Client::builder()
            .user_agent("buzz-workflow-publisher/1")
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("build GitHub HTTP client")?;
        Ok(Self {
            http,
            api_base: api_base.trim_end_matches('/').to_owned(),
            git_base: git_base.trim_end_matches('/').to_owned(),
            token_file,
        })
    }

    fn read_token(&self) -> Result<Zeroizing<String>, ForgeError> {
        read_private_token(&self.token_file)
            .map_err(|_| ForgeError::Rejected("publisher GitHub authority unavailable".into()))
    }
}

#[derive(Deserialize)]
struct GitRefResponse {
    object: GitRefObject,
}

#[derive(Deserialize)]
struct GitRefObject {
    sha: String,
}

#[derive(Serialize)]
struct CreatePullBody<'a> {
    title: &'a str,
    head: &'a str,
    base: &'a str,
    body: &'a str,
    draft: bool,
}

#[derive(Deserialize)]
struct PullResponse {
    html_url: String,
    draft: bool,
    head: PullBranchRef,
    base: PullBranchRef,
}

#[derive(Deserialize)]
struct PullBranchRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
}

impl ForgeClient for GitHubForgeClient {
    fn get_ref_oid<'a>(
        &'a self,
        repository: &'a str,
        full_ref: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ForgeError>> {
        Box::pin(async move {
            let token = self.read_token()?;
            let trimmed = full_ref.strip_prefix("refs/").unwrap_or(full_ref);
            let url = format!("{}/repos/{repository}/git/ref/{trimmed}", self.api_base);
            let resp = self
                .http
                .get(&url)
                .bearer_auth(token.as_str())
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|_| ForgeError::Uncertain("failed to query remote ref".into()))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !resp.status().is_success() {
                return Err(if resp.status().is_server_error() {
                    ForgeError::Uncertain(format!("remote ref query returned {}", resp.status()))
                } else {
                    ForgeError::Rejected(format!("remote ref query returned {}", resp.status()))
                });
            }
            let parsed: GitRefResponse = resp
                .json()
                .await
                .map_err(|_| ForgeError::Uncertain("malformed remote ref response".into()))?;
            if !is_lower_hex(&parsed.object.sha, 40) {
                return Err(ForgeError::Uncertain("invalid remote ref SHA".into()));
            }
            Ok(Some(parsed.object.sha))
        })
    }

    fn push_new_branch<'a>(
        &'a self,
        bare_repo: &'a Path,
        repository: &'a str,
        branch: &'a str,
        commit_oid: &'a str,
    ) -> BoxFuture<'a, Result<(), ForgeError>> {
        let bare = bare_repo.to_path_buf();
        let repo = repository.to_owned();
        let br = branch.to_owned();
        let oid = commit_oid.to_owned();
        let git_base = self.git_base.clone();
        Box::pin(async move {
            let token = self.read_token()?;
            tokio::task::spawn_blocking(move || {
                use base64::Engine as _;
                let basic = base64::engine::general_purpose::STANDARD
                    .encode(format!("x-access-token:{}", token.as_str()));
                let remote_url = format!("{git_base}/{repo}.git");
                let refspec = format!("{oid}:refs/heads/{br}");
                // `--force-with-lease=refs/heads/<br>:` guarantees new-branch-only push.
                let lease = format!("--force-with-lease=refs/heads/{br}:");
                let output = Command::new("git")
                    .env_clear()
                    .env(
                        "PATH",
                        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
                    )
                    .env("GIT_DIR", &bare)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_CONFIG_COUNT", "2")
                    .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                    .env(
                        "GIT_CONFIG_VALUE_0",
                        format!("Authorization: Basic {basic}"),
                    )
                    .env("GIT_CONFIG_KEY_1", "core.hooksPath")
                    .env("GIT_CONFIG_VALUE_1", "/dev/null")
                    .args(["push", &lease, &remote_url, &refspec])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
                    .map_err(|_| ForgeError::Uncertain("failed to execute git push".into()))?;
                if !output.status.success() {
                    return Err(ForgeError::Uncertain(
                        "git push exited non-zero; outcome must be verified".into(),
                    ));
                }
                Ok(())
            })
            .await
            .map_err(|_| ForgeError::Uncertain("git push task panicked".into()))?
        })
    }

    fn create_draft_pr<'a>(
        &'a self,
        req: CreateDraftPrRequest,
    ) -> BoxFuture<'a, Result<CreatedPr, ForgeError>> {
        Box::pin(async move {
            let token = self.read_token()?;
            let url = format!("{}/repos/{}/pulls", self.api_base, req.repository);
            let body = CreatePullBody {
                title: &req.title,
                head: &req.head_branch,
                base: &req.base_ref,
                body: &req.body,
                draft: true,
            };
            let resp = self
                .http
                .post(&url)
                .bearer_auth(token.as_str())
                .header("Accept", "application/vnd.github+json")
                .json(&body)
                .send()
                .await
                .map_err(|_| ForgeError::Uncertain("draft PR request transport error".into()))?;
            if !resp.status().is_success() {
                return Err(if resp.status().is_server_error() {
                    ForgeError::Uncertain(format!("draft PR creation returned {}", resp.status()))
                } else {
                    ForgeError::Rejected(format!("draft PR creation returned {}", resp.status()))
                });
            }
            let parsed: PullResponse = resp.json().await.map_err(|_| {
                ForgeError::Uncertain("malformed draft PR creation response".into())
            })?;
            Ok(CreatedPr {
                pr_url: parsed.html_url,
            })
        })
    }

    fn confirm_draft_pr<'a>(
        &'a self,
        repository: &'a str,
        pr_url: &'a str,
    ) -> BoxFuture<'a, Result<ConfirmedPr, ForgeError>> {
        Box::pin(async move {
            let token = self.read_token()?;
            let number = pr_url
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| ForgeError::Uncertain("invalid draft PR URL".into()))?;
            let url = format!("{}/repos/{repository}/pulls/{number}", self.api_base);
            let resp = self
                .http
                .get(&url)
                .bearer_auth(token.as_str())
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|_| ForgeError::Uncertain("failed to confirm draft PR".into()))?;
            if !resp.status().is_success() {
                return Err(ForgeError::Uncertain(format!(
                    "draft PR confirmation returned {}",
                    resp.status()
                )));
            }
            let parsed: PullResponse = resp
                .json()
                .await
                .map_err(|_| ForgeError::Uncertain("malformed draft PR confirmation".into()))?;
            Ok(ConfirmedPr {
                pr_url: parsed.html_url,
                draft: parsed.draft,
                branch: parsed.head.ref_name,
                base_ref: parsed.base.ref_name,
                head_commit: parsed.head.sha,
            })
        })
    }

    fn redact_secrets(&self) -> Vec<Zeroizing<String>> {
        self.read_token().into_iter().collect()
    }
}
