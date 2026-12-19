//! Relay subscription loop for kind-24211 NIP-JE job observations.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use buzz_sdk::job_events::{
    owner::{Observation, OpenedDelivery, ReceiveError},
    KIND,
};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use nostr::{Event, EventId, Keys, Timestamp};
use serde_json::json;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::order_up::{CommitStatus, OrderUpClient};
use crate::store::GrantStore;

const SUBSCRIPTION_ID: &str = "job-receiver";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_POLL_TIMEOUT: Duration = Duration::from_secs(30);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Relay connection configuration for [`serve`].
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// Public or cluster WebSocket URL (`wss://...` or `ws://...`) used for NIP-42 AUTH.
    pub relay_url: String,
    /// Optional plaintext `host:port` override (for in-cluster or loopback testing).
    pub relay_addr: Option<String>,
}

/// Outcome of handling one incoming kind-24211 event.
#[derive(Debug)]
pub enum HandleOutcome {
    /// Durably stored in Order Up; caller should publish the signed ack event.
    Ack {
        ack: Box<Event>,
        seq: u64,
        status: CommitStatus,
    },
    /// Rejected before storage or failed to confirm storage; never emit a receipt.
    Ignored { reason: &'static str },
}

/// Validate, recover the controller's stored grant, commit durably to Order Up,
/// and build the signed NIP-JE acknowledgement for one incoming event.
///
/// Always recovers the grant from `store` using `(controller_pubkey, event.pubkey,
/// message.scope)` rather than trusting the grant embedded in the wire event.
pub async fn handle_event(
    controller_keys: &Keys,
    store: &GrantStore,
    order_up: &OrderUpClient,
    event: &Event,
    now: u64,
) -> HandleOutcome {
    if event.kind.as_u16() != KIND {
        return HandleOutcome::Ignored {
            reason: "wrong_kind",
        };
    }
    let delivery = match OpenedDelivery::open(controller_keys, event, now) {
        Ok(opened) => opened,
        Err(_) => {
            return HandleOutcome::Ignored {
                reason: "invalid_envelope",
            };
        }
    };

    let store_clone = store.clone();
    let owner_pk = controller_keys.public_key();
    let producer_pk = event.pubkey;
    let scope = delivery.scope().clone();
    let seq = delivery.seq();
    let issued = match tokio::task::spawn_blocking(move || {
        store_clone.recover_for_scope(owner_pk, producer_pk, &scope, now)
    })
    .await
    {
        Ok(Ok(issued)) => issued,
        Ok(Err(err)) => {
            debug!(error = %err, "refused job observation: grant recovery failed");
            return HandleOutcome::Ignored {
                reason: "grant_recovery_failed",
            };
        }
        Err(_) => {
            return HandleOutcome::Ignored {
                reason: "recovery_task_failed",
            };
        }
    };

    let committed = delivery
        .commit(&issued.grant, async |obs: &Observation| {
            let status = order_up.commit(obs, &issued).await?;
            Ok::<_, anyhow::Error>((obs.clone(), status))
        })
        .await;
    let (ack, status) =
        match committed.and_then(|stored| stored.acknowledge().map_err(ReceiveError::Event)) {
            Ok(receipt) => receipt,
            Err(ReceiveError::Event(_)) => {
                return HandleOutcome::Ignored {
                    reason: "event_binding_failed",
                };
            }
            Err(ReceiveError::Conflict) => {
                warn!(seq, "conflicting job observation refused");
                return HandleOutcome::Ignored { reason: "conflict" };
            }
            Err(ReceiveError::Storage(err)) => {
                warn!(seq, error = %err, "Order Up storage confirmation failed");
                return HandleOutcome::Ignored {
                    reason: "storage_unconfirmed",
                };
            }
        };

    HandleOutcome::Ack {
        ack: Box::new(ack),
        seq,
        status,
    }
}

const MAX_SEEN_ACKED_EVENTS: usize = 4096;

#[derive(Default)]
struct SeenAcked {
    set: HashSet<EventId>,
    order: VecDeque<EventId>,
}

impl SeenAcked {
    fn contains(&self, id: &EventId) -> bool {
        self.set.contains(id)
    }

    fn insert(&mut self, id: EventId) {
        if self.set.insert(id) {
            self.order.push_back(id);
            while self.order.len() > MAX_SEEN_ACKED_EVENTS {
                if let Some(oldest) = self.order.pop_front() {
                    self.set.remove(&oldest);
                }
            }
        }
    }
}

/// Run the reconnecting kind-24211 receiver loop until `shutdown` signals `true`.
pub async fn serve(
    controller_keys: Keys,
    store: GrantStore,
    order_up: OrderUpClient,
    relay: RelayConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut backoff = INITIAL_BACKOFF;
    let mut seen = SeenAcked::default();
    loop {
        if *shutdown.borrow() {
            info!("job receiver shutting down");
            return Ok(());
        }
        let mut healthy = false;
        match run_session(
            &controller_keys,
            &store,
            &order_up,
            &relay,
            &mut shutdown,
            &mut healthy,
            &mut seen,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(err) => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                if healthy {
                    backoff = INITIAL_BACKOFF;
                }
                warn!(error = %err, backoff_secs = backoff.as_secs(), "relay session interrupted; reconnecting");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return Ok(());
                        }
                    }
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

async fn connect_relay(
    controller_keys: &Keys,
    relay: &RelayConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<NostrWsConnection>> {
    let connect_fut = async {
        match &relay.relay_addr {
            Some(addr) => {
                let mut c = NostrWsConnection::connect_to_addr(&relay.relay_url, addr)
                    .await
                    .context("connecting to relay addr")?;
                c.authenticate(controller_keys, None)
                    .await
                    .context("NIP-42 authentication")?;
                Ok::<_, anyhow::Error>(c)
            }
            None => {
                NostrWsConnection::connect_authenticated(&relay.relay_url, controller_keys, None)
                    .await
                    .context("connecting and authenticating to relay")
            }
        }
    };
    tokio::select! {
        biased;
        _ = shutdown.changed() => {
            if *shutdown.borrow() {
                return Ok(None);
            }
            bail!("shutdown channel updated before connect completed");
        }
        res = tokio::time::timeout(CONNECT_TIMEOUT, connect_fut) => {
            let conn = res.context("relay connect/auth timed out")??;
            Ok(Some(conn))
        }
    }
}

async fn run_session(
    controller_keys: &Keys,
    store: &GrantStore,
    order_up: &OrderUpClient,
    relay: &RelayConfig,
    shutdown: &mut watch::Receiver<bool>,
    healthy: &mut bool,
    seen: &mut SeenAcked,
) -> Result<()> {
    let Some(mut conn) = connect_relay(controller_keys, relay, shutdown).await? else {
        return Ok(());
    };

    let owner_hex = controller_keys.public_key().to_hex();
    let filter = json!({
        "kinds": [KIND],
        "#p": [owner_hex],
    });
    conn.send_raw(&json!(["REQ", SUBSCRIPTION_ID, filter]))
        .await
        .context("subscribing to kind-24211 job observations")?;
    *healthy = true;
    info!(owner = %owner_hex, "subscribed to kind-24211 job observations");

    loop {
        if *shutdown.borrow() {
            let _ = conn.send_raw(&json!(["CLOSE", SUBSCRIPTION_ID])).await;
            return Ok(());
        }
        let next = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = conn.send_raw(&json!(["CLOSE", SUBSCRIPTION_ID])).await;
                    return Ok(());
                }
                continue;
            }
            msg = conn.next_event(READ_POLL_TIMEOUT) => msg,
        };
        let msg = match next {
            Ok(msg) => msg,
            Err(buzz_ws_client::WsClientError::Timeout) => continue,
            Err(err) => return Err(err.into()),
        };
        match msg {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == SUBSCRIPTION_ID => {
                if seen.contains(&event.id) {
                    debug!(event_id = %event.id, "skipping already-acknowledged replayed event");
                    continue;
                }
                let now = Timestamp::now().as_secs();
                match handle_event(controller_keys, store, order_up, &event, now).await {
                    HandleOutcome::Ack { ack, seq, status } => {
                        let ok = conn
                            .send_event(*ack)
                            .await
                            .context("publishing signed NIP-JE acknowledgement")?;
                        if !ok.accepted {
                            warn!(seq, reason = %ok.message, "relay refused NIP-JE acknowledgement");
                        } else {
                            seen.insert(event.id);
                            info!(seq, ?status, "committed job observation and sent receipt");
                        }
                    }
                    HandleOutcome::Ignored { reason } => {
                        debug!(reason, "ignored kind-24211 event without receipt");
                    }
                }
            }
            RelayMessage::Eose { subscription_id } if subscription_id == SUBSCRIPTION_ID => {
                debug!("received EOSE for job-receiver subscription");
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id == SUBSCRIPTION_ID => {
                bail!("relay closed job-receiver subscription: {message}");
            }
            RelayMessage::Notice { message } => {
                debug!(%message, "relay notice");
            }
            _ => {}
        }
    }
}
