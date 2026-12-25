//! Concurrent swarm fan-out scheduler, completion reconciler, and parent-thread
//! fan-in notifier.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::lifecycle::{
    self, annotation, sandbox_resource, EndedReason, Observation, State as LifecycleState,
    AGENT_CONTAINER, ENDED_REASON, GENERATION, INITIAL_POD, LABEL_SWARM_ID, OWNER, RECOVERED_FROM,
    SWARM_ID, SWARM_WORKER,
};
use buzz_backend_kubernetes::provider::{
    stop_named_generation, BindObserver, DeployedSandbox, SandboxOptions, StopState, SwarmMeta,
};
use buzz_session_control::{swarm::NotifyMode, ManagerError, RefusalCode, ReplyStatus};
use buzz_ws_client::NostrWsConnection;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{api::ListParams, core::DynamicObject, Api, ResourceExt};
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag, Timestamp};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::store::{self, SwarmRecord, SwarmState, WorkerRecord, WorkerState};
use crate::manager::{Developer, Manager};
use crate::mentions::Identity;
use crate::mobile_launch::{Registration, Start};

const TICK_INTERVAL: Duration = Duration::from_secs(5);
const PRUNE_EVERY_TICKS: u64 = 120; // ~10 minutes
const MAX_LAUNCH_ATTEMPTS: u8 = 12;
const MAX_PARENT_SUMMARY_ATTEMPTS: u8 = 3;
const RELAY_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Lease duration for a `Launching` claim before the reconciler treats an
/// unfinished launch (e.g. across a manager restart) as abandoned.
pub(super) const LAUNCH_CLAIM_LEASE_SECS: u64 = 180;

/// Main background loop wired into `serve::run_services`.
pub(crate) async fn run(manager: Arc<Manager>, stop: CancellationToken) {
    let notify = manager.swarm_coordinator().notifier();
    let permits = Arc::new(Semaphore::new(manager.swarm_limits().global_launch_permits));
    let mut tick = tokio::time::interval(TICK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick_count: u64 = 0;

    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            () = notify.notified() => {}
            _ = tick.tick() => {
                tick_count = tick_count.wrapping_add(1);
            }
        }
        if stop.is_cancelled() {
            break;
        }
        run_once(
            &manager,
            &permits,
            tick_count.is_multiple_of(PRUNE_EVERY_TICKS),
        )
        .await;
    }
}

/// Execute a single reconcile + fan-out + fan-in pass across all configured
/// developers. Also invoked directly by unit tests for deterministic stepping.
pub(crate) async fn run_once(manager: &Arc<Manager>, permits: &Arc<Semaphore>, prune: bool) {
    for developer in manager.developers_slice() {
        if prune {
            store::prune_expired(&manager.cluster(), &developer.namespace).await;
        }
        reconcile_namespace(manager, developer, permits).await;
    }
}

async fn reconcile_namespace(
    manager: &Arc<Manager>,
    developer: &Developer,
    permits: &Arc<Semaphore>,
) {
    let swarms = match store::list(
        &manager.cluster(),
        &developer.namespace,
        Some(developer.owner),
        false,
    )
    .await
    {
        Ok(list) => list,
        Err(error) => {
            tracing::warn!(namespace = %developer.namespace, ?error, "swarm list failed");
            return;
        }
    };
    let now_for_admit = Timestamp::now().as_secs();
    let mut admitted_swarms = Vec::with_capacity(swarms.len());
    for stored in swarms {
        if stored.record.admitted {
            admitted_swarms.push(stored.record);
            continue;
        }
        if let Some(promoted) =
            reconcile_unadmitted_swarm(manager, developer, stored, now_for_admit).await
        {
            admitted_swarms.push(promoted);
        }
    }

    let relevant: Vec<SwarmRecord> = admitted_swarms
        .into_iter()
        .filter(|r| {
            !r.state.is_terminal()
                || r.has_pending_stops()
                || r.has_pending_each_notices()
                || (r.parent_thread_root.is_some()
                    && r.notify_mode != NotifyMode::None
                    && r.parent_summary_event_id.is_none()
                    && r.parent_summary_attempts < MAX_PARENT_SUMMARY_ATTEMPTS)
        })
        .collect();
    if relevant.is_empty() {
        return;
    }

    // Propagate list errors: never treat a Kubernetes API failure as confirmed
    // Sandbox deletion.
    let (sandboxes_by_name, pods_by_name) =
        match snapshot_swarm_resources(&manager.cluster(), &developer.namespace).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    namespace = %developer.namespace,
                    %error,
                    "swarm resource list failed; skipping reconcile tick"
                );
                return;
            }
        };

    // 1. Reconcile pending stops, abandoned launches, and Running workers.
    let mut active_swarms: Vec<Arc<SwarmRecord>> = Vec::new();
    for swarm in relevant {
        let updated =
            reconcile_swarm_workers(manager, developer, swarm, &sandboxes_by_name, &pods_by_name)
                .await;
        let updated = flush_parent_notifications(manager, developer, updated).await;
        if !updated.state.is_terminal() && !updated.cancel_requested {
            active_swarms.push(Arc::new(updated));
        }
    }

    if active_swarms.is_empty() {
        return;
    }

    // 2. Fair round-robin selection of Queued workers across all active swarms
    //    for this developer (so multiple swarms from one PA thread share slots).
    let now = Timestamp::now().as_secs();
    let mut launch_plan: Vec<(Arc<SwarmRecord>, WorkerRecord)> = Vec::new();
    let mut planned_per_swarm: Vec<usize> = vec![0; active_swarms.len()];
    let mut cursors: Vec<usize> = vec![0; active_swarms.len()];
    let max_batch = permits.available_permits().max(1);

    loop {
        let mut added_any = false;
        for (idx, swarm) in active_swarms.iter().enumerate() {
            if launch_plan.len() >= max_batch {
                break;
            }
            let in_flight = swarm
                .workers
                .iter()
                .filter(|w| w.state.is_in_flight())
                .count()
                + planned_per_swarm[idx];
            let limit = manager
                .swarm_limits()
                .effective_concurrency(swarm.max_concurrency);
            if in_flight >= limit {
                continue;
            }
            let cursor = &mut cursors[idx];
            while *cursor < swarm.workers.len() {
                let candidate = &swarm.workers[*cursor];
                *cursor += 1;
                if candidate.state == WorkerState::Queued
                    && !candidate.stop_requested
                    && candidate.retry_after <= now
                {
                    launch_plan.push((Arc::clone(swarm), candidate.clone()));
                    planned_per_swarm[idx] += 1;
                    added_any = true;
                    break;
                }
            }
        }
        if !added_any || launch_plan.len() >= max_batch {
            break;
        }
    }

    // 3. Dispatch planned launches concurrently.
    let mut launches = JoinSet::new();
    for (swarm, worker) in launch_plan {
        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            break;
        };
        let manager = Arc::clone(manager);
        let developer = developer.clone();
        launches.spawn(async move {
            let _permit = permit;
            launch_worker(&manager, &developer, &swarm, &worker).await;
        });
    }
    while launches.join_next().await.is_some() {}
}

/// Reconcile an unadmitted (`admitted == false`) swarm Secret without ever
/// deleting a swarm that its creator committed concurrently.
async fn reconcile_unadmitted_swarm(
    manager: &Manager,
    developer: &Developer,
    stored: store::StoredSwarm,
    now: u64,
) -> Option<SwarmRecord> {
    reconcile_unadmitted_swarm_with_hook(manager, developer, stored, now, || Box::pin(async {}))
        .await
}

/// Test-hookable implementation of [`reconcile_unadmitted_swarm`]: `after_pending_read`
/// runs right after observing `is_owner_slot_admitted == false` and before
/// retiring the pending slot via CAS + preconditioned Secret deletion.
pub(super) async fn reconcile_unadmitted_swarm_with_hook<F>(
    manager: &Manager,
    developer: &Developer,
    stored: store::StoredSwarm,
    now: u64,
    mut after_pending_read: F,
) -> Option<SwarmRecord>
where
    F: FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
{
    let rec = stored.record;
    if rec.admitted {
        return Some(rec);
    }
    let promote = |client: kube::Client, namespace: String, swarm_id: String| async move {
        store::update_cas(&client, &namespace, &swarm_id, |r| {
            if r.admitted {
                return Ok(false);
            }
            r.admitted = true;
            Ok(true)
        })
        .await
        .ok()
        .map(|(promoted, _)| promoted)
    };
    match store::is_owner_slot_admitted(
        &manager.cluster(),
        &developer.namespace,
        rec.owner,
        &rec.swarm_id,
    )
    .await
    {
        Ok(true) => promote(manager.cluster(), developer.namespace.clone(), rec.swarm_id).await,
        Ok(false) => {
            if now.saturating_sub(rec.created_at) < store::SLOT_RESERVATION_LEASE_SECS {
                return None;
            }
            after_pending_read().await;
            // Win a CAS write retiring the pending reservation BEFORE touching
            // the unpublished Secret, and fence Secret deletion on its exact
            // observed `(uid, resourceVersion)`.
            match store::retire_expired_pending_slot(
                &manager.cluster(),
                &developer.namespace,
                rec.owner,
                &rec.swarm_id,
                now,
            )
            .await
            {
                Ok(true) => {
                    let _ = store::delete_swarm_secret_preconditioned(
                        &manager.cluster(),
                        &developer.namespace,
                        &rec.swarm_id,
                        stored.secret.metadata.uid,
                        stored.secret.metadata.resource_version,
                    )
                    .await;
                    None
                }
                Ok(false) => {
                    // Creator won commit_owner_slot while cleanup was paused:
                    // promote the record instead of deleting it!
                    if matches!(
                        store::is_owner_slot_admitted(
                            &manager.cluster(),
                            &developer.namespace,
                            rec.owner,
                            &rec.swarm_id,
                        )
                        .await,
                        Ok(true)
                    ) {
                        promote(manager.cluster(), developer.namespace.clone(), rec.swarm_id).await
                    } else {
                        None
                    }
                }
                Err(_) => None,
            }
        }
        Err(_) => None,
    }
}

pub(super) async fn snapshot_swarm_resources(
    client: &kube::Client,
    namespace: &str,
) -> Result<(HashMap<String, DynamicObject>, HashMap<String, Pod>), kube::Error> {
    let sandboxes_api: Api<DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &sandbox_resource());
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().labels(LABEL_SWARM_ID);
    let sandboxes = sandboxes_api
        .list(&params)
        .await?
        .items
        .into_iter()
        .map(|obj| (obj.name_any(), obj))
        .collect::<HashMap<_, _>>();
    let pods = pods_api
        .list(&params)
        .await?
        .items
        .into_iter()
        .map(|pod| (pod.name_any(), pod))
        .collect::<HashMap<_, _>>();
    Ok((sandboxes, pods))
}

pub(super) fn deterministic_sandbox_name(
    channel_id: &str,
    thread_root: &str,
    agent: PublicKey,
) -> String {
    SandboxOptions::Thread {
        channel_id: channel_id.to_owned(),
        thread_root: thread_root.to_owned(),
        recovery: None,
        swarm: None,
    }
    .sandbox_name(&agent.to_hex())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkerOutcome {
    pub state: WorkerState,
    pub error_code: Option<String>,
    pub completion_event_id: Option<String>,
    pub summary_excerpt: Option<String>,
}

fn pod_exit_code(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == AGENT_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| t.exit_code)
}

/// Classify a `Running` worker against a clean cluster snapshot.
///
/// - When `sandbox` is `None` (confirmed absent from a successful `List`),
///   returns `Failed("sandbox_deleted")` so deleted Sandboxes never hold slots
///   forever.
/// - When `expected_pod_uid` is `Some` and differs from the Sandbox's
///   `INITIAL_POD` annotation (or live Pod UID), returns `Failed("replaced")`
///   so a same-name replacement's outcome is never misattributed.
pub(super) fn classify_worker(
    sandbox: Option<&DynamicObject>,
    pod: Option<&Pod>,
    expected_owner: &str,
    expected_pod_uid: Option<&str>,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Option<WorkerOutcome> {
    let Some(sandbox) = sandbox else {
        return Some(WorkerOutcome {
            state: WorkerState::Failed,
            error_code: Some("sandbox_deleted".into()),
            completion_event_id: None,
            summary_excerpt: None,
        });
    };

    if let Some(expected_uid) = expected_pod_uid {
        let actual_uid = annotation(sandbox, INITIAL_POD)
            .or_else(|| pod.and_then(|p| p.metadata.uid.as_deref()));
        if actual_uid.is_some_and(|uid| uid != expected_uid) {
            return Some(WorkerOutcome {
                state: WorkerState::Failed,
                error_code: Some("replaced".into()),
                completion_event_id: None,
                summary_excerpt: None,
            });
        }
    }

    let exit_code = pod.and_then(pod_exit_code).unwrap_or(0);
    let obs = Observation::from_objects(sandbox, pod, now_utc, None);
    let state = lifecycle::classify(&obs, expected_owner);
    match state {
        LifecycleState::Completed { .. } => {
            if exit_code == 0 {
                Some(WorkerOutcome {
                    state: WorkerState::Completed,
                    error_code: None,
                    completion_event_id: None,
                    summary_excerpt: None,
                })
            } else {
                Some(WorkerOutcome {
                    state: WorkerState::Failed,
                    error_code: Some(format!("exit_{exit_code}")),
                    completion_event_id: None,
                    summary_excerpt: None,
                })
            }
        }
        LifecycleState::Failed {
            exit_code: failed_code,
            reason,
            ..
        } => {
            let code = failed_code
                .map(|c| format!("exit_{c}"))
                .or(reason)
                .unwrap_or_else(|| "pod_failed".into());
            Some(WorkerOutcome {
                state: WorkerState::Failed,
                error_code: Some(code),
                completion_event_id: None,
                summary_excerpt: None,
            })
        }
        LifecycleState::Ended { .. } => {
            let reason = annotation(sandbox, ENDED_REASON).unwrap_or("completed");
            if reason == EndedReason::Completed.as_str() && exit_code == 0 {
                Some(WorkerOutcome {
                    state: WorkerState::Completed,
                    error_code: None,
                    completion_event_id: None,
                    summary_excerpt: None,
                })
            } else {
                Some(WorkerOutcome {
                    state: WorkerState::Failed,
                    error_code: Some(reason.to_owned()),
                    completion_event_id: None,
                    summary_excerpt: None,
                })
            }
        }
        LifecycleState::Lost { confirmed: true } => Some(WorkerOutcome {
            state: WorkerState::Failed,
            error_code: Some("lost".into()),
            completion_event_id: None,
            summary_excerpt: None,
        }),
        LifecycleState::Binding { abandoned: true }
        | LifecycleState::BindingIncomplete { expired: true } => Some(WorkerOutcome {
            state: WorkerState::Failed,
            error_code: Some("binding_failed".into()),
            completion_event_id: None,
            summary_excerpt: None,
        }),
        LifecycleState::Replaced => Some(WorkerOutcome {
            state: WorkerState::Failed,
            error_code: Some("replaced".into()),
            completion_event_id: None,
            summary_excerpt: None,
        }),
        LifecycleState::Binding { abandoned: false }
        | LifecycleState::BindingIncomplete { expired: false }
        | LifecycleState::Lost { confirmed: false }
        | LifecycleState::Active
        | LifecycleState::Draining
        | LifecycleState::Ending { .. }
        | LifecycleState::Ignored(_) => None,
    }
}

/// Whether `sb` is provably the original un-recovered Sandbox created for this
/// `(owner, swarm_id, roster_name)` worker.
fn is_original_swarm_sandbox(
    sb: &DynamicObject,
    owner_hex: &str,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) -> bool {
    annotation(sb, OWNER) == Some(owner_hex)
        && annotation(sb, SWARM_ID) == Some(swarm.swarm_id.as_str())
        && annotation(sb, SWARM_WORKER) == Some(worker.roster_name.as_str())
        && annotation(sb, RECOVERED_FROM).is_none()
}

/// Whether `sb` matches `worker`'s known identity (generation and Pod UID when
/// recorded, or original un-recovered swarm attribution when generation is not
/// yet recorded). Prevents adopting or learning the generation of a same-name
/// replacement Sandbox.
fn sandbox_matches_worker_identity(
    sb: &DynamicObject,
    owner_hex: &str,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) -> bool {
    if annotation(sb, OWNER) != Some(owner_hex) {
        return false;
    }
    if let Some(expected_gen) = worker.generation.as_deref() {
        if annotation(sb, GENERATION) != Some(expected_gen) {
            return false;
        }
    } else if !is_original_swarm_sandbox(sb, owner_hex, swarm, worker) {
        return false;
    }
    if let Some(expected_uid) = worker.pod_uid.as_deref() {
        if let Some(actual_uid) = annotation(sb, INITIAL_POD) {
            if actual_uid != expected_uid {
                return false;
            }
        }
    }
    true
}

enum LaunchingAction {
    Adopt {
        sandbox_name: String,
        generation: Option<String>,
        pod_uid: Option<String>,
        outcome: Option<WorkerOutcome>,
    },
    Requeue,
    Abandon,
    Replaced,
}

async fn reconcile_swarm_workers(
    manager: &Manager,
    developer: &Developer,
    swarm: SwarmRecord,
    sandboxes: &HashMap<String, DynamicObject>,
    pods: &HashMap<String, Pod>,
) -> SwarmRecord {
    let now_utc = chrono::Utc::now();
    let now = Timestamp::now().as_secs();
    let owner_hex = swarm.owner.to_hex();

    let mut cleared_stops: BTreeSet<String> = BTreeSet::new();
    let mut launch_actions: BTreeMap<String, LaunchingAction> = BTreeMap::new();
    let mut running_transitions: BTreeMap<String, WorkerOutcome> = BTreeMap::new();
    let mut observed_generations: BTreeMap<String, String> = BTreeMap::new();

    for worker in &swarm.workers {
        let det_name = worker.sandbox_name.clone().unwrap_or_else(|| {
            deterministic_sandbox_name(&swarm.channel_id, &worker.thread_root, worker.agent_pubkey)
        });

        // 1. Retry unconfirmed stop requests until the target generation is
        //    confirmed `Ended` or `Absent` (or replaced by a newer generation)
        //    and no active launch claim remains in flight.
        if worker.stop_requested {
            let active_claim =
                worker.claim_id.is_some() && worker.claim_expires_at.unwrap_or(0) > now;
            if active_claim {
                // The in-flight `launch_worker` owns fencing until lease expiry.
                continue;
            }
            match sandboxes.get(&det_name) {
                None => {
                    cleared_stops.insert(worker.roster_name.clone());
                }
                Some(sb) => {
                    // Strict generation fence: NEVER issue an unfenced stop.
                    // - If we know `worker.generation`, require exact match.
                    // - If `worker.generation` is None, attribute ONLY if the
                    //   Sandbox is provably this un-recovered swarm worker
                    //   (`SWARM_ID`, `SWARM_WORKER`, no `RECOVERED_FROM`).
                    let target_gen = match worker.generation.as_deref() {
                        Some(expected_gen) => {
                            if annotation(sb, GENERATION) != Some(expected_gen) {
                                cleared_stops.insert(worker.roster_name.clone());
                                continue;
                            }
                            expected_gen.to_owned()
                        }
                        None => {
                            let attributable = annotation(sb, SWARM_ID)
                                == Some(swarm.swarm_id.as_str())
                                && annotation(sb, SWARM_WORKER)
                                    == Some(worker.roster_name.as_str())
                                && annotation(sb, RECOVERED_FROM).is_none();
                            if !attributable {
                                // Replacement Sandbox not attributable to this
                                // attempt — NEVER suspend it.
                                cleared_stops.insert(worker.roster_name.clone());
                                continue;
                            }
                            match annotation(sb, GENERATION) {
                                Some(gen) => gen.to_owned(),
                                None => continue,
                            }
                        }
                    };
                    let obs = Observation::from_objects(sb, pods.get(&det_name), now_utc, None);
                    match lifecycle::classify(&obs, &owner_hex) {
                        LifecycleState::Ended { .. } => {
                            cleared_stops.insert(worker.roster_name.clone());
                        }
                        LifecycleState::Ending { .. } | LifecycleState::Draining => {
                            // Already draining; keep `stop_requested = true`
                            // until reconciliation observes `Ended` or absent.
                        }
                        _ => {
                            match stop_named_generation(
                                manager.cluster(),
                                &developer.namespace,
                                &det_name,
                                &owner_hex,
                                Some(&worker.agent_pubkey.to_hex()),
                                None,
                                Some(target_gen.as_str()),
                            )
                            .await
                            {
                                Ok((_, StopState::Ended | StopState::Absent)) => {
                                    cleared_stops.insert(worker.roster_name.clone());
                                }
                                Ok((_, StopState::Ending)) => {
                                    // Suspend patch accepted; hold stop_requested
                                    // while Pod drains to Ended/Absent.
                                }
                                Err(stop_err) => {
                                    tracing::warn!(
                                        swarm_id = %swarm.swarm_id,
                                        worker = %worker.roster_name,
                                        sandbox = %det_name,
                                        error = %stop_err,
                                        "swarm reconciler stop_named_generation retry failed"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        // 2. Reconcile stranded `Launching` attempts (e.g. after manager
        //    restart or failed completion CAS).
        if worker.state == WorkerState::Launching {
            if let Some(sb) = sandboxes.get(&det_name) {
                if !sandbox_matches_worker_identity(sb, &owner_hex, &swarm, worker) {
                    // A same-name replacement (e.g. carrying RECOVERED_FROM or
                    // a different generation/Pod UID) exists: NEVER adopt it or
                    // record its generation as this launch's!
                    if worker.claim_expires_at.unwrap_or(0) <= now {
                        launch_actions
                            .insert(worker.roster_name.clone(), LaunchingAction::Replaced);
                    }
                } else {
                    let pod = pods.get(&det_name);
                    let obs = Observation::from_objects(sb, pod, now_utc, None);
                    let lc = lifecycle::classify(&obs, &owner_hex);
                    match lc {
                        // Incomplete bind (Sandbox created, but bound Secret or
                        // Pod startup not yet complete): NEVER adopt as Running.
                        // Wait while lease is live; once expired, requeue so
                        // idempotent provider::run finishes binding.
                        LifecycleState::Binding { abandoned: false }
                        | LifecycleState::BindingIncomplete { expired: false } => {
                            if worker.claim_expires_at.unwrap_or(0) <= now {
                                if worker.attempts < MAX_LAUNCH_ATTEMPTS {
                                    launch_actions.insert(
                                        worker.roster_name.clone(),
                                        LaunchingAction::Requeue,
                                    );
                                } else {
                                    launch_actions.insert(
                                        worker.roster_name.clone(),
                                        LaunchingAction::Abandon,
                                    );
                                }
                            }
                        }
                        _ => {
                            let generation = annotation(sb, GENERATION).map(str::to_owned);
                            let pod_uid = annotation(sb, INITIAL_POD)
                                .map(str::to_owned)
                                .or_else(|| pod.and_then(|p| p.metadata.uid.clone()));
                            let expected_uid = worker.pod_uid.as_deref().or(pod_uid.as_deref());
                            let mut outcome =
                                classify_worker(Some(sb), pod, &owner_hex, expected_uid, now_utc);
                            if let Some(ref mut out) = outcome {
                                if out.summary_excerpt.is_none()
                                    && out.state == WorkerState::Completed
                                {
                                    if let Some((event_id, excerpt)) = fetch_latest_worker_reply(
                                        manager, developer, &swarm, worker,
                                    )
                                    .await
                                    {
                                        out.completion_event_id = Some(event_id);
                                        out.summary_excerpt = Some(excerpt);
                                    }
                                }
                            }
                            launch_actions.insert(
                                worker.roster_name.clone(),
                                LaunchingAction::Adopt {
                                    sandbox_name: det_name,
                                    generation,
                                    pod_uid,
                                    outcome,
                                },
                            );
                        }
                    }
                }
            } else if worker.claim_expires_at.unwrap_or(0) <= now {
                if worker.attempts < MAX_LAUNCH_ATTEMPTS {
                    launch_actions.insert(worker.roster_name.clone(), LaunchingAction::Requeue);
                } else {
                    launch_actions.insert(worker.roster_name.clone(), LaunchingAction::Abandon);
                }
            }
            continue;
        }

        // 3. Reconcile `Running` workers against live Sandbox/Pod state (and
        //    confirmed Sandbox deletion).
        if worker.state != WorkerState::Running {
            continue;
        }
        let sandbox = sandboxes.get(&det_name);
        let pod = pods.get(&det_name);
        if let Some(sb) = sandbox {
            if !sandbox_matches_worker_identity(sb, &owner_hex, &swarm, worker) {
                // Replacement Sandbox does not match this worker's identity:
                // NEVER save its generation; mark original worker Replaced.
                running_transitions.insert(
                    worker.roster_name.clone(),
                    WorkerOutcome {
                        state: WorkerState::Failed,
                        error_code: Some("replaced".into()),
                        completion_event_id: None,
                        summary_excerpt: None,
                    },
                );
                continue;
            }
            if worker.generation.is_none() {
                if let Some(gen) = annotation(sb, GENERATION) {
                    observed_generations.insert(worker.roster_name.clone(), gen.to_owned());
                }
            }
        }
        if let Some(mut outcome) =
            classify_worker(sandbox, pod, &owner_hex, worker.pod_uid.as_deref(), now_utc)
        {
            if outcome.summary_excerpt.is_none() && outcome.state == WorkerState::Completed {
                if let Some((event_id, excerpt)) =
                    fetch_latest_worker_reply(manager, developer, &swarm, worker).await
                {
                    outcome.completion_event_id = Some(event_id);
                    outcome.summary_excerpt = Some(excerpt);
                }
            }
            running_transitions.insert(worker.roster_name.clone(), outcome);
        }
    }

    if cleared_stops.is_empty()
        && launch_actions.is_empty()
        && running_transitions.is_empty()
        && observed_generations.is_empty()
    {
        return swarm;
    }

    let updated = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            let mut changed = false;
            for worker in &mut rec.workers {
                if cleared_stops.contains(&worker.roster_name) && worker.stop_requested {
                    let still_active_claim =
                        worker.claim_id.is_some() && worker.claim_expires_at.unwrap_or(0) > now;
                    if !still_active_claim {
                        worker.stop_requested = false;
                        worker.claim_id = None;
                        worker.claim_expires_at = None;
                        changed = true;
                    }
                    continue;
                }
                if worker.state == WorkerState::Launching && !worker.stop_requested {
                    if let Some(action) = launch_actions.get(&worker.roster_name) {
                        match action {
                            LaunchingAction::Adopt {
                                sandbox_name,
                                generation,
                                pod_uid,
                                outcome,
                            } => {
                                worker.claim_id = None;
                                worker.claim_expires_at = None;
                                worker.sandbox_name = Some(sandbox_name.clone());
                                if worker.generation.is_none() {
                                    worker.generation.clone_from(generation);
                                }
                                if worker.pod_uid.is_none() {
                                    worker.pod_uid.clone_from(pod_uid);
                                }
                                worker.started_at.get_or_insert(now);
                                if let Some(out) = outcome {
                                    worker.state = out.state;
                                    worker.last_error_code.clone_from(&out.error_code);
                                    worker
                                        .completion_event_id
                                        .clone_from(&out.completion_event_id);
                                    worker.summary_excerpt.clone_from(&out.summary_excerpt);
                                    worker.finished_at = Some(now);
                                } else {
                                    worker.state = WorkerState::Running;
                                    worker.last_error_code = None;
                                }
                                changed = true;
                            }
                            LaunchingAction::Requeue => {
                                if worker.claim_expires_at.unwrap_or(0) <= now {
                                    worker.state = WorkerState::Queued;
                                    worker.claim_id = None;
                                    worker.claim_expires_at = None;
                                    worker.last_error_code = Some("launch_abandoned".into());
                                    changed = true;
                                }
                            }
                            LaunchingAction::Abandon => {
                                if worker.claim_expires_at.unwrap_or(0) <= now {
                                    worker.state = WorkerState::Failed;
                                    worker.claim_id = None;
                                    worker.claim_expires_at = None;
                                    worker.last_error_code = Some("launch_abandoned".into());
                                    worker.finished_at = Some(now);
                                    changed = true;
                                }
                            }
                            LaunchingAction::Replaced => {
                                if worker.claim_expires_at.unwrap_or(0) <= now {
                                    worker.state = WorkerState::Failed;
                                    worker.claim_id = None;
                                    worker.claim_expires_at = None;
                                    worker.last_error_code = Some("replaced".into());
                                    worker.finished_at = Some(now);
                                    changed = true;
                                }
                            }
                        }
                    }
                    continue;
                }
                if worker.state == WorkerState::Running && !worker.stop_requested {
                    if worker.generation.is_none() {
                        if let Some(gen) = observed_generations.get(&worker.roster_name) {
                            worker.generation = Some(gen.clone());
                            changed = true;
                        }
                    }
                    if let Some(outcome) = running_transitions.get(&worker.roster_name) {
                        worker.state = outcome.state;
                        worker.last_error_code.clone_from(&outcome.error_code);
                        worker
                            .completion_event_id
                            .clone_from(&outcome.completion_event_id);
                        worker.summary_excerpt.clone_from(&outcome.summary_excerpt);
                        worker.finished_at = Some(now);
                        changed = true;
                    }
                }
            }
            if changed {
                rec.refresh_state(now);
            }
            Ok(changed)
        },
    )
    .await
    .map(|(rec, _)| rec)
    .unwrap_or(swarm);

    if updated.state.is_terminal() && !updated.has_pending_stops() {
        store::release_owner_slot(
            &manager.cluster(),
            &developer.namespace,
            updated.owner,
            &updated.swarm_id,
        )
        .await;
    }
    updated
}

/// Claim a `Queued` worker for launch via CAS with a unique `claim_id` and
/// lease deadline. Returns `Some((claim_id, attempts, deterministic_sandbox))`
/// ONLY to the single caller whose CAS actually committed.
pub(super) async fn claim_worker_for_launch(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) -> Option<(String, u8, String)> {
    let now = Timestamp::now().as_secs();
    let claim_id = uuid::Uuid::new_v4().to_string();
    let det_name =
        deterministic_sandbox_name(&swarm.channel_id, &worker.thread_root, worker.agent_pubkey);
    let claimed = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            if rec.cancel_requested {
                return Ok(false);
            }
            let Some(w) = rec
                .workers
                .iter_mut()
                .find(|w| w.roster_name == worker.roster_name)
            else {
                return Ok(false);
            };
            if w.state != WorkerState::Queued || w.stop_requested || w.retry_after > now {
                return Ok(false);
            }
            w.state = WorkerState::Launching;
            w.claim_id = Some(claim_id.clone());
            w.claim_expires_at = Some(now + LAUNCH_CLAIM_LEASE_SECS);
            w.sandbox_name = Some(det_name.clone());
            w.attempts = w.attempts.saturating_add(1);
            rec.updated_at = now;
            Ok(true)
        },
    )
    .await;
    let Ok((claimed_swarm, applied)) = claimed else {
        return None;
    };
    if !applied {
        return None;
    }
    let w = claimed_swarm
        .workers
        .iter()
        .find(|w| w.roster_name == worker.roster_name)?;
    if w.state != WorkerState::Launching || w.claim_id.as_deref() != Some(claim_id.as_str()) {
        return None;
    }
    Some((claim_id, w.attempts, det_name))
}

/// Records the Sandbox's exact `generation` into the SwarmRecord right after
/// Sandbox creation (before `bind()` completes), so even an in-flight cancel
/// knows the exact generation to fence.
struct SwarmBindObserver {
    client: kube::Client,
    namespace: String,
    swarm_id: String,
    roster_name: String,
    claim_id: String,
    observed_generation: Option<String>,
}

impl BindObserver for SwarmBindObserver {
    fn record<'a>(
        &'a mut self,
        sandbox: &'a DynamicObject,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<(), buzz_backend_kubernetes::wire::ProviderError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let Some(gen) = annotation(sandbox, GENERATION).map(str::to_owned) else {
                return Ok(());
            };
            self.observed_generation = Some(gen.clone());
            let _ = store::update_cas(&self.client, &self.namespace, &self.swarm_id, |rec| {
                if let Some(w) = rec
                    .workers
                    .iter_mut()
                    .find(|w| w.roster_name == self.roster_name)
                {
                    if w.claim_id.as_deref() == Some(self.claim_id.as_str())
                        && w.generation.is_none()
                    {
                        w.generation = Some(gen.clone());
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await;
            Ok(())
        })
    }
}

async fn launch_worker(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) {
    let Some((claim_id, attempts, det_name)) =
        claim_worker_for_launch(manager, developer, swarm, worker).await
    else {
        return;
    };

    // Recheck private-worker eligibility at dispatch time so a persona newly
    // designated private across a manager restart cannot launch from the queue.
    if manager.private_worker(worker.agent_pubkey).is_some() {
        let now = Timestamp::now().as_secs();
        let updated = store::update_cas(
            &manager.cluster(),
            &developer.namespace,
            &swarm.swarm_id,
            |rec| {
                let Some(w) = rec
                    .workers
                    .iter_mut()
                    .find(|w| w.roster_name == worker.roster_name)
                else {
                    return Ok(false);
                };
                if w.claim_id.as_deref() != Some(claim_id.as_str()) {
                    return Ok(false);
                }
                w.state = WorkerState::Failed;
                w.claim_id = None;
                w.claim_expires_at = None;
                w.last_error_code = Some("private_worker_denied".into());
                w.finished_at = Some(now);
                rec.refresh_state(now);
                Ok(true)
            },
        )
        .await;
        if let Ok((rec, _)) = updated {
            if rec.state.is_terminal() && !rec.has_pending_stops() {
                store::release_owner_slot(
                    &manager.cluster(),
                    &developer.namespace,
                    rec.owner,
                    &rec.swarm_id,
                )
                .await;
            }
        }
        return;
    }

    let mut observer = SwarmBindObserver {
        client: manager.cluster(),
        namespace: developer.namespace.clone(),
        swarm_id: swarm.swarm_id.clone(),
        roster_name: worker.roster_name.clone(),
        claim_id: claim_id.clone(),
        observed_generation: None,
    };

    let meta = SwarmMeta {
        swarm_id: swarm.swarm_id.clone(),
        worker: worker.roster_name.clone(),
        parent_thread_root: swarm.parent_thread_root.clone(),
        role: worker.role.map(|r| r.as_str().to_owned()),
        owned_paths: worker.owned_paths.clone(),
    };
    let start = Start::swarm(
        swarm.owner,
        worker.agent_pubkey,
        &swarm.relay_url,
        &swarm.channel_id,
        &worker.thread_root,
        worker.trigger.created_at.as_secs(),
        meta,
    );
    let (response, deployed) = match start {
        Ok(start) => {
            // The CLI's worker_trigger prefixes every task with the same
            // swarm title. Only this worker's brief determines its apps.
            let header = format!("[swarm: {}] [{}]\n\n", swarm.title, worker.roster_name);
            let brief = worker
                .trigger
                .content
                .strip_prefix(&header)
                .unwrap_or(&worker.trigger.content);
            let launch = start
                .with_brief(brief)
                .request(manager.cluster(), &developer.namespace, manager.routing())
                .await;
            manager
                .run_swarm_launch(
                    developer,
                    swarm.owner,
                    worker.agent_pubkey,
                    launch,
                    swarm,
                    Some(&mut observer),
                )
                .await
        }
        Err(refused) => (refused, None),
    };
    let observed_gen = observer.observed_generation;

    finalize_worker_launch(
        manager,
        developer,
        swarm,
        worker,
        &claim_id,
        attempts,
        &det_name,
        response,
        deployed,
        observed_gen,
    )
    .await;
}

/// Complete a claimed launch, persisting `generation` and `pod_uid` directly
/// from the provider operation (no post-launch GET required) and fencing
/// against concurrent cancellation with an exact generation check.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finalize_worker_launch(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
    claim_id: &str,
    attempts: u8,
    det_name: &str,
    response: Value,
    deployed: Option<DeployedSandbox>,
    observed_generation: Option<String>,
) {
    let finish_now = Timestamp::now().as_secs();
    let ok = response["ok"] == true;
    let sandbox_name = deployed
        .as_ref()
        .map(|d| d.name.clone())
        .or_else(|| {
            response["agent_id"]
                .as_str()
                .or_else(|| response["sandbox_name"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| det_name.to_owned());
    let pod_uid = deployed
        .as_ref()
        .map(|d| d.pod_uid.clone())
        .or_else(|| response["pod_uid"].as_str().map(str::to_owned));
    let generation = deployed
        .as_ref()
        .map(|d| d.generation.clone())
        .or(observed_generation)
        .or_else(|| response["generation"].as_str().map(str::to_owned));
    let status = ReplyStatus::from_value(&response);
    let (parsed_error, diagnostic) = launch_failure_details(status.as_ref());
    let refusal_code = parsed_error
        .and_then(ManagerError::code)
        .unwrap_or(&RefusalCode::LaunchFailed);
    let retryable =
        parsed_error.is_some_and(is_retryable_launch_failure) && attempts < MAX_LAUNCH_ATTEMPTS;
    let code = refusal_code.as_str().to_owned();
    if !ok {
        tracing::warn!(
            swarm_id = %swarm.swarm_id,
            worker = %worker.roster_name,
            code = refusal_code.metric_label(),
            retryable,
            attempts,
            error = diagnostic,
            "swarm worker launch failed"
        );
    }

    let mut must_stop = false;
    let mut persisted_gen: Option<String> = None;
    let cas_result = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            must_stop = false;
            persisted_gen = None;
            let Some(w) = rec
                .workers
                .iter_mut()
                .find(|w| w.roster_name == worker.roster_name)
            else {
                return Ok(false);
            };
            // Cancel fence: if the swarm or worker was cancelled while launch
            // was in flight, DO NOT mark Running and DO NOT silently discard a
            // newly created Sandbox — trigger a generation-fenced stop below.
            if rec.cancel_requested || w.stop_requested || w.state == WorkerState::Cancelled {
                must_stop = true;
                let mut changed = false;
                if w.sandbox_name.as_deref() != Some(sandbox_name.as_str()) {
                    w.sandbox_name = Some(sandbox_name.clone());
                    changed = true;
                }
                if w.generation.is_none() && generation.is_some() {
                    w.generation.clone_from(&generation);
                    changed = true;
                }
                persisted_gen = w.generation.clone();
                if !w.stop_requested {
                    w.stop_requested = true;
                    changed = true;
                }
                if w.state != WorkerState::Cancelled {
                    w.state = WorkerState::Cancelled;
                    w.finished_at = Some(finish_now);
                    w.last_error_code = Some("cancelled".into());
                    changed = true;
                }
                if changed {
                    rec.refresh_state(finish_now);
                }
                return Ok(changed);
            }
            if w.state != WorkerState::Launching || w.claim_id.as_deref() != Some(claim_id) {
                return Ok(false);
            }
            w.claim_id = None;
            w.claim_expires_at = None;
            if ok {
                w.state = WorkerState::Running;
                w.sandbox_name = Some(sandbox_name.clone());
                w.generation.clone_from(&generation);
                w.pod_uid.clone_from(&pod_uid);
                w.last_error_code = None;
                w.started_at = Some(finish_now);
            } else if retryable {
                w.state = WorkerState::Queued;
                w.last_error_code = Some(code.clone());
                let backoff = (15u64.saturating_mul(1u64 << attempts.min(3))).min(60);
                w.retry_after = finish_now + backoff;
            } else {
                w.state = WorkerState::Failed;
                w.last_error_code = Some(code.clone());
                w.summary_excerpt = crate::connectors::notice(&response);
                w.finished_at = Some(finish_now);
            }
            rec.refresh_state(finish_now);
            Ok(true)
        },
    )
    .await;

    if must_stop {
        // NEVER issue an unfenced stop: require a concrete generation from
        // `deployed` / `SwarmBindObserver` / persisted record. When generation
        // is absent (e.g. launch failed before Sandbox creation), confirm
        // absence via GET; if a Sandbox exists without known generation, keep
        // `stop_requested = true` so the reconciler applies its attribution
        // check instead of issuing an unfenced stop.
        let target_gen = generation.or(persisted_gen);
        let stop_confirmed = match target_gen.as_deref() {
            Some(gen) => matches!(
                stop_named_generation(
                    manager.cluster(),
                    &developer.namespace,
                    &sandbox_name,
                    &swarm.owner.to_hex(),
                    Some(&worker.agent_pubkey.to_hex()),
                    None,
                    Some(gen),
                )
                .await,
                Ok((_, StopState::Ended | StopState::Absent))
            ),
            None => {
                let api: Api<DynamicObject> = Api::namespaced_with(
                    manager.cluster(),
                    &developer.namespace,
                    &sandbox_resource(),
                );
                matches!(api.get_opt(&sandbox_name).await, Ok(None))
            }
        };
        let fence_now = Timestamp::now().as_secs();
        let after = store::update_cas(
            &manager.cluster(),
            &developer.namespace,
            &swarm.swarm_id,
            |rec| {
                let Some(w) = rec
                    .workers
                    .iter_mut()
                    .find(|w| w.roster_name == worker.roster_name)
                else {
                    return Ok(false);
                };
                if w.claim_id.as_deref() == Some(claim_id) {
                    w.claim_id = None;
                    w.claim_expires_at = None;
                }
                if stop_confirmed {
                    w.stop_requested = false;
                }
                rec.refresh_state(fence_now);
                Ok(true)
            },
        )
        .await;
        if let Ok((rec, _)) = after {
            if rec.state.is_terminal() && !rec.has_pending_stops() {
                store::release_owner_slot(
                    &manager.cluster(),
                    &developer.namespace,
                    rec.owner,
                    &rec.swarm_id,
                )
                .await;
            }
        }
        return;
    }

    if let Ok((rec, _)) = &cas_result {
        if rec.state.is_terminal() && !rec.has_pending_stops() {
            store::release_owner_slot(
                &manager.cluster(),
                &developer.namespace,
                rec.owner,
                &rec.swarm_id,
            )
            .await;
        }
    }
}

/// Keep legacy provider diagnostics without using their text to authorize a retry.
pub(super) fn launch_failure_details(
    status: Option<&ReplyStatus>,
) -> (Option<&ManagerError>, &str) {
    match status {
        Some(ReplyStatus::Refused(error)) => {
            (Some(error), error.error_message().unwrap_or_default())
        }
        Some(ReplyStatus::UncodedError { error }) => (None, error),
        Some(ReplyStatus::Ok) | None => (None, ""),
    }
}

pub(crate) fn is_retryable_launch_failure(error: &ManagerError) -> bool {
    let ManagerError::Refused(refusal) = error else {
        // An indeterminate write may already have launched the worker.
        return false;
    };
    refusal.retryable.unwrap_or(matches!(
        refusal.code,
        RefusalCode::WorkAccountBusy
            | RefusalCode::WorkAccountStoreFailed
            | RefusalCode::LaunchStoreFailed
            | RefusalCode::ManagerBusy
            | RefusalCode::SandboxNotReady
            | RefusalCode::PodNotCreated
            | RefusalCode::LaunchTimeout
            | RefusalCode::QuotaExceeded
    ))
}

async fn load_persona_identity(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    agent: PublicKey,
) -> Option<Identity> {
    let api: Api<Secret> = Api::namespaced(manager.cluster(), &developer.namespace);
    let name = Registration::name(swarm.owner, agent, &swarm.relay_url);
    let secret = api.get_opt(&name).await.ok()??;
    Identity::read(secret, &developer.namespace, swarm.owner, &swarm.relay_url).ok()
}

async fn fetch_latest_worker_reply(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) -> Option<(String, String)> {
    let identity = load_persona_identity(manager, developer, swarm, worker.agent_pubkey).await?;
    let filter = serde_json::json!({
        "kinds": [9, 40002],
        "authors": [worker.agent_pubkey.to_hex()],
        "#h": [swarm.channel_id],
        "#e": [worker.thread_root],
        "limit": 32
    });
    let events = crate::shared_tasks::query(&identity, filter).await.ok()?;
    let latest = events
        .into_iter()
        .filter(|event| {
            buzz_session_control::swarm::is_worker_reply(
                event,
                worker.agent_pubkey,
                &swarm.channel_id,
                &worker.thread_root,
            )
        })
        .max_by_key(|ev| (ev.created_at.as_secs(), ev.id))?;
    let excerpt: String = latest
        .content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    Some((latest.id.to_hex(), excerpt))
}

async fn publish_as_identity(identity: &Identity, event: Event) -> Result<(), ()> {
    tokio::time::timeout(RELAY_IO_TIMEOUT, async {
        let mut conn = NostrWsConnection::connect_authenticated(
            &identity.relay,
            &identity.keys,
            Some(&identity.auth),
        )
        .await
        .map_err(|_| ())?;
        let ok = conn.send_event(event).await.map_err(|_| ())?;
        if ok.accepted {
            Ok(())
        } else {
            Err(())
        }
    })
    .await
    .map_err(|_| ())?
}

fn build_parent_reply(
    identity: &Identity,
    swarm: &SwarmRecord,
    parent_root: &str,
    text: String,
) -> Result<Event, ()> {
    let mut tags = [
        vec!["h", swarm.channel_id.as_str()],
        vec!["e", parent_root, "", "root"],
        vec!["e", parent_root, "", "reply"],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ())?;
    // A mention would ask the parent persona to start a new shared task.
    // Coders read worker replies via status. Keep the signed thread updates.
    if swarm.coder.is_none() {
        tags.push(Tag::public_key(swarm.requester));
    }
    EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .sign_with_keys(&identity.keys)
        .map_err(|_| ())
}

pub(crate) fn format_fan_in_summary(swarm: &SwarmRecord) -> String {
    let status_label = match swarm.state {
        SwarmState::Completed => "completed",
        SwarmState::PartialFailed => "finished with failures",
        SwarmState::Cancelled => "cancelled",
        SwarmState::Active => "active",
    };
    let mut lines = vec![format!(
        "Swarm **{}** (`{}`) {status_label}:",
        swarm.title, swarm.swarm_id
    )];
    for w in &swarm.workers {
        let state = match w.state {
            WorkerState::Completed => "completed",
            WorkerState::Failed => "failed",
            WorkerState::Cancelled => "cancelled",
            WorkerState::Running => "running",
            WorkerState::Launching => "launching",
            WorkerState::Queued => "queued",
        };
        let detail = w
            .summary_excerpt
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(w.last_error_code.as_deref())
            .unwrap_or("see worker thread");
        lines.push(format!(
            "- `[{}]` **{}** — {} (buzz://message?channel={}&id={})",
            w.roster_name, state, detail, swarm.channel_id, w.thread_root
        ));
    }
    lines.join("\n")
}

/// Persist a signed per-worker `Each` notice event BEFORE sending so retries or
/// restarts after a lost relay ACK replay the exact same event ID.
pub(super) async fn ensure_pending_each_event(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
    identity: &Identity,
    parent_root: &str,
) -> Option<(SwarmRecord, Event)> {
    if let Some(existing) = worker.pending_each_event.clone() {
        return Some((swarm.clone(), existing));
    }
    let detail = worker
        .summary_excerpt
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(worker.last_error_code.as_deref())
        .unwrap_or("done");
    let text = format!(
        "[{}] {:?} in swarm `{}` — {} (buzz://message?channel={}&id={})",
        worker.roster_name, worker.state, swarm.title, detail, swarm.channel_id, worker.thread_root
    );
    let signed = build_parent_reply(identity, swarm, parent_root, text).ok()?;
    let (updated, _) = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            let Some(entry) = rec
                .workers
                .iter_mut()
                .find(|entry| entry.roster_name == worker.roster_name)
            else {
                return Ok(false);
            };
            if entry.each_notified || entry.pending_each_event.is_some() {
                return Ok(false);
            }
            entry.pending_each_event = Some(signed.clone());
            Ok(true)
        },
    )
    .await
    .ok()?;
    let persisted = updated
        .workers
        .iter()
        .find(|entry| entry.roster_name == worker.roster_name)
        .and_then(|entry| {
            if entry.each_notified {
                None
            } else {
                entry.pending_each_event.clone()
            }
        })?;
    Some((updated, persisted))
}

/// Persist the signed final fan-in summary event BEFORE sending so retries or
/// restarts after a lost relay ACK replay the exact same event ID.
pub(super) async fn ensure_pending_summary_event(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    identity: &Identity,
    parent_root: &str,
) -> Option<(SwarmRecord, Event)> {
    if let Some(existing) = swarm.pending_summary_event.clone() {
        return Some((swarm.clone(), existing));
    }
    let summary_text = format_fan_in_summary(swarm);
    let signed = build_parent_reply(identity, swarm, parent_root, summary_text).ok()?;
    let (updated, _) = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            if rec.parent_summary_event_id.is_some() || rec.pending_summary_event.is_some() {
                return Ok(false);
            }
            rec.pending_summary_event = Some(signed.clone());
            Ok(true)
        },
    )
    .await
    .ok()?;
    if updated.parent_summary_event_id.is_some() {
        return None;
    }
    let persisted = updated.pending_summary_event.clone()?;
    Some((updated, persisted))
}

async fn flush_parent_notifications(
    manager: &Manager,
    developer: &Developer,
    mut swarm: SwarmRecord,
) -> SwarmRecord {
    let Some(parent_root) = swarm.parent_thread_root.clone() else {
        return swarm;
    };
    if swarm.notify_mode == NotifyMode::None {
        return swarm;
    }

    // Per-worker progress notes when NotifyMode::Each (persist-before-send).
    if swarm.notify_mode == NotifyMode::Each {
        let pending_each: Vec<WorkerRecord> = swarm
            .workers
            .iter()
            .filter(|w| w.state.is_terminal() && !w.stop_requested && !w.each_notified)
            .cloned()
            .collect();
        for w in pending_each {
            let Some(identity) =
                load_persona_identity(manager, developer, &swarm, w.agent_pubkey).await
            else {
                continue;
            };
            let Some((after_persist, event)) =
                ensure_pending_each_event(manager, developer, &swarm, &w, &identity, &parent_root)
                    .await
            else {
                continue;
            };
            swarm = after_persist;
            if publish_as_identity(&identity, event).await.is_ok() {
                if let Ok((updated, _)) = store::update_cas(
                    &manager.cluster(),
                    &developer.namespace,
                    &swarm.swarm_id,
                    |rec| {
                        if let Some(entry) = rec
                            .workers
                            .iter_mut()
                            .find(|entry| entry.roster_name == w.roster_name)
                        {
                            entry.each_notified = true;
                            entry.pending_each_event = None;
                            return Ok(true);
                        }
                        Ok(false)
                    },
                )
                .await
                {
                    swarm = updated;
                }
            }
        }
    }

    // Final aggregated fan-in summary once every worker is terminal and all
    // stops are confirmed (persist-before-send).
    if !swarm.state.is_terminal()
        || swarm.has_pending_stops()
        || swarm.parent_summary_event_id.is_some()
        || swarm.parent_summary_attempts >= MAX_PARENT_SUMMARY_ATTEMPTS
    {
        return swarm;
    }
    let Some(first_agent) = swarm.workers.first().map(|w| w.agent_pubkey) else {
        return swarm;
    };
    let Some(identity) = load_persona_identity(manager, developer, &swarm, first_agent).await
    else {
        return swarm;
    };
    let Some((after_persist, event)) =
        ensure_pending_summary_event(manager, developer, &swarm, &identity, &parent_root).await
    else {
        return swarm;
    };
    swarm = after_persist;
    let event_id = event.id.to_hex();
    let published = publish_as_identity(&identity, event).await.is_ok();
    store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            rec.parent_summary_attempts = rec.parent_summary_attempts.saturating_add(1);
            if published {
                rec.parent_summary_event_id = Some(event_id.clone());
                rec.pending_summary_event = None;
            }
            Ok(true)
        },
    )
    .await
    .map(|(rec, _)| rec)
    .unwrap_or(swarm)
}
