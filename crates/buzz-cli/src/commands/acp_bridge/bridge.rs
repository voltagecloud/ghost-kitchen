//! The ACP agent loop: maps ACP sessions to Buzz threads and remote agent
//! turns to ACP prompt turns.
//!
//! One task owns all state. It reads client frames, relay events, and the
//! results of background relay calls from bounded channels, so the relay
//! boundary can be replaced in tests (see [`BridgeRelay`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use nostr::{Event, EventId};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::Instant;

use super::frames::{self, Scope, Signal};
use super::names::{self, Names};
use super::projects;
use super::prompt::{self, Prompt, RecoveryPrompts};
use super::thread_items;
use super::views::BranchViews;
use super::wire::{self, Inbound, StdinMsg};
use super::workspaces::{self, Route};
use crate::error::CliError;

#[path = "followup.rs"]
mod followup;
#[path = "history.rs"]
mod history;
#[path = "peer_messages.rs"]
mod peer_messages;
#[path = "thread_view.rs"]
mod thread_view;

/// ACP protocol version the bridge speaks.
const PROTOCOL_VERSION: u64 = 1;
/// Most ACP sessions (one Buzz thread each) a bridge process keeps. At the
/// cap, `session/new` evicts the least recently used session without a
/// running prompt.
pub(crate) const MAX_SESSIONS: usize = 64;
/// Relay event ids remembered for de-duplication across reconnect replays.
const SEEN_EVENT_CAP: usize = 4096;
const HISTORY_LIVE_BYTES: usize = 4 * 1024 * 1024;
/// Own prompt ids remembered per session, to skip their relay echo.
const OWN_EVENT_CAP: usize = 256;
/// Agent thread replies held per session while telemetry may still stream
/// the same text.
pub(crate) const DEFERRED_REPLY_CAP: usize = 32;
/// Most streamed agent text kept per prompt for reply de-duplication. Text
/// past the cap is not compared, so a reply repeating it is shown twice
/// rather than lost.
const STREAMED_TEXT_CAP: usize = 256 * 1024;
/// Wait before re-signing a prompt identical to an earlier one, so its
/// one-second timestamp, and with it the event id, differs.
const DUPLICATE_RESIGN_DELAY: Duration = Duration::from_millis(1100);
const OUT_QUEUE: usize = 256;
const IN_QUEUE: usize = 4;
const OPS_QUEUE: usize = 64;
/// Most workspace lookups for first prompts and `/fresh` in flight at once.
const MAX_ROUTE_OPS: usize = 4;
/// Time allowed for queued client frames to drain after the loop ends.
const WRITER_DRAIN: Duration = Duration::from_secs(5);

const SETTINGS_ADVISORY: &str = "This thread has different agent settings. Continue its existing session or mention me in a new thread.";

/// Start of the reply the sandbox manager posts when a mention targets an
/// ended thread session (`failure_notice` in
/// `crates/buzz-sandbox-reaper/src/mentions/worker.rs`).
pub(crate) const SESSION_ENDED_NOTICE: &str = "This thread's agent session ended";
/// Most characters of the manager's ended notice repeated to the user.
const ENDED_REASON_CHARS: usize = 1000;

/// Reply that resends the unanswered message in the same thread.
pub(crate) const RECOVER_COMMAND: &str = "/recover";
/// Reply that resends the unanswered message as a new thread.
pub(crate) const FRESH_COMMAND: &str = "/fresh";

/// The relay operations the bridge needs. Production uses the buzz-cli
/// client; tests use an in-memory fake.
pub(crate) trait BridgeRelay: Send + Sync + 'static {
    /// Replace the channels covered by the live thread subscription.
    fn set_channels(&self, _channels: Vec<uuid::Uuid>) {}

    /// Return the authenticated relay identity used to verify membership rosters.
    fn relay_identity(&self) -> impl Future<Output = Result<nostr::PublicKey, CliError>> + Send {
        async { Err(CliError::Other("relay identity unavailable".into())) }
    }

    /// Query signed stored events; failures must propagate.
    fn query(&self, _filter: Value) -> impl Future<Output = Result<Vec<Event>, CliError>> + Send {
        async { Err(CliError::Other("history queries unavailable".into())) }
    }

    /// Build and sign a kind 9 prompt in `channel` that mentions the agent: a
    /// thread root when `thread_root` is `None`, otherwise a reply in that
    /// thread.
    fn prepare_prompt(
        &self,
        channel: uuid::Uuid,
        content: String,
        thread_root: Option<String>,
    ) -> impl Future<Output = Result<Event, CliError>> + Send;

    /// Prepare bounded image content; relays without upload support refuse it.
    fn prepare_content(
        &self,
        channel: uuid::Uuid,
        prompt: Prompt,
        thread_root: Option<String>,
    ) -> impl Future<Output = Result<Event, CliError>> + Send {
        async move {
            if !prompt.images.is_empty() || !prompt.context.is_empty() || !prompt.media.is_empty() {
                return Err(CliError::Other("image upload unavailable".into()));
            }
            self.prepare_prompt(channel, prompt.text, thread_root).await
        }
    }

    /// Store a signed event on the relay.
    fn submit(&self, event: Event) -> impl Future<Output = Result<(), CliError>> + Send;

    /// Optional pre-submit Order Up job-event binding callback invoked strictly
    /// after the event's final `event.id` (`thread_root`) is signed and before
    /// [`Self::submit`] publishes the mention to the relay.
    fn bind_job_thread(
        &self,
        _channel: uuid::Uuid,
        _thread_root: &str,
        _nonce: &str,
    ) -> impl Future<Output = Result<(), CliError>> + Send {
        async { Ok(()) }
    }

    /// Publish a signed ephemeral event (an observer control frame).
    fn publish_ephemeral(&self, event: Event) -> impl Future<Output = Result<(), CliError>> + Send;
}

/// Events from the relay subscription task.
#[derive(Debug)]
pub(crate) enum RelayInbound {
    /// Subscriptions are installed and caught up; prompts may be posted.
    Live,
    /// The connection dropped; a reconnect is in progress.
    Down,
    /// A telemetry frame or a channel message.
    Event(Box<Event>),
    /// Reconnects keep failing. Running prompts fail with this message, and
    /// new ones fail until the subscription is live again. Reconnects
    /// continue.
    Unreachable(String),
}

/// Bridge timeouts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// Without telemetry, how long after an agent reply in the thread the
    /// prompt ends. Telemetry can be absent when the signer is not the
    /// agent's owner, because frames are encrypted to the owner.
    pub no_telemetry_grace: Duration,
    /// How long a cancelled prompt waits for the turn to end before it
    /// reports `cancelled` anyway.
    pub cancel_wait: Duration,
    /// After a turn has sent liveness frames, how long a silent turn may last
    /// before the prompt fails (for example, frames lost in a reconnect).
    pub turn_silence: Duration,
    /// How long an agent reply that arrives during a telemetry-bound turn is
    /// held before it is shown: long enough for trailing telemetry of the
    /// same text to arrive, so the reply is not shown twice, and short enough
    /// that a long turn still shows the agent's thread posts as they happen.
    pub live_reply_delay: Duration,
    /// Thread mode: how long a prompt waits on the agents it mentioned while
    /// none of them replies or types in the thread. Then the prompt ends
    /// with a note, and later replies still arrive in the session.
    pub mention_wait: Duration,
    /// Single-agent mode: how long a prompt waits for worker pickup
    /// (prompt-bound start or liveness telemetry, an agent reply, or a manager failure notice)
    /// before failing the turn so Paseo and Order Up do not hang indefinitely
    /// if a Sandbox Pod crashes before connecting.
    pub startup_wait: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        let startup_wait_secs = std::env::var("BUZZ_ACP_STARTUP_WAIT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| s.clamp(5, 3600))
            .unwrap_or(180);
        Self {
            no_telemetry_grace: Duration::from_secs(15),
            cancel_wait: Duration::from_secs(15),
            turn_silence: Duration::from_secs(120),
            live_reply_delay: Duration::from_secs(3),
            mention_wait: Duration::from_secs(600),
            startup_wait: Duration::from_secs(startup_wait_secs),
        }
    }
}

/// A bounded set of recently seen event ids.
struct RecentIds {
    order: VecDeque<EventId>,
    set: HashSet<EventId>,
    cap: usize,
}

impl RecentIds {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap,
        }
    }

    /// Insert `id`; returns false when it was already present.
    fn insert(&mut self, id: EventId) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    fn contains(&self, id: &EventId) -> bool {
        self.set.contains(id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// A `/fresh` waiting for its workspace lookup; nothing is prepared yet.
    Resolving,
    /// Waiting for the relay subscription before posting.
    AwaitingRelay,
    Preparing,
    Submitting,
    Posted,
}

struct CancelState {
    request_id: String,
    deadline: Instant,
}

struct PendingPrompt {
    request_id: Value,
    generation: u64,
    prompt: Prompt,
    /// Original input for recovery, promoted only when the relay holds the event.
    replay: Option<Prompt>,
    phase: Phase,
    /// The posted prompt's event id, known once it is signed.
    event_id: Option<String>,
    /// The posted prompt's timestamp, known once it is signed.
    created_at: Option<nostr::Timestamp>,
    /// Whether this prompt created the thread root.
    is_root: bool,
    unaddressed: bool,
    /// The remote turn whose triggering events include this prompt.
    turn_id: Option<String>,
    stop_reason: Option<String>,
    /// The remote prompt response's validated ACP `Usage`, if it reported one.
    usage: Option<Value>,
    cancel: Option<CancelState>,
    fallback_deadline: Option<Instant>,
    legacy_completion: Option<Instant>,
    silence_deadline: Option<Instant>,
    /// Thread mode: the agents this prompt mentioned, each with whether it
    /// has replied since. The prompt ends once all have replied and gone
    /// quiet for [`Timing::no_telemetry_grace`].
    awaiting: Vec<(nostr::PublicKey, bool)>,
    /// Thread mode: when the wait on [`Self::awaiting`] gives up, moved on
    /// by each reply or typing indicator of a mentioned agent.
    wait_deadline: Option<Instant>,
    /// The background preparation, stopped when this prompt is dropped.
    prepare: Option<PrepareTask>,
    /// Single-use Order Up bind nonce stripped from the incoming prompt text.
    job_bind_nonce: Option<String>,
}

impl PendingPrompt {
    fn new(request_id: Value, generation: u64, prompt: Prompt, phase: Phase) -> Self {
        Self {
            request_id,
            generation,
            prompt,
            replay: None,
            phase,
            event_id: None,
            created_at: None,
            is_root: false,
            unaddressed: false,
            turn_id: None,
            stop_reason: None,
            usage: None,
            cancel: None,
            fallback_deadline: None,
            legacy_completion: None,
            silence_deadline: None,
            awaiting: Vec::new(),
            wait_deadline: None,
            prepare: None,
            job_bind_nonce: None,
        }
    }
}

/// Aborts a prompt's preparation when the prompt is cancelled, finished, or
/// replaced, so a prompt that is gone never waits for a slot, uploads, or signs.
struct PrepareTask(tokio::task::AbortHandle);

impl Drop for PrepareTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Session {
    /// The client asked for structured `_buzz/thread_item` notifications
    /// (`_meta.buzz.threadItems`); otherwise posts arrive as text chunks.
    items: bool,
    /// Posting and replay channel; unresolved new sessions select it on
    /// their first prompt. Loaded roots retain their channel; `/fresh` routes again.
    channel: Option<uuid::Uuid>,
    id: String,
    /// Changes on replay installation, fencing pending presentation lookups.
    replay_epoch: u64,
    peer_messages: VecDeque<peer_messages::Queued>,
    /// Thread root event id, once the first prompt is signed.
    root: Option<String>,
    /// The root the relay is known to hold: it accepted the root, or a reply
    /// in its thread (the relay refuses a reply whose thread does not
    /// exist). Only this root's link reaches the client, and only while it
    /// is still [`Self::root`].
    confirmed_root: Option<String>,
    /// The root whose first link this bridge has sent the client
    /// (see [`thread_link_update`]).
    linked_root: Option<String>,
    /// The client's working directory; `/fresh` resolves its channel again.
    cwd: Option<String>,
    /// The workspace of the working directory, recorded on each new thread
    /// root as [`workspaces::WORKSPACE_TAG`].
    workspace: Option<String>,
    /// The `<owner>/<repo>` project of the `session/new` working directory,
    /// or of a loaded thread's root; recorded on each new thread root
    /// outside a workspace.
    project: Option<String>,
    /// The sandbox manager's notice that this thread's agent session ended,
    /// up to [`ENDED_REASON_CHARS`]. New prompts are not posted until the
    /// user replies `/recover` or `/fresh`.
    ended: Option<String>,
    generation: u64,
    /// [`Bridge::tick`] when the session was created or last prompted.
    last_used: u64,
    own_events: RecentIds,
    /// Agent message text telemetry streamed since the latest prompt, up to
    /// [`STREAMED_TEXT_CAP`]. An agent kind 9 reply contained in it repeats
    /// streamed text and is not emitted. Agents post replies with
    /// `buzz messages send`, so a reply usually differs from the streamed
    /// narration and is shown.
    streamed: String,
    /// The agent's kind 9 replies that arrived during a telemetry-bound turn,
    /// each with the time it may be shown. Each is emitted once that time
    /// passes or the turn ends, except those the turn streamed.
    deferred: Vec<(String, Instant)>,
    /// Agent replies not held because [`DEFERRED_REPLY_CAP`] was reached.
    deferred_dropped: usize,
    recovery: RecoveryPrompts,
    pending: Option<PendingPrompt>,
}

/// A reply that continues an ended session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recovery {
    /// Resend in the same thread. The new mention lets the sandbox manager
    /// try to restore the session.
    SameThread,
    /// Resend as a new thread root: a new session with an empty workspace.
    NewThread,
}

/// Parse a `/recover` or `/fresh` reply. Returns the command and the text
/// after it, which replaces the resent message when not empty.
pub(crate) fn parse_recovery(text: &str) -> Option<(Recovery, &str)> {
    let text = text.trim();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let command = match word {
        RECOVER_COMMAND => Recovery::SameThread,
        FRESH_COMMAND => Recovery::NewThread,
        _ => return None,
    };
    Some((command, rest.trim()))
}

/// Results of background relay calls, fenced by session generation.
enum Op {
    PeerNameWarmed,
    /// The facts of a queued post in a structured session.
    PeerFacts {
        session: String,
        epoch: u64,
        root: String,
        event: EventId,
        facts: thread_items::Facts,
    },
    /// Whether a telemetry author's profile attests the owner.
    AgentChecked {
        agent: nostr::PublicKey,
        own: bool,
    },
    PeerNamed {
        session: String,
        epoch: u64,
        root: String,
        event: EventId,
        label: String,
    },
    /// The workspace lookup of a first prompt or `/fresh`.
    Refreshed {
        session: String,
        generation: u64,
        result: Result<Route, CliError>,
    },
    HistoryListed {
        id: Value,
        result: Result<Value, CliError>,
    },
    HistoryLoaded {
        id: Value,
        session: String,
        token: u64,
        prior: Option<(u64, u64)>,
        result: Result<history::Replay, CliError>,
    },
    Prepared {
        session: String,
        generation: u64,
        result: Result<Event, CliError>,
        /// Thread mode: the agents among the keys the signed event mentions.
        awaiting: Vec<nostr::PublicKey>,
    },
    Submitted {
        session: String,
        generation: u64,
        /// The submitted event's id when it created the thread root.
        root: Option<String>,
        /// The root of the submitted event's thread: its own id, or the
        /// NIP-10 root it replies to. `None` for a reply without one, which
        /// confirms nothing.
        thread: Option<String>,
        result: Result<(), CliError>,
    },
    CancelPublished {
        session: String,
        generation: u64,
        result: Result<(), CliError>,
    },
}

struct HistoryLoad {
    token: u64,
    /// The load asked for structured items.
    items: bool,
    overflowed: bool,
    /// The project of the client's `cwd`, adopted by an untagged root.
    project: Option<String>,
    /// The client's `cwd`, from which `/fresh` routes a new root.
    cwd: Option<String>,
}

/// Run the bridge until the client closes stdin (`Ok`) or stdout, stdin, or
/// the relay subscription fails (`Err`).
pub(crate) async fn run_bridge<R, I, O>(
    scope: Scope,
    relay: Arc<R>,
    mut relay_rx: mpsc::Receiver<RelayInbound>,
    input: I,
    output: O,
    timing: Timing,
) -> Result<(), CliError>
where
    R: BridgeRelay,
    I: AsyncBufRead + Unpin + Send + 'static,
    O: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, out_rx) = mpsc::channel(OUT_QUEUE);
    let mut writer = tokio::spawn(wire::write_frames(out_rx, output));
    let (in_tx, mut in_rx) = mpsc::channel(IN_QUEUE);
    let reader = tokio::spawn(wire::read_frames(input, in_tx));
    let (ops_tx, mut ops_rx) = mpsc::channel(OPS_QUEUE);

    let mut bridge = Bridge {
        views: BranchViews::new(scope.paseo_code.clone(), scope.home.clone()),
        workspaces: Arc::new(workspaces::Cache::trusting(&scope)),
        scope,
        relay,
        out: out_tx,
        ops: ops_tx,
        timing,
        sessions: HashMap::new(),
        history_ops: 0,
        memberships: Arc::new(history::Memberships::default()),
        loading: HashMap::new(),
        history_live: Vec::new(),
        history_live_bytes: 0,
        relay_live: false,
        relay_error: None,
        seen: RecentIds::new(SEEN_EVENT_CAP),
        tick: 0,
        names: Arc::new(Names::default()),
        peer_names: 0,
        prepares: Arc::new(Semaphore::new(4)),
        route_ops: 0,
        view: thread_view::View::default(),
    };
    let mut result = bridge.run(&mut in_rx, &mut relay_rx, &mut ops_rx).await;
    // Accepted peer text and the writer share one bounded graceful drain.
    let drain_deadline = Instant::now() + WRITER_DRAIN;
    if result.is_ok() {
        result =
            match tokio::time::timeout_at(drain_deadline, bridge.flush_peer_messages_on_shutdown())
                .await
            {
                Ok(result) => result,
                Err(_) => Err(CliError::Other(
                    "acp-bridge: peer messages did not drain before exit".into(),
                )),
            };
    }
    reader.abort();
    drop(bridge);
    if tokio::time::timeout_at(drain_deadline, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
        result = Err(CliError::Other(
            "acp-bridge: stdout did not drain before exit".into(),
        ));
    }
    result
}

struct Bridge<R> {
    names: Arc<Names>,
    /// Thread mode: the structured thread view's state.
    view: thread_view::View,
    /// Background `paseo-code view` runs for replayed agent file paths.
    views: Arc<BranchViews>,
    peer_names: usize,
    prepares: Arc<Semaphore>,
    scope: Scope,
    relay: Arc<R>,
    out: mpsc::Sender<Value>,
    ops: mpsc::Sender<Op>,
    timing: Timing,
    sessions: HashMap<String, Session>,
    history_ops: usize,
    memberships: Arc<history::Memberships>,
    loading: HashMap<String, HistoryLoad>,
    history_live: Vec<Event>,
    history_live_bytes: usize,
    relay_live: bool,
    /// Set while reconnects keep failing; cleared when the relay is live.
    relay_error: Option<String>,
    seen: RecentIds,
    /// Counter that orders session use, for eviction.
    tick: u64,
    /// Workspace lookups shared with listing.
    workspaces: Arc<workspaces::Cache>,
    /// Workspace lookups in flight for first prompts and `/fresh`.
    route_ops: usize,
}

fn stdout_closed() -> CliError {
    CliError::Other("acp-bridge: stdout closed".into())
}

impl<R: BridgeRelay> Bridge<R> {
    fn sync_channels(&self) {
        let mut channels: Vec<_> = self
            .sessions
            .values()
            .filter_map(|session| session.channel)
            .collect();
        channels.sort_unstable();
        channels.dedup();
        self.relay.set_channels(channels);
    }

    async fn run(
        &mut self,
        in_rx: &mut mpsc::Receiver<StdinMsg>,
        relay_rx: &mut mpsc::Receiver<RelayInbound>,
        ops_rx: &mut mpsc::Receiver<Op>,
    ) -> Result<(), CliError> {
        loop {
            self.sync_channels();
            let deadline = self.next_deadline();
            let sleep_until = deadline.unwrap_or_else(Instant::now);
            tokio::select! {
                msg = in_rx.recv() => match msg {
                    Some(StdinMsg::Frame(frame)) => self.on_client_frame(frame).await?,
                    Some(StdinMsg::Failed(e)) => {
                        return Err(CliError::Other(format!("acp-bridge: stdin read failed: {e}")));
                    }
                    Some(StdinMsg::Eof) | None => return Ok(()),
                },
                inbound = relay_rx.recv() => match inbound {
                    Some(RelayInbound::Live) => {
                        self.relay_live = true;
                        self.relay_error = None;
                        self.start_waiting_prompts();
                    }
                    Some(RelayInbound::Down) => self.relay_live = false,
                    Some(RelayInbound::Event(event)) => self.on_relay_event(*event).await?,
                    Some(RelayInbound::Unreachable(message)) => {
                        eprintln!("{message}");
                        self.fail_all_prompts(&message).await?;
                        self.relay_error = Some(message);
                    }
                    None => {
                        let message = "acp-bridge: relay subscription ended".to_string();
                        self.fail_all_prompts(&message).await?;
                        return Err(CliError::Other(message));
                    }
                },
                Some(op) = ops_rx.recv() => self.on_op(op).await?,
                _ = tokio::time::sleep_until(sleep_until), if deadline.is_some() => {
                    self.on_deadlines().await?;
                }
            }
        }
    }

    async fn send(&self, frame: Value) -> Result<(), CliError> {
        self.out.send(frame).await.map_err(|_| stdout_closed())
    }

    async fn respond_error(&self, id: Value, code: i32, message: &str) -> Result<(), CliError> {
        self.send(wire::err(id, code, message)).await
    }

    // ---- client frames -------------------------------------------------

    async fn on_client_frame(&mut self, frame: Inbound) -> Result<(), CliError> {
        match frame {
            Inbound::Request { id, method, params } => self.on_request(id, &method, params).await,
            Inbound::Notification { method, params } => {
                if method == "session/cancel" {
                    self.on_cancel(&params).await?;
                }
                Ok(())
            }
            Inbound::Response => Ok(()),
            Inbound::Invalid { id, code, message } => self.respond_error(id, code, &message).await,
        }
    }

    async fn on_request(&mut self, id: Value, method: &str, params: Value) -> Result<(), CliError> {
        match method {
            "initialize" => {
                self.send(wire::ok(
                    id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "agentCapabilities": {
                            "loadSession": true,
                            "sessionCapabilities": {"list": {}},
                            "promptCapabilities": {
                                "image": true,
                                "audio": false,
                                "embeddedContext": true,
                            },
                        },
                        "authMethods": [],
                        "agentInfo": {
                            "name": "buzz-acp-bridge",
                            "title": if self.scope.agent.is_some() {
                                "Buzz remote agent"
                            } else {
                                "Buzz channel threads"
                            },
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    }),
                ))
                .await
            }
            "authenticate" => self.send(wire::ok(id, json!({}))).await,
            "session/new" => self.on_session_new(id, &params).await,
            "session/list" => self.on_history_list(id, &params).await,
            // A fixed native handle lets Paseo import the one local inbox
            // without creating a relay thread or requiring channel history.
            "session/load"
                if self.scope.agent.is_none()
                    && params.get("sessionId").and_then(Value::as_str) == Some("buzz-inbox") =>
            {
                self.send(wire::ok(id, json!({}))).await
            }
            "session/load" => self.on_history_load(id, &params).await,
            "session/prompt" => self.on_prompt(id, &params).await,
            _ => {
                self.respond_error(
                    id,
                    wire::METHOD_NOT_FOUND,
                    &format!("method not supported by buzz acp-bridge: {method}"),
                )
                .await
            }
        }
    }

    /// Create an inert session. Retain an immediate legacy route when
    /// available; otherwise resolve routing on the first prompt.
    async fn on_session_new(&mut self, id: Value, params: &Value) -> Result<(), CliError> {
        if !self.session_fits() {
            return self.sessions_full(id).await;
        }
        let cwd = params.get("cwd").and_then(Value::as_str).map(str::to_owned);
        let route = workspaces::immediate(&self.scope, cwd.as_deref());
        let items = self.scope.agent.is_none() && thread_items::wants_items(params);
        self.create_session(id, cwd, route, items).await
    }

    /// Whether a new session fits, if need be in an idle session's place.
    /// Session creation evicts an idle session only when the cap is reached.
    fn session_fits(&self) -> bool {
        self.sessions.len() < MAX_SESSIONS || self.sessions.values().any(|s| s.pending.is_none())
    }

    async fn sessions_full(&self, id: Value) -> Result<(), CliError> {
        self.respond_error(
            id,
            wire::INTERNAL_ERROR,
            &format!(
                "acp-bridge has {MAX_SESSIONS} sessions with running prompts; wait for one to finish"
            ),
        )
        .await
    }

    /// Insert an inert session, retaining an immediate legacy route if present.
    /// At the cap it takes the least recently used idle session's place.
    async fn create_session(
        &mut self,
        id: Value,
        cwd: Option<String>,
        route: Option<Route>,
        items: bool,
    ) -> Result<(), CliError> {
        if self.sessions.len() >= MAX_SESSIONS && !self.evict_idle_session().await? {
            return self.sessions_full(id).await;
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        let last_used = self.next_tick();
        let project = cwd
            .as_deref()
            .and_then(|cwd| projects::project_of_cwd(&self.scope.home, cwd));
        self.sessions.insert(
            session_id.clone(),
            Session {
                items,
                channel: route.as_ref().map(|r| r.channel),
                id: session_id.clone(),
                replay_epoch: 0,
                peer_messages: VecDeque::new(),
                root: None,
                confirmed_root: None,
                linked_root: None,
                cwd,
                workspace: route.and_then(|r| r.workspace),
                project,
                ended: None,
                generation: 0,
                last_used,
                own_events: RecentIds::new(OWN_EVENT_CAP),
                streamed: String::new(),
                deferred: Vec::new(),
                deferred_dropped: 0,
                recovery: RecoveryPrompts::default(),
                pending: None,
            },
        );
        self.send(wire::ok(id, json!({ "sessionId": session_id })))
            .await
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Drop the least recently used session without a running prompt.
    /// Returns false when every session has one.
    async fn evict_idle_session(&mut self) -> Result<bool, CliError> {
        let oldest = self
            .sessions
            .values()
            .filter(|s| s.pending.is_none())
            .min_by_key(|s| s.last_used)
            .map(|s| s.id.clone());
        let Some(id) = oldest else {
            return Ok(false);
        };
        self.flush_peer_messages(&id, true).await?;
        self.forget_view(&id);
        Ok(self.sessions.remove(&id).is_some())
    }

    async fn on_prompt(&mut self, id: Value, params: &Value) -> Result<(), CliError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let text = match prompt::parse(params.get("prompt")) {
            Ok(text) => text,
            Err(message) => return self.respond_error(id, wire::INVALID_PARAMS, &message).await,
        };
        if self.scope.agent.is_none() && session_id == "buzz-inbox" {
            return self.answer_inbox(id, session_id, &text.text).await;
        }
        let Some(session) = self.sessions.get_mut(session_id) else {
            return self
                .respond_error(
                    id,
                    wire::INVALID_PARAMS,
                    &format!("unknown session: {session_id}"),
                )
                .await;
        };
        if session.pending.is_some() {
            return self
                .respond_error(
                    id,
                    wire::INVALID_REQUEST,
                    "a prompt is already running in this session",
                )
                .await;
        }
        if let Some(error) = &self.relay_error {
            let message = error.clone();
            return self.respond_error(id, wire::INTERNAL_ERROR, &message).await;
        }
        if session.ended.is_some() {
            return self.on_ended_prompt(id, session_id, text).await;
        }
        if session.channel.is_none() {
            return self.resolve_prompt_route(id, session_id, text).await;
        }
        self.begin_prompt(id, session_id, text.clone(), text);
        Ok(())
    }

    /// End a local attention turn without preparing or publishing an event.
    async fn answer_inbox(&self, id: Value, session_id: &str, text: &str) -> Result<(), CliError> {
        let summary = match prompt::sync_summary(text) {
            Some(rest) if !rest.trim().is_empty() => rest.trim(),
            Some(_) => "New unread Buzz mentions.",
            None => {
                "Open the Buzz inbox to reply to a thread. This notification session is read-only."
            }
        };
        let summary: String = summary.chars().take(2048).collect();
        self.send(wire::session_update(
            session_id,
            wire::agent_text_chunk(&summary),
        ))
        .await?;
        self.send(wire::ok(id, json!({ "stopReason": "end_turn" })))
            .await
    }

    /// Answer a prompt to an ended session: continue on `/recover` or
    /// `/fresh`, otherwise repeat the choices without posting anything.
    async fn on_ended_prompt(
        &mut self,
        id: Value,
        session_id: &str,
        text: Prompt,
    ) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        // Older managers may omit recovery guidance. Only an explicit
        // no-checkpoint refusal rules out a manual same-thread retry.
        let command = parse_recovery(&text.text).filter(|(command, _)| {
            *command != Recovery::SameThread || !session.ended.as_deref().is_some_and(no_checkpoint)
        });
        let body = match command {
            Some((_, rest))
                if !rest.is_empty() || !text.images.is_empty() || !text.context.is_empty() =>
            {
                Some(Prompt {
                    text: rest.to_owned(),
                    ..text.clone()
                })
            }
            Some(_) => session.recovery.latest(),
            None => None,
        };
        let (Some((command, _)), Some(body)) = (command, body) else {
            self.show_ended(session_id).await?;
            return self
                .send(wire::ok(id, json!({ "stopReason": "end_turn" })))
                .await;
        };
        if command == Recovery::SameThread {
            if body.context_channel.is_some() && body.context_channel != session.channel {
                return self
                    .respond_error(id, wire::INVALID_PARAMS, prompt::ATTACH_AGAIN)
                    .await;
            }
            session.ended = None;
            self.send(wire::session_update(
                session_id,
                wire::available_commands(&[]),
            ))
            .await?;
            self.begin_prompt(id, session_id, body.clone(), body);
            return Ok(());
        }
        // A new root posts where the working directory routes now: a moved
        // or deleted workspace never reuses the old channel.
        if let Some(route) = workspaces::immediate(&self.scope, session.cwd.as_deref()) {
            return self.start_fresh(id, session_id, body, route).await;
        }
        self.resolve_prompt_route(id, session_id, body).await
    }

    /// Resolve a new session or `/fresh` before preparing any publication.
    async fn resolve_prompt_route(
        &mut self,
        id: Value,
        session_id: &str,
        body: Prompt,
    ) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        if self.route_ops >= MAX_ROUTE_OPS {
            return self
                .respond_error(
                    id,
                    wire::INTERNAL_ERROR,
                    "workspace lookups are busy; retry",
                )
                .await;
        }
        self.route_ops += 1;
        session.generation += 1;
        let generation = session.generation;
        let cwd = session.cwd.clone();
        // Block other prompts and accept cancellation while resolving.
        // For `/fresh`, retain the ended state until the lookup succeeds.
        session.pending = Some(PendingPrompt::new(id, generation, body, Phase::Resolving));
        let (relay, scope, cache, ops) = (
            Arc::clone(&self.relay),
            self.scope.clone(),
            Arc::clone(&self.workspaces),
            self.ops.clone(),
        );
        let session = session_id.to_owned();
        tokio::spawn(async move {
            let result = workspaces::resolve(relay.as_ref(), &scope, &cache, cwd.as_deref()).await;
            let _ = ops
                .send(Op::Refreshed {
                    session,
                    generation,
                    result,
                })
                .await;
        });
        Ok(())
    }

    /// Resend `body` as a new thread root by `route`, linking the old root
    /// in its own channel.
    async fn start_fresh(
        &mut self,
        id: Value,
        session_id: &str,
        body: Prompt,
        route: Route,
    ) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        if body
            .context_channel
            .is_some_and(|channel| channel != route.channel)
        {
            return self
                .respond_error(id, wire::INVALID_PARAMS, prompt::ATTACH_AGAIN)
                .await;
        }
        session.ended = None;
        session.recovery.clear_submissions();
        let posted = match (session.root.take(), session.channel) {
            (Some(old_root), Some(channel)) => Prompt {
                text: format!(
                    "{}\n\nPrevious thread (its agent session ended): {}",
                    body.text,
                    message_link(channel, &old_root)
                ),
                ..body.clone()
            },
            _ => body.clone(),
        };
        session.channel = Some(route.channel);
        session.workspace = route.workspace;
        self.send(wire::session_update(
            session_id,
            wire::available_commands(&[]),
        ))
        .await?;
        self.begin_prompt(id, session_id, posted, body);
        Ok(())
    }

    /// Tell the user the session ended, why, and offer `/fresh`, plus
    /// `/recover` when the manager's notice invites a mention here.
    async fn show_ended(&self, session_id: &str) -> Result<(), CliError> {
        let session = self.sessions.get(session_id);
        let root = session.and_then(|s| s.root.as_deref()).unwrap_or_default();
        let reason = session.and_then(|s| s.ended.as_deref()).unwrap_or_default();
        let Some(channel) = session.and_then(|s| s.channel) else {
            return Ok(());
        };
        let notice = ended_notice(reason, &message_link(channel, root));
        self.send(wire::session_update(
            session_id,
            wire::agent_text_chunk(&notice),
        ))
        .await?;
        self.send(wire::session_update(
            session_id,
            wire::available_commands(&ended_commands(reason)),
        ))
        .await
    }
    /// Start a prompt that posts `posted`; `user_text` is what a later
    /// `/recover` or `/fresh` resends.
    fn begin_prompt(
        &mut self,
        id: Value,
        session_id: &str,
        mut posted: Prompt,
        mut user_text: Prompt,
    ) {
        let tick = self.next_tick();
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        let (bind_nonce, clean_posted) = super::strip_order_up_bind_marker(&posted.text);
        if bind_nonce.is_some() {
            posted.text = clean_posted;
            let (_, clean_user) = super::strip_order_up_bind_marker(&user_text.text);
            user_text.text = clean_user;
        }
        session.last_used = tick;
        session.generation += 1;
        session.streamed.clear();
        session.deferred.clear();
        let mut pending = PendingPrompt::new(id, session.generation, posted, Phase::AwaitingRelay);
        pending.job_bind_nonce = bind_nonce;
        pending.replay = Some(Prompt {
            images: Vec::new(),
            ..user_text
        });
        session.pending = Some(pending);
        if self.relay_live {
            self.start_prepare(session_id.to_owned(), Duration::ZERO);
        }
    }

    fn start_waiting_prompts(&mut self) {
        let waiting: Vec<String> = self
            .sessions
            .values()
            .filter(|s| {
                s.pending
                    .as_ref()
                    .is_some_and(|p| p.phase == Phase::AwaitingRelay)
            })
            .map(|s| s.id.clone())
            .collect();
        for session_id in waiting {
            self.start_prepare(session_id, Duration::ZERO);
        }
    }

    /// Sign the pending prompt in the background, after `delay`.
    fn start_prepare(&mut self, session_id: String, delay: Duration) {
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let root = session.root.clone();
        let Some(channel) = session.channel else {
            return;
        };
        let Some(pending) = session.pending.as_mut() else {
            return;
        };
        pending.phase = Phase::Preparing;
        let generation = pending.generation;
        let prompt = std::mem::take(&mut pending.prompt);
        let relay = Arc::clone(&self.relay);
        let ops = self.ops.clone();
        let prepares = Arc::clone(&self.prepares);
        let (scope, names) = (self.scope.clone(), Arc::clone(&self.names));
        let cache = Arc::clone(&self.workspaces);
        let task = tokio::spawn(async move {
            // Wait for a slot: every holder is bounded by the timeout below,
            // and a cancel while preparing ends the prompt, whose late result
            // the generation check then discards.
            let result = match prepares.acquire_owned().await {
                Ok(_permit) => {
                    tokio::time::sleep(delay).await;
                    tokio::time::timeout(
                        Duration::from_secs(120),
                        followup::prepare(relay.as_ref(), &scope, &cache, channel, prompt, root),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(CliError::Other(
                            "image/message preparation timed out; prompt was not sent".into(),
                        ))
                    })
                }
                Err(_) => Err(CliError::Other(
                    "message preparation stopped; retry this prompt".into(),
                )),
            };
            let (result, awaiting) = match result {
                Ok((event, mut agents)) => {
                    if scope.agent.is_none() && agents.is_empty() {
                        agents = names
                            .agents(relay.as_ref(), mentioned(&scope, &event))
                            .await;
                    }
                    (Ok(event), agents)
                }
                Err(e) => (Err(e), Vec::new()),
            };
            let _ = ops
                .send(Op::Prepared {
                    session: session_id,
                    generation,
                    result,
                    awaiting,
                })
                .await;
        });
        pending.prepare = Some(PrepareTask(task.abort_handle()));
    }

    async fn on_cancel(&mut self, params: &Value) -> Result<(), CliError> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        let Some(pending) = session.pending.as_mut() else {
            return Ok(());
        };
        if pending.cancel.is_some() {
            return Ok(());
        }
        if matches!(
            pending.phase,
            Phase::Resolving | Phase::AwaitingRelay | Phase::Preparing
        ) {
            // Nothing reached the relay; a late Prepared result is fenced out
            // because the pending prompt is gone.
            return self.finish(session_id, "cancelled").await;
        }
        if self.scope.agent.is_none() {
            // The message is posted and stays in the thread. Thread mode
            // owns none of the mentioned agents' turns, so it stops waiting
            // for them and sends no cancel frame.
            return self.finish(session_id, "cancelled").await;
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let generation = pending.generation;
        let Some(channel) = session.channel else {
            return self.fail(session_id, "session has no resolved route").await;
        };
        pending.cancel = Some(CancelState {
            request_id: request_id.clone(),
            deadline: Instant::now() + self.timing.cancel_wait,
        });
        let Some(root) = session.root.as_deref() else {
            return self
                .fail(session_id, "cannot cancel without a signed thread root")
                .await;
        };
        let frame = match frames::cancel_turn_frame(
            &self.scope,
            channel,
            root,
            pending.turn_id.as_deref(),
            &request_id,
        ) {
            Ok(frame) => frame,
            Err(e) => return self.fail(session_id, &cancel_failed(&e)).await,
        };
        let relay = Arc::clone(&self.relay);
        let ops = self.ops.clone();
        let session = session_id.to_owned();
        tokio::spawn(async move {
            let result = relay.publish_ephemeral(frame).await;
            let _ = ops
                .send(Op::CancelPublished {
                    session,
                    generation,
                    result,
                })
                .await;
        });
        Ok(())
    }

    // ---- background results --------------------------------------------

    /// Record that the relay holds `thread`, the session's root, and report
    /// its link once per root or literal /fresh reply, during the turn or
    /// when the confirmation arrives after the prompt ended. Evidence is the
    /// relay accepting the root or a reply in its thread (it refuses a reply
    /// whose thread does not exist), or echoing one of them back. A root
    /// whose publication failed or remains uncertain is never linked.
    async fn confirm_thread(&mut self, session_id: &str, thread: &str) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        if session.root.as_deref() != Some(thread) {
            return Ok(());
        }
        session.confirmed_root = Some(thread.to_owned());
        let Some(channel) = session.channel else {
            return Ok(());
        };
        if session.linked_root.as_deref() == Some(thread) {
            return Ok(());
        }
        session.linked_root = Some(thread.to_owned());
        let link = thread_link_update(channel, thread, None);
        self.send(wire::session_update(session_id, link)).await
    }

    /// The pending prompt of `session_id`, if it is still `generation`.
    fn current(&mut self, session_id: &str, generation: u64) -> Option<&mut Session> {
        self.sessions
            .get_mut(session_id)
            .filter(|s| s.pending.as_ref().map(|p| p.generation) == Some(generation))
    }

    async fn on_op(&mut self, op: Op) -> Result<(), CliError> {
        match op {
            Op::PeerNamed {
                session,
                epoch,
                root,
                event,
                label,
            } => {
                self.peer_names = self.peer_names.saturating_sub(1);
                self.finish_peer_name(&session, epoch, &root, event, label)
                    .await
            }
            Op::PeerFacts {
                session,
                epoch,
                root,
                event,
                facts,
            } => {
                self.peer_names = self.peer_names.saturating_sub(1);
                self.finish_peer_facts(&session, epoch, &root, event, facts)
                    .await
            }
            Op::AgentChecked { agent, own } => {
                self.finish_agent_check(agent, own);
                Ok(())
            }
            Op::PeerNameWarmed => {
                self.peer_names = self.peer_names.saturating_sub(1);
                Ok(())
            }
            Op::Refreshed {
                session,
                generation,
                result,
            } => {
                self.route_ops = self.route_ops.saturating_sub(1);
                let Some(state) = self.current(&session, generation) else {
                    return Ok(());
                };
                if state.pending.as_ref().map(|p| p.phase) != Some(Phase::Resolving) {
                    return Ok(());
                }
                match result {
                    Ok(route) => {
                        let Some(pending) = state.pending.take() else {
                            return Ok(());
                        };
                        self.start_fresh(pending.request_id, &session, pending.prompt, route)
                            .await
                    }
                    // Retain the existing route and root, if any, so the
                    // first prompt or `/fresh` can be retried.
                    Err(error) => self.fail(&session, &error.to_string()).await,
                }
            }

            Op::HistoryListed { id, result } => {
                self.history_ops = self.history_ops.saturating_sub(1);
                self.finish_history_list(id, result).await
            }
            Op::HistoryLoaded {
                id,
                session,
                token,
                prior,
                result,
            } => {
                self.history_ops = self.history_ops.saturating_sub(1);
                let result = self
                    .finish_history_load(id, session, token, prior, result)
                    .await;
                if self.loading.is_empty() {
                    self.history_live.clear();
                    self.history_live_bytes = 0;
                }
                result
            }
            Op::Prepared {
                session,
                generation,
                result,
                awaiting,
            } => {
                if self.current(&session, generation).is_some() {
                    self.flush_peer_messages(&session, true).await?;
                }
                let signer = self.scope.signer.clone();
                let ops = self.ops.clone();
                let Some(state) = self.current(&session, generation) else {
                    return Ok(());
                };
                let mut event = match result {
                    Ok(event) => event,
                    Err(e) => {
                        return self
                            .fail(
                                &session,
                                &format!("could not prepare the Buzz message: {e}"),
                            )
                            .await
                    }
                };
                if state.root.is_none() {
                    match prompt::session_identity(
                        event,
                        &session,
                        state.workspace.as_deref(),
                        state.project.as_deref(),
                        &signer,
                    ) {
                        Ok(signed) => event = signed,
                        Err(error) => {
                            return self
                                .fail(
                                    &session,
                                    &format!("could not persist ACP session identity: {error}"),
                                )
                                .await
                        }
                    }
                }
                let prepared = Prompt::from_event(&event);
                if state.own_events.contains(&event.id) {
                    // Same text, thread and second as an earlier prompt (a
                    // quick `/recover`): the relay would take it as a
                    // duplicate and nothing would answer. Sign it again once
                    // the timestamp has moved on.
                    let task = tokio::spawn(async move {
                        tokio::time::sleep(DUPLICATE_RESIGN_DELAY).await;
                        let result = prompt::resign_prepared(event, &signer);
                        let _ = ops
                            .send(Op::Prepared {
                                session,
                                generation,
                                result,
                                awaiting,
                            })
                            .await;
                    });
                    if let Some(pending) = state.pending.as_mut() {
                        pending.prepare = Some(PrepareTask(task.abort_handle()));
                    }
                    return Ok(());
                }
                let event_id = event.id.to_hex();
                state.own_events.insert(event.id);
                let is_root = state.root.is_none();
                if is_root {
                    state.root = Some(event_id.clone());
                }
                let root = is_root.then(|| event_id.clone());
                // The thread the relay will check this event against: a reply
                // is refused unless its root tag matches an existing thread.
                let thread = if is_root {
                    Some(event_id.clone())
                } else {
                    buzz_core::nip10::parse_thread_markers(&event.tags)
                        .resolve()
                        .map(|(thread, _)| thread)
                };
                // In a healthy thread, /fresh is literal reply text. Give
                // Paseo the signed route while that reply is still running.
                // A recovery that creates a root still needs confirmation.
                let literal_fresh = !is_root
                    && state.pending.as_ref().is_some_and(|pending| {
                        pending.replay.as_ref().is_some_and(|input| {
                            matches!(parse_recovery(&input.text), Some((Recovery::NewThread, _)))
                        })
                    });
                if literal_fresh {
                    // The previous link can be outside Paseo's history window.
                    // Re-emit it once on relay confirmation during this turn,
                    // without treating the signature itself as confirmation.
                    state.linked_root = None;
                }
                let mut job_bind_nonce = None;
                if let Some(pending) = state.pending.as_mut() {
                    if let Some(mut replay) = pending.replay.take() {
                        replay.media = prepared.media;
                        if !replay.context.is_empty() {
                            replay.context_channel = state.channel;
                        }
                        state.recovery.track(generation, event.id, replay);
                    }
                    pending.event_id = Some(event_id.clone());
                    pending.created_at = Some(event.created_at);
                    pending.is_root = is_root;
                    pending.unaddressed = followup::unaddressed(&event);
                    pending.phase = Phase::Submitting;
                    pending.awaiting = awaiting.into_iter().map(|agent| (agent, false)).collect();
                    job_bind_nonce = pending.job_bind_nonce.take();
                }
                // Record the signed identity before submission. A restart may lose both
                // the acknowledgement and the final link. Signing proves no delivery,
                // so this reserved marker must not look like a confirmed thread link.
                let channel = state.channel;
                if let (true, Some(channel), Some(root)) = (
                    self.scope.agent.is_some() || literal_fresh,
                    channel,
                    thread.as_deref(),
                ) {
                    let marker = json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("{}signed:{channel}:{root}:{event_id}", frames::THREAD_CALL_PREFIX),
                        "title": "Buzz prompt signed",
                        "kind": "other",
                        "status": "completed",
                    });
                    self.send(wire::session_update(&session, marker)).await?;
                }
                let relay = Arc::clone(&self.relay);
                let ops = self.ops.clone();
                tokio::spawn(async move {
                    let result = if let Some(nonce) = job_bind_nonce {
                        match (channel, thread.as_deref()) {
                            (Some(ch), Some(root_hex)) => {
                                match relay.bind_job_thread(ch, root_hex, &nonce).await {
                                    Ok(()) => relay.submit(event).await,
                                    Err(err) => Err(err),
                                }
                            }
                            _ => Err(CliError::Other(
                                "Order Up job-bind requires a resolved channel and thread root"
                                    .into(),
                            )),
                        }
                    } else {
                        relay.submit(event).await
                    };
                    let _ = ops
                        .send(Op::Submitted {
                            session,
                            generation,
                            root,
                            thread,
                            result,
                        })
                        .await;
                });
                Ok(())
            }
            Op::Submitted {
                session,
                generation,
                root,
                thread,
                result,
            } => {
                if let Some(state) = self.sessions.get_mut(&session) {
                    match &result {
                        Ok(()) => state
                            .recovery
                            .confirm(|candidate, _| candidate == generation),
                        Err(CliError::DeliveryUnknown(_)) => {}
                        Err(_) => state.recovery.reject(generation),
                    }
                }
                // Reconcile the root even when the prompt is already gone, for
                // example failed by an unreachable relay while submitting. A
                // definite refusal means the relay never stored it, so the next
                // prompt starts a new thread. An unknown delivery may have
                // stored it, so later prompts keep replying to it.
                if let (Err(error), Some(root)) = (&result, &root) {
                    if !matches!(error, CliError::DeliveryUnknown(_)) {
                        if let Some(state) = self.sessions.get_mut(&session) {
                            if state.root.as_deref() == Some(root.as_str()) {
                                state.root = None;
                            }
                        }
                    }
                }
                // The relay accepted the event, so it holds the thread. This
                // holds even when the prompt is already gone (cancelled, or
                // outrun by its turn's end).
                if let (Ok(()), Some(thread)) = (&result, &thread) {
                    self.confirm_thread(&session, thread).await?;
                }
                let threads = self.scope.agent.is_none();
                let mention_wait = self.timing.mention_wait;
                let startup_wait = self.timing.startup_wait;
                let Some(state) = self.current(&session, generation) else {
                    return Ok(());
                };
                match result {
                    Ok(()) => {
                        let mut done = false;
                        if let Some(pending) = state.pending.as_mut() {
                            pending.phase = Phase::Posted;
                            if threads && pending.awaiting.is_empty() {
                                // No agent was mentioned: the message is
                                // posted, and nothing is owed an answer.
                                done = true;
                            } else if pending.turn_id.is_none()
                                && pending.fallback_deadline.is_none()
                            {
                                let wait = if threads { mention_wait } else { startup_wait };
                                pending.wait_deadline = Some(Instant::now() + wait);
                            }
                        }
                        if done {
                            if state.pending.as_ref().is_some_and(|p| p.unaddressed) {
                                let note = "Posted to the thread. To request an agent reply, @mention the agent.";
                                self.send(wire::session_update(
                                    &session,
                                    wire::agent_text_chunk(note),
                                ))
                                .await?;
                            }
                            return self.finish(&session, "end_turn").await;
                        }
                        Ok(())
                    }
                    Err(e) => {
                        self.fail(&session, &format!("could not post to Buzz: {e}"))
                            .await
                    }
                }
            }
            Op::CancelPublished {
                session,
                generation,
                result,
            } => {
                if self.current(&session, generation).is_none() {
                    return Ok(());
                }
                match result {
                    Ok(()) => Ok(()),
                    Err(e) => self.fail(&session, &cancel_failed(&e)).await,
                }
            }
        }
    }

    // ---- relay events --------------------------------------------------

    async fn on_relay_event(&mut self, event: Event) -> Result<(), CliError> {
        let kind = u32::from(event.kind.as_u16());
        if kind == buzz_core::kind::KIND_TYPING_INDICATOR {
            // Ephemeral and frequent: never stored in the replay window.
            self.on_typing(&event);
            return Ok(());
        }
        // An invalid refusal must not consume the replay slot for the
        // genuine notice with this ID.
        if event.content.starts_with(SESSION_ENDED_NOTICE) && event.verify().is_err() {
            return Ok(());
        }
        if !self.seen.insert(event.id) {
            return Ok(());
        }
        if kind == buzz_core::kind::KIND_AGENT_OBSERVER_FRAME && self.scope.agent.is_none() {
            return self.on_own_agent_frame(&event).await;
        }
        if kind == buzz_core::kind::KIND_AGENT_OBSERVER_FRAME {
            match frames::decode_telemetry(&self.scope, &event) {
                Ok(events) => {
                    for observer_event in events {
                        if self.accepts_telemetry(&observer_event) {
                            if let Some(channel) = observer_event
                                .channel_id
                                .as_deref()
                                .and_then(|channel| channel.parse().ok())
                            {
                                self.on_signal(frames::signal_of(observer_event), channel)
                                    .await?;
                            }
                        }
                    }
                }
                // Control frames and other agents' telemetry are expected noise.
                Err(frames::FrameError::NotTelemetry | frames::FrameError::WrongAgent) => {}
                Err(e) => eprintln!("acp-bridge: rejected observer frame {}: {e:?}", event.id),
            }
            return Ok(());
        }
        if kind == buzz_core::kind::KIND_STREAM_MESSAGE
            || kind == buzz_core::kind::KIND_STREAM_MESSAGE_V2
        {
            if self.loading.values().any(|load| !load.overflowed) {
                let bytes = self.history_live_bytes.saturating_add(
                    serde_json::to_vec(&event)
                        .map_err(|error| CliError::Other(error.to_string()))?
                        .len(),
                );
                if self.history_live.len() >= 1024 || bytes > HISTORY_LIVE_BYTES {
                    // Only snapshots overlapping this gap are invalid. Keep the
                    // bridge and its existing prompt/cancellation paths alive.
                    for load in self.loading.values_mut() {
                        load.overflowed = true;
                    }
                    self.history_live.clear();
                    self.history_live_bytes = 0;
                } else {
                    self.history_live_bytes = bytes;
                    self.history_live.push(event.clone());
                }
            }
            return self.on_thread_message(&event).await;
        }
        Ok(())
    }

    fn accepts_telemetry(&self, event: &frames::ObserverEvent) -> bool {
        let signal = frames::signal_of(event.clone());
        self.sessions.values().any(|session| {
            let Some(pending) = session.pending.as_ref() else {
                return false;
            };
            let owns = match &signal {
                Signal::Liveness { turn_id, .. } if pending.turn_id.is_some() => {
                    pending.turn_id.as_ref() == Some(turn_id)
                }
                Signal::TurnStarted { triggering, .. } | Signal::Liveness { triggering, .. } => {
                    pending
                        .event_id
                        .as_ref()
                        .is_some_and(|id| triggering.contains(id))
                }
                Signal::CancelResult { request_id, .. } => pending
                    .cancel
                    .as_ref()
                    .is_some_and(|cancel| &cancel.request_id == request_id),
                _ => event
                    .turn_id
                    .as_deref()
                    .is_some_and(|turn| pending.turn_id.as_deref() == Some(turn)),
            };
            owns && event
                .channel_id
                .as_deref()
                .and_then(|channel| channel.parse().ok())
                == session.channel
        })
    }
    /// Find the session whose current prompt is running `turn_id`.
    fn session_for_turn(&self, turn_id: &str, channel: uuid::Uuid) -> Option<String> {
        self.sessions
            .values()
            .find(|s| {
                s.channel == Some(channel)
                    && s.pending
                        .as_ref()
                        .and_then(|p| p.turn_id.as_deref())
                        .is_some_and(|t| t == turn_id)
            })
            .map(|s| s.id.clone())
    }

    async fn on_signal(&mut self, signal: Signal, channel: uuid::Uuid) -> Result<(), CliError> {
        let liveness = matches!(signal, Signal::Liveness { .. });
        match signal {
            Signal::TurnStarted {
                turn_id,
                triggering,
            }
            | Signal::Liveness {
                turn_id,
                triggering,
            } => {
                // Bind the turn to the prompt it answers. Turns for other
                // prompts or threads stay unbound and their frames are dropped.
                let mut pickups = Vec::new();
                for session in self
                    .sessions
                    .values_mut()
                    .filter(|s| s.channel == Some(channel))
                {
                    if let Some(pending) = session.pending.as_mut() {
                        let Some(prompt) = &pending.event_id else {
                            continue;
                        };
                        if triggering.contains(prompt) && pending.turn_id.is_none() {
                            pending.turn_id = Some(turn_id.clone());
                            pending.fallback_deadline = None;
                            pending.wait_deadline = None;
                            pickups.push(worker_marker(
                                &session.id,
                                prompt,
                                "started",
                                "Worker picked up prompt",
                            ));
                        }
                    }
                }
                if liveness {
                    self.touch_turn(&turn_id, channel, true);
                }
                for update in pickups {
                    self.send(update).await?;
                }
                Ok(())
            }
            Signal::CancelResult { request_id, status } => {
                let target = self.sessions.values().find_map(|s| {
                    let cancel = s.pending.as_ref()?.cancel.as_ref()?;
                    (s.channel == Some(channel) && cancel.request_id == request_id)
                        .then(|| s.id.clone())
                });
                let Some(session_id) = target else {
                    return Ok(());
                };
                if status == "sent" {
                    // The harness signalled the turn; wait for turn_completed.
                    return Ok(());
                }
                eprintln!("acp-bridge: agent answered cancel_turn with {status}");
                self.finish(&session_id, "cancelled").await
            }
            Signal::TurnFailed { turn_id, message } => {
                let Some(id) = self.session_for_turn(&turn_id, channel) else {
                    return Ok(());
                };
                if self
                    .sessions
                    .get(&id)
                    .and_then(|s| s.pending.as_ref())
                    .is_some_and(|p| p.cancel.is_some())
                {
                    return self.finish(&id, "cancelled").await;
                }
                self.fail(&id, &message).await
            }
            Signal::TurnCompleted {
                turn_id,
                legacy,
                cancelled,
            } => {
                let Some(id) = self.session_for_turn(&turn_id, channel) else {
                    return Ok(());
                };
                let Some(p) = self.sessions.get_mut(&id).and_then(|s| s.pending.as_mut()) else {
                    return Ok(());
                };
                if cancelled || p.cancel.is_some() {
                    return self.finish(&id, "cancelled").await;
                }
                // Older harnesses raced the task guard against turn_error.
                if legacy {
                    p.legacy_completion
                        .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                    p.silence_deadline = None;
                    return Ok(());
                }
                // The harness also reports "ok" for a refusal or token limit.
                // The response fallback cannot attest to successful completion.
                let reason = p.stop_reason.clone();
                if let (Some("end_turn"), Some(prompt)) = (reason.as_deref(), &p.event_id) {
                    let update = worker_marker(&id, prompt, "completed", "Worker turn completed");
                    self.send(update).await?;
                }
                self.finish(&id, reason.as_deref().unwrap_or("end_turn"))
                    .await
            }
            Signal::StopReason {
                turn_id,
                reason,
                usage,
            } => {
                if let Some(pending) = self.touch_turn(&turn_id, channel, false) {
                    pending.stop_reason = Some(reason);
                    pending.usage = usage;
                }
                Ok(())
            }
            Signal::Update { turn_id, update } => {
                let Some(session_id) = self.session_for_turn(&turn_id, channel) else {
                    return Ok(());
                };
                self.touch_turn(&turn_id, channel, false);
                if update.get("sessionUpdate").and_then(Value::as_str)
                    == Some("agent_message_chunk")
                {
                    let text = update
                        .get("content")
                        .and_then(|content| content.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(session) = self.sessions.get_mut(&session_id) {
                        if session.streamed.len() + text.len() <= STREAMED_TEXT_CAP {
                            session.streamed.push_str(text);
                        }
                    }
                }
                self.send(wire::session_update(&session_id, update)).await
            }
            Signal::Ignored => Ok(()),
        }
    }

    /// Record activity on `turn_id`. Liveness frames arm the silence timeout;
    /// any later frame of the turn extends it.
    fn touch_turn(
        &mut self,
        turn_id: &str,
        channel: uuid::Uuid,
        liveness: bool,
    ) -> Option<&mut PendingPrompt> {
        let silence = self.timing.turn_silence;
        let pending = self
            .sessions
            .values_mut()
            .filter(|s| s.channel == Some(channel))
            .filter_map(|s| s.pending.as_mut())
            .find(|p| p.turn_id.as_deref() == Some(turn_id))?;
        if liveness || pending.silence_deadline.is_some() {
            pending.silence_deadline = Some(Instant::now() + silence);
        }
        Some(pending)
    }

    async fn on_thread_message(&mut self, event: &Event) -> Result<(), CliError> {
        // The relay echoes this bridge's own root or reply once it holds it,
        // which confirms a thread whose acknowledgement was late or lost.
        let id = event.id.to_hex();
        let markers = buzz_core::nip10::parse_thread_markers(&event.tags).resolve();
        let root = markers.as_ref().map(|(root, _)| root.as_str());
        let thread = root.unwrap_or(&id);
        let Some(session) = self.sessions.values().find(|s| {
            s.root.as_deref() == Some(thread) && history::event_channel(event) == s.channel
        }) else {
            return Ok(());
        };
        if self.scope.agent.is_none() {
            // Every event of a session's thread, the bridge's own prompts
            // included: an own agent's turn names the one it answers.
            if let Some(channel) = session.channel {
                let route = thread_items::ThreadRoute {
                    channel,
                    root: thread.to_ascii_lowercase(),
                };
                self.note_thread_event(event, &route);
            }
        }
        let Some(session) = self.sessions.values().find(|s| {
            s.root.as_deref() == Some(thread) && history::event_channel(event) == s.channel
        }) else {
            return Ok(());
        };
        if session.own_events.contains(&event.id) {
            let (session_id, thread) = (session.id.clone(), thread.to_owned());
            if let Some(state) = self.sessions.get_mut(&session_id) {
                state.recovery.confirm(|_, candidate| candidate == event.id);
            }
            return self.confirm_thread(&session_id, &thread).await;
        }
        if root.is_none() {
            return Ok(());
        }
        let expected = self.scope.agent.map_or_else(
            || {
                session
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.awaiting.iter().any(|(author, _)| *author == event.pubkey))
            },
            |agent| agent == event.pubkey,
        );
        // The existing worker can still answer after a launch refusal.
        // A peer quoting the same sentence is still ordinary conversation.
        if expected && event.content == SETTINGS_ADVISORY {
            return Ok(());
        }
        // A delayed launch receipt belongs to its exact prompt, even when
        // its timestamp is newer than the next turn in this thread.
        if event.tags.iter().any(|tag| {
            tag.as_slice()
                .first()
                .is_some_and(|name| name == "buzz-bind-abandoned")
        }) {
            let Some(pending) = session.pending.as_ref() else {
                return Ok(());
            };
            let target = markers.as_ref().map(|(_, parent)| parent);
            if !expected || target.is_none() || pending.event_id.as_ref() != target {
                return Ok(());
            }
        }
        let session_id = session.id.clone();
        if self.scope.agent.is_none() {
            // A progress summary or a control shows the agent is alive; it
            // is not the reply the prompt waits for.
            let replied = (!thread_items::is_tagged(event)).then_some(event.created_at);
            self.note_awaited(&session_id, event.pubkey, replied);
            return self.queue_peer_message(&session_id, event).await;
        }
        if Some(event.pubkey) != self.scope.agent {
            let who = if event.pubkey == self.scope.signer.public_key()
                || event.pubkey == self.scope.owner
            {
                "you, from another client".to_owned()
            } else {
                let cached = self.names.cached(event.pubkey);
                if cached.is_none() && self.peer_names < 16 {
                    self.peer_names += 1;
                    let (relay, names, ops, author) = (
                        Arc::clone(&self.relay),
                        Arc::clone(&self.names),
                        self.ops.clone(),
                        event.pubkey,
                    );
                    tokio::spawn(async move {
                        names.resolve(relay.as_ref(), [author]).await;
                        // Warming is presentation-only: a late completion must
                        // never deliver text into this or a reloaded session.
                        let _ = ops.send(Op::PeerNameWarmed).await;
                    });
                }
                cached.unwrap_or_else(|| names::fallback(event.pubkey))
            };
            let text = format!("\n\n[{who}] {}\n\n", event.content);
            self.send(wire::session_update(
                &session_id,
                wire::agent_text_chunk(&text),
            ))
            .await?;
            self.note_awaited(&session_id, event.pubkey, Some(event.created_at));
            return Ok(());
        }

        if event.content.starts_with(SESSION_ENDED_NOTICE) {
            return self.on_session_ended(&session_id, event).await;
        }

        let grace = self.timing.no_telemetry_grace;
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return Ok(());
        };
        if let Some(pending) = session.pending.as_mut() {
            let after_prompt = pending
                .created_at
                .is_some_and(|prompted| event.created_at >= prompted);
            if pending.turn_id.is_some() {
                // Telemetry is live for this turn and may still stream this
                // text; hold the reply briefly so trailing telemetry can
                // arrive, then show it without waiting for the turn to end.
                if streamed_contains(&session.streamed, &event.content) {
                    return Ok(());
                }
                if session.deferred.len() < DEFERRED_REPLY_CAP {
                    let show_at = Instant::now() + self.timing.live_reply_delay;
                    session.deferred.push((event.content.clone(), show_at));
                } else {
                    // Sending it now could duplicate text telemetry streams
                    // later, so count it and point to the thread at turn end.
                    session.deferred_dropped = session.deferred_dropped.saturating_add(1);
                    eprintln!(
                        "acp-bridge: more than {DEFERRED_REPLY_CAP} agent replies in one turn; the rest stay in the Buzz thread"
                    );
                }
                return Ok(());
            }
            // Without telemetry, an agent reply after this prompt ends it once
            // the grace period passes with no turn_started to bind the turn.
            if after_prompt && pending.cancel.is_none() && pending.fallback_deadline.is_none() {
                pending.fallback_deadline = Some(Instant::now() + grace);
                pending.wait_deadline = None;
            }
        }
        if streamed_contains(&session.streamed, &event.content) {
            // Telemetry already streamed this text.
            return Ok(());
        }
        self.send(wire::session_update(
            &session_id,
            wire::agent_text_chunk(&event.content),
        ))
        .await
    }

    /// Thread mode: a typing indicator in a session's thread. It shows that a
    /// mentioned agent is still answering, so the prompt keeps waiting.
    fn on_typing(&mut self, event: &Event) {
        if self.scope.agent.is_some() {
            return;
        }
        let Some((root, _)) = buzz_core::nip10::parse_thread_markers(&event.tags).resolve() else {
            return;
        };
        let channel = history::event_channel(event);
        let session = self
            .sessions
            .values()
            .find(|s| s.root.as_deref() == Some(root.as_str()) && channel == s.channel);
        if let Some(session_id) = session.map(|s| s.id.clone()) {
            self.note_awaited(&session_id, event.pubkey, None);
        }
    }

    /// Thread mode: record that `author` replied (`replied_at`) or is typing
    /// in the thread of `session_id`. Only an agent the running prompt
    /// mentioned counts. Once every mentioned agent has replied, the prompt
    /// ends after [`Timing::no_telemetry_grace`] without further activity;
    /// until then each sign of life restarts [`Timing::mention_wait`].
    fn note_awaited(
        &mut self,
        session_id: &str,
        author: nostr::PublicKey,
        replied_at: Option<nostr::Timestamp>,
    ) {
        let (grace, wait) = (self.timing.no_telemetry_grace, self.timing.mention_wait);
        let Some(pending) = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.pending.as_mut())
        else {
            return;
        };
        let Some(prompted) = pending.created_at else {
            return;
        };
        let Some(entry) = pending
            .awaiting
            .iter_mut()
            .find(|(agent, _)| *agent == author)
        else {
            return;
        };
        match replied_at {
            // A reply that predates the prompt answers something earlier.
            Some(at) if at < prompted => return,
            Some(_) => entry.1 = true,
            None => {}
        }
        let now = Instant::now();
        if pending.awaiting.iter().all(|(_, replied)| *replied) {
            pending.fallback_deadline = Some(now + grace);
            pending.wait_deadline = None;
        } else {
            pending.wait_deadline = Some(now + wait);
        }
    }

    /// The sandbox manager's reply that this thread's session ended. Acts
    /// only on the notice for the running prompt, or, with no prompt running,
    /// for someone else's mention; a late notice for an earlier prompt of
    /// this session is stale.
    async fn on_session_ended(&mut self, session_id: &str, event: &Event) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        let is_sandbox_failed = event.tags.iter().any(|tag| {
            tag.as_slice()
                .first()
                .is_some_and(|name| name == "buzz-sandbox-failed")
        });
        let trigger = buzz_core::nip10::parse_thread_markers(&event.tags)
            .resolve()
            .map(|(_, parent)| parent);
        let for_pending = session.pending.as_ref().is_some_and(|p| {
            (p.event_id.is_some() && p.event_id == trigger)
                || (is_sandbox_failed
                    && trigger.is_some()
                    && trigger == session.root
                    && p.created_at.is_none_or(|t| event.created_at >= t))
        });
        let stale = !is_sandbox_failed
            && trigger
                .as_deref()
                .and_then(|id| EventId::from_hex(id).ok())
                .is_some_and(|id| session.own_events.contains(&id));
        if !for_pending && (stale || session.pending.is_some()) {
            return Ok(());
        }
        if for_pending {
            if let Some(trigger) = trigger.as_deref().and_then(|id| EventId::from_hex(id).ok()) {
                session
                    .recovery
                    .confirm(|_, candidate| candidate == trigger);
            }
        }
        session.ended = Some(event.content.chars().take(ENDED_REASON_CHARS).collect());
        self.show_ended(session_id).await?;
        if for_pending {
            if is_sandbox_failed {
                return self.fail(session_id, &event.content).await;
            }
            return self.finish(session_id, "end_turn").await;
        }
        Ok(())
    }

    // ---- deadlines and completion ----------------------------------------

    fn next_deadline(&self) -> Option<Instant> {
        let replies = self
            .sessions
            .values()
            .flat_map(|s| s.deferred.iter().map(|(_, show_at)| *show_at));
        self.sessions
            .values()
            .filter_map(|s| s.pending.as_ref())
            .flat_map(|p| {
                [
                    p.fallback_deadline,
                    p.legacy_completion,
                    p.silence_deadline,
                    p.wait_deadline,
                    p.cancel.as_ref().map(|c| c.deadline),
                ]
            })
            .flatten()
            .chain(replies)
            .min()
    }

    /// Show held agent replies whose delay has passed, except those whose
    /// text telemetry streamed meanwhile.
    async fn release_replies(&mut self, now: Instant) -> Result<(), CliError> {
        let mut due = Vec::new();
        for session in self.sessions.values_mut() {
            let (ready, held): (Vec<_>, Vec<_>) = std::mem::take(&mut session.deferred)
                .into_iter()
                .partition(|(_, show_at)| *show_at <= now);
            session.deferred = held;
            for (text, _) in ready {
                if !streamed_contains(&session.streamed, &text) {
                    due.push((session.id.clone(), text));
                }
            }
        }
        for (session_id, text) in due {
            self.send(wire::session_update(
                &session_id,
                wire::agent_text_chunk(&format!("\n\n{text}\n\n")),
            ))
            .await?;
        }
        Ok(())
    }

    async fn on_deadlines(&mut self) -> Result<(), CliError> {
        let now = Instant::now();
        self.release_replies(now).await?;
        let mut expired = Vec::new();
        for session in self.sessions.values() {
            let Some(pending) = session.pending.as_ref() else {
                continue;
            };
            let due = |deadline: Option<Instant>| deadline.is_some_and(|d| d <= now);
            if due(pending.cancel.as_ref().map(|c| c.deadline)) {
                expired.push((session.id.clone(), Expiry::Cancel));
            } else if due(pending.legacy_completion) {
                expired.push((session.id.clone(), Expiry::Legacy));
            } else if due(pending.silence_deadline) {
                expired.push((session.id.clone(), Expiry::Silence));
            } else if due(pending.fallback_deadline) {
                expired.push((session.id.clone(), Expiry::NoTelemetry));
            } else if due(pending.wait_deadline) {
                expired.push((session.id.clone(), Expiry::MentionWait));
            }
        }
        for (session_id, expiry) in expired {
            match expiry {
                Expiry::Legacy => {
                    let Some(p) = self
                        .sessions
                        .get(&session_id)
                        .and_then(|s| s.pending.as_ref())
                    else {
                        continue;
                    };
                    if p.cancel.is_some() {
                        self.finish(&session_id, "cancelled").await?;
                    } else if let Some(reason) = p.stop_reason.clone() {
                        self.finish(&session_id, &reason).await?;
                    } else {
                        self.fail(&session_id,"Worker outcome unconfirmed. Retry status unknown. Check the thread before resending.").await?;
                    }
                }
                Expiry::Cancel => self.finish(&session_id, "cancelled").await?,
                Expiry::NoTelemetry => {
                    if self.scope.agent.is_some() {
                        eprintln!(
                            "acp-bridge: no telemetry for this turn; ending it after the agent's reply"
                        );
                    }
                    self.finish(&session_id, "end_turn").await?;
                }
                Expiry::MentionWait => {
                    if self.scope.agent.is_some() {
                        let message = format!(
                            "Worker pickup unconfirmed after {}s. The worker may still be running. Check the Buzz thread before retrying.",
                            self.timing.startup_wait.as_secs()
                        );
                        self.fail(&session_id, &message).await?;
                    } else {
                        let notice = self.unanswered_notice(&session_id);
                        self.send(wire::session_update(
                            &session_id,
                            wire::agent_text_chunk(&notice),
                        ))
                        .await?;
                        self.finish(&session_id, "end_turn").await?;
                    }
                }
                Expiry::Silence => {
                    let message = format!(
                        "lost contact with the agent's turn: no activity for {}s. It may still be running; check the thread in Buzz.",
                        self.timing.turn_silence.as_secs()
                    );
                    self.fail(&session_id, &message).await?;
                }
            }
        }
        Ok(())
    }

    /// Thread mode: what to tell the user when the mentioned agents stayed
    /// silent for [`Timing::mention_wait`]. The prompt ends, but the message
    /// stays posted and a later reply still arrives in the session.
    fn unanswered_notice(&self, session_id: &str) -> String {
        let silent: Vec<String> = self
            .sessions
            .get(session_id)
            .and_then(|session| session.pending.as_ref())
            .map(|pending| {
                pending
                    .awaiting
                    .iter()
                    .filter(|(_, replied)| !replied)
                    .map(|(agent, _)| {
                        self.names
                            .cached(*agent)
                            .unwrap_or_else(|| names::fallback(*agent))
                    })
                    .collect()
            })
            .unwrap_or_default();
        format!(
            "\n\n[No reply from {} in {}s. Your message is posted; a later reply will still appear here.]\n\n",
            silent.join(", "),
            self.timing.mention_wait.as_secs()
        )
    }

    /// Emit the agent replies held during the turn, except those whose text
    /// telemetry streamed.
    async fn flush_deferred(&mut self, session_id: &str) -> Result<(), CliError> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(());
        };
        let mut deferred: Vec<String> = std::mem::take(&mut session.deferred)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        deferred.retain(|text| !streamed_contains(&session.streamed, text));
        let dropped = std::mem::take(&mut session.deferred_dropped);
        if dropped > 0 {
            deferred.push(format!(
                "\n\n[{dropped} more agent replies from this turn are only in the Buzz thread]\n\n"
            ));
        }
        for text in deferred {
            self.send(wire::session_update(
                session_id,
                wire::agent_text_chunk(&text),
            ))
            .await?;
        }
        Ok(())
    }

    /// Answer the pending prompt with `stop_reason` and, when the remote turn
    /// reported one, its token `usage`.
    async fn finish(&mut self, session_id: &str, stop_reason: &str) -> Result<(), CliError> {
        self.stop_preparation(session_id);
        self.flush_deferred(session_id).await?;
        let Some(pending) = self.end_turn(session_id).await? else {
            return Ok(());
        };
        let mut result = json!({ "stopReason": stop_reason });
        if let Some(usage) = pending.usage {
            result["usage"] = usage;
        }
        self.send(wire::ok(pending.request_id, result)).await
    }

    /// Stop the pending prompt's preparation before any output is awaited: a
    /// slot freed while the answer waits for stdout must not let it start.
    fn stop_preparation(&mut self, session_id: &str) {
        if let Some(pending) = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.pending.as_mut())
        {
            pending.prepare = None;
        }
    }

    /// Take the pending prompt and end its turn with the thread's link, so
    /// the newest link stays in the tail of the client's timeline however
    /// long the turn ran. Only a turn whose prompt was signed, in a confirmed
    /// thread, reports one.
    async fn end_turn(&mut self, session_id: &str) -> Result<Option<PendingPrompt>, CliError> {
        self.flush_peer_messages(session_id, true).await?;
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Ok(None);
        };
        let Some(pending) = session.pending.take() else {
            return Ok(None);
        };
        let link = match (session.channel, session.root.as_deref(), &pending.event_id) {
            (Some(channel), Some(root), Some(prompt))
                if session.confirmed_root.as_deref() == Some(root) =>
            {
                Some(thread_link_update(channel, root, Some(prompt)))
            }
            _ => None,
        };
        if let Some(link) = link {
            self.send(wire::session_update(session_id, link)).await?;
        }
        Ok(Some(pending))
    }

    /// Answer the pending prompt with an error.
    async fn fail(&mut self, session_id: &str, message: &str) -> Result<(), CliError> {
        self.stop_preparation(session_id);
        self.flush_deferred(session_id).await?;
        let Some(pending) = self.end_turn(session_id).await? else {
            return Ok(());
        };
        // Correlate post-submission failures, including a silence timeout.
        let message = pending.event_id.map_or_else(
            || message.to_owned(),
            |id| format!("{message} Buzz prompt {id}"),
        );
        self.respond_error(pending.request_id, wire::INTERNAL_ERROR, &message)
            .await
    }

    async fn fail_all_prompts(&mut self, message: &str) -> Result<(), CliError> {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for session_id in ids {
            self.fail(&session_id, message).await?;
        }
        Ok(())
    }
}

enum Expiry {
    Legacy,
    Cancel,
    Silence,
    NoTelemetry,
    MentionWait,
}

/// The keys a signed message mentions, other than the owner and the signer.
fn mentioned(scope: &Scope, event: &Event) -> Vec<nostr::PublicKey> {
    event
        .tags
        .iter()
        .filter_map(|tag| match tag.as_slice() {
            [name, value, ..] if name == "p" => nostr::PublicKey::from_hex(value).ok(),
            _ => None,
        })
        .filter(|key| *key != scope.owner && *key != scope.signer.public_key())
        .collect()
}

/// Whether `reply` repeats text already in `streamed`, ignoring whitespace
/// differences such as a heredoc's trailing newline.
fn streamed_contains(streamed: &str, reply: &str) -> bool {
    let squash = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let reply = squash(reply);
    !reply.is_empty() && squash(streamed).contains(&reply)
}

/// A `buzz://` deep link to a message in `channel`.
pub(crate) fn message_link(channel: uuid::Uuid, event_id: &str) -> String {
    format!("buzz://message?channel={channel}&id={event_id}")
}

/// Reserved like the thread link. Client activity and relay acknowledgements
/// cannot create these markers for a worker turn.
fn worker_marker(session: &str, prompt: &str, phase: &str, title: &str) -> Value {
    wire::session_update(
        session,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": format!("{}{phase}:{prompt}", frames::THREAD_CALL_PREFIX),
            "title": title, "kind": "other", "status": "completed",
        }),
    )
}

/// The bridge's report of a confirmed thread: a completed tool call whose id
/// starts with [`frames::THREAD_CALL_PREFIX`], which the bridge never forwards
/// from the driven agent. Paseo merges tool calls that share an id within a
/// turn, so the link that ends a turn adds the id of the turn's `prompt`.
fn thread_link_update(channel: uuid::Uuid, root: &str, prompt: Option<&str>) -> Value {
    let prefix = frames::THREAD_CALL_PREFIX;
    let id = match prompt {
        Some(prompt) => format!("{prefix}{root}:{prompt}"),
        None => format!("{prefix}{root}"),
    };
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": "Buzz thread",
        "kind": "other",
        "status": "completed",
        "rawOutput": { "url": message_link(channel, root) },
    })
}

fn no_checkpoint(reason: &str) -> bool {
    reason.starts_with("This thread's agent session ended without a saved checkpoint")
}

/// Whether the sandbox manager's ended notice (`reason`) leaves a mention in
/// this thread as a way to restore the session: it invites a mention here
/// and does not say the checkpoint cannot be restored. A notice that only
/// points to a new thread (no saved checkpoint, or a manager that cannot
/// restore on a mention) gives `false`.
pub(crate) fn mention_may_restore(reason: &str) -> bool {
    if no_checkpoint(reason) {
        return false;
    }
    let reason = reason.to_ascii_lowercase();
    reason.contains("me here") && !reason.contains("cannot be restored")
}

/// The commands offered after the thread's session ended, for the
/// manager's `reason`.
fn ended_commands(reason: &str) -> Vec<(&'static str, &'static str)> {
    let fresh = (
        FRESH_COMMAND.trim_start_matches('/'),
        "Resend your message as a new thread, in a new session with an empty workspace",
    );
    if !mention_may_restore(reason) {
        return vec![fresh];
    }
    vec![
        (
            RECOVER_COMMAND.trim_start_matches('/'),
            "Resend your message in this thread; the new mention lets the agent's manager try to restore the session",
        ),
        fresh,
    ]
}

/// What the user can do after the thread's session ended. The bridge signs
/// with the owner's (or a delegated gateway) key. `/recover` resends the
/// message with a new mention of the agent in this thread, so the sandbox
/// manager can try to restore the session; it is offered only when the
/// manager's `reason` invites that (see [`mention_may_restore`]).
fn ended_notice(reason: &str, thread_link: &str) -> String {
    let fresh = format!(
        "- Reply `{FRESH_COMMAND}` to resend it as a new thread. The agent starts a new session with an empty workspace."
    );
    let choices = if mention_may_restore(reason) {
        format!(
            "- Reply `{RECOVER_COMMAND}` to resend it in this thread ({thread_link}). \
             That mentions the agent here again, so its manager can try to restore the session.\n\
             {fresh}\n\n\
             Add text after either command to send that text instead."
        )
    } else {
        format!("{fresh}\n\nAdd text after the command to send that text instead.")
    };
    format!(
        "This thread's agent session has ended, so the agent did not get your message.\n\n\
         > {reason}\n\n\
         {choices}"
    )
}

fn cancel_failed(error: &CliError) -> String {
    format!(
        "could not deliver the cancel request to the agent ({error}); the turn may still be running in Buzz"
    )
}
