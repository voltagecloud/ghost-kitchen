//! Durable ACP session discovery and replay across readable channels.
//! Per-session live subscriptions replay an overlap; event ids suppress duplicates.

use super::*;
use nostr::PublicKey;

#[path = "memberships.rs"]
mod memberships;
pub(super) use memberships::Memberships;

#[path = "discovery.rs"]
mod discovery;
use discovery::{history_list, listed_channels};

#[path = "replay.rs"]
mod replay;
#[path = "trace_turns.rs"]
mod trace_turns;
#[path = "transcripts.rs"]
mod transcripts;

pub(super) enum Read {
    List(Value),
    Trace(Value),
}

pub(super) struct Replay {
    pub events: Vec<Event>,
    /// Structured loads: the facts of each other participant's event.
    pub facts: HashMap<EventId, thread_items::Facts>,
    pub labels: HashMap<PublicKey, String>,
    pub turns: Vec<transcripts::ReplayTurn>,
}

const LIST_PAGE: usize = 20;
const QUERY_PAGE: usize = 100;
const MAX_SCAN: usize = 1000;
const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
const MAX_HISTORY_OPS: usize = 4;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);
/// Most authors a structured replay looks up facts for; later authors show
/// with the closed defaults.
const MAX_FACT_AUTHORS: usize = 64;

fn problem(message: &str) -> CliError {
    CliError::Other(message.to_owned())
}

fn cursor(event: &Event) -> String {
    format!("{}:{}", event.created_at.as_secs(), event.id.to_hex())
}

fn parse_cursor(raw: &str) -> Result<(u64, EventId), CliError> {
    let (time, id) = raw
        .split_once(':')
        .ok_or_else(|| problem("invalid session cursor"))?;
    let time: u64 = time
        .parse()
        .map_err(|_| problem("invalid session cursor"))?;
    let id = EventId::from_hex(id).map_err(|_| problem("invalid session cursor"))?;
    Ok((time, id))
}

fn apply_cursor(filter: &mut Value, raw: &str) -> Result<(), CliError> {
    let (time, id) = parse_cursor(raw)?;
    filter["until"] = json!(time);
    filter["before_id"] = json!(id.to_hex());
    Ok(())
}

fn has_tag(event: &Event, name: &str, value: &str) -> bool {
    event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().map(String::as_str) == Some(name)
            && parts.get(1).map(String::as_str) == Some(value)
    })
}

pub(super) fn event_channel(event: &Event) -> Option<uuid::Uuid> {
    let mut tags = event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some("h"));
    let tag = tags.next()?;
    if tags.next().is_some() || tag.len() != 2 {
        return None;
    }
    tag[1].parse().ok()
}

const STREAM_KINDS: [u32; 2] = [
    buzz_core::kind::KIND_STREAM_MESSAGE,
    buzz_core::kind::KIND_STREAM_MESSAGE_V2,
];

fn scoped(_scope: &Scope, event: &Event) -> bool {
    STREAM_KINDS.contains(&u32::from(event.kind.as_u16()))
        && event.verify().is_ok()
        && event_channel(event).is_some()
}

fn root_for(scope: &Scope, event: &Event) -> bool {
    scoped(scope, event)
        && buzz_core::nip10::parse_thread_markers(&event.tags)
            .resolve()
            .is_none()
}

/// Whether `event` is by or mentions the driven agent. Thread mode has no
/// driven agent and joins every thread of a readable channel.
fn involves(scope: &Scope, event: &Event) -> bool {
    scope
        .agent
        .is_none_or(|agent| event.pubkey == agent || has_tag(event, "p", &agent.to_hex()))
}

fn authors(scope: &Scope) -> Vec<PublicKey> {
    let mut authors = vec![scope.owner];
    if scope.owner != scope.signer.public_key() {
        authors.push(scope.signer.public_key());
    }
    authors
}

fn mention_filter(agent: &PublicKey) -> Value {
    json!({"kinds": [9], "#p": [agent.to_hex()], "limit": QUERY_PAGE, "consistency":"strong"})
}

/// The owner's and the signer's messages that can carry a session alias: in
/// agent mode, those mentioning the agent; in thread mode, those in
/// `channels`, which keeps the gateway's other posts (such as recorded
/// transcripts) out of the bounded scan.
fn alias_filter(scope: &Scope, channels: &[uuid::Uuid]) -> Value {
    let mut filter = match &scope.agent {
        Some(agent) => mention_filter(agent),
        None => json!({
            "kinds": [9],
            "#h": channels.iter().map(uuid::Uuid::to_string).collect::<Vec<_>>(),
            "limit": QUERY_PAGE,
            "consistency": "strong",
        }),
    };
    filter["authors"] = json!(authors(scope)
        .iter()
        .map(PublicKey::to_hex)
        .collect::<Vec<_>>());
    filter
}

fn newest_first(events: &mut [Event]) {
    events.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
}

impl<R: BridgeRelay> Bridge<R> {
    pub(super) async fn on_history_read(&mut self, id: Value, read: Read) -> Result<(), CliError> {
        if self.history_ops >= MAX_HISTORY_OPS {
            return self
                .respond_error(id, wire::INTERNAL_ERROR, "history is busy; retry")
                .await;
        }
        self.history_ops += 1;
        let memberships = Arc::clone(&self.memberships);
        let (relay, scope, workspaces, ops) = (
            Arc::clone(&self.relay),
            self.scope.clone(),
            Arc::clone(&self.workspaces),
            self.ops.clone(),
        );
        tokio::spawn(async move {
            let result = tokio::time::timeout(HISTORY_TIMEOUT, async {
                match read {
                    Read::List(params) => {
                        history_list(relay.as_ref(), &scope, &workspaces, &params, &memberships)
                            .await
                    }
                    Read::Trace(params) => {
                        trace_turns::lookup(relay.as_ref(), &scope, &workspaces, params)
                            .await
                            .map_err(|_| problem("trace unavailable"))
                    }
                }
            })
            .await
            .unwrap_or_else(|_| Err(problem("history read timed out; retry")));
            let _ = ops.send(Op::HistoryListed { id, result }).await;
        });
        Ok(())
    }

    pub(super) async fn finish_history_list(
        &self,
        id: Value,
        result: Result<Value, CliError>,
    ) -> Result<(), CliError> {
        match result {
            Ok(page) => self.send(wire::ok(id, page)).await,
            Err(error) => {
                self.respond_error(id, wire::INTERNAL_ERROR, &error.to_string())
                    .await
            }
        }
    }

    pub(super) async fn on_history_load(
        &mut self,
        id: Value,
        params: &Value,
    ) -> Result<(), CliError> {
        let Some(raw) = params.get("sessionId").and_then(Value::as_str) else {
            return self
                .respond_error(id, wire::INVALID_PARAMS, "sessionId is required")
                .await;
        };
        if EventId::from_hex(raw).is_err() && uuid::Uuid::parse_str(raw).is_err() {
            return self
                .respond_error(
                    id,
                    wire::INVALID_PARAMS,
                    "sessionId must be a thread event id or persisted ACP session id",
                )
                .await;
        }
        if self.sessions.get(raw).is_some_and(|s| s.pending.is_some()) {
            return self
                .respond_error(
                    id,
                    wire::INVALID_REQUEST,
                    "a prompt is running in this session",
                )
                .await;
        }
        if self.history_ops >= MAX_HISTORY_OPS {
            return self
                .respond_error(id, wire::INTERNAL_ERROR, "history is busy; retry")
                .await;
        }
        let raw = raw.to_owned();
        let token = self.next_tick();
        let prior = self
            .sessions
            .get(&raw)
            .map(|session| (session.generation, session.last_used));
        self.loading.insert(
            raw.clone(),
            HistoryLoad {
                token,
                items: self.scope.agent.is_none() && thread_items::wants_items(params),
                overflowed: false,
                project: params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .and_then(|cwd| projects::project_of_cwd(&self.scope.home, cwd)),
                cwd: params.get("cwd").and_then(Value::as_str).map(str::to_owned),
            },
        );
        self.history_ops += 1;
        let items = self.loading.get(&raw).is_some_and(|load| load.items);
        let (relay, scope, ops, names, workspaces, speakers) = (
            Arc::clone(&self.relay),
            self.scope.clone(),
            self.ops.clone(),
            Arc::clone(&self.names),
            Arc::clone(&self.workspaces),
            Arc::clone(&self.view.speakers),
        );
        tokio::spawn(async move {
            let replay = async {
                let (events, channel) =
                    load_events(relay.as_ref(), &scope, &workspaces, &raw).await?;
                let labels = names
                    .resolve(
                        relay.as_ref(),
                        events
                            .iter()
                            .filter(|event| {
                                Some(event.pubkey) != scope.agent
                                    && event.pubkey != scope.owner
                                    && event.pubkey != scope.signer.public_key()
                            })
                            .map(|event| event.pubkey),
                    )
                    .await;
                let mut facts = HashMap::new();
                if items {
                    let mut authors = HashSet::new();
                    for event in &events {
                        let Some(channel) = event_channel(event) else {
                            continue;
                        };
                        if !authors.contains(&event.pubkey) && authors.len() >= MAX_FACT_AUTHORS {
                            continue;
                        }
                        authors.insert(event.pubkey);
                        let found = speakers
                            .resolve(relay.as_ref(), names.as_ref(), &scope, event, channel)
                            .await;
                        facts.insert(event.id, found);
                    }
                }
                let turns = match events.iter().find(|event| root_for(&scope, event)) {
                    Some(root) => {
                        transcripts::load_turns(relay.as_ref(), &scope, channel, root.id).await
                    }
                    None => Vec::new(),
                };
                Ok(Replay {
                    events,
                    facts,
                    labels,
                    turns,
                })
            };
            let result = tokio::time::timeout(HISTORY_TIMEOUT, replay)
                .await
                .unwrap_or_else(|_| Err(problem("session replay timed out; retry")));
            let _ = ops
                .send(Op::HistoryLoaded {
                    id,
                    session: raw,
                    token,
                    prior,
                    result,
                })
                .await;
        });
        Ok(())
    }

    pub(super) async fn finish_history_load(
        &mut self,
        id: Value,
        raw: String,
        token: u64,
        prior: Option<(u64, u64)>,
        result: Result<Replay, CliError>,
    ) -> Result<(), CliError> {
        if self.loading.get(&raw).map(|load| load.token) != Some(token) {
            return self
                .respond_error(id, wire::INVALID_REQUEST, "session load superseded; retry")
                .await;
        }
        let cwd_project = self.loading.get(&raw).and_then(|load| load.project.clone());
        let cwd = self.loading.get(&raw).and_then(|load| load.cwd.clone());
        let items = self.loading.get(&raw).is_some_and(|load| load.items);
        if self
            .loading
            .remove(&raw)
            .is_some_and(|load| load.overflowed)
        {
            return self
                .respond_error(
                    id,
                    wire::INTERNAL_ERROR,
                    "live history overlap exceeded its bound; retry this load",
                )
                .await;
        }
        if self
            .sessions
            .get(&raw)
            .map(|session| (session.generation, session.last_used))
            != prior
            || self
                .sessions
                .get(&raw)
                .is_some_and(|session| session.pending.is_some())
        {
            return self
                .respond_error(
                    id,
                    wire::INVALID_REQUEST,
                    "session changed while loading; retry",
                )
                .await;
        }
        let raw = raw.as_str();
        let Replay {
            events,
            facts,
            labels,
            turns,
        } = match result {
            Ok(replay) => replay,
            Err(error) => {
                return self
                    .respond_error(id, wire::INVALID_PARAMS, &error.to_string())
                    .await
            }
        };
        let Some((root_id, project, channel)) = events
            .iter()
            .find(|event| root_for(&self.scope, event))
            .map(|event| {
                // An untagged root adopts the client's project, so a later
                // `/fresh` records it on the new root.
                let project =
                    projects::project_of_root(event, &authors(&self.scope)).or(cwd_project);
                (event.id.to_hex(), project, event_channel(event))
            })
        else {
            return self
                .respond_error(
                    id,
                    wire::INTERNAL_ERROR,
                    "session history is missing a valid thread root; retry",
                )
                .await;
        };
        let Some(channel) = channel else {
            return self
                .respond_error(id, wire::INVALID_PARAMS, "thread has no channel")
                .await;
        };
        if !events.iter().any(|event| involves(&self.scope, event)) {
            return self
                .respond_error(
                    id,
                    wire::INVALID_PARAMS,
                    "session does not involve the configured agent",
                )
                .await;
        }
        // One thread has one session: live replies are routed by root, so a
        // second handle (a saved alias and the thread id) would miss them.
        if let Some(open) = self
            .sessions
            .values()
            .find(|session| session.id != raw && session.root.as_deref() == Some(&root_id))
        {
            let message = format!("this thread is already open as session {}", open.id);
            return self
                .respond_error(id, wire::INVALID_REQUEST, &message)
                .await;
        }
        if !self.sessions.contains_key(raw)
            && self.sessions.len() >= MAX_SESSIONS
            && !self.evict_idle_session().await?
        {
            return self
                .respond_error(
                    id,
                    wire::INTERNAL_ERROR,
                    "all sessions have running prompts",
                )
                .await;
        }
        let last_used = self.next_tick();
        let own_events = RecentIds::new(OWN_EVENT_CAP);
        self.sessions
            .entry(raw.to_owned())
            .or_insert_with(|| Session {
                items,
                channel: Some(channel),
                id: raw.to_owned(),
                replay_epoch: last_used,
                peer_messages: VecDeque::new(),
                root: Some(root_id.clone()),
                confirmed_root: None,
                linked_root: None,
                cwd: cwd.clone(),
                workspace: None,
                project,
                ended: None,
                generation: 0,
                last_used,
                own_events,
                streamed: String::new(),
                deferred: Vec::new(),
                deferred_dropped: 0,
                recovery: RecoveryPrompts::default(),
                pending: None,
            });
        if let Some(session) = self.sessions.get_mut(raw) {
            session.last_used = last_used;
            session.replay_epoch = last_used;
            if session.root.as_deref() != Some(root_id.as_str()) || session.channel != Some(channel)
            {
                session.recovery.clear_submissions();
            }
            session.root = Some(root_id.clone());
            session.channel = Some(channel);
            session.cwd = cwd;
            session.items = items;
        }
        // Install coverage before replay output can block this loop.
        self.sync_channels();
        let mut replayed: HashSet<EventId> = events.iter().map(|event| event.id).collect();
        let root = self
            .sessions
            .get(raw)
            .and_then(|session| session.root.as_deref());
        let overlap = self
            .history_live
            .iter()
            .filter(|event| {
                scoped(&self.scope, event)
                    && event_channel(event) == Some(channel)
                    && buzz_core::nip10::parse_thread_markers(&event.tags)
                        .resolve()
                        .is_some_and(|(thread, _)| Some(thread.as_str()) == root)
                    && replayed.insert(event.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        // Merge accepted live-only replies into the same chronological replay.
        // A reply already in history is rendered exactly once.
        let mut labels = labels;
        let mut facts = facts;
        let peers = self
            .sessions
            .get_mut(raw)
            .map(|session| {
                session
                    .peer_messages
                    .drain(..)
                    .filter_map(|item| {
                        if !replayed.insert(item.id) {
                            return None;
                        }
                        if let Some(label) = item.label {
                            labels.entry(item.author).or_insert(label);
                        }
                        if let Some(found) = item.facts {
                            facts.entry(item.id).or_insert(found);
                        }
                        Some(replay::Message {
                            id: item.id,
                            pubkey: item.author,
                            created_at: item.created_at,
                            content: item.content,
                            event: item.event,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        for event in &events {
            self.seen.insert(event.id);
        }
        for event in &overlap {
            self.seen.insert(event.id);
        }
        let route = thread_items::ThreadRoute {
            channel,
            root: root_id.to_ascii_lowercase(),
        };
        if items {
            for event in events.iter().chain(&overlap) {
                self.note_thread_event(event, &route);
            }
        }
        self.forget_view(raw);
        let structured = items.then(|| replay::Structured {
            route: route.clone(),
            facts,
        });
        for out in replay::updates(
            &self.scope,
            events.into_iter().chain(overlap).collect(),
            peers,
            labels,
            turns,
            &self.views,
            structured.as_ref(),
        ) {
            match out {
                replay::Out::Update(update) => {
                    self.send(wire::session_update(raw, update)).await?;
                }
                replay::Out::Items(items) => self.send_items(raw, items).await?,
            }
        }
        self.send(wire::ok(id, json!({}))).await
    }
}

/// The thread at `session_id` and the channel of its root.
pub(super) async fn load_events<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    workspaces: &workspaces::Cache,
    session_id: &str,
) -> Result<(Vec<Event>, uuid::Uuid), CliError> {
    let root_event = resolve_root(relay, scope, workspaces, session_id).await?;
    let channel = event_channel(&root_event).ok_or_else(|| problem("thread has no channel"))?;
    if !Memberships::default().read(relay, scope, channel).await? {
        return Err(problem("owner is not a member of the thread channel"));
    }
    let root = root_event.id;
    let mut replay_bytes = root_event.content.len();
    let mut events = vec![root_event];
    let mut filter = json!({"kinds": STREAM_KINDS, "#h": [channel.to_string()], "#e": [root.to_hex()], "limit": QUERY_PAGE, "consistency":"strong"});
    let mut previous = None;
    for _ in 0..=MAX_SCAN / QUERY_PAGE {
        let mut page = relay.query(filter.clone()).await?;
        if page.len() > QUERY_PAGE {
            return Err(problem("relay exceeded history page bound"));
        }
        let full = page.len() == QUERY_PAGE;
        newest_first(&mut page);
        if let Some(last) = page.last() {
            let next = cursor(last);
            if previous.as_ref() == Some(&next) {
                return Err(problem("relay did not advance history cursor"));
            }
            apply_cursor(&mut filter, &next)?;
            previous = Some(next);
        }
        for event in page {
            if scoped(scope, &event)
                && event_channel(&event) == Some(channel)
                && buzz_core::nip10::parse_thread_markers(&event.tags)
                    .resolve()
                    .is_some_and(|(id, _)| id == root.to_hex())
            {
                replay_bytes = replay_bytes.saturating_add(event.content.len());
                if replay_bytes > MAX_REPLAY_BYTES {
                    return Err(problem("thread exceeds 4 MiB replay bound"));
                }
                events.push(event);
            }
        }
        if events.len() > MAX_SCAN {
            return Err(problem("thread exceeds 1000-event replay bound"));
        }
        if !full {
            events.sort_by_key(|event| (event.created_at, event.id));
            events.dedup_by_key(|event| event.id);
            if !events.iter().any(|event| involves(scope, event)) {
                return Err(problem(
                    "session does not involve this channel's configured agent",
                ));
            }
            return Ok((events, channel));
        }
    }
    Err(problem("thread history exceeded scan bound"))
}

async fn resolve_root<R: BridgeRelay>(
    relay: &R,
    scope: &Scope,
    workspaces: &workspaces::Cache,
    session_id: &str,
) -> Result<Event, CliError> {
    if let Ok(id) = EventId::from_hex(session_id) {
        return relay
            .query(json!({"kinds":[9], "ids":[id.to_hex()], "limit":1, "consistency":"strong"}))
            .await?
            .into_iter()
            .find(|event| event.id == id && root_for(scope, event))
            .ok_or_else(|| problem("session is not a thread for this channel and agent"));
    }
    // Kind 9 has no SQL d_tag column: the relay applies #d after LIMIT.
    // Authors and the single #p are SQL predicates, so scan those
    // bounded candidates and validate the signed alias here instead.
    let alias = format!("buzz-acp:{session_id}");
    let mut live = workspaces::Live::new(relay, scope.owner, workspaces);
    let channels = listed_channels(scope, &mut live).await?;
    if channels.as_ref().is_some_and(Vec::is_empty) {
        // Thread mode without a workspace has no channel a session could be in.
        return Err(problem("session is not a thread of a workspace channel"));
    }
    let mut filter = alias_filter(scope, channels.as_deref().unwrap_or_default());
    let mut previous = None;
    for _ in 0..MAX_SCAN / QUERY_PAGE {
        let mut events = relay.query(filter.clone()).await?;
        if events.len() > QUERY_PAGE {
            return Err(problem("relay exceeded session page bound"));
        }
        newest_first(&mut events);
        if let Some(root) = events.iter().find(|event| {
            root_for(scope, event)
                && scope
                    .agent
                    .is_none_or(|agent| has_tag(event, "p", &agent.to_hex()))
                && authors(scope).contains(&event.pubkey)
                && has_tag(event, "d", &alias)
        }) {
            return Ok(root.clone());
        }
        if events.len() < QUERY_PAGE {
            return Err(problem(
                "session is not a thread for this channel and agent",
            ));
        }
        let next = cursor(
            events
                .last()
                .ok_or_else(|| problem("missing session cursor"))?,
        );
        if previous.as_ref() == Some(&next) {
            return Err(problem("relay did not advance session cursor"));
        }
        apply_cursor(&mut filter, &next)?;
        previous = Some(next);
    }
    Err(problem(
        "session alias exceeds the 1000-event scan bound; load its thread event id",
    ))
}

#[cfg(test)]
#[path = "history_completion_tests.rs"]
mod completion_tests;
