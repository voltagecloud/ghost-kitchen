//! Reconciliation of one developer namespace.
//!
//! Each namespace has one loop task that owns its [`Memory`]: a periodic pass
//! over the Sandboxes, and one Pod watch whose only job is to capture
//! termination-message checkpoint receipts before a deleted Pod takes them
//! with it.
//!
//! Reads: Sandboxes (with the apiserver `Date` as the only clock) and Pods.
//! Writes: one CAS merge patch per tombstone, a precondition-guarded delete
//! per expired tombstone, and Events. Never Secrets, never `pods/exec`, never
//! a create or a `Running` write. A CAS conflict re-reads the Sandbox and
//! re-classifies it rather than retrying a stale decision. Every write is a
//! single apiserver request, so a pass cancelled at shutdown leaves nothing
//! half-done: the next process re-observes and re-decides.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::lifecycle::{
    annotation, classify, is_checkpoint_key, sandbox_resource, Container, EndedReason,
    FailureDiagnostics, Observation, PodDiagnosticSnapshot, PodObservation, PodPhase, State,
    AGENT_CONTAINER, ANNOTATION_CHECKPOINT_BYTES, ANNOTATION_UPTIME_SECONDS, CHECKPOINT,
    CHECKPOINTING, CHECKPOINTING_DISABLED, CHECKPOINT_SOURCE, ENDED_AT, ENDED_REASON,
    FAILURE_DIAGNOSTICS, GENERATION, INITIAL_POD, LABEL_BINDING_VERSION, LABEL_MANAGED_BY,
    LIFECYCLE, LIFECYCLE_ENDED, MANAGED_BY, RECOVERED_FROM, RESTORE_CHECKPOINT,
    SANDBOX_BINDING_VERSION,
};
use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{Event, EventSource, ObjectReference, Pod};
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions};
use kube::core::{DynamicObject, ObjectMeta};
use kube::runtime::{metadata_watcher, watcher, WatchStreamExt};
use kube::Client;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::Namespace;
use crate::evidence::{self, CheckpointStore, DENY_ONLY_CHECKPOINTS};
use crate::plan::{needs_evidence, plan, Action, Evidence};
use crate::server::Health;

/// Re-classifications after a CAS conflict before giving up until next pass.
const MAX_ATTEMPTS: usize = 3;

/// Bound on one pass. Each S3 probe may take 25s, so a brownout could
/// otherwise stretch a pass of several Sandboxes past the liveness window.
/// An expired pass fails (readiness reports it) and the next one starts over.
pub const PASS_DEADLINE: Duration = Duration::from_secs(60);

// Passes start at least every max(interval, PASS_DEADLINE). The liveness
// window is at least max(3 * interval, MIN_WINDOW), so it always exceeds that
// gap as long as the deadline leaves room for one more pass within it.
const _: () = assert!(PASS_DEADLINE.as_secs() * 2 <= crate::server::MIN_WINDOW.as_secs());

/// Receipts retained per namespace. A developer namespace runs a handful of
/// sessions; beyond this the watch is being flooded and new receipts are
/// dropped (their sessions fall back to an S3 listing of their own prefix,
/// as after a restart).
const MAX_RECEIPTS: usize = 256;

/// Sanitized Pod failure snapshots retained per namespace so crash/eviction
/// diagnostics survive if a Pod disappears between reconcile passes.
const MAX_DIAGNOSTICS: usize = 256;

mod inventory;

/// The kubelet caps termination messages at 4 KiB; anything larger is not one.
const MAX_RECEIPT_BYTES: usize = 4096;

/// Every `state` label value, so a state that empties is reported as 0.
pub const STATE_LABELS: [&str; 12] = [
    "ignored",
    "binding",
    "bind_abandoned",
    "binding_incomplete",
    "active",
    "draining",
    "ending",
    "completed",
    "failed",
    "replaced",
    "lost",
    "ended",
];

/// Label selector for objects the provider marks as Sandbox sessions.
fn selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_BINDING_VERSION}={SANDBOX_BINDING_VERSION}")
}

/// Per-namespace memory across passes. Losing it (a restart) restarts every
/// timer from the next observation, which only delays decisions. It also
/// loses the receipts of Pods deleted since; for those sessions the
/// checkpoint comes from an S3 listing of the session prefix instead (see
/// `own_evidence`), never from guessing `missing`.
#[derive(Default)]
pub struct Memory {
    /// Sandbox uid → first apiserver time its bound Pod was seen absent.
    pod_missing_since: HashMap<String, DateTime<Utc>>,
    /// Sandbox uid → first apiserver time it was seen Completed.
    completed_since: HashMap<String, DateTime<Utc>>,
    /// Pod uid → the agent container's raw termination message. Untrusted
    /// until [`evidence::from_receipt`] binds it to the session prefix and S3.
    receipts: HashMap<String, String>,
    /// Pod uid → bounded, sanitized failure diagnostics captured from a
    /// failing/evicted Pod before deletion.
    diagnostics: HashMap<String, PodDiagnosticSnapshot>,
    /// (Sandbox uid, Event reason) already reported.
    reported: HashSet<(String, &'static str)>,
}

/// True when `pod` reports `Running` phase and its current `agent` container is
/// running. Used to clear stale startup-failure diagnostics once the same Pod
/// recovers, without dropping cached evidence on partial observations (such as
/// missing `status` or `containerStatuses`).
fn pod_recovered_running(pod: &Pod) -> bool {
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    if status.phase.as_deref().and_then(PodPhase::parse) != Some(PodPhase::Running) {
        return false;
    }
    status
        .container_statuses
        .as_deref()
        .into_iter()
        .flatten()
        .find(|c| c.name == AGENT_CONTAINER)
        .and_then(|c| c.state.as_ref())
        .is_some_and(|s| s.running.is_some())
}

impl Memory {
    /// Record a terminated agent container's termination message and any
    /// sanitized failure diagnostics. Fed by the Pod watch and by every pass,
    /// so a Pod deleted between passes (a stop, an eviction, a replacement)
    /// still leaves its receipt or failure evidence behind. Clears stale cached
    /// failure diagnostics for a Pod UID once that same Pod has recovered to a
    /// healthy `Running` phase with its `agent` container running.
    pub fn observe_pod(&mut self, pod: &Pod) {
        let Some(uid) = pod.metadata.uid.as_deref().filter(|u| !u.is_empty()) else {
            return;
        };
        if let Some(snapshot) = PodDiagnosticSnapshot::from_pod(pod) {
            if self.diagnostics.len() >= MAX_DIAGNOSTICS && !self.diagnostics.contains_key(uid) {
                tracing::warn!(
                    pod_uid = uid,
                    "diagnostics memory full; dropping failure snapshot"
                );
            } else {
                self.diagnostics.insert(uid.to_string(), snapshot);
            }
        } else if pod_recovered_running(pod) {
            self.diagnostics.remove(uid);
        }
        let message = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .and_then(|containers| containers.iter().find(|c| c.name == AGENT_CONTAINER))
            .and_then(|c| c.state.as_ref()?.terminated.as_ref())
            .filter(|terminated| terminated.exit_code == 0)
            .and_then(|terminated| terminated.message.as_deref())
            .filter(|m| !m.trim().is_empty() && m.len() <= MAX_RECEIPT_BYTES);
        let Some(message) = message else {
            return;
        };
        if self.receipts.len() >= MAX_RECEIPTS && !self.receipts.contains_key(uid) {
            tracing::warn!(pod_uid = uid, "receipt memory full; dropping receipt");
            return;
        }
        self.receipts.insert(uid.to_string(), message.to_string());
    }

    /// Forget everything about Sandboxes that no longer exist, and receipts or
    /// failure snapshots of Pods no live Sandbox is bound to.
    fn retain(&mut self, live: &HashSet<String>, bound_pods: &HashSet<String>) {
        self.pod_missing_since.retain(|uid, _| live.contains(uid));
        self.completed_since.retain(|uid, _| live.contains(uid));
        self.receipts.retain(|uid, _| bound_pods.contains(uid));
        self.diagnostics.retain(|uid, _| bound_pods.contains(uid));
        self.reported.retain(|(uid, _)| live.contains(uid));
    }
}

/// Counts from one pass, for metrics and logs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub states: BTreeMap<&'static str, u64>,
    pub tombstoned: u64,
    pub deleted: u64,
    pub held: u64,
    pub ignored: u64,
    pub conflicts: u64,
    /// Sum of active sandbox uptime seconds observed in this pass.
    pub active_uptime_seconds_total: u64,
    /// Oldest active sandbox age in seconds observed in this pass (0 when none).
    pub active_oldest_uptime_seconds: u64,
    /// Sessions/tombstones with a confirmed checkpoint observed in this pass.
    pub checkpoint_objects_observed: u64,
}

impl Summary {
    fn retained(&mut self, sandbox: &DynamicObject) {
        *self.states.entry("ended").or_default() += 1;
        if annotation(sandbox, CHECKPOINT).is_some_and(is_checkpoint_key) {
            self.checkpoint_objects_observed += 1;
        }
    }
}

/// Non-negative whole seconds elapsed between `created` and `end`, computed
/// from the apiserver clock (`now - creation_timestamp` or
/// `ended_at - creation_timestamp`).
pub fn uptime_seconds(created: Option<DateTime<Utc>>, end: DateTime<Utc>) -> Option<u64> {
    created.map(|c| (end - c).num_seconds().max(0) as u64)
}

const SESSION_DURATION_BUCKETS_S: [f64; 9] = [
    60.0, 300.0, 900.0, 1_800.0, 3_600.0, 7_200.0, 14_400.0, 28_800.0, 86_400.0,
];

const CHECKPOINT_BYTES_BUCKETS: [f64; 8] = [
    1_024.0,
    65_536.0,
    1_048_576.0,
    10_485_760.0,
    52_428_800.0,
    104_857_600.0,
    524_288_000.0,
    1_073_741_824.0,
];

/// Prometheus builder with explicit histogram buckets for capacity telemetry.
pub fn prometheus_builder() -> metrics_exporter_prometheus::PrometheusBuilder {
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full("buzz_sandbox_session_duration_seconds".into()),
            &SESSION_DURATION_BUCKETS_S,
        )
        .expect("valid session duration buckets")
        .set_buckets_for_metric(
            Matcher::Full("buzz_sandbox_checkpoint_bytes".into()),
            &CHECKPOINT_BYTES_BUCKETS,
        )
        .expect("valid checkpoint byte buckets")
}

/// Register Prometheus descriptions for sandbox capacity & checkpoint telemetry.
pub fn describe_telemetry_metrics() {
    metrics::describe_gauge!(
        "buzz_sandbox_active_uptime_seconds_total",
        metrics::Unit::Seconds,
        "Sum of active sandbox uptime seconds in the namespace"
    );
    metrics::describe_gauge!(
        "buzz_sandbox_active_oldest_uptime_seconds",
        metrics::Unit::Seconds,
        "Oldest active sandbox age in seconds in the namespace (0 when none)"
    );
    metrics::describe_histogram!(
        "buzz_sandbox_session_duration_seconds",
        metrics::Unit::Seconds,
        "Sandbox session duration in seconds recorded on session termination"
    );
    metrics::describe_histogram!(
        "buzz_sandbox_checkpoint_bytes",
        metrics::Unit::Bytes,
        "Confirmed checkpoint archive size in bytes recorded on session tombstone"
    );
    metrics::describe_counter!(
        "buzz_sandbox_checkpoint_bytes_total",
        metrics::Unit::Bytes,
        "Cumulative confirmed checkpoint archive bytes recorded on session tombstones"
    );
    metrics::describe_gauge!(
        "buzz_sandbox_checkpoint_objects_observed",
        "Observed sessions and tombstones with a confirmed checkpoint in the latest pass"
    );
}

fn state_label(state: &State) -> &'static str {
    match state {
        State::Ignored(_) => "ignored",
        State::Binding { abandoned: false } => "binding",
        State::Binding { abandoned: true } => "bind_abandoned",
        State::BindingIncomplete { .. } => "binding_incomplete",
        State::Active => "active",
        State::Draining => "draining",
        State::Ending { .. } => "ending",
        State::Completed { .. } => "completed",
        State::Failed { .. } => "failed",
        State::Replaced => "replaced",
        State::Lost { .. } => "lost",
        State::Ended { .. } => "ended",
    }
}

enum ApplyError {
    Conflict,
    Other(String),
}

fn reason_is(error: &kube::Error, reason: &str) -> bool {
    matches!(error, kube::Error::Api(e) if e.reason == reason)
}

/// Record one pass in metrics.
pub fn record_pass(namespace: &str, result: &Result<Summary, String>) {
    let outcome = if result.is_ok() { "ok" } else { "error" };
    metrics::counter!("buzz_sandbox_reaper_passes_total",
        "namespace" => namespace.to_string(), "result" => outcome)
    .increment(1);
    match result {
        Ok(summary) => {
            for state in STATE_LABELS {
                let count = summary.states.get(state).copied().unwrap_or_default();
                metrics::gauge!("buzz_sandbox_reaper_sessions",
                    "namespace" => namespace.to_string(), "state" => state)
                .set(count as f64);
            }
            metrics::gauge!("buzz_sandbox_reaper_checkpoint_holds",
                "namespace" => namespace.to_string())
            .set(summary.held as f64);
            metrics::gauge!("buzz_sandbox_active_uptime_seconds_total",
                "namespace" => namespace.to_string())
            .set(summary.active_uptime_seconds_total as f64);
            metrics::gauge!("buzz_sandbox_active_oldest_uptime_seconds",
                "namespace" => namespace.to_string())
            .set(summary.active_oldest_uptime_seconds as f64);
            metrics::gauge!("buzz_sandbox_checkpoint_objects_observed",
                "namespace" => namespace.to_string())
            .set(summary.checkpoint_objects_observed as f64);
            metrics::gauge!("buzz_sandbox_reaper_last_success_timestamp_seconds",
                "namespace" => namespace.to_string())
            .set(chrono::Utc::now().timestamp() as f64);
        }
        Err(error) => tracing::warn!(namespace, %error, "reconcile pass failed"),
    }
}

/// Pod and Sandbox changes schedule a pass. The periodic pass also enforces
/// age deadlines and recovers from disconnected watches. Returns only on `cancel`; a
/// pass in flight finishes first (within [`PASS_DEADLINE`]).
pub async fn run_namespace<S: CheckpointStore>(
    reconciler: Arc<Reconciler<S>>,
    name: String,
    namespace: Namespace,
    interval: Duration,
    health: Arc<Health>,
    cancel: CancellationToken,
) {
    let pods: Api<Pod> = Api::namespaced(reconciler.client.clone(), &name);
    let mut receipts = watcher(pods, watcher::Config::default().labels(&pod_selector()))
        .default_backoff()
        .boxed();
    let mut sandboxes = metadata_watcher(
        reconciler.sandboxes(&name),
        watcher::Config::default()
            .labels(&selector())
            .page_size(inventory::PAGE_SIZE),
    )
    .default_backoff()
    .boxed();
    let mut memory = Memory::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Coalesce bursts without postponing the next pass on a busy namespace.
    let mut scheduled = false;
    loop {
        let mut dirty = false;
        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            _ = ticker.tick() => {
                scheduled = false;
                // Metrics, logs, and health record the outcome.
                let _ = reconciler.pass_with_deadline(&name, &namespace, &mut memory, &health).await;
            }
            event = receipts.next() => match event {
                Some(Ok(watcher::Event::Apply(pod) | watcher::Event::Delete(pod))) => {
                    memory.observe_pod(&pod);
                    dirty = true;
                }
                Some(Ok(watcher::Event::InitApply(pod))) => memory.observe_pod(&pod),
                Some(Ok(watcher::Event::InitDone)) => dirty = true,
                Some(Ok(watcher::Event::Init)) => {}
                Some(Err(error)) => {
                    // The backoff re-establishes the watch; passes still run.
                    tracing::warn!(namespace = name, %error, "Pod watch failed; retrying");
                    metrics::counter!("buzz_sandbox_reaper_watch_errors_total",
                        "namespace" => name.clone()).increment(1);
                }
                // The watcher stream never ends; if it did, passes carry on
                // and receipts come from passes alone.
                None => receipts = futures_util::stream::pending().boxed(),
            },
            event = sandboxes.next() => match event {
                Some(Ok(watcher::Event::Apply(_) | watcher::Event::Delete(_) | watcher::Event::InitDone)) => dirty = true,
                Some(Ok(_)) => {}
                Some(Err(error)) => tracing::warn!(namespace = name, %error, "Sandbox watch failed; retrying"),
                None => sandboxes = futures_util::stream::pending().boxed(),
            },
        }
        if dirty && !scheduled {
            scheduled = true;
            ticker.reset_after(interval.min(Duration::from_millis(100)));
        }
    }
}

fn pod_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_BINDING_VERSION}={SANDBOX_BINDING_VERSION}")
}

/// Reconciler for every configured namespace.
pub struct Reconciler<S> {
    pub client: Client,
    pub store: S,
    pub dry_run: bool,
}

impl<S: CheckpointStore> Reconciler<S> {
    fn sandboxes(&self, namespace: &str) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), namespace, &sandbox_resource())
    }

    /// One loop pass: liveness is recorded when it starts, readiness when it
    /// succeeds within [`PASS_DEADLINE`].
    pub async fn pass_with_deadline(
        &self,
        namespace: &str,
        config: &Namespace,
        memory: &mut Memory,
        health: &Health,
    ) -> Result<Summary, String> {
        health.started(namespace);
        let result = tokio::time::timeout(PASS_DEADLINE, self.pass(namespace, config, memory))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "pass over {namespace} exceeded {}s; retry next pass",
                    PASS_DEADLINE.as_secs()
                ))
            });
        record_pass(namespace, &result);
        health.record(namespace, result.is_ok());
        result
    }

    /// One pass over `namespace`.
    pub async fn pass(
        &self,
        namespace: &str,
        config: &Namespace,
        memory: &mut Memory,
    ) -> Result<Summary, String> {
        let mut summary = Summary::default();
        let (sandboxes, now) = self.list_sandboxes(namespace, config, &mut summary).await?;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), namespace);
        let listed = pods
            .list(&ListParams::default().labels(&pod_selector()))
            .await
            .map_err(|e| format!("list Pods in {namespace}: {e}"))?
            .items;
        for pod in &listed {
            memory.observe_pod(pod);
        }
        let mut by_name: HashMap<String, Pod> = listed
            .into_iter()
            .filter_map(|pod| Some((pod.metadata.name.clone()?, pod)))
            .collect();
        let mut failures = 0;
        let mut live = HashSet::new();
        let mut bound_pods = HashSet::new();
        for sandbox in sandboxes {
            let Some(name) = sandbox.metadata.name.clone() else {
                continue;
            };
            live.extend(sandbox.metadata.uid.clone());
            bound_pods.extend(annotation(&sandbox, INITIAL_POD).map(str::to_string));
            let pod = by_name.remove(&name);
            if let Err(error) = self
                .reconcile_one(namespace, config, sandbox, pod, now, memory, &mut summary)
                .await
            {
                failures += 1;
                tracing::warn!(namespace, sandbox = name, %error, "reconcile failed; retrying next pass");
                metrics::counter!("buzz_sandbox_reaper_errors_total", "namespace" => namespace.to_string())
                    .increment(1);
            }
        }
        memory.retain(&live, &bound_pods);
        if failures > 0 {
            return Err(format!(
                "{failures} Sandbox reconciliations failed in {namespace}; retry next pass"
            ));
        }
        Ok(summary)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one call site per pass; a context struct would only rename the same values"
    )]
    async fn reconcile_one(
        &self,
        namespace: &str,
        config: &Namespace,
        mut sandbox: DynamicObject,
        mut pod: Option<Pod>,
        now: DateTime<Utc>,
        memory: &mut Memory,
        summary: &mut Summary,
    ) -> Result<(), String> {
        let name = sandbox.metadata.name.clone().unwrap_or_default();
        for _ in 0..MAX_ATTEMPTS {
            let uid = sandbox.metadata.uid.clone().unwrap_or_default();
            let missing_since = if annotation(&sandbox, INITIAL_POD).is_some() && pod.is_none() {
                Some(*memory.pod_missing_since.entry(uid.clone()).or_insert(now))
            } else {
                memory.pod_missing_since.remove(&uid);
                None
            };
            let observation = Observation::from_objects(&sandbox, pod.as_ref(), now, missing_since);
            let state = classify(&observation, &config.owner_pubkey);
            let evidence = self
                .evidence(&state, &sandbox, &observation, config, memory)
                .await;
            if evidence == Evidence::Unavailable {
                return Err("checkpoint evidence is unavailable; defer reconciliation".into());
            }
            let hold_since = match state {
                State::Completed { .. } | State::Failed { .. } => {
                    *memory.completed_since.entry(uid.clone()).or_insert(now)
                }
                _ => now,
            };
            let action = plan(&state, &evidence, now, hold_since);
            let failure_diagnostics = match &action {
                Action::Tombstone { reason, .. } => failure_diagnostics_for_tombstone(
                    *reason,
                    &sandbox,
                    pod.as_ref(),
                    &observation,
                    memory,
                    now,
                ),
                _ => None,
            };
            match self
                .apply(
                    namespace,
                    &sandbox,
                    &state,
                    &action,
                    failure_diagnostics.as_ref(),
                    now,
                    memory,
                    summary,
                )
                .await
            {
                Ok(()) => {
                    // A conflict can re-read a peer's new tombstone.
                    if matches!(state, State::Ended { expired: false }) {
                        summary.retained(&sandbox);
                        return Ok(());
                    }
                    *summary.states.entry(state_label(&state)).or_default() += 1;
                    if matches!(state, State::Active) {
                        let secs = uptime_seconds(observation.created, now).unwrap_or(0);
                        summary.active_uptime_seconds_total =
                            summary.active_uptime_seconds_total.saturating_add(secs);
                        summary.active_oldest_uptime_seconds =
                            summary.active_oldest_uptime_seconds.max(secs);
                    }
                    let has_confirmed_checkpoint = match &action {
                        Action::Tombstone {
                            source: Some(_), ..
                        } => true,
                        Action::Hold { .. } => evidence.has_confirmed_checkpoint(),
                        _ => false,
                    };
                    if has_confirmed_checkpoint {
                        summary.checkpoint_objects_observed += 1;
                    }
                    return Ok(());
                }
                Err(ApplyError::Other(error)) => return Err(error),
                Err(ApplyError::Conflict) => {
                    summary.conflicts += 1;
                    metrics::counter!("buzz_sandbox_reaper_cas_conflicts_total", "namespace" => namespace.to_string())
                        .increment(1);
                    let Some(fresh) = self
                        .sandboxes(namespace)
                        .get_opt(&name)
                        .await
                        .map_err(|e| format!("re-read Sandbox: {e}"))?
                    else {
                        return Ok(());
                    };
                    sandbox = fresh;
                    pod = Api::<Pod>::namespaced(self.client.clone(), namespace)
                        .get_opt(&name)
                        .await
                        .map_err(|e| format!("re-read Pod: {e}"))?;
                    if let Some(pod) = &pod {
                        memory.observe_pod(pod);
                    }
                }
            }
        }
        Err("Sandbox kept changing; deferring to next pass".into())
    }

    /// Checkpoint evidence for a session about to be tombstoned: its own
    /// receipt or listed checkpoint, or else the checkpoint a recovered
    /// session was restored from, so a failed restore or stop never orphans
    /// the original work. Its own key wins: the image restores before the
    /// harness starts, so the session's own saves include the restored work.
    async fn evidence(
        &self,
        state: &State,
        sandbox: &DynamicObject,
        observation: &Observation<'_>,
        config: &Namespace,
        memory: &Memory,
    ) -> Evidence {
        if !needs_evidence(state) {
            return Evidence::Missing;
        }
        if annotation(sandbox, CHECKPOINTING) == Some(CHECKPOINTING_DISABLED) {
            return Evidence::Unconfigured;
        }
        // A deny-only session saves under its own prefix below the
        // developer's (`<developer prefix>deny-only/`, set by the manager), so
        // the developer prefix is checked first and the deny-only one next.
        let prefixes = [
            config.checkpoint_prefix.clone(),
            format!("{}{DENY_ONLY_CHECKPOINTS}", config.checkpoint_prefix),
        ];
        for prefix in &prefixes {
            let own = self
                .own_evidence(state, sandbox, observation, prefix, memory)
                .await;
            if !matches!(own, Evidence::Missing) {
                return own;
            }
        }
        let (Some(restore), Some(_)) = (
            annotation(sandbox, RESTORE_CHECKPOINT),
            annotation(sandbox, RECOVERED_FROM),
        ) else {
            return Evidence::Missing;
        };
        for prefix in &prefixes {
            let inherited = evidence::inherited(&self.store, restore, prefix).await;
            if !matches!(inherited, Evidence::Missing) {
                return inherited;
            }
        }
        Evidence::Missing
    }

    /// The session's own checkpoint. The receipt is the bound (first) Pod's
    /// termination message: read from the live Pod when it is still there,
    /// otherwise from what the watch captured. The session prefix comes from
    /// config and the Sandbox's (validated) generation, never the Pod.
    ///
    /// Without a verified receipt, a quarantine archive stands in for it
    /// ([`evidence::quarantined`], recorded as `quarantine`): the harness
    /// writes one only after its final verified save failed, so it holds the
    /// final workspace. Otherwise the newest object S3 lists in the session
    /// prefix does ([`evidence::latest`], recorded as `listed`).
    /// The receipt may be unknown (a reaper restart or a watch gap lost it),
    /// never written (a node lost without warning), or invalid (a failed final
    /// save exits non-zero, so only the harness's background turn saves
    /// remain). A failed listing defers the session; only an empty listing
    /// records `missing`. No grace period is needed first: the harness has
    /// exited, and S3 listings are strongly consistent with completed uploads.
    async fn own_evidence(
        &self,
        state: &State,
        sandbox: &DynamicObject,
        observation: &Observation<'_>,
        developer_prefix: &str,
        memory: &Memory,
    ) -> Evidence {
        // Abandoned or never-started bindings never ran a harness.
        if matches!(
            state,
            State::Binding { .. } | State::BindingIncomplete { .. }
        ) {
            return Evidence::Missing;
        }
        let Some(initial) = observation.initial_pod else {
            return Evidence::Missing;
        };
        let Some(session_prefix) = annotation(sandbox, GENERATION)
            .and_then(|generation| evidence::session_prefix(developer_prefix, generation))
        else {
            return Evidence::Missing;
        };
        let message = match &observation.pod {
            Some(PodObservation { uid, container, .. }) if *uid == initial => match container {
                Container::Terminated { message, .. } => *message,
                _ => None,
            },
            _ => memory.receipts.get(initial).map(String::as_str),
        };
        match evidence::from_receipt(&self.store, message, &session_prefix).await {
            Evidence::Missing => match evidence::quarantined(&self.store, &session_prefix).await {
                Evidence::Missing => evidence::latest(&self.store, &session_prefix).await,
                quarantined_or_unavailable => quarantined_or_unavailable,
            },
            verified_or_unavailable => verified_or_unavailable,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one call site per pass; a context struct would only rename the same values"
    )]
    async fn apply(
        &self,
        namespace: &str,
        sandbox: &DynamicObject,
        state: &State,
        action: &Action,
        failure_diagnostics: Option<&FailureDiagnostics>,
        now: DateTime<Utc>,
        memory: &mut Memory,
        summary: &mut Summary,
    ) -> Result<(), ApplyError> {
        let name = sandbox.metadata.name.as_deref().unwrap_or_default();
        match action {
            Action::None => Ok(()),
            Action::Ignore(why) => {
                summary.ignored += 1;
                self.report(
                    namespace,
                    sandbox,
                    memory,
                    "SandboxIgnored",
                    "Warning",
                    &format!(
                        "buzz-sandbox-reaper leaves this Sandbox alone: {}",
                        why.as_str()
                    ),
                    now,
                )
                .await;
                Ok(())
            }
            Action::Hold { until } => {
                summary.held += 1;
                self.report(
                    namespace,
                    sandbox,
                    memory,
                    "CheckpointMissing",
                    "Warning",
                    &format!(
                        "session completed without a verified checkpoint; holding until {}",
                        until.to_rfc3339_opts(SecondsFormat::Secs, true)
                    ),
                    now,
                )
                .await;
                Ok(())
            }
            Action::Tombstone {
                reason,
                checkpoint,
                source,
                checkpoint_bytes,
            } => {
                let uptime_secs = uptime_seconds(
                    sandbox.metadata.creation_timestamp.as_ref().map(|t| t.0),
                    now,
                );
                tracing::info!(
                    namespace,
                    sandbox = name,
                    state = state_label(state),
                    reason = reason.as_str(),
                    checkpoint,
                    source,
                    uptime_secs,
                    checkpoint_bytes,
                    dry_run = self.dry_run,
                    "tombstoning session"
                );
                if self.dry_run {
                    return Ok(());
                }
                let encoded_diagnostics = failure_diagnostics.and_then(FailureDiagnostics::encode);
                let diagnostics_summary =
                    failure_diagnostics.and_then(FailureDiagnostics::summary_detail);
                let patch = tombstone_patch(
                    sandbox,
                    reason.as_str(),
                    checkpoint,
                    *source,
                    uptime_secs,
                    *checkpoint_bytes,
                    encoded_diagnostics.as_deref(),
                    now,
                );
                match self
                    .sandboxes(namespace)
                    .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                    .await
                {
                    Ok(_) => {}
                    Err(e) if reason_is(&e, "Conflict") => return Err(ApplyError::Conflict),
                    Err(e) if reason_is(&e, "NotFound") => return Ok(()),
                    Err(e) => return Err(ApplyError::Other(format!("tombstone Sandbox: {e}"))),
                }
                summary.tombstoned += 1;
                metrics::counter!("buzz_sandbox_reaper_tombstones_total",
                    "namespace" => namespace.to_string(), "reason" => reason.as_str())
                .increment(1);
                if let Some(secs) = uptime_secs {
                    metrics::histogram!(
                        "buzz_sandbox_session_duration_seconds",
                        "namespace" => namespace.to_string(),
                        "reason" => reason.as_str()
                    )
                    .record(secs as f64);
                }
                if let (Some(src), Some(bytes)) = (*source, *checkpoint_bytes) {
                    metrics::histogram!(
                        "buzz_sandbox_checkpoint_bytes",
                        "namespace" => namespace.to_string(),
                        "source" => src
                    )
                    .record(bytes as f64);
                    metrics::counter!(
                        "buzz_sandbox_checkpoint_bytes_total",
                        "namespace" => namespace.to_string()
                    )
                    .increment(bytes);
                }
                self.report(
                    namespace,
                    sandbox,
                    memory,
                    "SessionEnded",
                    "Normal",
                    &format!(
                        "session ended ({}); checkpoint: {checkpoint}{}{}",
                        reason.as_str(),
                        source
                            .map(|s| format!(" (source: {s})"))
                            .unwrap_or_default(),
                        diagnostics_summary
                            .as_deref()
                            .map(|d| format!("; diagnostics: {d}"))
                            .unwrap_or_default()
                    ),
                    now,
                )
                .await;
                Ok(())
            }
            Action::Delete => {
                tracing::info!(
                    namespace,
                    sandbox = name,
                    dry_run = self.dry_run,
                    "deleting expired tombstone"
                );
                if self.dry_run {
                    return Ok(());
                }
                let params = DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: sandbox.metadata.uid.clone(),
                        resource_version: sandbox.metadata.resource_version.clone(),
                    }),
                    ..Default::default()
                };
                match self.sandboxes(namespace).delete(name, &params).await {
                    Ok(_) => {}
                    Err(e) if reason_is(&e, "Conflict") => return Err(ApplyError::Conflict),
                    Err(e) if reason_is(&e, "NotFound") => return Ok(()),
                    Err(e) => return Err(ApplyError::Other(format!("delete tombstone: {e}"))),
                }
                summary.deleted += 1;
                metrics::counter!("buzz_sandbox_reaper_tombstones_deleted_total",
                    "namespace" => namespace.to_string())
                .increment(1);
                Ok(())
            }
        }
    }

    /// Emit one Event per (Sandbox, reason). Advisory: a failure is logged and
    /// retried on the next pass because it is not recorded as reported.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call site per pass; a context struct would only rename the same values"
    )]
    async fn report(
        &self,
        namespace: &str,
        sandbox: &DynamicObject,
        memory: &mut Memory,
        reason: &'static str,
        kind: &str,
        message: &str,
        now: DateTime<Utc>,
    ) {
        let uid = sandbox.metadata.uid.clone().unwrap_or_default();
        if self.dry_run || memory.reported.contains(&(uid.clone(), reason)) {
            return;
        }
        let name = sandbox.metadata.name.clone().unwrap_or_default();
        let time = k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(now);
        let event = Event {
            metadata: ObjectMeta {
                generate_name: Some(format!("{name}.")),
                namespace: Some(namespace.to_string()),
                ..Default::default()
            },
            involved_object: ObjectReference {
                api_version: Some("agents.x-k8s.io/v1beta1".into()),
                kind: Some("Sandbox".into()),
                name: Some(name),
                namespace: Some(namespace.to_string()),
                uid: Some(uid.clone()),
                ..Default::default()
            },
            reason: Some(reason.into()),
            message: Some(message.into()),
            type_: Some(kind.into()),
            source: Some(EventSource {
                component: Some("buzz-sandbox-reaper".into()),
                ..Default::default()
            }),
            reporting_component: Some("buzz-sandbox-reaper".into()),
            reporting_instance: Some("buzz-sandbox-reaper".into()),
            first_timestamp: Some(time.clone()),
            last_timestamp: Some(time),
            count: Some(1),
            ..Default::default()
        };
        let events: Api<Event> = Api::namespaced(self.client.clone(), namespace);
        match events.create(&PostParams::default(), &event).await {
            Ok(_) => {
                memory.reported.insert((uid, reason));
            }
            Err(error) => tracing::warn!(namespace, reason, %error, "could not record Event"),
        }
    }
}

/// Capture generation-bound failure diagnostics for a failed tombstone before
/// Pod cleanup. Never returns diagnostics for non-failure endings (`Completed`,
/// `Stopped`, `Replaced`, `BindAbandoned`) and never reads from an unowned or
/// replacement Pod.
fn failure_diagnostics_for_tombstone(
    reason: EndedReason,
    sandbox: &DynamicObject,
    pod: Option<&Pod>,
    observation: &Observation<'_>,
    memory: &Memory,
    now: DateTime<Utc>,
) -> Option<FailureDiagnostics> {
    if !matches!(
        reason,
        EndedReason::Failed | EndedReason::BindingFailed | EndedReason::Lost
    ) {
        return None;
    }
    let generation = annotation(sandbox, GENERATION)?;
    let initial_uid = observation.initial_pod?;
    let live_snapshot = pod
        .filter(|_| {
            observation
                .pod
                .as_ref()
                .is_some_and(|observed| observed.owned && observed.uid == initial_uid)
        })
        .and_then(PodDiagnosticSnapshot::from_pod);
    let snapshot = live_snapshot
        .as_ref()
        .or_else(|| memory.diagnostics.get(initial_uid))?;
    FailureDiagnostics::from_snapshot(snapshot, generation, Some(initial_uid), now)
}

/// The one write that ends a session: a JSON merge patch guarded by the
/// observed resourceVersion. It only ever sets `Suspended`. A `None` source,
/// uptime, checkpoint byte size, or failure diagnostics removes any stale
/// value (merge patch `null`).
#[expect(
    clippy::too_many_arguments,
    reason = "single tombstone merge-patch builder; each field maps one-to-one to a Sandbox annotation"
)]
pub fn tombstone_patch(
    sandbox: &DynamicObject,
    reason: &str,
    checkpoint: &str,
    source: Option<&str>,
    uptime_secs: Option<u64>,
    checkpoint_bytes: Option<u64>,
    failure_diagnostics: Option<&str>,
    now: DateTime<Utc>,
) -> serde_json::Value {
    let uptime = uptime_secs.map(|secs| secs.to_string());
    let bytes = checkpoint_bytes.map(|b| b.to_string());
    json!({
        "metadata": {
            "resourceVersion": sandbox.metadata.resource_version,
            "annotations": {
                (LIFECYCLE): LIFECYCLE_ENDED,
                (ENDED_REASON): reason,
                (ENDED_AT): now.to_rfc3339_opts(SecondsFormat::Secs, true),
                (CHECKPOINT): checkpoint,
                (CHECKPOINT_SOURCE): source,
                (ANNOTATION_UPTIME_SECONDS): uptime,
                (ANNOTATION_CHECKPOINT_BYTES): bytes,
                (FAILURE_DIAGNOSTICS): failure_diagnostics,
            },
        },
        "spec": {"operatingMode": "Suspended"},
    })
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use crate::evidence::tests::FakeStore;
    use crate::server::MIN_WINDOW;

    /// A pass whose dependency never answers ends at the deadline as a
    /// failure. Liveness was recorded when it started; readiness was not.
    #[tokio::test(start_paused = true)]
    async fn a_hung_pass_fails_at_the_deadline_and_stays_live() {
        let hung = tower::service_fn(|_: http::Request<kube::client::Body>| {
            std::future::pending::<
                Result<http::Response<kube::client::Body>, std::convert::Infallible>,
            >()
        });
        let reconciler = Reconciler {
            client: Client::new(hung, "default"),
            store: FakeStore::default(),
            dry_run: false,
        };
        let config = Namespace {
            developer: "dev".into(),
            owner_pubkey: "a".repeat(64),
            checkpoint_prefix: "dev/".into(),
        };
        let health = Health::new(["ns".to_string()], Duration::from_secs(30));
        // Past the startup grace, liveness depends on recorded progress.
        tokio::time::advance(MIN_WINDOW * 2).await;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            PASS_DEADLINE * 2,
            reconciler.pass_with_deadline("ns", &config, &mut Memory::default(), &health),
        )
        .await
        .expect("PASS_DEADLINE bounds the pass");
        assert!(result.unwrap_err().contains("exceeded"));
        assert_eq!(started.elapsed(), PASS_DEADLINE);
        assert!(health.live());
        assert!(!health.ready());
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
