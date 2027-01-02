//! `buzz acp-bridge`: an ACP agent over stdio that drives one Buzz remote
//! agent through the relay, or, with `--threads`, joins any thread of the
//! owner's channels.
//!
//! An ACP client (for example Paseo) starts the bridge as an agent process.
//! Each ACP session is one Buzz thread: the first prompt posts a kind 9
//! thread root that mentions `--agent` (the mention starts the agent's
//! sandbox), and later prompts post kind 9 replies in that thread. A session
//! whose working directory lies in a Paseo workspace posts in the
//! workspace's channel; other sessions post in the legacy `--channel`
//! (see [`workspaces`]).
//! The agent's encrypted observer telemetry (kind 24200) streams back as
//! `session/update` notifications, and `turn_completed` ends the prompt. The
//! Buzz thread stays the durable record.
//!
//! In thread mode (`--threads`, no `--agent`) a session is any thread of a
//! channel the owner posts in. Explicit mentions take precedence. A plain
//! follow-up can continue a verified one-worker thread. The prompt stays open only
//! while the agents it mentioned are answering. Everyone else's messages
//! arrive labelled with their author. No telemetry is read, because other
//! owners' agents encrypt theirs to their own owner.

mod bridge;
mod frames;
mod names;
mod projects;
mod prompt;
mod thread_items;
mod views;
mod wire;
mod workspace_paths;
mod workspaces;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod checkpoint_retry_tests;

#[cfg(test)]
#[path = "relay_stream_tests.rs"]
mod relay_stream_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::{Event, Keys, PublicKey, Tag};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;
use uuid::Uuid;

use crate::client::{to_ws_url, BuzzClient};
use crate::commands::messages::{prepare_message, SendMessageParams};
use crate::error::CliError;
use crate::validate::parse_uuid;
use bridge::{BridgeRelay, RelayInbound, Timing};
use frames::Scope;

/// Bound on relay events waiting for the bridge loop.
const RELAY_QUEUE: usize = 1024;
/// Consecutive failed connections after which the bridge reports the relay
/// as unreachable to the ACP client. It keeps retrying at [`MAX_BACKOFF`].
const SURFACE_AFTER_FAILURES: u32 = 5;
/// Reconnect wait after the first failure; it doubles per failure.
const BASE_BACKOFF: Duration = Duration::from_secs(1);
/// Longest wait between reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A live connection resets the backoff only when it stays live this long or
/// delivers a live event. A relay that accepts each connection and then
/// drops it is backed off like one that refuses it.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// Replay window for channel messages before the moment a live connection
/// dropped; duplicates are dropped by event id.
pub(crate) const RECONNECT_OVERLAP_SECS: u64 = 120;
/// The relay pings every 30 s. A connection silent for this long, pings
/// included, is treated as dead and replaced.
const IDLE_READ: Duration = Duration::from_secs(90);
/// How long one connection may take to become usable.
#[derive(Clone, Copy)]
struct Deadlines {
    /// TCP, TLS, the WebSocket upgrade, and NIP-42 authentication.
    connect: Duration,
    /// Both subscriptions catching up. Relay pings restart the idle read
    /// timeout, so this deadline does not depend on relay traffic.
    catch_up: Duration,
}

const DEADLINES: Deadlines = Deadlines {
    connect: Duration::from_secs(30),
    catch_up: Duration::from_secs(60),
};
const TELEMETRY_SUB: &str = "acp-bridge-telemetry";
const THREAD_SUB: &str = "acp-bridge-thread";

/// Refuse any relay URL that is not `wss://`. The bridge keeps one
/// long-lived authenticated WebSocket, and plain `ws://` is never used.
pub(crate) fn require_wss(raw: &str) -> Result<(), CliError> {
    let url = url::Url::parse(raw.trim()).map_err(|e| {
        CliError::Usage(format!(
            "acp-bridge requires BUZZ_RELAY_URL to be a wss:// URL: {e}"
        ))
    })?;
    if url.scheme() != "wss" || url.host_str().is_none_or(str::is_empty) {
        return Err(CliError::Usage(format!(
            "acp-bridge requires BUZZ_RELAY_URL to be a wss:// URL (got {}://); ws:// and http(s):// are refused",
            url.scheme()
        )));
    }
    Ok(())
}

/// Run `buzz acp-bridge`. `client` must point at a relay already checked by
/// [`require_wss`].
pub(crate) async fn run(
    client: BuzzClient,
    agent: Option<&str>,
    channel: Option<&str>,
    owner: Option<&str>,
) -> Result<(), CliError> {
    let agent = agent
        .map(|agent| PublicKey::parse(agent.trim()))
        .transpose()
        .map_err(|e| CliError::Usage(format!("invalid --agent pubkey (hex or npub): {e}")))?;
    let channel = channel.map(parse_uuid).transpose()?;
    let scope = Scope {
        signer: client.keys().clone(),
        owner: owner
            .map(PublicKey::parse)
            .transpose()
            .map_err(|e| CliError::Usage(format!("invalid --owner pubkey: {e}")))?
            .unwrap_or_else(|| client.keys().public_key()),
        agent,
        channel,
        home: dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/")),
        paseo_code: std::path::PathBuf::from("paseo-code"),
    };

    let (relay_tx, relay_rx) = mpsc::channel(RELAY_QUEUE);
    let (channels_tx, channels_rx) = tokio::sync::watch::channel(BTreeMap::new());
    let subscription = tokio::spawn(run_subscription(
        to_ws_url(client.relay_url()),
        scope.clone(),
        client.auth_tag().cloned(),
        relay_tx,
        channels_rx,
    ));
    let relay = Arc::new(ClientRelay {
        client,
        identity: tokio::sync::OnceCell::new(),
        channels: channels_tx,
        scope: scope.clone(),
    });
    let result = bridge::run_bridge(
        scope,
        relay,
        relay_rx,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        Timing::default(),
    )
    .await;
    subscription.abort();
    result
}

/// Keep each channel's coverage boundary even if stdout blocks the consumer.
fn update_channels(current: &mut BTreeMap<Uuid, u64>, channels: &[Uuid]) -> bool {
    let prior = current.clone();
    current.retain(|channel, _| channels.contains(channel));
    for channel in channels {
        current
            .entry(*channel)
            .or_insert_with(|| now_secs().saturating_sub(RECONNECT_OVERLAP_SECS));
    }
    *current != prior
}

/// [`BridgeRelay`] over the buzz-cli relay client.
struct ClientRelay {
    client: BuzzClient,
    scope: Scope,
    identity: tokio::sync::OnceCell<PublicKey>,
    channels: tokio::sync::watch::Sender<BTreeMap<Uuid, u64>>,
}

impl BridgeRelay for ClientRelay {
    fn set_channels(&self, channels: Vec<Uuid>) {
        self.channels
            .send_if_modified(|current| update_channels(current, &channels));
    }

    async fn relay_identity(&self) -> Result<PublicKey, CliError> {
        self.identity
            .get_or_try_init(|| async {
                let info = self.client.fetch_relay_info().await?;
                info.relay_self_pubkey()
                    .map_err(|e| CliError::Other(format!("relay identity unavailable: {e}")))?
                    .ok_or_else(|| {
                        CliError::Other("relay identity unavailable: missing NIP-11 self".into())
                    })
            })
            .await
            .copied()
    }

    async fn query(&self, filter: serde_json::Value) -> Result<Vec<Event>, CliError> {
        let raw = match filter.as_array() {
            Some(filters) => self.client.query_multi(filters).await?,
            None => self.client.query(&filter).await?,
        };
        serde_json::from_str(&raw)
            .map_err(|e| CliError::Other(format!("invalid relay history response: {e}")))
    }

    async fn prepare_prompt(
        &self,
        channel: uuid::Uuid,
        content: String,
        thread_root: Option<String>,
    ) -> Result<Event, CliError> {
        let params = SendMessageParams {
            paseo_transcript: None,
            channel_id: channel.to_string(),
            content,
            kind: Some(9),
            reply_to: thread_root,
            broadcast: false,
            files: Vec::new(),
            // Thread mode names no one explicitly, so every `@Name` in the
            // text must resolve to exactly one channel member or the send
            // fails visibly; it never fans out to everyone sharing a name.
            mentions: self.scope.agent.iter().map(PublicKey::to_hex).collect(),
        };
        prepare_message(&self.client, &params).await
    }

    async fn prepare_content(
        &self,
        channel: uuid::Uuid,
        mut prompt: prompt::Prompt,
        thread_root: Option<String>,
    ) -> Result<Event, CliError> {
        let (_, clean_text) = strip_order_up_launch_markers(&prompt.text);
        prompt.text = clean_text;
        if prompt.text.trim().is_empty() && !prompt.context.is_empty() {
            prompt.text = "User attached files.".into();
        }
        // A resent prompt reuses earlier uploads; keep each one linked in
        // the text, as on the first send.
        for media in &prompt.media {
            let url = media.iter().find_map(|field| field.strip_prefix("url "));
            if let Some(url) = url.filter(|url| !prompt.text.contains(url)) {
                prompt.text.push_str(&format!("\n![image]({url})"));
            }
        }
        if !prompt.context.is_empty()
            && prompt.text.len() + prompt.context.len() > buzz_sdk::MAX_MESSAGE_CONTENT_BYTES
        {
            return Err(CliError::Usage(
                "Buzz prompts and attachments must fit in 256 KiB".into(),
            ));
        }
        // Prepare every image before uploading any of them. A malformed later
        // attachment must not cause a partial upload or a text-only prompt.
        for (index, image) in prompt.images.iter_mut().enumerate() {
            if image.mime == "image/png" {
                image.bytes = crate::png_upload::prepare_async(std::mem::take(&mut image.bytes))
                    .await
                    .map_err(|error| {
                        CliError::Usage(format!("image {} preparation failed: {error}", index + 1))
                    })?;
            }
        }
        for image in prompt.images {
            let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&image.bytes));
            let size = image.bytes.len() as u64;
            let descriptor = self
                .client
                .upload_bytes(image.bytes)
                .await
                .map_err(|error| {
                    CliError::Other(format!("image upload failed; prompt was not sent: {error}"))
                })?;
            if descriptor.sha256 != hash
                || descriptor.size != size
                || descriptor.mime_type != image.mime
            {
                return Err(CliError::Other(
                    "image upload returned inconsistent metadata; prompt was not sent".into(),
                ));
            }
            let uploaded = url::Url::parse(&descriptor.url)
                .map_err(|_| CliError::Other("image upload returned an invalid URL".into()))?;
            let relay = url::Url::parse(self.client.relay_url())
                .map_err(|_| CliError::Other("invalid relay URL".into()))?;
            if uploaded.origin() != relay.origin()
                || uploaded.fragment().is_some()
                || !uploaded.username().is_empty()
                || uploaded.password().is_some()
            {
                return Err(CliError::Other(
                    "image upload returned a foreign URL; prompt was not sent".into(),
                ));
            }
            prompt
                .text
                .push_str(&format!("\n![image]({})", descriptor.url));
            prompt
                .media
                .push(crate::client::build_imeta_tag(&descriptor));
        }
        let event = self
            .prepare_prompt(channel, prompt.text, thread_root)
            .await?;
        // Mentions are resolved from the typed prompt, never from file contents
        // or names. Embedded resources carry bytes; their URIs are never read.
        let mut content = event.content.clone();
        content.push_str(&prompt.context);
        crate::validate::validate_message_size(&content)?;
        let mut tags = event.tags.to_vec();
        for media in prompt.media {
            tags.push(Tag::parse(media).map_err(|error| CliError::Other(error.to_string()))?);
        }
        nostr::EventBuilder::new(event.kind, content)
            .tags(tags)
            .custom_created_at(event.created_at)
            .sign_with_keys(self.client.keys())
            .map_err(|error| CliError::Other(error.to_string()))
    }

    async fn resolve_checkpoint_thread(
        &self,
        channel: uuid::Uuid,
        nonce: &str,
    ) -> Result<String, CliError> {
        let (bind_url, agent) = self.order_up_job_bind_target()?;
        resolve_order_up_checkpoint_thread(&bind_url, nonce, agent, channel).await
    }

    async fn bind_job_thread(
        &self,
        channel: uuid::Uuid,
        thread_root: &str,
        nonce: &str,
    ) -> Result<(), CliError> {
        let (bind_url, agent) = self.order_up_job_bind_target()?;
        notify_order_up_job_bind(&bind_url, nonce, agent, channel, thread_root).await
    }

    async fn submit(&self, event: Event) -> Result<(), CliError> {
        let raw = self.client.submit_event(event).await?;
        if buzz_core::RelayWriteAck::parse_strict(&raw).is_ok_and(|ack| ack.accepted) {
            Ok(())
        } else {
            Err(CliError::Relay {
                status: 400,
                body: raw,
            })
        }
    }

    async fn publish_ephemeral(&self, event: Event) -> Result<(), CliError> {
        self.client.publish_ephemeral_event(event).await.map(drop)
    }
}

impl ClientRelay {
    fn order_up_job_bind_target(&self) -> Result<(String, PublicKey), CliError> {
        let bind_url = std::env::var(ORDER_UP_JOB_BIND_URL_ENV)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CliError::Other(format!(
                    "Order Up job-bind marker present but {ORDER_UP_JOB_BIND_URL_ENV} is unset"
                ))
            })?;
        let agent = self.scope.agent.ok_or_else(|| {
            CliError::Other("Order Up job-bind marker requires single-agent acp-bridge".into())
        })?;
        Ok((bind_url, agent))
    }
}

fn now_secs() -> u64 {
    nostr::Timestamp::now().as_secs()
}

/// Keep the relay subscriptions alive, reconnecting with backoff.
async fn run_subscription(
    url: String,
    scope: Scope,
    auth_tag: Option<Tag>,
    tx: mpsc::Sender<RelayInbound>,
    channels: tokio::sync::watch::Receiver<BTreeMap<Uuid, u64>>,
) {
    supervise(tx, rand::random::<f64>, move |since, tx| {
        let (url, scope, auth_tag) = (url.clone(), scope.clone(), auth_tag.clone());
        let channels = channels.clone();
        async move {
            stream_channels(
                &url,
                &scope,
                auth_tag.as_ref(),
                since,
                &tx,
                DEADLINES,
                channels,
            )
            .await
        }
    })
    .await;
}

/// Wait before reconnect attempt `failures` (1-based): exponential from
/// [`BASE_BACKOFF`], capped at [`MAX_BACKOFF`], scaled by `jitter` in
/// `[0, 1)` to between half and all of that.
pub(crate) fn backoff_delay(failures: u32, jitter: f64) -> Duration {
    let exponent = failures.saturating_sub(1).min(16);
    let full = BASE_BACKOFF.saturating_mul(1 << exponent).min(MAX_BACKOFF);
    full.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

/// Run `connect` until the bridge stops listening. Each failure sends
/// [`RelayInbound::Down`]; from [`SURFACE_AFTER_FAILURES`] consecutive
/// failures on, each also sends [`RelayInbound::Unreachable`]. Retries never
/// stop. `jitter` returns values in `[0, 1)`.
pub(crate) async fn supervise<C, F>(
    tx: mpsc::Sender<RelayInbound>,
    mut jitter: impl FnMut() -> f64,
    mut connect: C,
) where
    C: FnMut(u64, mpsc::Sender<RelayInbound>) -> F,
    F: Future<Output = Stream>,
{
    let start = now_secs().saturating_sub(5);
    let mut live_until = start;
    let mut failures = 0u32;
    loop {
        let since = live_until.saturating_sub(RECONNECT_OVERLAP_SECS).max(start);
        let failed = match connect(since, tx.clone()).await {
            Stream::ReceiverGone => return,
            Stream::Failed(failed) => failed,
        };
        if let Some(live_at) = failed.live_at {
            // Everything up to the drop was delivered; replay only the
            // overlap before it.
            live_until = now_secs();
            if failed.live_event || live_at.elapsed() >= HEALTHY_AFTER {
                failures = 0;
            }
        }
        if tx.send(RelayInbound::Down).await.is_err() {
            return;
        }
        failures = failures.saturating_add(1);
        let delay = backoff_delay(failures, jitter());
        if failures >= SURFACE_AFTER_FAILURES {
            let message = format!(
                "acp-bridge: cannot reach the Buzz relay ({failures} failed connections in a row: {}); still retrying",
                failed.error
            );
            if tx.send(RelayInbound::Unreachable(message)).await.is_err() {
                return;
            }
        }
        eprintln!(
            "acp-bridge: relay connection lost ({}); reconnecting in {}s",
            failed.error,
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
    }
}

/// How one connection ended.
pub(crate) enum Stream {
    /// The bridge stopped listening.
    ReceiverGone,
    Failed(Failure),
}

pub(crate) struct Failure {
    pub error: String,
    /// When the subscriptions caught up, if they did.
    pub live_at: Option<Instant>,
    /// Whether a subscribed event arrived after the subscriptions caught up.
    pub live_event: bool,
}

#[cfg(test)]
async fn stream_once(
    url: &str,
    scope: &Scope,
    auth_tag: Option<&Tag>,
    since: u64,
    tx: &mpsc::Sender<RelayInbound>,
    deadlines: Deadlines,
) -> Stream {
    let (_hold, channels) = tokio::sync::watch::channel(
        scope
            .channel
            .into_iter()
            .map(|channel| (channel, since))
            .collect(),
    );
    stream_channels(url, scope, auth_tag, since, tx, deadlines, channels).await
}

async fn stream_channels(
    url: &str,
    scope: &Scope,
    auth_tag: Option<&Tag>,
    since: u64,
    tx: &mpsc::Sender<RelayInbound>,
    deadlines: Deadlines,
    mut channels: tokio::sync::watch::Receiver<BTreeMap<Uuid, u64>>,
) -> Stream {
    let mut live_at = None;
    let mut live_event = false;
    let failed = |error: String, live_at: Option<Instant>, live_event: bool| {
        Stream::Failed(Failure {
            error,
            live_at,
            live_event,
        })
    };
    let connect = NostrWsConnection::connect_authenticated(url, &scope.signer, auth_tag);
    let mut conn = match tokio::time::timeout(deadlines.connect, connect).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => return failed(e.to_string(), None, false),
        Err(_) => {
            return failed(
                format!(
                    "relay connection did not complete within {}s",
                    deadlines.connect.as_secs()
                ),
                None,
                false,
            )
        }
    };
    let current = channels.borrow_and_update().clone();
    let mut subscriptions = BTreeMap::new();
    let mut pending_eose = BTreeSet::new();
    if let Some(agent) = &scope.agent {
        let request = json!(["REQ", TELEMETRY_SUB, telemetry_filter(&scope.signer, agent)]);
        if let Err(error) = conn.send_raw(&request).await {
            return failed(error.to_string(), None, false);
        }
        pending_eose.insert(TELEMETRY_SUB.to_owned());
    }
    let typing = scope.agent.is_none();
    // Thread mode reads the owner's agents' telemetry addressed to this
    // signer once a session has a channel: the thread view shows their tool
    // calls (`acp_bridge::thread_items`).
    let mut own_telemetry = false;
    if typing && !current.is_empty() {
        let request = json!(["REQ", TELEMETRY_SUB, own_telemetry_filter(&scope.signer)]);
        if let Err(error) = conn.send_raw(&request).await {
            return failed(error.to_string(), None, false);
        }
        pending_eose.insert(TELEMETRY_SUB.to_owned());
        own_telemetry = true;
    }
    for channel in current.keys() {
        let id = format!("{THREAD_SUB}:{}", Uuid::new_v4());
        let request = json!(["REQ", id, thread_filter(&[*channel], since, typing)]);
        if let Err(error) = conn.send_raw(&request).await {
            return failed(error.to_string(), None, false);
        }
        pending_eose.insert(id.clone());
        subscriptions.insert(*channel, id);
    }

    if pending_eose.is_empty() {
        // Thread mode with no open session subscribes to nothing, so there
        // is nothing to catch up on.
        live_at = Some(Instant::now());
        if tx.send(RelayInbound::Live).await.is_err() {
            return Stream::ReceiverGone;
        }
    }
    let mut catch_up_by = Instant::now() + deadlines.catch_up;
    loop {
        let deadline = if pending_eose.is_empty() {
            Instant::now() + IDLE_READ
        } else {
            catch_up_by
        };
        let next = tokio::select! {
            changed = channels.changed() => {
                if changed.is_err() { return Stream::ReceiverGone; }
                let current = channels.borrow_and_update().clone();
                // Keep retained channels subscribed without replaying their old
                // replies. Only added channels need history/live overlap.
                let removed: Vec<_> = subscriptions.keys().filter(|channel| !current.contains_key(channel)).copied().collect();
                for channel in removed {
                    if let Some(id) = subscriptions.remove(&channel) {
                        pending_eose.remove(&id);
                        if let Err(error) = conn.send_raw(&json!(["CLOSE", id])).await {
                            return failed(error.to_string(), live_at, live_event);
                        }
                    }
                }
                let mut added = false;
                if typing && !own_telemetry && !current.is_empty() {
                    if let Err(error) = conn.send_raw(&json!(["REQ", TELEMETRY_SUB, own_telemetry_filter(&scope.signer)])).await {
                        return failed(error.to_string(), live_at, live_event);
                    }
                    pending_eose.insert(TELEMETRY_SUB.to_owned());
                    own_telemetry = true;
                    added = true;
                }
                for (channel, boundary) in current {
                    if subscriptions.contains_key(&channel) { continue; }
                    // Fresh IDs fence EOSE and CLOSED from retired subscriptions.
                    let id = format!("{THREAD_SUB}:{}", Uuid::new_v4());
                    if let Err(error) = conn.send_raw(&json!(["REQ", id, thread_filter(&[channel], boundary, typing)])).await {
                        return failed(error.to_string(), live_at, live_event);
                    }
                    pending_eose.insert(id.clone());
                    subscriptions.insert(channel, id);
                    added = true;
                }
                if added {
                    live_at = None;
                    live_event = false;
                    catch_up_by = Instant::now() + deadlines.catch_up;
                    if tx.send(RelayInbound::Down).await.is_err() { return Stream::ReceiverGone; }
                } else if pending_eose.is_empty() {
                    live_at = Some(Instant::now());
                    if tx.send(RelayInbound::Live).await.is_err() { return Stream::ReceiverGone; }
                }
                continue;
            }
            result = tokio::time::timeout_at(deadline, conn.next_event(IDLE_READ)) => result,
        };
        let next = match next {
            Ok(next) => next,
            Err(_) => {
                return failed(
                    format!(
                        "relay subscriptions did not catch up within {}s",
                        deadlines.catch_up.as_secs()
                    ),
                    live_at,
                    live_event,
                )
            }
        };
        let message = match next {
            Ok(message) => message,
            Err(WsClientError::Timeout) => {
                return failed(
                    format!("no relay traffic for {}s", IDLE_READ.as_secs()),
                    live_at,
                    live_event,
                )
            }
            Err(e) => return failed(e.to_string(), live_at, live_event),
        };
        match message {
            RelayMessage::Event { event, .. } => {
                // Relay frames deserialize without a signature check, and the
                // bridge attributes agent text and session-ended notices by
                // signer, so an unverified event is dropped here.
                if event.verify().is_err() {
                    eprintln!("acp-bridge: dropped a relay event with an invalid signature");
                    continue;
                }
                live_event |= live_at.is_some();
                if tx.send(RelayInbound::Event(event)).await.is_err() {
                    return Stream::ReceiverGone;
                }
            }
            RelayMessage::Eose { subscription_id } => {
                if pending_eose.remove(&subscription_id) && pending_eose.is_empty() {
                    live_at = Some(Instant::now());
                    if tx.send(RelayInbound::Live).await.is_err() {
                        return Stream::ReceiverGone;
                    }
                }
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id == TELEMETRY_SUB
                || subscriptions.values().any(|id| *id == subscription_id) =>
            {
                return failed(
                    format!("relay closed subscription {subscription_id}: {message}"),
                    live_at,
                    live_event,
                );
            }
            RelayMessage::Notice { message } => eprintln!("acp-bridge: relay notice: {message}"),
            _ => {}
        }
    }
}

/// The driven agent's telemetry frames addressed to the signer. Frames are
/// ephemeral, so only live ones matter.
fn telemetry_filter(signer: &Keys, agent: &PublicKey) -> serde_json::Value {
    json!({
        "kinds": [buzz_core::kind::KIND_AGENT_OBSERVER_FRAME],
        "authors": [agent.to_hex()],
        "#p": [signer.public_key().to_hex()],
        "since": now_secs().saturating_sub(10),
    })
}

/// Thread mode: telemetry frames addressed to the signer, from any author.
/// The bridge keeps only frames of the owner's own agents
/// (`thread_view::on_own_agent_frame`).
fn own_telemetry_filter(signer: &Keys) -> serde_json::Value {
    json!({
        "kinds": [buzz_core::kind::KIND_AGENT_OBSERVER_FRAME],
        "#p": [signer.public_key().to_hex()],
        "since": now_secs().saturating_sub(10),
    })
}

/// Channel messages; the bridge keeps the ones in its sessions' threads.
/// With `typing`, also the channel's typing indicators, which thread mode
/// reads as proof that a mentioned agent is still answering.
fn thread_filter(channels: &[Uuid], since: u64, typing: bool) -> serde_json::Value {
    let mut kinds = vec![
        buzz_core::kind::KIND_STREAM_MESSAGE,
        buzz_core::kind::KIND_STREAM_MESSAGE_V2,
    ];
    if typing {
        kinds.push(buzz_core::kind::KIND_TYPING_INDICATOR);
    }
    json!({
        "kinds": kinds,
        "#h": channels.iter().map(Uuid::to_string).collect::<Vec<_>>(),
        "since": since,
    })
}

const ORDER_UP_JOB_BIND_URL_ENV: &str = "ORDER_UP_JOB_BIND_URL";
const ORDER_UP_JOB_BIND_TOKEN_ENV: &str = "ORDER_UP_JOB_BIND_TOKEN";
const ORDER_UP_JOB_BIND_TOKEN_FILE_ENV: &str = "ORDER_UP_JOB_BIND_TOKEN_FILE";
const ORDER_UP_BIND_MARKER_PREFIX: &str = "<!-- order-up-bind:";
const ORDER_UP_BIND_MARKER_SUFFIX: &str = " -->";
const ORDER_UP_CHECKPOINT_MARKER: &str = "<!-- order-up-checkpoint-v1 -->";
// Allow the receiver to wait for a worker node, its storage driver and a journal.
// Keep this above the hosted 210s bind budget plus the controller process timeout.
const ORDER_UP_JOB_BIND_TIMEOUT: Duration = Duration::from_secs(240);
/// Generous ceiling for the local Order Up bind bearer token file (16 KiB).
const ORDER_UP_JOB_BIND_TOKEN_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OrderUpBindMarker {
    pub(super) nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OrderUpLaunchMarker {
    /// Ordinary hosted job launch (`<!-- order-up-bind:<32-hex> -->`).
    Bind(OrderUpBindMarker),
    /// Direct checkpoint retry (`<!-- order-up-bind:<32-hex> -->` followed by
    /// `<!-- order-up-checkpoint-v1 -->`). The second line carries no routing
    /// authority; the bridge must resolve the prior thread root from the local
    /// Order Up bind endpoint before signing.
    CheckpointRetry(OrderUpBindMarker),
}

impl OrderUpLaunchMarker {
    pub(super) fn into_nonce(self) -> String {
        match self {
            Self::Bind(marker) | Self::CheckpointRetry(marker) => marker.nonce,
        }
    }
}

pub(super) fn is_lowercase_hex_64(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

static ORDER_UP_JOB_BIND_CLIENT: std::sync::LazyLock<Result<reqwest::Client, String>> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(ORDER_UP_JOB_BIND_TIMEOUT)
            .build()
            .map_err(|err| format!("building job-bind HTTP client: {err}"))
    });

/// Strip a leading single-use Order Up bind marker line (`<!-- order-up-bind:<32-hex> -->`)
/// and optional exact second line (`<!-- order-up-checkpoint-v1 -->`) so neither
/// control line enters the channel message, agent prompt, or replay text.
pub(super) fn strip_order_up_launch_markers(text: &str) -> (Option<OrderUpLaunchMarker>, String) {
    let Some(rest) = text.strip_prefix(ORDER_UP_BIND_MARKER_PREFIX) else {
        return (None, text.to_owned());
    };
    let (line, remainder) = match rest.split_once('\n') {
        Some((l, rem)) => (l.strip_suffix('\r').unwrap_or(l), rem),
        None => (rest, ""),
    };
    let Some(nonce) = line.strip_suffix(ORDER_UP_BIND_MARKER_SUFFIX) else {
        return (None, text.to_owned());
    };
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return (None, text.to_owned());
    }
    let marker = OrderUpBindMarker {
        nonce: nonce.to_owned(),
    };
    let (second_line, after_second) = match remainder.split_once('\n') {
        Some((l, rem)) => (l.strip_suffix('\r').unwrap_or(l), rem),
        None => (remainder.strip_suffix('\r').unwrap_or(remainder), ""),
    };
    if second_line == ORDER_UP_CHECKPOINT_MARKER {
        return (
            Some(OrderUpLaunchMarker::CheckpointRetry(marker)),
            after_second.to_owned(),
        );
    }
    (
        Some(OrderUpLaunchMarker::Bind(marker)),
        remainder.to_owned(),
    )
}

async fn post_order_up_job_bind(
    raw_url: &str,
    body: &serde_json::Value,
) -> Result<(reqwest::StatusCode, serde_json::Value), CliError> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|_| CliError::Other("invalid ORDER_UP_JOB_BIND_URL".into()))?;
    let is_loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if parsed.scheme() != "http"
        || !is_loopback
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(CliError::Other(
            "ORDER_UP_JOB_BIND_URL must be a loopback http:// URL without credentials or query"
                .into(),
        ));
    }
    let client = ORDER_UP_JOB_BIND_CLIENT
        .as_ref()
        .map_err(|err| CliError::Other(err.clone()))?;
    let mut req = client
        .post(parsed)
        .header("x-order-up-local", "1")
        .json(body);
    let bind_token = if let Ok(path) = std::env::var(ORDER_UP_JOB_BIND_TOKEN_FILE_ENV) {
        let trimmed_path = path.trim().to_owned();
        if trimmed_path.is_empty() {
            None
        } else {
            let raw = tokio::task::spawn_blocking(move || -> Result<String, CliError> {
                use std::io::Read;
                let file = std::fs::File::open(&trimmed_path).map_err(|err| {
                    CliError::Other(format!("reading {ORDER_UP_JOB_BIND_TOKEN_FILE_ENV}: {err}"))
                })?;
                let mut buf = Vec::new();
                file.take(ORDER_UP_JOB_BIND_TOKEN_MAX_BYTES as u64 + 1)
                    .read_to_end(&mut buf)
                    .map_err(|err| {
                        CliError::Other(format!(
                            "reading {ORDER_UP_JOB_BIND_TOKEN_FILE_ENV}: {err}"
                        ))
                    })?;
                if buf.len() > ORDER_UP_JOB_BIND_TOKEN_MAX_BYTES {
                    return Err(CliError::Other(format!(
                        "{ORDER_UP_JOB_BIND_TOKEN_FILE_ENV} exceeds {ORDER_UP_JOB_BIND_TOKEN_MAX_BYTES} bytes"
                    )));
                }
                String::from_utf8(buf).map_err(|err| {
                    CliError::Other(format!("reading {ORDER_UP_JOB_BIND_TOKEN_FILE_ENV}: {err}"))
                })
            })
            .await
            .map_err(|err| {
                CliError::Other(format!("reading {ORDER_UP_JOB_BIND_TOKEN_FILE_ENV}: {err}"))
            })??;
            let token = raw.trim().to_owned();
            (!token.is_empty()).then_some(token)
        }
    } else {
        std::env::var(ORDER_UP_JOB_BIND_TOKEN_ENV)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
    };
    if let Some(token) = bind_token {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| CliError::Other(format!("calling Order Up job-bind callback: {err}")))?;
    let status = resp.status();
    let payload: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    Ok((status, payload))
}

/// Resolve the prior attempt's thread root from the sibling Order Up controller
/// before signing a direct checkpoint retry reply. Does not consume the nonce
/// or start any job.
async fn resolve_order_up_checkpoint_thread(
    raw_url: &str,
    nonce: &str,
    agent: PublicKey,
    channel: Uuid,
) -> Result<String, CliError> {
    let agent_hex = agent.to_hex();
    let channel_str = channel.to_string();
    let body = json!({
        "op": "resolve_checkpoint",
        "nonce": nonce,
        "agent": agent_hex,
        "channel_id": channel_str,
    });
    let (status, payload) = post_order_up_job_bind(raw_url, &body).await?;
    if status != reqwest::StatusCode::OK
        || payload
            .get("ok")
            .is_some_and(|ok| ok.as_bool() != Some(true))
    {
        let reason = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("checkpoint thread resolution refused");
        return Err(CliError::Other(format!(
            "Order Up checkpoint resolution failed (HTTP {}): {reason}",
            status.as_u16()
        )));
    }
    if let Some(resp_agent) = payload.get("agent").and_then(serde_json::Value::as_str) {
        if resp_agent != agent_hex {
            return Err(CliError::Other(
                "Order Up checkpoint resolution returned mismatched agent".into(),
            ));
        }
    }
    if let Some(resp_channel) = payload
        .get("channel_id")
        .and_then(serde_json::Value::as_str)
    {
        if resp_channel != channel_str {
            return Err(CliError::Other(
                "Order Up checkpoint resolution returned mismatched channel_id".into(),
            ));
        }
    }
    let thread_root = payload
        .get("thread_root")
        .and_then(serde_json::Value::as_str)
        .filter(|root| is_lowercase_hex_64(root))
        .ok_or_else(|| {
            CliError::Other("Order Up checkpoint resolution returned invalid thread_root".into())
        })?;
    Ok(thread_root.to_owned())
}

/// Notify the sibling Order Up controller over pod-local loopback before
/// publishing a signed mention event so `Op::JobBind` completes first.
async fn notify_order_up_job_bind(
    raw_url: &str,
    nonce: &str,
    agent: PublicKey,
    channel: Uuid,
    thread_root: &str,
) -> Result<(), CliError> {
    let body = json!({
        "nonce": nonce,
        "agent": agent.to_hex(),
        "channel_id": channel.to_string(),
        "thread_root": thread_root,
    });
    let (status, payload) = post_order_up_job_bind(raw_url, &body).await?;
    if status != reqwest::StatusCode::OK
        || payload.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
    {
        let reason = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("job binding refused");
        return Err(CliError::Other(format!(
            "Order Up pre-launch job-bind failed (HTTP {}): {reason}",
            status.as_u16()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod job_bind_tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn strip_order_up_bind_marker_accepts_only_exact_hex32_prefix() {
        let nonce = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let (found, rest) =
            strip_order_up_launch_markers(&format!("<!-- order-up-bind:{nonce} -->\nHello task"));
        assert_eq!(
            found,
            Some(OrderUpLaunchMarker::Bind(OrderUpBindMarker {
                nonce: nonce.into()
            }))
        );
        assert_eq!(rest, "Hello task");

        // Non-hex or wrong length stays untouched.
        let bad = "<!-- order-up-bind:not-hex -->\nHello";
        assert_eq!(strip_order_up_launch_markers(bad), (None, bad.to_owned()));

        // Ordinary human message stays untouched.
        let plain = "Just a normal prompt";
        assert_eq!(
            strip_order_up_launch_markers(plain),
            (None, plain.to_owned())
        );
    }

    #[tokio::test]
    async fn notify_order_up_job_bind_enforces_loopback_and_fails_closed() {
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let root = "e".repeat(64);
        let nonce = "0".repeat(32);

        // Rejects non-loopback and https URLs before making any request.
        assert!(notify_order_up_job_bind(
            "http://example.com:8741/api/v1/job-events/bind-thread",
            &nonce,
            agent,
            channel,
            &root,
        )
        .await
        .is_err());

        let seen = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let seen_ok = Arc::clone(&seen);
        let app = Router::new()
            .route(
                "/ok",
                post(
                    move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                        let seen = Arc::clone(&seen_ok);
                        async move {
                            let hdr = headers
                                .get("x-order-up-local")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            seen.lock().unwrap().push((hdr, body));
                            Json(json!({"ok": true}))
                        }
                    },
                ),
            )
            .route(
                "/deny",
                post(|| async {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        Json(json!({"ok": false, "error": "invalid nonce"})),
                    )
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        notify_order_up_job_bind(&format!("http://{addr}/ok"), &nonce, agent, channel, &root)
            .await
            .unwrap();
        {
            let recorded = seen.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, "1");
            assert_eq!(recorded[0].1["nonce"], nonce);
            assert_eq!(recorded[0].1["agent"], agent.to_hex());
            assert_eq!(recorded[0].1["channel_id"], channel.to_string());
            assert_eq!(recorded[0].1["thread_root"], root);
        }

        let err = notify_order_up_job_bind(
            &format!("http://{addr}/deny"),
            &nonce,
            agent,
            channel,
            &root,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid nonce"));
        server.abort();
    }
}
