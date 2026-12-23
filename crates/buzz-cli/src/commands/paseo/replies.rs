//! Live wake-ups for replies in chosen threads. A line names an event and never
//! vouches for it: the reader still checks its signature, author and access.
use std::{collections::BTreeSet, time::Duration};

use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Event, EventId, Timestamp};
use serde_json::{json, Value};
use tokio::time::{sleep, timeout, timeout_at, Instant};
use uuid::Uuid;

use crate::{
    client::BuzzClient,
    commands::acp_bridge::{backoff_delay, RECONNECT_OVERLAP_SECS},
    error::CliError,
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// The relay pings well within this, so a quiet thread stays connected.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// A connection that lasted this long clears the reconnect backoff.
const STABLE: Duration = Duration::from_secs(30);
const MAX_THREADS: usize = 64;
/// Most lines kept while the relay serves the stored replies.
const MAX_EARLY: usize = 1024;

#[derive(clap::Args)]
pub(crate) struct RepliesArgs {
    /// A channel that holds the threads; repeat for each channel.
    #[arg(long = "channel", required = true)]
    channels: Vec<Uuid>,
    /// A thread root to watch; repeat for up to 64.
    #[arg(long = "root", required = true, value_name = "EVENT_ID")]
    roots: Vec<EventId>,
}

/// Print JSON lines until interrupted. `{"type":"status","status":"connected"}`
/// means replies are live from here on; read the threads once then, because
/// only the last two minutes of earlier replies get a line.
/// `{"type":"reply","channel","event_id"}` follows for each reply, and can
/// repeat after a reconnect. `{"type":"status","status":"degraded","message"}` means
/// replies may be missed until the next `connected`. Transcript posts, which
/// carry a `paseo` tag, get no line.
pub(super) async fn dispatch(args: RepliesArgs, client: &BuzzClient) -> Result<(), CliError> {
    if args.roots.len() > MAX_THREADS || args.channels.len() > MAX_THREADS {
        return Err(CliError::Usage(format!(
            "at most {MAX_THREADS} threads can be watched at once"
        )));
    }
    watch(client, &args, IDLE_TIMEOUT, |line| {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| CliError::Other(e.to_string()))
    })
    .await
}

/// Reconnects forever. Only a failed `emit` ends it: nobody is reading.
async fn watch(
    client: &BuzzClient,
    args: &RepliesArgs,
    idle: Duration,
    mut emit: impl FnMut(Value) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let mut failures = 0u32;
    loop {
        let reason = match connect(client, args).await {
            Ok((mut ws, early)) => {
                let live_at = Instant::now();
                emit(json!({"type":"status","status":"connected"}))?;
                early.into_iter().try_for_each(&mut emit)?;
                let reason = loop {
                    match ws.next_event(idle).await {
                        Ok(RelayMessage::Event { event, .. }) => {
                            if let Some(line) = reply(&event) {
                                emit(line)?;
                            }
                        }
                        Ok(RelayMessage::Closed { .. } | RelayMessage::Auth { .. }) => {
                            break "reply subscription closed".to_owned()
                        }
                        Ok(_) => {}
                        Err(error) => break error.to_string(),
                    }
                };
                if live_at.elapsed() >= STABLE {
                    failures = 0;
                }
                reason
            }
            Err(error) => error.to_string(),
        };
        failures = failures.saturating_add(1);
        let message: String = reason.chars().take(512).collect();
        emit(json!({"type":"status","status":"degraded","message":message}))?;
        sleep(backoff_delay(failures, 0.5)).await;
    }
}

/// Subscribe and wait until the relay has served the stored replies, whose
/// lines are returned: a read right after connecting can still lag them.
async fn connect(
    client: &BuzzClient,
    args: &RepliesArgs,
) -> Result<(NostrWsConnection, Vec<Value>), CliError> {
    let failed = |e: buzz_ws_client::WsClientError| CliError::Other(e.to_string());
    let late = |_| CliError::Other("reply subscription timed out".into());
    let deadline = Instant::now() + SETUP_TIMEOUT;
    let url = crate::client::to_ws_url(client.relay_url());
    let mut ws = timeout_at(
        deadline,
        NostrWsConnection::connect_authenticated(&url, client.keys(), client.auth_tag()),
    )
    .await
    .map_err(late)?
    .map_err(failed)?;
    let channels: BTreeSet<_> = args.channels.iter().map(Uuid::to_string).collect();
    let roots: BTreeSet<_> = args.roots.iter().map(EventId::to_hex).collect();
    // `since` also filters live events, so allow for a sender's slow clock.
    let since = Timestamp::now()
        .as_secs()
        .saturating_sub(RECONNECT_OVERLAP_SECS);
    // One subscription per channel: when access to a channel ends, the relay
    // closes its subscription but would silently narrow a shared one.
    for channel in &channels {
        let request =
            json!(["REQ", channel, {"kinds":[9],"#h":[channel],"#e":roots,"since":since}]);
        timeout(SETUP_TIMEOUT, ws.send_raw(&request))
            .await
            .map_err(late)?
            .map_err(failed)?;
    }
    let (mut waiting, mut early) = (channels, Vec::new());
    while !waiting.is_empty() {
        match timeout_at(deadline, ws.next_event(SETUP_TIMEOUT))
            .await
            .map_err(late)?
            .map_err(failed)?
        {
            RelayMessage::Eose { subscription_id } => {
                waiting.remove(&subscription_id);
            }
            RelayMessage::Event { event, .. } if early.len() < MAX_EARLY => {
                early.extend(reply(&event));
            }
            RelayMessage::Closed { .. } | RelayMessage::Auth { .. } => {
                return Err(CliError::Other("reply subscription closed".into()))
            }
            _ => {}
        }
    }
    Ok((ws, early))
}

fn reply(event: &Event) -> Option<Value> {
    let tag = |name: &str| {
        event.tags.iter().find_map(|tag| match tag.as_slice() {
            [key, value, ..] if key == name => Some(value.as_str()),
            _ => None,
        })
    };
    if event.kind.as_u16() != 9 || tag("paseo").is_some() {
        return None;
    }
    Some(json!({"type":"reply","channel":tag("h")?,"event_id":event.id.to_hex()}))
}

#[cfg(test)]
#[path = "replies_tests.rs"]
mod tests;
