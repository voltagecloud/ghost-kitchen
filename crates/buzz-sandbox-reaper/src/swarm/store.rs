//! CAS-protected durable swarm records stored as namespaced Kubernetes Secrets.
//!
//! Each swarm lives in `buzz-swarm-<swarm_id>` inside the owning developer's
//! namespace, using the existing Secret RBAC verbs (`get/list/create/update/delete`).
//! Active per-owner capacity slots are reserved atomically via a separate
//! CAS-protected Secret `buzz-swarm-owner-<owner_prefix>`.

use std::collections::BTreeMap;

use buzz_session_control::swarm::{NotifyMode, WorkerRole, MAX_DETAIL_RESPONSE_BYTES};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    api::{DeleteParams, ListParams, PostParams, Preconditions},
    Api,
};
use nostr::{Event, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const LABEL_SWARM: &str = "buzz.voltage.cloud/swarm";
pub(crate) const LABEL_SWARM_OWNER: &str = "buzz.voltage.cloud/swarm-owner";
pub(crate) const LABEL_SWARM_STATE: &str = "buzz.voltage.cloud/swarm-state";
pub(crate) const LABEL_OWNER_INDEX: &str = "buzz.voltage.cloud/swarm-owner-index";
pub(crate) const LABEL_VALUE_V1: &str = "v1";
pub(crate) const DATA_KEY: &str = "swarm.json";
pub(crate) const OWNER_INDEX_DATA_KEY: &str = "slots.json";
const MAX_SECRET_BYTES: usize = 512 * 1024;
const TERMINAL_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_CAS_RETRIES: usize = 6;
/// Lease window during which a reserved owner slot without a committed swarm
/// Secret yet MUST NOT be pruned by a competing `Create` caller.
pub(crate) const SLOT_RESERVATION_LEASE_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SwarmState {
    Active,
    Completed,
    PartialFailed,
    Cancelled,
}

impl SwarmState {
    pub(crate) fn is_terminal(self) -> bool {
        !matches!(self, Self::Active)
    }

    pub(crate) fn label_value(self) -> &'static str {
        if self.is_terminal() {
            "terminal"
        } else {
            "active"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerState {
    Queued,
    Launching,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerState {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub(crate) fn is_in_flight(self) -> bool {
        matches!(self, Self::Launching | Self::Running)
    }
}

/// Immutable per-worker identity captured from the original `Create` request
/// for exact idempotent replay verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InitialWorkerSpec {
    pub roster_name: String,
    pub agent_pubkey: PublicKey,
    pub thread_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<WorkerRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_paths: Vec<String>,
}

/// Immutable normalized `Create` specification persisted on [`SwarmRecord`] so
/// replays are verified against the exact original create inputs (even after
/// later `AddWorkers` calls append more workers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InitialCreateSpec {
    pub relay_url: String,
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_root: Option<String>,
    pub title: String,
    pub max_concurrency: u8,
    pub notify_mode: NotifyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_inactivity_seconds: Option<u64>,
    pub workers: Vec<InitialWorkerSpec>,
}

fn default_admitted() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SwarmRecord {
    pub version: u32,
    pub swarm_id: String,
    pub owner: PublicKey,
    pub requester: PublicKey,
    /// The parent Pod's public delegation key, absent for owner/gateway swarms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coder: Option<PublicKey>,
    pub relay_url: String,
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_root: Option<String>,
    pub title: String,
    pub max_concurrency: u8,
    pub notify_mode: NotifyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_inactivity_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_spec: Option<InitialCreateSpec>,
    pub created_at: u64,
    pub updated_at: u64,
    pub state: SwarmState,
    /// `false` between `store::create` and `store::commit_owner_slot`; the
    /// scheduler NEVER dispatches workers until `admitted == true`.
    #[serde(default = "default_admitted")]
    pub admitted: bool,
    #[serde(default)]
    pub cancel_requested: bool,
    pub workers: Vec<WorkerRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_summary_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_summary_event: Option<Event>,
    #[serde(default)]
    pub parent_summary_attempts: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkerRecord {
    pub roster_name: String,
    pub agent_pubkey: PublicKey,
    pub thread_root: String,
    pub trigger: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<WorkerRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_paths: Vec<String>,
    pub state: WorkerState,
    #[serde(default)]
    pub attempts: u8,
    #[serde(default)]
    pub retry_after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<u64>,
    #[serde(default)]
    pub stop_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub each_notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_each_event: Option<Event>,
}

impl WorkerRecord {
    pub(crate) fn is_writer(&self) -> bool {
        self.role.is_none_or(WorkerRole::is_writer)
    }

    /// A builder retains exclusive write ownership until it reaches a terminal
    /// state AND any pending stop request has been confirmed shut down.
    pub(crate) fn holds_write_ownership(&self) -> bool {
        self.is_writer()
            && !self.owned_paths.is_empty()
            && (!self.state.is_terminal() || self.stop_requested)
    }
}

/// Pending per-owner capacity reservation returned by [`reserve_owner_slot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotReservation {
    pub token: String,
    pub reserved_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnerSlotEntry {
    swarm_id: String,
    #[serde(default)]
    reserved_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    /// `false` while pending `store::create`; transitions to `true` ONLY via
    /// [`commit_owner_slot`] (a `resourceVersion`-checked CAS write).
    #[serde(default = "default_admitted")]
    admitted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnerSlotIndex {
    version: u32,
    owner: PublicKey,
    #[serde(default)]
    entries: Vec<OwnerSlotEntry>,
    /// Legacy v1 bare-ID list preserved for forward/backward deserialization.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    active_swarm_ids: Vec<String>,
}

impl OwnerSlotIndex {
    fn normalized_entries(&mut self, fallback_ts: u64) {
        for legacy_id in self.active_swarm_ids.drain(..) {
            if !self.entries.iter().any(|e| e.swarm_id == legacy_id) {
                self.entries.push(OwnerSlotEntry {
                    swarm_id: legacy_id,
                    reserved_at: fallback_ts,
                    token: None,
                    admitted: true,
                });
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoreError {
    AlreadyExists,
    NotFound,
    Conflict,
    CapacityExceeded,
    TooLarge,
    Corrupt,
    Api,
}

impl SwarmRecord {
    pub(crate) fn secret_name(swarm_id: &str) -> String {
        format!("buzz-swarm-{swarm_id}")
    }

    pub(crate) fn owner_label(owner: PublicKey) -> String {
        owner.to_hex()[..32].to_owned()
    }

    pub(crate) fn owner_index_secret_name(owner: PublicKey) -> String {
        format!("buzz-swarm-owner-{}", Self::owner_label(owner))
    }

    pub(crate) fn has_pending_stops(&self) -> bool {
        self.workers.iter().any(|w| w.stop_requested)
    }

    pub(crate) fn has_pending_each_notices(&self) -> bool {
        self.parent_thread_root.is_some()
            && self.notify_mode == NotifyMode::Each
            && self
                .workers
                .iter()
                .any(|w| w.state.is_terminal() && !w.stop_requested && !w.each_notified)
    }

    /// Recompute [`Self::state`] from the current worker states and pending
    /// stop intent. A swarm stays `Active` while any worker is non-terminal OR
    /// still has an unconfirmed `stop_requested` fence.
    pub(crate) fn refresh_state(&mut self, now: u64) {
        if self
            .workers
            .iter()
            .any(|w| !w.state.is_terminal() || w.stop_requested)
        {
            self.state = SwarmState::Active;
        } else if self
            .workers
            .iter()
            .all(|w| w.state == WorkerState::Cancelled)
        {
            self.state = SwarmState::Cancelled;
        } else if self
            .workers
            .iter()
            .any(|w| matches!(w.state, WorkerState::Failed | WorkerState::Cancelled))
        {
            self.state = SwarmState::PartialFailed;
        } else {
            self.state = SwarmState::Completed;
        }
        self.updated_at = now;
    }

    fn detail_json_with_limits(
        &self,
        max_excerpt_chars: Option<usize>,
        include_owned_paths: bool,
    ) -> Value {
        let workers: Vec<Value> = self
            .workers
            .iter()
            .map(|w| {
                let excerpt = w
                    .summary_excerpt
                    .as_deref()
                    .and_then(|text| match max_excerpt_chars {
                        None => Some(text.to_owned()),
                        Some(0) => None,
                        Some(limit) => Some(text.chars().take(limit).collect()),
                    });
                let owned_paths: &[String] = if include_owned_paths {
                    &w.owned_paths
                } else {
                    &[]
                };
                json!({
                    "roster_name": w.roster_name,
                    "agent_pubkey": w.agent_pubkey.to_hex(),
                    "thread_root": w.thread_root,
                    "role": w.role,
                    "owned_paths": owned_paths,
                    "link": format!("buzz://message?channel={}&id={}", self.channel_id, w.thread_root),
                    "state": w.state,
                    "attempts": w.attempts,
                    "stop_requested": w.stop_requested,
                    "sandbox_name": w.sandbox_name,
                    "generation": w.generation,
                    "pod_uid": w.pod_uid,
                    "last_error_code": w.last_error_code,
                    "completion_event_id": w.completion_event_id,
                    "summary_excerpt": excerpt,
                    "started_at": w.started_at,
                    "finished_at": w.finished_at,
                })
            })
            .collect();
        let mut detail = json!({
            "swarm_id": self.swarm_id,
            "channel_id": self.channel_id,
            "parent_thread_root": self.parent_thread_root,
            "title": self.title,
            "state": self.state,
            "cancel_requested": self.cancel_requested,
            "max_concurrency": self.max_concurrency,
            "notify_mode": self.notify_mode,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "parent_summary_event_id": self.parent_summary_event_id,
            "workers": workers,
        });
        if !include_owned_paths {
            detail["owned_paths_truncated"] = json!(true);
        }
        detail
    }

    /// Projected serialized size of the **untruncated**
    /// `{"ok":true,"swarm":...}` detail reply including worst-case
    /// post-admission runtime metadata growth for every currently unpopulated
    /// optional worker field (240 4-byte UTF-8 summary excerpt, completion
    /// event ID, sandbox/generation/pod IDs, error code, and timestamps).
    pub(crate) fn projected_detail_response_bytes(&self) -> usize {
        const SUMMARY_RESERVE: usize = 1_000;
        const COMPLETION_ID_RESERVE: usize = 66;
        const SANDBOX_NAME_RESERVE: usize = 48;
        const GENERATION_RESERVE: usize = 48;
        const POD_UID_RESERVE: usize = 40;
        const ERROR_CODE_RESERVE: usize = 48;
        const TIMESTAMP_RESERVE: usize = 12;

        let full = self.detail_json_with_limits(None, true);
        let current = serde_json::to_vec(&json!({"ok": true, "swarm": full}))
            .map_or(usize::MAX, |bytes| bytes.len());
        let reserve: usize = self
            .workers
            .iter()
            .map(|w| {
                usize::from(w.summary_excerpt.is_none()) * SUMMARY_RESERVE
                    + usize::from(w.completion_event_id.is_none()) * COMPLETION_ID_RESERVE
                    + usize::from(w.sandbox_name.is_none()) * SANDBOX_NAME_RESERVE
                    + usize::from(w.generation.is_none()) * GENERATION_RESERVE
                    + usize::from(w.pod_uid.is_none()) * POD_UID_RESERVE
                    + usize::from(w.last_error_code.is_none()) * ERROR_CODE_RESERVE
                    + usize::from(w.started_at.is_none()) * TIMESTAMP_RESERVE
                    + usize::from(w.finished_at.is_none()) * TIMESTAMP_RESERVE
            })
            .sum();
        current.saturating_add(reserve)
    }

    /// Public JSON view returned by `Create`, `AddWorkers`, `Status`, `Cancel`.
    ///
    /// Guarantees the resulting `{"ok":true,"swarm":...}` reply fits within
    /// [`MAX_DETAIL_RESPONSE_BYTES`] by trimming `summary_excerpt` (and, as a
    /// last-resort fallback for legacy oversized records, omitting
    /// `owned_paths` with `owned_paths_truncated: true`) rather than returning
    /// an unreadable oversized payload.
    pub(crate) fn to_detail_json(&self) -> Value {
        for (limit, include_paths) in [(None, true), (Some(80), true), (Some(0), true)] {
            let detail = self.detail_json_with_limits(limit, include_paths);
            if serde_json::to_vec(&json!({"ok": true, "swarm": &detail}))
                .is_ok_and(|bytes| bytes.len() <= MAX_DETAIL_RESPONSE_BYTES)
            {
                return detail;
            }
        }
        self.detail_json_with_limits(Some(0), false)
    }

    /// Compact JSON summary returned by `List`.
    pub(crate) fn to_list_json(&self) -> Value {
        let mut counts = BTreeMap::<&'static str, usize>::new();
        for worker in &self.workers {
            let key = match worker.state {
                WorkerState::Queued => "queued",
                WorkerState::Launching => "launching",
                WorkerState::Running => "running",
                WorkerState::Completed => "completed",
                WorkerState::Failed => "failed",
                WorkerState::Cancelled => "cancelled",
            };
            *counts.entry(key).or_default() += 1;
        }
        json!({
            "swarm_id": self.swarm_id,
            "channel_id": self.channel_id,
            "parent_thread_root": self.parent_thread_root,
            "title": self.title,
            "state": self.state,
            "cancel_requested": self.cancel_requested,
            "worker_count": self.workers.len(),
            "counts": counts,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

pub(crate) struct StoredSwarm {
    pub record: SwarmRecord,
    pub secret: Secret,
}

fn parse_secret(secret: Secret) -> Result<StoredSwarm, StoreError> {
    let valid_label = secret
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(LABEL_SWARM))
        .map(String::as_str)
        == Some(LABEL_VALUE_V1);
    if !valid_label {
        return Err(StoreError::Corrupt);
    }
    let bytes = &secret
        .data
        .as_ref()
        .and_then(|d| d.get(DATA_KEY))
        .ok_or(StoreError::Corrupt)?
        .0;
    if bytes.len() > MAX_SECRET_BYTES {
        return Err(StoreError::TooLarge);
    }
    let record: SwarmRecord = serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
    if record.version != 1 {
        return Err(StoreError::Corrupt);
    }
    Ok(StoredSwarm { record, secret })
}

fn serialize_into(secret: &mut Secret, record: &SwarmRecord) -> Result<(), StoreError> {
    let json = serde_json::to_string(record).map_err(|_| StoreError::Corrupt)?;
    if json.len() > MAX_SECRET_BYTES {
        return Err(StoreError::TooLarge);
    }
    let labels = secret.metadata.labels.get_or_insert_with(BTreeMap::new);
    labels.insert(LABEL_SWARM.into(), LABEL_VALUE_V1.into());
    labels.insert(
        LABEL_SWARM_OWNER.into(),
        SwarmRecord::owner_label(record.owner),
    );
    labels.insert(LABEL_SWARM_STATE.into(), record.state.label_value().into());
    secret.data = None;
    secret.string_data = Some(BTreeMap::from([(DATA_KEY.into(), json)]));
    Ok(())
}

fn is_reason(err: &kube::Error, reason: &str) -> bool {
    matches!(err, kube::Error::Api(status) if status.reason == reason)
}

pub(crate) async fn get(
    client: &kube::Client,
    namespace: &str,
    swarm_id: &str,
) -> Result<Option<StoredSwarm>, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::secret_name(swarm_id);
    match api.get_opt(&name).await {
        Ok(Some(secret)) => parse_secret(secret).map(Some),
        Ok(None) => Ok(None),
        Err(_) => Err(StoreError::Api),
    }
}

pub(crate) async fn create(
    client: &kube::Client,
    namespace: &str,
    record: &SwarmRecord,
) -> Result<StoredSwarm, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let mut secret = Secret {
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    secret.metadata.name = Some(SwarmRecord::secret_name(&record.swarm_id));
    secret.metadata.namespace = Some(namespace.to_owned());
    serialize_into(&mut secret, record)?;
    match api.create(&PostParams::default(), &secret).await {
        Ok(created) => Ok(StoredSwarm {
            record: record.clone(),
            secret: created,
        }),
        Err(err) if is_reason(&err, "AlreadyExists") => Err(StoreError::AlreadyExists),
        Err(_) => Err(StoreError::Api),
    }
}

pub(crate) async fn replace(
    client: &kube::Client,
    namespace: &str,
    mut stored: StoredSwarm,
) -> Result<StoredSwarm, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::secret_name(&stored.record.swarm_id);
    serialize_into(&mut stored.secret, &stored.record)?;
    match api
        .replace(&name, &PostParams::default(), &stored.secret)
        .await
    {
        Ok(updated) => Ok(StoredSwarm {
            record: stored.record,
            secret: updated,
        }),
        Err(err) if is_reason(&err, "Conflict") => Err(StoreError::Conflict),
        Err(err) if is_reason(&err, "NotFound") => Err(StoreError::NotFound),
        Err(_) => Err(StoreError::Api),
    }
}

/// CAS update loop: loads the current record, applies `mutate`, and persists
/// with `resourceVersion` fencing. Returns `(record, true)` only when `mutate`
/// returned `Ok(true)` and the replace committed; returns `(record, false)` on
/// a no-op so callers can distinguish a won CAS from a losing claimant.
pub(crate) async fn update_cas<F>(
    client: &kube::Client,
    namespace: &str,
    swarm_id: &str,
    mut mutate: F,
) -> Result<(SwarmRecord, bool), StoreError>
where
    F: FnMut(&mut SwarmRecord) -> Result<bool, StoreError>,
{
    for _ in 0..MAX_CAS_RETRIES {
        let mut stored = get(client, namespace, swarm_id)
            .await?
            .ok_or(StoreError::NotFound)?;
        let changed = mutate(&mut stored.record)?;
        if !changed {
            return Ok((stored.record, false));
        }
        match replace(client, namespace, stored).await {
            Ok(updated) => return Ok((updated.record, true)),
            Err(StoreError::Conflict) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(StoreError::Conflict)
}

/// Atomically reserve one pending active-swarm slot for `owner` via CAS on the
/// per-owner index Secret `buzz-swarm-owner-<owner_prefix>`.
///
/// The slot starts in `admitted = false` with a unique `token` and must be
/// promoted to `admitted = true` via [`commit_owner_slot`] (a second CAS write)
/// after `store::create` writes the unpublished (`admitted = false`) swarm
/// Secret. Because both eviction and admission mutate the same owner-index
/// Secret under `resourceVersion` CAS, strictly one competing creator can win
/// the last available slot even across arbitrary pauses past lease expiry.
pub(crate) async fn reserve_owner_slot(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
    max_active: usize,
) -> Result<SlotReservation, StoreError> {
    reserve_owner_slot_with_hook(client, namespace, owner, swarm_id, max_active, || {
        Box::pin(async {})
    })
    .await
}

/// Test-hookable implementation of [`reserve_owner_slot`]; `before_write` runs
/// strictly between reading/pruning expired entries and executing the CAS
/// `replace`/`create` on the owner-index Secret so tests can deterministically
/// interleave an eviction with a creator's commit.
pub(crate) async fn reserve_owner_slot_with_hook<F>(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
    max_active: usize,
    mut before_write: F,
) -> Result<SlotReservation, StoreError>
where
    F: FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
{
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    for _ in 0..MAX_CAS_RETRIES {
        let now = Timestamp::now().as_secs();
        let existing = api.get_opt(&name).await.map_err(|_| StoreError::Api)?;
        let (mut index, mut secret, is_new) = match existing {
            Some(secret) => {
                let bytes = &secret
                    .data
                    .as_ref()
                    .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
                    .ok_or(StoreError::Corrupt)?
                    .0;
                let mut idx: OwnerSlotIndex =
                    serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
                if idx.version != 1 || idx.owner != owner {
                    return Err(StoreError::Corrupt);
                }
                idx.normalized_entries(now);
                (idx, secret, false)
            }
            None => {
                // Seed from any pre-existing admitted active swarms (upgrade path).
                let entries: Vec<OwnerSlotEntry> = list(client, namespace, Some(owner), true)
                    .await?
                    .into_iter()
                    .filter(|s| s.record.admitted)
                    .map(|s| OwnerSlotEntry {
                        swarm_id: s.record.swarm_id,
                        reserved_at: s.record.created_at,
                        token: None,
                        admitted: true,
                    })
                    .collect();
                let mut secret = Secret {
                    type_: Some("Opaque".into()),
                    ..Default::default()
                };
                secret.metadata.name = Some(name.clone());
                secret.metadata.namespace = Some(namespace.to_owned());
                (
                    OwnerSlotIndex {
                        version: 1,
                        owner,
                        entries,
                        active_swarm_ids: Vec::new(),
                    },
                    secret,
                    true,
                )
            }
        };

        if let Some(existing_entry) = index.entries.iter().find(|e| e.swarm_id == swarm_id) {
            if let Some(token) = existing_entry.token.clone() {
                return Ok(SlotReservation {
                    token,
                    reserved_at: existing_entry.reserved_at,
                });
            }
            // Already admitted without a pending token (legacy/replay).
            return Ok(SlotReservation {
                token: String::new(),
                reserved_at: existing_entry.reserved_at,
            });
        }

        // If at or above capacity, prune only:
        // - admitted entries whose swarm Secret is confirmed terminal (no pending stops) or deleted;
        // - pending (unadmitted) entries whose reservation lease has expired.
        // Live pending reservations are NEVER evicted.
        if index.entries.len() >= max_active {
            let mut still_active = Vec::with_capacity(index.entries.len());
            for entry in &index.entries {
                if entry.admitted {
                    match get(client, namespace, &entry.swarm_id).await? {
                        Some(stored)
                            if !stored.record.state.is_terminal()
                                || stored.record.has_pending_stops() =>
                        {
                            still_active.push(entry.clone());
                        }
                        _ => {}
                    }
                } else if now.saturating_sub(entry.reserved_at) < SLOT_RESERVATION_LEASE_SECS {
                    still_active.push(entry.clone());
                }
            }
            index.entries = still_active;
        }

        if index.entries.len() >= max_active {
            return Err(StoreError::CapacityExceeded);
        }

        let token = uuid::Uuid::new_v4().to_string();
        index.entries.push(OwnerSlotEntry {
            swarm_id: swarm_id.to_owned(),
            reserved_at: now,
            token: Some(token.clone()),
            admitted: false,
        });
        let json = serde_json::to_string(&index).map_err(|_| StoreError::Corrupt)?;
        let labels = secret.metadata.labels.get_or_insert_with(BTreeMap::new);
        labels.insert(LABEL_OWNER_INDEX.into(), LABEL_VALUE_V1.into());
        labels.insert(LABEL_SWARM_OWNER.into(), SwarmRecord::owner_label(owner));
        secret.data = None;
        secret.string_data = Some(BTreeMap::from([(OWNER_INDEX_DATA_KEY.into(), json)]));

        before_write().await;

        let result = if is_new {
            api.create(&PostParams::default(), &secret).await
        } else {
            api.replace(&name, &PostParams::default(), &secret).await
        };
        match result {
            Ok(_) => {
                return Ok(SlotReservation {
                    token,
                    reserved_at: now,
                });
            }
            Err(err) if is_reason(&err, "AlreadyExists") || is_reason(&err, "Conflict") => continue,
            Err(_) => return Err(StoreError::Api),
        }
    }
    Err(StoreError::Conflict)
}

/// Linearizable phase-2 publication write: promotes `(swarm_id, token)` from
/// `admitted = false` to `admitted = true` via `resourceVersion`-checked CAS
/// on the owner-index Secret.
///
/// Returns `Ok(true)` iff this reservation won the CAS write (advancing the
/// index `resourceVersion` so any concurrent reader attempting eviction fails
/// with `409 Conflict`). Returns `Ok(false)` if the pending reservation was
/// already evicted after lease expiry.
pub(crate) async fn commit_owner_slot(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
    token: &str,
) -> Result<bool, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    for _ in 0..MAX_CAS_RETRIES {
        let Some(mut secret) = api.get_opt(&name).await.map_err(|_| StoreError::Api)? else {
            return Ok(false);
        };
        let bytes = &secret
            .data
            .as_ref()
            .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
            .ok_or(StoreError::Corrupt)?
            .0;
        let mut index: OwnerSlotIndex =
            serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
        index.normalized_entries(0);
        let Some(entry) = index
            .entries
            .iter_mut()
            .find(|e| e.swarm_id == swarm_id && (e.admitted || e.token.as_deref() == Some(token)))
        else {
            return Ok(false);
        };
        if entry.admitted {
            return Ok(true);
        }
        entry.admitted = true;
        let json = serde_json::to_string(&index).map_err(|_| StoreError::Corrupt)?;
        secret.data = None;
        secret.string_data = Some(BTreeMap::from([(OWNER_INDEX_DATA_KEY.into(), json)]));
        match api.replace(&name, &PostParams::default(), &secret).await {
            Ok(_) => return Ok(true),
            Err(err) if is_reason(&err, "Conflict") => continue,
            Err(_) => return Err(StoreError::Api),
        }
    }
    Err(StoreError::Conflict)
}

/// Check whether `swarm_id` holds an **admitted** slot in `owner`'s capacity index.
pub(crate) async fn is_owner_slot_admitted(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
) -> Result<bool, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    let Some(secret) = api.get_opt(&name).await.map_err(|_| StoreError::Api)? else {
        return Ok(false);
    };
    let bytes = &secret
        .data
        .as_ref()
        .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
        .ok_or(StoreError::Corrupt)?
        .0;
    let mut index: OwnerSlotIndex =
        serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
    index.normalized_entries(0);
    Ok(index
        .entries
        .iter()
        .any(|e| e.swarm_id == swarm_id && e.admitted))
}

/// Check whether `swarm_id` currently appears (pending or admitted) in `owner`'s index.
#[cfg(test)]
pub(crate) async fn is_owner_slot_held(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
) -> Result<bool, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    let Some(secret) = api.get_opt(&name).await.map_err(|_| StoreError::Api)? else {
        return Ok(false);
    };
    let bytes = &secret
        .data
        .as_ref()
        .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
        .ok_or(StoreError::Corrupt)?
        .0;
    let mut index: OwnerSlotIndex =
        serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
    index.normalized_entries(0);
    Ok(index.entries.iter().any(|e| e.swarm_id == swarm_id))
}

/// Atomically retire an expired **pending** (`admitted == false`) reservation
/// for `swarm_id` on the owner-index Secret via `resourceVersion` CAS.
///
/// Returns `Ok(true)` ONLY if the entry was absent or confirmed pending +
/// expired and removed by this CAS write (so a racing creator's
/// `commit_owner_slot` will see its token gone and fail closed). Returns
/// `Ok(false)` if the slot was already admitted or is still within its lease.
pub(crate) async fn retire_expired_pending_slot(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    for _ in 0..MAX_CAS_RETRIES {
        let Some(mut secret) = api.get_opt(&name).await.map_err(|_| StoreError::Api)? else {
            return Ok(true);
        };
        let bytes = &secret
            .data
            .as_ref()
            .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
            .ok_or(StoreError::Corrupt)?
            .0;
        let mut index: OwnerSlotIndex =
            serde_json::from_slice(bytes).map_err(|_| StoreError::Corrupt)?;
        index.normalized_entries(0);
        let Some(pos) = index.entries.iter().position(|e| e.swarm_id == swarm_id) else {
            return Ok(true);
        };
        let entry = &index.entries[pos];
        if entry.admitted || now.saturating_sub(entry.reserved_at) < SLOT_RESERVATION_LEASE_SECS {
            return Ok(false);
        }
        index.entries.remove(pos);
        let json = serde_json::to_string(&index).map_err(|_| StoreError::Corrupt)?;
        secret.data = None;
        secret.string_data = Some(BTreeMap::from([(OWNER_INDEX_DATA_KEY.into(), json)]));
        match api.replace(&name, &PostParams::default(), &secret).await {
            Ok(_) => return Ok(true),
            Err(err) if is_reason(&err, "Conflict") => continue,
            Err(_) => return Err(StoreError::Api),
        }
    }
    Err(StoreError::Conflict)
}

/// Delete an unpublished swarm Secret fenced by its exact observed
/// `uid` and `resourceVersion` preconditions so a Secret promoted to
/// `admitted = true` after observation is NEVER deleted.
pub(crate) async fn delete_swarm_secret_preconditioned(
    client: &kube::Client,
    namespace: &str,
    swarm_id: &str,
    uid: Option<String>,
    resource_version: Option<String>,
) -> bool {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let params = DeleteParams {
        preconditions: Some(Preconditions {
            uid,
            resource_version,
        }),
        ..Default::default()
    };
    api.delete(&SwarmRecord::secret_name(swarm_id), &params)
        .await
        .is_ok()
}

/// Best-effort CAS removal of a finished or rolled-back `swarm_id` from the
/// owner's active slot index Secret.
pub(crate) async fn release_owner_slot(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    swarm_id: &str,
) {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = SwarmRecord::owner_index_secret_name(owner);
    for _ in 0..MAX_CAS_RETRIES {
        let Ok(Some(mut secret)) = api.get_opt(&name).await else {
            return;
        };
        let Some(bytes) = secret
            .data
            .as_ref()
            .and_then(|d| d.get(OWNER_INDEX_DATA_KEY))
            .map(|b| &b.0)
        else {
            return;
        };
        let Ok(mut index) = serde_json::from_slice::<OwnerSlotIndex>(bytes) else {
            return;
        };
        index.normalized_entries(0);
        let before = index.entries.len();
        index.entries.retain(|e| e.swarm_id != swarm_id);
        if index.entries.len() == before {
            return;
        }
        let Ok(json) = serde_json::to_string(&index) else {
            return;
        };
        secret.data = None;
        secret.string_data = Some(BTreeMap::from([(OWNER_INDEX_DATA_KEY.into(), json)]));
        match api.replace(&name, &PostParams::default(), &secret).await {
            Ok(_) => return,
            Err(err) if is_reason(&err, "Conflict") => continue,
            Err(_) => return,
        }
    }
}

pub(crate) async fn list(
    client: &kube::Client,
    namespace: &str,
    owner: Option<PublicKey>,
    active_only: bool,
) -> Result<Vec<StoredSwarm>, StoreError> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let mut parts = vec![format!("{LABEL_SWARM}={LABEL_VALUE_V1}")];
    if let Some(owner) = owner {
        parts.push(format!(
            "{LABEL_SWARM_OWNER}={}",
            SwarmRecord::owner_label(owner)
        ));
    }
    if active_only {
        parts.push(format!("{LABEL_SWARM_STATE}=active"));
    }
    let selector = parts.join(",");
    let secrets = api
        .list(&ListParams::default().labels(&selector))
        .await
        .map_err(|_| StoreError::Api)?;
    let mut out = Vec::new();
    for secret in secrets.items {
        match parse_secret(secret) {
            Ok(stored) => {
                if owner.is_none_or(|o| stored.record.owner == o) {
                    out.push(stored);
                }
            }
            Err(_) => {
                tracing::warn!(namespace, "skipping unreadable swarm secret");
            }
        }
    }
    out.sort_by(|a, b| {
        b.record
            .created_at
            .cmp(&a.record.created_at)
            .then_with(|| a.record.swarm_id.cmp(&b.record.swarm_id))
    });
    Ok(out)
}

/// Prune terminal swarm Secrets older than [`TERMINAL_RETENTION_SECS`].
pub(crate) async fn prune_expired(client: &kube::Client, namespace: &str) {
    let now = Timestamp::now().as_secs();
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let selector = format!("{LABEL_SWARM}={LABEL_VALUE_V1},{LABEL_SWARM_STATE}=terminal");
    let Ok(secrets) = api.list(&ListParams::default().labels(&selector)).await else {
        return;
    };
    for secret in secrets.items {
        let name = secret.metadata.name.clone();
        let Ok(stored) = parse_secret(secret) else {
            continue;
        };
        if stored.record.state.is_terminal()
            && !stored.record.has_pending_stops()
            && now.saturating_sub(stored.record.updated_at) > TERMINAL_RETENTION_SECS
        {
            if let Some(name) = name {
                let _ = api.delete(&name, &DeleteParams::default()).await;
            }
        }
    }
}
