//! Usage-limit continuation of hosted Claude runner threads
//! (`docs/work-account-routing.md` §Usage limit during a thread).
//!
//! A Claude runner that stops on `usage_limit` or `out_of_credits` writes a
//! stop record to its termination message (`buzz-acp` `checkpoint.rs`) and
//! posts no notice. This task finds the stopped runner Pod and:
//!
//! 1. Marks the account exhausted for every worker of the owner, and claims
//!    the Pod, in one write ([`crate::marks::claim`]). A Pod already claimed
//!    is skipped, so each stop continues at most once.
//! 2. Resolves the thread again. The pinned account is now marked, so the
//!    pin moves to the next eligible account of the list; a revoked, on-hold
//!    or not-enrolled entry still stops the walk.
//! 3. Posts one notice in the thread, as the agent.
//! 4. Recovers the ended session on the new account. Its replay starts at
//!    the failed request, so the new session's prompt is rebuilt from the
//!    thread's relay events, the notice included. The recovery is bound to
//!    the stopped session: it waits until that session's own tombstone
//!    exists and recovers nothing that ended later. If another path, such
//!    as the owner's next mention, restarted the thread first, the
//!    continuation ends without a launch or a second notice.
//!
//! When no account is eligible, the notice shows the earliest reset and
//! nothing launches. A manager restart between steps 1 and 4 leaves the
//! thread pinned to the new account; the owner's next mention continues it.
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::lifecycle::{self, Lifecycle};
use buzz_session_control::{ManagerError, RefusalCode, ReplyStatus};
use futures_util::future::BoxFuture;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{api::ListParams, core::DynamicObject, Api};
use nostr::{EventBuilder, Kind, PublicKey, Tag};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::manager::{Developer, Manager};
use crate::marks::{self, LimitKind, Mark};
use crate::mobile_launch::{relay_endpoint, Registration, Start};
use crate::routing::{Provider, Refusal};
use crate::work_accounts::Store;

/// How often stopped runners are looked for. The reaper ends a completed
/// session within a few of its 30-second passes, and the Pod is gone after.
const SCAN_INTERVAL: Duration = Duration::from_secs(15);
/// Continuations running at once, across owners.
const MAX_RUNNING: usize = 4;
/// Longest a replay may reach back. Equal to the harness's own cap
/// (`buzz-acp` `MAX_REPLAY_FLOOR_AGE_SECS`).
pub(crate) const MAX_FLOOR_AGE: u64 = 24 * 60 * 60;
/// The agent container, which carries the stop record.
const AGENT_CONTAINER: &str = "agent";

/// Retry pacing for one continuation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pacing {
    /// Wait between attempts while the old session is still ending or the
    /// new account's runner is busy.
    pub(crate) retry: Duration,
    /// Give up, with a notice, after this long.
    pub(crate) deadline: Duration,
}

const PACING: Pacing = Pacing {
    retry: Duration::from_secs(10),
    deadline: Duration::from_secs(10 * 60),
};

/// A runner Pod that stopped on its account's limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopped {
    /// The runner Pod's UID: the claim key, and the stopped session's
    /// initial Pod.
    pub(crate) pod: String,
    /// The Pod's name, which is also its Sandbox's name.
    pub(crate) session: String,
    pub(crate) account: String,
    pub(crate) provider: Provider,
    pub(crate) agent: PublicKey,
    pub(crate) channel: String,
    pub(crate) root: String,
    pub(crate) limit: LimitKind,
    pub(crate) resets_at: Option<i64>,
    pub(crate) floor: u64,
    /// The stopped Pod's ServiceAccount: whether it ran deny-only.
    pub(crate) service_account: Option<String>,
}

impl Stopped {
    /// Whether the stopped Pod ran with the full profile: it names a
    /// ServiceAccount other than the developer's `deny_only` one. A Pod
    /// without one is not known to have run full.
    pub(crate) fn ran_full(&self, deny_only: Option<&str>) -> bool {
        matches!(self.service_account.as_deref(), Some(account) if Some(account) != deny_only)
    }

    /// The stop record of a terminated work runner. The account and thread
    /// come from the labels and annotations the manager set; only the limit,
    /// reset, and floor come from the Pod, and each is bounded by the caller.
    pub(crate) fn of(pod: &Pod) -> Option<Self> {
        let labels = pod.metadata.labels.as_ref()?;
        if labels.contains_key(crate::claude_signin::SIGNIN_LABEL) {
            return None;
        }
        let (provider, key) = match (
            labels.get(buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL),
            labels.get(buzz_backend_kubernetes::GEMINI_ACCOUNT_LABEL),
            labels.get(buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL),
            labels.get(buzz_backend_kubernetes::GROK_ACCOUNT_LABEL),
        ) {
            (Some(key), None, None, None) => (Provider::Claude, key),
            (None, Some(key), None, None) => (Provider::Gemini, key),
            (None, None, Some(key), None) => (Provider::Codex, key),
            (None, None, None, Some(key)) => (Provider::Grok, key),
            _ => return None,
        };
        if !buzz_backend_kubernetes::is_claude_account_key(key) {
            return None;
        }
        let message = pod
            .status
            .as_ref()?
            .container_statuses
            .as_ref()?
            .iter()
            .find(|container| container.name == AGENT_CONTAINER)?
            .state
            .as_ref()?
            .terminated
            .as_ref()?
            .message
            .as_deref()?;
        let record = lifecycle::account_limit_record(message)?;
        let limit = LimitKind::parse(record["limit"].as_str()?)?;
        if !matches!(limit, LimitKind::UsageLimit | LimitKind::OutOfCredits) {
            return None;
        }
        let annotations = pod.metadata.annotations.as_ref()?;
        Some(Self {
            pod: pod.metadata.uid.clone()?,
            session: pod.metadata.name.clone()?,
            provider,
            account: format!(
                "{}{key}",
                buzz_session_control::work_accounts::ACCOUNT_ID_PREFIX
            ),
            agent: PublicKey::from_hex(annotations.get(lifecycle::ANNOTATION_PUBKEY_FULL)?).ok()?,
            channel: annotations.get(lifecycle::CHANNEL)?.clone(),
            root: annotations.get(lifecycle::THREAD)?.clone(),
            limit,
            resets_at: record["resets_at"].as_i64(),
            floor: record["floor"].as_u64()?,
            service_account: pod
                .spec
                .as_ref()
                .and_then(|spec| spec.service_account_name.clone()),
        })
    }
}

/// Tracks in-flight continuation tasks by both task ID (so panics/aborts can
/// still clear the pod UID) and UID (for O(log n) `prune_seen` membership).
#[derive(Default)]
struct InFlight {
    by_task: HashMap<tokio::task::Id, String>,
    uids: BTreeSet<String>,
}

impl InFlight {
    fn insert(&mut self, id: tokio::task::Id, pod_uid: String) {
        self.uids.insert(pod_uid.clone());
        self.by_task.insert(id, pod_uid);
    }

    fn complete(
        &mut self,
        res: Result<(tokio::task::Id, (String, Outcome)), tokio::task::JoinError>,
        seen: &mut BTreeSet<String>,
    ) {
        match res {
            Ok((task_id, (pod_uid, outcome))) => {
                self.by_task.remove(&task_id);
                self.uids.remove(&pod_uid);
                if outcome == Outcome::Retry {
                    seen.remove(&pod_uid);
                }
            }
            Err(err) => {
                if let Some(pod_uid) = self.by_task.remove(&err.id()) {
                    self.uids.remove(&pod_uid);
                    // Clear `seen` so a panic before `marks::claim` can retry;
                    // a panic after `marks::claim` is arbitrated by the durable
                    // claim record (`Outcome::Duplicate`).
                    seen.remove(&pod_uid);
                    tracing::warn!(pod = %pod_uid, error = %err, "continuation task failed");
                }
            }
        }
    }
}

/// Retain only UIDs that are still present in the cluster or currently being
/// processed in-flight, avoiding cliff-clears that would re-trigger live Pods.
fn prune_seen(
    seen: &mut BTreeSet<String>,
    live_uids: &BTreeSet<String>,
    in_flight: &BTreeSet<String>,
) {
    seen.retain(|uid| live_uids.contains(uid) || in_flight.contains(uid));
}

fn reap_completed(
    tasks: &mut tokio::task::JoinSet<(String, Outcome)>,
    seen: &mut BTreeSet<String>,
    in_flight: &mut InFlight,
) {
    while let Some(res) = tasks.try_join_next_with_id() {
        in_flight.complete(res, seen);
    }
}

async fn drain_in_flight(
    tasks: &mut tokio::task::JoinSet<(String, Outcome)>,
    seen: &mut BTreeSet<String>,
    in_flight: &mut InFlight,
) {
    while let Some(res) = tasks.join_next_with_id().await {
        in_flight.complete(res, seen);
    }
}

/// Find stopped runners and continue their threads until `stop`.
pub(crate) async fn run(manager: Arc<Manager>, relay: String, stop: CancellationToken) {
    let mut tasks: tokio::task::JoinSet<(String, Outcome)> = tokio::task::JoinSet::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut in_flight = InFlight::default();
    'scan: loop {
        reap_completed(&mut tasks, &mut seen, &mut in_flight);
        if stop.is_cancelled() {
            break;
        }
        let mut live_uids: BTreeSet<String> = BTreeSet::new();
        let mut all_listed = true;
        for (owner, developer) in manager.mention_bindings() {
            if stop.is_cancelled() {
                break 'scan;
            }
            let pods = match list_runners(&manager.cluster(), &developer.namespace).await {
                Ok(pods) => pods,
                Err(()) => {
                    all_listed = false;
                    tracing::warn!(namespace = %developer.namespace, "runner list failed; retrying");
                    continue;
                }
            };
            for pod in &pods {
                if stop.is_cancelled() {
                    break 'scan;
                }
                let Some(uid) = pod.metadata.uid.as_deref() else {
                    continue;
                };
                // Check `seen` BEFORE parsing the stop record / allocating `Stopped`.
                if seen.contains(uid) {
                    if all_listed {
                        live_uids.insert(uid.to_owned());
                    }
                    continue;
                }
                let Some(stopped) = Stopped::of(pod) else {
                    continue;
                };
                if stopped.provider == Provider::Claude && manager.routing().claude.is_none() {
                    continue;
                }
                reap_completed(&mut tasks, &mut seen, &mut in_flight);
                if tasks.len() >= MAX_RUNNING {
                    continue;
                }
                if all_listed {
                    live_uids.insert(stopped.pod.clone());
                }
                let pod_uid = stopped.pod.clone();
                seen.insert(pod_uid.clone());
                let manager = Arc::clone(&manager);
                let developer = developer.clone();
                let relay = relay.clone();
                let handle = tasks.spawn(async move {
                    let post =
                        |text: String| publish(&manager, &developer, owner, &relay, &stopped, text);
                    let outcome = continue_thread(
                        &manager, &developer, owner, &relay, &stopped, PACING, &post,
                    )
                    .await;
                    (stopped.pod, outcome)
                });
                in_flight.insert(handle.id(), pod_uid);
            }
        }
        // Forget gone Pods while retaining every still-live or in-flight Pod UID.
        if all_listed {
            prune_seen(&mut seen, &live_uids, &in_flight.uids);
        }
        let sleep = tokio::time::sleep(SCAN_INTERVAL);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = stop.cancelled() => break 'scan,
                () = &mut sleep => break,
                Some(res) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    in_flight.complete(res, &mut seen);
                }
            }
        }
    }
    // Drain workers that may already hold a durable `marks::claim` instead of
    // aborting them on `JoinSet` drop and leaving claimed threads without
    // continuation or notice.
    drain_in_flight(&mut tasks, &mut seen, &mut in_flight).await;
}

async fn list_runners(client: &kube::Client, namespace: &str) -> Result<Vec<Pod>, ()> {
    let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let claude = ListParams::default().labels(buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL);
    let gemini = ListParams::default().labels(buzz_backend_kubernetes::GEMINI_ACCOUNT_LABEL);
    let codex = ListParams::default().labels(buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL);
    let grok = ListParams::default().labels(buzz_backend_kubernetes::GROK_ACCOUNT_LABEL);
    let (mut claude, gemini, codex, grok) = tokio::try_join!(
        api.list(&claude),
        api.list(&gemini),
        api.list(&codex),
        api.list(&grok),
    )
    .map_err(|_| ())?;
    claude.items.extend(codex.items);
    claude.items.extend(gemini.items);
    claude.items.extend(grok.items);
    Ok(claude.items)
}

/// How one continuation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The thread continues on another account.
    Continued,
    /// The notice was posted and nothing launched.
    Stopped,
    /// Already handled by an earlier observation.
    Duplicate,
    /// Another path restarted the thread before the continuation's
    /// recovery; nothing launched and no failure notice was posted.
    Elsewhere,
    /// Nothing was claimed; try again on a later scan.
    Retry,
}

type Post<'a> = dyn Fn(String) -> BoxFuture<'a, ()> + Sync + 'a;

fn provider_name(provider: Provider) -> &'static str {
    provider.display_name()
}

/// Continue one stopped runner's thread. `post` publishes the one notice.
pub(crate) async fn continue_thread(
    manager: &Manager,
    developer: &Developer,
    owner: PublicKey,
    relay: &str,
    stopped: &Stopped,
    pacing: Pacing,
    post: &Post<'_>,
) -> Outcome {
    let client = manager.cluster();
    let namespace = developer.namespace.as_str();
    let now = nostr::Timestamp::now().as_secs();
    let until = marks::until(&stopped.limit, stopped.resets_at, now);
    let mark = Mark {
        limit: stopped.limit.clone(),
        until,
    };
    let reported = stopped
        .resets_at
        .and_then(|reset| u64::try_from(reset).ok())
        .filter(|reset| *reset > now);
    match marks::claim(
        &client,
        namespace,
        owner,
        &stopped.account,
        mark,
        reported,
        &stopped.pod,
        now,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return Outcome::Duplicate,
        Err(()) => return Outcome::Retry,
    }
    let aliases = Store::load(client.clone(), namespace, owner)
        .await
        .ok()
        .map(|store| {
            move |account: &str| {
                store
                    .get(account)
                    .map(|stored| stored.alias.clone())
                    .unwrap_or_else(|| "a work account".into())
            }
        });
    let alias = |account: &str| match &aliases {
        Some(aliases) => aliases(account),
        None => "a work account".into(),
    };
    // Out of credits without a reported reset has no end to name: the mark
    // is a backoff, not a reset.
    let what = match (&stopped.limit, reported) {
        (LimitKind::OutOfCredits, None) => "is out of credits".to_owned(),
        (LimitKind::OutOfCredits, Some(_)) => {
            format!("is out of credits until {}", reset_text(until, now))
        }
        _ => format!("is at its usage limit until {}", reset_text(until, now)),
    };
    let from = format!(
        "{} ({}) {what}.",
        provider_name(stopped.provider),
        alias(&stopped.account),
    );
    let floor = stopped.floor.clamp(now.saturating_sub(MAX_FLOOR_AGE), now);
    // A session that ran with the owner's full profile continues with it;
    // a deny-only one stays subject to the channel's sharing grant.
    let ran_full = stopped.ran_full(
        developer
            .deny_only
            .as_ref()
            .map(|sandbox| sandbox.service_account.as_str()),
    );
    let start = match Start::continuation(
        owner,
        stopped.agent,
        relay,
        (&stopped.channel, &stopped.root),
        floor,
        ran_full,
    ) {
        Ok(start) => start,
        Err(_) => {
            post(format!("{from} {RETRY_TEXT}")).await;
            return Outcome::Stopped;
        }
    };
    let started = tokio::time::Instant::now();
    // Move the pin first, so the notice names the account the thread is on.
    let continuation = loop {
        match start
            .pin(client.clone(), namespace, manager.routing())
            .await
        {
            Ok(Some(pinned)) => break pinned,
            Ok(None) => {
                post(format!("{from} {RETRY_TEXT}")).await;
                return Outcome::Stopped;
            }
            Err(reply) if retryable(&reply) && started.elapsed() < pacing.deadline => {
                tokio::time::sleep(pacing.retry).await;
            }
            Err(reply) => {
                post(format!("{from} {}", refusal_text(&reply, now))).await;
                return Outcome::Stopped;
            }
        }
    };
    let to = format!(
        "{} ({})",
        match Provider::parse(&continuation.pinned.route.provider) {
            Some(provider) => provider_name(provider),
            None => continuation.pinned.route.provider.as_str(),
        },
        alias(&continuation.pinned.route.account)
    );
    post(format!("{from} Continuing on {to}.")).await;
    let failed = || async {
        post(format!(
            "I could not continue on {to}. Mention me again to retry."
        ))
        .await;
        Outcome::Stopped
    };
    // Wait for the stopped session's own tombstone, then recover only it.
    let ended_before = loop {
        match ended(&client, namespace, stopped).await {
            Ok(Session::Ended { ended_before }) => break ended_before,
            Ok(Session::Elsewhere) => {
                tracing::info!("usage-limit continuation: the thread was restarted elsewhere");
                return Outcome::Elsewhere;
            }
            Ok(Session::Ending) | Err(()) if started.elapsed() < pacing.deadline => {
                tokio::time::sleep(pacing.retry).await;
            }
            Ok(Session::Ending) | Err(()) => {
                tracing::warn!("usage-limit continuation: the stopped session did not end");
                return failed().await;
            }
        }
    };
    let mut mode = "checkpoint";
    loop {
        let launch = start
            .continue_session(
                client.clone(),
                namespace,
                manager.routing(),
                &continuation,
                mode,
                ended_before,
            )
            .await;
        let reply = manager
            .run_launch(developer, owner, stopped.agent, launch)
            .await;
        let status = ReplyStatus::from_value(&reply);
        if matches!(status, Some(ReplyStatus::Ok)) {
            return Outcome::Continued;
        }
        let error = match status {
            Some(ReplyStatus::Refused(error)) => Some(error),
            _ => None,
        };
        let code = error.as_ref().and_then(ManagerError::code);
        if code == Some(&RefusalCode::NoCheckpoint) && mode == "checkpoint" {
            mode = "fresh";
            continue;
        }
        // The stopped session had ended, so a live, ending or later-ended
        // session is one another path started.
        if matches!(
            code,
            Some(
                RefusalCode::SessionActive | RefusalCode::SessionEnding | RefusalCode::SessionEnded
            )
        ) {
            tracing::info!(
                code = code.map(RefusalCode::metric_label).unwrap_or_default(),
                "usage-limit continuation: the thread was restarted elsewhere"
            );
            return Outcome::Elsewhere;
        }
        let deleting = code == Some(&RefusalCode::SessionDeleting);
        let can_retry = error
            .as_ref()
            .is_some_and(|e| e.is_retryable() == Some(true));
        if !(deleting || can_retry) || started.elapsed() >= pacing.deadline {
            tracing::warn!(
                code = code.map(RefusalCode::metric_label).unwrap_or_default(),
                "usage-limit continuation did not start"
            );
            return failed().await;
        }
        tokio::time::sleep(pacing.retry).await;
    }
}

/// The stopped runner's session, as its Sandbox shows it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    /// The reaper has not ended it yet.
    Ending,
    /// Ended. Recover only a tombstone that ended before `ended_before`,
    /// which is just past this session's end.
    Ended { ended_before: i64 },
    /// The Sandbox is gone or belongs to a later session: another path
    /// already restarted the thread.
    Elsewhere,
}

/// Read the stopped runner's Sandbox. It is the stopped session only while
/// its initial Pod is the stopped Pod. `Err` is a failed read, or an ended
/// session without a readable end time, which no recovery can bound.
async fn ended(client: &kube::Client, namespace: &str, stopped: &Stopped) -> Result<Session, ()> {
    let api: Api<DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &lifecycle::sandbox_resource());
    let Some(sandbox) = api.get_opt(&stopped.session).await.map_err(|_| ())? else {
        return Ok(Session::Elsewhere);
    };
    if lifecycle::annotation(&sandbox, lifecycle::INITIAL_POD) != Some(stopped.pod.as_str()) {
        return Ok(Session::Elsewhere);
    }
    if Lifecycle::of(&sandbox) != Lifecycle::Ended {
        return Ok(Session::Ending);
    }
    let ended_at = lifecycle::annotation(&sandbox, lifecycle::ENDED_AT)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .ok_or(())?;
    Ok(Session::Ended {
        ended_before: ended_at.timestamp().saturating_add(1),
    })
}

const RETRY_TEXT: &str =
    "I could not continue this thread on another account. Mention me again to retry.";

fn retryable(reply: &Value) -> bool {
    ManagerError::from_reply_value(reply).is_some_and(|e| e.is_retryable() == Some(true))
}

/// The notice for a resolution that found no account. A final routing
/// refusal shows its fixed text; every account exhausted shows the
/// earliest reset.
fn refusal_text(reply: &Value, now: u64) -> String {
    let error = ManagerError::from_reply_value(reply);
    let code = error.as_ref().and_then(ManagerError::code);
    if code == Some(&RefusalCode::WorkAccountsExhausted) {
        return match error.as_ref().and_then(ManagerError::resets_at) {
            Some(reset) => format!(
                "Every work account in this worker's list is at its usage limit. The earliest reset is {}. Mention me again after that.",
                reset_text(reset, now)
            ),
            None => "Every work account in this worker's list is at its usage limit. Mention me again after one resets.".into(),
        };
    }
    if let Some(message) = crate::connectors::notice(reply) {
        return format!("I could not continue: {message}");
    }
    match code.and_then(Refusal::notice) {
        Some(text) => format!("I could not continue: {text}"),
        None => RETRY_TEXT.into(),
    }
}

/// A reset time for a notice: `15:40 UTC` today, else `Dec 14 15:40 UTC`.
pub(crate) fn reset_text(at: u64, now: u64) -> String {
    use chrono::{TimeZone, Utc};
    let (Some(at), Some(now)) = (
        i64::try_from(at)
            .ok()
            .and_then(|at| Utc.timestamp_opt(at, 0).single()),
        i64::try_from(now)
            .ok()
            .and_then(|now| Utc.timestamp_opt(now, 0).single()),
    ) else {
        return "later".into();
    };
    if at.date_naive() == now.date_naive() {
        at.format("%H:%M UTC").to_string()
    } else {
        at.format("%b %-d %H:%M UTC").to_string()
    }
}

/// Post `text` in the stopped runner's thread as its agent. Bounded; a lost
/// notice is logged, and the continuation still runs.
fn publish<'a>(
    manager: &'a Manager,
    developer: &'a Developer,
    owner: PublicKey,
    relay: &'a str,
    stopped: &'a Stopped,
    text: String,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let sent = tokio::time::timeout(crate::mentions::IO_TIMEOUT, async {
            let endpoint = relay_endpoint(relay).map_err(|_| ())?;
            let api: Api<Secret> = Api::namespaced(manager.cluster(), &developer.namespace);
            let secret = api
                .get_opt(&Registration::name(owner, stopped.agent, &endpoint))
                .await
                .map_err(|_| ())?
                .ok_or(())?;
            let identity =
                crate::mentions::Identity::read(secret, &developer.namespace, owner, relay)
                    .map_err(|_| ())?;
            let tags = [
                vec!["h", &stopped.channel],
                vec!["e", &stopped.root, "", "root"],
            ]
            .into_iter()
            .map(Tag::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ())?;
            let event = EventBuilder::new(Kind::Custom(9), text)
                .tags(tags)
                .sign_with_keys(&identity.keys)
                .map_err(|_| ())?;
            let mut connection = buzz_ws_client::NostrWsConnection::connect_authenticated(
                &identity.relay,
                &identity.keys,
                Some(&identity.auth),
            )
            .await
            .map_err(|_| ())?;
            let ok = connection.send_event(event).await.map_err(|_| ())?;
            ok.accepted.then_some(()).ok_or(())
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            tracing::warn!("usage-limit continuation notice was not posted");
        }
    })
}

#[cfg(test)]
#[path = "continuation_tests.rs"]
mod tests;
