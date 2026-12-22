//! Request admission and control handlers for [`buzz_session_control::Op::Swarm`].

use std::collections::BTreeSet;

use buzz_backend_kubernetes::lifecycle::{
    annotation, sandbox_resource, GENERATION, RECOVERED_FROM, SWARM_ID, SWARM_WORKER,
};
use buzz_backend_kubernetes::provider::{stop_named_generation, SandboxOptions, StopState};
use buzz_session_control::swarm::{
    format_list_cursor, normalize_owned_paths, owned_paths_overlap, parse_list_cursor,
    AddWorkersRequest, CreateRequest, Request as SwarmRequest, WorkerSpec, DEFAULT_LIST_LIMIT,
    MAX_DETAIL_RESPONSE_BYTES, MAX_LIST_LIMIT, MAX_LIST_RESPONSE_BYTES,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{core::DynamicObject, Api};
use nostr::{PublicKey, Timestamp};
use serde_json::{json, Value};

use super::store::{
    self, InitialCreateSpec, InitialWorkerSpec, StoreError, SwarmRecord, SwarmState, WorkerRecord,
    WorkerState,
};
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
        StoreError::CapacityExceeded => err(
            "swarm_capacity_exceeded",
            "too many active swarms for this owner; wait for one to finish or cancel it",
        ),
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
    dispatch(manager, owner, requester, developer, request, None).await
}

pub(super) async fn dispatch(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    request: SwarmRequest,
    coder: Option<PublicKey>,
) -> Value {
    if let Err(validation) = request.validate_shape() {
        return err("swarm_invalid", &validation.to_string());
    }
    match request {
        SwarmRequest::ConnectorAccess {} => err("delegation_denied", "requires a live parent"),
        SwarmRequest::Create(create) => {
            handle_create(manager, owner, requester, developer, create, coder).await
        }
        SwarmRequest::AddWorkers(add) => {
            handle_add_workers(manager, owner, requester, developer, add, coder).await
        }
        SwarmRequest::Status { swarm_id } => {
            handle_status(manager, owner, developer, &swarm_id).await
        }
        SwarmRequest::List {
            channel_id,
            parent_thread_root,
            active_only,
            cursor,
            limit,
        } => {
            handle_list(
                manager,
                owner,
                developer,
                channel_id.as_deref(),
                parent_thread_root.as_deref(),
                active_only,
                cursor.as_deref(),
                limit,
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
        .map(|spec| {
            let owned_paths = normalize_owned_paths(&spec.owned_paths).unwrap_or_default();
            WorkerRecord {
                roster_name: spec.roster_name,
                agent_pubkey: spec.agent_pubkey,
                thread_root: spec.trigger.id.to_hex(),
                trigger: spec.trigger,
                role: spec.role,
                owned_paths,
                state: WorkerState::Queued,
                attempts: 0,
                retry_after: 0,
                claim_id: None,
                claim_expires_at: None,
                stop_requested: false,
                sandbox_name: None,
                generation: None,
                pod_uid: None,
                last_error_code: None,
                completion_event_id: None,
                summary_excerpt: None,
                started_at: None,
                finished_at: None,
                each_notified: false,
                pending_each_event: None,
            }
        })
        .collect()
}

fn build_initial_spec(create: &CreateRequest, relay: &str) -> InitialCreateSpec {
    // Capture the original caller-requested fields (not manager-clamped
    // defaults) so an identical Create retry succeeds even if the operator
    // later tunes manager defaults and restarts.
    InitialCreateSpec {
        relay_url: relay.to_owned(),
        channel_id: create.channel_id.clone(),
        parent_thread_root: create.parent_thread_root.clone(),
        title: create.title.clone(),
        max_concurrency: create.max_concurrency,
        notify_mode: create.notify_mode,
        worker_inactivity_seconds: create.worker_inactivity_seconds,
        workers: create
            .workers
            .iter()
            .map(|w| InitialWorkerSpec {
                roster_name: w.roster_name.clone(),
                agent_pubkey: w.agent_pubkey,
                thread_root: w.trigger.id.to_hex(),
                role: w.role,
                owned_paths: normalize_owned_paths(&w.owned_paths).unwrap_or_default(),
            })
            .collect(),
    }
}

fn matches_existing_create(existing: &SwarmRecord, expected: &InitialCreateSpec) -> bool {
    if let Some(saved) = &existing.initial_spec {
        return saved == expected;
    }
    // Legacy record fallback (records written before `initial_spec` existed):
    // require exact match on every create field and the initial worker list.
    existing.relay_url == expected.relay_url
        && existing.channel_id == expected.channel_id
        && existing.parent_thread_root == expected.parent_thread_root
        && existing.title == expected.title
        && existing.max_concurrency == expected.max_concurrency
        && existing.notify_mode == expected.notify_mode
        && existing.worker_inactivity_seconds == expected.worker_inactivity_seconds
        && existing.workers.len() == expected.workers.len()
        && existing
            .workers
            .iter()
            .zip(expected.workers.iter())
            .all(|(e, w)| {
                e.roster_name == w.roster_name
                    && e.agent_pubkey == w.agent_pubkey
                    && e.thread_root == w.thread_root
                    && e.role == w.role
                    && e.owned_paths == w.owned_paths
            })
}

fn detail_response_fits(record: &SwarmRecord) -> bool {
    record.projected_detail_response_bytes() <= MAX_DETAIL_RESPONSE_BYTES
}

async fn handle_create(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    create: CreateRequest,
    coder: Option<PublicKey>,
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

    let expected_spec = build_initial_spec(&create, &relay);
    let max_concurrency = u8::try_from(limits.effective_concurrency(create.max_concurrency))
        .unwrap_or(limits.max_concurrency);
    let worker_inactivity_seconds = limits.effective_inactivity(create.worker_inactivity_seconds);

    // Idempotent replay check before charging active-swarm limits.
    match store::get(&manager.cluster(), &developer.namespace, &create.swarm_id).await {
        Ok(Some(existing)) if existing.record.owner == owner => {
            if existing.record.coder != coder
                || !matches_existing_create(&existing.record, &expected_spec)
            {
                return err(
                    "swarm_exists",
                    "swarm_id already exists with a different specification",
                );
            }
            if existing.record.admitted {
                manager.swarm_coordinator().wake();
                return json!({"ok": true, "swarm": existing.record.to_detail_json()});
            }
            // Existing record is still mid-admission; promote only if the
            // owner-index CAS already committed it.
            match store::is_owner_slot_admitted(
                &manager.cluster(),
                &developer.namespace,
                owner,
                &create.swarm_id,
            )
            .await
            {
                Ok(true) => {
                    let promoted = match store::update_cas(
                        &manager.cluster(),
                        &developer.namespace,
                        &create.swarm_id,
                        |rec| {
                            if rec.admitted {
                                return Ok(false);
                            }
                            rec.admitted = true;
                            Ok(true)
                        },
                    )
                    .await
                    {
                        Ok((rec, _)) => rec,
                        Err(error) => return store_err(error),
                    };
                    manager.swarm_coordinator().wake();
                    return json!({"ok": true, "swarm": promoted.to_detail_json()});
                }
                Ok(false) => return err("swarm_conflict", "swarm admission in progress; retry"),
                Err(error) => return store_err(error),
            }
        }
        Ok(Some(_)) => return err("unauthorized_owner", "swarm belongs to a different owner"),
        Ok(None) => {}
        Err(error) => return store_err(error),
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
    let record = SwarmRecord {
        version: 1,
        swarm_id: create.swarm_id.clone(),
        owner,
        requester,
        coder,
        relay_url: relay,
        channel_id: create.channel_id,
        parent_thread_root: create.parent_thread_root,
        title: create.title,
        max_concurrency,
        notify_mode: create.notify_mode,
        worker_inactivity_seconds: Some(worker_inactivity_seconds),
        initial_spec: Some(expected_spec.clone()),
        created_at: now,
        updated_at: now,
        state: SwarmState::Active,
        admitted: false,
        cancel_requested: false,
        workers: build_worker_records(create.workers),
        parent_summary_event_id: None,
        pending_summary_event: None,
        parent_summary_attempts: 0,
    };
    if !detail_response_fits(&record) {
        return err(
            "swarm_too_large",
            "swarm detail response exceeds session-control size limit",
        );
    }

    // Phase 1: atomically reserve a pending slot (admitted = false) with a
    // unique token in the owner-index Secret.
    let reservation = match store::reserve_owner_slot(
        &manager.cluster(),
        &developer.namespace,
        owner,
        &create.swarm_id,
        limits.max_active_swarms_per_owner,
    )
    .await
    {
        Ok(res) => res,
        Err(error) => return store_err(error),
    };

    match store::create(&manager.cluster(), &developer.namespace, &record).await {
        Ok(stored) => {
            // Phase 2: linearizable CAS WRITE promoting `(swarm_id, token)`
            // from pending to admitted on the owner-index Secret. Advances
            // `resourceVersion`, fencing out any concurrent reader attempting
            // to evict this entry.
            match store::commit_owner_slot(
                &manager.cluster(),
                &developer.namespace,
                owner,
                &record.swarm_id,
                &reservation.token,
            )
            .await
            {
                Ok(true) => {
                    let admitted = match store::update_cas(
                        &manager.cluster(),
                        &developer.namespace,
                        &record.swarm_id,
                        |rec| {
                            if rec.admitted {
                                return Ok(false);
                            }
                            rec.admitted = true;
                            Ok(true)
                        },
                    )
                    .await
                    {
                        Ok((rec, _)) => rec,
                        Err(error) => return store_err(error),
                    };
                    manager.swarm_coordinator().wake();
                    json!({"ok": true, "swarm": admitted.to_detail_json()})
                }
                Ok(false) => {
                    // Pending reservation was evicted after lease expiry before
                    // commit won CAS: delete only this exact unpublished Secret
                    // (preconditioned on its observed uid/resourceVersion).
                    let _ = store::delete_swarm_secret_preconditioned(
                        &manager.cluster(),
                        &developer.namespace,
                        &record.swarm_id,
                        stored.secret.metadata.uid.clone(),
                        stored.secret.metadata.resource_version.clone(),
                    )
                    .await;
                    store_err(StoreError::CapacityExceeded)
                }
                Err(error) => store_err(error),
            }
        }
        Err(StoreError::AlreadyExists) => {
            match store::get(&manager.cluster(), &developer.namespace, &record.swarm_id).await {
                Ok(Some(existing)) if existing.record.owner == owner => {
                    if existing.record.coder != coder
                        || !matches_existing_create(&existing.record, &expected_spec)
                    {
                        return err(
                            "swarm_exists",
                            "swarm_id already exists with a different specification",
                        );
                    }
                    if existing.record.admitted {
                        manager.swarm_coordinator().wake();
                        return json!({"ok": true, "swarm": existing.record.to_detail_json()});
                    }
                    match store::is_owner_slot_admitted(
                        &manager.cluster(),
                        &developer.namespace,
                        owner,
                        &record.swarm_id,
                    )
                    .await
                    {
                        Ok(true) => {
                            let promoted = match store::update_cas(
                                &manager.cluster(),
                                &developer.namespace,
                                &record.swarm_id,
                                |rec| {
                                    if rec.admitted {
                                        return Ok(false);
                                    }
                                    rec.admitted = true;
                                    Ok(true)
                                },
                            )
                            .await
                            {
                                Ok((rec, _)) => rec,
                                Err(error) => return store_err(error),
                            };
                            manager.swarm_coordinator().wake();
                            json!({"ok": true, "swarm": promoted.to_detail_json()})
                        }
                        Ok(false) => err("swarm_conflict", "swarm admission in progress; retry"),
                        Err(error) => store_err(error),
                    }
                }
                Ok(Some(_)) => err("unauthorized_owner", "swarm belongs to a different owner"),
                Ok(None) => err("swarm_conflict", "swarm changed concurrently; retry"),
                Err(error) => store_err(error),
            }
        }
        Err(error) => {
            // Reconcile before releasing the slot: on an ambiguous API timeout,
            // the Secret may actually have committed, so release ONLY when
            // confirmed absent.
            if matches!(
                store::get(&manager.cluster(), &developer.namespace, &record.swarm_id).await,
                Ok(None)
            ) {
                store::release_owner_slot(
                    &manager.cluster(),
                    &developer.namespace,
                    owner,
                    &record.swarm_id,
                )
                .await;
            }
            store_err(error)
        }
    }
}

fn is_exact_add_replay(existing: &SwarmRecord, candidates: &[WorkerRecord]) -> bool {
    !candidates.is_empty()
        && candidates.iter().all(|c| {
            existing.workers.iter().any(|prev| {
                prev.roster_name == c.roster_name
                    && prev.agent_pubkey == c.agent_pubkey
                    && prev.thread_root == c.thread_root
                    && prev.role == c.role
                    && prev.owned_paths == c.owned_paths
            })
        })
}

async fn handle_add_workers(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    add: AddWorkersRequest,
    coder: Option<PublicKey>,
) -> Value {
    let existing = match store::get(&manager.cluster(), &developer.namespace, &add.swarm_id).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return err("swarm_not_found", "swarm was not found"),
        Err(error) => return store_err(error),
    };
    if existing.record.owner != owner {
        return err("unauthorized_owner", "swarm belongs to a different owner");
    }
    if coder.is_some() && existing.record.coder != coder {
        return err(
            "delegation_denied",
            "a live parent and its own worker scope are required",
        );
    }
    if let Err(validation) = add.validate(&existing.record.channel_id) {
        return err("swarm_invalid", &validation.to_string());
    }
    let new_records = build_worker_records(add.workers.clone());

    // Exact replay check precedes terminal-state refusal so a lost ACK remains
    // recoverable even after the last worker exits.
    if is_exact_add_replay(&existing.record, &new_records) {
        return json!({"ok": true, "swarm": existing.record.to_detail_json()});
    }

    if existing.record.state.is_terminal() || existing.record.cancel_requested {
        return err(
            "swarm_already_finished",
            "cannot add workers to a finished swarm; start a new swarm instead",
        );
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
    let mut reject_reason: Option<(&'static str, &'static str)> = None;
    let updated = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &add.swarm_id,
        |rec| {
            reject_reason = None;
            if rec.owner != owner {
                reject_reason = Some(("unauthorized_owner", "swarm belongs to a different owner"));
                return Ok(false);
            }
            if coder.is_some() && rec.coder != coder {
                reject_reason = Some((
                    "delegation_denied",
                    "a live parent and its own worker scope are required",
                ));
                return Ok(false);
            }
            if is_exact_add_replay(rec, &new_records) {
                return Ok(false);
            }
            if rec.state.is_terminal() || rec.cancel_requested {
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
                        && prev.role == candidate.role
                        && prev.owned_paths == candidate.owned_paths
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
                if candidate.holds_write_ownership()
                    && rec.workers.iter().any(|prev| {
                        prev.holds_write_ownership()
                            && owned_paths_overlap(&prev.owned_paths, &candidate.owned_paths)
                    })
                {
                    reject_reason = Some((
                        "swarm_overlapping_paths",
                        "builder workers in the same swarm cannot claim overlapping owned_paths",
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
            let prev_len = rec.workers.len();
            rec.workers.extend(to_append);
            if !detail_response_fits(rec) {
                rec.workers.truncate(prev_len);
                reject_reason = Some((
                    "swarm_too_large",
                    "swarm detail response would exceed session-control size limit",
                ));
                return Ok(false);
            }
            rec.refresh_state(Timestamp::now().as_secs());
            Ok(true)
        },
    )
    .await;

    if let Some((code, msg)) = reject_reason {
        return err(code, msg);
    }
    match updated {
        Ok((record, _applied)) => {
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

#[allow(clippy::too_many_arguments)]
async fn handle_list(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    channel_id: Option<&str>,
    parent_thread_root: Option<&str>,
    active_only: bool,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> Value {
    let parsed_cursor = match cursor {
        Some(raw) => match parse_list_cursor(raw) {
            Some((ts, id)) => Some((ts, id.to_owned())),
            None => {
                return err(
                    "swarm_invalid",
                    "cursor must have the form <unix_seconds>:<canonical_swarm_uuid>",
                )
            }
        },
        None => None,
    };
    let page_limit = limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);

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

    let filtered: Vec<SwarmRecord> = swarms
        .into_iter()
        .map(|s| s.record)
        .filter(|r| r.admitted)
        .filter(|r| channel_id.is_none_or(|ch| r.channel_id == ch))
        .filter(|r| {
            parent_thread_root.is_none_or(|parent| r.parent_thread_root.as_deref() == Some(parent))
        })
        .filter(|r| match &parsed_cursor {
            Some((cur_ts, cur_id)) => {
                r.created_at < *cur_ts
                    || (r.created_at == *cur_ts && r.swarm_id.as_str() > cur_id.as_str())
            }
            None => true,
        })
        .collect();

    // Enforce both item limit and strict encoded response size budget so List
    // can never exceed the 65,535-byte session-control plaintext envelope.
    let mut items: Vec<Value> = Vec::new();
    let mut last_cursor_key: Option<(u64, String)> = None;
    // Envelope overhead: {"ok":true,"swarms":[],"next_cursor":"9999999999:<uuid>"}
    let mut used_bytes: usize = 128;
    let mut has_more = false;

    for record in &filtered {
        if items.len() >= page_limit {
            has_more = true;
            break;
        }
        let item = record.to_list_json();
        let item_bytes = serde_json::to_string(&item).map_or(0, |s| s.len() + 1);
        if !items.is_empty() && used_bytes + item_bytes > MAX_LIST_RESPONSE_BYTES {
            has_more = true;
            break;
        }
        used_bytes += item_bytes;
        last_cursor_key = Some((record.created_at, record.swarm_id.clone()));
        items.push(item);
    }

    let mut reply = json!({"ok": true, "swarms": items});
    if has_more {
        if let Some((ts, id)) = last_cursor_key {
            reply["next_cursor"] = json!(format_list_cursor(ts, &id));
        }
    }
    reply
}

struct PendingStop {
    roster_name: String,
    sandbox_name: String,
    agent_hex: String,
    generation: Option<String>,
    launch_in_flight: bool,
}

async fn handle_cancel(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    swarm_id: &str,
    worker_filter: Option<&str>,
) -> Value {
    let mut to_stop: Vec<PendingStop> = Vec::new();
    let mut reject: Option<(&'static str, &'static str)> = None;
    let now = Timestamp::now().as_secs();

    // 1. Durably persist cancel/stop intent BEFORE attempting stop_named.
    //    Any Running or Launching worker keeps `stop_requested = true` until
    //    stop_named succeeds AND no in-flight launch remains active.
    let updated = store::update_cas(&manager.cluster(), &developer.namespace, swarm_id, |rec| {
        reject = None;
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
        if worker_filter.is_none() && !rec.cancel_requested {
            rec.cancel_requested = true;
            changed = true;
        }
        for worker in &mut rec.workers {
            if worker_filter.is_some_and(|target| worker.roster_name != target) {
                continue;
            }
            if worker.state.is_terminal() && !worker.stop_requested {
                continue;
            }
            let sandbox_name = worker.sandbox_name.clone().unwrap_or_else(|| {
                SandboxOptions::Thread {
                    channel_id: rec.channel_id.clone(),
                    thread_root: worker.thread_root.clone(),
                    recovery: None,
                    swarm: None,
                }
                .sandbox_name(&worker.agent_pubkey.to_hex())
            });
            let launch_in_flight = worker.state == WorkerState::Launching
                || (worker.claim_id.is_some() && worker.claim_expires_at.unwrap_or(0) > now);
            let needs_stop = worker.state.is_in_flight() || worker.stop_requested;
            if needs_stop {
                worker.sandbox_name = Some(sandbox_name.clone());
                if !worker.stop_requested {
                    worker.stop_requested = true;
                    changed = true;
                }
                to_stop.push(PendingStop {
                    roster_name: worker.roster_name.clone(),
                    sandbox_name,
                    agent_hex: worker.agent_pubkey.to_hex(),
                    generation: worker.generation.clone(),
                    launch_in_flight,
                });
            }
            if worker.state != WorkerState::Cancelled {
                worker.state = WorkerState::Cancelled;
                worker.finished_at = Some(now);
                worker.last_error_code = Some("cancelled".into());
                changed = true;
            }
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
    let mut record = match updated {
        Ok((record, _applied)) => record,
        Err(error) => return store_err(error),
    };

    // 2. Stop every targeted Sandbox with a STRICT generation fence.
    //    NEVER call `stop_named_generation(..., None)`:
    //    - When `generation` is known, pass `Some(gen)`.
    //    - When `generation` is unknown and a launch is in flight, leave
    //      `stop_requested = true` so `finalize_worker_launch` (which receives
    //      the exact generation from the provider) performs the fenced stop.
    //    - When `generation` is unknown and no launch is in flight, inspect the
    //      live Sandbox: stop ONLY if it is provably the original un-recovered
    //      Sandbox for `(swarm_id, roster_name)` and carries a generation.
    let mut confirmed_stopped: BTreeSet<String> = BTreeSet::new();
    let sandboxes_api: Api<DynamicObject> =
        Api::namespaced_with(manager.cluster(), &developer.namespace, &sandbox_resource());
    for item in to_stop {
        let target_generation = match item.generation {
            Some(gen) => Some(gen),
            None if item.launch_in_flight => {
                // Launch in flight with generation not yet observed; hold
                // stop_requested=true and let finalize_worker_launch fence it.
                continue;
            }
            None => match sandboxes_api.get_opt(&item.sandbox_name).await {
                Ok(None) => {
                    confirmed_stopped.insert(item.roster_name);
                    continue;
                }
                Ok(Some(sb)) => {
                    let attributable = annotation(&sb, SWARM_ID) == Some(record.swarm_id.as_str())
                        && annotation(&sb, SWARM_WORKER) == Some(item.roster_name.as_str())
                        && annotation(&sb, RECOVERED_FROM).is_none();
                    if !attributable {
                        // A recovered/replacement Sandbox is not attributable
                        // to this attempt — NEVER suspend it.
                        confirmed_stopped.insert(item.roster_name);
                        continue;
                    }
                    match annotation(&sb, GENERATION) {
                        Some(gen) => Some(gen.to_owned()),
                        None => continue,
                    }
                }
                Err(_) => continue,
            },
        };
        let Some(target_gen) = target_generation else {
            continue;
        };
        match stop_named_generation(
            manager.cluster(),
            &developer.namespace,
            &item.sandbox_name,
            &owner.to_hex(),
            Some(&item.agent_hex),
            None,
            Some(target_gen.as_str()),
        )
        .await
        {
            Ok((_, StopState::Ended | StopState::Absent)) => {
                if !item.launch_in_flight {
                    confirmed_stopped.insert(item.roster_name);
                }
            }
            Ok((_, StopState::Ending)) => {
                // Suspend patch accepted; reconciler keeps stop_requested=true
                // until Sandbox reaches Ended or Absent.
            }
            Err(stop_err) => {
                tracing::warn!(
                    swarm_id = %record.swarm_id,
                    sandbox = %item.sandbox_name,
                    error = %stop_err,
                    "swarm cancel stop_named_generation returned error; reconciler will retry"
                );
            }
        }
    }

    if !confirmed_stopped.is_empty() {
        let done_now = Timestamp::now().as_secs();
        if let Ok((after_stop, _)) =
            store::update_cas(&manager.cluster(), &developer.namespace, swarm_id, |rec| {
                let mut changed = false;
                for worker in &mut rec.workers {
                    if confirmed_stopped.contains(&worker.roster_name)
                        && worker.stop_requested
                        && worker.claim_id.is_none()
                    {
                        worker.stop_requested = false;
                        changed = true;
                    }
                }
                if changed {
                    rec.refresh_state(done_now);
                }
                Ok(changed)
            })
            .await
        {
            record = after_stop;
        }
    }

    if record.state.is_terminal() && !record.has_pending_stops() {
        store::release_owner_slot(&manager.cluster(), &developer.namespace, owner, swarm_id).await;
    }

    manager.swarm_coordinator().wake();
    let stopping = record.workers.iter().filter(|w| w.stop_requested).count();
    let mut reply = json!({"ok": true, "swarm": record.to_detail_json()});
    if stopping > 0 {
        reply["stopping"] = json!(stopping);
    }
    reply
}
