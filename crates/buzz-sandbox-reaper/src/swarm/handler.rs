//! Request admission and control handlers for [`buzz_session_control::Op::Swarm`].

use std::collections::BTreeSet;

use buzz_backend_kubernetes::lifecycle::{
    annotation, sandbox_resource, GENERATION, RECOVERED_FROM, SWARM_ID, SWARM_WORKER,
};
use buzz_backend_kubernetes::provider::{stop_named_generation, SandboxOptions, StopState};
use buzz_session_control::swarm::{
    format_list_cursor, normalize_owned_paths, owned_paths_overlap, parse_list_cursor,
    AddWorkersRequest, CreateRequest, Request as SwarmRequest, SwarmListItem, SwarmResponse,
    ValidationError, WorkerSpec, DEFAULT_LIST_LIMIT, MAX_DETAIL_RESPONSE_BYTES, MAX_LIST_LIMIT,
    MAX_LIST_RESPONSE_BYTES,
};
use buzz_session_control::{ManagerError, RefusalCode};
use k8s_openapi::api::core::v1::Secret;
use kube::{core::DynamicObject, Api};
use nostr::{PublicKey, Timestamp};
use serde_json::Value;

use super::store::{
    self, InitialCreateSpec, InitialWorkerSpec, StoreError, SwarmRecord, SwarmState, WorkerRecord,
    WorkerState,
};
use crate::manager::{Developer, Manager};
use crate::mentions::Identity;
use crate::mobile_launch::{relay_endpoint, Registration};

/// Typed refusal returned by swarm handlers before boundary serialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwarmError(pub(crate) ManagerError);

impl SwarmError {
    fn new(code: RefusalCode, message: impl Into<String>) -> Self {
        Self(ManagerError::new(code, message))
    }

    fn from_refusal_value(value: Value) -> Self {
        serde_json::from_value::<ManagerError>(value)
            .map(Self)
            .unwrap_or_else(|_| Self::new(RefusalCode::SwarmInvalid, "invalid swarm request"))
    }
}

impl From<ValidationError> for SwarmError {
    fn from(error: ValidationError) -> Self {
        Self::new(RefusalCode::SwarmInvalid, error.to_string())
    }
}

impl From<StoreError> for SwarmError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::new(RefusalCode::SwarmNotFound, "swarm was not found"),
            StoreError::Conflict => Self::new(
                RefusalCode::SwarmConflict,
                "swarm changed concurrently; retry",
            ),
            StoreError::CapacityExceeded => Self::new(
                RefusalCode::SwarmCapacityExceeded,
                "too many active swarms for this owner; wait for one to finish or cancel it",
            ),
            StoreError::TooLarge => Self::new(
                RefusalCode::SwarmTooLarge,
                "swarm state exceeds storage limit",
            ),
            StoreError::AlreadyExists => {
                Self::new(RefusalCode::SwarmExists, "swarm_id already exists")
            }
            StoreError::Corrupt | StoreError::Api => Self::new(
                RefusalCode::SwarmStoreFailed,
                "swarm store could not be read or updated; retry",
            ),
        }
    }
}

/// Typed result of one `Op::Swarm` handler call.
pub(crate) type SwarmOutcome = Result<SwarmResponse, SwarmError>;

/// The single JSON serialization boundary for `Op::Swarm` replies.
pub(crate) fn serialize_outcome(outcome: SwarmOutcome) -> Value {
    match outcome {
        Ok(response) => {
            serde_json::to_value(&response).expect("SwarmResponse serialization is infallible")
        }
        Err(error) => error.0.to_value(),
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
) -> SwarmOutcome {
    dispatch(manager, owner, requester, developer, request, None).await
}

pub(super) async fn dispatch(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    developer: &Developer,
    request: SwarmRequest,
    coder: Option<PublicKey>,
) -> SwarmOutcome {
    request.validate_shape()?;
    match request {
        SwarmRequest::ConnectorAccess {} => Err(SwarmError::new(
            RefusalCode::DelegationDenied,
            "requires a live parent",
        )),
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

trait WorkerKeys {
    fn trigger_pubkey(&self) -> PublicKey;
    fn agent_pubkey(&self) -> PublicKey;
}

impl WorkerKeys for WorkerSpec {
    fn trigger_pubkey(&self) -> PublicKey {
        self.trigger.pubkey
    }

    fn agent_pubkey(&self) -> PublicKey {
        self.agent_pubkey
    }
}

impl WorkerKeys for WorkerRecord {
    fn trigger_pubkey(&self) -> PublicKey {
        self.trigger.pubkey
    }

    fn agent_pubkey(&self) -> PublicKey {
        self.agent_pubkey
    }
}

async fn verify_workers<W: WorkerKeys + Sync>(
    manager: &Manager,
    owner: PublicKey,
    requester: PublicKey,
    namespace: &str,
    relay: &str,
    workers: &[W],
) -> Result<(), SwarmError> {
    let api: Api<Secret> = Api::namespaced(manager.cluster(), namespace);
    let mut checked_agents = BTreeSet::new();
    for worker in workers {
        let trigger_pubkey = worker.trigger_pubkey();
        let agent_pubkey = worker.agent_pubkey();
        if trigger_pubkey != owner && trigger_pubkey != requester {
            return Err(SwarmError::new(
                RefusalCode::SwarmSignerMismatch,
                "worker trigger must be signed by the owner or the calling delegated gateway",
            ));
        }
        if manager.private_worker(agent_pubkey).is_some() {
            return Err(SwarmError::new(
                RefusalCode::PrivateWorkerDenied,
                "pilot private workers cannot participate in swarms",
            ));
        }
        if !checked_agents.insert(agent_pubkey) {
            continue;
        }
        let reg_name = Registration::name(owner, agent_pubkey, relay);
        let secret = api
            .get_opt(&reg_name)
            .await
            .map_err(|_| {
                SwarmError::new(
                    RefusalCode::SwarmStoreFailed,
                    "could not read persona registration",
                )
            })?
            .ok_or_else(|| {
                SwarmError::new(
                    RefusalCode::LaunchNotRegistered,
                    "register each persona once before using it in a swarm",
                )
            })?;
        Identity::read(secret, namespace, owner, relay).map_err(|_| {
            SwarmError::new(
                RefusalCode::LaunchNotRegistered,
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
) -> SwarmOutcome {
    let limits = manager.swarm_limits();
    if create.workers.len() > limits.max_workers_per_swarm {
        return Err(SwarmError::new(
            RefusalCode::SwarmWorkerLimit,
            "worker count exceeds manager max_workers_per_swarm",
        ));
    }
    let relay = relay_endpoint(&create.relay_url).map_err(SwarmError::from_refusal_value)?;

    let expected_spec = build_initial_spec(&create, &relay);
    let max_concurrency = u8::try_from(limits.effective_concurrency(create.max_concurrency))
        .unwrap_or(limits.max_concurrency);
    let worker_inactivity_seconds = limits.effective_inactivity(create.worker_inactivity_seconds);

    // Idempotent replay check before charging active-swarm limits.
    match store::get(&manager.cluster(), &developer.namespace, &create.swarm_id).await? {
        Some(existing) if existing.record.owner == owner => {
            if existing.record.coder != coder
                || !matches_existing_create(&existing.record, &expected_spec)
            {
                return Err(SwarmError::new(
                    RefusalCode::SwarmExists,
                    "swarm_id already exists with a different specification",
                ));
            }
            if existing.record.admitted {
                manager.swarm_coordinator().wake();
                return Ok(SwarmResponse::detail(existing.record.to_detail()));
            }
            // Existing record is still mid-admission; promote only if the
            // owner-index CAS already committed it.
            let slot_admitted = store::is_owner_slot_admitted(
                &manager.cluster(),
                &developer.namespace,
                owner,
                &create.swarm_id,
            )
            .await?;
            if slot_admitted {
                let (promoted, _) = store::update_cas(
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
                .await?;
                manager.swarm_coordinator().wake();
                return Ok(SwarmResponse::detail(promoted.to_detail()));
            }
            return Err(SwarmError::new(
                RefusalCode::SwarmConflict,
                "swarm admission in progress; retry",
            ));
        }
        Some(_) => {
            return Err(SwarmError::new(
                RefusalCode::UnauthorizedOwner,
                "swarm belongs to a different owner",
            ));
        }
        None => {}
    }

    verify_workers(
        manager,
        owner,
        requester,
        &developer.namespace,
        &relay,
        &create.workers,
    )
    .await?;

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
        return Err(SwarmError::new(
            RefusalCode::SwarmTooLarge,
            "swarm detail response exceeds session-control size limit",
        ));
    }

    // Phase 1: atomically reserve a pending slot (admitted = false) with a
    // unique token in the owner-index Secret.
    let reservation = store::reserve_owner_slot(
        &manager.cluster(),
        &developer.namespace,
        owner,
        &create.swarm_id,
        limits.max_active_swarms_per_owner,
    )
    .await?;

    match store::create(&manager.cluster(), &developer.namespace, &record).await {
        Ok(stored) => {
            // Phase 2: linearizable CAS WRITE promoting `(swarm_id, token)`
            // from pending to admitted on the owner-index Secret. Advances
            // `resourceVersion`, fencing out any concurrent reader attempting
            // to evict this entry.
            let committed = store::commit_owner_slot(
                &manager.cluster(),
                &developer.namespace,
                owner,
                &record.swarm_id,
                &reservation.token,
            )
            .await?;
            if committed {
                let (admitted, _) = store::update_cas(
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
                .await?;
                manager.swarm_coordinator().wake();
                Ok(SwarmResponse::detail(admitted.to_detail()))
            } else {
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
                Err(StoreError::CapacityExceeded.into())
            }
        }
        Err(StoreError::AlreadyExists) => {
            match store::get(&manager.cluster(), &developer.namespace, &record.swarm_id).await? {
                Some(existing) if existing.record.owner == owner => {
                    if existing.record.coder != coder
                        || !matches_existing_create(&existing.record, &expected_spec)
                    {
                        return Err(SwarmError::new(
                            RefusalCode::SwarmExists,
                            "swarm_id already exists with a different specification",
                        ));
                    }
                    if existing.record.admitted {
                        manager.swarm_coordinator().wake();
                        return Ok(SwarmResponse::detail(existing.record.to_detail()));
                    }
                    let slot_admitted = store::is_owner_slot_admitted(
                        &manager.cluster(),
                        &developer.namespace,
                        owner,
                        &record.swarm_id,
                    )
                    .await?;
                    if slot_admitted {
                        let (promoted, _) = store::update_cas(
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
                        .await?;
                        manager.swarm_coordinator().wake();
                        Ok(SwarmResponse::detail(promoted.to_detail()))
                    } else {
                        Err(SwarmError::new(
                            RefusalCode::SwarmConflict,
                            "swarm admission in progress; retry",
                        ))
                    }
                }
                Some(_) => Err(SwarmError::new(
                    RefusalCode::UnauthorizedOwner,
                    "swarm belongs to a different owner",
                )),
                None => Err(SwarmError::new(
                    RefusalCode::SwarmConflict,
                    "swarm changed concurrently; retry",
                )),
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
            Err(error.into())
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
) -> SwarmOutcome {
    let existing = store::get(&manager.cluster(), &developer.namespace, &add.swarm_id)
        .await?
        .ok_or_else(|| SwarmError::new(RefusalCode::SwarmNotFound, "swarm was not found"))?;
    if existing.record.owner != owner {
        return Err(SwarmError::new(
            RefusalCode::UnauthorizedOwner,
            "swarm belongs to a different owner",
        ));
    }
    if coder.is_some() && existing.record.coder != coder {
        return Err(SwarmError::new(
            RefusalCode::DelegationDenied,
            "a live parent and its own worker scope are required",
        ));
    }
    add.validate(&existing.record.channel_id)?;
    let new_records = build_worker_records(add.workers);

    // Exact replay check precedes terminal-state refusal so a lost ACK remains
    // recoverable even after the last worker exits.
    if is_exact_add_replay(&existing.record, &new_records) {
        return Ok(SwarmResponse::detail(existing.record.to_detail()));
    }

    if existing.record.state.is_terminal() || existing.record.cancel_requested {
        return Err(SwarmError::new(
            RefusalCode::SwarmAlreadyFinished,
            "cannot add workers to a finished swarm; start a new swarm instead",
        ));
    }
    verify_workers(
        manager,
        owner,
        requester,
        &developer.namespace,
        &existing.record.relay_url,
        &new_records,
    )
    .await?;

    let limits = manager.swarm_limits();
    let mut reject_reason: Option<SwarmError> = None;
    let updated = store::update_cas(
        &manager.cluster(),
        &developer.namespace,
        &add.swarm_id,
        |rec| {
            reject_reason = None;
            if rec.owner != owner {
                reject_reason = Some(SwarmError::new(
                    RefusalCode::UnauthorizedOwner,
                    "swarm belongs to a different owner",
                ));
                return Ok(false);
            }
            if coder.is_some() && rec.coder != coder {
                reject_reason = Some(SwarmError::new(
                    RefusalCode::DelegationDenied,
                    "a live parent and its own worker scope are required",
                ));
                return Ok(false);
            }
            if is_exact_add_replay(rec, &new_records) {
                return Ok(false);
            }
            if rec.state.is_terminal() || rec.cancel_requested {
                reject_reason = Some(SwarmError::new(
                    RefusalCode::SwarmAlreadyFinished,
                    "cannot add workers to a finished swarm; start a new swarm instead",
                ));
                return Ok(false);
            }
            let mut to_append_indices = Vec::new();
            for (idx, candidate) in new_records.iter().enumerate() {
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
                    reject_reason = Some(SwarmError::new(
                        RefusalCode::SwarmDuplicateRoster,
                        "worker roster_name already exists in this swarm",
                    ));
                    return Ok(false);
                }
                if rec
                    .workers
                    .iter()
                    .any(|w| w.thread_root == candidate.thread_root)
                {
                    reject_reason = Some(SwarmError::new(
                        RefusalCode::SwarmDuplicateTrigger,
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
                    reject_reason = Some(SwarmError::new(
                        RefusalCode::SwarmOverlappingPaths,
                        "builder workers in the same swarm cannot claim overlapping owned_paths",
                    ));
                    return Ok(false);
                }
                to_append_indices.push(idx);
            }
            if rec.workers.len() + to_append_indices.len() > limits.max_workers_per_swarm {
                reject_reason = Some(SwarmError::new(
                    RefusalCode::SwarmWorkerLimit,
                    "adding these workers exceeds manager max_workers_per_swarm",
                ));
                return Ok(false);
            }
            if to_append_indices.is_empty() {
                return Ok(false);
            }
            let prev_len = rec.workers.len();
            rec.workers.extend(
                to_append_indices
                    .into_iter()
                    .map(|i| new_records[i].clone()),
            );
            if !detail_response_fits(rec) {
                rec.workers.truncate(prev_len);
                reject_reason = Some(SwarmError::new(
                    RefusalCode::SwarmTooLarge,
                    "swarm detail response would exceed session-control size limit",
                ));
                return Ok(false);
            }
            rec.refresh_state(Timestamp::now().as_secs());
            Ok(true)
        },
    )
    .await;

    if let Some(reason) = reject_reason {
        return Err(reason);
    }
    let (record, _applied) = updated?;
    manager.swarm_coordinator().wake();
    Ok(SwarmResponse::detail(record.to_detail()))
}

async fn handle_status(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    swarm_id: &str,
) -> SwarmOutcome {
    match store::get(&manager.cluster(), &developer.namespace, swarm_id).await? {
        Some(stored) if stored.record.owner == owner => {
            Ok(SwarmResponse::detail(stored.record.to_detail()))
        }
        Some(_) => Err(SwarmError::new(
            RefusalCode::UnauthorizedOwner,
            "swarm belongs to a different owner",
        )),
        None => Err(SwarmError::new(
            RefusalCode::SwarmNotFound,
            "swarm was not found",
        )),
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
) -> SwarmOutcome {
    let parsed_cursor = match cursor {
        Some(raw) => match parse_list_cursor(raw) {
            Some((ts, id)) => Some((ts, id.to_owned())),
            None => {
                return Err(SwarmError::new(
                    RefusalCode::SwarmInvalid,
                    "cursor must have the form <unix_seconds>:<canonical_swarm_uuid>",
                ));
            }
        },
        None => None,
    };
    let page_limit = limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);

    let swarms = store::list(
        &manager.cluster(),
        &developer.namespace,
        Some(owner),
        active_only,
    )
    .await?;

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
    let mut items: Vec<SwarmListItem> = Vec::new();
    let mut last_cursor_key: Option<(u64, String)> = None;
    // Envelope overhead: {"ok":true,"swarms":[],"next_cursor":"9999999999:<uuid>"}
    let mut used_bytes: usize = 128;
    let mut has_more = false;

    for record in &filtered {
        if items.len() >= page_limit {
            has_more = true;
            break;
        }
        let item = record.to_list_item();
        let item_bytes = store::serialized_json_len(&item).map_or(0, |n| n + 1);
        if !items.is_empty() && used_bytes + item_bytes > MAX_LIST_RESPONSE_BYTES {
            has_more = true;
            break;
        }
        used_bytes += item_bytes;
        last_cursor_key = Some((record.created_at, record.swarm_id.clone()));
        items.push(item);
    }

    let next_cursor = if has_more {
        last_cursor_key.map(|(ts, id)| format_list_cursor(ts, &id))
    } else {
        None
    };
    Ok(SwarmResponse::list(items, next_cursor))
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
) -> SwarmOutcome {
    let mut to_stop: Vec<PendingStop> = Vec::new();
    let mut reject: Option<SwarmError> = None;
    let now = Timestamp::now().as_secs();

    // 1. Durably persist cancel/stop intent BEFORE attempting stop_named.
    //    Any Running or Launching worker keeps `stop_requested = true` until
    //    stop_named succeeds AND no in-flight launch remains active.
    let updated = store::update_cas(&manager.cluster(), &developer.namespace, swarm_id, |rec| {
        reject = None;
        if rec.owner != owner {
            reject = Some(SwarmError::new(
                RefusalCode::UnauthorizedOwner,
                "swarm belongs to a different owner",
            ));
            return Ok(false);
        }
        if let Some(target_roster) = worker_filter {
            if !rec.workers.iter().any(|w| w.roster_name == target_roster) {
                reject = Some(SwarmError::new(
                    RefusalCode::SwarmWorkerNotFound,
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

    if let Some(error) = reject {
        return Err(error);
    }
    let (mut record, _applied) = updated?;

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
    Ok(SwarmResponse::cancel(record.to_detail(), stopping))
}
