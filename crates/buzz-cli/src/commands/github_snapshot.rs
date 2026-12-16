use std::{collections::BTreeSet, process::Stdio, time::Duration};

use clap::Args;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{client::BuzzClient, error::CliError};

#[path = "github_signal_delivery.rs"]
pub(super) mod delivery;

const MAX_PRS: usize = 8;
const MAX_CONTEXTS: usize = 50;
const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Args)]
pub(crate) struct SnapshotArgs {
    /// Explicit GitHub repository (OWNER/REPO).
    #[arg(long)]
    repo: String,
    /// Compare to a previously emitted signal_key for these PRs.
    #[arg(long, requires = "signal", value_parser = valid_signal_key)]
    previous: Option<String>,
    /// Emit a change decision and a baseline key when evidence is available.
    #[arg(long)]
    signal: bool,
    /// Preserve a baseline and signed pending notification on local storage.
    #[arg(long, requires_all = ["signal", "notify_channel", "notify_thread", "notify_agent"],
        conflicts_with = "previous")]
    pub(crate) signal_state: Option<std::path::PathBuf>,
    /// Channel that receives a material-change notification.
    #[arg(long, requires = "signal_state")]
    notify_channel: Option<uuid::Uuid>,
    /// Existing thread root in the notification channel.
    #[arg(long, requires = "signal_state")]
    notify_thread: Option<nostr::EventId>,
    /// Agent pubkey to mention in the notification.
    #[arg(long, requires = "signal_state")]
    notify_agent: Option<nostr::PublicKey>,
    /// One to eight GitHub PR numbers.
    #[arg(required = true, value_parser = clap::value_parser!(i32).range(1..))]
    prs: Vec<i32>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Passed,
    Failed,
    Pending,
    Missing,
    Inaccessible,
}

#[derive(Default, Serialize)]
struct Counts {
    passed: u32,
    failed: u32,
    pending: u32,
    inaccessible: u32,
}

impl Counts {
    fn add(&mut self, state: Status, count: u32) {
        match state {
            Status::Passed => self.passed += count,
            Status::Failed => self.failed += count,
            Status::Pending => self.pending += count,
            Status::Missing | Status::Inaccessible => self.inaccessible += count,
        }
    }

    fn status(&self) -> Status {
        if self.failed > 0 {
            Status::Failed
        } else if self.inaccessible > 0 {
            Status::Inaccessible
        } else if self.pending > 0 {
            Status::Pending
        } else if self.passed > 0 {
            Status::Passed
        } else {
            Status::Missing
        }
    }
}

#[derive(Serialize)]
struct Evidence {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    counts: Option<Counts>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    incomplete: bool,
}

impl Evidence {
    fn without_counts(status: Status) -> Self {
        Self {
            status,
            counts: None,
            incomplete: false,
        }
    }
}

#[derive(Serialize)]
struct PullRequest<'a> {
    number: i32,
    url: String,
    checks_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_sha: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<bool>,
    review_decision: &'static str,
    availability: &'static str,
    observed_ci: Evidence,
    required_checks: Evidence,
}

impl PullRequest<'_> {
    fn signal_available(&self) -> bool {
        self.availability == "available"
            && self.review_decision != "inaccessible"
            && !self.required_checks.incomplete
            && self
                .observed_ci
                .counts
                .as_ref()
                .is_some_and(|counts| counts.inaccessible == 0)
            && !matches!(
                self.observed_ci.status,
                Status::Missing | Status::Inaccessible
            )
            && !matches!(
                self.required_checks.status,
                Status::Missing | Status::Inaccessible
            )
    }
}

fn valid_signal_key(key: &str) -> Result<String, &'static str> {
    let Some((scope, material)) = key.split_once(':') else {
        return Err("expected a signal_key from buzz pr-snapshot --signal");
    };
    if [scope, material].into_iter().all(|part| {
        part.len() == 64
            && part
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    }) {
        Ok(key.into())
    } else {
        Err("expected a signal_key from buzz pr-snapshot --signal")
    }
}

pub(crate) async fn run(args: &SnapshotArgs, client: Option<&BuzzClient>) -> Result<(), CliError> {
    if client.is_none() {
        return read_and_deliver(args, None).await;
    }
    let cancelled = interruption().map_err(|error| CliError::Other(error.into()))?;
    tokio::select! {
        biased;
        _ = cancelled => Err(CliError::Other("PR notification interrupted".into())),
        result = read_and_deliver(args, client) => result,
    }
}

async fn read_and_deliver(
    args: &SnapshotArgs,
    client: Option<&BuzzClient>,
) -> Result<(), CliError> {
    let (owner, repo) = args
        .repo
        .split_once('/')
        .filter(|(owner, repo)| valid_slug(owner, 39) && valid_slug(repo, 100))
        .ok_or_else(|| CliError::Usage("expected --repo OWNER/REPO on github.com".into()))?;
    if args.prs.len() > MAX_PRS {
        return Err(CliError::Usage(format!(
            "supply at most {MAX_PRS} PR numbers"
        )));
    }
    let numbers: BTreeSet<i32> = args.prs.iter().copied().collect();
    let normalized_repo = args.repo.to_ascii_lowercase();
    let scope = args.signal.then(|| {
        hex::encode(Sha256::digest(
            serde_json::json!([1, normalized_repo, numbers]).to_string(),
        ))
    });
    let previous = args.previous.as_deref();
    if let (Some(scope), Some(previous)) = (&scope, previous) {
        if !previous.starts_with(scope) {
            return Err(CliError::Usage(
                "signal_key belongs to a different PR selection".into(),
            ));
        }
    }
    let mut delivery = match (&args.signal_state, &scope) {
        (Some(path), Some(scope)) => Some(delivery::Delivery::open(
            client.ok_or_else(|| {
                CliError::Auth("relay signer is required for notifications".into())
            })?,
            path,
            scope,
            args.notify_channel
                .ok_or_else(|| CliError::Usage("notification channel is required".into()))?,
            args.notify_thread
                .ok_or_else(|| CliError::Usage("notification thread is required".into()))?,
            args.notify_agent
                .ok_or_else(|| CliError::Usage("notification agent is required".into()))?,
        )?),
        _ => None,
    };
    let query = snapshot_query(owner, repo, &numbers);
    let (response, request_error) = match read_github(&query).await {
        Ok(response) => (response, None),
        Err(error) => (Value::Null, Some(error)),
    };
    let repo = normalized_repo;
    let repository = &response["data"]["repository"];
    let errors = response["errors"].as_array().map_or(&[][..], Vec::as_slice);
    let prs: Vec<_> = numbers
        .iter()
        .map(|&number| pull_request(&repo, number, repository, errors))
        .collect();
    let mut snapshot = serde_json::json!({
        "version": 1,
        "repo": repo,
        "required_checks_scope": "reported_contexts",
        "prs": prs,
    });
    if let Some(error) = request_error {
        snapshot["request_error"] = Value::from(error);
    }
    let comparison_key = hex::encode(Sha256::digest(snapshot.to_string()));
    if let Some(scope) = scope {
        let unavailable: Vec<_> = prs
            .iter()
            .filter(|pr| !pr.signal_available())
            .map(|pr| pr.number)
            .collect();
        if unavailable.is_empty() && request_error.is_none() {
            let key = format!("{scope}:{comparison_key}");
            if let Some(delivery) = &mut delivery {
                if let Some(id) = delivery.resume(&key).await? {
                    snapshot["resumed_notification_event"] = Value::from(id.to_hex());
                }
            }
            let previous = delivery
                .as_ref()
                .and_then(delivery::Delivery::previous)
                .or(previous);
            snapshot["signal"] = Value::from(match previous {
                None => "baseline",
                Some(previous) if previous == key => "unchanged",
                Some(_) => "changed",
            });
            if let Some(delivery) = &mut delivery {
                if let Some(id) = delivery.observe(&key, &snapshot).await? {
                    snapshot["notification_event"] = Value::from(id.to_hex());
                }
            }
            snapshot["signal_key"] = Value::from(key);
        } else {
            snapshot["signal"] = Value::from("unavailable");
            snapshot["unavailable_prs"] = serde_json::json!(unavailable);
        }
    }
    snapshot["comparison_key"] = Value::from(comparison_key);
    println!("{snapshot}");
    match request_error {
        Some(error) => Err(CliError::Other(error.into())),
        None => Ok(()),
    }
}

fn valid_slug(slug: &str, limit: usize) -> bool {
    !slug.is_empty()
        && slug.len() <= limit
        && slug != "."
        && slug != ".."
        && slug
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn snapshot_query(owner: &str, repo: &str, numbers: &BTreeSet<i32>) -> String {
    // The validated repository components and integer PR numbers cannot add
    // GraphQL syntax. Each alias also identifies errors for just that PR.
    let prs: String = numbers
        .iter()
        .map(|number| {
            format!(
                "p{number}:pullRequest(number:{number}){{
          headRefOid state isDraft reviewDecision
          commits(last:1){{nodes{{commit{{oid statusCheckRollup{{
            state contexts(first:{MAX_CONTEXTS}){{
              totalCount pageInfo{{hasNextPage}}
              checkRunCountsByState{{state count}}
              statusContextCountsByState{{state count}}
              nodes{{
                ... on CheckRun{{status conclusion isRequired(pullRequestNumber:{number})}}
                ... on StatusContext{{state isRequired(pullRequestNumber:{number})}}
              }}
            }}
          }}}}}}}}
        }}"
            )
        })
        .collect();
    format!(r#"query {{repository(owner:"{owner}",name:"{repo}"){{{prs}}}}}"#)
}

#[cfg(unix)]
fn interruption() -> Result<impl std::future::Future<Output = ()>, &'static str> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| "signal_setup_failed")?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| "signal_setup_failed")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn interruption() -> Result<impl std::future::Future<Output = ()>, &'static str> {
    let interrupt = tokio::signal::ctrl_c();
    Ok(async {
        let _ = interrupt.await;
    })
}

async fn read_github(query: &str) -> Result<Value, &'static str> {
    let cancelled = interruption()?;

    let mut command = Command::new("gh");
    command
        .args(["api", "graphql", "--hostname", "github.com", "-f"])
        .arg(format!("query={query}"))
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
        .env_remove("GH_DEBUG")
        .env_remove("DEBUG")
        .env_remove("BUZZ_PRIVATE_KEY")
        .env_remove("BUZZ_AUTH_TAG")
        .env_remove("NOSTR_PRIVATE_KEY")
        .env_remove("BUZZ_ACP_PRIVATE_KEY")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    // The Sandbox wrapper execs gh for API calls. Keep it in our process
    // group so the Sandbox shell can cancel the entire invocation.
    let mut child = command.spawn().map_err(|_| "gh_unavailable")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("gh_unavailable")?
        .take(MAX_RESPONSE_BYTES + 1);
    let mut body = Vec::new();
    let request = async {
        stdout
            .read_to_end(&mut body)
            .await
            .map_err(|_| "gh_read_failed")?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err("response_too_large");
        }
        child.wait().await.map_err(|_| "gh_read_failed")
    };
    let result = tokio::select! {
        _ = cancelled => Err("interrupted"),
        result = timeout(REQUEST_TIMEOUT, request) => result.unwrap_or(Err("timeout")),
    };

    if result.is_err() {
        child.kill().await.map_err(|_| "gh_cleanup_failed")?;
    }
    let exit = result?;
    let response: Value = serde_json::from_slice(&body).map_err(|_| "gh_request_failed")?;
    // gh exits 1 when GraphQL provides data alongside PR-scoped errors.
    let partial = exit.code() == Some(1)
        && response["errors"].as_array().is_some_and(|errors| {
            !errors.is_empty()
                && errors.iter().all(|error| {
                    error["path"][0] == "repository"
                        && error["path"][1].as_str().is_some_and(|alias| {
                            response["data"]["repository"].get(alias).is_some()
                        })
                })
        });
    if !response["data"]["repository"].is_object() || (!exit.success() && !partial) {
        return Err("gh_request_failed");
    }
    Ok(response)
}

fn pull_request<'a>(
    repo: &str,
    number: i32,
    repository: &'a Value,
    errors: &[Value],
) -> PullRequest<'a> {
    let alias = format!("p{number}");
    let pr = &repository[&alias];
    let pr_errors = errors
        .iter()
        .filter(|error| error["path"][0] == "repository" && error["path"][1] == alias);
    let missing = pr.is_null()
        && repository.is_object()
        && pr_errors.clone().any(|error| {
            error["type"] == "NOT_FOUND"
                && error["path"].as_array().is_some_and(|path| path.len() == 2)
        });
    let head_sha = pr["headRefOid"]
        .as_str()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let state = match pr["state"].as_str() {
        Some("OPEN") => Some("open"),
        Some("CLOSED") => Some("closed"),
        Some("MERGED") => Some("merged"),
        _ => None,
    };
    let draft = pr["isDraft"].as_bool();
    let availability = match (head_sha, state, draft, missing) {
        (Some(_), Some(_), Some(_), _) => "available",
        (_, _, _, true) => "missing",
        _ => "inaccessible",
    };
    let review_decision = match pr["reviewDecision"].as_str() {
        Some("APPROVED") => "approved",
        Some("CHANGES_REQUESTED") => "changes_requested",
        Some("REVIEW_REQUIRED") => "review_required",
        None if pr.get("reviewDecision") == Some(&Value::Null)
            && !pr_errors
                .clone()
                .any(|error| error["path"][2] == "reviewDecision") =>
        {
            "none"
        }
        _ => "inaccessible",
    };
    let commit = &pr["commits"]["nodes"][0]["commit"];
    let ci_error = pr_errors.clone().any(|error| error["path"][2] == "commits");
    let (observed_ci, required_checks) = if head_sha.is_some() && commit["oid"].as_str() == head_sha
    {
        let rollup = &commit["statusCheckRollup"];
        if rollup.is_object() {
            (observed(rollup), required(&rollup["contexts"]))
        } else if commit.get("statusCheckRollup") == Some(&Value::Null) && !ci_error {
            (
                Evidence::without_counts(Status::Missing),
                Evidence::without_counts(Status::Missing),
            )
        } else {
            (
                Evidence::without_counts(Status::Inaccessible),
                Evidence::without_counts(Status::Inaccessible),
            )
        }
    } else {
        let status = if missing {
            Status::Missing
        } else {
            Status::Inaccessible
        };
        (
            Evidence::without_counts(status),
            Evidence::without_counts(status),
        )
    };
    let url = format!("https://github.com/{repo}/pull/{number}");
    let checks_url = format!("{url}/checks");
    PullRequest {
        number,
        url,
        checks_url,
        head_sha,
        state,
        draft,
        review_decision,
        availability,
        observed_ci,
        required_checks,
    }
}

fn observed(rollup: &Value) -> Evidence {
    let contexts = &rollup["contexts"];
    let total = context_count(&contexts["totalCount"]);
    let mut counts = Counts::default();
    let mut reported = 0;
    for field in ["checkRunCountsByState", "statusContextCountsByState"] {
        if let Some(entries) = contexts[field].as_array() {
            for entry in entries.iter().take(32) {
                if let Some(count) = context_count(&entry["count"]) {
                    counts.add(check_status(&entry["state"]), count);
                    reported += count;
                }
            }
        }
    }
    let status = if total == Some(0) {
        Status::Missing
    } else {
        check_status(&rollup["state"])
    };
    Evidence {
        status,
        counts: (total == Some(reported)).then_some(counts),
        incomplete: false,
    }
}

fn required(contexts: &Value) -> Evidence {
    let Some(nodes) = contexts["nodes"]
        .as_array()
        .filter(|nodes| nodes.len() <= MAX_CONTEXTS)
    else {
        return Evidence {
            incomplete: true,
            ..Evidence::without_counts(Status::Inaccessible)
        };
    };
    let mut counts = Counts::default();
    for node in nodes {
        match node["isRequired"].as_bool() {
            Some(true) => {
                let state = if node["status"] == "COMPLETED" {
                    &node["conclusion"]
                } else {
                    node.get("status").unwrap_or(&node["state"])
                };
                counts.add(check_status(state), 1);
            }
            Some(false) => {}
            None => counts.add(Status::Inaccessible, 1),
        }
    }
    let incomplete = contexts["pageInfo"]["hasNextPage"] != false
        || context_count(&contexts["totalCount"]) != Some(nodes.len() as u32)
        || counts.inaccessible > 0;
    let status = counts.status();
    if incomplete && status != Status::Failed {
        return Evidence {
            status: Status::Inaccessible,
            counts: None,
            incomplete,
        };
    }
    Evidence {
        status,
        counts: Some(counts),
        incomplete,
    }
}

fn context_count(value: &Value) -> Option<u32> {
    // GraphQL Int is signed and at most 32 bits. The smaller cap also keeps
    // sums bounded when a malformed response repeats count entries.
    value.as_u64().filter(|&n| n <= 1_000_000).map(|n| n as u32)
}

fn check_status(value: &Value) -> Status {
    match value.as_str() {
        Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => Status::Passed,
        Some(
            "ACTION_REQUIRED" | "CANCELLED" | "ERROR" | "FAILURE" | "STALE" | "STARTUP_FAILURE"
            | "TIMED_OUT",
        ) => Status::Failed,
        Some("EXPECTED" | "IN_PROGRESS" | "PENDING" | "QUEUED" | "REQUESTED" | "WAITING") => {
            Status::Pending
        }
        _ => Status::Inaccessible,
    }
}
