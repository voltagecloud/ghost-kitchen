//! Concurrent swarm fan-out scheduler, completion reconciler, and parent-thread
//! fan-in notifier.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::lifecycle::{
    self, annotation, sandbox_resource, EndedReason, Observation, State as LifecycleState,
    AGENT_CONTAINER, ENDED_REASON, INITIAL_POD, LABEL_SWARM_ID,
};
use buzz_backend_kubernetes::provider::SwarmMeta;
use buzz_session_control::swarm::NotifyMode;
use buzz_ws_client::NostrWsConnection;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{api::ListParams, core::DynamicObject, Api, ResourceExt};
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag, Timestamp};
use serde::Deserialize;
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

#[derive(Debug, Deserialize)]
struct TerminationLogPayload {
    #[serde(default)]
    swarm_summary: Option<TerminationSwarmSummary>,
}

#[derive(Debug, Deserialize)]
struct TerminationSwarmSummary {
    #[serde(default)]
    last_reply_event_id: Option<String>,
    #[serde(default)]
    excerpt: String,
}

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
    let developers: Vec<Developer> = manager.developers().collect();
    for developer in developers {
        if prune {
            store::prune_expired(&manager.cluster(), &developer.namespace).await;
        }
        reconcile_namespace(manager, &developer, permits).await;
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
    let relevant: Vec<SwarmRecord> = swarms
        .into_iter()
        .map(|s| s.record)
        .filter(|r| {
            !r.state.is_terminal()
                || (r.parent_thread_root.is_some()
                    && r.notify_mode != NotifyMode::None
                    && r.parent_summary_event_id.is_none()
                    && r.parent_summary_attempts < MAX_PARENT_SUMMARY_ATTEMPTS)
        })
        .collect();
    if relevant.is_empty() {
        return;
    }

    let (sandboxes_by_name, pods_by_name) =
        snapshot_swarm_resources(&manager.cluster(), &developer.namespace).await;

    // 1. Reconcile Running workers against live Sandbox/Pod lifecycle states.
    let mut active_swarms = Vec::new();
    for swarm in relevant {
        let updated = reconcile_swarm_workers(
            manager,
            developer,
            &swarm,
            &sandboxes_by_name,
            &pods_by_name,
        )
        .await;
        let updated = flush_parent_notifications(manager, developer, updated).await;
        if !updated.state.is_terminal() {
            active_swarms.push(updated);
        }
    }

    if active_swarms.is_empty() {
        return;
    }

    // 2. Fair round-robin selection of Queued workers across all active swarms
    //    for this developer (so multiple swarms from one PA thread share slots).
    let now = Timestamp::now().as_secs();
    let mut launch_plan: Vec<(SwarmRecord, WorkerRecord)> = Vec::new();
    let mut planned_per_swarm: HashMap<String, usize> = HashMap::new();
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
                + planned_per_swarm.get(&swarm.swarm_id).copied().unwrap_or(0);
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
                if candidate.state == WorkerState::Queued && candidate.retry_after <= now {
                    launch_plan.push((swarm.clone(), candidate.clone()));
                    *planned_per_swarm.entry(swarm.swarm_id.clone()).or_default() += 1;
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

async fn snapshot_swarm_resources(
    client: &kube::Client,
    namespace: &str,
) -> (HashMap<String, DynamicObject>, HashMap<String, Pod>) {
    let sandboxes_api: Api<DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &sandbox_resource());
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().labels(LABEL_SWARM_ID);
    let sandboxes = sandboxes_api
        .list(&params)
        .await
        .map(|l| {
            l.items
                .into_iter()
                .map(|obj| (obj.name_any(), obj))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    let pods = pods_api
        .list(&params)
        .await
        .map(|l| {
            l.items
                .into_iter()
                .map(|pod| (pod.name_any(), pod))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    (sandboxes, pods)
}

#[derive(Debug)]
pub(super) struct WorkerOutcome {
    pub state: WorkerState,
    pub error_code: Option<String>,
    pub completion_event_id: Option<String>,
    pub summary_excerpt: Option<String>,
}

fn pod_termination_info(pod: &Pod) -> Option<(i32, Option<TerminationSwarmSummary>)> {
    let terminated = pod
        .status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == AGENT_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()?;
    let summary = terminated
        .message
        .as_deref()
        .and_then(|msg| serde_json::from_str::<TerminationLogPayload>(msg).ok())
        .and_then(|payload| payload.swarm_summary);
    Some((terminated.exit_code, summary))
}

pub(super) fn classify_worker(
    sandbox: Option<&DynamicObject>,
    pod: Option<&Pod>,
    expected_owner: &str,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Option<WorkerOutcome> {
    let sandbox = sandbox?;
    let pod_info = pod.and_then(pod_termination_info);
    let obs = Observation::from_objects(sandbox, pod, now_utc, None);
    let state = lifecycle::classify(&obs, expected_owner);
    match state {
        LifecycleState::Completed { message, .. } => {
            let (exit_code, mut summary) = pod_info.unwrap_or((0, None));
            if summary.is_none() {
                summary = message
                    .as_deref()
                    .and_then(|msg| serde_json::from_str::<TerminationLogPayload>(msg).ok())
                    .and_then(|payload| payload.swarm_summary);
            }
            let (completion_event_id, summary_excerpt) = match summary {
                Some(s) => (
                    s.last_reply_event_id,
                    (!s.excerpt.is_empty()).then_some(s.excerpt),
                ),
                None => (None, None),
            };
            if exit_code == 0 {
                Some(WorkerOutcome {
                    state: WorkerState::Completed,
                    error_code: None,
                    completion_event_id,
                    summary_excerpt,
                })
            } else {
                Some(WorkerOutcome {
                    state: WorkerState::Failed,
                    error_code: Some(format!("exit_{exit_code}")),
                    completion_event_id,
                    summary_excerpt,
                })
            }
        }
        LifecycleState::Ended { .. } => {
            let reason = annotation(sandbox, ENDED_REASON).unwrap_or("completed");
            let (exit_code, summary) = pod_info.unwrap_or((0, None));
            let (completion_event_id, summary_excerpt) = match summary {
                Some(s) => (
                    s.last_reply_event_id,
                    (!s.excerpt.is_empty()).then_some(s.excerpt),
                ),
                None => (None, None),
            };
            if reason == EndedReason::Completed.as_str() && exit_code == 0 {
                Some(WorkerOutcome {
                    state: WorkerState::Completed,
                    error_code: None,
                    completion_event_id,
                    summary_excerpt,
                })
            } else {
                Some(WorkerOutcome {
                    state: WorkerState::Failed,
                    error_code: Some(reason.to_owned()),
                    completion_event_id,
                    summary_excerpt,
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

async fn reconcile_swarm_workers(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    sandboxes: &HashMap<String, DynamicObject>,
    pods: &HashMap<String, Pod>,
) -> SwarmRecord {
    let now_utc = chrono::Utc::now();
    let now = Timestamp::now().as_secs();
    let mut transitions: BTreeMap<String, WorkerOutcome> = BTreeMap::new();

    for worker in &swarm.workers {
        if worker.state != WorkerState::Running {
            continue;
        }
        let Some(name) = worker.sandbox_name.as_deref() else {
            continue;
        };
        let sandbox = sandboxes.get(name);
        let pod = pods.get(name);
        let owner_hex = swarm.owner.to_hex();
        if let Some(mut outcome) = classify_worker(sandbox, pod, &owner_hex, now_utc) {
            // If termination log had no summary excerpt, best-effort read the
            // agent's latest reply in its worker thread via the relay.
            if outcome.summary_excerpt.is_none() {
                if let Some((event_id, excerpt)) =
                    fetch_latest_worker_reply(manager, developer, swarm, worker).await
                {
                    outcome.completion_event_id = Some(event_id);
                    outcome.summary_excerpt = Some(excerpt);
                }
            }
            transitions.insert(worker.roster_name.clone(), outcome);
        }
    }

    if transitions.is_empty() {
        return swarm.clone();
    }

    store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &swarm.swarm_id,
        |rec| {
            let mut changed = false;
            for worker in &mut rec.workers {
                if worker.state != WorkerState::Running {
                    continue;
                }
                if let Some(outcome) = transitions.get(&worker.roster_name) {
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
            if changed {
                rec.refresh_state(now);
            }
            Ok(changed)
        },
    )
    .await
    .unwrap_or_else(|_| swarm.clone())
}

async fn launch_worker(
    manager: &Manager,
    developer: &Developer,
    swarm: &SwarmRecord,
    worker: &WorkerRecord,
) {
    let now = Timestamp::now().as_secs();
    // Claim Launching via CAS so concurrent ticks never launch the same worker twice.
    let claimed = store::update_cas(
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
            if w.state != WorkerState::Queued || w.retry_after > now {
                return Ok(false);
            }
            w.state = WorkerState::Launching;
            w.attempts = w.attempts.saturating_add(1);
            rec.updated_at = now;
            Ok(true)
        },
    )
    .await;
    let Ok(claimed_swarm) = claimed else {
        return;
    };
    let attempts = claimed_swarm
        .workers
        .iter()
        .find(|w| w.roster_name == worker.roster_name)
        .map_or(worker.attempts + 1, |w| w.attempts);
    if !claimed_swarm
        .workers
        .iter()
        .any(|w| w.roster_name == worker.roster_name && w.state == WorkerState::Launching)
    {
        return;
    }

    let meta = SwarmMeta {
        swarm_id: swarm.swarm_id.clone(),
        worker: worker.roster_name.clone(),
        parent_thread_root: swarm.parent_thread_root.clone(),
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
    let response = match start {
        Ok(start) => {
            let launch = start
                .request(manager.cluster(), &developer.namespace, manager.routing())
                .await;
            manager
                .run_swarm_launch(
                    developer,
                    swarm.owner,
                    worker.agent_pubkey,
                    launch,
                    swarm.worker_inactivity_seconds,
                )
                .await
        }
        Err(refused) => refused,
    };

    let finish_now = Timestamp::now().as_secs();
    let ok = response["ok"] == true;
    let sandbox_name = response["agent_id"]
        .as_str()
        .or_else(|| response["sandbox_name"].as_str())
        .map(str::to_owned);
    let pod_uid = response["pod_uid"].as_str().map(str::to_owned);
    let code = response["code"]
        .as_str()
        .unwrap_or("launch_failed")
        .to_owned();
    let retryable = is_retryable_launch_failure(&response, &code) && attempts < MAX_LAUNCH_ATTEMPTS;
    if !ok {
        tracing::warn!(
            swarm_id = %swarm.swarm_id,
            worker = %worker.roster_name,
            code = %code,
            retryable,
            attempts,
            error = response["error"].as_str().unwrap_or(""),
            "swarm worker launch failed"
        );
    }

    let _ = store::update_cas(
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
            if w.state != WorkerState::Launching {
                // Cancelled while in flight; leave terminal state intact.
                return Ok(false);
            }
            if ok {
                w.state = WorkerState::Running;
                w.sandbox_name = sandbox_name.clone().or_else(|| {
                    Some(
                        buzz_backend_kubernetes::provider::SandboxOptions::Thread {
                            channel_id: rec.channel_id.clone(),
                            thread_root: w.thread_root.clone(),
                            recovery: None,
                            swarm: None,
                        }
                        .sandbox_name(&w.agent_pubkey.to_hex()),
                    )
                });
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
                w.finished_at = Some(finish_now);
            }
            rec.refresh_state(finish_now);
            Ok(true)
        },
    )
    .await;

    // Also inspect initial pod UID on the Sandbox if provider did not return it.
    if ok && pod_uid.is_none() {
        if let Some(name) = sandbox_name {
            let api: Api<DynamicObject> =
                Api::namespaced_with(manager.cluster(), &developer.namespace, &sandbox_resource());
            if let Ok(Some(sb)) = api.get_opt(&name).await {
                if let Some(uid) = annotation(&sb, INITIAL_POD).map(str::to_owned) {
                    let _ = store::update_cas(
                        &manager.cluster(),
                        &developer.namespace,
                        &swarm.swarm_id,
                        |rec| {
                            if let Some(w) = rec
                                .workers
                                .iter_mut()
                                .find(|w| w.roster_name == worker.roster_name)
                            {
                                w.pod_uid = Some(uid.clone());
                                return Ok(true);
                            }
                            Ok(false)
                        },
                    )
                    .await;
                }
            }
        }
    }
}

pub(crate) fn is_retryable_launch_failure(response: &Value, code: &str) -> bool {
    if response["retryable"] == false {
        return false;
    }
    matches!(
        code,
        "work_account_busy"
            | "work_account_store_failed"
            | "launch_store_failed"
            | "manager_busy"
            | "sandbox_not_ready"
            | "pod_not_created"
            | "launch_timeout"
            | "quota_exceeded"
    ) || response["retryable"] == true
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
        "limit": 4
    });
    let events = crate::shared_tasks::query(&identity, filter).await.ok()?;
    let latest = events
        .into_iter()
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
    channel_id: &str,
    parent_root: &str,
    mention_pubkey: PublicKey,
    text: String,
) -> Result<Event, ()> {
    let tags = [
        vec!["h", channel_id],
        vec!["e", parent_root, "", "root"],
        vec!["e", parent_root, "", "reply"],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ())?;
    EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .tag(Tag::public_key(mention_pubkey))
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

    // Per-worker progress notes when NotifyMode::Each.
    if swarm.notify_mode == NotifyMode::Each {
        let pending_each: Vec<WorkerRecord> = swarm
            .workers
            .iter()
            .filter(|w| w.state.is_terminal() && !w.each_notified)
            .cloned()
            .collect();
        for w in pending_each {
            let Some(identity) =
                load_persona_identity(manager, developer, &swarm, w.agent_pubkey).await
            else {
                continue;
            };
            let detail = w
                .summary_excerpt
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(w.last_error_code.as_deref())
                .unwrap_or("done");
            let text = format!(
                "[{}] {:?} in swarm `{}` — {} (buzz://message?channel={}&id={})",
                w.roster_name, w.state, swarm.title, detail, swarm.channel_id, w.thread_root
            );
            if let Ok(event) = build_parent_reply(
                &identity,
                &swarm.channel_id,
                &parent_root,
                swarm.requester,
                text,
            ) {
                if publish_as_identity(&identity, event).await.is_ok() {
                    if let Ok(updated) = store::update_cas(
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
    }

    // Final aggregated fan-in summary once every worker is terminal.
    if !swarm.state.is_terminal()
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
    let summary_text = format_fan_in_summary(&swarm);
    let Ok(event) = build_parent_reply(
        &identity,
        &swarm.channel_id,
        &parent_root,
        swarm.requester,
        summary_text,
    ) else {
        return swarm;
    };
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
            }
            Ok(true)
        },
    )
    .await
    .unwrap_or(swarm)
}
