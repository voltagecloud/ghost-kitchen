//! Isolated signing and forge backend abstractions.
//!
//! Keeps commit-signing, new-branch-only push, and confirmed draft PR creation
//! isolated inside the trusted publisher service. Offline tests inject
//! simulated implementations without touching GitHub or real signing keys.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use zeroize::Zeroizing;

use super::config::read_private_token;
use super::contract::is_lower_hex;

/// Hard wall-clock timeout for `git commit-tree -S`.
const GIT_SIGN_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard wall-clock timeout for `git push` over HTTPS.
const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(60);
/// Git HTTP minimum transfer rate (bytes/sec) before aborting stalled transfers.
const GIT_HTTP_LOW_SPEED_LIMIT: &str = "1000";
/// Git HTTP stall window (seconds) below `GIT_HTTP_LOW_SPEED_LIMIT`.
const GIT_HTTP_LOW_SPEED_TIME: &str = "30";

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
            let key_str = key_path
                .to_str()
                .ok_or_else(|| SignerError("non-UTF-8 signing key path".into()))?;
            let mut cmd = Command::new("git");
            cmd.kill_on_drop(true)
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
                .stderr(Stdio::piped());

            let output = run_async_command_with_timeout(
                &mut cmd,
                Some(message.as_bytes()),
                GIT_SIGN_TIMEOUT,
            )
            .await
            .map_err(|reason| SignerError(reason.to_owned()))?;
            if !output.status.success() {
                return Err(SignerError("signed commit creation failed".into()));
            }
            let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !is_lower_hex(&oid, 40) {
                return Err(SignerError("invalid signed commit OID".into()));
            }
            Ok(oid)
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
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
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
            use base64::Engine as _;
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("x-access-token:{}", token.as_str()));
            let remote_url = format!("{git_base}/{repo}.git");
            let refspec = format!("{oid}:refs/heads/{br}");
            // `--force-with-lease=refs/heads/<br>:` guarantees new-branch-only push.
            let lease = format!("--force-with-lease=refs/heads/{br}:");
            let mut cmd = Command::new("git");
            cmd.kill_on_drop(true)
                .env_clear()
                .env(
                    "PATH",
                    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
                )
                .env("GIT_DIR", &bare)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_COUNT", "4")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("Authorization: Basic {basic}"),
                )
                .env("GIT_CONFIG_KEY_1", "core.hooksPath")
                .env("GIT_CONFIG_VALUE_1", "/dev/null")
                .env("GIT_CONFIG_KEY_2", "http.lowSpeedLimit")
                .env("GIT_CONFIG_VALUE_2", GIT_HTTP_LOW_SPEED_LIMIT)
                .env("GIT_CONFIG_KEY_3", "http.lowSpeedTime")
                .env("GIT_CONFIG_VALUE_3", GIT_HTTP_LOW_SPEED_TIME)
                .args(["push", &lease, &remote_url, &refspec])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let output = run_async_command_with_timeout(&mut cmd, None, GIT_PUSH_TIMEOUT)
                .await
                .map_err(|_| {
                    ForgeError::Uncertain(
                        "git push timed out or failed; outcome must be verified".into(),
                    )
                })?;
            if !output.status.success() {
                return Err(ForgeError::Uncertain(
                    "git push exited non-zero; outcome must be verified".into(),
                ));
            }
            Ok(())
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

pub(crate) async fn run_async_command_with_timeout(
    cmd: &mut Command,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Result<std::process::Output, &'static str> {
    let mut child = cmd.spawn().map_err(|_| "failed to spawn git subprocess")?;
    let fut = async {
        if let Some(data) = stdin_data {
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(data)
                    .await
                    .map_err(|_| "failed to write stdin to git subprocess")?;
                stdin
                    .shutdown()
                    .await
                    .map_err(|_| "failed to close stdin of git subprocess")?;
            }
        }
        child
            .wait_with_output()
            .await
            .map_err(|_| "failed waiting for git subprocess")
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "git subprocess timed out")?
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::http::{header, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn run_async_command_with_timeout_kills_stalled_subprocess() {
        let mut cmd = Command::new("sleep");
        cmd.kill_on_drop(true)
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let start = Instant::now();
        let err = run_async_command_with_timeout(&mut cmd, None, Duration::from_millis(100))
            .await
            .expect_err("stalled command must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn github_forge_client_does_not_follow_redirects() {
        let redirected_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&redirected_hits);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_target = format!("http://{addr}/redirected");

        let app = Router::new()
            .route(
                "/repos/voltagecloud/ghost-kitchen/git/ref/heads/main",
                get(move || {
                    let target = redirect_target.clone();
                    async move { (StatusCode::FOUND, [(header::LOCATION, target)]) }
                }),
            )
            .route(
                "/redirected",
                get(move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            r#"{"object":{"sha":"1111111111111111111111111111111111111111"}}"#,
                        )
                    }
                }),
            );

        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = TempDir::new().unwrap();
        let token_path = tmp.path().join("gh-token");
        fs::write(&token_path, "ghs_test_redirect_token_0123456789\n").unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

        let client = GitHubForgeClient::new(
            format!("http://{addr}"),
            format!("http://{addr}"),
            token_path,
            &[],
        )
        .unwrap();

        let err = client
            .get_ref_oid("voltagecloud/ghost-kitchen", "refs/heads/main")
            .await
            .expect_err("3xx redirect must fail closed");
        assert!(
            matches!(err, ForgeError::Rejected(_)),
            "expected Rejected on 302, got {err:?}"
        );
        assert_eq!(
            redirected_hits.load(Ordering::SeqCst),
            0,
            "token-bearing client must never follow redirects"
        );

        server.abort();
    }
}
