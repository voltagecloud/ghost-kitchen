//! Refuse work from a same-owner sibling that runs deny-only.
//!
//! A deny-only orchestrator holds no write or data credentials, but it still
//! holds its key, so it can mention or hand work to a sibling of the same
//! owner that does hold them. This check runs after the sibling gate has
//! admitted a same-owner agent, in every channel and DM, and refuses the
//! sibling when either:
//!
//! - the manager's deny-only list names it (`buzz_sdk::sharing::deny_list`,
//!   decision D10: no list admits, a list requires the manager key, a failed
//!   read refuses); or
//! - the owner's enabled `30180` grant shares it in the event's channel, which
//!   covers an agent that the owner shares but runs outside the manager.
//!
//! `--siblings-without-deny-list` skips only the list read; the grant check
//! still runs.
//!
//! A return answers a handoff this agent sent and starts no new task, so a
//! sender that this check would refuse is still admitted for it. Siblings the
//! list and grant admit never reach this path or the claim store. The
//! `buzz-completion` tag alone proves nothing: a return is admitted only when
//! its `buzz-parent` is a handoff that this agent signed, that `p`-tags the
//! sender and that carries the same task, as one strong read by id shows. As
//! in the manager's journal, each handoff admits one return, within the
//! handoff's lifetime (`buzz_sdk::sharing::budget::LIFETIME_SECONDS`): the
//! first proven return to be queued. The check yields a [`PendingReturn`]; the
//! listener claims it ([`DenyOnly::claim`]) where the event is queued, after
//! every filter that could still drop it, so a dropped return can be resent.
//! The claim, keyed by handoff id in a durable store ([`Returns`]), holds
//! across a restart and across every harness of the agent under the same home
//! directory, whatever date the sender puts on a later return. A Sandbox
//! checkpoint carries the store. A store missing at startup is complete only
//! from then: a return to an earlier handoff is refused as unchecked, never
//! admitted twice. Each claim records its attempt's token, so a write that
//! reports a failure is resolved by reading the store back: dispatched if the
//! claim is this attempt's, refused with nothing claimed otherwise. A crash
//! after the claim and before dispatch loses that return rather than replay
//! it. See `voltage/paseo-public-workspaces.md`, Decision 4 step 1.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_sdk::kind::KIND_AGENT_CHANNEL_GRANT;
use buzz_sdk::sharing::budget::LIFETIME_SECONDS;
use buzz_sdk::sharing::{deny_list, task, Grant};
use nostr::{Event, PublicKey};
use serde_json::Value;
use uuid::Uuid;

use crate::relay::{RelayError, RestClient};

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound on remembered (sender, thread) notices; evicts oldest entries FIFO when full.
const NOTICE_BOUND: usize = 4096;

/// Bounded FIFO deduplication ring for `(sender, thread/kind)` notices so
/// reaching capacity evicts only the oldest entry instead of wiping all recent
/// notices at once.
struct RecentNotices {
    cap: usize,
    order: VecDeque<(String, String)>,
    seen: HashSet<(String, String)>,
}

impl RecentNotices {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            seen: HashSet::new(),
        }
    }

    fn insert(&mut self, key: (String, String)) -> bool {
        if !self.seen.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        true
    }
}

/// Typed failure causes for strong relay queries in the deny-only check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueryError {
    TimedOut,
    Transport,
    MalformedResponse,
}

/// Typed failure when initializing the durable handoff-return store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReturnStoreUnavailable;

/// Why a sibling was refused, phrased for the thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The sibling is deny-only: listed, or shared in this channel.
    Shared,
    /// The list or the grant could not be checked.
    Unchecked,
    /// A return to a handoff whose earlier return this harness cannot rule
    /// out: the handoff predates a restore or a lost claim store. Links the
    /// handoff when its channel is known.
    UnknownOutcome { handoff: Option<String> },
}

impl Refusal {
    /// The visible refusal text for `agent`.
    pub(crate) fn text(&self, agent: &PublicKey) -> String {
        match self {
            Self::Shared => format!(
                "I don't take work from {}: it is shared, so non-owners can steer it.",
                agent.to_hex()
            ),
            Self::Unchecked => format!(
                "I can't check whether {} is shared, so I don't take work from it.",
                agent.to_hex()
            ),
            Self::UnknownOutcome { handoff } => format!(
                "Return outcome unknown: I can't tell whether I already took a return from {} to my handoff{}. This session was restored or lost its record of returns, so I am not acting on this one. If the work still needs doing, my owner can hand it off again.",
                agent.to_hex(),
                handoff
                    .as_ref()
                    .map(|link| format!(" {link}"))
                    .unwrap_or_default()
            ),
        }
    }

    /// The notice kind: each kind is posted once per sender and thread.
    fn kind(&self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Unchecked => "unchecked",
            Self::UnknownOutcome { .. } => "unknown-outcome",
        }
    }
}

#[cfg(test)]
impl Returns {
    /// `agent`'s store under `home`, created complete since long ago, as on
    /// a harness that has run since before every handoff in a test.
    pub(crate) fn for_test(home: &Path, agent: &PublicKey) -> Self {
        let store = Self::at(Self::path_in(home, agent)).with_clock(|| 1);
        store.start(None).unwrap();
        Self::at(store.path)
    }

    pub(crate) fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub(crate) fn with_sync(mut self, sync: fn(&Path) -> std::io::Result<()>) -> Self {
        self.sync = sync;
        self
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// The restore whose snapshot may predate claims, from the launch's restore
/// key and its source (`BUZZ_CHECKPOINT_RESTORE_KEY`,
/// `BUZZ_CHECKPOINT_RESTORE_SOURCE`). Only a confirmed final save, the
/// previous session's `receipt` or `quarantine` workspace taken after its
/// listener stopped, holds every claim; any other source, or none, may be
/// stale. `None`: no restore, or a final one.
pub(crate) fn stale_restore<'a>(key: Option<&'a str>, source: Option<&str>) -> Option<&'a str> {
    let key = key.filter(|key| !key.is_empty())?;
    match source {
        Some("receipt" | "quarantine") => None,
        _ => Some(key),
    }
}

/// The outcome of the sibling check for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Check {
    /// Not deny-only here: admitted as any sibling message.
    Admit,
    /// A deny-only sender's proven return to a handoff this agent sent it.
    /// It still needs the handoff's one claim, taken where it is queued
    /// ([`DenyOnly::claim`]).
    Return(PendingReturn),
    /// Refused, with the visible reason.
    Refuse(Refusal),
}

/// The handoff a deny-only sender's return answers, not yet claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingReturn {
    handoff: nostr::EventId,
    sent: u64,
    expires: u64,
    /// The sender's refusal, for a return that is no longer one when claimed.
    refusal: Refusal,
    /// The handoff's `buzz://` link, when its channel is known.
    link: Option<String>,
}

/// The outcome of claiming a pending return where it is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Claim {
    /// This attempt holds the handoff's one claim: dispatch the return.
    Dispatch,
    /// The handoff was already claimed: drop the event quietly.
    Drop,
    /// Refused, with the visible reason. Nothing was claimed for this event.
    Refuse(Refusal),
}

/// The deny-only sibling check and its notice bookkeeping.
pub(crate) struct DenyOnly {
    manager: Option<PublicKey>,
    without_list: bool,
    notified: Mutex<RecentNotices>,
    /// The durable store of claimed handoffs, each kept until its handoff
    /// expires. `None` when it could not be opened: every return is then
    /// refused as unchecked.
    returns: Option<Returns>,
}

/// The durable handoff-return claim store, with the clock it reads under its
/// lock and the directory sync after each write.
#[derive(Clone)]
pub(crate) struct Returns {
    path: PathBuf,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    sync: fn(&Path) -> std::io::Result<()>,
}

impl Returns {
    /// The store at `path`, with the real clock and directory sync.
    pub(crate) fn at(path: PathBuf) -> Self {
        Self {
            path,
            clock: Arc::new(|| nostr::Timestamp::now().as_secs()),
            sync: crate::sharing::sync_directory,
        }
    }

    /// Open `agent`'s store under `home`, at
    /// `<home>/.buzz/handoff-returns/<agent hex>.json`, whatever the working
    /// directory. Every harness of the agent under that home shares it, and
    /// the Sandbox checkpoint carries it. A store that does not exist yet is
    /// created complete from now. `restored` is a restore whose snapshot may
    /// predate a lost session's claims ([`stale_restore`]): the first start
    /// after it keeps the snapshot's claims but treats every unclaimed earlier
    /// handoff as unknown. `None` when the store cannot be opened.
    pub(crate) fn open(
        home: Option<&Path>,
        agent: &PublicKey,
        restored: Option<&str>,
    ) -> Option<Self> {
        let Some(home) = home.filter(|home| home.is_absolute()) else {
            tracing::warn!("no absolute home directory; refusing every handoff return");
            return None;
        };
        let store = Self::at(Self::path_in(home, agent));
        store.start(restored).ok().map(|()| store)
    }

    /// Where `agent`'s store lives under `home`.
    fn path_in(home: &Path, agent: &PublicKey) -> PathBuf {
        home.join(".buzz/handoff-returns")
            .join(format!("{}.json", agent.to_hex()))
    }

    /// Create the store if it is missing, complete from now, and adopt a
    /// restore.
    fn start(&self, restored: Option<&str>) -> Result<(), ReturnStoreUnavailable> {
        let clock = self.clock.clone();
        crate::sharing::open_returns(&self.path, restored, move || clock(), self.sync).map_err(
            |_| {
                tracing::warn!("handoff return store unavailable; refusing every handoff return");
                ReturnStoreUnavailable
            },
        )
    }
}

impl DenyOnly {
    /// `manager` is the key whose list counts (`--deny-list-manager`, or the
    /// sharing manager of a managed session). `without_list` is the explicit
    /// `--siblings-without-deny-list` override. `returns` is the claim store
    /// that every harness of this agent shares ([`Returns::open`]).
    pub(crate) fn new(
        manager: Option<PublicKey>,
        without_list: bool,
        returns: Option<Returns>,
    ) -> Self {
        if without_list {
            tracing::warn!(
                "--siblings-without-deny-list: admitting same-owner siblings without reading the deny-only list; a sibling shared in the event's channel is still refused"
            );
        }
        Self {
            manager,
            without_list,
            notified: Mutex::new(RecentNotices::new(NOTICE_BOUND)),
            returns,
        }
    }

    /// Check `event`, admitted for `sibling`, a proven sibling of `owner`,
    /// as received by this agent, `me`.
    pub(crate) async fn check(
        &self,
        me: &PublicKey,
        owner: &PublicKey,
        sibling: &PublicKey,
        event: &Event,
        rest: &RestClient,
    ) -> Check {
        let now = nostr::Timestamp::now().as_secs();
        self.check_with(me, owner, sibling, event, now, |filter| query(rest, filter))
            .await
    }

    async fn check_with<F, Fut>(
        &self,
        me: &PublicKey,
        owner: &PublicKey,
        sibling: &PublicKey,
        event: &Event,
        now: u64,
        mut query: F,
    ) -> Check
    where
        F: FnMut(Value) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Event>, QueryError>>,
    {
        let sibling = *sibling;
        let refusal = match self.verdict(owner, &sibling, event, &mut query).await {
            None => return Check::Admit,
            Some(refusal) => refusal,
        };
        // Only a sender that would be refused needs a proven return.
        match returns_own_handoff(me, &sibling, event, now, &mut query).await {
            Ok(Some(handoff)) => Check::Return(PendingReturn {
                handoff: handoff.id,
                sent: handoff.created_at.as_secs(),
                expires: expires(&handoff),
                refusal,
                link: channel_of(&handoff).map(|channel| {
                    format!(
                        "buzz://message?channel={channel}&id={}",
                        handoff.id.to_hex()
                    )
                }),
            }),
            Ok(None) => Check::Refuse(refusal),
            Err(err) => {
                tracing::warn!(sibling = %sibling, ?err, "return parent read failed; refusing it as unchecked");
                Check::Refuse(Refusal::Unchecked)
            }
        }
    }

    /// The list and grant verdict for `sibling`: `None` admits it.
    async fn verdict<F, Fut>(
        &self,
        owner: &PublicKey,
        sibling: &PublicKey,
        event: &Event,
        query: &mut F,
    ) -> Option<Refusal>
    where
        F: FnMut(Value) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Event>, QueryError>>,
    {
        let sibling = *sibling;
        if !self.without_list {
            let verdict =
                deny_list::lookup(&mut *query, owner, &sibling, self.manager.as_ref()).await;
            match verdict {
                deny_list::Verdict::NoList | deny_list::Verdict::NotListed => {}
                deny_list::Verdict::Refuse(deny_list::Refusal::Listed) => {
                    return Some(Refusal::Shared)
                }
                deny_list::Verdict::Refuse(reason) => {
                    tracing::warn!(sibling = %sibling, ?reason, "deny-only list unavailable; refusing sibling");
                    return Some(Refusal::Unchecked);
                }
            }
        }
        let channel = match event_channel(event) {
            EventChannel::None => return None,
            EventChannel::Single(channel) => channel,
            EventChannel::Ambiguous => {
                tracing::warn!(
                    sibling = %sibling,
                    "event carries ambiguous or malformed h tags; failing closed"
                );
                return Some(Refusal::Unchecked);
            }
        };
        let filter = serde_json::json!({
            "kinds": [KIND_AGENT_CHANNEL_GRANT],
            "authors": [owner.to_hex()],
            "#d": [Grant::coordinate(sibling, channel)],
            "#h": [channel.to_string()],
            "limit": 1,
        });
        let Ok(heads) = query(filter).await else {
            tracing::warn!(sibling = %sibling, "sharing grant read failed; refusing sibling");
            return Some(Refusal::Unchecked);
        };
        let shared =
            heads
                .iter()
                .filter(|head| head.pubkey == *owner)
                .any(|head| match Grant::parse(head) {
                    Ok(grant) => {
                        grant.agent == sibling && grant.channel == channel && grant.enabled
                    }
                    // A well-signed head at this coordinate that this reader cannot
                    // parse (a newer version) may share the agent: fail closed.
                    // Admission still denies it.
                    Err(_) => {
                        head.verify().is_ok()
                            && head.kind.as_u16() as u32 == KIND_AGENT_CHANNEL_GRANT
                    }
                });
        shared.then_some(Refusal::Shared)
    }

    /// Claim the handoff `pending` for `event`, its return, where it is
    /// queued: after every filter that could still drop it, and only when the
    /// queue will accept it. The store records this attempt's own token. When
    /// the write reports a failure, the store is read back: if this attempt's
    /// token holds the claim it was published, so the return is dispatched;
    /// otherwise nothing was claimed for it and a resend stays admissible. A
    /// handoff already claimed drops the event quietly. A handoff expired by
    /// the time the store is locked refuses the sender as the check would; one
    /// that predates the store refuses as unchecked.
    pub(crate) async fn claim(&self, pending: &PendingReturn, event: &Event) -> Claim {
        use crate::sharing::ReturnClaim;
        let sender = event.pubkey;
        let Some(store) = self.returns.clone() else {
            tracing::warn!(%sender, "no handoff return store; refusing the return");
            return Claim::Refuse(Refusal::Unchecked);
        };
        let token = format!("{}/{}", event.id, uuid::Uuid::new_v4());
        let (key, sent, expiry) = (pending.handoff.to_hex(), pending.sent, pending.expires);
        let attempt = {
            let (store, key, token) = (store.clone(), key.clone(), token.clone());
            tokio::task::spawn_blocking(move || {
                let clock = store.clock.clone();
                crate::sharing::claim_return(
                    &store.path,
                    &key,
                    &token,
                    sent,
                    expiry,
                    move || clock(),
                    store.sync,
                )
            })
            .await
        };
        let (handoff, event) = (pending.handoff, event.id);
        let claimed = match attempt {
            Ok(Ok(claimed)) => claimed,
            _ => {
                // The outcome is unknown: read back who holds the claim.
                let holder = tokio::task::spawn_blocking(move || {
                    let clock = store.clock.clone();
                    crate::sharing::claim_holder(&store.path, &key, move || clock(), store.sync)
                })
                .await;
                if matches!(&holder, Ok(Ok(Some(holder))) if *holder == token) {
                    tracing::warn!(%sender, %handoff, %event, "handoff return claim reported a failure after it was published; dispatching");
                    ReturnClaim::Claimed
                } else {
                    tracing::warn!(%sender, %handoff, "handoff return claim failed; refusing the return");
                    return Claim::Refuse(Refusal::Unchecked);
                }
            }
        };
        match claimed {
            ReturnClaim::Claimed => {
                tracing::info!(%sender, %handoff, %event, "claimed the handoff's one return; a crash before dispatch loses it");
                Claim::Dispatch
            }
            ReturnClaim::Duplicate => {
                tracing::info!(%sender, %handoff, %event, "handoff already returned; dropping this return");
                Claim::Drop
            }
            ReturnClaim::Expired => {
                tracing::warn!(%sender, %handoff, "return to an expired handoff; refusing the sender");
                Claim::Refuse(pending.refusal.clone())
            }
            ReturnClaim::Unknown => {
                tracing::warn!(%sender, %handoff, "handoff predates this harness's restore or return store; return outcome unknown");
                Claim::Refuse(Refusal::UnknownOutcome {
                    handoff: pending.link.clone(),
                })
            }
        }
    }

    /// Whether to post `refusal` for this sender and thread: once for each
    /// kind of refusal.
    pub(crate) fn first_notice(&self, sender: &PublicKey, thread: &str, refusal: &Refusal) -> bool {
        let mut notified = self
            .notified
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        notified.insert((sender.to_hex(), format!("{thread}/{}", refusal.kind())))
    }
}

/// The handoff that `event` returns, when `event` is `sender`'s return to
/// a handoff that `me` sent it: a well-formed `buzz-completion` whose
/// `buzz-parent` is a handoff (not itself a completion) signed by `me` that
/// `p`-tags `sender`. The return must [`answers`] the handoff, and the
/// handoff must be younger than [`LIFETIME_SECONDS`]. A made-up parent is
/// not a return; `Err` means the parent could not be read, so the event is
/// neither admitted nor checked as a new task.
async fn returns_own_handoff<F, Fut>(
    me: &PublicKey,
    sender: &PublicKey,
    event: &Event,
    now: u64,
    query: &mut F,
) -> Result<Option<Event>, QueryError>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, QueryError>>,
{
    if !matches!(task::completion(event), Ok(Some(_))) {
        return Ok(None);
    }
    let Ok(Some(claimed)) = task::origin(event) else {
        return Ok(None);
    };
    let filter = serde_json::json!({"ids": [claimed.parent.to_hex()], "limit": 1});
    let parents = query(filter).await?;
    let hex = sender.to_hex();
    let Some(handoff) = parents.into_iter().find(|parent| {
        parent.id == claimed.parent
            && parent.pubkey == *me
            && parent.verify().is_ok()
            && !has_tag(parent, "buzz-completion")
            && parent.tags.iter().any(|tag| {
                tag.as_slice().first().map(String::as_str) == Some("p")
                    && tag.as_slice().get(1) == Some(&hex)
            })
    }) else {
        return Ok(None);
    };
    if now >= expires(&handoff) {
        tracing::warn!(sender = %sender, "return to an expired handoff; checking it as a new task");
        return Ok(None);
    }
    Ok(answers(event, &handoff, me, sender).then_some(handoff))
}

/// When `handoff` stops admitting a return.
fn expires(handoff: &Event) -> u64 {
    handoff
        .created_at
        .as_secs()
        .saturating_add(LIFETIME_SECONDS)
}

/// Whether `candidate` is a well-formed return from `sender` to `handoff`,
/// as `task::complete` builds it: a kind 9 or 40002 message signed by
/// `sender` that mentions `me` once, a `buzz-completion` with the handoff's
/// task and the handoff as its parent, a reply to the handoff in the
/// handoff's channel and thread, and dated within the handoff's lifetime.
fn answers(candidate: &Event, handoff: &Event, me: &PublicKey, sender: &PublicKey) -> bool {
    let (Ok(Some(sent)), Ok(Some(claimed))) = (task::origin(handoff), task::origin(candidate))
    else {
        return false;
    };
    // `scope` checks the kind, the signature and the single mention of `me`.
    let (Ok(thread), Ok(asked)) = (
        task::scope(candidate, *me, u64::MAX),
        task::scope(handoff, *sender, u64::MAX),
    ) else {
        return false;
    };
    let at = candidate.created_at.as_secs();
    let id = handoff.id.to_hex();
    candidate.pubkey == *sender
        && candidate.verify().is_ok()
        && matches!(task::completion(candidate), Ok(Some(_)))
        && claimed.parent == handoff.id
        && claimed.request == sent.request
        && claimed.agent == sent.agent
        && candidate.tags.iter().any(|tag| {
            let tag = tag.as_slice();
            tag.first().map(String::as_str) == Some("e")
                && tag.get(1) == Some(&id)
                && tag.get(3).map(String::as_str) == Some("reply")
        })
        && thread == asked
        && handoff.created_at.as_secs() <= at
        && at < expires(handoff)
}

/// Whether `event` carries any tag named `name`, well-formed or not.
fn has_tag(event: &Event, name: &str) -> bool {
    event
        .tags
        .iter()
        .any(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
}

/// Result of inspecting an event's `h` tags without conflating "no channel tag"
/// (e.g. a DM) with "multiple or malformed channel tags" (which must fail closed).
enum EventChannel {
    None,
    Single(Uuid),
    Ambiguous,
}

fn event_channel(event: &Event) -> EventChannel {
    let mut h_tags = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("h"));
    let Some(first) = h_tags.next() else {
        return EventChannel::None;
    };
    if h_tags.next().is_some() {
        return EventChannel::Ambiguous;
    }
    match first
        .as_slice()
        .get(1)
        .and_then(|v| Uuid::parse_str(v).ok())
    {
        Some(channel) => EventChannel::Single(channel),
        None => EventChannel::Ambiguous,
    }
}

/// The event's NIP-29 channel, from its single `h` tag.
fn channel_of(event: &Event) -> Option<Uuid> {
    match event_channel(event) {
        EventChannel::Single(channel) => Some(channel),
        EventChannel::None | EventChannel::Ambiguous => None,
    }
}

/// Strong read, so a lagging replica cannot hide an agent the manager just
/// listed or a grant the owner just enabled.
async fn query(rest: &RestClient, mut filter: Value) -> Result<Vec<Event>, QueryError> {
    filter["consistency"] = "strong".into();
    let response = tokio::time::timeout(QUERY_TIMEOUT, rest.query_raw(&[filter]))
        .await
        .map_err(|_| QueryError::TimedOut)?
        .map_err(|err| match err {
            RelayError::Json(_) => QueryError::MalformedResponse,
            RelayError::Timeout => QueryError::TimedOut,
            _ => QueryError::Transport,
        })?;
    let events = match response {
        Value::Array(arr) => arr,
        _ => return Err(QueryError::MalformedResponse),
    };
    events
        .into_iter()
        .map(|v| serde_json::from_value(v).map_err(|_| QueryError::MalformedResponse))
        .collect()
}

#[cfg(test)]
#[path = "deny_only_tests.rs"]
mod tests;
