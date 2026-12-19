//! Request admission and control handlers for [`buzz_session_control::Op::Swarm`].

use std::collections::BTreeSet;

use buzz_backend_kubernetes::provider::{stop_named, SandboxOptions};
use buzz_session_control::swarm::{
    AddWorkersRequest, CreateRequest, Request as SwarmRequest, WorkerSpec,
};
use k8s_openapi::api::core::v1::Secret;
use kube::Api;
use nostr::{PublicKey, Timestamp};
use serde_json::{json, Value};

use super::store::{self, StoreError, SwarmRecord, SwarmState, WorkerRecord, WorkerState};
use crate::manager::{Developer, Manager};
use crate::mentions::Identity;
use crate::mobile_launch::{relay_endpoint, Registration};

fn err(code: &str, message: &str) -> Value {
    json!({"ok": false, "code": code, "error": message})
}

fn store_err(error: StoreError) -> Value {
    match error {
        StoreError::NotFound => err("swarm_not_found", "swarm was not found"),
        StoreError::Conflict => err("swarm_conflict", "swarm changed concurrently; retry"),
        StoreError::TooLarge => err("swarm_too_large", "swarm state exceeds storage limit"),
        StoreError::AlreadyExists => err("swarm_exists", "swarm_id already exists"),
        StoreError::Corrupt | StoreError::Api => err(
            "swarm_store_failed",
            "swarm store could not be read or updated; retry",
        ),
    }
}

/// Handle one authorized `Op::Swarm` request from `owner` or `owner`'s verified
/// live delegated gateway (`requester`).
pub(crate) async fn handle(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    request: SwarmRequest,
) -> Value {
    if let Err(validation) = request.validate_shape() {
        return err("swarm_invalid", &validation.to_string());
    }
    match request {
        SwarmRequest::Create(create) => {
            handle_create(manager, owner, requester, developer, create).await
        }
        SwarmRequest::AddWorkers(add) => {
            handle_add_workers(manager, owner, requester, developer, add).await
        }
        SwarmRequest::Status { swarm_id } => {
            handle_status(manager, owner, developer, &swarm_id).await
        }
        SwarmRequest::List {
            channel_id,
            parent_thread_root,
            active_only,
        } => {
            handle_list(
                manager,
                owner,
                developer,
                channel_id.as_deref(),
                parent_thread_root.as_deref(),
                active_only,
            )
            .await
        }
        SwarmRequest::Cancel { swarm_id, worker } => {
            handle_cancel(manager, owner, developer, &swarm_id, worker.as_deref()).await
        }
    }
}

async fn verify_workers(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    namespace: &str,
    relay: &str,
    workers: &[WorkerSpec],
) -> Result<(), Value> {
    let api: Api<Secret> = Api::namespaced(manager.cluster(), namespace);
    let mut checked_agents = BTreeSet::new();
    for worker in workers {
        if worker.trigger.pubkey != owner && worker.trigger.pubkey != requester {
            return Err(err(
                "swarm_signer_mismatch",
                "worker trigger must be signed by the owner or the calling delegated gateway",
            ));
        }
        if manager.private_worker(worker.agent_pubkey).is_some() {
            return Err(err(
                "private_worker_denied",
                "pilot private workers cannot participate in swarms",
            ));
        }
        if !checked_agents.insert(worker.agent_pubkey) {
            continue;
        }
        let reg_name = Registration::name(owner, worker.agent_pubkey, relay);
        let secret = api
            .get_opt(&reg_name)
            .await
            .map_err(|_| err("swarm_store_failed", "could not read persona registration"))?
            .ok_or_else(|| {
                err(
                    "launch_not_registered",
                    "register each persona once before using it in a swarm",
                )
            })?;
        Identity::read(secret, namespace, owner, relay).map_err(|_| {
            err(
                "launch_not_registered",
                "persona registration is invalid or bound to a different relay",
            )
        })?;
    }
    Ok(())
}

fn build_worker_records(workers: Vec<WorkerSpec>) -> Vec<WorkerRecord> {
    workers
        .into_iter()
        .map(|spec| WorkerRecord {
            roster_name: spec.roster_name,
            agent_pubkey: spec.agent_pubkey,
            thread_root: spec.trigger.id.to_hex(),
            trigger: spec.trigger,
            state: WorkerState::Queued,
            attempts: 0,
            retry_after: 0,
            sandbox_name: None,
            pod_uid: None,
            last_error_code: None,
            completion_event_id: None,
            summary_excerpt: None,
            started_at: None,
            finished_at: None,
            each_notified: false,
        })
        .collect()
}

fn matches_existing_create(existing: &SwarmRecord, create: &CreateRequest, relay: &str) -> bool {
    existing.relay_url == relay
        && existing.channel_id == create.channel_id
        && existing.parent_thread_root == create.parent_thread_root
        && existing.title == create.title
        && existing.workers.len() >= create.workers.len()
        && create.workers.iter().all(|w| {
            existing.workers.iter().any(|e| {
                e.roster_name == w.roster_name
                    && e.agent_pubkey == w.agent_pubkey
                    && e.thread_root == w.trigger.id.to_hex()
            })
        })
}

async fn handle_create(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    create: CreateRequest,
) -> Value {
    let limits = manager.swarm_limits();
    if create.workers.len() > limits.max_workers_per_swarm {
        return err(
            "swarm_worker_limit",
            "worker count exceeds manager max_workers_per_swarm",
        );
    }
    let relay = match relay_endpoint(&create.relay_url) {
        Ok(relay) => relay,
        Err(refused) => return refused,
    };

    // Idempotent replay check before charging active-swarm limits.
    match store::get(&manager.cluster(), &developer.namespace, &create.swarm_id).await {
        Ok(Some(existing)) if existing.record.owner == owner => {
            if matches_existing_create(&existing.record, &create, &relay) {
                manager.swarm_coordinator().wake();
                return json!({"ok": true, "swarm": existing.record.to_detail_json()});
            }
            return err(
                "swarm_exists",
                "swarm_id already exists with a different specification",
            );
        }
        Ok(Some(_)) => return err("unauthorized_owner", "swarm belongs to a different owner"),
        Ok(None) => {}
        Err(error) => return store_err(error),
    }

    let active =
        match store::list(&manager.cluster(), &developer.namespace, Some(owner), true).await {
            Ok(list) => list,
            Err(error) => return store_err(error),
        };
    if active.len() >= limits.max_active_swarms_per_owner {
        return err(
            "swarm_capacity_exceeded",
            "too many active swarms for this owner; wait for one to finish or cancel it",
        );
    }

    if let Err(refused) = verify_workers(
        manager,
        owner,
        requester,
        &developer.namespace,
        &relay,
        &create.workers,
    )
    .await
    {
        return refused;
    }

    let now = Timestamp::now().as_secs();
    let max_concurrency = u8::try_from(limits.effective_concurrency(create.max_concurrency))
        .unwrap_or(limits.max_concurrency);
    let record = SwarmRecord {
        version: 1,
        swarm_id: create.swarm_id.clone(),
        owner,
        requester,
        relay_url: relay,
        channel_id: create.channel_id,
        parent_thread_root: create.parent_thread_root,
        title: create.title,
        max_concurrency,
        notify_mode: create.notify_mode,
        worker_inactivity_seconds: Some(
            limits.effective_inactivity(create.worker_inactivity_seconds),
        ),
        created_at: now,
        updated_at: now,
        state: SwarmState::Active,
        workers: build_worker_records(create.workers),
        parent_summary_event_id: None,
        parent_summary_attempts: 0,
    };

    match store::create(&manager.cluster(), &developer.namespace, &record).await {
        Ok(stored) => {
            manager.swarm_coordinator().wake();
            json!({"ok": true, "swarm": stored.record.to_detail_json()})
        }
        Err(StoreError::AlreadyExists) => {
            match store::get(&manager.cluster(), &developer.namespace, &record.swarm_id).await {
                Ok(Some(existing)) if existing.record.owner == owner => {
                    json!({"ok": true, "swarm": existing.record.to_detail_json()})
                }
                Ok(_) => err("swarm_exists", "swarm_id already exists"),
                Err(error) => store_err(error),
            }
        }
        Err(error) => store_err(error),
    }
}

async fn handle_add_workers(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    add: AddWorkersRequest,
) -> Value {
    let existing = match store::get(&manager.cluster(), &developer.namespace, &add.swarm_id).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return err("swarm_not_found", "swarm was not found"),
        Err(error) => return store_err(error),
    };
    if existing.record.owner != owner {
        return err("unauthorized_owner", "swarm belongs to a different owner");
    }
    if existing.record.state.is_terminal() {
        return err(
            "swarm_already_finished",
            "cannot add workers to a finished swarm; start a new swarm instead",
        );
    }
    if let Err(validation) = add.validate(&existing.record.channel_id) {
        return err("swarm_invalid", &validation.to_string());
    }
    if let Err(refused) = verify_workers(
        manager,
        owner,
        requester,
        &developer.namespace,
        &existing.record.relay_url,
        &add.workers,
    )
    .await
    {
        return refused;
    }

    let limits = manager.swarm_limits();
    let new_records = build_worker_records(add.workers);
    let mut reject_reason: Option<(&'static str, &'static str)> = None;
    let updated = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &add.swarm_id,
        |rec| {
            if rec.owner != owner {
                reject_reason = Some(("unauthorized_owner", "swarm belongs to a different owner"));
                return Ok(false);
            }
            if rec.state.is_terminal() {
                reject_reason = Some((
                    "swarm_already_finished",
                    "cannot add workers to a finished swarm; start a new swarm instead",
                ));
                return Ok(false);
            }
            let mut to_append = Vec::new();
            for candidate in &new_records {
                if let Some(prev) = rec
                    .workers
                    .iter()
                    .find(|w| w.roster_name == candidate.roster_name)
                {
                    if prev.thread_root == candidate.thread_root
                        && prev.agent_pubkey == candidate.agent_pubkey
                    {
                        // Idempotent retry of an already-added worker.
                        continue;
                    }
                    reject_reason = Some((
                        "swarm_duplicate_roster",
                        "worker roster_name already exists in this swarm",
                    ));
                    return Ok(false);
                }
                if rec
                    .workers
                    .iter()
                    .any(|w| w.thread_root == candidate.thread_root)
                {
                    reject_reason = Some((
                        "swarm_duplicate_trigger",
                        "worker trigger event ID already exists in this swarm",
                    ));
                    return Ok(false);
                }
                to_append.push(candidate.clone());
            }
            if rec.workers.len() + to_append.len() > limits.max_workers_per_swarm {
                reject_reason = Some((
                    "swarm_worker_limit",
                    "adding these workers exceeds manager max_workers_per_swarm",
                ));
                return Ok(false);
            }
            if to_append.is_empty() {
                return Ok(false);
            }
            rec.workers.extend(to_append);
            rec.refresh_state(Timestamp::now().as_secs());
            Ok(true)
        },
    )
    .await;

    if let Some((code, msg)) = reject_reason {
        return err(code, msg);
    }
    match updated {
        Ok(record) => {
            manager.swarm_coordinator().wake();
            json!({"ok": true, "swarm": record.to_detail_json()})
        }
        Err(error) => store_err(error),
    }
}

async fn handle_status(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    swarm_id: &str,
) -> Value {
    match store::get(&manager.cluster(), &developer.namespace, swarm_id).await {
        Ok(Some(stored)) if stored.record.owner == owner => {
            json!({"ok": true, "swarm": stored.record.to_detail_json()})
        }
        Ok(Some(_)) => err("unauthorized_owner", "swarm belongs to a different owner"),
        Ok(None) => err("swarm_not_found", "swarm was not found"),
        Err(error) => store_err(error),
    }
}

async fn handle_list(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    channel_id: Option<&str>,
    parent_thread_root: Option<&str>,
    active_only: bool,
) -> Value {
    let swarms = match store::list(
        &manager.cluster(),
        &developer.namespace,
        Some(owner),
        active_only,
    )
    .await
    {
        Ok(list) => list,
        Err(error) => return store_err(error),
    };
    let items: Vec<Value> = swarms
        .into_iter()
        .map(|s| s.record)
        .filter(|r| channel_id.is_none_or(|ch| r.channel_id == ch))
        .filter(|r| {
            parent_thread_root.is_none_or(|parent| r.parent_thread_root.as_deref() == Some(parent))
        })
        .map(|r| r.to_list_json())
        .collect();
    json!({"ok": true, "swarms": items})
}

async fn handle_cancel(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    swarm_id: &str,
    worker_filter: Option<&str>,
) -> Value {
    let mut to_stop: Vec<(String, String)> = Vec::new();
    let mut reject: Option<(&'static str, &'static str)> = None;
    let now = Timestamp::now().as_secs();
    let updated = store::update_cas(&manager.cluster(), &developer.namespace, swarm_id, |rec| {
        if rec.owner != owner {
            reject = Some(("unauthorized_owner", "swarm belongs to a different owner"));
            return Ok(false);
        }
        if let Some(target_roster) = worker_filter {
            if !rec.workers.iter().any(|w| w.roster_name == target_roster) {
                reject = Some((
                    "swarm_worker_not_found",
                    "worker roster_name not found in swarm",
                ));
                return Ok(false);
            }
        }
        let mut changed = false;
        to_stop.clear();
        for worker in &mut rec.workers {
            if worker_filter.is_some_and(|target| worker.roster_name != target) {
                continue;
            }
            if worker.state.is_terminal() {
                continue;
            }
            if worker.state.is_in_flight() {
                let sandbox_name = worker.sandbox_name.clone().unwrap_or_else(|| {
                    SandboxOptions::Thread {
                        channel_id: rec.channel_id.clone(),
                        thread_root: worker.thread_root.clone(),
                        recovery: None,
                        swarm: None,
                    }
                    .sandbox_name(&worker.agent_pubkey.to_hex())
                });
                to_stop.push((sandbox_name, worker.agent_pubkey.to_hex()));
            }
            worker.state = WorkerState::Cancelled;
            worker.finished_at = Some(now);
            worker.last_error_code = Some("cancelled".into());
            changed = true;
        }
        if changed {
            rec.refresh_state(now);
        }
        Ok(changed)
    })
    .await;

    if let Some((code, msg)) = reject {
        return err(code, msg);
    }
    let record = match updated {
        Ok(record) => record,
        Err(error) => return store_err(error),
    };

    for (sandbox_name, agent_hex) in to_stop {
        if let Err(stop_err) = stop_named(
            manager.cluster(),
            &developer.namespace,
            &sandbox_name,
            &owner.to_hex(),
            Some(&agent_hex),
            None,
        )
        .await
        {
            tracing::warn!(
                swarm_id = %record.swarm_id,
                sandbox = %sandbox_name,
                error = %stop_err,
                "swarm cancel stop_named returned error"
            );
        }
    }
    manager.swarm_coordinator().wake();
    json!({"ok": true, "swarm": record.to_detail_json()})
}
