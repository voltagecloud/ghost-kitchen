//! Incremental mention stream with overlapping snapshots and bounded deduplication.
use super::*;
use crate::commands::acp_bridge::{backoff_delay, RECONNECT_OVERLAP_SECS};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    time::Duration,
};
use tokio::time::{sleep, sleep_until, timeout, timeout_at, Instant};

const SCOPE_REFRESH: Duration = Duration::from_secs(30);
pub(super) const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(60);
const READS_ID: &str = "paseo-inbox-reads";
const EVENT_BOUND: usize = 10_000;
const BUFFER_BYTES: usize = 4 * 1024 * 1024;

pub(super) async fn watch(
    client: &BuzzClient,
    args: &InboxArgs,
    emit: impl FnMut(Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    watch_with_timings(client, args, SCOPE_REFRESH, RELAY_IDLE_TIMEOUT, emit).await
}

pub(super) async fn watch_with_timings(
    client: &BuzzClient,
    args: &InboxArgs,
    interval: Duration,
    idle_timeout: Duration,
    mut emit: impl FnMut(Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let owner = args
        .owner
        .ok_or_else(|| CliError::Usage("--owner is required".into()))?;
    let mut failures = 0u32;
    let mut last_inbox: Option<Inbox> = None;
    let mut output = Output::default();
    loop {
        let mut live_at = None;
        let result: Result<(), CliError> = async {
            let scope = lookup_scope(client, owner).await?;
            let (mut ws, active, pending) = catch_up(client, &scope).await?;
            let mut inbox = backfill(client, args, scope, last_inbox.as_ref()).await?;
            if last_inbox
                .as_ref()
                .is_some_and(|old| old.scope != inbox.scope)
            {
                output.reset_seen();
            }
            output.sync(&inbox, &mut emit)?;
            live_at = Some(Instant::now());
            connected(&mut emit)?;
            let result = run_live(
                client,
                args,
                owner,
                interval,
                idle_timeout,
                &mut ws,
                active,
                &mut inbox,
                pending,
                &mut output,
                &mut emit,
            )
            .await;
            last_inbox = Some(inbox);
            result
        }
        .await;
        if live_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(30)) {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let message = result
            .err()
            .map(|e| e.to_string())
            .unwrap_or_else(|| "subscription ended".into());
        degraded(message, &mut emit)?;
        sleep(backoff_delay(failures, 0.5)).await;
    }
}

async fn lookup_scope(client: &BuzzClient, owner: PublicKey) -> Result<Scope, CliError> {
    timeout(Duration::from_secs(30), scope(client, owner))
        .await
        .map_err(|_| CliError::Other("inbox scope lookup timed out".into()))?
}

fn overlap_since() -> u64 {
    Timestamp::now()
        .as_secs()
        .saturating_sub(RECONNECT_OVERLAP_SECS)
}

async fn send(ws: &mut NostrWsConnection, request: Value) -> Result<(), CliError> {
    timeout(Duration::from_secs(30), ws.send_raw(&request))
        .await
        .map_err(|_| CliError::Other("inbox subscription request timed out".into()))?
        .map_err(|e| CliError::Other(e.to_string()))
}

async fn subscribe(
    ws: &mut NostrWsConnection,
    id: &str,
    scope: &Scope,
) -> Result<Option<String>, CliError> {
    if scope.channels.is_empty() {
        return Ok(None);
    }
    // An empty channel filter can match unrelated messages. Keep the read
    // subscription and poll scope until there are channels to watch again.
    send(ws, json!(["REQ",id,{"kinds":[9],"#h":scope.channels,"#p":scope.mentioned,"since":overlap_since()}])).await?;
    Ok(Some(id.to_owned()))
}

async fn catch_up(
    client: &BuzzClient,
    scope: &Scope,
) -> Result<(NostrWsConnection, Option<String>, CatchUp), CliError> {
    let mut ws = timeout(
        Duration::from_secs(30),
        NostrWsConnection::connect_authenticated(
            &crate::client::to_ws_url(client.relay_url()),
            client.keys(),
            client.auth_tag(),
        ),
    )
    .await
    .map_err(|_| CliError::Other("inbox connection timed out".into()))?
    .map_err(|e| CliError::Other(e.to_string()))?;
    let active = subscribe(&mut ws, "paseo-inbox", scope).await?;
    send(&mut ws, json!(["REQ",READS_ID,{"kinds":[KIND_READ_STATE],"authors":[client.keys().public_key()],"since":overlap_since()}])).await?;
    let mut waiting = HashSet::from([READS_ID]);
    waiting.extend(active.as_deref());
    let mut pending = CatchUp::default();
    let deadline = Instant::now() + CATCH_UP_TIMEOUT;
    while !waiting.is_empty() {
        match timeout_at(deadline, receive(&mut ws)).await {
            Ok(Ok(RelayMessage::Eose { subscription_id })) => {
                waiting.remove(subscription_id.as_str());
            }
            Ok(Ok(incoming)) => pending.capture(incoming, active.as_deref(), None)?,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(CliError::Other("inbox catch-up timed out".into())),
        }
    }
    Ok((ws, active, pending))
}

async fn receive(ws: &mut NostrWsConnection) -> Result<RelayMessage, CliError> {
    ws.next_event(RELAY_IDLE_TIMEOUT)
        .await
        .map_err(|e| CliError::Other(e.to_string()))
}

#[derive(Default)]
struct CatchUp {
    events: VecDeque<RelayMessage>,
    bytes: usize,
}

impl CatchUp {
    fn capture(
        &mut self,
        incoming: RelayMessage,
        active: Option<&str>,
        candidate: Option<&str>,
    ) -> Result<(), CliError> {
        match &incoming {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscribed(subscription_id, active)
                || candidate == Some(subscription_id.as_str()) =>
            {
                self.bytes = self.bytes.saturating_add(
                    serde_json::to_vec(event)
                        .map_err(|e| CliError::Other(e.to_string()))?
                        .len(),
                );
                if self.events.len() >= EVENT_BOUND || self.bytes > BUFFER_BYTES {
                    return Err(CliError::Other(
                        "inbox catch-up exceeds buffer bound".into(),
                    ));
                }
                self.events.push_back(incoming);
            }
            RelayMessage::Closed {
                subscription_id, ..
            } if subscribed(subscription_id, active) => return Err(subscription_closed()),
            RelayMessage::Auth { .. } => return Err(subscription_closed()),
            _ => {}
        }
        Ok(())
    }
}

fn subscribed(id: &str, active: Option<&str>) -> bool {
    id == READS_ID || active == Some(id)
}

// The old subscription stays open until the replacement has reached EOSE
// and the strong snapshot has succeeded. At most one replacement can exist.
async fn handover(
    ws: &mut NostrWsConnection,
    active: Option<&str>,
    candidate: &str,
    pending: &mut CatchUp,
) -> Result<Result<(), CliError>, CliError> {
    let deadline = Instant::now() + CATCH_UP_TIMEOUT;
    loop {
        match timeout_at(deadline, receive(ws)).await {
            Ok(Ok(RelayMessage::Eose { subscription_id })) if subscription_id == candidate => {
                return Ok(Ok(()));
            }
            Ok(Ok(RelayMessage::Closed {
                subscription_id, ..
            })) if subscription_id == candidate => {
                return Ok(Err(CliError::Other(
                    "inbox replacement subscription closed".into(),
                )));
            }
            Ok(Ok(incoming)) => pending.capture(incoming, active, Some(candidate))?,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Ok(Err(CliError::Other(
                    "inbox replacement subscription timed out".into(),
                )))
            }
        }
    }
}

async fn backfill(
    client: &BuzzClient,
    args: &InboxArgs,
    scope: Scope,
    previous: Option<&Inbox>,
) -> Result<Inbox, CliError> {
    timeout(CATCH_UP_TIMEOUT, seed(client, args, scope, previous))
        .await
        .map_err(|_| CliError::Other("inbox backfill timed out".into()))?
}

enum Refresh {
    Unchanged,
    Replaced(Inbox),
    Retry(CliError),
}

async fn refresh_scope(
    client: &BuzzClient,
    args: &InboxArgs,
    owner: PublicKey,
    ws: &mut NostrWsConnection,
    active: &mut Option<String>,
    current: &Scope,
    pending: &mut CatchUp,
) -> Result<Refresh, CliError> {
    let scope = match lookup_scope(client, owner).await {
        Ok(scope) if scope == *current => return Ok(Refresh::Unchanged),
        Ok(scope) => scope,
        Err(error) => return Ok(Refresh::Retry(error)),
    };
    let id = format!("paseo-inbox-{}", uuid::Uuid::new_v4());
    let candidate = subscribe(ws, &id, &scope).await?;
    let ready = match candidate.as_deref() {
        Some(id) => handover(ws, active.as_deref(), id, pending).await?,
        None => Ok(()),
    };
    let replacement = match ready {
        Ok(()) => backfill(client, args, scope, None).await,
        Err(error) => Err(error),
    };
    match replacement {
        Ok(next) => {
            if let Some(id) = active {
                send(ws, json!(["CLOSE", id])).await?;
            }
            *active = candidate;
            Ok(Refresh::Replaced(next))
        }
        Err(error) => {
            if let Some(id) = candidate {
                send(ws, json!(["CLOSE", id])).await?;
            }
            Ok(Refresh::Retry(error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live(
    client: &BuzzClient,
    args: &InboxArgs,
    owner: PublicKey,
    interval: Duration,
    idle_timeout: Duration,
    ws: &mut NostrWsConnection,
    mut active: Option<String>,
    inbox: &mut Inbox,
    mut pending: CatchUp,
    output: &mut Output,
    emit: &mut impl FnMut(Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let mut failures = 0u32;
    let mut refresh_at = Instant::now() + interval;
    loop {
        let idle_at = Instant::from_std(ws.last_read()) + idle_timeout;
        let incoming = match pending.events.pop_front() {
            Some(event) => event,
            None => tokio::select! {
                biased;
                () = sleep_until(idle_at) => {
                    // A ping or pong can update the read time without completing receive.
                    if ws.last_read().elapsed() >= idle_timeout {
                        return Err(CliError::Other("inbox relay idle timeout".into()));
                    }
                    continue;
                }
                () = sleep_until(refresh_at) => {
                    pending = CatchUp::default();
                    let refreshed = refresh_scope(
                        client, args, owner, ws, &mut active, &inbox.scope, &mut pending,
                    ).await?;
                    if let Refresh::Retry(error) = refreshed {
                        degraded(format!("inbox scope refresh: {error}"), emit)?;
                        failures = failures.saturating_add(1);
                    } else {
                        if let Refresh::Replaced(mut next) = refreshed {
                            output.reset_seen();
                            // History loaded reads after this batch was received.
                            // Apply the overlap before exposing any new rows.
                            while let Some(RelayMessage::Event { event, .. }) = pending.events.pop_front() {
                                if event.kind.as_u16() == 9 && output.remember(event.id) {
                                    next.apply(&event);
                                }
                            }
                            *inbox = next;
                            output.sync(inbox, emit)?;
                        }
                        if failures > 0 {
                            connected(emit)?;
                        }
                        failures = 0;
                    }
                    let delay = if failures == 0 { interval } else { interval + backoff_delay(failures, 0.5) };
                    refresh_at = Instant::now() + delay;
                    continue;
                }
                result = receive(ws) => result?,
            },
        };
        match incoming {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscribed(&subscription_id, active.as_deref()) && output.remember(event.id) => {
                if event.kind.as_u16() == 9 {
                    if let Some(row) = inbox.apply(&event) {
                        output.changed(row, emit)?;
                    }
                } else if event.kind.as_u16() as u32 == KIND_READ_STATE
                    && event.pubkey == client.keys().public_key()
                    && tag_value(&event, "d") == Some(format!("paseo-inbox:{owner}").as_str())
                {
                    for row in inbox.update_reads(read::load(client, owner).await?) {
                        output.changed(row, emit)?;
                    }
                }
                output.remove_missing(inbox, emit)?;
            }
            RelayMessage::Closed {
                subscription_id, ..
            } if subscribed(&subscription_id, active.as_deref()) => {
                return Err(subscription_closed())
            }
            RelayMessage::Auth { .. } => return Err(subscription_closed()),
            _ => {}
        }
    }
}

fn subscription_closed() -> CliError {
    CliError::Other("inbox subscription closed".into())
}

fn connected(emit: &mut impl FnMut(Value) -> Result<(), CliError>) -> Result<(), CliError> {
    emit(json!({"type":"status","status":"connected","message":"inbox subscription connected"}))
}

fn degraded(
    message: String,
    emit: &mut impl FnMut(Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    emit(
        json!({"type":"status","status":"degraded","message":message.chars().take(512).collect::<String>()}),
    )
}

#[derive(Default)]
struct Output {
    seen: HashSet<EventId>,
    order: VecDeque<EventId>,
    rows: BTreeMap<(String, String), ThreadRow>,
}

impl Output {
    fn reset_seen(&mut self) {
        self.seen.clear();
        self.order.clear();
    }

    fn remember(&mut self, id: EventId) -> bool {
        if !self.seen.insert(id) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > EVENT_BOUND {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }

    fn remove_missing(
        &mut self,
        inbox: &Inbox,
        emit: &mut impl FnMut(Value) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        let removed: Vec<_> = self
            .rows
            .keys()
            .filter(|key| !inbox.rows.contains_key(*key))
            .cloned()
            .collect();
        for key in removed {
            self.remove(&key, emit)?;
        }
        Ok(())
    }

    fn remove(
        &mut self,
        key: &(String, String),
        emit: &mut impl FnMut(Value) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        emit(json!({"type":"remove","channel":key.0,"root_id":key.1}))?;
        self.rows.remove(key);
        Ok(())
    }

    fn sync(
        &mut self,
        inbox: &Inbox,
        emit: &mut impl FnMut(Value) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        self.remove_missing(inbox, emit)?;
        for row in inbox.rows.values() {
            self.changed(row.clone(), emit)?;
        }
        Ok(())
    }

    fn changed(
        &mut self,
        row: ThreadRow,
        emit: &mut impl FnMut(Value) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        let key = (row.channel.clone(), row.root_id.clone());
        if let Some(previous) = self.rows.get(&key) {
            if previous == &row {
                return Ok(());
            }
            // Consumers reject out-of-order upserts. Clear the previous row
            // before publishing a surviving older mention after a shrink.
            if (row.latest_event_time, row.latest_event_id.as_str())
                < (
                    previous.latest_event_time,
                    previous.latest_event_id.as_str(),
                )
            {
                self.remove(&key, emit)?;
            }
        }
        emit(json!(&row))?;
        self.rows.insert(key, row);
        Ok(())
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    fn row(channel: &str, root: &str, event_id: &str, time: u64, unread: bool) -> ThreadRow {
        ThreadRow {
            row_type: RowKind::Thread,
            channel: channel.into(),
            root_id: root.into(),
            latest_event_id: event_id.into(),
            latest_event_time: time,
            mentioning_author: "a".repeat(64),
            mentioned_key: "b".repeat(64),
            preview: "hello".into(),
            unread,
            owner_mention: None,
        }
    }

    #[test]
    fn typed_output_dedupes_updates_and_removes_before_regressing_event_time() {
        let mut out = Output::default();
        let mut emitted = Vec::new();
        let push = |out: &mut Output, emitted: &mut Vec<Value>, row: ThreadRow| {
            out.changed(row, &mut |value| {
                emitted.push(value);
                Ok(())
            })
            .unwrap();
        };

        let first = row("ch-1", "root-1", "evt-2", 200, true);
        push(&mut out, &mut emitted, first.clone());
        // Identical row is suppressed without emitting again.
        push(&mut out, &mut emitted, first);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0]["type"], "thread");
        assert_eq!(emitted[0]["latest_event_time"], 200);

        // Read-state flip emits an updated upsert without a prior remove.
        let read = row("ch-1", "root-1", "evt-2", 200, false);
        push(&mut out, &mut emitted, read);
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1]["type"], "thread");
        assert_eq!(emitted[1]["unread"], false);

        // Regressing latest_event_time after a scope shrink emits remove then upsert.
        let older = row("ch-1", "root-1", "evt-1", 100, true);
        push(&mut out, &mut emitted, older);
        assert_eq!(emitted.len(), 4);
        assert_eq!(
            emitted[2],
            json!({"type": "remove", "channel": "ch-1", "root_id": "root-1"})
        );
        assert_eq!(emitted[3]["type"], "thread");
        assert_eq!(emitted[3]["latest_event_id"], "evt-1");
    }
}
