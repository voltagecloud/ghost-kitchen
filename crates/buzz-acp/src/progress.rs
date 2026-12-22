//! Harness-posted progress summaries in public workspaces.
//!
//! While a channel turn runs in a thread, the harness posts `working` at turn
//! start, a `working` heartbeat every [`HEARTBEAT`], and `stopped` or
//! `needs-you` at turn end. It posts only when the agent's owner is a public
//! owner in the channel (`buzz_sdk::workspace_activity`), read through a
//! [`MARKER_TTL`] cache that fails closed. When the owner turns private while
//! the agent's last summary in a thread says `working`, the harness posts one
//! final `stopped` summary. See `voltage/paseo-public-workspaces.md`,
//! Decisions 1 and 2.
//!
//! Posting never fails a turn: every failure is logged and dropped.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_sdk::progress::{self, State};
use futures_util::future::BoxFuture;
use nostr::{Event, EventId, Keys, PublicKey, Tag, Timestamp};
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;

/// How long a marker read stays valid for one channel.
pub(crate) const MARKER_TTL: Duration = Duration::from_secs(60);
/// Interval of the `working` heartbeat while a turn runs.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(300);
const MAX_CACHED_MARKERS: usize = 512;
const MAX_CACHED_PAUSES: usize = 512;

const START_TEXT: &str = "Started a turn.";
const HEARTBEAT_TEXT: &str = "Still working.";
const STOPPED_TEXT: &str = "Turn ended.";
const PRIVATE_TEXT: &str = "activity made private";
const PAUSED_FALLBACK: &str = "paused by a member";
const NEEDS_YOU_FALLBACK: &str = "Needs a decision from the owner. See the thread.";

/// The relay operations the reporter needs.
pub(crate) trait Relay: Send + Sync {
    /// Whether `owner` is a public owner in `channel` now, from a strong read
    /// of the owner's workspace records. An error means unknown.
    fn public_owner(&self, owner: PublicKey, channel: Uuid) -> BoxFuture<'_, Result<bool, String>>;
    /// Publish a signed event.
    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>>;
}

impl Relay for crate::relay::RestClient {
    fn public_owner(&self, owner: PublicKey, channel: Uuid) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async move {
            let heads = self
                .strong_events(buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION, &[owner])
                .await?;
            let authors: Vec<PublicKey> = std::iter::once(owner)
                .chain(buzz_sdk::workspace_activity::granted_gateways(
                    owner, &heads,
                ))
                .collect();
            let records = self
                .strong_events(buzz_core::kind::KIND_PROJECT, &authors)
                .await?;
            Ok(buzz_sdk::workspace_activity::is_public_owner(
                &owner, channel, &records,
            ))
        })
    }

    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let reply = self.submit_event(&event).await.map_err(|e| e.to_string())?;
            if reply["accepted"] == true {
                Ok(())
            } else {
                Err(format!("relay refused the summary: {reply}"))
            }
        })
    }
}

impl crate::relay::RestClient {
    /// Every event of `kind` by `authors`, read with strong consistency.
    async fn strong_events(&self, kind: u32, authors: &[PublicKey]) -> Result<Vec<Event>, String> {
        let authors: Vec<String> = authors.iter().map(PublicKey::to_hex).collect();
        self.query_raw_all(serde_json::json!({
            "consistency": "strong",
            "kinds": [kind],
            "authors": authors,
        }))
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|value| serde_json::from_value(value).map_err(|e| format!("invalid event: {e}")))
        .collect()
    }
}

/// The agent's summary state in one thread.
#[derive(Default)]
struct Thread {
    /// State and time of the agent's newest posted summary.
    last: Option<(State, u64)>,
    /// The newest summary the rate rule held back, waiting for its slot.
    pending: Option<(State, String)>,
}

#[derive(Default)]
struct BoundedPauses {
    entries: HashMap<(Uuid, EventId), String>,
    order: VecDeque<(Uuid, EventId)>,
}

impl BoundedPauses {
    fn insert(&mut self, key: (Uuid, EventId), text: String) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = text;
            return;
        }
        self.entries.insert(key, text);
        self.order.push_back(key);
        while self.entries.len() > MAX_CACHED_PAUSES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &(Uuid, EventId)) -> Option<String> {
        let removed = self.entries.remove(key);
        if removed.is_some() {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
        }
        removed
    }
}

/// Posts this agent's progress summaries. One per harness, shared by turns.
pub(crate) struct Reporter {
    relay: Arc<dyn Relay>,
    keys: Keys,
    auth: Tag,
    owner: PublicKey,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    markers: Mutex<HashMap<Uuid, (Instant, bool)>>,
    threads: Mutex<HashMap<(Uuid, EventId), Thread>>,
    /// End text for a running turn that a thread pause cancels.
    pauses: Mutex<BoundedPauses>,
}

impl Reporter {
    /// A reporter for an agent with a valid NIP-OA `auth` tag; its attested
    /// owner is the owner whose marker counts. Without the tag, readers would
    /// ignore the summaries, so there is no reporter.
    pub(crate) fn from_rest(rest: &crate::relay::RestClient) -> Option<Arc<Self>> {
        let json = rest.auth_tag_json.as_deref()?;
        let owner = buzz_sdk::nip_oa::verify_auth_tag(json, &rest.keys.public_key()).ok()?;
        let auth = buzz_sdk::nip_oa::parse_auth_tag(json).ok()?;
        Some(Arc::new(Self::new(
            Arc::new(rest.clone()),
            rest.keys.clone(),
            auth,
            owner,
            Box::new(|| Timestamp::now().as_secs()),
        )))
    }

    fn new(
        relay: Arc<dyn Relay>,
        keys: Keys,
        auth: Tag,
        owner: PublicKey,
        clock: Box<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        Self {
            relay,
            keys,
            auth,
            owner,
            clock,
            markers: Mutex::default(),
            threads: Mutex::default(),
            pauses: Mutex::default(),
        }
    }

    /// Start reporting a turn in `channel`'s thread `root`: `working` now,
    /// a heartbeat every [`HEARTBEAT`], and the end state when the returned
    /// [`Turn`] finishes or drops. Runs in the background.
    pub(crate) fn begin_turn(self: &Arc<Self>, channel: Uuid, root: EventId) -> Turn {
        let (end, rx) = oneshot::channel();
        tokio::spawn(Arc::clone(self).run_turn(channel, root, rx));
        Turn { end: Some(end) }
    }

    async fn run_turn(
        self: Arc<Self>,
        channel: Uuid,
        root: EventId,
        mut end: oneshot::Receiver<(State, String)>,
    ) {
        self.report(channel, root, State::Working, START_TEXT).await;
        let mut beat = Instant::now();
        // Recheck the marker once per cache period, so a flip to private
        // ends an open `working` summary within about a minute.
        let mut ticks = tokio::time::interval_at(Instant::now() + MARKER_TTL, MARKER_TTL);
        loop {
            tokio::select! {
                end = &mut end => {
                    let (state, text) = end.unwrap_or((State::Stopped, STOPPED_TEXT.into()));
                    let paused = self
                        .pauses
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&(channel, root));
                    let (state, text) = match paused {
                        Some(text) => (State::Stopped, text),
                        None => (state, text),
                    };
                    self.report(channel, root, state, &text).await;
                    return;
                }
                _ = ticks.tick() => {
                    if beat.elapsed() >= HEARTBEAT {
                        beat = Instant::now();
                        self.report(channel, root, State::Working, HEARTBEAT_TEXT).await;
                    } else {
                        self.recheck(channel, root).await;
                    }
                }
            }
        }
    }

    /// A person paused the thread: report `stopped` with `paused by <name>`.
    /// A running turn reports it when the cancel ends it; otherwise it posts
    /// now, under the usual marker and rate rules.
    pub(crate) async fn paused(
        self: &Arc<Self>,
        channel: Uuid,
        root: EventId,
        by: &str,
        turn_running: bool,
    ) {
        let text = paused_text(by);
        if turn_running {
            self.pauses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((channel, root), text);
        } else {
            self.report(channel, root, State::Stopped, &text).await;
        }
    }

    /// The thread resumed: forget a pause text that no turn used, so the
    /// next turn ends with its own text.
    pub(crate) async fn resumed(&self, channel: Uuid, root: EventId) {
        self.pauses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(channel, root));
    }

    /// Whether the owner is public in `channel`, cached for [`MARKER_TTL`].
    /// A failed read is private and is not cached, so the next check retries.
    async fn is_public(&self, channel: Uuid) -> bool {
        {
            let markers = self
                .markers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((at, public)) = markers.get(&channel) {
                if at.elapsed() < MARKER_TTL {
                    return *public;
                }
            }
        }
        match self.relay.public_owner(self.owner, channel).await {
            Ok(public) => {
                let mut markers = self
                    .markers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !markers.contains_key(&channel) && markers.len() >= MAX_CACHED_MARKERS {
                    markers.retain(|_, (at, _)| at.elapsed() < MARKER_TTL);
                    while markers.len() >= MAX_CACHED_MARKERS {
                        let Some((&oldest_key, _)) = markers.iter().min_by_key(|(_, (at, _))| *at)
                        else {
                            break;
                        };
                        markers.remove(&oldest_key);
                    }
                }
                markers.insert(channel, (Instant::now(), public));
                public
            }
            Err(error) => {
                tracing::warn!(
                    channel_id = %channel,
                    "activity marker read failed; treating the owner as private: {error}"
                );
                false
            }
        }
    }

    /// Post a summary when the owner is public and the rate rule allows it.
    /// A summary the rate rule holds back replaces any older held one and
    /// posts when its slot opens.
    pub(crate) async fn report(
        self: &Arc<Self>,
        channel: Uuid,
        root: EventId,
        state: State,
        text: &str,
    ) {
        let public = self.is_public(channel).await;
        let now = (self.clock)();
        let signed = {
            let mut threads = self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Forget threads whose state no longer matters: nothing held, and no
            // open `working` summary or rate window.
            threads.retain(|_, thread| {
                thread.pending.is_some()
                    || thread.last.is_some_and(|(state, at)| {
                        state == State::Working || now.saturating_sub(at) < progress::RATE_SECS
                    })
            });
            let thread = threads.entry((channel, root)).or_default();
            if !public {
                Some(Self::close_private(&self.signer(), thread, channel, root))
            } else if let Some(wait) = progress::wait_secs(thread.last, state, now) {
                if thread.pending.replace((state, text.to_string())).is_none() {
                    let reporter = Arc::clone(self);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        let pending = reporter
                            .threads
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_mut(&(channel, root))
                            .and_then(|thread| thread.pending.take());
                        if let Some((state, text)) = pending {
                            reporter.report_later(channel, root, state, text).await;
                        }
                    });
                }
                None
            } else {
                thread.pending = None;
                Some(self.signer().sign(thread, channel, root, state, text))
            }
        };
        if let Some(signed) = signed {
            self.publish(signed).await;
        }
    }

    /// [`report`](Self::report) behind a `Send` box, for the held summary's
    /// own task.
    fn report_later(
        self: Arc<Self>,
        channel: Uuid,
        root: EventId,
        state: State,
        text: String,
    ) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.report(channel, root, state, &text).await })
    }

    /// Recheck the marker and end an open `working` summary if the owner
    /// turned private.
    async fn recheck(&self, channel: Uuid, root: EventId) {
        if self.is_public(channel).await {
            return;
        }
        let signed = {
            let mut threads = self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let thread = threads.entry((channel, root)).or_default();
            Self::close_private(&self.signer(), thread, channel, root)
        };
        self.publish(signed).await;
    }

    /// The owner is private: post nothing new, but end an open `working`
    /// summary so no row stays working.
    fn close_private(
        signer: &Signer<'_>,
        thread: &mut Thread,
        channel: Uuid,
        root: EventId,
    ) -> Option<Signed> {
        thread.pending = None;
        matches!(thread.last, Some((State::Working, _)))
            .then(|| signer.sign(thread, channel, root, State::Stopped, PRIVATE_TEXT))
            .flatten()
    }

    fn signer(&self) -> Signer<'_> {
        Signer {
            keys: &self.keys,
            auth: &self.auth,
            now: (self.clock)(),
        }
    }

    /// Publish a summary signed under the lock, after the lock is released,
    /// so a slow relay does not hold up the agent's other threads. A failed
    /// publish gives the reserved rate slot back, unless a newer summary has
    /// taken it since.
    async fn publish(&self, signed: Option<Signed>) {
        let Some(signed) = signed else { return };
        let Signed {
            event,
            channel,
            root,
            last,
            previous,
        } = signed;
        if let Err(error) = self.relay.publish(event).await {
            tracing::warn!(
                channel_id = %channel,
                root = %root,
                state = %last.0,
                "progress summary not posted: {error}"
            );
            if let Some(thread) = self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_mut(&(channel, root))
            {
                if thread.last == Some(last) {
                    thread.last = previous;
                }
            }
        }
    }
}

/// What [`Reporter`] needs to sign a summary while it holds the lock.
struct Signer<'a> {
    keys: &'a Keys,
    auth: &'a Tag,
    now: u64,
}

impl Signer<'_> {
    /// Sign a summary and reserve its rate slot in `thread`.
    fn sign(
        &self,
        thread: &mut Thread,
        channel: Uuid,
        root: EventId,
        state: State,
        text: &str,
    ) -> Option<Signed> {
        let event = progress::build(channel, root, state, None, text)
            .map_err(|e| e.to_string())
            .and_then(|builder| {
                builder
                    .tag(self.auth.clone())
                    .custom_created_at(Timestamp::from(self.now))
                    .sign_with_keys(self.keys)
                    .map_err(|e| e.to_string())
            });
        match event {
            Ok(event) => {
                let last = (state, self.now);
                Some(Signed {
                    event,
                    channel,
                    root,
                    last,
                    previous: thread.last.replace(last),
                })
            }
            Err(error) => {
                tracing::warn!(
                    channel_id = %channel,
                    root = %root,
                    state = %state,
                    "progress summary not posted: {error}"
                );
                None
            }
        }
    }
}

/// A summary signed under the lock, waiting to be published.
struct Signed {
    event: Event,
    channel: Uuid,
    root: EventId,
    /// The rate slot it reserved.
    last: (State, u64),
    /// The thread's slot before it, restored when publishing fails.
    previous: Option<(State, u64)>,
}

/// A running turn's reporting. Finish it with the turn's text; dropping it
/// unfinished (cancel, error, panic) reports `stopped`.
pub(crate) struct Turn {
    end: Option<oneshot::Sender<(State, String)>>,
}

impl Turn {
    /// Report the turn's end: `needs-you` with the decision when the turn's
    /// text starts with `Needs you: <decision>`, otherwise `stopped`.
    pub(crate) fn finish(mut self, turn_text: &str) {
        let end = match progress::needs_you(turn_text) {
            Some(decision) => (State::NeedsYou, summary_text(decision)),
            None => (State::Stopped, STOPPED_TEXT.to_string()),
        };
        if let Some(tx) = self.end.take() {
            let _ = tx.send(end);
        }
    }
}

/// `paused by <name>`, cut to the length limit, or with a neutral name when
/// the name breaks a content rule (an `@`, for example).
fn paused_text(by: &str) -> String {
    let text: String = format!("paused by {by}")
        .chars()
        .take(progress::MAX_TEXT_CHARS)
        .collect();
    if progress::validate_text(&text).is_ok() {
        text
    } else {
        PAUSED_FALLBACK.to_string()
    }
}

/// A decision as summary text: cut to the length limit, or a fixed text when
/// it breaks another content rule.
fn summary_text(decision: &str) -> String {
    let text: String = decision.chars().take(progress::MAX_TEXT_CHARS).collect();
    if progress::validate_text(&text).is_ok() {
        text
    } else {
        NEEDS_YOU_FALLBACK.to_string()
    }
}

#[cfg(test)]
#[path = "progress_tests.rs"]
pub(crate) mod tests;
