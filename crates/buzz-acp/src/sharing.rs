//! Fresh shared-task admission. The manager owns authorization and its durable
//! budget. A retry uses a new transport request ID, so its response cache cannot
//! preserve an approval after revocation; the task receipt remains idempotent.

use buzz_sdk::sharing::attribution::{Attribution, Kind as AttributionKind};
use buzz_session_control::{build_request, open_reply, Op, Request, Status, KIND};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) mod completion;
mod notices;
mod wake_receipts;

pub(crate) use wake_receipts::{
    claim_holder, claim_return, open_returns, sync_directory, ReturnClaim,
};

#[cfg(test)]
mod tests;

/// Admission transport failure. It propagates to the task owner for recovery.
#[derive(Debug, thiserror::Error)]
#[error("temporary authorization lookup or transport failure; permission has not been determined; retry or recover this task")]
pub struct Error;

/// A verified manager admission, or a permanent refusal safe to show the user.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Allowed(PublicKey),
    Refused(String),
}

/// Maximum number of attributed trigger records cached in memory in addition to
/// TTL pruning.
const MAX_ATTRIBUTIONS: usize = wake_receipts::MAX_RECEIPTS;

/// Coupled in-flight and carried wake tracking protected by a single mutex so
/// transitions between the two sets are atomic and cannot leak keys on carry.
#[derive(Default)]
struct WakeState {
    /// Wakes this process reserved whose prompt outcome is not known yet.
    /// A replay of one of these is still in delivery, not ambiguous.
    in_flight: BTreeSet<String>,
    /// Wakes whose prompt the harness cancelled itself and requeued, keyed to
    /// their expiry. The continuation turn takes over the reservation.
    carried: BTreeMap<String, u64>,
}

/// Agent credentials used only for encrypted requests and signed channel replies.
/// Deliberately has no Debug implementation.
#[derive(Clone)]
pub struct Client {
    keys: Keys,
    auth: String,
    relay: String,
    manager: PublicKey,
    /// A routed account may receive only the attested owner's verified chain.
    handoff_owner: Option<PublicKey>,
    scope: buzz_sdk::sharing::task::Scope,
    rest: crate::relay::RestClient,
    outbox: Arc<Mutex<notices::Outbox>>,
    /// Immutable path to the durable wake-receipts file, kept outside `outbox`
    /// so wake lookups, reservations, and acknowledgements never wait on outbox
    /// I/O or notice flushes.
    wake_receipt_path: PathBuf,
    /// Coupled in-flight and carried wake sets under a single lock.
    wake_state: Arc<Mutex<WakeState>>,
    /// What the manager committed for each admitted trigger, by event ID. The
    /// manager's journal is authoritative: a restart asks it again and gets
    /// the same requester without a second charge. Each entry is dropped
    /// when its trigger's budget expires (see [`WakeExpiry::Trigger`]) and
    /// additionally capped at [`MAX_ATTRIBUTIONS`].
    attributions: Arc<Mutex<BTreeMap<EventId, (Attribution, u64)>>>,
    /// Whether a turn runs in the bound thread, reported with each admission
    /// so the manager can classify a reply as a correction.
    turn_running: Arc<std::sync::atomic::AtomicBool>,
}

/// Whether a failed prompt is a provider refusal that happened before the
/// model accepted the turn: the adapter reports a rate limit or overload as
/// a structured internal error. The caller also requires that no model
/// activity arrived during the prompt ([`crate::acp::AcpClient::turn_started`]),
/// so a retry cannot repeat a tool call. Any other failure may have reached
/// the provider.
pub(crate) fn refused_before_acceptance(error: &crate::acp::AcpError) -> bool {
    let crate::acp::AcpError::AgentError {
        code: -32603, data, ..
    } = error
    else {
        return false;
    };
    let field = |key: &str| {
        data.as_ref()
            .and_then(|data| data.get(key))
            .and_then(serde_json::Value::as_str)
    };
    matches!(field("errorKind"), Some("rate_limit" | "overloaded"))
        || field("codexErrorInfo") == Some("serverOverloaded")
}

/// Where a delivery key's expiry comes from.
enum WakeExpiry {
    /// A completion lives as long as its original request's budget.
    Request(EventId),
    /// An attributed trigger lives as long as its own budget, which starts
    /// at its signed creation time.
    Trigger(u64),
}

/// One wake that `prepare_wakes` kept for the next dispatch.
pub(crate) struct PreparedWake {
    key: String,
    expires: u64,
    /// The continuation of a cancelled dispatch: already reserved, so the
    /// next dispatch takes over that reservation instead of reserving again.
    carried: bool,
}

/// Reserved wake keys for one dispatch. Dropping the hold without
/// acknowledgement leaves the durable receipt unacknowledged, so a later
/// replay reports an unknown outcome instead of waking the agent again.
pub(crate) struct WakeHold {
    wakes: Vec<(String, u64)>,
    state: Arc<Mutex<WakeState>>,
}

impl WakeHold {
    /// Keep the reservation for the requeued batch of a prompt the harness
    /// cancelled itself. It delivered the prompt and chose to re-present it,
    /// so the outcome is not ambiguous and the continuation turn acknowledges
    /// it. A carry that no turn takes over lapses when the wake expires.
    pub(crate) fn carry(mut self) {
        let now = Timestamp::now().as_secs();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.carried.retain(|_, expires| now < *expires);
        for (key, expires) in self.wakes.drain(..) {
            state.in_flight.remove(&key);
            if now < expires {
                state.carried.insert(key, expires);
            }
        }
    }
}

impl Drop for WakeHold {
    fn drop(&mut self) {
        if self.wakes.is_empty() {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, _) in &self.wakes {
            state.in_flight.remove(key);
        }
    }
}

/// Wakes from the sender of `key` that hold a durable receipt or wait in the
/// queue. A key in both is counted once.
fn sender_wakes(key: &str, receipts: &BTreeSet<String>, admitted: &BTreeMap<String, u64>) -> usize {
    receipts.len()
        + wake_receipts::same_sender(admitted, key)
            .filter(|queued| !receipts.contains(*queued))
            .count()
}

impl Client {
    pub(crate) fn from_config(
        config: &crate::config::Config,
        rest: &crate::relay::RestClient,
    ) -> Result<Option<Self>, Error> {
        Self::with_env(config, rest, |name| std::env::var(name).ok())
    }

    fn with_env(
        config: &crate::config::Config,
        rest: &crate::relay::RestClient,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, Error> {
        use crate::config::{BoundSession, RespondTo};
        let (manager, handoff_owner) = if let Some(manager) = config.sharing_manager {
            (manager, None)
        } else {
            // Routed accounts deliberately lack a general sharing manager.
            // Use the ordinary parent Pod's manager only for owner handoffs.
            if !config.account_continuation
                || config.deny_only
                || config.swarm_context.is_some()
                || config.respond_to != RespondTo::Owner
                || !matches!(config.bound_session, Some(BoundSession::Thread { .. }))
                || lookup(crate::job_env::SCOPE).is_some()
                || lookup("BUZZ_CODER_SECRET").is_none_or(|s| s.is_empty())
            {
                return Ok(None);
            }
            let Some(manager) = lookup("BUZZ_CODER_MANAGER") else {
                return Ok(None);
            };
            let owner = buzz_sdk::nip_oa::verify_auth_tag(
                rest.auth_tag_json.as_deref().ok_or(Error)?,
                &config.keys.public_key(),
            )
            .map_err(|_| Error)?;
            (
                PublicKey::from_hex(&manager).map_err(|_| Error)?,
                Some(owner),
            )
        };
        let auth = rest.auth_tag_json.clone().ok_or(Error)?;
        let crate::config::BoundSession::Thread {
            channel_id,
            thread_root,
        } = config.bound_session.as_ref().ok_or(Error)?
        else {
            return Err(Error);
        };
        let scope = buzz_sdk::sharing::task::Scope {
            channel: *channel_id,
            root: nostr::EventId::from_hex(thread_root).map_err(|_| Error)?,
        };
        let base = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .ok_or(Error)?;
        let directory = base
            .join(".buzz/shared-failures")
            .join(config.keys.public_key().to_hex())
            .join(scope.root.to_hex());
        let wake_receipt_path = notices::wake_receipt_path_for(&directory);
        Ok(Some(Self {
            keys: config.keys.clone(),
            auth,
            relay: config.relay_url.clone(),
            manager,
            handoff_owner,
            scope,
            rest: rest.clone(),
            outbox: Arc::new(Mutex::new(notices::Outbox::new(directory))),
            wake_receipt_path,
            wake_state: Arc::default(),
            attributions: Arc::default(),
            turn_running: Arc::default(),
        }))
    }

    /// Recognize a signed, in-scope event even after its launch proof expires.
    /// Status notices and recovery must still be able to finish an accepted
    /// turn. Only authorize() can admit work, using the current time.
    pub(crate) fn accepts(&self, event: &Event) -> bool {
        self.matches_task(event, event.created_at)
    }

    fn matches_task(&self, event: &Event, proof_time: Timestamp) -> bool {
        use buzz_sdk::sharing::task;
        let now = Timestamp::now().as_secs();
        if task::scope(event, self.keys.public_key(), now).ok() != Some(self.scope) {
            return false;
        }
        self.handoff_owner.is_none()
            || (matches!(task::origin(event), Ok(Some(_)))
                && matches!(
                    (
                        task::completion(event),
                        task::session_key(event, proof_time.as_secs())
                    ),
                    (Ok(None), Ok(Some(_))) | (Ok(Some(_)), Ok(None))
                ))
    }

    // Called only for an authenticated, request-bound manager approval. The
    // completion tag alone cannot establish that the journal accepted a return.
    fn approved(&self, trigger: &Event, response: &serde_json::Value) -> Result<Admission, Error> {
        if let Some(owner) = self.handoff_owner {
            if response["owner_handoff"] != true || response["human"] != owner.to_hex() {
                return Ok(Admission::Refused(
                    "a verified same-owner handoff is required".into(),
                ));
            }
        }
        let author = admitted_author(response, trigger)?;
        if let Some(attribution) = committed_attribution(response)? {
            self.remember(trigger, attribution);
        }
        Ok(Admission::Allowed(author))
    }

    /// Report whether a turn runs in the bound thread. The next admission
    /// carries it, so a reply that arrives during a turn is a correction.
    pub(crate) fn set_turn_running(&self, running: bool) {
        self.turn_running
            .store(running, std::sync::atomic::Ordering::Relaxed);
    }

    /// Keep what the manager committed for `trigger` until its budget
    /// expires, dropping entries whose budgets already have.
    fn remember(&self, trigger: &Event, attribution: Attribution) {
        let now = Timestamp::now().as_secs();
        let expires = trigger
            .created_at
            .as_secs()
            .saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS);
        let mut map = self
            .attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, (_, expires)| now < *expires);
        while !map.contains_key(&trigger.id) && map.len() >= MAX_ATTRIBUTIONS {
            let Some((&oldest_id, _)) = map.iter().min_by_key(|(_, (_, exp))| *exp) else {
                break;
            };
            map.remove(&oldest_id);
        }
        map.insert(trigger.id, (attribution, expires));
    }

    /// The attribution the manager committed for `event`, if it admitted it.
    pub(crate) fn attribution(&self, event: &Event) -> Option<Attribution> {
        self.attributions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&event.id)
            .map(|(attribution, _)| *attribution)
    }

    /// The delivery key and expiry source of a wake: a completion, or a
    /// trigger the manager admitted with an attribution. Both dedupe by the
    /// durable receipt. An attributed key is (requester, trigger, agent).
    fn wake_key(&self, event: &Event) -> Option<(String, WakeExpiry)> {
        use buzz_sdk::sharing::task;
        if !self.accepts(event) {
            return None;
        }
        if task::completion(event).ok().flatten().is_none() {
            let attribution = self.attribution(event)?;
            return Some((
                format!(
                    "{}/{}/{}",
                    attribution.requester,
                    event.id,
                    self.keys.public_key()
                ),
                WakeExpiry::Trigger(
                    event
                        .created_at
                        .as_secs()
                        .saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS),
                ),
            ));
        }
        let origin = task::origin(event).ok().flatten()?;
        Some((
            format!("{}/{}/{}", event.pubkey, origin.request, origin.parent),
            WakeExpiry::Request(origin.request),
        ))
    }

    /// Whether `event` is an attributed trigger rather than a completion.
    fn is_attributed(&self, event: &Event) -> bool {
        buzz_sdk::sharing::task::completion(event)
            .ok()
            .flatten()
            .is_none()
            && self.attribution(event).is_some()
    }

    async fn wake_expiry(&self, expiry: WakeExpiry) -> Result<u64, Error> {
        match expiry {
            WakeExpiry::Trigger(expires) => Ok(expires),
            WakeExpiry::Request(request) => Ok(self
                .event(request)
                .await?
                .created_at
                .as_secs()
                .saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS)),
        }
    }

    async fn prior_wake(&self, key: &str, now: u64) -> Result<wake_receipts::Lookup, Error> {
        let path = self.wake_receipt_path.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || wake_receipts::lookup(&path, &key, now))
            .await
            .map_err(|_| Error)?
    }

    fn is_in_flight(&self, key: &str) -> bool {
        let now = Timestamp::now().as_secs();
        let state = self
            .wake_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.in_flight.contains(key)
            || state.carried.get(key).is_some_and(|expires| now < *expires)
    }

    fn is_carried(&self, key: &str) -> bool {
        self.wake_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .carried
            .get(key)
            .is_some_and(|expires| Timestamp::now().as_secs() < *expires)
    }

    async fn refuse_expired(&self, event: &Event) {
        let _ = self
            .refuse(
                event,
                "the original task has expired. Ask a human to mention the agent again.",
            )
            .await;
    }

    /// Reject known or queued replay before the first in-flight effect.
    /// The durable receipt is authoritative: a replay of a wake whose
    /// dispatch ended without acknowledgement reports an unknown outcome,
    /// including when this same process made that dispatch.
    pub(crate) async fn admit_wake_ingress(
        &self,
        event: &Event,
        admitted: &mut BTreeMap<String, u64>,
    ) -> bool {
        let Some((key, request)) = self.wake_key(event) else {
            return true;
        };
        let Ok(expires) = self.wake_expiry(request).await else {
            let _ = self.refuse(event, "completion ancestry is unavailable. Reconcile the original task before retrying.").await;
            return false;
        };
        // Read the clock after the ancestry lookup, not before it.
        let now = Timestamp::now().as_secs();
        if expires <= now {
            self.refuse_expired(event).await;
            return false;
        }
        let prior = self.prior_wake(&key, now).await;
        admitted.retain(|_, expires| Timestamp::now().as_secs() < *expires);
        let Ok(prior) = prior else {
            self.refuse_unavailable_receipt(event).await;
            return false;
        };
        match prior.acknowledged {
            Some(true) => false,
            Some(false) if self.is_in_flight(&key) => false,
            Some(false) => {
                self.report_unknown_wake(event).await;
                false
            }
            None if admitted.contains_key(&key) => false,
            None if sender_wakes(&key, &prior.sender_keys, admitted)
                >= wake_receipts::MAX_RECEIPTS_PER_SENDER =>
            {
                let _ = self.refuse(event, "too many completions from this sender are pending. Wait for earlier ones to finish or expire before returning more.").await;
                false
            }
            None if admitted.len() < wake_receipts::MAX_RECEIPTS => {
                admitted.insert(key, expires);
                true
            }
            None => {
                self.refuse_unavailable_receipt(event).await;
                false
            }
        }
    }

    async fn refuse_unavailable_receipt(&self, event: &Event) {
        let _ = self.refuse(event, "completion receipt is unavailable. Reconcile the prior turn before requesting a fresh task.").await;
    }

    pub(crate) async fn report_unknown_wake(&self, event: &Event) {
        if self.wake_key(event).is_some() {
            let reason = if self.is_attributed(event) {
                "delivery of this request to the agent may have been interrupted, so it was not sent again. Check the thread, then ask again if it was not handled."
            } else {
                "completion delivery outcome is unknown. Check the prior recipient turn before requesting a fresh task."
            };
            let _ = self
                .notice(
                    event,
                    "unknown",
                    &format!("Could not accept this shared task: {reason}"),
                )
                .await;
        }
    }

    /// Filter duplicate/expired work before rendering the prompt. This step
    /// does not claim a dispatch, so prompt preparation can fail and retry.
    /// A wake that expired while it waited behind an active turn is refused
    /// to its sender rather than dropped silently. The requeued wake of a
    /// prompt the harness cancelled itself is kept as a carried wake.
    pub(crate) async fn prepare_wakes(
        &self,
        batch: &mut crate::queue::FlushBatch,
    ) -> Result<Vec<PreparedWake>, Error> {
        let mut wakes = BTreeMap::new();
        let mut keep = Vec::new();
        for entry in batch.events.iter().chain(&batch.cancelled_events) {
            let Some((key, request)) = self.wake_key(&entry.event) else {
                keep.push(true);
                continue;
            };
            let expiry = self.wake_expiry(request).await?;
            if wakes.contains_key(&key) {
                keep.push(false);
                continue;
            }
            if expiry <= Timestamp::now().as_secs() {
                self.refuse_expired(&entry.event).await;
                keep.push(false);
                continue;
            }
            let prior = self
                .prior_wake(&key, Timestamp::now().as_secs())
                .await?
                .acknowledged;
            let carried = prior == Some(false) && self.is_carried(&key);
            if prior == Some(false) && !carried {
                self.report_unknown_wake(&entry.event).await;
            }
            keep.push(prior.is_none() || carried);
            if prior.is_none() || carried {
                wakes.insert(key, (expiry, carried));
            }
        }
        let mut keep = keep.into_iter();
        batch.events.retain(|_| keep.next() == Some(true));
        batch.cancelled_events.retain(|_| keep.next() == Some(true));
        Ok(wakes
            .into_iter()
            .map(|(key, (expires, carried))| PreparedWake {
                key,
                expires,
                carried,
            })
            .collect())
    }

    /// Commit the wake receipts immediately before the prompt is sent. The
    /// clock is read again here because prompt preparation can take long
    /// enough for a prepared wake to expire. `None` means the reservation
    /// changed; the caller requeues and `prepare_wakes` reclassifies it.
    /// A carried wake is taken over without a second durable reservation.
    pub(crate) async fn reserve_wakes(
        &self,
        prepared: Vec<PreparedWake>,
    ) -> Result<Option<WakeHold>, Error> {
        let wakes: Vec<(String, u64)> = prepared
            .iter()
            .map(|wake| (wake.key.clone(), wake.expires))
            .collect();
        let fresh: Vec<(String, u64)> = prepared
            .into_iter()
            .filter(|wake| !wake.carried)
            .map(|wake| (wake.key, wake.expires))
            .collect();
        if !fresh.is_empty() {
            let path = self.wake_receipt_path.clone();
            let now = Timestamp::now().as_secs();
            let reserved =
                tokio::task::spawn_blocking(move || wake_receipts::reserve(&path, &fresh, now))
                    .await
                    .map_err(|_| Error)??;
            if !reserved {
                return Ok(None);
            }
        }
        // Transition in-flight and carried atomically under one lock so a
        // concurrent replay never observes a gap between them.
        {
            let mut state = self
                .wake_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (key, _) in &wakes {
                state.in_flight.insert(key.clone());
                state.carried.remove(key);
            }
        }
        Ok(Some(WakeHold {
            wakes,
            state: Arc::clone(&self.wake_state),
        }))
    }

    /// Record that the prompt carrying these wakes was accepted, then
    /// release the in-flight hold.
    pub(crate) async fn acknowledge_wakes(&self, hold: WakeHold) -> Result<(), Error> {
        if hold.wakes.is_empty() {
            return Ok(());
        }
        let path = self.wake_receipt_path.clone();
        let now = Timestamp::now().as_secs();
        let keys: Vec<String> = hold.wakes.iter().map(|(key, _)| key.clone()).collect();
        tokio::task::spawn_blocking(move || wake_receipts::acknowledge(&path, &keys, now))
            .await
            .map_err(|_| Error)?
    }

    /// Return a permanent refusal separately from a retryable transport failure.
    pub(crate) async fn authorize(&self, event: &Event) -> Result<Admission, Error> {
        if !self.matches_task(event, Timestamp::now()) {
            let reason = if self.handoff_owner.is_some() && self.accepts(event) {
                "the handoff session proof has expired"
            } else {
                "task is outside this bound conversation"
            };
            return Ok(Admission::Refused(reason.into()));
        }
        tokio::time::timeout(Duration::from_secs(50), self.exchange(event))
            .await
            .map_err(|_| Error)?
    }

    async fn exchange(&self, trigger: &Event) -> Result<Admission, Error> {
        let auth = buzz_sdk::nip_oa::parse_auth_tag(&self.auth).map_err(|_| Error)?;
        let request = Request::new(
            Op::Admit,
            uuid::Uuid::new_v4().to_string(),
            json!({"relay_url":self.relay,"trigger":trigger,
                "turn_running":self.turn_running.load(std::sync::atomic::Ordering::Relaxed)}),
        );
        let event = build_request(
            &self.keys,
            &self.manager,
            Some(&self.auth),
            &request,
            Timestamp::now(),
        )
        .map_err(|_| Error)?;
        let id = event.id;
        let mut connection =
            NostrWsConnection::connect_authenticated(&self.relay, &self.keys, Some(&auth))
                .await
                .map_err(|_| Error)?;
        connection.send_raw(&json!(["REQ","shared-reply",{"kinds":[KIND],"authors":[self.manager],"#p":[self.keys.public_key()],"#e":[id],"limit":0}])).await.map_err(|_|Error)?;
        let mut ready = false;
        for _ in 0..8 {
            match connection
                .next_event(Duration::from_secs(10))
                .await
                .map_err(|_| Error)?
            {
                RelayMessage::Eose { subscription_id } if subscription_id == "shared-reply" => {
                    ready = true;
                    break;
                }
                RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => return Err(Error),
                _ => {}
            }
        }
        if !ready {
            return Err(Error);
        }
        if !connection
            .send_event(event)
            .await
            .map_err(|_| Error)?
            .accepted
        {
            return Err(Error);
        }
        for _ in 0..32 {
            match connection
                .next_event(Duration::from_secs(45))
                .await
                .map_err(|_| Error)?
            {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id == "shared-reply" => {
                    let reply =
                        open_reply(&event, &self.keys, &self.manager, &id).map_err(|_| Error)?;
                    if reply.request_id != request.request_id {
                        return Err(Error);
                    }
                    if reply.status != Status::Done {
                        continue;
                    }
                    let response = reply.response.ok_or(Error)?;
                    if response["ok"] == true {
                        return self.approved(trigger, &response);
                    }
                    if response["code"] == "shared_task_retry" {
                        return Err(Error);
                    }
                    if response["code"] == "shared_handoff_duplicate" {
                        return Ok(Admission::Refused(DUPLICATE.into()));
                    }
                    let reason = response["error"]
                        .as_str()
                        .unwrap_or("task permission was refused");
                    return Ok(Admission::Refused(reason.chars().take(500).collect()));
                }
                RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => return Err(Error),
                _ => {}
            }
        }
        Err(Error)
    }

    pub(crate) async fn refuse(&self, trigger: &Event, reason: &str) -> Result<(), Error> {
        if reason == DUPLICATE {
            return self.notice(trigger, "unknown", DUPLICATE).await;
        }
        self.notice(
            trigger,
            "refused",
            &format!("Could not accept this shared task: {reason}"),
        )
        .await
    }

    pub(crate) async fn pickup(&self, trigger: &Event) -> Result<(), Error> {
        use buzz_sdk::sharing::task;
        if task::origin(trigger).ok().flatten().is_none()
            || task::completion(trigger).ok() != Some(None)
            || !self.accepts(trigger)
        {
            return Ok(());
        }
        self.notice(trigger, "picked_up", "Picked up this handoff for dispatch.")
            .await
    }

    async fn notice(&self, trigger: &Event, status: &str, text: &str) -> Result<(), Error> {
        if !self.accepts(trigger) {
            return Err(Error);
        }
        {
            let scope = buzz_sdk::sharing::task::scope(
                trigger,
                self.keys.public_key(),
                Timestamp::now().as_secs(),
            )
            .map_err(|_| Error)?;
            let tags = [
                vec!["h".into(), scope.channel.to_string()],
                vec!["e".into(), scope.root.to_hex(), "".into(), "root".into()],
                vec!["e".into(), trigger.id.to_hex(), "".into(), "reply".into()],
            ]
            .into_iter()
            .map(Tag::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Error)?;
            // No p tag: a refusal must not wake the handing-off agent in a loop.
            let notice = EventBuilder::new(Kind::Custom(9), text)
                .tags(tags)
                .tag(Tag::parse(["buzz-handoff-status", status]).map_err(|_| Error)?)
                .sign_with_keys(&self.keys)
                .map_err(|_| Error)?;
            // A pickup must never occupy the completion reservation.
            let key = if status == "picked_up" {
                notice.id
            } else {
                trigger.id
            };
            notices::reserve_blocking(&self.outbox, key, notice).await?;
        }
        self.flush_notice().await
    }

    pub(crate) async fn flush_notice(&self) -> Result<(), Error> {
        notices::flush(&self.outbox, self).await
    }

    pub(crate) fn start_notices(self: std::sync::Arc<Self>) -> NoticeWorker {
        NoticeWorker(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if self.flush_notice().await.is_err() {
                    tracing::error!(
                        "shared refusal journal needs repair; persisted notices retained"
                    );
                }
            }
        }))
    }
}

// Called only after authenticating the manager's encrypted, request-bound reply.
// Root tasks adopt the authorizing human; handoffs retain the sending agent.
fn admitted_author(response: &serde_json::Value, trigger: &Event) -> Result<PublicKey, Error> {
    if buzz_sdk::sharing::task::origin(trigger)
        .map_err(|_| Error)?
        .is_some()
    {
        return Ok(trigger.pubkey);
    }
    let Some(value) = response.get("human") else {
        return Ok(trigger.pubkey);
    };
    let text = value.as_str().ok_or(Error)?;
    let key = PublicKey::from_hex(text).map_err(|_| Error)?;
    if key.to_hex() != text {
        return Err(Error);
    }
    Ok(key)
}

/// The manager's committed attribution, or none from a manager that predates
/// it. A malformed one is an error: it is never guessed.
fn committed_attribution(response: &serde_json::Value) -> Result<Option<Attribution>, Error> {
    let Some(text) = response.get("requester") else {
        return Ok(None);
    };
    let text = text.as_str().ok_or(Error)?;
    let requester = PublicKey::from_hex(text).map_err(|_| Error)?;
    if requester.to_hex() != text {
        return Err(Error);
    }
    let kind = match response["kind"].as_str() {
        Some("start") => AttributionKind::Start,
        Some("request") => AttributionKind::Request,
        Some("correction") => AttributionKind::Correction,
        _ => return Err(Error),
    };
    Ok(Some(Attribution { requester, kind }))
}

impl Client {
    /// The prompt section that makes the agent's first reply name its
    /// requester, for the attributed human triggers in `events`.
    pub(crate) fn attribution_section<'a>(
        &self,
        events: impl IntoIterator<Item = &'a Event>,
    ) -> Option<String> {
        let mut lines = Vec::new();
        let mut requester = None;
        for event in events {
            let Some(attribution) = self.attribution(event) else {
                continue;
            };
            requester = Some(attribution.requester);
            if buzz_sdk::sharing::task::origin(event)
                .ok()
                .flatten()
                .is_none()
            {
                lines.push(format!(
                    "- {} ({}): event {}",
                    attribution.requester.to_hex(),
                    match attribution.kind {
                        AttributionKind::Start => "started this thread",
                        AttributionKind::Request => "made a new request",
                        AttributionKind::Correction => "sent a correction while you were working",
                    },
                    event.id.to_hex()
                ));
            }
        }
        let requester = requester?;
        (!lines.is_empty()).then(|| {
            format!(
                "<requester-attribution>\n{}\nYour first reply to this turn must start with the line \"For @name\" (the requester's display name) and must tag the requester: pass `--mention {}` to `buzz messages send`. Do this once, in the first reply of the turn only.\n</requester-attribution>",
                lines.join("\n"),
                requester.to_hex()
            )
        })
    }
}

pub(crate) struct NoticeWorker(tokio::task::JoinHandle<()>);
impl Drop for NoticeWorker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep the duplicate outcome through the listener and dispatch refusal paths.
const DUPLICATE: &str =
    "This handoff was already admitted. Original pickup unknown. Check the thread.";
