use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    time::Duration,
};

use clap::Args;
use serde::{Deserialize, Serialize};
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

/// Distinguishes an omitted GraphQL field from an explicit `null` or a typed value.
#[derive(Debug, Default)]
enum FieldPresence<T> {
    #[default]
    Missing,
    Null,
    Present(T),
}

fn deserialize_field_presence<'de, T, D>(deserializer: D) -> Result<FieldPresence<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<T>::deserialize(deserializer)? {
        Some(value) => FieldPresence::Present(value),
        None => FieldPresence::Null,
    })
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlResponse {
    #[serde(default)]
    data: Option<GraphQlData>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlData {
    #[serde(default)]
    repository: Option<BTreeMap<String, Option<Value>>>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlError {
    #[serde(default, rename = "type")]
    error_type: Option<String>,
    #[serde(default)]
    path: Vec<Value>,
}

impl GraphQlError {
    fn pr_alias(&self) -> Option<&str> {
        (self.path.first().and_then(Value::as_str) == Some("repository"))
            .then(|| self.path.get(1).and_then(Value::as_str))
            .flatten()
    }

    fn is_not_found_for(&self, alias: &str) -> bool {
        self.error_type.as_deref() == Some("NOT_FOUND")
            && self.path.len() == 2
            && self.pr_alias() == Some(alias)
    }

    fn targets_field(&self, alias: &str, field: &str) -> bool {
        self.pr_alias() == Some(alias) && self.path.get(2).and_then(Value::as_str) == Some(field)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlPullRequest {
    #[serde(default)]
    head_ref_oid: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    is_draft: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_field_presence")]
    review_decision: FieldPresence<String>,
    #[serde(default)]
    commits: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlCommits {
    #[serde(default)]
    nodes: Option<Vec<Option<GraphQlCommitNode>>>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlCommitNode {
    #[serde(default)]
    commit: Option<GraphQlCommit>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlCommit {
    #[serde(default)]
    oid: Option<String>,
    #[serde(default, deserialize_with = "deserialize_field_presence")]
    status_check_rollup: FieldPresence<GraphQlRollup>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlRollup {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    contexts: Option<GraphQlContexts>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlContexts {
    #[serde(default)]
    total_count: Option<u64>,
    #[serde(default)]
    page_info: Option<GraphQlPageInfo>,
    #[serde(default)]
    check_run_counts_by_state: Option<Vec<Option<GraphQlStateCount>>>,
    #[serde(default)]
    status_context_counts_by_state: Option<Vec<Option<GraphQlStateCount>>>,
    #[serde(default)]
    nodes: Option<Vec<Option<GraphQlContextNode>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlPageInfo {
    #[serde(default)]
    has_next_page: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct GraphQlStateCount {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    count: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphQlContextNode {
    #[serde(default)]
    is_required: Option<bool>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    None,
    Inaccessible,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Available,
    Missing,
    Inaccessible,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SignalKind {
    Baseline,
    Unchanged,
    Changed,
    Unavailable,
}

#[derive(Serialize)]
struct BaseSnapshot<'a> {
    version: u32,
    repo: &'a str,
    required_checks_scope: &'static str,
    prs: &'a [PullRequest],
    #[serde(skip_serializing_if = "Option::is_none")]
    request_error: Option<&'static str>,
}

#[derive(Serialize)]
struct SnapshotOutput<'a> {
    #[serde(flatten)]
    base: BaseSnapshot<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resumed_notification_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<SignalKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notification_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_prs: Option<Vec<i32>>,
    comparison_key: String,
}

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

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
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
struct PullRequest {
    number: i32,
    url: String,
    checks_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<PrState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<bool>,
    review_decision: ReviewDecision,
    availability: Availability,
    observed_ci: Evidence,
    required_checks: Evidence,
}

impl PullRequest {
    fn signal_available(&self) -> bool {
        self.availability == Availability::Available
            && self.review_decision != ReviewDecision::Inaccessible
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
        Ok(response) => (Some(response), None),
        Err(error) => (None, Some(error)),
    };
    let repo = normalized_repo;
    let repository = response
        .as_ref()
        .and_then(|r| r.data.as_ref())
        .and_then(|d| d.repository.as_ref());
    let errors = response.as_ref().map_or(&[][..], |r| r.errors.as_slice());
    let prs: Vec<_> = numbers
        .iter()
        .map(|&number| pull_request(&repo, number, repository, errors))
        .collect();
    let base = BaseSnapshot {
        version: 1,
        repo: &repo,
        required_checks_scope: "reported_contexts",
        prs: &prs,
        request_error,
    };
    let base_value = serde_json::to_value(&base)
        .map_err(|error| CliError::Other(format!("failed to encode PR snapshot: {error}")))?;
    let comparison_key = hex::encode(Sha256::digest(base_value.to_string()));
    let mut output = SnapshotOutput {
        base,
        resumed_notification_event: None,
        signal: None,
        notification_event: None,
        signal_key: None,
        unavailable_prs: None,
        comparison_key: comparison_key.clone(),
    };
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
                    output.resumed_notification_event = Some(id.to_hex());
                }
            }
            let previous = delivery
                .as_ref()
                .and_then(delivery::Delivery::previous)
                .or(previous);
            output.signal = Some(match previous {
                None => SignalKind::Baseline,
                Some(previous) if previous == key => SignalKind::Unchanged,
                Some(_) => SignalKind::Changed,
            });
            if let Some(delivery) = &mut delivery {
                let mut observe_snapshot = base_value;
                if let Some(resumed) = &output.resumed_notification_event {
                    observe_snapshot["resumed_notification_event"] = Value::from(resumed.as_str());
                }
                if let Some(signal) = output.signal {
                    observe_snapshot["signal"] =
                        serde_json::to_value(signal).unwrap_or(Value::Null);
                }
                if let Some(id) = delivery.observe(&key, &observe_snapshot).await? {
                    output.notification_event = Some(id.to_hex());
                }
            }
            output.signal_key = Some(key);
        } else {
            output.signal = Some(SignalKind::Unavailable);
            output.unavailable_prs = Some(unavailable);
        }
    }
    let rendered = serde_json::to_value(&output)
        .map_err(|error| CliError::Other(format!("failed to encode PR snapshot: {error}")))?;
    println!("{rendered}");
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

async fn read_github(query: &str) -> Result<GraphQlResponse, &'static str> {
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
    let response: GraphQlResponse =
        serde_json::from_slice(&body).map_err(|_| "gh_request_failed")?;
    let Some(repository) = response.data.as_ref().and_then(|d| d.repository.as_ref()) else {
        return Err("gh_request_failed");
    };
    // gh exits 1 when GraphQL provides data alongside PR-scoped errors.
    let partial = exit.code() == Some(1)
        && !response.errors.is_empty()
        && response.errors.iter().all(|error| {
            error
                .pr_alias()
                .is_some_and(|alias| repository.contains_key(alias))
        });
    if !exit.success() && !partial {
        return Err("gh_request_failed");
    }
    Ok(response)
}

fn pull_request(
    repo: &str,
    number: i32,
    repository: Option<&BTreeMap<String, Option<Value>>>,
    errors: &[GraphQlError],
) -> PullRequest {
    let alias = format!("p{number}");
    let raw_entry = repository.and_then(|map| map.get(&alias));
    let raw_pr = raw_entry.and_then(Option::as_ref);
    let missing = raw_pr.is_none()
        && repository.is_some()
        && errors.iter().any(|error| error.is_not_found_for(&alias));
    let parsed_pr =
        raw_pr.and_then(|val| serde_json::from_value::<GraphQlPullRequest>(val.clone()).ok());
    let head_sha = parsed_pr
        .as_ref()
        .and_then(|pr| pr.head_ref_oid.as_ref())
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .cloned();
    let state = parsed_pr
        .as_ref()
        .and_then(|pr| pr.state.as_deref())
        .and_then(|s| match s {
            "OPEN" => Some(PrState::Open),
            "CLOSED" => Some(PrState::Closed),
            "MERGED" => Some(PrState::Merged),
            _ => None,
        });
    let draft = parsed_pr.as_ref().and_then(|pr| pr.is_draft);
    let availability = match (&head_sha, state, draft, missing) {
        (Some(_), Some(_), Some(_), _) => Availability::Available,
        (_, _, _, true) => Availability::Missing,
        _ => Availability::Inaccessible,
    };
    let review_decision = match parsed_pr.as_ref().map(|pr| &pr.review_decision) {
        Some(FieldPresence::Present(value)) => match value.as_str() {
            "APPROVED" => ReviewDecision::Approved,
            "CHANGES_REQUESTED" => ReviewDecision::ChangesRequested,
            "REVIEW_REQUIRED" => ReviewDecision::ReviewRequired,
            _ => ReviewDecision::Inaccessible,
        },
        Some(FieldPresence::Null)
            if !errors
                .iter()
                .any(|error| error.targets_field(&alias, "reviewDecision")) =>
        {
            ReviewDecision::None
        }
        _ => ReviewDecision::Inaccessible,
    };
    let commit = parsed_pr
        .as_ref()
        .and_then(|pr| pr.commits.as_ref())
        .and_then(|commits| serde_json::from_value::<GraphQlCommits>(commits.clone()).ok())
        .and_then(|commits| commits.nodes)
        .and_then(|mut nodes| nodes.drain(..).next())
        .flatten()
        .and_then(|node| node.commit);
    let ci_error = errors
        .iter()
        .any(|error| error.targets_field(&alias, "commits"));
    let (observed_ci, required_checks) = match (head_sha.as_deref(), commit.as_ref()) {
        (Some(sha), Some(commit)) if commit.oid.as_deref() == Some(sha) => {
            match &commit.status_check_rollup {
                FieldPresence::Present(rollup) => {
                    (observed(rollup), required(rollup.contexts.as_ref()))
                }
                FieldPresence::Null if !ci_error => (
                    Evidence::without_counts(Status::Missing),
                    Evidence::without_counts(Status::Missing),
                ),
                _ => (
                    Evidence::without_counts(Status::Inaccessible),
                    Evidence::without_counts(Status::Inaccessible),
                ),
            }
        }
        _ => {
            let status = if missing {
                Status::Missing
            } else {
                Status::Inaccessible
            };
            (
                Evidence::without_counts(status),
                Evidence::without_counts(status),
            )
        }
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

fn observed(rollup: &GraphQlRollup) -> Evidence {
    let contexts = rollup.contexts.as_ref();
    let total = contexts.and_then(|c| c.total_count).and_then(context_count);
    let mut counts = Counts::default();
    let mut reported = 0;
    if let Some(contexts) = contexts {
        for entries in [
            contexts.check_run_counts_by_state.as_deref(),
            contexts.status_context_counts_by_state.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            for entry in entries.iter().take(32).flatten() {
                if let Some(count) = entry.count.and_then(context_count) {
                    counts.add(check_status(entry.state.as_deref()), count);
                    reported += count;
                }
            }
        }
    }
    let status = if total == Some(0) {
        Status::Missing
    } else {
        check_status(rollup.state.as_deref())
    };
    Evidence {
        status,
        counts: (total == Some(reported)).then_some(counts),
        incomplete: false,
    }
}

fn required(contexts: Option<&GraphQlContexts>) -> Evidence {
    let Some(contexts) = contexts else {
        return Evidence {
            incomplete: true,
            ..Evidence::without_counts(Status::Inaccessible)
        };
    };
    let Some(nodes) = contexts
        .nodes
        .as_ref()
        .filter(|nodes| nodes.len() <= MAX_CONTEXTS)
    else {
        return Evidence {
            incomplete: true,
            ..Evidence::without_counts(Status::Inaccessible)
        };
    };
    let mut counts = Counts::default();
    for node in nodes {
        let Some(node) = node else {
            counts.add(Status::Inaccessible, 1);
            continue;
        };
        match node.is_required {
            Some(true) => {
                let state = if node.status.as_deref() == Some("COMPLETED") {
                    node.conclusion.as_deref()
                } else {
                    node.status.as_deref().or(node.state.as_deref())
                };
                counts.add(check_status(state), 1);
            }
            Some(false) => {}
            None => counts.add(Status::Inaccessible, 1),
        }
    }
    let incomplete = contexts.page_info.as_ref().and_then(|p| p.has_next_page) != Some(false)
        || contexts.total_count.and_then(context_count) != Some(nodes.len() as u32)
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

fn context_count(value: u64) -> Option<u32> {
    // GraphQL Int is signed and at most 32 bits. The smaller cap also keeps
    // sums bounded when a malformed response repeats count entries.
    (value <= 1_000_000).then_some(value as u32)
}

fn check_status(value: Option<&str>) -> Status {
    match value {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_graphql_decoding_projects_available_missing_and_inaccessible_prs() {
        let sha = "a".repeat(40);
        let raw = json!({
            "data": {
                "repository": {
                    "p1": {
                        "headRefOid": sha,
                        "state": "OPEN",
                        "isDraft": false,
                        "reviewDecision": "APPROVED",
                        "commits": {
                            "nodes": [{
                                "commit": {
                                    "oid": sha,
                                    "statusCheckRollup": {
                                        "state": "SUCCESS",
                                        "contexts": {
                                            "totalCount": 2,
                                            "pageInfo": {"hasNextPage": false},
                                            "checkRunCountsByState": [{"state": "SUCCESS", "count": 1}],
                                            "statusContextCountsByState": [{"state": "SUCCESS", "count": 1}],
                                            "nodes": [
                                                {"status": "COMPLETED", "conclusion": "SUCCESS", "isRequired": true},
                                                {"state": "SUCCESS", "isRequired": true}
                                            ]
                                        }
                                    }
                                }
                            }]
                        }
                    },
                    "p2": null
                }
            },
            "errors": [
                {"type": "NOT_FOUND", "path": ["repository", "p2"]}
            ]
        });
        let response: GraphQlResponse = serde_json::from_value(raw).unwrap();
        let repo = response.data.as_ref().and_then(|d| d.repository.as_ref());
        let pr1 = pull_request("owner/repo", 1, repo, &response.errors);
        assert!(pr1.signal_available());
        assert_eq!(pr1.availability, Availability::Available);
        assert_eq!(pr1.state, Some(PrState::Open));
        assert_eq!(pr1.review_decision, ReviewDecision::Approved);
        assert_eq!(pr1.observed_ci.status, Status::Passed);
        assert_eq!(pr1.required_checks.status, Status::Passed);

        let pr2 = pull_request("owner/repo", 2, repo, &response.errors);
        assert!(!pr2.signal_available());
        assert_eq!(pr2.availability, Availability::Missing);
        assert_eq!(pr2.observed_ci.status, Status::Missing);
    }

    #[test]
    fn review_decision_null_vs_error_and_incomplete_required_checks_fail_closed() {
        let sha = "b".repeat(40);
        let raw = json!({
            "data": {
                "repository": {
                    "p3": {
                        "headRefOid": sha,
                        "state": "OPEN",
                        "isDraft": true,
                        "reviewDecision": null,
                        "commits": {
                            "nodes": [{
                                "commit": {
                                    "oid": sha,
                                    "statusCheckRollup": {
                                        "state": "SUCCESS",
                                        "contexts": {
                                            "totalCount": 2,
                                            "pageInfo": {"hasNextPage": true},
                                            "checkRunCountsByState": [{"state": "SUCCESS", "count": 2}],
                                            "statusContextCountsByState": [],
                                            "nodes": [
                                                {"status": "COMPLETED", "conclusion": "SUCCESS", "isRequired": true}
                                            ]
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            },
            "errors": []
        });
        let response: GraphQlResponse = serde_json::from_value(raw).unwrap();
        let repo = response.data.as_ref().and_then(|d| d.repository.as_ref());
        let pr3 = pull_request("owner/repo", 3, repo, &response.errors);
        assert_eq!(pr3.review_decision, ReviewDecision::None);
        assert!(pr3.required_checks.incomplete);
        assert_eq!(pr3.required_checks.status, Status::Inaccessible);
        assert!(!pr3.signal_available());
    }

    #[test]
    fn nullable_or_malformed_commits_subtree_preserves_pr_metadata() {
        let sha = "c".repeat(40);
        let raw = json!({
            "data": {
                "repository": {
                    "p4": {
                        "headRefOid": sha,
                        "state": "OPEN",
                        "isDraft": false,
                        "reviewDecision": "APPROVED",
                        "commits": { "nodes": null }
                    },
                    "p5": {
                        "headRefOid": sha,
                        "state": "MERGED",
                        "isDraft": false,
                        "reviewDecision": null,
                        "commits": "malformed"
                    }
                }
            },
            "errors": [
                {"path": ["repository", "p4", "commits"], "message": "commits unavailable"}
            ]
        });
        let response: GraphQlResponse = serde_json::from_value(raw).unwrap();
        let repo = response.data.as_ref().and_then(|d| d.repository.as_ref());

        let pr4 = pull_request("owner/repo", 4, repo, &response.errors);
        assert_eq!(pr4.availability, Availability::Available);
        assert_eq!(pr4.head_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(pr4.state, Some(PrState::Open));
        assert_eq!(pr4.draft, Some(false));
        assert_eq!(pr4.review_decision, ReviewDecision::Approved);
        assert_eq!(pr4.observed_ci.status, Status::Inaccessible);
        assert_eq!(pr4.required_checks.status, Status::Inaccessible);

        let pr5 = pull_request("owner/repo", 5, repo, &response.errors);
        assert_eq!(pr5.availability, Availability::Available);
        assert_eq!(pr5.head_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(pr5.state, Some(PrState::Merged));
        assert_eq!(pr5.review_decision, ReviewDecision::None);
        assert_eq!(pr5.observed_ci.status, Status::Inaccessible);
        assert_eq!(pr5.required_checks.status, Status::Inaccessible);
    }
}
