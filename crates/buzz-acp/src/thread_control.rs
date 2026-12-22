//! Thread stop and resume controls in a bound thread session (Decision 5 of
//! `voltage/paseo-public-workspaces.md`, "Stop control" and "While paused").
//!
//! Any person in the channel can pause every agent in a thread with a
//! `["buzz-thread-control", "1", "stop"]` reply, and resume them with
//! `resume`. A stop always takes effect and wins a tie; each person can
//! resume at most once a minute (`buzz_sdk::thread_control::paused_by`). Who
//! counts as a human is
//! `buzz_sdk::sharing::human::human_principal`, the same rule the Paseo panels
//! read through `buzz paseo channel-members show`: a live gateway counts as its
//! owner; a gateway whose delegation is revoked or expired counts as nobody.
//!
//! While paused, the session's queue holds every event: a result (a handoff
//! return or a build/test completion) waits in arrival order and dispatches
//! after resume, before any later work. No wake receipt is reserved while it
//! waits, because receipts are reserved at dispatch. New work is not run: it
//! is removed from the queue, and the thread gets one notice per minute that
//! links it. A stop cancels the running turn through the existing cancel
//! path, which drops its batch, so the turn is not restarted on resume.
//!
//! At startup the queue holds the thread until its controls are read, back to
//! a minute before the newest stop, so a stop sent before or during startup
//! is honored and the resume limit sees what every reader sees. The thread
//! subscription (`ChannelFilter::thread_controls`) opens before that read, so
//! the two overlap.
//!
//! Not here yet (tracked as follow-up work): the startup re-read of results
//! that arrived before a restart, the open-handoff part of the long-pause
//! rule, and the `Ended while paused` notice.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_sdk::sharing::human::{human_principal, Human};
use buzz_sdk::sharing::policy::Error as PolicyError;
use buzz_sdk::thread_control::{self, Action, Control, RESUME_INTERVAL_SECS};
use futures_util::future::BoxFuture;
use nostr::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, Timestamp, ToBech32};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;
use uuid::Uuid;

use crate::queue::{EventQueue, QueuedEvent};
use crate::scope::SessionScope;

/// Attempts to judge one control when the relay is unavailable: about a
/// minute in all, doubling from [`VERIFY_RETRY`].
const VERIFY_ATTEMPTS: u32 = 6;
/// First wait between those attempts.
const VERIFY_RETRY: Duration = Duration::from_secs(2);
/// Most controls judged at once. A flood beyond this is dropped and logged.
const MAX_JUDGING: usize = 32;
/// Maximum refused event IDs queued for a single batched pause notice.
const MAX_PENDING_NOTICES: usize = 256;
/// Thread events per startup read page.
const STARTUP_SCAN: usize = 500;
/// Startup read pages: the newest page, then older ones until the read
/// covers a minute before the newest stop. A read that stops short leaves a
/// resume it cannot prove counts uncounted, so the thread shows paused.
const STARTUP_PAGES: usize = 4;
/// Distinct control signers the startup read judges, newest first. Each
/// signer is judged once; the controls of signers past this are ignored.
const STARTUP_SIGNERS: usize = 32;
/// Most human controls kept for the decision. Past this the oldest are
/// dropped, and the read counts as complete only after them.
const MAX_KEPT: usize = 512;
/// At most one `Paused: not started` notice per thread in this period.
pub(crate) const NOTICE_EVERY: Duration = Duration::from_secs(60);
/// A paused session that holds a result stays alive for at most this long
/// after the pause began (decision D4), then ends through the idle exit.
pub(crate) const OWED_BOUND: Duration = Duration::from_secs(60 * 60);

/// The relay operations the controls need.
pub(crate) trait Relay: Send + Sync {
    /// One strong read of `filter`; any failure is `Err`.
    fn query(&self, filter: Value) -> BoxFuture<'_, Result<Vec<Event>, ()>>;
    /// The relay's own key, which signs membership lists and rosters.
    fn relay_key(&self) -> BoxFuture<'_, Result<PublicKey, ()>>;
    /// Publish a signed event.
    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>>;
}

impl Relay for crate::relay::RestClient {
    fn query(&self, mut filter: Value) -> BoxFuture<'_, Result<Vec<Event>, ()>> {
        Box::pin(async move {
            filter["consistency"] = json!("strong");
            let response = self.query_raw(&[filter]).await.map_err(|_| ())?;
            serde_json::from_value(response).map_err(|_| ())
        })
    }

    fn relay_key(&self) -> BoxFuture<'_, Result<PublicKey, ()>> {
        Box::pin(async move {
            self.relay_self()
                .await
                .ok()
                .flatten()
                .and_then(|key| PublicKey::from_hex(&key).ok())
                .ok_or(())
        })
    }

    fn publish(&self, event: Event) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let reply = self.submit_event(&event).await.map_err(|e| e.to_string())?;
            if reply["accepted"] == true {
                Ok(())
            } else {
                Err(format!("relay refused the notice: {reply}"))
            }
        })
    }
}

/// The person a counted control speaks for: equal by key, so a person's
/// devices and live gateway share one resume limit.
#[derive(Debug, Clone)]
pub(crate) struct Person(Human);

impl PartialEq for Person {
    fn eq(&self, other: &Self) -> bool {
        self.0.key == other.0.key
    }
}

/// What the startup read found.
pub(crate) struct Startup {
    /// The thread's controls from humans, each with the person it counts as.
    controls: Vec<(Control, Human)>,
    /// The second from which the read has every control of the thread.
    complete_from: u64,
}

/// A judged control, sent back to the main loop.
pub(crate) enum Verdict {
    /// The startup read finished. `None`: the read failed, and the thread
    /// starts unpaused.
    Startup(Option<Startup>),
    /// A live control and its author's verdict; `None` is not a human.
    Live(Control, Option<Human>),
}

/// What the main loop must do after [`ThreadControls::apply`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// Nothing changed.
    None,
    /// The thread is now paused by the named person: hold the queue, cancel
    /// the running turn, refuse queued new work.
    Paused { by: String },
    /// The thread runs again: release the queue.
    Resumed,
}

/// The pause state of the one thread a bound session serves.
pub(crate) struct ThreadControls {
    channel: Uuid,
    root: EventId,
    scope: SessionScope,
    relay: Arc<dyn Relay>,
    keys: Keys,
    verdicts: mpsc::UnboundedSender<Verdict>,
    /// The thread's human controls known so far, at most [`MAX_KEPT`].
    counted: Vec<(Control, Person)>,
    /// The second from which `counted` has every control of the thread.
    complete_from: u64,
    /// Whether the startup read has finished.
    started: bool,
    /// When the current pause began.
    paused_at: Option<Instant>,
    notices: Arc<Mutex<Notices>>,
    /// Controls being judged now, bounded by [`MAX_JUDGING`].
    judging: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
struct Notices {
    last: Option<Instant>,
    pending: Vec<EventId>,
    scheduled: bool,
}

impl ThreadControls {
    /// Controls for the bound thread `root` in `channel`. The receiver
    /// yields verdicts for [`apply`](Self::apply).
    pub(crate) fn new(
        channel: Uuid,
        root: EventId,
        relay: Arc<dyn Relay>,
        keys: Keys,
    ) -> (Self, mpsc::UnboundedReceiver<Verdict>) {
        let (verdicts, rx) = mpsc::unbounded_channel();
        let scope = SessionScope::Thread {
            channel_id: channel,
            root_event_id: root.to_hex(),
        };
        (
            Self {
                channel,
                root,
                scope,
                relay,
                keys,
                verdicts,
                counted: Vec::new(),
                complete_from: 0,
                started: false,
                paused_at: None,
                notices: Arc::default(),
                judging: Arc::default(),
            },
            rx,
        )
    }

    /// The bound thread's queue scope.
    pub(crate) fn scope(&self) -> &SessionScope {
        &self.scope
    }

    /// Hold the thread in `queue` and read its newest control. Call once,
    /// after the thread subscription is open.
    pub(crate) fn start(&self, queue: &mut EventQueue) {
        queue.pause(&self.scope);
        let (relay, channel, root, tx) = (
            Arc::clone(&self.relay),
            self.channel,
            self.root,
            self.verdicts.clone(),
        );
        tokio::spawn(async move {
            let found = startup_read(relay.as_ref(), channel, root).await;
            let _ = tx.send(Verdict::Startup(found));
        });
    }

    /// Judge `event` if it is a control for this thread. Returns whether it
    /// was one, so the caller never treats it as a prompt.
    pub(crate) fn observe(&self, event: &Event) -> bool {
        let Some(control) = thread_control::parse(event) else {
            return false;
        };
        if control.channel != self.channel || control.root != self.root {
            return true;
        }
        use std::sync::atomic::Ordering;
        if self.judging.fetch_add(1, Ordering::SeqCst) >= MAX_JUDGING {
            self.judging.fetch_sub(1, Ordering::SeqCst);
            tracing::warn!(control = %control.id, "too many thread controls being judged; dropped");
            return true;
        }
        let (relay, tx, judging) = (
            Arc::clone(&self.relay),
            self.verdicts.clone(),
            Arc::clone(&self.judging),
        );
        tokio::spawn(async move {
            let human = judge(relay.as_ref(), &control).await;
            judging.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(Verdict::Live(control, human));
        });
        true
    }

    /// Apply a verdict: add a human control, then decide the state again
    /// from every control kept, so verdicts may arrive in any order.
    pub(crate) fn apply(&mut self, verdict: Verdict, queue: &mut EventQueue) -> Change {
        let was_paused = self.is_paused();
        let found = match verdict {
            Verdict::Startup(found) => {
                self.started = true;
                let found = found.unwrap_or(Startup {
                    controls: Vec::new(),
                    complete_from: 0,
                });
                self.complete_from = found.complete_from;
                found.controls
            }
            Verdict::Live(control, human) => {
                human.map(|human| (control, human)).into_iter().collect()
            }
        };
        for (control, human) in found {
            if !self.counted.iter().any(|(kept, _)| kept.id == control.id) {
                self.counted.push((control, Person(human)));
            }
        }
        self.keep_bounded();
        let paused = self.is_paused();
        if paused || !self.started {
            queue.pause(&self.scope);
        } else {
            queue.resume(&self.scope);
        }
        match (was_paused, paused) {
            (false, true) => {
                self.paused_at = Some(Instant::now());
                Change::Paused {
                    by: self.paused_by().unwrap_or_default(),
                }
            }
            (true, false) => {
                self.paused_at = None;
                Change::Resumed
            }
            _ => Change::None,
        }
    }

    /// Drop the oldest controls past [`MAX_KEPT`], but never the newest
    /// stop; the decision then counts as complete only after them.
    fn keep_bounded(&mut self) {
        if self.counted.len() <= MAX_KEPT {
            return;
        }
        self.counted.sort_by(|a, b| b.0.decides_over(&a.0));
        let stop = self
            .counted
            .iter()
            .position(|(c, _)| c.action == Action::Stop);
        if let Some(stop) = stop.filter(|&i| i >= MAX_KEPT) {
            self.counted.swap(stop, MAX_KEPT - 1);
        }
        for (dropped, _) in self.counted.drain(MAX_KEPT..) {
            self.complete_from = self.complete_from.max(dropped.created_at + 1);
        }
    }

    /// The stop that pauses the thread, if any.
    fn pause(&self) -> Option<&(Control, Person)> {
        thread_control::paused_by(&self.counted, self.complete_from)
    }

    /// Whether a human control paused the thread.
    pub(crate) fn is_paused(&self) -> bool {
        self.pause().is_some()
    }

    /// The name of the person who paused the thread.
    pub(crate) fn paused_by(&self) -> Option<String> {
        self.pause().map(|(_, person)| person_name(&person.0))
    }

    /// Whether the paused session must stay alive: it holds a result and
    /// the pause is younger than [`OWED_BOUND`].
    pub(crate) fn owes_results(&self, queue: &EventQueue) -> bool {
        self.paused_at.is_some_and(|at| at.elapsed() < OWED_BOUND)
            && queue.any_queued(&self.scope, is_result)
    }

    /// Remove queued new work from the paused thread and post the notice
    /// that links it. Results stay queued.
    pub(crate) fn refuse_queued(&self, queue: &mut EventQueue) {
        let mut refused: Vec<EventId> = queue
            .take_queued(&self.scope, is_result)
            .into_iter()
            .map(|queued| queued.event.id)
            .collect();
        refused.extend(self.drop_cancelled(queue));
        self.refuse(refused);
    }

    /// Drop the new work of an interrupted turn's batch, which a steer or
    /// interrupt may have requeued after the pause. The turn it belonged to
    /// is not restarted. Returns the ids of the new work merged into it.
    pub(crate) fn drop_cancelled(&self, queue: &mut EventQueue) -> Vec<EventId> {
        queue
            .take_cancelled(&self.scope, |event| {
                result_parts(&event.prompt_tag, &event.event)
            })
            .into_iter()
            .map(|event| event.event.id)
            .collect()
    }

    /// Whether an arriving event for the paused thread must be refused
    /// instead of queued.
    pub(crate) fn refuses(&self, scope: &SessionScope, event: &Event) -> bool {
        self.is_paused()
            && *scope == self.scope
            && !matches!(buzz_sdk::sharing::task::completion(event), Ok(Some(_)))
    }

    /// Post one `Paused: not started` notice per [`NOTICE_EVERY`] for the
    /// thread, linking every refused event since the last one.
    pub(crate) fn refuse(&self, ids: Vec<EventId>) {
        if ids.is_empty() {
            return;
        }
        let wait = {
            let mut state = self
                .notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in ids {
                if state.pending.len() >= MAX_PENDING_NOTICES {
                    break;
                }
                if !state.pending.contains(&id) {
                    state.pending.push(id);
                }
            }
            if state.scheduled {
                return;
            }
            state.scheduled = true;
            state
                .last
                .map(|last| NOTICE_EVERY.saturating_sub(last.elapsed()))
                .unwrap_or_default()
        };
        let (notices, relay, keys, channel, root) = (
            Arc::clone(&self.notices),
            Arc::clone(&self.relay),
            self.keys.clone(),
            self.channel,
            self.root,
        );
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let pending = {
                let mut state = notices
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.scheduled = false;
                state.last = Some(Instant::now());
                std::mem::take(&mut state.pending)
            };
            match not_started_notice(&keys, channel, root, &pending) {
                Ok(event) => {
                    if let Err(error) = relay.publish(event).await {
                        tracing::warn!(channel_id = %channel, "pause notice not posted: {error}");
                    }
                }
                Err(error) => {
                    tracing::warn!(channel_id = %channel, "pause notice not built: {error}")
                }
            }
        });
    }
}

/// A queued result: a signed handoff return, or a build or test completion.
/// Everything else is new work.
pub(crate) fn is_result(queued: &QueuedEvent) -> bool {
    result_parts(&queued.prompt_tag, &queued.event)
}

fn result_parts(prompt_tag: &str, event: &Event) -> bool {
    prompt_tag == crate::job_notifications::PROMPT_TAG
        || matches!(buzz_sdk::sharing::task::completion(event), Ok(Some(_)))
}

/// The name a pause shows: the person's profile name, else a short npub.
fn person_name(human: &Human) -> String {
    human.name.clone().unwrap_or_else(|| {
        let npub = human.key.to_bech32().unwrap_or_else(|_| human.key.to_hex());
        npub.chars().take(12).collect()
    })
}

/// Judge a control's author, retrying an unavailable relay a few times. A
/// denial or an exhausted retry is not a human; the reason is logged.
async fn judge(relay: &dyn Relay, control: &Control) -> Option<Human> {
    for attempt in 1..=VERIFY_ATTEMPTS {
        let verdict = match relay.relay_key().await {
            Ok(relay_key) => {
                human_principal(
                    |filter| relay.query(filter),
                    relay_key,
                    control.channel,
                    control.author,
                    Timestamp::now().as_secs(),
                )
                .await
            }
            Err(()) => Err(PolicyError::Unavailable),
        };
        match verdict {
            Ok(human) => return Some(human),
            Err(PolicyError::Denied(reason)) => {
                tracing::info!(
                    control = %control.id,
                    author = %control.author,
                    "thread control ignored: {reason}"
                );
                return None;
            }
            Err(PolicyError::Unavailable) if attempt < VERIFY_ATTEMPTS => {
                tokio::time::sleep(VERIFY_RETRY * 2u32.pow(attempt - 1)).await;
            }
            Err(PolicyError::Unavailable) => {}
        }
    }
    tracing::warn!(
        control = %control.id,
        "thread control ignored: its author could not be checked"
    );
    None
}

/// One startup page of thread events, retried like a judgment. `None` when
/// the relay stayed unavailable.
async fn startup_page(relay: &dyn Relay, filter: &Value) -> Option<Vec<Event>> {
    for attempt in 1..=VERIFY_ATTEMPTS {
        match relay.query(filter.clone()).await {
            Ok(found) => return Some(found),
            Err(()) if attempt < VERIFY_ATTEMPTS => tokio::time::sleep(VERIFY_RETRY).await,
            Err(()) => {}
        }
    }
    None
}

/// The thread's human controls, read newest first back to
/// [`RESUME_INTERVAL_SECS`] before the newest human stop, with the second
/// from which the read has every control. `None` when the first page cannot
/// be read: the thread then starts unpaused.
async fn startup_read(relay: &dyn Relay, channel: Uuid, root: EventId) -> Option<Startup> {
    let mut filter = json!({
        "kinds": [9],
        "#h": [channel.to_string()],
        "#e": [root.to_hex()],
        "limit": STARTUP_SCAN,
    });
    let Some(first) = startup_page(relay, &filter).await else {
        tracing::warn!(
            channel_id = %channel,
            "thread controls could not be read at startup; starting unpaused"
        );
        return None;
    };
    let mut read = StartupRead::default();
    let mut page = first;
    for pages in 1.. {
        let full = page.len() >= STARTUP_SCAN;
        read.add(&page, channel, root);
        read.judge(relay).await;
        let oldest = page.iter().map(|e| e.created_at.as_secs()).min();
        read.complete_from = match (full, oldest) {
            (true, Some(oldest)) => read.complete_from.min(oldest + 1),
            _ => filter["since"].as_u64().unwrap_or(0),
        };
        // Every resume after the newest stop needs the minute before it.
        let Some(target) = read
            .newest_stop()
            .map(|at| at.saturating_sub(RESUME_INTERVAL_SECS - 1))
        else {
            break;
        };
        if read.complete_from <= target || pages == STARTUP_PAGES {
            break;
        }
        // `until` is inclusive: the oldest second may hold more events.
        filter["until"] = json!(read.complete_from - 1);
        filter["since"] = json!(target);
        match startup_page(relay, &filter).await {
            Some(next) => page = next,
            None => break,
        }
    }
    if read
        .newest_stop()
        .is_some_and(|at| read.complete_from > at.saturating_sub(RESUME_INTERVAL_SECS - 1))
    {
        tracing::warn!(
            channel_id = %channel,
            "thread controls read only partly at startup; a resume it cannot check does not count"
        );
    }
    Some(Startup {
        controls: read.controls(),
        complete_from: read.complete_from,
    })
}

/// The startup read so far: well-formed controls by id, and each signer's
/// verdict, judged once.
struct StartupRead {
    controls: std::collections::HashMap<EventId, Control>,
    signers: std::collections::HashMap<PublicKey, Option<Human>>,
    complete_from: u64,
}

impl Default for StartupRead {
    fn default() -> Self {
        Self {
            controls: Default::default(),
            signers: Default::default(),
            complete_from: u64::MAX,
        }
    }
}

impl StartupRead {
    /// Add the thread's controls from `events`.
    fn add(&mut self, events: &[Event], channel: Uuid, root: EventId) {
        for control in events.iter().filter_map(thread_control::parse) {
            if control.channel == channel && control.root == root {
                self.controls.insert(control.id, control);
            }
        }
    }

    /// Judge signers not judged yet, newest control first, up to
    /// [`STARTUP_SIGNERS`] in all.
    async fn judge(&mut self, relay: &dyn Relay) {
        let mut newest: Vec<&Control> = self.controls.values().collect();
        newest.sort_by(|a, b| b.decides_over(a));
        let mut pending = Vec::new();
        for control in newest {
            if self.signers.len() + pending.len() >= STARTUP_SIGNERS {
                break;
            }
            if !self.signers.contains_key(&control.author)
                && !pending.iter().any(|c: &Control| c.author == control.author)
            {
                pending.push(*control);
            }
        }
        for control in pending {
            let human = judge(relay, &control).await;
            self.signers.insert(control.author, human);
        }
    }

    /// The controls whose signer is a human, with that human.
    fn controls(&self) -> Vec<(Control, Human)> {
        self.controls
            .values()
            .filter_map(|c| Some((*c, self.signers.get(&c.author)?.clone()?)))
            .collect()
    }

    /// The `created_at` of the newest human stop.
    fn newest_stop(&self) -> Option<u64> {
        self.controls()
            .into_iter()
            .filter(|(c, _)| c.action == Action::Stop)
            .map(|(c, _)| c.created_at)
            .max()
    }
}

/// `Paused: not started: <links>. Send again after resume.` as a thread
/// reply. No `p` tag, so it wakes nobody.
fn not_started_notice(
    keys: &Keys,
    channel: Uuid,
    root: EventId,
    refused: &[EventId],
) -> Result<Event, String> {
    let links: Vec<String> = refused
        .iter()
        .map(|id| {
            id.to_bech32()
                .map(|note| format!("nostr:{note}"))
                .unwrap_or_else(|_| id.to_hex())
        })
        .collect();
    let tags = [
        vec!["h".to_string(), channel.to_string()],
        vec![
            "e".to_string(),
            root.to_hex(),
            String::new(),
            "root".to_string(),
        ],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())?;
    EventBuilder::new(
        Kind::Custom(9),
        format!(
            "Paused: not started: {}. Send again after resume.",
            links.join(", ")
        ),
    )
    .tags(tags)
    .sign_with_keys(keys)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "thread_control_tests.rs"]
mod tests;
