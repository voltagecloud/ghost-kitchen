//! Thread mode: the structured thread view (see [`super::super::thread_items`]).
//! The bridge state that turns relay events into `_buzz/thread_item`
//! notifications: routes of seen thread events, the owner's own agents and
//! their turns, and the merged tool calls those turns stream.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use super::*;
use crate::commands::acp_bridge::thread_items::{self, Facts, Speakers, ThreadRoute};

/// Thread events whose route the view remembers, to bind agent turns.
const ROUTE_CAP: usize = 4096;
/// Agent turns bound to a thread.
const TURN_CAP: usize = 256;
/// Turns whose triggering event the bridge has not seen yet.
const UNBOUND_CAP: usize = 32;
/// Keys known to be (or not to be) the owner's agents.
const AGENT_CAP: usize = 256;
/// Profile checks of unknown frame authors in flight.
const AGENT_CHECKS: usize = 4;
/// How long a key whose profile did not attest the owner is not checked again.
const NOT_AGENT_TTL: Duration = Duration::from_secs(300);
/// Fact lookups in flight, shared with the label lookups.
const FACT_LOOKUPS: usize = 16;
/// Tool call snapshots kept across all sessions.
const TOOL_CAP: usize = 256;

/// A bounded insertion-ordered map: the oldest key leaves first.
struct Bounded<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: std::hash::Hash + Eq + Clone, V> Bounded<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    fn insert(&mut self, key: K, value: V) {
        if self.map.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    /// Updating a live key must not renew its FIFO position.
    fn get_or_insert_with(&mut self, key: K, init: impl FnOnce() -> V) -> Result<&mut V, CliError> {
        if !self.map.contains_key(&key) {
            self.insert(key.clone(), init());
        }
        self.map
            .get_mut(&key)
            .ok_or_else(|| CliError::Other("tool snapshot cache has no capacity".into()))
    }
}

pub(super) struct View {
    pub(super) speakers: Arc<Speakers>,
    /// Event id (hex) → the thread it belongs to.
    routes: Bounded<String, ThreadRoute>,
    /// (agent, turn id) → the thread the turn answers.
    turns: Bounded<(nostr::PublicKey, String), ThreadRoute>,
    /// Turns started before their triggering event arrived.
    unbound: VecDeque<(nostr::PublicKey, String, uuid::Uuid, Vec<String>)>,
    /// The owner's own agents, by a verified NIP-OA attestation.
    own_agents: Bounded<nostr::PublicKey, ()>,
    not_agents: Bounded<nostr::PublicKey, Instant>,
    checking: HashSet<nostr::PublicKey>,
    /// (session, agent, tool call id) → merged ACP tool call.
    tools: Bounded<(String, nostr::PublicKey, String), Value>,
    /// Per session, who spoke last: a tool run of one agent, or anything else.
    last: HashMap<String, Option<nostr::PublicKey>>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            speakers: Arc::new(Speakers::default()),
            routes: Bounded::new(ROUTE_CAP),
            turns: Bounded::new(TURN_CAP),
            unbound: VecDeque::new(),
            own_agents: Bounded::new(AGENT_CAP),
            not_agents: Bounded::new(AGENT_CAP),
            checking: HashSet::new(),
            tools: Bounded::new(TOOL_CAP),
            last: HashMap::new(),
        }
    }
}

impl View {
    /// Whether `key` is known to be one of the owner's agents.
    pub(super) fn own_agent(&self, key: &nostr::PublicKey) -> bool {
        self.own_agents.get(key).is_some()
    }

    fn bind(
        &mut self,
        agent: nostr::PublicKey,
        turn: String,
        channel: uuid::Uuid,
        triggering: &[String],
    ) -> bool {
        let route = triggering
            .iter()
            .filter_map(|id| self.routes.get(&id.to_ascii_lowercase()))
            .find(|route| route.channel == channel)
            .cloned();
        match route {
            Some(route) => {
                self.turns.insert((agent, turn), route);
                true
            }
            None => false,
        }
    }
}

impl<R: BridgeRelay> Bridge<R> {
    /// The thread of a structured session, once it has a channel and root.
    pub(super) fn item_route(&self, session_id: &str) -> Option<ThreadRoute> {
        let session = self.sessions.get(session_id).filter(|s| s.items)?;
        Some(ThreadRoute {
            channel: session.channel?,
            root: session.root.clone()?.to_ascii_lowercase(),
        })
    }

    /// Remember the thread of an event seen in a session's thread, and learn
    /// the owner's agents from their attestations.
    pub(super) fn note_thread_event(&mut self, event: &Event, route: &ThreadRoute) {
        self.view.routes.insert(event.id.to_hex(), route.clone());
        if thread_items::agent_owner(event) == Some(self.scope.owner) {
            self.view.own_agents.insert(event.pubkey, ());
        }
        let pending: Vec<_> = self.view.unbound.drain(..).collect();
        for (agent, turn, channel, triggering) in pending {
            if !self.view.bind(agent, turn.clone(), channel, &triggering) {
                self.view
                    .unbound
                    .push_back((agent, turn, channel, triggering));
            }
        }
    }

    /// Send `items` to a structured session, in order.
    pub(super) async fn send_items(
        &mut self,
        session_id: &str,
        items: Vec<Value>,
    ) -> Result<(), CliError> {
        for item in items {
            let tool = (item["type"] == "tool")
                .then(|| {
                    item["author"]
                        .as_str()
                        .and_then(|key| nostr::PublicKey::from_hex(key).ok())
                })
                .flatten();
            self.view.last.insert(session_id.to_owned(), tool);
            self.send(thread_items::notification(session_id, item))
                .await?;
        }
        Ok(())
    }

    /// Forget a session's thread-view state when it closes or is replaced.
    pub(super) fn forget_view(&mut self, session_id: &str) {
        self.view.last.remove(session_id);
    }

    /// A telemetry frame addressed to the gateway in thread mode. Only the
    /// owner's own agents' tool calls are shown, and only in the session
    /// whose channel and root match the turn's: the frame's inner channel
    /// must be the session's, and the turn must answer an event of the
    /// session's thread. Everything else is dropped.
    pub(super) async fn on_own_agent_frame(&mut self, event: &Event) -> Result<(), CliError> {
        let observed = match frames::decode_own_telemetry(&self.scope, event) {
            Ok(observed) => observed,
            Err(frames::FrameError::NotTelemetry | frames::FrameError::WrongAgent) => return Ok(()),
            Err(error) => {
                eprintln!(
                    "acp-bridge: rejected observer frame {}: {error:?}",
                    event.id
                );
                return Ok(());
            }
        };
        let agent = event.pubkey;
        let own = self.view.own_agent(&agent);
        if !own {
            self.check_agent(agent);
        }
        for observed in observed {
            let Some(channel) = observed
                .channel_id
                .as_deref()
                .and_then(|channel| channel.parse::<uuid::Uuid>().ok())
            else {
                continue;
            };
            match frames::signal_of(observed) {
                // Binding a turn to a thread grants nothing by itself, so
                // turns of keys not checked yet are bound too.
                Signal::TurnStarted {
                    turn_id,
                    triggering,
                } => {
                    if !self.view.bind(agent, turn_id.clone(), channel, &triggering) {
                        if self.view.unbound.len() >= UNBOUND_CAP {
                            self.view.unbound.pop_front();
                        }
                        self.view
                            .unbound
                            .push_back((agent, turn_id, channel, triggering));
                    }
                }
                Signal::Update { turn_id, update } if own => {
                    let kind = update["sessionUpdate"].as_str().unwrap_or_default();
                    if kind != "tool_call" && kind != "tool_call_update" {
                        continue;
                    }
                    let Some(call) = update["toolCallId"].as_str().map(str::to_owned) else {
                        continue;
                    };
                    let Some(route) = self.view.turns.get(&(agent, turn_id)).cloned() else {
                        continue;
                    };
                    // The route check: the frame's own (inner) channel, and
                    // the thread its turn answers, must both be the session's.
                    let sessions: Vec<String> = self
                        .sessions
                        .values()
                        .filter(|session| {
                            session.items
                                && session.channel == Some(channel)
                                && session
                                    .root
                                    .as_deref()
                                    .is_some_and(|root| root.eq_ignore_ascii_case(&route.root))
                        })
                        .map(|session| session.id.clone())
                        .collect();
                    let name = self
                        .names
                        .cached(agent)
                        .unwrap_or_else(|| names::fallback(agent));
                    for session in sessions {
                        let key = (session.clone(), agent, call.clone());
                        let snapshot = self.view.tools.get_or_insert_with(key, || json!({}))?;
                        thread_items::merge_tool(snapshot, &update);
                        let burst = self.view.last.get(&session) != Some(&Some(agent));
                        let item = thread_items::tool_item(
                            &self.scope,
                            &route,
                            agent,
                            &name,
                            snapshot,
                            burst,
                            event.created_at.as_secs(),
                        );
                        self.send_items(&session, vec![item]).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Check, once, whether an unknown frame author is one of the owner's
    /// agents: its own signed profile must carry the owner's valid NIP-OA
    /// attestation. Its frames are dropped until the answer arrives.
    fn check_agent(&mut self, agent: nostr::PublicKey) {
        if self.view.checking.contains(&agent)
            || self.view.checking.len() >= AGENT_CHECKS
            || self
                .view
                .not_agents
                .get(&agent)
                .is_some_and(|at| at.elapsed() < NOT_AGENT_TTL)
        {
            return;
        }
        self.view.checking.insert(agent);
        let (relay, ops, owner) = (Arc::clone(&self.relay), self.ops.clone(), self.scope.owner);
        tokio::spawn(async move {
            let read = relay.query(json!({"kinds":[0], "authors":[agent.to_hex()], "limit": 4}));
            let own = tokio::time::timeout(Duration::from_secs(5), read)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
                .iter()
                .filter(|profile| {
                    profile.pubkey == agent
                        && profile.kind.as_u16() == 0
                        && profile.verify().is_ok()
                })
                .max_by_key(|profile| profile.created_at)
                .is_some_and(|profile| thread_items::agent_owner(profile) == Some(owner));
            let _ = ops.send(Op::AgentChecked { agent, own }).await;
        });
    }

    pub(super) fn finish_agent_check(&mut self, agent: nostr::PublicKey, own: bool) {
        self.view.checking.remove(&agent);
        if own {
            self.view.own_agents.insert(agent, ());
        } else {
            self.view.not_agents.insert(agent, Instant::now());
        }
    }

    /// Look up the facts of a queued event in the background.
    pub(super) fn lookup_facts(
        &mut self,
        session: &str,
        event: &Event,
        channel: uuid::Uuid,
    ) -> Option<Facts> {
        if let Some(facts) = self
            .view
            .speakers
            .cached(&self.scope, &self.names, event, channel)
        {
            return Some(facts);
        }
        // At the lookup bound the post shows with the closed defaults.
        let Some(state) = self
            .sessions
            .get(session)
            .filter(|_| self.peer_names < FACT_LOOKUPS)
        else {
            return Some(Facts::default());
        };
        let (epoch, root) = (state.replay_epoch, state.root.clone().unwrap_or_default());
        self.peer_names += 1;
        let (relay, names, speakers, ops, scope, event, session) = (
            Arc::clone(&self.relay),
            Arc::clone(&self.names),
            Arc::clone(&self.view.speakers),
            self.ops.clone(),
            self.scope.clone(),
            event.clone(),
            session.to_owned(),
        );
        tokio::spawn(async move {
            let facts = speakers
                .resolve(relay.as_ref(), names.as_ref(), &scope, &event, channel)
                .await;
            let _ = ops
                .send(Op::PeerFacts {
                    session,
                    epoch,
                    root,
                    event: event.id,
                    facts,
                })
                .await;
        });
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_updates_preserve_fields_and_fifo_order() {
        let mut tools = Bounded::new(2);
        let mut update = |key, fields: Value| {
            let snapshot = tools.get_or_insert_with(key, || json!({})).unwrap();
            thread_items::merge_tool(snapshot, &fields);
            snapshot.clone()
        };
        update("first", json!({"title":"Read"}));
        update("second", json!({"title":"Write"}));
        assert_eq!(
            update("first", json!({"status":"done"})),
            json!({"title":"Read","status":"done"})
        );
        update("third", json!({"title":"List"}));
        assert!(tools.get(&"first").is_none());
        assert!(tools.get(&"second").is_some());
        assert!(tools.get(&"third").is_some());
    }

    #[test]
    fn zero_capacity_returns_an_error_instead_of_panicking() {
        let mut tools = Bounded::new(0);
        assert!(tools.get_or_insert_with("call", || json!({})).is_err());
        assert!(tools.get(&"call").is_none());
    }
}
