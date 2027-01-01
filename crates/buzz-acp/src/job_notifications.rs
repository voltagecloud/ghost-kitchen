//! Deliver terminal worker outcomes back to their bound Sandbox thread.
//!
//! The job tool creates a local request before submission. The harness reads
//! worker evidence with the existing status helper, publishes one stable
//! signed thread message, then admits the completion to its ordinary queue.
//! A durable queue reservation fails closed across an ambiguous restart.
//!
//! Inbox layout (`BUZZ_JOB_WAKE_INBOX`, one per bound thread):
//! - `turns/<nonce>` lists the events of one prompt turn and is written by the
//!   harness before the turn starts; `turns/<nonce>.ended` marks its end. The
//!   job tool accepts `--wake-from` only for an event of an active turn and
//!   records the nonce, so the harness, not the model, names the submitting
//!   turn. Code that runs as the agent user can still write these files; it
//!   already holds the agent key, so this binds the model, not the process.
//! - `<job>.request` holds the job's worker shutdown time. While no
//!   `<job>.enqueued` exists, the harness holds idle shutdown until the wake
//!   deadline has passed plus delivery grace.
//! - `<job>.event` is the signed completion, replayed until it is queued.
//! - `<job>.enqueued` and `<job>.acknowledged` are the queue and ACP receipts.
//!   Once a job is queued, its request and event are retired. The newest
//!   receipts are retained so `job status` can report wake delivery.
//! - `<job>.expired` records a wake that was not queued before its deadline
//!   plus delivery grace, for example because its source lost access. Its
//!   request and event are retired, so the harness stops polling it and it
//!   no longer counts toward the job tool's request limit.

mod inbox_watch;

use crate::pool::DispatchAdmission;
use std::{
    collections::{HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use nostr::{Event, EventId, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{io::AsyncReadExt, sync::mpsc, task::JoinHandle};
use uuid::Uuid;

use crate::{config::BoundSession, queue::QueuedEvent, relay::RestClient, scope::SessionScope};

const MAX_REQUESTS: usize = 64;
const MAX_REPLY: u64 = 4096;
const POLL_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const PROMPT_TAG: &str = "Build or test completion";
/// Matches the job tool's grace after worker shutdown for a late outcome.
const WAKE_GRACE_SECS: u64 = 120;
/// Time after the wake deadline to keep the Sandbox up for delivery.
const HOLD_GRACE_SECS: u64 = 300;
/// A larger inbox is unexpected; it holds shutdown rather than skip a request.
const DIRECTORY_LIMIT: usize = 1024;
const RETAINED_RECEIPTS: usize = 64;
/// Longer than the 120-minute job lifetime plus the wake grace.
const TURN_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const RETAINED_TURNS: usize = 512;
const MAX_TURN_RECORD: u64 = 64 * 1024;
const MAX_OFFERED_JOBS: usize = 4096;

/// Ring-backed bounded set of offered job IDs so retired IDs never accumulate
/// unboundedly over long-lived harness sessions.
///
/// The lookup set is wrapped in an `Arc` so blocking scan tasks can read a
/// zero-copy snapshot while `Inbox::run` retains ownership across `JoinError`
/// retries; once the scan returns, `Arc::make_mut` mutates in place without
/// cloning.
struct BoundedJobSet {
    entries: Arc<HashSet<String>>,
    order: VecDeque<String>,
    cap: usize,
}

impl BoundedJobSet {
    fn new(cap: usize) -> Self {
        Self {
            entries: Arc::new(HashSet::new()),
            order: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    fn snapshot(&self) -> Arc<HashSet<String>> {
        Arc::clone(&self.entries)
    }

    #[cfg(test)]
    fn contains(&self, id: &str) -> bool {
        self.entries.contains(id)
    }

    fn insert(&mut self, id: String) -> bool {
        let entries = Arc::make_mut(&mut self.entries);
        if !entries.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while entries.len() > self.cap {
            if let Some(evicted) = self.order.pop_front() {
                entries.remove(&evicted);
            } else {
                break;
            }
        }
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Deserialize)]
struct Status {
    version: u8,
    job_id: String,
    state: String,
    revision: String,
    tested_revision: Option<String>,
    exit_code: Option<u8>,
    wake_from: EventId,
    wake_turn: String,
    wake_until: u64,
}

impl Status {
    fn summary(&self, id: &str) -> Option<Value> {
        if self.version != 1
            || self.job_id != id
            || !valid_hex(&self.revision, 40)
            || self
                .tested_revision
                .as_ref()
                .is_some_and(|tested| tested != &self.revision)
            || !matches!(
                self.state.as_str(),
                "passed"
                    | "failed"
                    | "timed_out"
                    | "interrupted"
                    | "canceled"
                    | "lost"
                    | "unknown"
                    | "unavailable"
            )
        {
            return None;
        }
        if self.state == "passed" && (self.tested_revision.is_none() || self.exit_code != Some(0)) {
            return None;
        }
        let mut outcome = json!({
            "job_id": id, "state": self.state, "revision": self.revision,
            "tested_revision": self.tested_revision, "exit_code": self.exit_code,
        });
        if self.state != "passed" {
            outcome["next_step"] =
                json!("Inspect the job status and reconcile its outcome before resubmitting.");
        }
        Some(outcome)
    }
}

#[derive(Clone)]
struct Inbox {
    path: PathBuf,
    channel: Uuid,
    root: EventId,
    relay: RestClient,
    helper: PathBuf,
}

#[derive(Clone)]
pub(crate) struct CallbackScope {
    path: PathBuf,
    channel: Uuid,
    root: EventId,
}

impl CallbackScope {
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf, channel: Uuid, root: EventId) -> Self {
        Self {
            path,
            channel,
            root,
        }
    }

    pub(crate) fn from_config(bound: Option<&BoundSession>) -> Option<Self> {
        let BoundSession::Thread {
            channel_id,
            thread_root,
        } = bound?
        else {
            return None;
        };
        let path = PathBuf::from(std::env::var_os("BUZZ_JOB_WAKE_INBOX")?);
        if !path.is_absolute() {
            tracing::warn!("job wake inbox requires an absolute path");
            return None;
        }
        Some(Self {
            path,
            channel: *channel_id,
            root: EventId::from_hex(thread_root).ok()?,
        })
    }
}
pub(super) struct Notifications {
    inbox: Inbox,
    receiver: mpsc::Receiver<(String, Event)>,
    pending: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Notifications {
    pub(super) fn start(ctx: &Arc<crate::pool::PromptContext>) -> Option<Self> {
        let callback = ctx.callback_scope.as_ref()?;
        Some(Self::spawn(
            Inbox {
                path: callback.path.clone(),
                channel: callback.channel,
                root: callback.root,
                relay: ctx.rest_client.clone(),
                // The image's job tool, not whatever `PATH` names first.
                helper: PathBuf::from("/usr/local/bin/buzz-subagent"),
            },
            ctx.clone(),
        ))
    }

    fn spawn(inbox: Inbox, ctx: Arc<crate::pool::PromptContext>) -> Self {
        let (sender, receiver) = mpsc::channel(MAX_REQUESTS);
        let pending = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(inbox.clone().run(sender, pending.clone(), ctx));
        Self {
            inbox,
            receiver,
            pending,
            task,
        }
    }

    pub(super) fn scope(&self) -> SessionScope {
        SessionScope::Thread {
            channel_id: self.inbox.channel,
            root_event_id: self.inbox.root.to_hex(),
        }
    }

    pub(super) fn can_queue(&self, queue: &crate::queue::EventQueue) -> bool {
        let scope = self.scope();
        !queue.is_scope_in_flight(&scope) && !queue.has_pending_scope(&scope)
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed)
    }

    pub(super) async fn next(&mut self) -> Option<(String, Event)> {
        self.receiver.recv().await
    }

    pub(super) async fn queue_event(&self, id: &str, event: Event) -> Option<QueuedEvent> {
        let inbox = self.inbox.clone();
        let job_id = id.to_owned();
        let event_id = event.id;
        let reserved = tokio::task::spawn_blocking(move || inbox.reserve_queue(&job_id, event_id))
            .await
            .map_err(std::io::Error::other)
            .and_then(|res| res);
        match reserved {
            Ok(true) => Some(QueuedEvent {
                channel_id: self.inbox.channel,
                scope: self.scope(),
                event,
                received_at: std::time::Instant::now(),
                prompt_tag: PROMPT_TAG.into(),
                edit: None,
            }),
            Ok(false) => None,
            Err(_) => {
                tracing::error!(job_id = id, "job wake reservation could not be committed");
                None
            }
        }
    }
}

impl Inbox {
    async fn run(
        self,
        sender: mpsc::Sender<(String, Event)>,
        pending: Arc<AtomicBool>,
        ctx: Arc<crate::pool::PromptContext>,
    ) {
        let mut offered = BoundedJobSet::new(MAX_OFFERED_JOBS);
        let mut watch = inbox_watch::InboxWatch::arm(&self.path);
        loop {
            let scan_inbox = self.clone();
            let offered_snapshot = offered.snapshot();
            let scanned = tokio::task::spawn_blocking(move || {
                scan_inbox.retire_receipts();
                let requests = scan_inbox.requests()?;
                let now = Timestamp::now().as_secs();
                let has_requests = !requests.is_empty();
                let mut active_pending = false;
                let mut candidates = Vec::new();
                for (id, expires) in requests {
                    let queued = scan_inbox.queued_path(&id).exists();
                    if now < expires.saturating_add(WAKE_GRACE_SECS + HOLD_GRACE_SECS) && !queued {
                        active_pending = true;
                    }
                    if queued || offered_snapshot.contains(&id) {
                        continue;
                    }
                    // This process never offered it, so nothing can queue it now.
                    if now >= expires.saturating_add(WAKE_GRACE_SECS + HOLD_GRACE_SECS) {
                        if let Err(error) = scan_inbox.expire(&id) {
                            tracing::warn!(
                                job_id = id,
                                %error,
                                "could not retire an expired job wake"
                            );
                        }
                        continue;
                    }
                    candidates.push(id);
                }
                Some((active_pending, has_requests, candidates))
            })
            .await
            .ok()
            .flatten();
            let Some((active_pending, retry, candidates)) = scanned else {
                // Fail closed: an unreadable inbox (or panicked scan task) may
                // still name a wake. Keep `offered` intact and retry.
                tracing::error!("job wake inbox could not be read");
                pending.store(true, Ordering::Relaxed);
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            };
            // Hold idle shutdown from registration until the wake is queued,
            // whatever the status helper or relay reports meanwhile.
            pending.store(active_pending, Ordering::Relaxed);
            for id in candidates {
                if let Some(event) = self.event(&id, &ctx).await {
                    if !self.publish(&event).await {
                        continue;
                    }
                    if sender.send((id.clone(), event)).await.is_err() {
                        return;
                    }
                    offered.insert(id);
                }
            }
            // A remote result can arrive without touching the local inbox.
            // Only outstanding jobs need periodic status checks.
            match &mut watch {
                Some(active) => {
                    if !active.wait(retry).await {
                        watch = inbox_watch::InboxWatch::arm(&self.path);
                    }
                }
                None => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    watch = inbox_watch::InboxWatch::arm(&self.path);
                }
            }
        }
    }

    /// Record that a wake missed its delivery deadline, then retire its
    /// request and signed event. The receipt is durable before the request
    /// is removed, so `job status` never sees neither.
    fn expire(&self, id: &str) -> std::io::Result<()> {
        match write_new(&self.path.join(format!("{id}.expired")), b"") {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        for suffix in ["event", "request"] {
            remove_if_present(&self.path.join(format!("{id}.{suffix}")));
        }
        Ok(())
    }

    /// Remove the request and signed event of a queued or expired job, then
    /// all but the newest receipts. A failure leaves files the next poll
    /// retries.
    fn retire_receipts(&self) {
        let Ok(entries) = std::fs::read_dir(&self.path) else {
            return;
        };
        let mut queued = Vec::new();
        for entry in entries.take(DIRECTORY_LIMIT).filter_map(Result::ok) {
            let filename = entry.file_name();
            let Some(id) = filename
                .to_str()
                .and_then(|name| {
                    name.strip_suffix(".enqueued")
                        .or_else(|| name.strip_suffix(".expired"))
                })
                .filter(|id| valid_job_id(id))
            else {
                continue;
            };
            for suffix in ["request", "event"] {
                remove_if_present(&self.path.join(format!("{id}.{suffix}")));
            }
            if let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) {
                queued.push((modified, id.to_owned()));
            }
        }
        if queued.len() <= RETAINED_RECEIPTS {
            return;
        }
        queued.sort_unstable();
        for (_, id) in &queued[..queued.len() - RETAINED_RECEIPTS] {
            // Without its reservation, a stray acknowledgement reports nothing.
            for suffix in ["enqueued", "acknowledged", "expired"] {
                remove_if_present(&self.path.join(format!("{id}.{suffix}")));
            }
        }
    }

    fn requests(&self) -> Option<Vec<(String, u64)>> {
        let entries = match std::fs::read_dir(&self.path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
            Err(_) => return None,
        };
        let mut result = Vec::new();
        let mut scanned = 0;
        for entry in entries {
            scanned += 1;
            if scanned > DIRECTORY_LIMIT {
                return None;
            }
            let Ok(entry) = entry else {
                return None;
            };
            let filename = entry.file_name();
            let Some(id) = filename
                .to_str()
                .and_then(|name| name.strip_suffix(".request"))
            else {
                continue;
            };
            if !valid_job_id(id) {
                continue;
            }
            let Ok((raw, metadata)) = read_regular(&entry.path(), 24) else {
                continue;
            };
            let Ok(raw) = std::str::from_utf8(&raw) else {
                continue;
            };
            let Ok(expires) = raw.parse() else {
                continue;
            };
            let Ok(registered_at) = metadata.modified() else {
                continue;
            };
            result.push((registered_at, id.to_owned(), expires));
        }
        result.sort_unstable();
        Some(
            result
                .into_iter()
                .map(|(_, id, expires)| (id, expires))
                .collect(),
        )
    }

    fn queued_path(&self, id: &str) -> PathBuf {
        self.path.join(format!("{id}.enqueued"))
    }

    fn reserve_queue(&self, id: &str, event: EventId) -> std::io::Result<bool> {
        let path = self.queued_path(id);
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut receipt) => {
                writeln!(receipt, "{event}")?;
                receipt.sync_all()?;
                sync_directory(&self.path)?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn event(&self, id: &str, ctx: &crate::pool::PromptContext) -> Option<Event> {
        let path = self.path.join(format!("{id}.event"));
        let callback = ctx.callback_scope.as_ref()?;
        let read_path = path.clone();
        let cached = tokio::task::spawn_blocking(move || {
            read_regular(&read_path, MAX_REPLY * 2).map(|(b, _)| b)
        })
        .await
        .ok()?;
        match cached {
            Ok(raw) => {
                let event: Event = serde_json::from_slice(&raw).ok()?;
                let source = source_id(&event)?;
                if self.matches(&event, id)
                    && matches!(
                        authorized_source(ctx, callback, source).await,
                        DispatchAdmission::Allowed
                    )
                {
                    return Some(event);
                }
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let status = fetch_status(&self.helper, id).await?;
        let inbox_path = self.path.clone();
        let wake_turn = status.wake_turn.clone();
        let wake_from = status.wake_from;
        let in_turn = tokio::task::spawn_blocking(move || {
            submitted_in_turn_fields(&inbox_path, &wake_turn, wake_from)
        })
        .await
        .ok()?;
        if !in_turn {
            tracing::warn!(
                job_id = id,
                "job wake source is not an event of its submitting turn"
            );
            return None;
        }
        // A missing claim can precede the worker's outcome record. Keep
        // polling for that evidence until the wake deadline.
        if matches!(status.state.as_str(), "lost" | "unknown")
            && Timestamp::now().as_secs() < status.wake_until
        {
            return None;
        }
        if !matches!(
            authorized_source(ctx, callback, status.wake_from).await,
            DispatchAdmission::Allowed
        ) {
            return None;
        }
        let outcome = status.summary(id)?;
        let event = self.sign(id, status.wake_from, outcome)?;
        let inbox_dir = self.path.clone();
        let persist_event = event.clone();
        let persisted = tokio::task::spawn_blocking(move || -> Option<()> {
            let mut temporary = tempfile::NamedTempFile::new_in(&inbox_dir).ok()?;
            serde_json::to_writer(&mut temporary, &persist_event).ok()?;
            temporary.flush().ok()?;
            temporary.as_file().sync_all().ok()?;
            temporary.persist_noclobber(path).ok()?;
            sync_directory(&inbox_dir).ok()?;
            Some(())
        })
        .await
        .ok()?;
        persisted?;
        Some(event)
    }

    fn matches(&self, event: &Event, id: &str) -> bool {
        event.verify().is_ok()
            && event.pubkey == self.relay.keys.public_key()
            && buzz_sdk::sharing::task::single_tag(event, "buzz-job-wake", 2)
                .ok()
                .flatten()
                .is_some_and(|tag| tag[1] == id)
            && buzz_sdk::sharing::task::single_tag(event, "h", 2)
                .ok()
                .flatten()
                .is_some_and(|tag| tag[1] == self.channel.to_string())
            && buzz_core::nip10::parse_thread_markers(&event.tags)
                .resolve()
                .is_some_and(|(root, _)| root == self.root.to_hex())
    }

    fn sign(&self, id: &str, source: EventId, outcome: Value) -> Option<Event> {
        let content = format!("Build or test job completed. Review the outcome.\n{outcome}");
        let thread = buzz_sdk::ThreadRef {
            root_event_id: self.root,
            parent_event_id: self.root,
        };
        let mut builder = buzz_sdk::builders::build_message(
            self.channel,
            &content,
            Some(&thread),
            &[],
            false,
            &[],
            &[],
        )
        .ok()?
        .tag(nostr::Tag::parse(["buzz-job-wake", id]).ok()?)
        .tag(nostr::Tag::parse(["buzz-job-source", &source.to_hex()]).ok()?);
        if let Some(auth) = &self.relay.auth_tag_json {
            builder = builder.tag(buzz_sdk::nip_oa::parse_auth_tag(auth).ok()?);
        }
        builder.sign_with_keys(&self.relay.keys).ok()
    }

    async fn published(&self, event: &Event) -> bool {
        let filter = json!({"ids":[event.id],"kinds":[9],"#h":[self.channel],"limit":1,"consistency":"strong"});
        self.relay.query_raw(&[filter]).await.is_ok_and(|raw| {
            raw.as_array().is_some_and(|events| {
                events.iter().any(|candidate| {
                    Event::deserialize(candidate).is_ok_and(|candidate| {
                        candidate.id == event.id && candidate.verify().is_ok()
                    })
                })
            })
        })
    }

    async fn publish(&self, event: &Event) -> bool {
        let delivery = async {
            // An ambiguous acknowledgement can still mean the relay stored
            // the event. Confirm the exact signed id before waiting to retry.
            self.published(event).await
                || self.relay.submit_event(event).await.is_ok_and(|reply| {
                    reply["accepted"] == true && reply["event_id"] == event.id.to_hex()
                })
                || self.published(event).await
        };
        tokio::time::timeout(Duration::from_secs(20), delivery)
            .await
            .unwrap_or(false)
    }
}

/// Queue admission for these events is internal. The signed event and local
/// committed receipt must agree before it can pass the prompt's second gate.
pub(crate) async fn locally_queued(
    entry: &crate::queue::BatchEvent,
    ctx: &crate::pool::PromptContext,
) -> DispatchAdmission {
    let refused = || {
        DispatchAdmission::Refused("worker result no longer has an authorized destination".into())
    };
    if entry.prompt_tag != PROMPT_TAG
        || entry.event.pubkey != ctx.rest_client.keys.public_key()
        || entry.event.verify().is_err()
    {
        return refused();
    }
    let Some(id) = buzz_sdk::sharing::task::single_tag(&entry.event, "buzz-job-wake", 2)
        .ok()
        .flatten()
        .map(|tag| &tag[1])
        .filter(|id| valid_job_id(id))
    else {
        return refused();
    };
    let Some(callback) = ctx.callback_scope.as_ref() else {
        return refused();
    };
    let receipt_path = callback.path.join(format!("{id}.enqueued"));
    let Ok(Ok((receipt, _))) =
        tokio::task::spawn_blocking(move || read_regular(&receipt_path, 80)).await
    else {
        return refused();
    };
    if !std::str::from_utf8(&receipt).is_ok_and(|raw| raw.trim() == entry.event.id.to_hex()) {
        return refused();
    }
    let Some((root, _)) = buzz_core::nip10::parse_thread_markers(&entry.event.tags).resolve()
    else {
        return refused();
    };
    let Ok(root) = EventId::from_hex(&root) else {
        return refused();
    };
    let Ok(Some(channel)) = buzz_sdk::sharing::task::single_tag(&entry.event, "h", 2) else {
        return refused();
    };
    if root != callback.root || channel[1] != callback.channel.to_string() {
        return refused();
    }
    let Some(source) = source_id(&entry.event) else {
        return refused();
    };
    authorized_source(ctx, callback, source).await
}

/// The events of one prompt turn in the bound thread. Call [`ActiveTurn::end`]
/// on async turn exits to write `turns/<nonce>.ended` off the Tokio worker
/// thread; dropping without calling `end` still marks the turn ended as a
/// synchronous fallback.
pub(crate) struct ActiveTurn {
    ended: Option<PathBuf>,
}

fn mark_turn_ended(path: &Path) {
    if let Err(error) = write_new(path, b"") {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            tracing::warn!(%error, "could not mark the job wake turn ended");
        }
    }
}

impl ActiveTurn {
    pub(crate) async fn end(mut self) {
        if let Some(ended) = self.ended.take() {
            let _ = tokio::task::spawn_blocking(move || mark_turn_ended(&ended)).await;
        }
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        if let Some(ended) = self.ended.take() {
            mark_turn_ended(&ended);
        }
    }
}

/// Record the turn's events before the prompt starts. Other scopes return
/// `None`. On error the turn still runs and its job submissions fail closed.
pub(crate) async fn begin_turn(
    callback: &CallbackScope,
    scope: &SessionScope,
    events: &[crate::queue::BatchEvent],
) -> std::io::Result<Option<ActiveTurn>> {
    let bound = SessionScope::Thread {
        channel_id: callback.channel,
        root_event_id: callback.root.to_hex(),
    };
    if scope != &bound || events.is_empty() {
        return Ok(None);
    }
    let turns = callback.path.join("turns");
    let ids: Vec<String> = events.iter().map(|entry| entry.event.id.to_hex()).collect();
    // Construct ActiveTurn inside the blocking closure so cancelling this
    // future at the join await drops the unclaimed ActiveTurn and marks the
    // turn ended immediately rather than leaving turns/<nonce> open forever.
    let active = tokio::task::spawn_blocking(move || -> std::io::Result<ActiveTurn> {
        let mut directory = std::fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
        directory.create(&turns)?;
        retire_turns(&turns);
        let nonce = Uuid::new_v4().simple().to_string();
        write_new(
            &turns.join(&nonce),
            &serde_json::to_vec(&json!({ "events": ids }))?,
        )?;
        Ok(ActiveTurn {
            ended: Some(turns.join(format!("{nonce}.ended"))),
        })
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(Some(active))
}

fn submitted_in_turn_fields(inbox: &Path, wake_turn: &str, wake_from: EventId) -> bool {
    #[derive(Deserialize)]
    struct Turn {
        events: Vec<EventId>,
    }
    valid_hex(wake_turn, 32)
        && read_regular(&inbox.join("turns").join(wake_turn), MAX_TURN_RECORD)
            .ok()
            .and_then(|(raw, _)| serde_json::from_slice::<Turn>(&raw).ok())
            .is_some_and(|turn| turn.events.contains(&wake_from))
}

/// Keep turn records long enough for every job submitted during them.
fn retire_turns(turns: &Path) {
    let Ok(entries) = std::fs::read_dir(turns) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut records = Vec::new();
    for entry in entries.take(DIRECTORY_LIMIT * 2).filter_map(Result::ok) {
        let filename = entry.file_name();
        let Some(nonce) = filename.to_str().filter(|name| valid_hex(name, 32)) else {
            continue;
        };
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > TURN_RETENTION)
        {
            remove_turn(turns, nonce);
        } else {
            records.push((modified, nonce.to_owned()));
        }
    }
    if records.len() >= RETAINED_TURNS {
        records.sort_unstable();
        for (_, nonce) in &records[..=records.len() - RETAINED_TURNS] {
            remove_turn(turns, nonce);
        }
    }
}

fn remove_turn(turns: &Path, nonce: &str) {
    remove_if_present(&turns.join(nonce));
    remove_if_present(&turns.join(format!("{nonce}.ended")));
}

fn remove_if_present(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), %error, "could not retire a job wake file");
        }
    }
}

/// Durably create `path` with `contents`; never replaces an existing file.
fn write_new(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    sync_directory(directory)
}

fn source_id(event: &Event) -> Option<EventId> {
    let tag = buzz_sdk::sharing::task::single_tag(event, "buzz-job-source", 2)
        .ok()
        .flatten()?;
    EventId::from_hex(&tag[1]).ok()
}

async fn authorized_source(
    ctx: &crate::pool::PromptContext,
    callback: &CallbackScope,
    source: EventId,
) -> DispatchAdmission {
    use DispatchAdmission::{Refused, Retry};
    let refused = || Refused("worker result no longer has an authorized destination".into());
    let filter = json!({
        "ids":[callback.root, source],"kinds":[9,40002,40008],
        "#h":[callback.channel],"limit":2,"consistency":"strong",
    });
    // A relay that does not answer has not refused the destination.
    let Ok(Ok(raw)) = tokio::time::timeout(
        Duration::from_secs(20),
        ctx.rest_client.query_raw(&[filter]),
    )
    .await
    else {
        return Retry("worker result destination could not be read".into());
    };
    let Ok(events) = serde_json::from_value::<Vec<Event>>(raw) else {
        return Retry("worker result destination could not be read".into());
    };
    let valid = |id| {
        events.iter().find(|event| {
            event.id == id
                && event.verify().is_ok()
                && buzz_sdk::sharing::task::single_tag(event, "h", 2)
                    .ok()
                    .flatten()
                    .is_some_and(|tag| tag[1] == callback.channel.to_string())
        })
    };
    let Some(root) = valid(callback.root) else {
        return refused();
    };
    if buzz_core::nip10::parse_thread_markers(&root.tags)
        .resolve()
        .is_some()
    {
        return refused();
    }
    let Some(trigger) = valid(source) else {
        return refused();
    };
    if source != callback.root
        && !buzz_core::nip10::parse_thread_markers(&trigger.tags)
            .resolve()
            .is_some_and(|(root, _)| root == callback.root.to_hex())
    {
        return refused();
    }
    crate::pool::dispatch_admission(ctx, trigger).await
}

pub(crate) fn is_local_prompt(entry: &crate::queue::BatchEvent) -> bool {
    entry.prompt_tag == PROMPT_TAG
}

pub(crate) async fn acknowledge(
    callback: &CallbackScope,
    entry: &crate::queue::BatchEvent,
) -> std::io::Result<()> {
    let Some(id) = buzz_sdk::sharing::task::single_tag(&entry.event, "buzz-job-wake", 2)
        .ok()
        .flatten()
        .map(|tag| tag[1].as_str())
        .filter(|id| valid_job_id(id))
    else {
        return Err(std::io::ErrorKind::InvalidData.into());
    };
    let id = id.to_owned();
    let callback_path = callback.path.clone();
    let event_id = entry.event.id;
    tokio::task::spawn_blocking(move || {
        let mut receipt = tempfile::NamedTempFile::new_in(&callback_path)?;
        writeln!(receipt, "{event_id}")?;
        receipt.as_file().sync_all()?;
        let path = callback_path.join(format!("{id}.acknowledged"));
        match receipt.persist_noclobber(path) {
            Ok(_) => sync_directory(&callback_path),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

fn read_regular(path: &Path, maximum: u64) -> std::io::Result<(Vec<u8>, std::fs::Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > maximum {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut raw = Vec::new();
    file.take(maximum + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > maximum {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok((raw, metadata))
}

fn valid_hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn valid_job_id(id: &str) -> bool {
    id.strip_prefix("job-")
        .is_some_and(|hex| valid_hex(hex, 32))
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

async fn fetch_status(helper: &Path, id: &str) -> Option<Status> {
    let mut command = crate::job_env::helper(helper);
    command
        .args(["job", "status", id, "--for-wake"])
        .env_remove("BUZZ_PRIVATE_KEY")
        .env_remove("BUZZ_ACP_PRIVATE_KEY")
        .env_remove("NOSTR_PRIVATE_KEY")
        .env_remove("BUZZ_AUTH_TAG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().ok()?;
    let mut process = StatusProcess(child.id());
    let mut output = Vec::new();
    let mut stdout = child.stdout.take()?.take(MAX_REPLY + 1);
    let complete = async {
        stdout.read_to_end(&mut output).await.ok()?;
        if output.len() as u64 > MAX_REPLY || !child.wait().await.ok()?.success() {
            return None;
        }
        let status = serde_json::from_slice::<Status>(&output).ok()?;
        (status.version == 1 && status.job_id == id && valid_hex(&status.revision, 40))
            .then_some(status)
    };
    let result = tokio::time::timeout(Duration::from_secs(60), complete).await;
    if child.id().is_some() {
        if let Some(id) = process.0.take() {
            crate::acp::kill_process_group(id);
        }
        let _ = child.kill().await;
    }
    process.0 = None;
    result.ok().flatten()
}

struct StatusProcess(Option<u32>);
impl Drop for StatusProcess {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            crate::acp::kill_process_group(id);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use nostr::Keys;
    use std::{os::unix::fs::PermissionsExt, sync::Mutex};

    #[test]
    fn control_files_refuse_symlinks_and_oversized_data() {
        let directory = tempfile::tempdir().unwrap();
        let actual = directory.path().join("actual");
        let alias = directory.path().join("alias");
        std::fs::write(&actual, b"fixture").unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        assert!(read_regular(&alias, 16).is_err());
        assert!(read_regular(&actual, 4).is_err());
        assert_eq!(read_regular(&actual, 7).unwrap().0, b"fixture");
    }

    const JOB: &str = "job-12345678123456781234567812345678";
    const REVISION: &str = "1111111111111111111111111111111111111111";

    /// A bound thread whose relay stores job wakes but never acknowledges
    /// them, and a status helper that prints `status.json`.
    struct Fixture {
        workspace: tempfile::TempDir,
        inbox: Inbox,
        ctx: Arc<crate::pool::PromptContext>,
        root: Event,
        accepted: Arc<Mutex<Vec<Event>>>,
        root_visible: Arc<AtomicBool>,
        /// Makes relay reads fail with 503, as during a relay outage.
        relay_down: Arc<AtomicBool>,
        server: JoinHandle<()>,
    }

    impl Fixture {
        async fn new() -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let channel = Uuid::new_v4();
            let keys = Keys::generate();
            let owner = Keys::generate();
            let root = nostr::EventBuilder::new(nostr::Kind::Custom(9), "fixture active turn")
                .tag(nostr::Tag::parse(["h", &channel.to_string()]).unwrap())
                .sign_with_keys(&owner)
                .unwrap();
            let helper = workspace.path().join("job-status");
            std::fs::write(
                &helper,
                format!(
                    "#!/bin/sh\nexec cat '{}'\n",
                    workspace.path().join("status.json").display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
            let root_readback = root.clone();
            let root_visible = Arc::new(AtomicBool::new(true));
            let visible = root_visible.clone();
            let relay_down = Arc::new(AtomicBool::new(false));
            let down = relay_down.clone();
            let accepted = Arc::new(Mutex::new(Vec::<Event>::new()));
            let writes = accepted.clone();
            let reads = accepted.clone();
            let server = Router::new()
                .route(
                    "/events",
                    post(move |Json(event): Json<Event>| {
                        let writes = writes.clone();
                        async move {
                            event.verify().unwrap();
                            if buzz_sdk::sharing::task::single_tag(&event, "buzz-job-wake", 2)
                                .unwrap()
                                .is_some()
                            {
                                writes.lock().unwrap().push(event);
                            }
                            // Model an ambiguous acknowledgement after storing the event.
                            Json(json!({"accepted":false}))
                        }
                    }),
                )
                .route(
                    "/query",
                    post(move |Json(filters): Json<Vec<Value>>| {
                        let reads = reads.clone();
                        let root = root_readback.clone();
                        let visible = visible.clone();
                        let down = down.clone();
                        async move {
                            if down.load(Ordering::Relaxed) {
                                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                            }
                            let id = filters[0]["ids"][0].as_str();
                            if id == Some(&root.id.to_hex()) {
                                return Ok(Json(if visible.load(Ordering::Relaxed) {
                                    vec![root]
                                } else {
                                    vec![]
                                }));
                            }
                            let result: Vec<_> = reads
                                .lock()
                                .unwrap()
                                .iter()
                                .filter(|event| id == Some(&event.id.to_hex()))
                                .cloned()
                                .collect();
                            Ok(Json(result))
                        }
                    }),
                );
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = socket.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(socket, server).await.unwrap() });
            let inbox = Inbox {
                path: workspace.path().to_owned(),
                channel,
                root: root.id,
                relay: RestClient {
                    http: reqwest::Client::new(),
                    base_url: format!("http://{address}"),
                    keys,
                    auth_tag_json: None,
                },
                helper,
            };
            let mut ctx = crate::pool::tests::make_prompt_context_no_owner();
            ctx.callback_scope = Some(CallbackScope {
                path: inbox.path.clone(),
                channel,
                root: inbox.root,
            });
            ctx.agent_owner_pubkey = Some(owner.public_key());
            // The production default; a dropped batch would hide redelivery.
            ctx.dedup_mode = crate::config::DedupMode::Queue;
            ctx.agent_keys = inbox.relay.keys.clone();
            ctx.rest_client = inbox.relay.clone();
            ctx.channel_info =
                crate::pool::ChannelInfoResolver::new(Default::default(), inbox.relay.clone());
            Self {
                workspace,
                inbox,
                ctx: Arc::new(ctx),
                root,
                accepted,
                root_visible,
                relay_down,
                server,
            }
        }

        /// A signed wake for a passed job, admitted to the queue and flushed.
        async fn dispatchable(&self) -> (String, Event, crate::queue::FlushBatch, Notifications) {
            self.request(Timestamp::now().as_secs() + 600);
            let (_turn, nonce) = self.turn(&self.root).await;
            self.report("passed", 0, &nonce);
            let mut notifications = self.notifications();
            let (job, event) = tokio::time::timeout(Duration::from_secs(12), notifications.next())
                .await
                .unwrap()
                .unwrap();
            let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
            assert!(queue.push(
                notifications
                    .queue_event(&job, event.clone())
                    .await
                    .unwrap()
            ));
            let batch = queue.flush_next().expect("the wake dispatches");
            (job, event, batch, notifications)
        }

        /// An ACP fixture running `script`, with a session for the bound thread.
        async fn agent(&self, script: String) -> crate::pool::OwnedAgent {
            let mut state = crate::pool::SessionState::default();
            state.sessions.insert(
                SessionScope::Thread {
                    channel_id: self.inbox.channel,
                    root_event_id: self.root.id.to_hex(),
                },
                "worker-job-test".into(),
            );
            crate::pool::OwnedAgent {
                index: 0,
                acp: crate::acp::AcpClient::spawn("bash", &["-c".into(), script], &[], false)
                    .await
                    .unwrap(),
                state,
                model_capabilities: None,
                desired_model: None,
                model_overridden: false,
                desired_model_request_id: None,
                desired_model_pending_ack: false,
                startup_effort: None,
                agent_name: "fixture-agent".into(),
                goose_system_prompt_supported: None,
                protocol_version: 1,
            }
        }

        async fn run(
            &self,
            agent: crate::pool::OwnedAgent,
            batch: Option<crate::queue::FlushBatch>,
        ) -> crate::pool::PromptResult {
            let (result_tx, mut result_rx) = mpsc::unbounded_channel();
            tokio::time::timeout(
                Duration::from_secs(30),
                crate::pool::run_prompt_task(
                    agent,
                    batch,
                    None,
                    self.ctx.clone(),
                    result_tx,
                    None,
                    "job-wake-fixture".into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();
            result_rx.recv().await.unwrap()
        }

        fn prompts(&self) -> usize {
            std::fs::read_to_string(self.workspace.path().join("acp-wire"))
                .unwrap_or_default()
                .lines()
                .filter(|line| line.contains("session/prompt"))
                .count()
        }

        fn script(&self, on_prompt: &str) -> String {
            format!(
                r#"while IFS= read -r line; do
                    printf '%s\n' "$line" >> '{}'
                    case "$line" in *session/prompt*) {on_prompt} ;; esac
                    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"stopReason":"end_turn"}}}}'
                done"#,
                self.workspace.path().join("acp-wire").display()
            )
        }

        fn request(&self, expires: u64) {
            std::fs::write(
                self.workspace.path().join(format!("{JOB}.request")),
                expires.to_string(),
            )
            .unwrap();
        }

        /// Record a turn in the bound thread for `event`, as dispatch does.
        async fn turn(&self, event: &Event) -> (ActiveTurn, String) {
            let callback = self.ctx.callback_scope.as_ref().unwrap();
            let batch = [crate::queue::BatchEvent {
                event: event.clone(),
                prompt_tag: "@mention".into(),
                received_at: std::time::Instant::now(),
                edit: None,
            }];
            let turn = begin_turn(
                callback,
                &SessionScope::Thread {
                    channel_id: callback.channel,
                    root_event_id: callback.root.to_hex(),
                },
                &batch,
            )
            .await
            .unwrap()
            .unwrap();
            let nonce = turn
                .ended
                .as_ref()
                .unwrap()
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            (turn, nonce)
        }

        fn report(&self, state: &str, wake_until: u64, turn: &str) {
            let tested = (state == "passed").then_some(REVISION);
            std::fs::write(
                self.workspace.path().join("status.json"),
                json!({"version":1,"job_id":JOB,"state":state,"revision":REVISION,
                   "tested_revision":tested,"exit_code":tested.map(|_| 0),
                   "wake_from":self.root.id,"wake_turn":turn,"wake_until":wake_until})
                .to_string(),
            )
            .unwrap();
        }

        fn notifications(&self) -> Notifications {
            Notifications::spawn(self.inbox.clone(), self.ctx.clone())
        }

        async fn assert_no_wake(&self, notifications: &mut Notifications) {
            assert!(
                tokio::time::timeout(Duration::from_millis(250), notifications.next())
                    .await
                    .is_err()
            );
            assert!(self.accepted.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_wake_cites_only_an_event_of_its_submitting_turn() {
        let fixture = Fixture::new().await;
        fixture.request(Timestamp::now().as_secs() + 600);
        let other = nostr::EventBuilder::new(nostr::Kind::Custom(9), "unrelated request")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let (_other_turn, other_nonce) = fixture.turn(&other).await;
        fixture.report("passed", 0, &other_nonce);
        let mut notifications = fixture.notifications();
        fixture.assert_no_wake(&mut notifications).await;
        drop(notifications);
        fixture.report("passed", 0, &"0".repeat(32));
        let mut notifications = fixture.notifications();
        fixture.assert_no_wake(&mut notifications).await;
        drop(notifications);

        let (turn, nonce) = fixture.turn(&fixture.root).await;
        drop(turn);
        assert!(fixture
            .workspace
            .path()
            .join(format!("turns/{nonce}.ended"))
            .is_file());
        fixture.report("passed", 0, &nonce);
        let mut notifications = fixture.notifications();
        let (job, _) = tokio::time::timeout(Duration::from_secs(12), notifications.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job, JOB);
        fixture.server.abort();
    }

    #[tokio::test]
    async fn a_missing_worker_waits_for_late_evidence_until_the_wake_deadline() {
        let fixture = Fixture::new().await;
        let now = Timestamp::now().as_secs();
        fixture.request(now + 600);
        let (_turn, nonce) = fixture.turn(&fixture.root).await;
        fixture.report("lost", now + 720, &nonce);
        let mut notifications = fixture.notifications();
        fixture.assert_no_wake(&mut notifications).await;
        assert!(notifications.pending());
        drop(notifications);

        fixture.report("passed", now + 720, &nonce);
        let mut notifications = fixture.notifications();
        let (_, event) = tokio::time::timeout(Duration::from_secs(12), notifications.next())
            .await
            .unwrap()
            .unwrap();
        assert!(event.content.contains(r#""state":"passed""#));
        drop(notifications);

        // Past the deadline the unresolved state is the final wake.
        std::fs::remove_file(fixture.workspace.path().join(format!("{JOB}.event"))).unwrap();
        fixture.report("lost", now.saturating_sub(1), &nonce);
        let mut notifications = fixture.notifications();
        let (_, event) = tokio::time::timeout(Duration::from_secs(12), notifications.next())
            .await
            .unwrap()
            .unwrap();
        assert!(event.content.contains(r#""state":"lost""#));
        fixture.server.abort();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn idle_inbox_wakes_on_atomic_registration() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = inbox_watch::InboxWatch::arm(dir.path()).unwrap();
        let tmp = dir.path().join("temporary");
        std::fs::write(&tmp, "123").unwrap();
        std::fs::hard_link(&tmp, dir.path().join(format!("{JOB}.request"))).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), watch.wait(false))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_registered_wake_holds_shutdown_while_its_status_is_unavailable() {
        let fixture = Fixture::new().await;
        // No status.json: the helper fails, as when the worker store is down.
        fixture.request(Timestamp::now().as_secs() + 600);
        let notifications = fixture.notifications();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !notifications.pending() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an undelivered wake holds idle shutdown");
        fixture.server.abort();
    }

    #[tokio::test]
    async fn a_wake_that_never_queues_is_retired_as_expired_after_its_deadline() {
        let fixture = Fixture::new().await;
        let now = Timestamp::now().as_secs();
        let (_turn, nonce) = fixture.turn(&fixture.root).await;
        fixture.report("passed", now + 720, &nonce);
        // The source request is gone, as when the sharer loses access.
        fixture.root_visible.store(false, Ordering::Relaxed);
        fixture.request(now + 600);
        let mut notifications = fixture.notifications();
        fixture.assert_no_wake(&mut notifications).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !notifications.pending() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pending wake holds shutdown");
        drop(notifications);

        let file = |suffix: &str| fixture.workspace.path().join(format!("{JOB}.{suffix}"));
        assert!(file("request").exists() && !file("expired").exists());
        std::fs::write(file("event"), "unsent").unwrap();
        fixture.request(now - WAKE_GRACE_SECS - HOLD_GRACE_SECS);
        let mut notifications = fixture.notifications();
        fixture.assert_no_wake(&mut notifications).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while file("request").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expired wake request is retired");
        assert!(file("expired").is_file(), "the missed wake has a receipt");
        assert!(!file("request").exists() && !file("event").exists());
        assert!(!notifications.pending());
        assert!(!file("enqueued").exists());

        // Access returns after the deadline: the retired wake stays retired.
        fixture.root_visible.store(true, Ordering::Relaxed);
        fixture.assert_no_wake(&mut notifications).await;
        fixture.server.abort();
    }

    #[test]
    fn queued_wakes_retire_their_request_event_and_oldest_receipts() {
        let workspace = tempfile::tempdir().unwrap();
        let inbox = Inbox {
            path: workspace.path().to_owned(),
            channel: Uuid::new_v4(),
            root: EventId::all_zeros(),
            relay: RestClient {
                http: reqwest::Client::new(),
                base_url: "http://127.0.0.1:9".into(),
                keys: Keys::generate(),
                auth_tag_json: None,
            },
            helper: PathBuf::from("/nonexistent"),
        };
        let start = std::time::SystemTime::now() - Duration::from_secs(3600);
        let ids: Vec<String> = (0..RETAINED_RECEIPTS + 6)
            .map(|index| format!("job-{index:032x}"))
            .collect();
        for (index, id) in ids.iter().enumerate() {
            for suffix in ["enqueued", "acknowledged"] {
                std::fs::write(workspace.path().join(format!("{id}.{suffix}")), "x").unwrap();
            }
            File::options()
                .write(true)
                .open(workspace.path().join(format!("{id}.enqueued")))
                .unwrap()
                .set_modified(start + Duration::from_secs(index as u64))
                .unwrap();
        }
        let newest = ids.last().unwrap();
        for suffix in ["request", "event"] {
            std::fs::write(workspace.path().join(format!("{newest}.{suffix}")), "x").unwrap();
        }
        let waiting = "job-ffffffffffffffffffffffffffffffff";
        std::fs::write(workspace.path().join(format!("{waiting}.request")), "1").unwrap();

        inbox.retire_receipts();

        let exists =
            |id: &str, suffix: &str| workspace.path().join(format!("{id}.{suffix}")).exists();
        for id in &ids[..6] {
            assert!(!exists(id, "enqueued") && !exists(id, "acknowledged"));
        }
        for id in &ids[6..] {
            assert!(exists(id, "enqueued") && exists(id, "acknowledged"));
        }
        assert!(!exists(newest, "request") && !exists(newest, "event"));
        assert!(exists(waiting, "request"), "an unqueued request is kept");
    }

    #[tokio::test]
    async fn ambiguous_publish_confirms_the_stored_wake_in_the_same_attempt() {
        let fixture = Fixture::new().await;
        fixture.request(Timestamp::now().as_secs() + 600);
        let (_turn, nonce) = fixture.turn(&fixture.root).await;
        fixture.report("passed", 0, &nonce);
        let event = fixture.inbox.event(JOB, &fixture.ctx).await.unwrap();
        assert!(fixture.inbox.publish(&event).await);
        assert_eq!(fixture.accepted.lock().unwrap().as_slice(), &[event]);
        fixture.server.abort();
    }

    #[tokio::test]
    async fn terminal_job_wakes_a_busy_recipient_once_after_ambiguous_publish_and_restart() {
        let fixture = Fixture::new().await;
        let revision = REVISION;
        fixture.request(Timestamp::now().as_secs().saturating_sub(360));
        let (_turn, nonce) = fixture.turn(&fixture.root).await;
        fixture.report("passed", 0, &nonce);
        let Fixture {
            workspace,
            inbox,
            ctx,
            root,
            accepted,
            root_visible,
            server,
            ..
        } = fixture;
        let channel = inbox.channel;
        root_visible.store(false, Ordering::Relaxed);
        let mut notifications = Notifications::spawn(inbox.clone(), ctx.clone());
        assert!(
            tokio::time::timeout(Duration::from_millis(250), notifications.next())
                .await
                .is_err()
        );
        assert!(accepted.lock().unwrap().is_empty());
        drop(notifications);
        root_visible.store(true, Ordering::Relaxed);
        let mut notifications = Notifications::spawn(inbox.clone(), ctx.clone());
        let scope = notifications.scope();
        let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
        assert!(queue.push(QueuedEvent {
            channel_id: channel,
            scope: scope.clone(),
            event: root,
            received_at: std::time::Instant::now(),
            prompt_tag: "@mention".into(),
            edit: None,
        }));
        queue.flush_next().expect("fixture recipient is busy");
        let (job, event) = tokio::time::timeout(Duration::from_secs(12), notifications.next())
            .await
            .unwrap()
            .unwrap();
        assert!(!notifications.can_queue(&queue));
        assert_eq!(accepted.lock().unwrap().len(), 1);

        // A restart before queue admission must reuse the stored signed event.
        drop(notifications);
        let mut notifications = Notifications::spawn(inbox.clone(), ctx.clone());
        let (replayed_job, replayed) =
            tokio::time::timeout(Duration::from_secs(3), notifications.next())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(replayed_job, job);
        assert_eq!(replayed.id, event.id);
        assert_eq!(accepted.lock().unwrap().len(), 1);

        queue.mark_complete(&scope);
        assert!(notifications.can_queue(&queue));
        assert!(
            replayed.content.contains(revision),
            "expired watch still uses the durable worker result"
        );
        assert!(queue.push(
            notifications
                .queue_event(&job, replayed.clone())
                .await
                .unwrap()
        ));
        let batch = queue
            .flush_next()
            .expect("completion can now reach the provider");
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].event.id, event.id);
        let wire = workspace.path().join("acp-wire");
        let script = format!(
            r#"while IFS= read -r line; do
                printf '%s\n' "$line" >> '{}'
                printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"stopReason":"end_turn"}}}}'
            done"#,
            wire.display()
        );
        let child = crate::acp::AcpClient::spawn("bash", &["-c".into(), script], &[], false)
            .await
            .unwrap();
        let mut state = crate::pool::SessionState::default();
        state
            .sessions
            .insert(scope.clone(), "worker-job-test".into());
        let agent = crate::pool::OwnedAgent {
            index: 0,
            acp: child,
            state,
            model_capabilities: None,
            desired_model: None,
            model_overridden: false,
            desired_model_request_id: None,
            desired_model_pending_ack: false,
            startup_effort: None,
            agent_name: "fixture-agent".into(),
            goose_system_prompt_supported: None,
            protocol_version: 1,
        };
        root_visible.store(false, Ordering::Relaxed);
        assert!(matches!(
            locally_queued(&batch.events[0], &ctx).await,
            DispatchAdmission::Refused(_)
        ));
        root_visible.store(true, Ordering::Relaxed);
        assert!(matches!(
            locally_queued(&batch.events[0], &ctx).await,
            DispatchAdmission::Allowed
        ));
        let (result_tx, mut result_rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(12),
            crate::pool::run_prompt_task(
                agent,
                Some(batch),
                None,
                ctx.clone(),
                result_tx,
                None,
                "job-wake-fixture".into(),
                Default::default(),
            ),
        )
        .await
        .unwrap();
        let mut result = result_rx.recv().await.unwrap();
        assert!(matches!(result.outcome, crate::pool::PromptOutcome::Ok(_)));
        result.agent.acp.shutdown().await;
        assert_eq!(
            std::fs::read_to_string(workspace.path().join(format!("{job}.acknowledged")))
                .unwrap()
                .trim(),
            event.id.to_hex(),
        );

        drop(notifications);
        let mut restarted = Notifications::spawn(inbox, ctx);
        assert!(restarted.queue_event(&job, replayed).await.is_none());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), restarted.next())
                .await
                .is_err()
        );
        assert_eq!(accepted.lock().unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(wire)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|message| message["method"] == "session/prompt")
                .count(),
            1,
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_relay_outage_at_dispatch_keeps_the_wake_for_retry() {
        let fixture = Fixture::new().await;
        let (job, event, batch, _notifications) = fixture.dispatchable().await;
        let agent = fixture.agent(fixture.script(":")).await;
        fixture.relay_down.store(true, Ordering::Relaxed);
        let retry = fixture.run(agent, Some(batch)).await;
        assert!(matches!(
            retry.outcome,
            crate::pool::PromptOutcome::Error(crate::acp::AcpError::TaskPermission(_))
        ));
        let kept = retry.batch.expect("an undetermined source keeps the batch");
        assert_eq!(kept.events[0].event.id, event.id);
        assert_eq!(fixture.prompts(), 0);

        fixture.relay_down.store(false, Ordering::Relaxed);
        let mut delivered = fixture.run(retry.agent, Some(kept)).await;
        assert!(matches!(
            delivered.outcome,
            crate::pool::PromptOutcome::Ok(_)
        ));
        delivered.agent.acp.shutdown().await;
        assert_eq!(fixture.prompts(), 1);
        assert_eq!(
            std::fs::read_to_string(fixture.workspace.path().join(format!("{job}.acknowledged")))
                .unwrap()
                .trim(),
            event.id.to_hex(),
        );
        fixture.server.abort();
    }

    #[tokio::test]
    async fn a_wake_whose_agent_exits_mid_prompt_is_not_delivered_again() {
        let fixture = Fixture::new().await;
        let (job, _, batch, _notifications) = fixture.dispatchable().await;
        let agent = fixture.agent(fixture.script("exit 1")).await;
        let failed = fixture.run(agent, Some(batch)).await;
        assert!(matches!(
            failed.outcome,
            crate::pool::PromptOutcome::AgentExited
        ));
        assert_eq!(fixture.prompts(), 1);
        assert!(
            failed.batch.is_none(),
            "an ambiguous wake is not requeued for another prompt"
        );
        assert!(!fixture
            .workspace
            .path()
            .join(format!("{job}.acknowledged"))
            .exists());
        assert!(fixture
            .workspace
            .path()
            .join(format!("{job}.enqueued"))
            .exists());
        fixture.server.abort();
    }

    /// An ACP agent that holds its first prompt until `session/cancel` and ends
    /// later prompts normally. It logs every request to the file in `argv[1]`.
    const HOLD_FIRST_PROMPT: &str = r#"
import json, sys
wire, held, prompts = sys.argv[1], None, 0
for line in sys.stdin:
    with open(wire, "a") as log:
        log.write(line)
    message = json.loads(line)
    method = message.get("method")
    if method == "session/prompt":
        prompts += 1
        if prompts == 1:
            held = message["id"]
            continue
        reply = {"id": message["id"], "result": {"stopReason": "end_turn"}}
    elif method == "session/cancel" and held is not None:
        reply, held = {"id": held, "result": {"stopReason": "cancelled"}}, None
    elif "id" in message and method:
        reply = {"id": message["id"], "result": {}}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", **reply}), flush=True)
"#;

    /// A message that interrupts a wake turn carries the wake into the merged
    /// re-prompt. The continuation that presents it records `.acknowledged`,
    /// so `job status` reports the delivery instead of `outcome_unknown`.
    #[tokio::test]
    async fn an_interrupted_wake_is_acknowledged_by_its_merged_re_prompt() {
        let fixture = Fixture::new().await;
        let (job, event, batch, _notifications) = fixture.dispatchable().await;
        let scope = batch.scope.clone();
        let acknowledged = fixture.workspace.path().join(format!("{job}.acknowledged"));
        let script = fixture.workspace.path().join("hold-first-prompt.py");
        std::fs::write(&script, HOLD_FIRST_PROMPT).unwrap();
        let agent = fixture
            .agent(format!(
                "exec python3 '{}' '{}'",
                script.display(),
                fixture.workspace.path().join("acp-wire").display()
            ))
            .await;

        let (send, mut receive) = mpsc::unbounded_channel();
        let (control, control_rx) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(crate::pool::run_prompt_task(
            agent,
            Some(batch),
            None,
            fixture.ctx.clone(),
            send,
            Some(control_rx),
            "job-wake-fixture".into(),
            Default::default(),
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.prompts() == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the wake reaches ACP");
        control
            .send(crate::pool::ControlSignal::Interrupt)
            .unwrap_or_else(|_| panic!("the wake turn is still running"));
        first.await.unwrap();
        let cancelled = receive.recv().await.unwrap();
        assert!(matches!(
            cancelled.outcome,
            crate::pool::PromptOutcome::Cancelled
        ));
        assert!(
            !acknowledged.exists(),
            "the interrupted turn did not finish"
        );

        // The main loop requeues the interrupted batch behind the new message.
        let mut queue = crate::queue::EventQueue::new(crate::config::DedupMode::Queue);
        queue.requeue_as_cancelled(
            cancelled.batch.expect("an interrupt carries the wake"),
            crate::queue::CancelReason::Interrupt,
        );
        let message = nostr::EventBuilder::new(nostr::Kind::Custom(9), "owner follow-up")
            .tag(nostr::Tag::parse(["h", &fixture.inbox.channel.to_string()]).unwrap())
            .tag(nostr::Tag::parse(["e", &fixture.root.id.to_hex()]).unwrap())
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert!(queue.push(QueuedEvent {
            channel_id: fixture.inbox.channel,
            scope: scope.clone(),
            event: message,
            received_at: std::time::Instant::now(),
            prompt_tag: "@mention".into(),
            edit: None,
        }));
        let merged = queue.flush_next().expect("the merged re-prompt");
        assert_eq!(merged.cancelled_events.len(), 1);
        assert_eq!(merged.cancelled_events[0].event.id, event.id);

        let mut agent = cancelled.agent;
        agent.state.sessions.insert(scope, "worker-job-test".into());
        let mut continued = fixture.run(agent, Some(merged)).await;
        assert!(matches!(
            continued.outcome,
            crate::pool::PromptOutcome::Ok(_)
        ));
        continued.agent.acp.shutdown().await;
        assert_eq!(fixture.prompts(), 2);
        assert_eq!(
            std::fs::read_to_string(&acknowledged).unwrap().trim(),
            event.id.to_hex(),
            "the continuation delivered the carried wake",
        );
        fixture.server.abort();
    }

    #[test]
    fn bounded_offered_job_set_evicts_oldest_at_capacity() {
        let mut offered = BoundedJobSet::new(3);
        assert!(offered.insert("job-1".into()));
        assert!(!offered.insert("job-1".into()));
        assert!(offered.insert("job-2".into()));
        assert!(offered.insert("job-3".into()));
        assert_eq!(offered.len(), 3);
        assert!(offered.contains("job-1"));

        assert!(offered.insert("job-4".into()));
        assert_eq!(offered.len(), 3);
        assert!(!offered.contains("job-1"), "oldest job ID must be evicted");
        assert!(offered.contains("job-2"));
        assert!(offered.contains("job-3"));
        assert!(offered.contains("job-4"));
    }
}
