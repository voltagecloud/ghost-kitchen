use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::provider;
use buzz_session_control::{ManagerError, RefusalCode, ReplyStatus};
use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::{Event, EventBuilder, Kind, Tag, Timestamp};
use serde_json::json;
use tokio::sync::Semaphore;

use super::journal::Journal;
use super::registry::Identity;
use super::trace::{Next, Skip, Source, Step, Trace};
use super::{Error, IO_TIMEOUT};
use crate::manager::Manager;
use crate::mobile_launch::{GatewayRequest, Start};

struct GatewayAuthors {
    keys: Vec<nostr::PublicKey>,
    relay: Option<nostr::PublicKey>,
}

pub(super) const UNCERTAIN: &str =
    "Agent startup could not be confirmed. Mention me again to retry.";
const PAGE: usize = 1000;
const MAX_PAGES: usize = 16;
/// Deadline for one launch attempt: the ordinary deploy and, in an ended
/// thread, the checkpoint recovery that follows it. The journal lease bounds
/// it (asserted below), so it is shorter than a recovery can take
/// ([`provider::RECOVERY_BUDGET_SECS`]: a Pod drain, then the binding and
/// startup waits). A slow restore ends the attempt as `launch_timeout`, which
/// is retried. The provider journals a recovery before it deletes the
/// tombstone, so a later attempt converges: its ordinary deploy reuses the
/// replacement the recovery created, or gets `recovery_interrupted` and
/// finishes the recovery from that journal. If the attempts run out first, the
/// reply asks for another mention, which converges the same way.
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
// The note above holds while one attempt cannot cover a whole recovery.
const _: () = assert!(TURN_TIMEOUT.as_secs() < provider::RECOVERY_BUDGET_SECS);
const RECYCLE_AFTER: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: u8 = 3;
/// How long after it was sent an agent's handoff or result waits for the
/// thread's session to finish ending, so that it can restore it. A handoff's
/// session proof expires after 300s, and the start needs some of that.
const RESTORE_WAIT_SECS: u64 = 240;
const RESTORE_RETRY_SECS: u64 = 10;
const MAX_EVENT_BYTES: usize = 60_000;

enum LaunchPermission {
    /// Deliverable; carries fresh gateway authority for the direct signer or
    /// the owner cryptographically proven by relay workflow provenance.
    Allowed(Option<GatewayRequest>),
    UnsupportedConversation,
    NoLongerRemote,
    GatewayNotMember,
}

// A worker must renew its fenced journal before its longest external effect
// can outlive the lease. IO includes delivery revalidation and result storage.
const _: () =
    assert!(super::journal::LEASE_SECONDS > TURN_TIMEOUT.as_secs() + 3 * IO_TIMEOUT.as_secs());

pub(super) async fn run(
    manager: Arc<Manager>,
    identity: Identity,
    holder: &str,
    activated: u64,
    permits: Arc<Semaphore>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        let acquired = tokio::time::timeout(
            IO_TIMEOUT,
            Journal::acquire(
                manager.cluster(),
                &identity,
                holder,
                activated.max(identity.registered_at),
            ),
        )
        .await;
        let result = match acquired {
            Ok(Ok(mut journal)) => session(&manager, &identity, &mut journal, &permits).await,
            Ok(Err(error)) => Err(error),
            Err(_) => Err(Error::Deadline),
        };
        match result {
            Ok(()) => delay = Duration::from_secs(1),
            Err(error) => {
                tracing::warn!(%error, agent = %identity.keys.public_key(), "mention listener interrupted; durable inbox retained");
                // Saturation and corrupt registrations require operator repair.
                // Discovery retries them at its bounded interval, never in a hot loop.
                if matches!(error, Error::Capacity | Error::Registration) {
                    return;
                }
                delay = (delay * 2).min(Duration::from_secs(60));
            }
        }
        tokio::time::sleep(delay).await;
    }
}

pub(super) async fn connect(identity: &Identity) -> Result<NostrWsConnection, Error> {
    tokio::time::timeout(
        IO_TIMEOUT,
        NostrWsConnection::connect_authenticated(
            &identity.relay,
            &identity.keys,
            Some(&identity.auth),
        ),
    )
    .await
    .map_err(|_| Error::Deadline)?
    .map_err(|_| Error::Relay)
}

async fn send(connection: &mut NostrWsConnection, value: serde_json::Value) -> Result<(), Error> {
    tokio::time::timeout(IO_TIMEOUT, connection.send_raw(&value))
        .await
        .map_err(|_| Error::Deadline)?
        .map_err(|_| Error::Relay)
}

/// Live delivery is installed before paged history. The cursor advances only
/// after every page reaches EOSE; a truncated second fails without skipping it.
pub(super) async fn session(
    manager: &Manager,
    identity: &Identity,
    journal: &mut Journal,
    permits: &Semaphore,
) -> Result<(), Error> {
    drain(manager, identity, journal, permits).await?;
    let mut connection = connect(identity).await?;
    let channels = super::channels::read(&mut connection, identity).await?;
    if channels.is_empty() {
        tokio::time::sleep(RECYCLE_AFTER).await;
        return Ok(());
    }
    // A delegation granted later is seen on the next bounded recycle; a
    // revocation is enforced again at launch, so this snapshot only widens
    // what is journaled, never what starts.
    let gateways: Vec<nostr::PublicKey> = super::gateways::read(&mut connection, identity)
        .await?
        .iter()
        .map(buzz_sdk::gateway::Live::gateway)
        .collect();
    let relay = if gateways.is_empty() {
        None
    } else {
        Some(
            crate::shared_tasks::relay_key(&identity.relay)
                .await
                .map_err(|_| Error::Relay)?,
        )
    };
    let gateways = GatewayAuthors {
        keys: gateways,
        relay,
    };
    let mut connected_at = Timestamp::now().as_secs();
    let started = tokio::time::Instant::now();
    let mut filter =
        json!({"kinds": [9, 40002], "#h":channels, "#p": [identity.keys.public_key()]});
    if !manager.sharing_enabled() {
        let mut authors = vec![identity.owner];
        authors.extend(gateways.keys.iter().copied());
        authors.extend(gateways.relay);
        filter["authors"] = json!(authors);
    }
    let mut live = filter.clone();
    live["limit"] = json!(0);
    send(&mut connection, json!(["REQ", "mentions-live", live])).await?;
    let mut history_started = false;
    let mut history_done = false;
    let mut count = 0;
    let mut oldest = connected_at;
    let mut until = connected_at;
    let mut pages = 0;
    let mut progress = tokio::time::Instant::now();
    loop {
        if history_done && started.elapsed() >= RECYCLE_AFTER {
            return Ok(());
        }
        if !history_done && progress.elapsed() > IO_TIMEOUT {
            return Err(Error::Deadline);
        }
        let message = match connection.next_event(Duration::from_secs(5)).await {
            Ok(message) => message,
            Err(WsClientError::Timeout) => {
                continue;
            }
            Err(_) => {
                tracing::warn!("mention socket failed");
                return Err(Error::Relay);
            }
        };
        match message {
            RelayMessage::Event {
                subscription_id,
                event,
            } if matches!(
                subscription_id.as_str(),
                "mentions-live" | "mentions-history"
            ) =>
            {
                if subscription_id == "mentions-history" {
                    count += 1;
                    if count > PAGE {
                        return Err(Error::Capacity);
                    }
                    oldest = oldest.min(event.created_at.as_secs());
                }
                let admission = admission(
                    identity,
                    journal,
                    &event,
                    manager.sharing_enabled(),
                    Some(&gateways),
                );
                let actionable = admission.is_ok();
                let source = if subscription_id == "mentions-live" {
                    Source::Live
                } else {
                    Source::History
                };
                let trace = Trace::of(identity, &event);
                let reports = trace.as_ref().is_some_and(|trace| trace.reports(source));
                if let Some(trace) = trace.as_ref().filter(|_| reports) {
                    trace.record(Step::Received(source));
                    if let Err(skip) = admission {
                        trace.record(Step::Skipped(skip));
                    }
                }
                tracing::debug!(event_id=%event.id, agent=%identity.keys.public_key(), actionable,"received mention");
                if actionable {
                    let enqueued = tokio::time::timeout(IO_TIMEOUT, journal.enqueue(*event))
                        .await
                        .map_err(|_| Error::Deadline)
                        .and_then(|enqueued| enqueued);
                    if let Some(trace) = &trace {
                        match enqueued {
                            Ok(true) => trace.record(Step::Enqueued),
                            Ok(false) if reports => trace.record(Step::AlreadyCompleted),
                            Ok(false) => {}
                            Err(error) => trace.record(Step::EnqueueFailed(error)),
                        }
                    }
                    let persisted = enqueued?;
                    if persisted {
                        drain(manager, identity, journal, permits).await?;
                    }
                }
                if subscription_id == "mentions-history" {
                    progress = tokio::time::Instant::now();
                }
            }
            RelayMessage::Eose { subscription_id }
                if subscription_id == "mentions-live" && !history_started =>
            {
                history_started = true;
                // Fence after live installation so discovery cannot open a
                // delivery gap before the finite history query begins.
                connected_at = Timestamp::now().as_secs();
                oldest = connected_at;
                until = connected_at;
                history(&mut connection, filter.clone(), journal.state.since, until).await?;
                progress = tokio::time::Instant::now();
            }
            RelayMessage::Eose { subscription_id }
                if subscription_id == "mentions-history" && !history_done =>
            {
                pages += 1;
                if count == PAGE {
                    // Inclusive boundary preserves all events sharing a timestamp.
                    // If a whole second fills a page, NIP-01 cannot paginate it.
                    if oldest >= until || pages >= MAX_PAGES {
                        return Err(Error::Capacity);
                    }
                    until = oldest;
                    count = 0;
                    history(&mut connection, filter.clone(), journal.state.since, until).await?;
                } else {
                    send(&mut connection, json!(["CLOSE", "mentions-history"])).await?;
                    tokio::time::timeout(IO_TIMEOUT, journal.checkpoint(connected_at))
                        .await
                        .map_err(|_| Error::Deadline)??;
                    history_done = true;
                }
                progress = tokio::time::Instant::now();
            }
            // Buzz acknowledges our explicit CLOSE. The live subscription
            // must keep running after history has finished and checkpointed.
            RelayMessage::Closed {
                subscription_id, ..
            } if subscription_id == "mention-channels"
                || (subscription_id == "mentions-history" && history_done) => {}
            RelayMessage::Closed {
                subscription_id, ..
            } => {
                tracing::warn!(%subscription_id, "mention subscription closed");
                return Err(Error::Relay);
            }
            RelayMessage::Auth { .. } => return Err(Error::Relay),
            _ => {}
        }
    }
}

async fn history(
    connection: &mut NostrWsConnection,
    mut filter: serde_json::Value,
    since: u64,
    until: u64,
) -> Result<(), Error> {
    filter["since"] = json!(since);
    filter["until"] = json!(until);
    filter["limit"] = json!(PAGE);
    send(connection, json!(["REQ", "mentions-history", filter])).await
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_len<T: serde::Serialize>(value: &T) -> Option<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

/// Whether `event` may be journaled for launch, or why not.
///
/// `gateways` is the listener's current snapshot of live delegated gateways.
/// `None` defers that judgement for an already journaled event: delivery
/// re-verifies the delegation before any launch.
fn admission(
    identity: &Identity,
    journal: &Journal,
    event: &Event,
    shared: bool,
    gateways: Option<&GatewayAuthors>,
) -> Result<(), Skip> {
    // Swarm-managed root triggers are owned by the routing-layer Swarm
    // Coordinator so bursts of duplicate persona workers never head-of-line
    // block the single-slot mention inbox. Follow-up replies inside a worker
    // thread carry `e` tags (no root `buzz-swarm` tag) and route normally.
    // Signed coder follow-ups only go to their already-running worker.
    if buzz_session_control::swarm::is_swarm_root_trigger(event)
        || event.tags.iter().any(|t| t.as_slice()[0] == "buzz-coder")
    {
        return Err(Skip::SwarmManaged);
    }
    if event.created_at.as_secs() < journal.state.activated {
        return Err(Skip::BeforeActivation);
    }
    if serialized_len(event).is_none_or(|len| len > MAX_EVENT_BYTES) {
        return Err(Skip::Oversized);
    }
    if event.pubkey == identity.owner {
        return conversation(identity, event)
            .map(drop)
            .map_err(|_| Skip::InvalidOwnerConversation);
    }
    let delegated = gateways.is_none_or(|gateways| {
        gateways.keys.contains(&event.pubkey)
            || gateways
                .relay
                .and_then(|relay| {
                    buzz_sdk::workflow::gateway_owner(event, relay, identity.keys.public_key())
                })
                .is_some_and(|owner| gateways.keys.contains(&owner))
    });
    if delegated && gateway_thread(identity, event).is_ok() {
        return Ok(());
    }
    if !shared {
        return Err(Skip::NotDelegatedSharingDisabled);
    }
    buzz_sdk::sharing::task::scope(
        event,
        identity.keys.public_key(),
        Timestamp::now().as_secs(),
    )
    .map(drop)
    .map_err(|_| Skip::InvalidTaskScope)
}

/// The thread a non-owner signer's mention binds, as an owner mention would.
fn gateway_thread(identity: &Identity, event: &Event) -> Result<(String, String), Error> {
    Start::thread_of_event(
        identity.keys.public_key(),
        &identity.relay,
        event,
        identity.owner,
        event.pubkey,
        Timestamp::now().as_secs(),
    )
    .map_err(|_| Error::Registration)
}

pub(super) fn conversation(identity: &Identity, event: &Event) -> Result<(String, String), Error> {
    if event.pubkey == identity.owner {
        let start = Start::admit_event(
            identity.keys.public_key(),
            &identity.relay,
            event,
            identity.owner,
            Timestamp::now().as_secs(),
        )
        .map_err(|_| Error::Registration)?;
        let (channel, root) = start.conversation();
        Ok((channel.into(), root.into()))
    } else if let Ok(scope) = buzz_sdk::sharing::task::scope(
        event,
        identity.keys.public_key(),
        Timestamp::now().as_secs(),
    ) {
        Ok((scope.channel.to_string(), scope.root.to_hex()))
    } else {
        gateway_thread(identity, event)
    }
}

/// The journal survives all cancellation points, including a successful deploy
/// whose result could not be saved. The provider converges on the same thread.
pub(super) async fn drain(
    manager: &Manager,
    identity: &Identity,
    journal: &mut Journal,
    permits: &Semaphore,
) -> Result<(), Error> {
    // Keep the correlation even if finish takes the prompt before a failed save.
    if let Some(pending) = &journal.state.pending {
        let trace = Trace::of(identity, &pending.event);
        drain_pending(manager, identity, journal, permits, trace.as_ref())
            .await
            .inspect_err(|&error| {
                if let Some(trace) = &trace {
                    trace.record(Step::Interrupted(error));
                }
            })?;
    }
    flush_notices(identity, journal).await?;
    super::abandonment::flush(manager, identity, journal).await
}

async fn drain_pending(
    manager: &Manager,
    identity: &Identity,
    journal: &mut Journal,
    permits: &Semaphore,
    trace: Option<&Trace>,
) -> Result<(), Error> {
    let record = |step: Step<'_>| {
        if let Some(trace) = trace {
            trace.record(step);
        }
    };
    while let Some(pending) = &journal.state.pending {
        if admission(
            identity,
            journal,
            &pending.event,
            manager.sharing_enabled(),
            None,
        )
        .is_err()
        {
            record(Step::PendingInadmissible);
            return Err(Error::Registration);
        }
        // A tombstone can commit while waiting for backoff or a permit.
        // Re-read it after both waits, before recording another attempt.
        let _permit = if pending.notice.is_none() {
            let wait = pending
                .retry_at
                .saturating_sub(Timestamp::now().as_secs())
                .min(60);
            tokio::time::sleep(Duration::from_secs(wait)).await;
            Some(
                tokio::time::timeout(Duration::from_secs(60), permits.acquire())
                    .await
                    .map_err(|_| Error::Deadline)?
                    .map_err(|_| Error::Deadline)?,
            )
        } else {
            None
        };
        if pending.attempts > 0
            && super::abandonment::confirmed(manager, identity, journal, &pending.event.id.to_hex())
                .await?
        {
            journal.state.pending.as_mut().ok_or(Error::Storage)?.notice = None;
            tokio::time::timeout(IO_TIMEOUT, journal.finish(true))
                .await
                .map_err(|_| Error::Deadline)??;
            record(Step::AbandonmentConfirmed);
            continue;
        }
        if pending.notice.is_some() {
            // Atomically retain the reply in its own outbox and finish this
            // launch. Lost channel access must not block unrelated threads.
            tokio::time::timeout(IO_TIMEOUT, journal.complete())
                .await
                .map_err(|_| Error::Deadline)??;
            continue;
        }
        let pending = journal.state.pending.as_mut().ok_or(Error::Storage)?;
        // Persist the attempt before any external effect; a crash consumes it.
        if pending.attempts >= MAX_ATTEMPTS {
            pending.notice = Some(failure_notice(
                identity,
                &pending.event,
                &RefusalCode::RetryExhausted,
                None,
            )?);
            tokio::time::timeout(IO_TIMEOUT, journal.save())
                .await
                .map_err(|_| Error::Deadline)??;
            record(Step::RetryExhausted);
            continue;
        }
        pending.attempts += 1;
        let attempt = pending.attempts;
        let event = pending.event.clone();
        tokio::time::timeout(IO_TIMEOUT, journal.save())
            .await
            .map_err(|_| Error::Deadline)??;
        let mut no_longer_remote = false;
        let result = match channel_launch_allowed(identity, &event).await {
            // A non-owner trigger needs a fresh live delegation unless the
            // manager may still admit it as a shared task.
            Ok(LaunchPermission::GatewayNotMember) => {
                ManagerError::new(RefusalCode::GatewayNotMember, "").to_value()
            }
            Ok(LaunchPermission::Allowed(None))
                if event.pubkey != identity.owner && !manager.sharing_enabled() =>
            {
                ManagerError::new(RefusalCode::GatewayNotDelegated, "").to_value()
            }
            Ok(LaunchPermission::Allowed(delegation)) => {
                record(Step::LaunchAttempt(attempt));
                let mut recorder = super::abandonment::Recorder::new(identity, journal);
                tokio::time::timeout(
                    TURN_TIMEOUT,
                    manager.start_observed(
                        identity.owner,
                        identity.keys.public_key(),
                        &identity.relay,
                        &event,
                        delegation.as_ref(),
                        Some(&mut recorder),
                    ),
                )
                .await
                .unwrap_or_else(|_| ManagerError::new(RefusalCode::LaunchTimeout, "").to_value())
            }
            Ok(LaunchPermission::UnsupportedConversation) => {
                ManagerError::new(RefusalCode::UnsupportedConversation, "").to_value()
            }
            // Deletion or retyping revokes automatic starts. Let the current
            // runtime handle the message without injecting a remote reply.
            Ok(LaunchPermission::NoLongerRemote) => {
                no_longer_remote = true;
                json!({"ok": true})
            }
            Err(_) => ManagerError::new(RefusalCode::DeliveryUnconfirmed, "").to_value(),
        };
        handle_reply(identity, journal, &event, &result, no_longer_remote, trace).await?;
    }
    Ok(())
}

pub(super) async fn handle_reply(
    identity: &Identity,
    journal: &mut Journal,
    event: &Event,
    result: &serde_json::Value,
    no_longer_remote: bool,
    trace: Option<&Trace>,
) -> Result<(), Error> {
    let record = |step: Step<'_>| {
        if let Some(trace) = trace {
            trace.record(step);
        }
    };
    let status = ReplyStatus::from_value(result);
    let ok = status.as_ref().map(|s| matches!(s, ReplyStatus::Ok));
    let reply_error = match status {
        Some(ReplyStatus::Refused(error)) => Some(error),
        _ => None,
    };
    tracing::debug!(
        event_id = %event.id,
        ok,
        code = reply_error
            .as_ref()
            .and_then(ManagerError::code)
            .map(RefusalCode::metric_label),
        "mention launch result"
    );
    if ok == Some(true) {
        record(if no_longer_remote {
            Step::NoLongerRemote
        } else {
            Step::Accepted
        });
        tokio::time::timeout(IO_TIMEOUT, journal.complete())
            .await
            .map_err(|_| Error::Deadline)??;
    } else if awaits_end(reply_error.as_ref(), event.created_at, Timestamp::now()) {
        // Nothing failed yet, so this does not use up an attempt.
        if let Some(code) = reply_error.as_ref().and_then(ManagerError::code) {
            record(Step::Refused(code, Next::AwaitRestore));
        }
        let pending = journal.state.pending.as_mut().ok_or(Error::Storage)?;
        pending.attempts = pending.attempts.saturating_sub(1);
        pending.retry_at = Timestamp::now().as_secs() + RESTORE_RETRY_SECS;
        tokio::time::timeout(IO_TIMEOUT, journal.save())
            .await
            .map_err(|_| Error::Deadline)??;
    } else {
        let pending = journal.state.pending.as_mut().ok_or(Error::Storage)?;
        let code = pending.record_failure(
            reply_error
                .as_ref()
                .and_then(ManagerError::code)
                .cloned()
                .unwrap_or(RefusalCode::LaunchFailed),
            journal.state.launches.contains_key(&event.id.to_hex()),
        );
        // `recovery_mode_conflict` is retried like `session_active`: a
        // concurrent desktop recovery won, and the retry's ordinary
        // deploy reuses its replacement.
        if gives_up(reply_error.as_ref(), &code, pending.attempts) {
            record(Step::Refused(&code, Next::GiveUp));
            pending.notice = Some(failure_notice_from_reply(identity, event, &code, result)?);
        } else {
            record(Step::Refused(&code, Next::Retry));
            pending.retry_at = Timestamp::now().as_secs() + 5 * u64::from(pending.attempts);
        }
        tokio::time::timeout(IO_TIMEOUT, journal.save())
            .await
            .map_err(|_| Error::Deadline)??;
    }
    Ok(())
}

/// Bounded delivery attempts retain the exact signed event, including after a
/// lost acknowledgement. Exhausted replies remain available to operators.
async fn flush_notices(identity: &Identity, journal: &mut Journal) -> Result<(), Error> {
    let ids: Vec<_> = journal
        .state
        .outbox
        .iter()
        .filter(|notice| notice.attempts < MAX_ATTEMPTS)
        .take(4)
        .map(|notice| notice.event.id)
        .collect();
    for id in ids {
        let notice = journal
            .state
            .outbox
            .iter_mut()
            .find(|notice| notice.event.id == id)
            .ok_or(Error::Storage)?;
        if notice.event.pubkey != identity.keys.public_key() || notice.event.verify().is_err() {
            return Err(Error::Storage);
        }
        notice.attempts += 1;
        let event = notice.event.clone();
        tokio::time::timeout(IO_TIMEOUT, journal.save())
            .await
            .map_err(|_| Error::Deadline)??;
        // No subscriptions: waiting for OK cannot buffer another inbox's traffic.
        let published = tokio::time::timeout(IO_TIMEOUT, async {
            let mut publisher = connect(identity).await?;
            let ok = publisher
                .send_event(event)
                .await
                .map_err(|_| Error::Relay)?;
            if ok.accepted {
                Ok(())
            } else {
                Err(Error::Relay)
            }
        })
        .await
        .unwrap_or(Err(Error::Deadline));
        match published {
            Ok(()) => {
                journal.state.outbox.retain(|notice| notice.event.id != id);
                tokio::time::timeout(IO_TIMEOUT, journal.save())
                    .await
                    .map_err(|_| Error::Deadline)??;
            }
            Err(error) => {
                tracing::warn!(%error, event_id = %id, "startup reply retained in durable outbox")
            }
        }
    }
    Ok(())
}

/// Whether to ask again without using an attempt: the thread's session is still
/// ending, and this agent handoff or result can restore it afterwards.
fn awaits_end(error: Option<&ManagerError>, sent: Timestamp, now: Timestamp) -> bool {
    error.is_some_and(ManagerError::is_restoring)
        && now.as_secs() < sent.as_secs().saturating_add(RESTORE_WAIT_SECS)
}

/// Whether a failed launch is final: its notice is posted now and the
/// mention is not retried. A final work account refusal is never retried,
/// whatever its attempt count.
fn gives_up(error: Option<&ManagerError>, code: &RefusalCode, attempts: u8) -> bool {
    matches!(
        code,
        RefusalCode::SessionEnded
            | RefusalCode::SessionEnding
            | RefusalCode::RecoveryInterrupted
            | RefusalCode::NoCheckpoint
            | RefusalCode::ConfigDiffers
            | RefusalCode::LaunchNotRegistered
            | RefusalCode::UnauthorizedOwner
            | RefusalCode::InvalidStart
            | RefusalCode::UnsupportedConversation
            | RefusalCode::SharedTaskDenied
            | RefusalCode::SharedHandoffDuplicate
            | RefusalCode::GatewayNotDelegated
            | RefusalCode::GatewayNotMember
    ) || error.is_some_and(routing_refusal)
        || attempts >= MAX_ATTEMPTS
}

/// A final work account refusal. Retrying it cannot succeed until the
/// owner changes the account or list, so it is posted at once.
fn routing_refusal(error: &ManagerError) -> bool {
    error.is_retryable() == Some(false)
        && error
            .code()
            .and_then(crate::routing::Refusal::notice)
            .is_some()
}

pub(super) fn failure_notice(
    identity: &Identity,
    event: &Event,
    code: &RefusalCode,
    reason: Option<&str>,
) -> Result<Event, Error> {
    failure_notice_from_reply(
        identity,
        event,
        code,
        &ManagerError::new(code.clone(), reason.unwrap_or_default()).to_value(),
    )
}

/// [`failure_notice`], adding the earliest reset when every work account is
/// exhausted.
fn failure_notice_from_reply(
    identity: &Identity,
    event: &Event,
    code: &RefusalCode,
    reply: &serde_json::Value,
) -> Result<Event, Error> {
    let (channel, root) = conversation(identity, event)?;
    let parsed_reply = ManagerError::from_reply_value(reply);
    let reason = parsed_reply
        .as_ref()
        .and_then(ManagerError::error_message)
        .or_else(|| reply["error"].as_str());
    let mut text = match crate::connectors::notice(reply) {
        Some(message) => format!("I did not start: {message}"),
        None => notice_text(code, reason),
    };
    let resets_at = parsed_reply
        .as_ref()
        .and_then(ManagerError::resets_at)
        .or_else(|| reply["resets_at"].as_u64());
    if let (true, Some(reset)) = (*code == RefusalCode::WorkAccountsExhausted, resets_at) {
        let now = Timestamp::now().as_secs();
        text.push_str(&format!(
            " The earliest reset is {}.",
            crate::continuation::reset_text(reset, now)
        ));
    }
    let tags = [
        vec!["h", &channel],
        vec!["e", &root, "", "root"],
        vec!["e", &event.id.to_hex(), "", "reply"],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| Error::Registration)?;
    EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .tag(
            Tag::parse([
                "buzz-handoff-status",
                match code {
                    RefusalCode::SharedHandoffDuplicate => "unknown",
                    RefusalCode::SharedTaskDenied => "refused",
                    _ => "failed",
                },
            ])
            .map_err(|_| Error::Registration)?,
        )
        .sign_with_keys(&identity.keys)
        .map_err(|_| Error::Registration)
}

/// The notice posted for a final launch failure. Work account refusals use
/// the manager's own fixed text for the code, never the reply's `error`.
fn notice_text(code: &RefusalCode, reason: Option<&str>) -> String {
    let (busy, message) = crate::routing::Refusal::Busy.parts();
    if *code == busy {
        return format!("I did not start: {message}");
    }
    let text = match code {
        // An owner or live-gateway mention gets `session_ended` only when the
        // session ended after it; any other mention never recovers. A newer
        // mention can. `recovery_mode_conflict` is posted only once its retries
        // run out. Each keeps the prefix that `buzz acp-bridge` recognizes
        // (`SESSION_ENDED_NOTICE`).
        RefusalCode::SessionEnded | RefusalCode::RecoveryInterrupted => "This thread's agent session ended. My owner, or a gateway they delegated, can restore its last checkpoint by mentioning me here; otherwise mention me in a new thread.",
        RefusalCode::SessionEnding => "This thread's agent session ended and is still saving its checkpoint. Once that finishes, my owner or a gateway they delegated can restore it by mentioning me here; otherwise mention me in a new thread.",
        RefusalCode::NoCheckpoint => "This thread's agent session ended without a saved checkpoint, so it cannot be restored. Mention me in a new thread.",
        RefusalCode::RecoveryModeConflict => "This thread's agent session ended, and another recovery of it is in progress, so its last checkpoint could not be restored. Mention me here again once that recovery finishes, or mention me in a new thread.",
        RefusalCode::ConfigDiffers => "This thread has different agent settings. Continue its existing session or mention me in a new thread.",
        RefusalCode::LaunchNotRegistered => "Start this agent once from desktop to register its launch settings, then mention me again.",
        RefusalCode::UnsupportedConversation => "Automatic remote startup requires a channel thread. Mention me in a channel, or manage this conversation from desktop.",
        RefusalCode::SharedHandoffDuplicate => "This handoff was already admitted. Original pickup unknown. Check the thread.",
        RefusalCode::SharedTaskDenied => "Shared task refused: current sharing permission, channel membership, or handoff budget does not permit this request. Ask the agent owner to check sharing.",
        RefusalCode::GatewayNotMember => "This gateway is not a current posting member of this channel, so I did not start. Ask the channel owner to restore membership.",
        RefusalCode::GatewayNotDelegated => "This gateway key is not currently delegated by my owner, so I did not start. Ask my owner to check `buzz gateway list`.",
        RefusalCode::SharedTaskRetry => "A temporary authorization lookup failure prevented this task from running. Permission has not been determined. Mention me again to retry; a missing sharing grant has not been established.",
        _ => UNCERTAIN,
    };
    // Only permanent shared-task denials carry fixed, credential-free reasons.
    // Other manager errors may contain internal details and keep their notices.
    // A final work account refusal shows its fixed text (`routing::Refusal`).
    match (code, reason.filter(|reason| !reason.trim().is_empty())) {
        (RefusalCode::SharedTaskDenied, Some(reason)) => format!("Shared task refused: {reason}"),
        // The manager's own fixed text for the code, never the reply's.
        _ => match crate::routing::Refusal::notice(code) {
            Some(reason) => format!("I did not start: {reason}"),
            None => text.to_owned(),
        },
    }
}

/// Recheck delivery under the agent's current relay permissions, including
/// restored intents. DMs use conversation-scoped ACP sessions and cannot run
/// in this provider's immutable thread binding.
async fn channel_launch_allowed(
    identity: &Identity,
    trigger: &Event,
) -> Result<LaunchPermission, Error> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let (channel, _) = conversation(identity,trigger)?;
        let mut connection = connect(identity).await?;
        // Fresh, per launch: a revoked or expired delegation never starts.
        let delegation = if trigger.pubkey == identity.owner {
            None
        } else {
            let relay = crate::shared_tasks::relay_key(&identity.relay).await.map_err(|_| Error::Relay)?;
            let workflow_relay = (trigger.pubkey == relay).then_some(relay);
            let requester = if workflow_relay.is_some() {
                buzz_sdk::workflow::gateway_owner(trigger, relay, identity.keys.public_key())
            } else {
                Some(trigger.pubkey)
            };
            let delegation = super::gateways::read(&mut connection, identity)
                .await?
                .into_iter()
                .find(|live| Some(live.gateway()) == requester);
            if let Some(live) = &delegation {
                if !super::gateways::member(&mut connection, identity,
                    channel.parse().map_err(|_| Error::Registration)?, live.gateway(), relay).await? {
                    return Ok(LaunchPermission::GatewayNotMember);
                }
            }
            delegation.map(|delegation| GatewayRequest { delegation, workflow_relay })
        };
        send(&mut connection, json!(["REQ", "mention-trigger", {"kinds":[9,40002],"ids":[trigger.id],"#h":[channel],"limit":1}])).await?;
        send(&mut connection, json!(["REQ", "mention-channel", {"kinds":[39000],"#d":[channel],"limit":1,"consistency":"strong"}])).await?;
        // Query the current coordinate without a runtime filter: an old remote
        // record must not survive a newer local record or coordinate deletion.
        let agent = identity.keys.public_key().to_hex();
        send(&mut connection, json!(["REQ", "mention-listing", {"kinds":[30177],"authors":[identity.owner],"#d":[agent],"limit":1,"consistency":"strong"}])).await?;
        let (mut message_seen, mut metadata, mut trigger_done, mut channel_done, mut listing_done, mut remote) = (false, None, false, false, false, false);
        for _ in 0..16 {
            match connection.next_event(IO_TIMEOUT).await.map_err(|_| Error::Relay)? {
                RelayMessage::Event { subscription_id, event } if subscription_id == "mention-trigger" => {
                    message_seen |= event.id == trigger.id && event.verify().is_ok();
                }
                RelayMessage::Event { subscription_id, event } if subscription_id == "mention-channel" => {
                    if event.kind.as_u16() != 39000 || event.verify().is_err()
                        || !event.tags.iter().any(|tag| tag.as_slice() == ["d", channel.as_str()]) { return Err(Error::Relay); }
                    metadata = Some(!event.tags.iter().any(|tag| {
                        let tag = tag.as_slice();
                        tag.first().map(String::as_str) == Some("hidden") || tag == ["t", "dm"] || tag == ["archived", "true"]
                    }));
                }
                RelayMessage::Event { subscription_id, event } if subscription_id == "mention-listing" => {
                    if event.kind.as_u16() != 30177 || event.pubkey != identity.owner || event.verify().is_err() {
                        return Err(Error::Relay);
                    }
                    let coordinates: Vec<_> = event.tags.iter().filter(|tag| tag.as_slice().first().map(String::as_str) == Some("d")).collect();
                    let runtimes: Vec<_> = event.tags.iter().filter(|tag| tag.as_slice().first().map(String::as_str) == Some("runtime")).collect();
                    remote = coordinates.len() == 1 && coordinates[0].as_slice() == ["d", &agent]
                        && runtimes.len() == 1 && runtimes[0].as_slice() == ["runtime", "voltage.remote-workspace/sandbox"];
                }
                RelayMessage::Eose { subscription_id } => {
                    trigger_done |= subscription_id == "mention-trigger";
                    channel_done |= subscription_id == "mention-channel";
                    listing_done |= subscription_id == "mention-listing";
                }
                RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => return Err(Error::Relay),
                _ => {},
            }
            if trigger_done && channel_done && listing_done {
                if !remote { return Ok(LaunchPermission::NoLongerRemote); }
                return match (message_seen, metadata) {
                    (true, Some(true)) => Ok(LaunchPermission::Allowed(delegation)),
                    (true, Some(false)) => Ok(LaunchPermission::UnsupportedConversation),
                    _ => Err(Error::Relay),
                };
            }
        }
        Err(Error::Capacity)
    }).await.map_err(|_| Error::Deadline)?
}

#[cfg(test)]
#[path = "tests/failure_notice.rs"]
mod failure_notice_tests;

#[cfg(test)]
mod refusal_tests {
    use buzz_session_control::{ManagerError, RefusalCode};
    use serde_json::json;

    use super::{gives_up, notice_text, routing_refusal};
    use crate::routing::Refusal;

    /// The drain loop's retry decision. Mutation: drop `routing_refusal`
    /// from `gives_up` → a revoked account is retried and this test fails.
    #[test]
    fn drain_posts_final_work_account_refusals_at_once_and_retries_the_rest() {
        let revoked = ManagerError::from_reply_value(&Refusal::Revoked.reply(Some(1))).unwrap();
        let code = revoked.code().unwrap();
        // First attempt: a final routing refusal gives up at once.
        assert!(gives_up(Some(&revoked), code, 1));
        // A retryable store failure retries until its attempts run out.
        let store = ManagerError::from_reply_value(&Refusal::Store.reply(None)).unwrap();
        let store_code = store.code().unwrap();
        assert!(!gives_up(Some(&store), store_code, 1));
        assert!(gives_up(Some(&store), store_code, super::MAX_ATTEMPTS));
        // The notice is the manager's fixed text, whatever the reply says.
        let text = notice_text(code, Some("reply text with internal detail"));
        assert_eq!(
            text,
            format!("I did not start: {}", Refusal::notice(code).unwrap())
        );
        assert!(!text.contains("internal detail"));
    }

    #[test]
    fn final_work_account_refusals_stop_retries_and_show_fixed_text() {
        let revoked = ManagerError::from_reply_value(&Refusal::Revoked.reply(Some(1))).unwrap();
        assert!(routing_refusal(&revoked));
        let code = revoked.code().unwrap();
        assert_eq!(Refusal::notice(code), revoked.error_message());

        // A retryable store failure keeps retrying and has no final text.
        let store = ManagerError::from_reply_value(&Refusal::Store.reply(None)).unwrap();
        assert!(!routing_refusal(&store));
        assert_eq!(Refusal::notice(&RefusalCode::WorkAccountStoreFailed), None);

        // A reply that claims a final code but is retryable still retries,
        // and an unknown code never borrows routing text.
        let retryable_reply =
            ManagerError::from_reply_value(&json!({"ok": false, "code": code, "retryable": true}))
                .unwrap();
        assert!(!routing_refusal(&retryable_reply));
        let unknown_reply = ManagerError::from_reply_value(
            &json!({"ok": false, "code": "work_account_other", "retryable": false}),
        )
        .unwrap();
        assert!(!routing_refusal(&unknown_reply));
        assert_eq!(Refusal::notice(&RefusalCode::LaunchNotRegistered), None);
    }

    #[test]
    fn byte_counter_matches_serde_json_to_vec_len() {
        for sample in [
            json!({}),
            json!({"id": "abc", "tags": [["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]], "content": "hello \"world\" 🚀"}),
            json!({"nested": [1, 2, 3, true, null, {"unicode": "日本語"}]}),
        ] {
            let expected = serde_json::to_vec(&sample).unwrap().len();
            assert_eq!(super::serialized_len(&sample), Some(expected));
        }
    }

    #[test]
    fn only_a_restorable_session_is_waited_for_and_not_forever() {
        use super::{awaits_end, RESTORE_WAIT_SECS};
        let at = nostr::Timestamp::from;
        let ending = ManagerError::from_reply_value(
            &serde_json::json!({"ok": false, "code": "pod_ended", "restoring": true}),
        )
        .unwrap();
        assert!(awaits_end(Some(&ending), at(1000), at(1000)));
        assert!(awaits_end(
            Some(&ending),
            at(1000),
            at(999 + RESTORE_WAIT_SECS)
        ));
        assert!(!awaits_end(
            Some(&ending),
            at(1000),
            at(1000 + RESTORE_WAIT_SECS)
        ));
        let person = ManagerError::from_reply_value(
            &serde_json::json!({"ok": false, "code": "session_ending"}),
        )
        .unwrap();
        assert!(!awaits_end(Some(&person), at(1000), at(1000)));
    }
}
