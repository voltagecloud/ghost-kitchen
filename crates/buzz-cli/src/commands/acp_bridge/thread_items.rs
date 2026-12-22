//! Structured thread items for the Buzz threads plugin: the thread view of
//! Decision 9 in `voltage/paseo-public-workspaces.md`.
//!
//! A `buzz-threads` session whose `session/new` or `session/load` carries
//! `_meta.buzz.threadItems = true` gets one `_buzz/thread_item` ACP extension
//! notification per verified post instead of a `[Name] text` chunk. The
//! plugin's provider transformer adds that flag and turns each item into a
//! native timeline item; a host without the plugin never sets it and keeps
//! the text chunks.
//!
//! This module decides what each event shows, from facts the bridge looked
//! up ([`Facts`]). It never trusts a name, a role or an owner the event text
//! claims:
//! - an agent is a key with exactly one valid NIP-OA attestation on the
//!   event; its owner is the attesting key;
//! - a gateway takes its owner's color only when the binding is two-sided
//!   (`buzz_sdk::gateway::gateway_of`): its own kind 0 names the owner in a
//!   `buzz-gateway` tag, and the owner's own live heads delegate it;
//! - a progress summary shows its state only for the viewer's own agents and
//!   for agents whose owner is public in the channel now; otherwise it shows
//!   private or unknown, as the channel panel does (Decision 2);
//! - an agent of a private owner gets one **Private** placeholder before each
//!   of its replies;
//! - a stop or resume shows only when the harness honors it: it parses by
//!   `buzz_sdk::thread_control::parse` and its signer passes the human test
//!   (`buzz_sdk::sharing::human::human_principal`). It shows as the human
//!   the signer counts as, so a live gateway's stop is its owner's.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use uuid::Uuid;

use super::bridge::BridgeRelay;
use super::frames::Scope;
use super::names::{self, Names};

/// The ACP extension notification that carries one item.
pub(crate) const ITEM_METHOD: &str = "_buzz/thread_item";
/// Item format version; the plugin drops other versions.
pub(crate) const ITEM_VERSION: u64 = 1;
/// Tag of a progress summary: `["buzz-progress", "1", <state>, <work item or "">]`.
pub(crate) const PROGRESS_TAG: &str = "buzz-progress";
/// Tag of a thread stop or resume: `["buzz-thread-control", "1", "stop" | "resume"]`.
pub(crate) const CONTROL_TAG: &str = "buzz-thread-control";
/// Tagged events that are not people's messages and that slice 1 does not show.
const HIDDEN_TAGS: [&str; 2] = ["buzz-approval", "buzz-board"];
/// The states a summary reports, in wire order.
const STATES: [&str; 5] = ["working", "waiting", "blocked", "needs-you", "stopped"];
/// Longest summary text, in characters (`buzz_sdk::progress::MAX_TEXT_CHARS`).
const MAX_SUMMARY_CHARS: usize = 280;
/// How long an owner's public answer is kept, as in the channel panel.
pub(crate) const PUBLIC_TTL: Duration = Duration::from_secs(60);
/// How long a gateway binding answer is kept.
const BINDING_TTL: Duration = Duration::from_secs(300);
/// How long a human test answer for a control's signer is kept.
const HUMAN_TTL: Duration = Duration::from_secs(60);
/// Most cached answers of each kind.
const CACHE_CAP: usize = 256;
/// Relay reads in flight for facts at once.
const QUERIES: usize = 4;
/// Longest wait for one fact read; a timeout is no answer (fail closed).
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Most kind 30181 heads read for one owner.
const HEADS_LIMIT: usize = 32;
/// Most kind 30621 records read for one owner.
const RECORDS_LIMIT: usize = 512;
/// The reason a private owner's agent shows no state.
pub(crate) const PRIVATE_REASON: &str = "owner keeps activity private";
/// The reason an agent without a valid attestation shows Unknown.
pub(crate) const UNVERIFIED_REASON: &str = "unverified agent";

/// Whether `session/new` or `session/load` asks for structured items.
pub(crate) fn wants_items(params: &Value) -> bool {
    params.pointer("/_meta/buzz/threadItems") == Some(&Value::Bool(true))
}

/// The notification that carries `item` to the client.
pub(crate) fn notification(session_id: &str, item: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": ITEM_METHOD,
        "params": { "sessionId": session_id, "item": item },
    })
}

/// A session's thread: its channel and root event id (lowercase hex).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ThreadRoute {
    pub channel: Uuid,
    pub root: String,
}

/// What the bridge looked up about one event's author.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// The author's profile name.
    pub name: Option<String>,
    /// The owner's profile name, for an agent or a bound gateway.
    pub owner_name: Option<String>,
    /// The owner a gateway is bound to, two-sided, by
    /// `buzz_sdk::gateway::gateway_of`.
    pub gateway_owner: Option<PublicKey>,
    /// Whether the agent's NIP-OA owner is a public owner in the channel now.
    /// False when unknown or when the read failed.
    pub owner_public: bool,
    /// For a thread control: the human its signer counts as by the human
    /// test. `None` when the signer is not human or the read failed; the
    /// control then shows nothing, as the harness ignores it.
    pub human: Option<Controller>,
}

/// The human a control's signer counts as: the signer, or a live gateway's
/// owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Controller {
    pub key: PublicKey,
    pub name: Option<String>,
}

/// The owner whose valid NIP-OA attestation `event` carries.
pub(crate) fn agent_owner(event: &Event) -> Option<PublicKey> {
    crate::commands::paseo::speakers::attesting_owner(event)
}

fn tags_named<'a>(event: &'a Event, name: &'a str) -> impl Iterator<Item = &'a [String]> + 'a {
    event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(move |tag| tag.first().map(String::as_str) == Some(name))
}

/// The channel of an event: its only `h` tag (as the bridge's history reads it).
pub(crate) fn event_channel(event: &Event) -> Option<Uuid> {
    let mut tags = tags_named(event, "h");
    match (tags.next(), tags.next()) {
        (Some([_, channel]), None) => channel.parse().ok(),
        _ => None,
    }
}

/// The root of a Buzz direct reply: the only `e` tag, marked `reply` or `root`.
fn marked_root(event: &Event) -> Option<String> {
    let mut roots = tags_named(event, "e");
    match (roots.next(), roots.next()) {
        (Some([_, id, _, marker, ..]), None)
            if (marker == "reply" || marker == "root")
                && id.len() == 64
                && id.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            Some(id.to_ascii_lowercase())
        }
        _ => None,
    }
}

/// Whether `event` carries one of the tags of non-message events, valid or not.
pub(crate) fn is_tagged(event: &Event) -> bool {
    event.tags.iter().any(|tag| {
        tag.as_slice().first().is_some_and(|name| {
            name == PROGRESS_TAG || name == CONTROL_TAG || HIDDEN_TAGS.contains(&name.as_str())
        })
    })
}

/// A summary's state and text when its tag and content are well formed.
fn summary(event: &Event, route: &ThreadRoute) -> Option<(&'static str, String)> {
    let mut tags = tags_named(event, PROGRESS_TAG);
    let (Some(tag), None) = (tags.next(), tags.next()) else {
        return None;
    };
    let [_, version, state, work_item] = tag else {
        return None;
    };
    let state = STATES.iter().find(|known| *known == state)?;
    let text = event.content.as_str();
    let valid = version == "1"
        && event.kind.as_u16() == 9
        && marked_root(event).as_deref() == Some(route.root.as_str())
        && work_item.chars().count() <= 128
        && !work_item
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        && !text.trim().is_empty()
        && text.chars().count() <= MAX_SUMMARY_CHARS;
    valid.then(|| (*state, text.to_owned()))
}

/// Whether `event` carries a thread control tag, valid or not.
fn has_control_tag(event: &Event) -> bool {
    tags_named(event, CONTROL_TAG).next().is_some()
}

/// A stop or resume, parsed as the harness parses it
/// (`buzz_sdk::thread_control::parse`). [`items_for`] has already checked
/// that it is in the session's thread; whether its signer counts is the
/// human test ([`Facts::human`]).
fn control(event: &Event) -> Option<&'static str> {
    buzz_sdk::thread_control::parse(event).map(|control| control.action.as_str())
}

/// The fields every item carries.
fn base(kind: &str, id: String, route: &ThreadRoute, event: &Event) -> Value {
    json!({
        "v": ITEM_VERSION,
        "type": kind,
        "id": id,
        "event": event.id.to_hex(),
        "channel": route.channel.to_string(),
        "root": route.root,
        "at": event.created_at.as_secs(),
        "author": event.pubkey.to_hex(),
    })
}

/// Who an event speaks as: `(role, owner, color key)`. The color key is the
/// person whose color the item uses: the owner for an agent and for a bound
/// gateway, else the author.
fn speaker(scope: &Scope, event: &Event, facts: &Facts) -> (&'static str, Option<PublicKey>) {
    let you = |key: PublicKey| key == scope.owner || key == scope.signer.public_key();
    if you(event.pubkey) {
        return ("you", Some(scope.owner));
    }
    if let Some(owner) = agent_owner(event) {
        return ("agent", Some(owner));
    }
    match facts.gateway_owner {
        Some(owner) if owner == scope.owner => ("you", Some(owner)),
        Some(owner) => ("person", Some(owner)),
        None => ("person", None),
    }
}

/// The display name of an author. The names cache marks agent profiles with
/// " (agent)"; the item's role says that already.
fn display_name(event: &Event, facts: &Facts) -> String {
    let name = facts
        .name
        .clone()
        .unwrap_or_else(|| names::fallback(event.pubkey));
    name.strip_suffix(" (agent)")
        .map(str::to_owned)
        .unwrap_or(name)
}

/// The items one thread event shows in a structured session: none, one, or
/// a Private placeholder and the reply. `route` is the session's thread; an
/// event of another channel or thread shows nothing.
pub(crate) fn items_for(
    scope: &Scope,
    route: &ThreadRoute,
    event: &Event,
    facts: &Facts,
) -> Vec<Value> {
    let in_route = event_channel(event) == Some(route.channel)
        && buzz_core::nip10::parse_thread_markers(&event.tags)
            .resolve()
            .map_or_else(|| event.id.to_hex(), |(root, _)| root)
            .eq_ignore_ascii_case(&route.root);
    if !in_route {
        return Vec::new();
    }
    let id = event.id.to_hex();
    let (role, owner) = speaker(scope, event, facts);
    let with_speaker = |mut item: Value| {
        item["role"] = json!(role);
        item["name"] = json!(display_name(event, facts));
        item["owner"] = json!(owner.map(|key| key.to_hex()));
        item["ownerName"] = json!(owner.map(|key| {
            if key == scope.owner {
                "You".to_owned()
            } else {
                facts
                    .owner_name
                    .clone()
                    .unwrap_or_else(|| names::fallback(key))
            }
        }));
        item["colorKey"] = json!(owner.unwrap_or(event.pubkey).to_hex());
        item
    };
    // A private owner's agent: no state, no summary text (Decision 2).
    let hidden = role == "agent" && owner != Some(scope.owner) && !facts.owner_public;
    if tags_named(event, PROGRESS_TAG).next().is_some() {
        let Some((state, text)) = summary(event, route) else {
            return Vec::new();
        };
        let mut item = with_speaker(base("progress", id, route, event));
        let (state, reason, text) = if role != "agent" {
            ("unknown", UNVERIFIED_REASON, String::new())
        } else if hidden {
            ("private", PRIVATE_REASON, String::new())
        } else {
            (state, "", text)
        };
        item["state"] = json!(state);
        item["reason"] = json!(reason);
        item["text"] = json!(text);
        return vec![item];
    }
    if has_control_tag(event) {
        // Only a control the harness honors shows, as the human it counts as.
        let (Some(action), Some(human)) = (control(event), facts.human.as_ref()) else {
            return Vec::new();
        };
        let mut item = base("control", id, route, event);
        item["role"] = json!(if human.key == scope.owner {
            "you"
        } else {
            "person"
        });
        item["name"] = json!(human
            .name
            .clone()
            .unwrap_or_else(|| names::fallback(human.key)));
        item["owner"] = Value::Null;
        item["ownerName"] = Value::Null;
        item["colorKey"] = json!(human.key.to_hex());
        item["action"] = json!(action);
        return vec![item];
    }
    if is_tagged(event) {
        return Vec::new();
    }
    let mut message = with_speaker(base("message", id.clone(), route, event));
    message["body"] = json!(event.content);
    if hidden {
        let mut placeholder = with_speaker(base("private", format!("private:{id}"), route, event));
        placeholder["reason"] = json!(PRIVATE_REASON);
        return vec![placeholder, message];
    }
    vec![message]
}

/// A tool call of one of the viewer's own agents, merged across its updates.
/// `burst` marks the first call of a run from one agent: the plugin shows the
/// agent's name chip in the owner's color before it.
pub(crate) fn tool_item(
    scope: &Scope,
    route: &ThreadRoute,
    agent: PublicKey,
    name: &str,
    snapshot: &Value,
    burst: bool,
    at: u64,
) -> Value {
    let call = snapshot["toolCallId"].as_str().unwrap_or_default();
    json!({
        "v": ITEM_VERSION,
        "type": "tool",
        "id": format!("tool:{}:{call}", agent.to_hex()),
        "channel": route.channel.to_string(),
        "root": route.root,
        "at": at,
        "author": agent.to_hex(),
        "role": "agent",
        "name": name.strip_suffix(" (agent)").unwrap_or(name),
        "owner": scope.owner.to_hex(),
        "ownerName": "You",
        "colorKey": scope.owner.to_hex(),
        "burst": burst,
        "callId": call,
        "title": snapshot["title"].as_str().unwrap_or("Tool call"),
        "kind": snapshot["kind"].as_str(),
        "status": snapshot["status"].as_str().unwrap_or("pending"),
        "input": snapshot.get("rawInput").cloned().unwrap_or(Value::Null),
        "output": snapshot.get("rawOutput").cloned().unwrap_or(Value::Null),
    })
}

/// Merge an ACP `tool_call` or `tool_call_update` into the call's snapshot.
/// An update replaces the fields it sends and keeps the rest.
pub(crate) fn merge_tool(snapshot: &mut Value, update: &Value) {
    if !snapshot.is_object() {
        *snapshot = json!({});
    }
    let Some(fields) = update.as_object() else {
        return;
    };
    for (key, value) in fields {
        if key != "sessionUpdate" && !value.is_null() {
            snapshot[key] = value.clone();
        }
    }
}

/// When a control signer's human test was answered, and the answer.
type HumanAnswer = (Instant, Option<Controller>);

/// Cached fact lookups shared by the live queue and replay. Reads never block
/// the bridge loop; a failed read is no answer and is not cached.
pub(crate) struct Speakers {
    bindings: Mutex<HashMap<PublicKey, (Instant, Option<PublicKey>)>>,
    publicity: Mutex<HashMap<(PublicKey, Uuid), (Instant, bool)>>,
    humans: Mutex<HashMap<(PublicKey, Uuid), HumanAnswer>>,
    queries: Semaphore,
}

impl Default for Speakers {
    fn default() -> Self {
        Self {
            bindings: Mutex::new(HashMap::new()),
            publicity: Mutex::new(HashMap::new()),
            humans: Mutex::new(HashMap::new()),
            queries: Semaphore::new(QUERIES),
        }
    }
}

fn parse_events(events: Vec<Event>, kind: u16) -> Vec<Event> {
    events
        .into_iter()
        .filter(|event| event.kind.as_u16() == kind && event.verify().is_ok())
        .collect()
}

impl Speakers {
    /// Facts for `event` from the caches only, or `None` when a lookup is
    /// still needed. Never waits for a lock.
    pub(crate) fn cached(
        &self,
        scope: &Scope,
        names: &Names,
        event: &Event,
        channel: Uuid,
    ) -> Option<Facts> {
        if has_control_tag(event) {
            let humans = self.humans.try_lock().ok()?;
            let (at, human) = humans.get(&(event.pubkey, channel))?;
            return (at.elapsed() < HUMAN_TTL).then(|| Facts {
                human: human.clone(),
                ..Facts::default()
            });
        }
        let you = event.pubkey == scope.owner || event.pubkey == scope.signer.public_key();
        let mut facts = Facts::default();
        if !you {
            facts.name = Some(names.cached(event.pubkey)?);
        }
        if let Some(owner) = agent_owner(event) {
            if owner != scope.owner {
                facts.owner_name = Some(names.cached(owner)?);
                let publicity = self.publicity.try_lock().ok()?;
                let (at, public) = publicity.get(&(owner, channel))?;
                if at.elapsed() >= PUBLIC_TTL {
                    return None;
                }
                facts.owner_public = *public;
            }
        } else if !you {
            let bindings = self.bindings.try_lock().ok()?;
            let (at, owner) = bindings.get(&event.pubkey)?;
            if at.elapsed() >= BINDING_TTL {
                return None;
            }
            facts.gateway_owner = *owner;
            if let Some(owner) = owner.filter(|owner| *owner != scope.owner) {
                facts.owner_name = Some(names.cached(owner)?);
            }
        }
        Some(facts)
    }

    /// Look up the facts for `event` in `channel`. Each failed read leaves
    /// its fact at the closed default: no binding, not public.
    pub(crate) async fn resolve<R: BridgeRelay>(
        &self,
        relay: &R,
        names: &Names,
        scope: &Scope,
        event: &Event,
        channel: Uuid,
    ) -> Facts {
        if has_control_tag(event) {
            // Every signer is judged, the bridge's own gateway too: the
            // harness ignores its control unless its delegation is live.
            return Facts {
                human: self.human(relay, event.pubkey, channel).await,
                ..Facts::default()
            };
        }
        let you = event.pubkey == scope.owner || event.pubkey == scope.signer.public_key();
        let mut facts = Facts::default();
        if you {
            return facts;
        }
        let owner = agent_owner(event);
        if let Some(owner) = owner.filter(|owner| *owner != scope.owner) {
            facts.owner_public = self.public_owner(relay, owner, channel).await;
        }
        if owner.is_none() {
            facts.gateway_owner = self.binding(relay, event.pubkey).await;
        }
        let bound = owner
            .or(facts.gateway_owner)
            .filter(|key| *key != scope.owner);
        let labels = names
            .resolve(relay, std::iter::once(event.pubkey).chain(bound))
            .await;
        facts.name = labels.get(&event.pubkey).cloned();
        facts.owner_name = bound.and_then(|key| labels.get(&key).cloned());
        facts
    }

    async fn read<R: BridgeRelay>(&self, relay: &R, filter: Value) -> Option<Vec<Event>> {
        let read = async {
            let _permit = self.queries.acquire().await.ok()?;
            relay.query(filter).await.ok()
        };
        tokio::time::timeout(LOOKUP_TIMEOUT, read)
            .await
            .ok()
            .flatten()
    }

    /// The human `author` counts as in `channel`, by the human test the
    /// harness applies to controls. A denial is cached; a failed read is no
    /// answer and is not cached, so the control shows nothing until a later
    /// read succeeds.
    async fn human<R: BridgeRelay>(
        &self,
        relay: &R,
        author: PublicKey,
        channel: Uuid,
    ) -> Option<Controller> {
        {
            let humans = self.humans.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((at, human)) = humans.get(&(author, channel)) {
                if at.elapsed() < HUMAN_TTL {
                    return human.clone();
                }
            }
        }
        let relay_key = tokio::time::timeout(LOOKUP_TIMEOUT, relay.relay_identity())
            .await
            .ok()?
            .ok()?;
        let query = |mut filter: Value| {
            filter["consistency"] = json!("strong");
            async move { self.read(relay, filter).await.ok_or(()) }
        };
        let now = nostr::Timestamp::now().as_secs();
        let human =
            match buzz_sdk::sharing::human::human_principal(query, relay_key, channel, author, now)
                .await
            {
                Ok(human) => Some(Controller {
                    key: human.key,
                    name: human.name,
                }),
                Err(buzz_sdk::sharing::policy::Error::Denied(_)) => None,
                Err(buzz_sdk::sharing::policy::Error::Unavailable) => return None,
            };
        let mut humans = self.humans.lock().unwrap_or_else(PoisonError::into_inner);
        if humans.len() >= CACHE_CAP {
            humans.clear();
        }
        humans.insert((author, channel), (Instant::now(), human.clone()));
        human
    }

    /// Whether `owner` is public in `channel` by
    /// `buzz_sdk::workspace_activity::is_public_owner`, read as
    /// `buzz paseo workspace activity` reads it. A failed read is private.
    async fn public_owner<R: BridgeRelay>(
        &self,
        relay: &R,
        owner: PublicKey,
        channel: Uuid,
    ) -> bool {
        {
            let publicity = self
                .publicity
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((at, public)) = publicity.get(&(owner, channel)) {
                if at.elapsed() < PUBLIC_TTL {
                    return *public;
                }
            }
        }
        let heads = self
            .read(relay, json!({"consistency":"strong", "kinds":[buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION], "authors":[owner.to_hex()], "limit": HEADS_LIMIT}))
            .await;
        let Some(heads) = heads else {
            return false;
        };
        let heads = parse_events(heads, buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION as u16);
        let gateways = crate::commands::paseo::workspaces::granted_gateways(owner, &heads);
        let authors: Vec<String> = std::iter::once(owner)
            .chain(gateways)
            .map(|key| key.to_hex())
            .collect();
        let records = self
            .read(relay, json!({"consistency":"strong", "kinds":[buzz_core::kind::KIND_PROJECT], "authors": authors, "limit": RECORDS_LIMIT}))
            .await;
        let Some(records) = records else {
            return false;
        };
        let records = parse_events(records, buzz_core::kind::KIND_PROJECT as u16);
        let public = buzz_sdk::workspace_activity::is_public_owner(&owner, channel, &records);
        let mut publicity = self
            .publicity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if publicity.len() >= CACHE_CAP {
            publicity.clear();
        }
        publicity.insert((owner, channel), (Instant::now(), public));
        public
    }

    /// The owner `gateway` speaks for by the SDK's two-sided rule
    /// (`buzz_sdk::gateway::gateway_of`, the rule the harness's human test
    /// uses): its newest kind 0 names the owner in a `buzz-gateway` tag, and
    /// that owner's own heads delegate it live. Heads other keys sign are
    /// never read. A failed read is no answer and is not cached.
    async fn binding<R: BridgeRelay>(&self, relay: &R, gateway: PublicKey) -> Option<PublicKey> {
        {
            let bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((at, owner)) = bindings.get(&gateway) {
                if at.elapsed() < BINDING_TTL {
                    return *owner;
                }
            }
        }
        let query = |mut filter: Value| {
            filter["consistency"] = json!("strong");
            async move { self.read(relay, filter).await.ok_or(()) }
        };
        let now = nostr::Timestamp::now().as_secs();
        let owner = match buzz_sdk::gateway::gateway_of(query, gateway, now)
            .await
            .ok()?
        {
            buzz_sdk::gateway::GatewayOf::Live(owner) => Some(owner),
            buzz_sdk::gateway::GatewayOf::NotGateway | buzz_sdk::gateway::GatewayOf::NotLive => {
                None
            }
        };
        let mut bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
        if bindings.len() >= CACHE_CAP {
            bindings.clear();
        }
        bindings.insert(gateway, (Instant::now(), owner));
        owner
    }
}

#[cfg(test)]
#[path = "thread_items_tests.rs"]
mod tests;
