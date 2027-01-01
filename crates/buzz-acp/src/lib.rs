#![deny(unsafe_code)]

mod git;
#[cfg(all(test, unix))]
mod git_runtime_tests;
mod mcp_env;

mod account_limit;
mod acp;
mod activity;
mod checkpoint;
mod coder;
mod config;
mod deny_only;
mod edit_routing;
mod engram_fetch;
mod filter;
mod gateway;
mod isolated_execution;
mod job_env;
#[cfg(unix)]
mod job_events;
mod job_notifications;
mod observer;
mod persona_review;
mod pool;
mod pool_lifecycle;
mod progress;
mod prompt_framing;
mod prompt_project;
/// Event queue and linear in-flight batch lifecycle.
pub mod queue;
mod recovery_wake;
mod relay;
mod run_task;
mod runtime;
mod shared_memory_fetch;
/// Shared channel task admission through the existing encrypted control plane.
pub mod sharing;
mod thread_control;
use runtime::{AgentRuntime, PoolStartup, SessionMode};
mod scope;
mod setup_mode;
mod transcript;
mod usage;

pub use usage::TurnUsage;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use acp::{AcpClient, EnvVar, McpServer};
use anyhow::{ensure, Context, Result};
use buzz_core::kind::{
    KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION, KIND_STREAM_MESSAGE,
};
#[cfg(test)]
use buzz_core::observer::encrypt_observer_payload;
use buzz_core::observer::{
    decrypt_observer_payload, OBSERVER_FRAME_TELEMETRY, OBSERVER_MAX_PLAINTEXT_LEN,
};
use clap::Parser;
use config::{
    AuthAgentArgs, AuthMethodsArgs, AuthenticateArgs, Config, DedupMode, ModelsArgs,
    MultipleEventHandling, RespondTo, SubscribeMode,
};
use filter::SubscriptionRule;
use futures_util::FutureExt;
use nostr::{PublicKey, ToBech32};
use pool::{
    AgentPool, ControlSignal, IdleSwitchResult, OwnedAgent, PromptContext, PromptOutcome,
    PromptResult, PromptSource, SessionState, TimeoutKind,
};
use pool_lifecycle::PoolLifecycle;
use queue::{CancelReason, EventQueue, FlushBatch, QueuedEvent, ThreadTags};
use relay::{HarnessRelay, RelayEventPublisher};
use tokio::sync::{mpsc, watch};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

/// Check if argv[1] matches a subcommand name, before any clap parsing.
///
/// This avoids clap rejecting harness flags (like `--private-key`) that aren't
/// declared on the subcommand's `Parser`. The `models` path has its own
/// dedicated parser; the default path uses the existing `CliArgs`.
///
/// **Constraint**: subcommand must be argv[1] — flags before the subcommand
/// name (e.g., `buzz-acp --verbose models`) are not supported.
fn is_subcommand(name: &str) -> bool {
    std::env::args().nth(1).map(|a| a == name).unwrap_or(false)
}

/// Timeout for lightweight helper subcommands (spawn + initialize + model/method probes).
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout for `buzz-acp authenticate`. Browser-based vendor auth can require
/// human interaction, so it must not share the short probe timeout.
const AUTHENTICATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Resolve the process working directory for ACP session metadata and prompts.
///
/// `std::env::current_dir()` returns an absolute path on every supported
/// platform. Keep the explicit invariant check so a future source cannot
/// silently introduce a relative path, and surface resolution failures instead
/// of substituting a misleading Unix-specific fallback.
fn current_working_directory() -> Result<String> {
    let cwd = std::env::current_dir().context("failed to resolve current working directory")?;
    ensure!(
        cwd.is_absolute(),
        "current working directory is not absolute: {}",
        cwd.display()
    );
    Ok(cwd.to_string_lossy().into_owned())
}

/// Publish a kind:20001 presence update event via the WebSocket connection.
///
/// The HTTP bridge rejects presence (kind:20001); typing (kind:20002) is the
/// only ephemeral kind it accepts. Presence updates must use the WS path.
///
/// Content is a bare status string (`"online"`, `"away"`, `"offline"`) matching
/// the desktop client's format. The relay stores this in Redis and synthesizes
/// it back on presence queries.
async fn publish_presence(
    publisher: &relay::RelayEventPublisher,
    keys: &nostr::Keys,
    status: &str,
) -> Result<(), relay::RelayError> {
    use buzz_core::kind::KIND_PRESENCE_UPDATE;
    use nostr::{EventBuilder, Kind};

    let event = EventBuilder::new(Kind::Custom(KIND_PRESENCE_UPDATE as u16), status)
        .tags([])
        .sign_with_keys(keys)
        .map_err(|e| relay::RelayError::Http(format!("presence sign error: {e}")))?;
    if status == "offline" {
        publisher.publish_offline(event).await
    } else {
        publisher.publish_event(event).await
    }
}

fn emit_runtime_lifecycle(
    observer: Option<&observer::ObserverHandle>,
    start_nonce: &str,
    pubkey: &str,
    relay_url: &str,
    lifecycle: &str,
    error: Option<&str>,
) {
    if let Some(observer) = observer {
        observer.emit(
            "managed_agent_runtime_lifecycle",
            None,
            &observer::ObserverContext::default(),
            serde_json::json!({
                "pubkey": pubkey,
                "relayUrl": relay_url,
                "startNonce": start_nonce,
                "lifecycle": lifecycle,
                "error": error,
            }),
        );
    }
}

/// Resolve the agent's owner pubkey at startup.
///
/// Priority:
/// 1. `BUZZ_AUTH_TAG` env var — NIP-OA attestation signed by the owner.
///    Verified against the agent's own pubkey to extract the owner pubkey.
/// 2. `--agent-owner` CLI flag / `BUZZ_ACP_AGENT_OWNER` env var.
fn resolve_agent_owner(config: &Config) -> Option<String> {
    // Try BUZZ_AUTH_TAG first (NIP-OA attestation).
    if let Ok(auth_tag) = std::env::var("BUZZ_AUTH_TAG") {
        if !auth_tag.is_empty() {
            let agent_pk = config.keys.public_key();
            match buzz_sdk::nip_oa::verify_auth_tag(&auth_tag, &agent_pk) {
                Ok(owner_pk) => {
                    let owner_hex = owner_pk.to_hex().to_ascii_lowercase();
                    tracing::info!("owner resolved from BUZZ_AUTH_TAG: {owner_hex}");
                    return Some(owner_hex);
                }
                Err(e) => {
                    tracing::warn!("BUZZ_AUTH_TAG verification failed: {e} — falling back");
                }
            }
        }
    }

    // Fall back to --agent-owner config.
    config.agent_owner.clone()
}

/// Base delay before re-consulting the relay about an author whose last
/// sibling lookup was [`SiblingVerdict::Indeterminate`]. Doubles per
/// consecutive indeterminate result up to [`SIBLING_RETRY_MAX`].
///
/// The lookup awaits inline in the sole inbound-event loop (2s timeout), so an
/// unthrottled retry-per-event under a persistent `/query` outage would let a
/// chatty sibling stall ingress for the owner too. With this backoff a dead
/// relay costs at most one inline lookup per author per minute.
const SIBLING_RETRY_BASE: Duration = Duration::from_secs(5);
/// Ceiling for the indeterminate-lookup retry backoff.
const SIBLING_RETRY_MAX: Duration = Duration::from_secs(60);

/// One author's entry in the sibling cache.
#[derive(Debug, Clone, Copy)]
enum SiblingEntry {
    /// Relay-proven verdict; immutable for the process lifetime.
    Proven(bool),
    /// Last lookup was indeterminate: denied without a relay call until
    /// `retry_at`. `failures` counts consecutive indeterminate results and
    /// drives the exponential backoff.
    Indeterminate {
        retry_at: std::time::Instant,
        failures: u32,
    },
}

/// What the cache can say about an author before any relay call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SiblingCacheState {
    /// Relay-proven verdict.
    Proven(bool),
    /// An indeterminate verdict is still inside its retry deadline: deny
    /// this event without consulting the relay.
    Throttled,
    /// Never seen, or the retry deadline has passed: consult the relay.
    Unknown,
}

/// Cache for the agent's owner pubkey.
///
/// Owner is now provided via `--agent-owner` config flag (no REST lookup).
/// Cache for the agent's owner pubkey + sibling lookups.
///
/// Siblings are other agents whose NIP-OA auth tag proves the same owner.
/// Only *proven* verdicts are cached for the process lifetime (attestations
/// are immutable). A lookup that failed because the relay was unreachable is
/// [`SiblingVerdict::Indeterminate`]: it is remembered only as a bounded retry
/// deadline ([`SiblingEntry::Indeterminate`]) — never as a verdict — so one
/// relay blip cannot make this agent ignore a same-owner sibling until
/// restart, and a persistent outage cannot turn every sibling event into an
/// inline relay round-trip.
struct OwnerCache {
    pubkey: Option<String>,
    siblings: std::sync::Mutex<HashMap<String, SiblingEntry>>,
    retry_base: Duration,
    retry_max: Duration,
}

impl OwnerCache {
    fn new(initial: Option<String>) -> Self {
        Self::with_retry_backoff(initial, SIBLING_RETRY_BASE, SIBLING_RETRY_MAX)
    }

    /// Construct with an explicit indeterminate-retry backoff (tests shorten it).
    fn with_retry_backoff(
        initial: Option<String>,
        retry_base: Duration,
        retry_max: Duration,
    ) -> Self {
        Self {
            pubkey: initial,
            siblings: std::sync::Mutex::new(HashMap::new()),
            retry_base,
            retry_max,
        }
    }

    /// Return the cached owner pubkey.
    fn get(&self) -> Option<&str> {
        self.pubkey.as_deref()
    }

    /// What is known about `author` right now, without touching the relay.
    fn sibling_state(&self, author: &str) -> SiblingCacheState {
        let Ok(map) = self.siblings.lock() else {
            return SiblingCacheState::Unknown;
        };
        match map.get(author) {
            None => SiblingCacheState::Unknown,
            Some(SiblingEntry::Proven(is_sibling)) => SiblingCacheState::Proven(*is_sibling),
            Some(SiblingEntry::Indeterminate { retry_at, .. }) => {
                if std::time::Instant::now() < *retry_at {
                    SiblingCacheState::Throttled
                } else {
                    SiblingCacheState::Unknown
                }
            }
        }
    }

    /// The relay-proven verdict for `author`, if one has been cached.
    #[cfg(test)]
    fn proven_verdict(&self, author: &str) -> Option<bool> {
        match self.sibling_state(author) {
            SiblingCacheState::Proven(is_sibling) => Some(is_sibling),
            _ => None,
        }
    }

    /// Cache a proven sibling verdict.
    fn cache_sibling(&self, author: String, is_sibling: bool) {
        self.insert(author, SiblingEntry::Proven(is_sibling));
    }

    /// Record an indeterminate lookup for `author` and return the backoff
    /// during which further events from them are denied without a relay call.
    fn note_indeterminate(&self, author: &str) -> Duration {
        let failures = match self
            .siblings
            .lock()
            .ok()
            .and_then(|map| map.get(author).copied())
        {
            Some(SiblingEntry::Indeterminate { failures, .. }) => failures.saturating_add(1),
            _ => 1,
        };
        let backoff = self
            .retry_base
            .saturating_mul(1u32 << (failures - 1).min(16))
            .min(self.retry_max);
        self.insert(
            author.to_string(),
            SiblingEntry::Indeterminate {
                retry_at: std::time::Instant::now() + backoff,
                failures,
            },
        );
        backoff
    }

    /// Number of cached authors at the eviction threshold.
    const SIBLING_CACHE_CAP: usize = 256;

    /// Insert or replace `author`'s entry under the bounded-size policy.
    ///
    /// Replacing an author already present never evicts anything — a retry
    /// deadline being re-armed at capacity must not wipe the other entries,
    /// or a saturated cache under a `/query` outage would collapse every
    /// sibling back to a serial inline lookup per event. A previously absent
    /// author at capacity evicts exactly one entry — the space the newcomer
    /// needs: the longest-expired retry record if there is one, else an
    /// arbitrary entry. Expired records are not purged wholesale because their
    /// `failures` counter is the author's backoff tier; dropping it would
    /// restart every affected author at the base delay after its next failed
    /// lookup and multiply serial relay calls during the same outage.
    fn insert(&self, author: String, entry: SiblingEntry) {
        let Ok(mut map) = self.siblings.lock() else {
            return;
        };
        if !map.contains_key(&author) && map.len() >= Self::SIBLING_CACHE_CAP {
            let now = std::time::Instant::now();
            let victim = map
                .iter()
                .filter_map(|(cached, existing)| match existing {
                    SiblingEntry::Indeterminate { retry_at, .. } if *retry_at <= now => {
                        Some((cached, *retry_at))
                    }
                    _ => None,
                })
                .min_by_key(|(_, retry_at)| *retry_at)
                .map(|(cached, _)| cached.clone())
                .or_else(|| map.keys().next().cloned());
            if let Some(victim) = victim {
                map.remove(&victim);
            }
        }
        map.insert(author, entry);
    }

    /// Number of authors currently cached (proven or throttled).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.siblings.lock().map(|map| map.len()).unwrap_or(0)
    }
}

/// Outcome of one sibling profile verification attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SiblingVerdict {
    /// kind:0 fetched and its NIP-OA auth tag cryptographically proves the
    /// same owner.
    Sibling,
    /// The relay returned the author's profile and it does not prove the
    /// same owner.
    NotSibling,
    /// Nothing was attested either way: the relay could not be consulted
    /// (timeout, network, or HTTP error), answered with a malformed body, or
    /// has no kind:0 for the author yet — a sibling's profile may simply not
    /// have been published or replicated, so its absence is not a verdict.
    Indeterminate,
}

/// Check if `author` is the owner OR a sibling (same owner via NIP-OA).
///
/// For unknown authors, queries their kind:0 profile to extract the NIP-OA
/// auth tag and verify the owner matches. Only proven verdicts are cached as
/// verdicts; an [`SiblingVerdict::Indeterminate`] lookup fails closed for the
/// current event and arms a bounded retry deadline, so a transient relay
/// outage cannot poison a sibling for the process lifetime and a persistent
/// one cannot turn every sibling event into an inline relay round-trip.
async fn is_owner_or_sibling(
    author: &str,
    owner_cache: &OwnerCache,
    rest_client: &relay::RestClient,
) -> bool {
    let my_owner = match owner_cache.get() {
        Some(o) => o,
        None => return false, // no owner configured — fail closed
    };

    // Direct owner check.
    if author == my_owner {
        return true;
    }

    // Check sibling cache.
    match owner_cache.sibling_state(author) {
        SiblingCacheState::Proven(is_sibling) => return is_sibling,
        SiblingCacheState::Throttled => {
            tracing::debug!(
                author,
                "sibling check throttled after an indeterminate lookup — denying without a relay query"
            );
            return false;
        }
        SiblingCacheState::Unknown => {}
    }

    // Query the author's kind:0 profile to check for NIP-OA auth tag.
    match check_sibling_via_profile(author, my_owner, rest_client).await {
        SiblingVerdict::Sibling => {
            owner_cache.cache_sibling(author.to_string(), true);
            true
        }
        SiblingVerdict::NotSibling => {
            owner_cache.cache_sibling(author.to_string(), false);
            false
        }
        SiblingVerdict::Indeterminate => {
            let backoff = owner_cache.note_indeterminate(author);
            tracing::warn!(
                author,
                retry_after_secs = backoff.as_secs(),
                "sibling check indeterminate — relay profile query failed; \
                 dropping this event without a proven verdict, retrying after backoff"
            );
            false
        }
    }
}

/// Return the workflow owner attributed by a relay-signed workflow message.
///
/// `buzz:workflow-owner` alone is not authority: any ordinary event author can
/// forge custom tags. Attribution is accepted only for a cryptographically
/// valid kind:9 event signed by the active relay's NIP-11 `self` key, with
/// exactly one canonical workflow marker and owner pubkey. The current agent
/// must also have exactly one canonical `buzz:workflow-mention` tag; legacy `p`
/// tags are deliberately ignored as author-gate authority because workflows
/// retain an owner `p` tag for mentions-feed compatibility.
fn verified_workflow_owner(
    event: &nostr::Event,
    relay_self: Option<&str>,
    agent_pubkey_hex: &str,
) -> Option<String> {
    let relay = nostr::PublicKey::from_hex(relay_self?).ok()?;
    let agent = nostr::PublicKey::from_hex(agent_pubkey_hex).ok()?;
    buzz_sdk::workflow::owner(event, relay, agent).map(|owner| owner.to_hex())
}

/// Resolve the author principal used by the inbound author gate.
fn effective_prompt_author(
    event: &nostr::Event,
    relay_self: Option<&str>,
    agent_pubkey_hex: &str,
) -> String {
    verified_workflow_owner(event, relay_self, agent_pubkey_hex)
        .unwrap_or_else(|| event.pubkey.to_hex())
}

/// Owns the verified relay signing identity for a listener's lifetime and
/// applies the inbound author gate to each event.
///
/// The relay identity is deliberately *not* a per-event parameter, and this
/// type deliberately lives in its own module with private fields so the only
/// way to obtain one is [`InboundAuthorGate::connect`], which loads the
/// identity.
///
/// Two earlier revisions of this code were mutable-with-impunity: the first
/// threaded a local `Option<String>` into every gate call, and the second kept
/// a free `evaluate_inbound_author_gate(.., relay_self, ..)` alongside the
/// method. In both cases a listener could be rewired to pass `None` — silently
/// disabling every delegated workflow wake — while all 848 tests stayed green.
/// Encapsulation, not a test, is what closes that seam: `InboundAuthorGate {
/// relay_self: None, .. }` is now a privacy error outside this module, and
/// dropping the load inside it fails the construction regressions.
mod inbound_author_gate {
    use super::{
        effective_prompt_author, is_dm_channel, is_owner_or_sibling, pool, refresh_relay_self,
        relay, OwnerCache, RespondTo,
    };
    use std::collections::HashSet;

    pub(crate) struct InboundAuthorGateDecision {
        pub(crate) effective_author: String,
        pub(crate) allowed: bool,
        pub(crate) is_dm: bool,
        /// Set when a same-owner sibling was refused as deny-only.
        pub(crate) deny_only: Option<crate::deny_only::Refusal>,
        /// A deny-only sibling's return to a handoff this agent sent it,
        /// proven by its parent and not yet claimed (see [`crate::deny_only`]).
        pub(crate) returned: Option<crate::deny_only::PendingReturn>,
    }

    /// An event that passed the complete listener author boundary.
    ///
    /// The event is moved into the gate before policy evaluation and can only
    /// be recovered through this private-field capability. Both production
    /// loops therefore have to consume the gate's verdict before they can use
    /// or publish the event; replacing the call with a raw signer or a local
    /// `allowed = true` no longer type-checks.
    pub(crate) struct AuthorizedListenerEvent {
        buzz_event: relay::BuzzEvent,
        effective_author: String,
        returned: Option<crate::deny_only::PendingReturn>,
    }

    impl AuthorizedListenerEvent {
        pub(crate) fn into_parts(self) -> (relay::BuzzEvent, String) {
            (self.buzz_event, self.effective_author)
        }

        /// Whether the gate proved this a sibling's return to a handoff
        /// this agent sent: queue it as a return, not as a new task.
        #[cfg(test)]
        pub(crate) fn is_return(&self) -> bool {
            self.returned.is_some()
        }

        /// The proven return's handoff, still to be claimed where it is queued.
        pub(crate) fn pending_return(&self) -> Option<crate::deny_only::PendingReturn> {
            self.returned.clone()
        }
    }

    /// Apply the configured raw-author policy after trusted workflow attribution.
    ///
    /// This stays private to the gate module so neither listener can bypass
    /// workflow attribution by calling the raw-signer policy directly.
    async fn author_allowed(
        respond_to: &RespondTo,
        allowlist: &HashSet<String>,
        author: &str,
        is_dm: bool,
        owner_cache: &OwnerCache,
        rest_client: &relay::RestClient,
    ) -> bool {
        // Strict owner mode applies identically in DMs and channels.
        if matches!(respond_to, RespondTo::Owner) {
            return owner_cache.get().is_some_and(|owner| owner == author);
        }
        if is_dm {
            return match respond_to {
                RespondTo::Nobody => false,
                _ => is_owner_or_sibling(author, owner_cache, rest_client).await,
            };
        }
        match respond_to {
            RespondTo::Anyone => true,
            RespondTo::Nobody | RespondTo::Owner => false,
            RespondTo::OwnerOnly => is_owner_or_sibling(author, owner_cache, rest_client).await,
            RespondTo::Allowlist => {
                allowlist.contains(author)
                    || is_owner_or_sibling(author, owner_cache, rest_client).await
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn test_author_allowed(
        respond_to: &RespondTo,
        allowlist: &HashSet<String>,
        author: &str,
        is_dm: bool,
        owner_cache: &OwnerCache,
        rest_client: &relay::RestClient,
    ) -> bool {
        author_allowed(
            respond_to,
            allowlist,
            author,
            is_dm,
            owner_cache,
            rest_client,
        )
        .await
    }

    pub(crate) struct InboundAuthorGate {
        pub(super) coder_parent: Option<std::sync::Arc<crate::coder::Parent>>,
        agent_pubkey_hex: String,
        relay_self: Option<String>,
        // None means no authoritative NIP-11 result yet, including at startup.
        refreshed_generation: Option<u64>,
        sharing: Option<std::sync::Arc<crate::sharing::Client>>,
        gateways: Option<std::sync::Arc<crate::gateway::GatewayAccess>>,
        deny_only: Option<std::sync::Arc<crate::deny_only::DenyOnly>>,
    }

    pub(crate) fn refresh_needed(refreshed_generation: Option<u64>, event_generation: u64) -> bool {
        refreshed_generation.is_none_or(|generation| event_generation > generation)
    }

    impl InboundAuthorGate {
        /// Load the relay signing identity for a freshly connected listener.
        pub(crate) async fn connect(
            rest_client: &relay::RestClient,
            agent_pubkey_hex: &str,
            context: &str,
        ) -> Self {
            let (relay_self, completed) = refresh_relay_self(rest_client, None, context).await;
            Self {
                agent_pubkey_hex: agent_pubkey_hex.to_string(),
                relay_self,
                coder_parent: None,
                refreshed_generation: completed.then_some(0),
                sharing: None,
                gateways: None,
                deny_only: None,
            }
        }

        /// Whether delegated workflow attribution is currently available.
        ///
        /// Test-only: production code never branches on this.
        /// `refresh_relay_self` already logs why attribution is unavailable, and
        /// every runtime path treats a missing identity by falling back to the
        /// raw signer.
        #[cfg(test)]
        pub(crate) fn has_relay_identity(&self) -> bool {
            self.relay_self.is_some()
        }

        #[cfg(test)]
        pub(crate) fn relay_identity_for_test(&self) -> Option<&str> {
            self.relay_self.as_deref()
        }

        /// Refresh relay identity, resolve channel trust, and apply trusted
        /// workflow attribution and author policy for one listener event.
        ///
        /// Both production listeners call this exact boundary. Identity refresh
        /// cannot be omitted independently of authorization; the raw-author
        /// policy and relay identity are private to this module.
        pub(crate) async fn evaluate_listener_event(
            &mut self,
            buzz_event: &relay::BuzzEvent,
            respond_to: &RespondTo,
            allowlist: &HashSet<String>,
            owner_cache: &OwnerCache,
            channel_info: &pool::ChannelInfoResolver,
            rest_client: &relay::RestClient,
        ) -> InboundAuthorGateDecision {
            // Retry failed startup discovery on generation 0 as well as failed
            // reconnect refreshes. Only an authoritative result completes the
            // generation; transient failure retains the last verified key.
            if refresh_needed(self.refreshed_generation, buzz_event.connection_generation) {
                let (relay_self, completed) =
                    refresh_relay_self(rest_client, self.relay_self.take(), "listener").await;
                self.relay_self = relay_self;
                if completed {
                    self.refreshed_generation = Some(buzz_event.connection_generation);
                }
            }
            let is_dm = is_dm_channel(buzz_event.channel_id, channel_info).await;
            self.evaluate_with_channel_trust(
                &buzz_event.event,
                respond_to,
                allowlist,
                is_dm,
                owner_cache,
                rest_client,
            )
            .await
        }

        async fn evaluate_with_channel_trust(
            &self,
            event: &nostr::Event,
            respond_to: &RespondTo,
            allowlist: &HashSet<String>,
            is_dm: bool,
            owner_cache: &OwnerCache,
            rest_client: &relay::RestClient,
        ) -> InboundAuthorGateDecision {
            let mut effective_author = if matches!(respond_to, RespondTo::Owner) {
                event.pubkey.to_hex()
            } else {
                effective_prompt_author(event, self.relay_self.as_deref(), &self.agent_pubkey_hex)
            };
            let mut allowed = author_allowed(
                respond_to,
                allowlist,
                &effective_author,
                is_dm,
                owner_cache,
                rest_client,
            )
            .await;
            // Strict owner mode also admits a live owner-delegated gateway, in
            // channels only. A relay workflow must cryptographically prove
            // its gateway owner and signed agent/channel scope.
            if !allowed && !is_dm && matches!(respond_to, RespondTo::Owner) {
                if let Some(gateways) = &self.gateways {
                    allowed = match gateways.prompt_author(event).await {
                        Ok(Some(author)) => {
                            effective_author = author.to_hex();
                            true
                        }
                        Ok(None) => false,
                        Err(error) => {
                            tracing::warn!(
                                author = %event.pubkey,
                                "gateway check failed; refusing this event: {error}"
                            );
                            false
                        }
                    };
                }
            }
            // A same-owner sibling admitted by the gate (as a sibling, or by
            // name on the allowlist) is refused when it runs deny-only, in
            // every channel and DM. The cheap checks above run first, so only
            // same-owner agents cost a read.
            let mut deny_only = None;
            let mut returned = None;
            if allowed && matches!(respond_to, RespondTo::OwnerOnly | RespondTo::Allowlist) {
                if let (Some(check), Some(owner)) = (
                    &self.deny_only,
                    owner_cache
                        .get()
                        .filter(|owner| *owner != effective_author)
                        .and_then(|owner| nostr::PublicKey::from_hex(owner).ok()),
                ) {
                    if is_owner_or_sibling(&effective_author, owner_cache, rest_client).await {
                        if let (Ok(sibling), Ok(me)) = (
                            nostr::PublicKey::from_hex(&effective_author),
                            nostr::PublicKey::from_hex(&self.agent_pubkey_hex),
                        ) {
                            match check.check(&me, &owner, &sibling, event, rest_client).await {
                                crate::deny_only::Check::Admit => {}
                                crate::deny_only::Check::Return(pending) => {
                                    returned = Some(pending)
                                }
                                crate::deny_only::Check::Refuse(refusal) => {
                                    allowed = false;
                                    deny_only = Some(refusal);
                                }
                            }
                        }
                    }
                }
            }
            InboundAuthorGateDecision {
                effective_author,
                allowed,
                is_dm,
                deny_only,
                returned,
            }
        }

        /// Refuse deny-only same-owner siblings (Decision 4 step 1).
        pub(crate) fn enable_deny_only(
            &mut self,
            deny_only: Option<std::sync::Arc<crate::deny_only::DenyOnly>>,
        ) {
            self.deny_only = deny_only;
        }

        /// Take a proven return's handoff claim where it is queued, after
        /// every filter. True dispatches it. A duplicate is dropped quietly;
        /// a refusal posts the visible notice and claims nothing.
        pub(crate) async fn claim_return(
            &self,
            pending: &crate::deny_only::PendingReturn,
            buzz_event: &relay::BuzzEvent,
            rest_client: &relay::RestClient,
        ) -> bool {
            let Some(check) = &self.deny_only else {
                return false;
            };
            match check.claim(pending, &buzz_event.event).await {
                crate::deny_only::Claim::Dispatch => true,
                crate::deny_only::Claim::Drop => false,
                crate::deny_only::Claim::Refuse(refusal) => {
                    let sender = buzz_event.event.pubkey.to_hex();
                    self.post_deny_only_notice(buzz_event, &sender, &refusal, rest_client);
                    false
                }
            }
        }

        pub(super) fn coder_message(&self, event: &nostr::Event) -> bool {
            self.coder_parent
                .as_ref()
                .is_some_and(|parent| parent.accepts(event))
        }

        /// Admit live owner-delegated gateways in strict owner mode.
        pub(crate) fn enable_gateways(
            &mut self,
            gateways: Option<std::sync::Arc<crate::gateway::GatewayAccess>>,
        ) {
            self.gateways = gateways;
        }

        pub(crate) fn enable_sharing(
            &mut self,
            sharing: Option<std::sync::Arc<crate::sharing::Client>>,
        ) {
            self.sharing = sharing;
        }

        pub(crate) async fn authorize_shared_listener_event(
            &mut self,
            buzz_event: relay::BuzzEvent,
            respond_to: &RespondTo,
            allowlist: &HashSet<String>,
            owner_cache: &OwnerCache,
            channel_info: &pool::ChannelInfoResolver,
            rest_client: &relay::RestClient,
        ) -> Result<Option<AuthorizedListenerEvent>, crate::sharing::Error> {
            if matches!(respond_to, RespondTo::Owner) && self.coder_message(&buzz_event.event) {
                return Ok(Some(AuthorizedListenerEvent {
                    effective_author: buzz_event.event.pubkey.to_hex(),
                    buzz_event,
                    returned: None,
                }));
            }
            if self.sharing.is_none() {
                return Ok(self
                    .authorize_listener_event(
                        buzz_event,
                        respond_to,
                        allowlist,
                        owner_cache,
                        channel_info,
                        rest_client,
                    )
                    .await);
            }
            let decision = self
                .evaluate_listener_event(
                    &buzz_event,
                    respond_to,
                    allowlist,
                    owner_cache,
                    channel_info,
                    rest_client,
                )
                .await;
            if decision.allowed {
                return Ok(Some(AuthorizedListenerEvent {
                    buzz_event,
                    effective_author: decision.effective_author,
                    returned: decision.returned,
                }));
            }
            if let Some(refusal) = &decision.deny_only {
                self.post_deny_only_notice(
                    &buzz_event,
                    &decision.effective_author,
                    refusal,
                    rest_client,
                );
                return Ok(None);
            }
            if matches!(respond_to, RespondTo::Owner) && !decision.is_dm {
                if let Some(sharing) = &self.sharing {
                    if sharing.accepts(&buzz_event.event) {
                        let refusal = match sharing.authorize(&buzz_event.event).await {
                            Ok(crate::sharing::Admission::Allowed(author)) => {
                                return Ok(Some(AuthorizedListenerEvent {
                                    buzz_event,
                                    effective_author: author.to_hex(),
                                    returned: None,
                                }))
                            }
                            Ok(crate::sharing::Admission::Refused(reason)) => reason,
                            Err(error) => error.to_string(),
                        };
                        // Persist a visible refusal before handling a transient
                        // outage; never abandon the task or kill an in-flight turn.
                        sharing.refuse(&buzz_event.event, &refusal).await?;
                        return Ok(None);
                    }
                }
            }
            Ok(None)
        }

        pub(crate) async fn authorize_listener_event(
            &mut self,
            buzz_event: relay::BuzzEvent,
            respond_to: &RespondTo,
            allowlist: &HashSet<String>,
            owner_cache: &OwnerCache,
            channel_info: &pool::ChannelInfoResolver,
            rest_client: &relay::RestClient,
        ) -> Option<AuthorizedListenerEvent> {
            let decision = self
                .evaluate_listener_event(
                    &buzz_event,
                    respond_to,
                    allowlist,
                    owner_cache,
                    channel_info,
                    rest_client,
                )
                .await;
            if let Some(refusal) = &decision.deny_only {
                self.post_deny_only_notice(
                    &buzz_event,
                    &decision.effective_author,
                    refusal,
                    rest_client,
                );
                return None;
            }
            if !decision.allowed {
                // INFO, not debug: under owner-only fleets a dropped event is
                // the whole story of "the agent never answered", and the
                // default log filter hides debug.
                tracing::info!(
                    channel_id = %buzz_event.channel_id,
                    raw_author = %buzz_event.event.pubkey.to_hex(),
                    effective_author = %decision.effective_author,
                    mode = %respond_to,
                    is_dm = decision.is_dm,
                    "inbound author gate — dropping event"
                );
                return None;
            }
            Some(AuthorizedListenerEvent {
                buzz_event,
                effective_author: decision.effective_author,
                returned: decision.returned,
            })
        }

        /// Post the visible refusal once per sender and thread.
        fn post_deny_only_notice(
            &self,
            buzz_event: &relay::BuzzEvent,
            sender: &str,
            refusal: &crate::deny_only::Refusal,
            rest_client: &relay::RestClient,
        ) {
            let (Some(check), Ok(sender)) = (&self.deny_only, nostr::PublicKey::from_hex(sender))
            else {
                return;
            };
            let mut thread_tags = crate::queue::routing_thread_tags(&buzz_event.event, None);
            let thread = thread_tags
                .root_event_id
                .clone()
                .unwrap_or_else(|| buzz_event.event.id.to_hex());
            tracing::info!(
                channel_id = %buzz_event.channel_id,
                sender = %sender,
                ?refusal,
                "inbound author gate — refusing deny-only sibling"
            );
            if !check.first_notice(&sender, &thread, refusal) {
                return;
            }
            if thread_tags.root_event_id.is_none() {
                let id = buzz_event.event.id.to_hex();
                thread_tags.root_event_id = Some(id.clone());
                thread_tags.parent_event_id = Some(id);
            }
            let rest = rest_client.clone();
            let channel_id = buzz_event.channel_id;
            let content = refusal.text(&sender);
            tokio::spawn(async move {
                pool::post_failure_notice(&rest, channel_id, &thread_tags, &content).await;
            });
        }

        #[cfg(test)]
        pub(crate) async fn evaluate_for_test(
            &self,
            event: &nostr::Event,
            respond_to: &RespondTo,
            allowlist: &HashSet<String>,
            is_dm: bool,
            owner_cache: &OwnerCache,
            rest_client: &relay::RestClient,
        ) -> InboundAuthorGateDecision {
            self.evaluate_with_channel_trust(
                event,
                respond_to,
                allowlist,
                is_dm,
                owner_cache,
                rest_client,
            )
            .await
        }
    }
}

use inbound_author_gate::{AuthorizedListenerEvent, InboundAuthorGate};

struct AuthorizedNormalListenerEvent(AuthorizedListenerEvent);

struct NormalListenerIngress {
    buzz_event: relay::BuzzEvent,
    effective_author: String,
    prompt_tag: String,
    /// Original-message routing for an admitted edit; see
    /// [`NormalListenerIngress::resolve_edit_routing`].
    edit: Option<queue::ResolvedEdit>,
    /// A deny-only sibling's return to a handoff this agent sent, as the
    /// author gate proved it: claimed and queued as a return, not as a new
    /// task.
    returned: Option<crate::deny_only::PendingReturn>,
}

/// The prompt event type of a sibling's proven return.
const RETURN_PROMPT_TAG: &str = "handoff-return";

impl AuthorizedNormalListenerEvent {
    async fn match_subscription(
        self,
        rules: &[SubscriptionRule],
        agent_pubkey_hex: &str,
    ) -> Option<NormalListenerIngress> {
        let returned = self.0.pending_return();
        let (buzz_event, effective_author) = self.0.into_parts();
        let matched = filter::match_event(
            &buzz_event.event,
            buzz_event.channel_id,
            rules,
            agent_pubkey_hex,
        )
        .await?;
        Some(NormalListenerIngress {
            buzz_event,
            effective_author,
            prompt_tag: if returned.is_some() {
                RETURN_PROMPT_TAG.to_owned()
            } else {
                matched.prompt_tag
            },
            edit: None,
            returned,
        })
    }
}

struct QueuedNormalListenerEvent {
    accepted: bool,
    scope: scope::SessionScope,
    effective_author: String,
    /// Visible message that owns this event's lifecycle reactions: the
    /// original for an edit, otherwise the event itself.
    reaction_target_id: String,
    /// The admitted event as a native steer would render it, including an
    /// edit's resolved original-message routing.
    steer_event: queue::BatchEvent,
    /// The listener's DM classification of the channel (unresolved counts as
    /// a DM); see [`EventQueue::in_flight_accepts_steer`].
    channel_is_dm: bool,
    routine_completion: bool,
}

impl QueuedNormalListenerEvent {
    fn mark_seen(&self, rest_client: &relay::RestClient) {
        if !self.accepted {
            return;
        }
        let rest_client = rest_client.clone();
        let event_id = self.reaction_target_id.clone();
        tokio::spawn(async move {
            pool::reaction_add(&rest_client, &event_id, "👀").await;
        });
    }

    fn steer_or_interrupt(
        self,
        handling: MultipleEventHandling,
        owner: Option<&str>,
        pool: &mut AgentPool,
        queue: &mut EventQueue,
        steer_ack_tx: &mpsc::UnboundedSender<SteerAckEvent>,
    ) {
        // A held result in a paused thread never steers or interrupts.
        if self.routine_completion
            || !self.accepted
            || !queue.is_scope_in_flight(&self.scope)
            || queue.is_paused(&self.scope)
        {
            return;
        }
        let Some(signal) = mode_gate_signal(handling, &self.effective_author, owner) else {
            return;
        };
        // A native steer keeps the running turn's `<context>`, so it may only
        // carry a message that replies in the same place. A channel-policy or
        // DM session spans several destinations; a message for another one
        // takes the cancel+merge path, whose re-prompt carries its own
        // `<context>`. The DM rule applies only when the running turn's
        // prompt itself was rendered as a DM.
        let same_reply_route = queue.in_flight_accepts_steer(
            &self.scope,
            &self.steer_event.reply_route(),
            self.channel_is_dm,
        );
        // Handoffs need their own tracked batch so terminal completion cannot
        // disappear into another running turn. Use the existing cancel+merge path.
        let shared_handoff = buzz_sdk::sharing::task::origin(&self.steer_event.event)
            .ok()
            .flatten()
            .is_some();
        let native_attempted = matches!(signal, ControlSignal::Steer)
            && !shared_handoff
            && same_reply_route
            && try_native_steer(
                pool,
                queue,
                self.scope.clone(),
                self.steer_event,
                steer_ack_tx,
            );
        if !native_attempted {
            signal_in_flight_task_for_scope(pool, &self.scope, signal);
        }
    }
}

impl NormalListenerIngress {
    /// A proven sibling return marked routine: it waits for the running turn
    /// instead of steering or interrupting it, as a managed return does.
    fn is_routine_return(&self) -> bool {
        self.returned.is_some()
            && matches!(
                buzz_sdk::sharing::task::completion(&self.buzz_event.event),
                Ok(Some((_, false)))
            )
    }

    /// Resolve an admitted edit's original message once, before its session
    /// scope is derived, so scope, reactions, prompt, typing, steering, and
    /// failure notices all share one routing authority. The lookup is bounded
    /// and only runs for kind:40003 events that already matched a rule (by
    /// default: edits that newly mention this agent).
    async fn resolve_edit_routing(mut self, rest_client: &relay::RestClient) -> Self {
        self.edit = edit_routing::resolve_edit(
            &self.buzz_event.event,
            self.buzz_event.channel_id,
            rest_client,
        )
        .await;
        self
    }

    fn session_scope(&self, policy: scope::SessionPolicy, is_dm: bool) -> scope::SessionScope {
        scope::SessionScope::derive_routed(
            policy,
            self.buzz_event.channel_id,
            is_dm,
            &self.buzz_event.event,
            self.edit.as_ref(),
        )
    }

    /// Queue the event. A deny-only sibling's return first takes its
    /// handoff's one claim, here, after every filter, and only when the queue
    /// will accept it; a return the queue would drop claims nothing, so a
    /// resend stays admissible. `None`: not queued.
    async fn claim_and_push(
        self,
        gate: &InboundAuthorGate,
        rest_client: &relay::RestClient,
        queue: &mut EventQueue,
        session_scope: scope::SessionScope,
        channel_is_dm: bool,
        routine_completion: bool,
    ) -> Option<QueuedNormalListenerEvent> {
        if let Some(pending) = &self.returned {
            if !queue.accepts(&session_scope) {
                tracing::debug!(
                    scope = %session_scope.telemetry_label(),
                    "return for an in-flight scope dropped unclaimed (drop mode)"
                );
                return None;
            }
            if !gate
                .claim_return(pending, &self.buzz_event, rest_client)
                .await
            {
                return None;
            }
        }
        Some(self.push(queue, session_scope, channel_is_dm, routine_completion))
    }

    fn push(
        self,
        queue: &mut EventQueue,
        session_scope: scope::SessionScope,
        channel_is_dm: bool,
        routine_completion: bool,
    ) -> QueuedNormalListenerEvent {
        let Self {
            buzz_event,
            effective_author,
            prompt_tag,
            edit,
            returned: _,
        } = self;
        let reaction_target_id = queue::reaction_target_id(&buzz_event.event);
        let received_at = std::time::Instant::now();
        let steer_event = queue::BatchEvent {
            event: buzz_event.event.clone(),
            prompt_tag: prompt_tag.clone(),
            received_at,
            edit: edit.clone(),
        };
        let channel_id = buzz_event.channel_id;
        let accepted = queue.push(QueuedEvent {
            channel_id,
            scope: session_scope.clone(),
            event: buzz_event.event,
            received_at,
            prompt_tag,
            edit,
        });
        QueuedNormalListenerEvent {
            accepted,
            scope: session_scope,
            effective_author,
            reaction_target_id,
            steer_event,
            channel_is_dm,
            routine_completion,
        }
    }
}

/// Progress summaries and thread controls never start a turn, in any
/// subscribe mode. They are dropped before the author gate, so they also
/// cause no author lookups or refusals.
pub(crate) fn skips_dispatch(event: &nostr::Event) -> bool {
    let marked = buzz_sdk::progress::is_marked(event);
    if marked {
        tracing::debug!(event_id = %event.id, "progress or thread-control event; not dispatched");
    }
    marked
}

/// Everything between the author gate and the queue for one normal-listener
/// event, as the production loop runs it: the subscription match, edit
/// routing, the session scope, the bound-session check and wake ingress, then
/// a deny-only return's claim and the push ([`NormalListenerIngress::claim_and_push`]).
/// `None`: the event was not queued.
#[allow(clippy::too_many_arguments)]
async fn admit_to_queue(
    authorized_event: AuthorizedListenerEvent,
    rules: &[SubscriptionRule],
    pubkey_hex: &str,
    config: &Config,
    rest_client: &relay::RestClient,
    channel_info: &pool::ChannelInfoResolver,
    sharing: Option<&Arc<sharing::Client>>,
    admitted_completion_wakes: &mut std::collections::BTreeMap<String, u64>,
    author_gate: &InboundAuthorGate,
    thread_controls: Option<&thread_control::ThreadControls>,
    queue: &mut EventQueue,
) -> Option<QueuedNormalListenerEvent> {
    let Some(ingress) = AuthorizedNormalListenerEvent(authorized_event)
        .match_subscription(rules, pubkey_hex)
        .await
    else {
        tracing::debug!("authorized event matched no rule — dropping");
        return None;
    };
    let ingress = ingress.resolve_edit_routing(rest_client).await;
    // Derive the session scope once, at admission, from the operator policy,
    // DM status, and NIP-10 thread tags. Under the default `channel` policy
    // this is always a conversation scope, preserving today's channel-keyed
    // routing.
    let channel_is_dm = is_dm_channel(ingress.buzz_event.channel_id, channel_info).await;
    let session_scope = ingress.session_scope(config.session_policy, channel_is_dm);
    if !bound_session_admits(
        config.bound_session.as_ref(),
        &ingress.buzz_event,
        Some(&session_scope),
    ) {
        return None;
    }
    tracing::debug!(
        channel_id = %session_scope.channel_id(),
        scope = %session_scope.telemetry_label(),
        thread_scoped = session_scope.is_thread(),
        thread_root = session_scope.root_event_id().unwrap_or("-"),
        policy = %config.session_policy,
        "admitted event — resolved session scope"
    );
    // The author and sharing checks above still govern admission.
    // A paused thread runs no new work; results wait in the queue.
    if let Some(controls) = thread_controls {
        if controls.refuses(&session_scope, &ingress.buzz_event.event) {
            controls.refuse(vec![ingress.buzz_event.event.id]);
            return None;
        }
    }
    // The signed outcome marker controls only interruption policy.
    if let Some(client) = sharing {
        if !client
            .admit_wake_ingress(&ingress.buzz_event.event, admitted_completion_wakes)
            .await
        {
            return None;
        }
    }
    let routine_completion = sharing
        .is_some_and(|client| client.is_routine_completion(&ingress.buzz_event.event))
        || ingress.is_routine_return();
    ingress
        .claim_and_push(
            author_gate,
            rest_client,
            queue,
            session_scope,
            channel_is_dm,
            routine_completion,
        )
        .await
}

/// Apply the complete normal-listener author boundary for one relay event.
///
/// The event is consumed here, so the production loop cannot recover it except
/// from the gate's private authorized capability.
async fn authorize_normal_listener_event(
    author_gate: &mut InboundAuthorGate,
    buzz_event: relay::BuzzEvent,
    respond_to: &RespondTo,
    allowlist: &HashSet<String>,
    owner_cache: &OwnerCache,
    channel_info: &pool::ChannelInfoResolver,
    rest_client: &relay::RestClient,
) -> std::result::Result<Option<AuthorizedListenerEvent>, sharing::Error> {
    if skips_dispatch(&buzz_event.event) {
        return Ok(None);
    }
    author_gate
        .authorize_shared_listener_event(
            buzz_event,
            respond_to,
            allowlist,
            owner_cache,
            channel_info,
            rest_client,
        )
        .await
}

/// Refresh the relay signing identity, logging why delegated workflow
/// attribution is unavailable. A transient fetch error keeps the last verified
/// key so a reconnect blip cannot disable workflow wakes. That availability
/// tradeoff creates a bounded-by-success revocation window: a rotated-away key
/// remains trusted while NIP-11 refreshes keep failing, then is replaced or
/// cleared by the next successful response. Refresh runs at startup and before
/// authorization on a new or still-pending generation; a completed generation
/// is not refreshed again until a reconnect.
async fn refresh_relay_self(
    rest_client: &relay::RestClient,
    current: Option<String>,
    context: &str,
) -> (Option<String>, bool) {
    match rest_client.relay_self().await {
        Ok(Some(pubkey)) => (Some(pubkey), true),
        Ok(None) => {
            tracing::warn!(
                %context,
                "relay NIP-11 document has no `self` key — workflow attribution remains fail-closed"
            );
            (None, true)
        }
        Err(error) => {
            tracing::warn!(
                %context,
                %error,
                retaining_previous_identity = current.is_some(),
                "failed to refresh relay NIP-11 identity"
            );
            (current, false)
        }
    }
}

/// Resolve whether `channel_id` is a DM, for the inbound author gate.
///
/// Resolution order:
/// 1. Startup discovery metadata (`startup_info`) — covers channels known at
///    process start.
/// 2. Per-loop resolution cache (`cache`) — covers channels resolved since.
/// 3. Lazy REST fetch of the channel's kind:39000 metadata — covers channels
///    the agent was added to *after* startup (the exploit path: an
///    agent-initiated DM is exactly such a channel).
///
/// Fail-closed: if the fetch fails or times out, the channel is treated as a
/// DM for this event and the result is NOT cached, so a later event retries
/// the fetch instead of pinning a mis-classification.
pub(crate) async fn is_dm_channel(
    channel_id: Uuid,
    channel_info: &pool::ChannelInfoResolver,
) -> bool {
    match channel_info.resolve_channel_metadata(channel_id).await {
        Some(info) => info.channel_type == "dm",
        None => {
            tracing::warn!(
                channel_id = %channel_id,
                "channel type unresolved — treating as DM for author gate (fail closed)"
            );
            true
        }
    }
}

/// Query an author's kind:0 profile and check if their NIP-OA auth tag
/// proves the same owner as us.
///
/// Only a *fetched* profile yields a verdict the caller may cache: a
/// profile with no verifying tag is definitively [`SiblingVerdict::NotSibling`],
/// while a failed query or a missing profile is
/// [`SiblingVerdict::Indeterminate`] and retried under the bounded backoff.
async fn check_sibling_via_profile(
    author: &str,
    expected_owner: &str,
    rest_client: &relay::RestClient,
) -> SiblingVerdict {
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Metadata)
        .author(match nostr::PublicKey::from_hex(author) {
            Ok(pk) => pk,
            // A malformed author key can never verify — definitively not a sibling.
            Err(_) => return SiblingVerdict::NotSibling,
        })
        .limit(1);

    let resp = match tokio::time::timeout(Duration::from_millis(2000), rest_client.query(&[filter]))
        .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::debug!(author, "sibling profile query failed: {e}");
            return SiblingVerdict::Indeterminate;
        }
        Err(_) => {
            tracing::debug!(author, "sibling profile query timed out");
            return SiblingVerdict::Indeterminate;
        }
    };

    // Look for an "auth" tag in the profile event.
    let events = match resp.as_array() {
        Some(arr) => arr,
        // Non-array body is a server anomaly, not proof of absence.
        None => return SiblingVerdict::Indeterminate,
    };
    let event = match events.first() {
        Some(e) => e,
        // No kind:0 yet — not published, or not replicated to this relay.
        // Not a verdict: the bounded backoff retries it, so a profile that
        // appears later is picked up without a restart.
        None => return SiblingVerdict::Indeterminate,
    };
    let tags = match event.get("tags").and_then(|t| t.as_array()) {
        Some(t) => t,
        None => return SiblingVerdict::NotSibling,
    };

    // Find ["auth", owner_pk, conditions, sig] and verify the Schnorr signature.
    // Don't trust the relay — verify ourselves.
    let agent_pk = match nostr::PublicKey::from_hex(author) {
        Ok(pk) => pk,
        Err(_) => return SiblingVerdict::NotSibling,
    };

    for tag in tags {
        let parts = match tag.as_array() {
            Some(p) if p.len() >= 4 => p,
            _ => continue,
        };
        if parts[0].as_str() != Some("auth") {
            continue;
        }
        let tag_owner = match parts[1].as_str() {
            Some(o) => o,
            None => continue,
        };
        // Only verify if the owner field matches ours.
        if !tag_owner.eq_ignore_ascii_case(expected_owner) {
            continue;
        }
        // Cryptographically verify the NIP-OA attestation signature.
        let tag_json = serde_json::to_string(tag).unwrap_or_default();
        match buzz_sdk::nip_oa::verify_auth_tag(&tag_json, &agent_pk) {
            Ok(_) => {
                tracing::debug!(author, expected_owner, "sibling verified via NIP-OA");
                return SiblingVerdict::Sibling;
            }
            Err(e) => {
                tracing::debug!(author, "NIP-OA auth tag verification failed: {e}");
            }
        }
    }

    SiblingVerdict::NotSibling
}

/// Observer frames are published at a global rate of AT MOST ONE relay frame
/// per tick — not one per channel, and not one per drain. Everything that
/// accumulates between ticks waits in [`ObserverPublishQueue`] as events and
/// is packed greedily into that single frame. One update per second is smooth
/// enough for a human watching the session viewer, and the global budget is
/// what makes the relay cost model flat: observer frames bill the agent's
/// `LimitType::Messages` quota (`agent_standard_messages_per_min` = 120,
/// enforced in relay `connection.rs::enforce_ws_admission`), shared with the
/// agent's real chat messages. At 1 frame/s telemetry spends at most 60/min —
/// half that budget — regardless of how many channels are active. A slower
/// tick (e.g. 2s → 30/min) would leave more quota headroom for chat at the
/// price of doubled viewer latency; this constant is the knob.
const OBSERVER_PUBLISH_TICK: Duration = Duration::from_secs(1);

/// Byte budget for EVERYTHING retained while awaiting a publish slot: the
/// event FIFO (serialized, post-`fit_observer_event_to_budget` bytes) PLUS
/// the chunk coalescer's pending buffer (serialized event skeletons + raw
/// accumulated text). Both stores count against this one cap — a
/// high-cardinality chunk flood (many distinct coalescer keys) is bounded
/// exactly like a plain event flood; neither buffer is a bypass around the
/// other. Lossless-ness is bounded by this budget: each publish slot packs
/// one ~64KB frame, gathered queue-wide for the front channel, so a single
/// channel drains at ~64KB/s and 4 MiB buys roughly **64 seconds** of
/// sustained over-production before the oldest items are dropped WITH
/// accounting (a warn carrying the dropped-event count). With C channels
/// producing concurrently the slots round-robin between them, so the
/// per-channel drain is ~64KB/Cs and the budget shortens accordingly —
/// still bytes-per-slot, never events-per-slot (see
/// [`ObserverPublishQueue::next_frame`]). Beyond-budget floods therefore
/// degrade to designed, visible loss — strictly better than the
/// pre-batching pacer's silent 90/min drop.
const OBSERVER_PENDING_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Observer event kind for a batch envelope wrapping multiple events.
///
/// The payload is `{"events": [<ObserverEvent>, ...]}` with every inner event
/// carrying its own `seq`/`timestamp`, so consumers process inner events
/// exactly as they would unbatched ones. Single pending events are published
/// unwrapped, so the envelope only appears when there is something to batch.
const OBSERVER_BATCH_KIND: &str = "batch";

/// Collects observer events awaiting a publish slot.
///
/// Chunk-type events ride the [`ObserverChunkCoalescer`]; everything else is
/// appended in arrival order, force-flushing pending chunks first — the same
/// ordering rule the pre-batching publisher enforced, so merged chunk text can
/// never leapfrog a tool call that arrived mid-stream.
///
/// Events wait here as EVENTS, not pre-sealed frames: each publish slot packs
/// one frame at publish time ([`Self::next_frame`]), so a backlog keeps
/// compacting into full frames instead of freezing into a frame queue.
///
/// The queue is bounded by [`OBSERVER_PENDING_QUEUE_MAX_BYTES`]. When a
/// sustained flood outruns the one-frame-per-tick drain for longer than the
/// budget, the OLDEST events are dropped (the viewer wants recent state) with
/// accounting: a warning carrying the dropped-event count, and
/// `dropped_events` for tests.
#[derive(Default)]
struct ObserverPublishQueue {
    coalescer: ObserverChunkCoalescer,
    /// `(serialized_len, source_events, event)`, oldest first. Length is
    /// captured at enqueue (post-fit) so byte accounting never re-serializes
    /// on eviction; `source_events` is how many GENERATED observer events the
    /// entry represents (a merged chunk carries every chunk it absorbed), so
    /// eviction accounting stays in source units after flush.
    events: VecDeque<(usize, u64, observer::ObserverEvent)>,
    pending_bytes: usize,
    /// SOURCE observer events lost to byte-budget eviction. Counted in
    /// generated-event units, not retained entries: a coalesced entry that
    /// merged N chunks accounts for N when evicted. A PUBLISHED merged entry
    /// delivers all N sources' text in one event, so the invariant is
    /// `ingested == dropped_events + Σ source_events over published events`.
    dropped_events: u64,
}

impl ObserverPublishQueue {
    fn ingest(&mut self, event: observer::ObserverEvent) {
        // ObserverChunkCoalescer::ingest returns immediately-publishable events
        // (force-flushed pending chunks + non-chunk passthrough, or a pending
        // set displaced by the 60KB pre-flush); they join the queue in the
        // order the coalescer emitted them, each carrying the count of source
        // events it represents.
        for (source_events, ready) in self.coalescer.ingest(event) {
            self.enqueue(source_events, ready);
        }
        self.enforce_byte_budget();
    }

    fn enqueue(&mut self, source_events: u64, mut event: observer::ObserverEvent) {
        // Pre-trim at enqueue so (a) byte accounting reflects what will ship
        // and (b) one oversized leaf cannot force every frame it touches into
        // whole-envelope elision downstream.
        fit_observer_event_to_budget(&mut event);
        let bytes = serialized_len(&event);
        self.pending_bytes += bytes;
        self.events.push_back((bytes, source_events, event));
    }

    /// Total bytes retained across BOTH stores — the event FIFO and the
    /// coalescer's pending chunk buffer. The budget binds this sum; counting
    /// only the FIFO would let a high-cardinality chunk flood (many distinct
    /// coalescer keys, nothing ever flushing) grow unbounded outside the cap.
    fn total_pending_bytes(&self) -> usize {
        self.pending_bytes + self.coalescer.pending_bytes
    }

    /// Enforce [`OBSERVER_PENDING_QUEUE_MAX_BYTES`] over the total, dropping
    /// OLDEST items first with accounting in SOURCE-event units. Global age
    /// order across the two stores is structural: every enqueue path flushes
    /// the coalescer first, so every pending coalescer entry is strictly newer
    /// than every queued event — eviction is queue front, then coalescer
    /// front. The `> 1` guard never drops the sole remaining item (any single
    /// fitted event or pre-flush-capped chunk entry is far under the budget).
    fn enforce_byte_budget(&mut self) {
        let mut dropped = 0u64;
        while self.total_pending_bytes() > OBSERVER_PENDING_QUEUE_MAX_BYTES
            && self.events.len() + self.coalescer.pending.len() > 1
        {
            if let Some((bytes, source_events, _)) = self.events.pop_front() {
                self.pending_bytes -= bytes;
                dropped += source_events;
            } else {
                dropped += self.coalescer.drop_oldest().expect("guard ensures an item");
            }
        }
        if dropped > 0 {
            self.dropped_events += dropped;
            tracing::warn!(
                dropped,
                total_dropped = self.dropped_events,
                pending_bytes = self.total_pending_bytes(),
                "observer publish queue over byte budget; dropped oldest events"
            );
        }
    }

    /// True when nothing is waiting anywhere — the event queue AND the
    /// coalescer's pending chunk buffer.
    fn is_empty(&self) -> bool {
        self.events.is_empty() && self.coalescer.pending.is_empty()
    }

    /// Pack and remove AT MOST ONE publishable frame: the front event's
    /// channel, gathered queue-wide in FIFO order (packed greedily until
    /// adding the next event would push the envelope over
    /// `OBSERVER_MAX_PLAINTEXT_LEN`). Singletons ship unwrapped.
    ///
    /// Two invariants bound the gather:
    /// - A frame never mixes channels (the desktop archive indexes a frame
    ///   under its decrypted top-level `channelId`), and events keep their
    ///   FIFO order *within* each channel. Cross-channel frame order MAY
    ///   differ from arrival order — the desktop tolerates that everywhere:
    ///   the transcript store sorts + rebuilds on out-of-order arrival, the
    ///   archive is per-channel by construction, and the turn store's
    ///   watermark is keyed per (agent, channel).
    /// - A NULL-channel event is a BARRIER nothing gathers across: null-scope
    ///   events (`agent_panic`-class) can causally couple to any channel, so
    ///   their relative order against every channel is preserved exactly.
    ///   Null-channel events themselves ship only as their contiguous front
    ///   run.
    ///
    /// Gathering queue-wide (not just the front run) is what keeps the drain
    /// rate in BYTES per slot rather than front-run-length events per slot:
    /// with round-robin producers (channel A, B, A, B, ...) a front-run
    /// packer degrades to ~1 event per slot regardless of size, silently
    /// growing latency without ever tripping the byte budget.
    ///
    /// Pending coalesced chunks are flushed into the queue first, so a
    /// publish slot never leaves merged chunk text stranded behind the tick.
    fn next_frame(&mut self) -> Option<observer::ObserverEvent> {
        for (source_events, ready) in self.coalescer.flush() {
            self.enqueue(source_events, ready);
        }
        let channel = self.events.front()?.2.channel_id.clone();

        let mut picked: Vec<observer::ObserverEvent> = Vec::new();
        let mut picked_inner_bytes = 0usize;
        let mut kept: VecDeque<(usize, u64, observer::ObserverEvent)> =
            VecDeque::with_capacity(self.events.len());
        let mut gathering = true;
        while let Some((bytes, source_events, event)) = self.events.pop_front() {
            if gathering && event.channel_id == channel {
                if !picked.is_empty() {
                    let candidate_inner_bytes = picked_inner_bytes + 1 + bytes;
                    let candidate_total = batch_envelope_overhead(&event) + candidate_inner_bytes;
                    if candidate_total > OBSERVER_MAX_PLAINTEXT_LEN {
                        // Frame full: the overflow event stays queued and leads
                        // its channel's next slot.
                        kept.push_back((bytes, source_events, event));
                        gathering = false;
                        continue;
                    }
                    picked_inner_bytes = candidate_inner_bytes;
                } else {
                    picked_inner_bytes = bytes;
                }
                picked.push(event);
                self.pending_bytes -= bytes;
            } else {
                if gathering && (channel.is_none() || event.channel_id.is_none()) {
                    // Null-channel barrier (or, for a null-channel frame, the
                    // end of its contiguous front run): stop gathering.
                    gathering = false;
                }
                kept.push_back((bytes, source_events, event));
            }
        }
        self.events = kept;
        Some(seal_batch(picked))
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEnvelopePayloadShell {
    events: [(); 0],
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEnvelopeShell<'a> {
    seq: u64,
    timestamp: &'a str,
    kind: &'static str,
    agent_index: Option<usize>,
    channel_id: Option<&'a str>,
    session_id: Option<&'a str>,
    turn_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<&'a str>,
    payload: BatchEnvelopePayloadShell,
}

/// Exact compact JSON byte length of an empty batch envelope whose metadata
/// mirrors `last` (including `"payload":{"events":[]}`). Adding `N >= 1`
/// serialized events of lengths `b_1..b_N` yields an envelope of exact length
/// `batch_envelope_overhead(last) + sum(b_i) + (N - 1)`.
fn batch_envelope_overhead(last: &observer::ObserverEvent) -> usize {
    let shell = BatchEnvelopeShell {
        seq: last.seq,
        timestamp: &last.timestamp,
        kind: OBSERVER_BATCH_KIND,
        agent_index: last.agent_index,
        channel_id: last.channel_id.as_deref(),
        session_id: last.session_id.as_deref(),
        turn_id: last.turn_id.as_deref(),
        started_at: last.started_at.as_deref(),
        payload: BatchEnvelopePayloadShell { events: [] },
    };
    activity::json_serialized_len(&shell)
}

/// A single event ships unwrapped; two or more get the batch envelope.
fn seal_batch(mut events: Vec<observer::ObserverEvent>) -> observer::ObserverEvent {
    if events.len() == 1 {
        return events.pop().expect("len == 1");
    }
    batch_envelope(&events)
}

/// Build the batch envelope for a set of same-channel events.
///
/// Envelope metadata mirrors the LAST inner event — the same convention the
/// chunk coalescer uses for merged chunks — so `(timestamp, seq)` ordering and
/// the desktop's latest-live-session tracking see the newest state.
fn batch_envelope(events: &[observer::ObserverEvent]) -> observer::ObserverEvent {
    let last = events
        .last()
        .expect("batch envelope needs at least 1 event");
    observer::ObserverEvent {
        seq: last.seq,
        timestamp: last.timestamp.clone(),
        kind: OBSERVER_BATCH_KIND.to_string(),
        agent_index: last.agent_index,
        channel_id: last.channel_id.clone(),
        session_id: last.session_id.clone(),
        turn_id: last.turn_id.clone(),
        started_at: last.started_at.clone(),
        payload: serde_json::json!({
            "events": serde_json::to_value(events).unwrap_or_default(),
        }),
    }
}

// The last completed task may already be gone from the pool while its
// terminal frames are still waiting for the publisher's next tick.
async fn drain_observer_publisher(
    publisher: Option<tokio::task::JoinHandle<()>>,
    observer: Option<&observer::ObserverHandle>,
) {
    if let Some(mut handle) = publisher {
        // A FIFO marker lets the publisher finish all earlier publish attempts
        // at its normal pace, even when other handles keep the channel open.
        if let Some(observer) = observer {
            observer.emit(
                "observer_drain",
                None,
                &observer::context_for(None, None, None),
                serde_json::json!({}),
            );
            match tokio::time::timeout(Duration::from_secs(10), &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => tracing::warn!("observer publisher failed during shutdown"),
                Err(_) => tracing::warn!("observer drain deadline expired"),
            }
        }
        handle.abort();
    }
}

fn spawn_relay_observer_publisher(
    observer: observer::ObserverHandle,
    publisher: RelayEventPublisher,
    keys: nostr::Keys,
    agent_pubkey_hex: String,
    owner_pubkey: PublicKey,
    gateways: Option<Arc<gateway::GatewayAccess>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Subscribe BEFORE snapshotting so an event emitted between the two
        // calls is never lost: it lands in the snapshot, the live receiver, or
        // both. The overlap is deduped in the run loop via the snapshot's
        // high-water `seq` (monotonic, assigned at emit).
        let rx = observer.subscribe();
        let snapshot = observer.take_startup_snapshot();
        run_relay_observer_publisher(
            snapshot,
            rx,
            publisher,
            keys,
            agent_pubkey_hex,
            owner_pubkey,
            gateways,
        )
        .await;
    })
}

/// Publish observer telemetry to the owner and every live owner-delegated
/// gateway.
///
/// Each frame is fitted and serialized once, then NIP-44 encrypted per
/// recipient. To keep the agent's relay message budget flat, a frame sent to
/// `n` recipients is followed by `n - 1` idle ticks, so telemetry still costs
/// at most one relay frame per tick. A gateway lookup failure sends that frame
/// to the owner only.
#[allow(clippy::too_many_arguments)]
async fn run_relay_observer_publisher(
    snapshot: Vec<Arc<observer::ObserverEvent>>,
    mut rx: tokio::sync::broadcast::Receiver<Arc<observer::ObserverEvent>>,
    publisher: RelayEventPublisher,
    keys: nostr::Keys,
    agent_pubkey_hex: String,
    owner_pubkey: PublicKey,
    gateways: Option<Arc<gateway::GatewayAccess>>,
) {
    let mut idle_ticks = 0usize;
    let mut queue = ObserverPublishQueue::default();
    // Deduplicate live events against the exact sequence numbers present in the
    // startup snapshot (bounded by OBSERVER_BUFFER_CAP). Using exact membership
    // instead of `<= max_snapshot_seq` ensures live events evicted from the
    // 12 MiB replay buffer (or allocated out of lock order) are never skipped.
    let mut snapshot_seqs: std::collections::HashSet<u64> =
        snapshot.iter().map(|event| event.seq).collect();
    let mut closed = false;
    for event in snapshot {
        if event.kind == "observer_drain" {
            closed = true;
            break;
        }
        queue.ingest(Arc::unwrap_or_clone(event));
    }

    // Global pacer: AT MOST ONE relay frame per tick, no matter how many
    // channels are active or how large the backlog is. `interval_at` starts
    // the first tick a full period out, so a pre-loaded snapshot (up to the
    // 1,000-event replay buffer on reconnect) cannot burst at t=0 — the old
    // pacer's explicit "no initial burst" property, restored.
    let mut publish_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + OBSERVER_PUBLISH_TICK,
        OBSERVER_PUBLISH_TICK,
    );
    publish_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = rx.recv(), if !closed => {
                match result {
                    Ok(event) => {
                        // Skip only live events that were actually delivered via
                        // the startup snapshot (the subscribe-before-snapshot overlap).
                        if snapshot_seqs.remove(&event.seq) {
                            continue;
                        }
                        if event.kind == "observer_drain" {
                            closed = true;
                        } else {
                            queue.ingest(Arc::unwrap_or_clone(event));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        tracing::warn!(dropped = count, "relay observer publisher lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // Producer gone: stop selecting on the receiver and let
                        // the tick arm drain what remains — still one frame per
                        // tick. An unpaced final drain would be a burst bypass
                        // around everything the pacer exists to prevent.
                        closed = true;
                    }
                }
            }
            _ = publish_tick.tick() => {
                if idle_ticks > 0 {
                    idle_ticks -= 1;
                } else if let Some(frame) = queue.next_frame() {
                    let mut recipients = vec![owner_pubkey];
                    if let Some(gateways) = &gateways {
                        match gateways.live().await {
                            Ok(live) => recipients.extend(live),
                            Err(error) => tracing::warn!(
                                "observer telemetry to gateways skipped: {error}"
                            ),
                        }
                    }
                    idle_ticks = recipients.len() - 1;
                    match serialize_observer_plaintext(frame) {
                        Ok(plaintext) => {
                            for recipient in &recipients {
                                publish_relay_observer_plaintext(
                                    &publisher,
                                    &keys,
                                    &agent_pubkey_hex,
                                    &recipient.to_hex(),
                                    recipient,
                                    plaintext.as_str(),
                                )
                                .await;
                            }
                        }
                        Err(error) => {
                            tracing::warn!("failed to serialize relay observer event: {error}");
                        }
                    }
                }
                if closed && queue.is_empty() {
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct ObserverChunkCoalescer {
    pending: Vec<PendingObserverChunk>,
    /// Approximate serialized bytes retained in `pending` (each entry's
    /// serialized skeleton at creation plus appended chunk text). Counted
    /// against [`OBSERVER_PENDING_QUEUE_MAX_BYTES`] by the owning
    /// [`ObserverPublishQueue`] so this buffer can never grow outside the
    /// queue's byte budget (a distinct-key chunk flood parks everything here
    /// and nothing would otherwise bound it).
    pending_bytes: usize,
}

struct PendingObserverChunk {
    key: ObserverChunkKey,
    event: observer::ObserverEvent,
    text: String,
    /// Bytes this entry contributes to `pending_bytes`.
    bytes: usize,
    /// GENERATED observer events merged into this entry (1 at creation, +1
    /// per absorbed chunk). Evicting the entry loses this many source events,
    /// so drop accounting must charge this count, not 1.
    source_events: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObserverChunkKey {
    update_type: String,
    message_id: Option<String>,
    channel_id: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    agent_index: Option<usize>,
}

/// Flush coalesced chunks before they exceed the NIP-44 plaintext limit (65,535 bytes).
/// Leave headroom for the JSON envelope wrapping the text. This is a SOFT pre-flush
/// of raw text below the hard cap; `fit_observer_event_to_budget` (the final ceiling,
/// keyed to `OBSERVER_MAX_PLAINTEXT_LEN` in buzz-core/observer.rs:25) is what actually
/// guarantees the serialized frame fits. Edit one of these two and review the other.
const OBSERVER_CHUNK_MAX_TEXT_BYTES: usize = 60_000;

impl ObserverChunkCoalescer {
    /// Returns immediately-publishable events, each paired with the number of
    /// SOURCE observer events it represents (merged chunks carry the count of
    /// every chunk they absorbed; passthrough events are always 1).
    fn ingest(&mut self, event: observer::ObserverEvent) -> Vec<(u64, observer::ObserverEvent)> {
        let Some((key, text)) = observer_chunk_key_and_text(&event) else {
            let mut events = self.flush();
            events.push((1, event));
            return events;
        };

        if let Some(pending) = self.pending.iter_mut().find(|pending| pending.key == key) {
            // Flush before appending if this would exceed the plaintext size limit.
            if pending.text.len() + text.len() >= OBSERVER_CHUNK_MAX_TEXT_BYTES {
                let events = self.flush();
                // Start a new pending entry with the current chunk.
                self.push_pending(key, event, text);
                return events;
            }
            pending.text.push_str(&text);
            pending.bytes += text.len();
            pending.source_events += 1;
            self.pending_bytes += text.len();
            pending.event.seq = event.seq;
            pending.event.timestamp = event.timestamp;
            return Vec::new();
        }

        self.push_pending(key, event, text);
        Vec::new()
    }

    fn push_pending(
        &mut self,
        key: ObserverChunkKey,
        event: observer::ObserverEvent,
        text: String,
    ) {
        // The entry RETAINS the first chunk's text twice until flush: once
        // inside the serialized skeleton (`event.payload` still carries it)
        // and once as the extracted `text` copy that appends grow. Both are
        // real memory, so both count — charging only `serialized_len` lets a
        // high-cardinality flood retain up to 2x the byte budget (each entry
        // undercounts by exactly its first chunk's length).
        let bytes = serialized_len(&event) + text.len();
        self.pending_bytes += bytes;
        self.pending.push(PendingObserverChunk {
            key,
            event,
            text,
            bytes,
            source_events: 1,
        });
    }

    /// Evict the OLDEST pending entry for byte-budget enforcement. Returns
    /// the number of SOURCE events the entry represented (its merged chunk
    /// count), or `None` when there is nothing to drop.
    fn drop_oldest(&mut self) -> Option<u64> {
        if self.pending.is_empty() {
            return None;
        }
        let removed = self.pending.remove(0);
        self.pending_bytes -= removed.bytes;
        Some(removed.source_events)
    }

    fn flush(&mut self) -> Vec<(u64, observer::ObserverEvent)> {
        self.pending_bytes = 0;
        self.pending
            .drain(..)
            .map(|mut pending| {
                set_observer_chunk_text(&mut pending.event.payload, pending.text);
                (pending.source_events, pending.event)
            })
            .collect()
    }
}

fn observer_chunk_key_and_text(
    event: &observer::ObserverEvent,
) -> Option<(ObserverChunkKey, String)> {
    let update = event.payload.get("params")?.get("update")?;
    let update_type = update.get("sessionUpdate")?.as_str()?;
    if !matches!(
        update_type,
        "agent_message_chunk" | "user_message_chunk" | "agent_thought_chunk"
    ) {
        return None;
    }

    let text = update.get("content")?.get("text")?.as_str()?.to_string();
    let message_id = update
        .get("messageId")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);

    Some((
        ObserverChunkKey {
            update_type: update_type.to_string(),
            message_id,
            channel_id: event.channel_id.clone(),
            session_id: event.session_id.clone(),
            turn_id: event.turn_id.clone(),
            agent_index: event.agent_index,
        },
        text,
    ))
}

fn set_observer_chunk_text(payload: &mut serde_json::Value, text: String) {
    let Some(content) = payload
        .get_mut("params")
        .and_then(|params| params.get_mut("update"))
        .and_then(|update| update.get_mut("content"))
    else {
        return;
    };

    if let Some(content_object) = content.as_object_mut() {
        content_object.insert("text".to_string(), serde_json::Value::String(text));
    }
}

/// Bytes of head and tail to retain from an elided string leaf — the value
/// shown to the renderer at each end. The ONLY tuning knob here: large enough
/// that a clipped diff/tool-result still shows real content, small enough that
/// eliding actually shrinks the frame.
const OBSERVER_LEAF_RETAIN_BYTES: usize = 3_000;

/// Trim an oversized observer telemetry frame so its SERIALIZED form fits under
/// `OBSERVER_MAX_PLAINTEXT_LEN`, instead of dropping the whole frame (silent
/// telemetry loss). The common case — a frame already under budget — is left
/// byte-identical.
///
/// The cap is measured in SERIALIZED bytes (JSON escaping makes serialized
/// length differ from raw), so the stop condition is always a full reserialize
/// of the whole frame: that counts the envelope, the variable `Option<String>`
/// IDs, and any elision markers exactly. No separate margin constant is needed.
///
/// Termination is provable: each iteration elides the largest string leaf that
/// would STRICTLY shrink the serialized frame, then reserializes. Shrinkability
/// is re-evaluated against each leaf's CURRENT value, so a leaf already at its
/// retained floor can never be re-elided — the loop strictly decreases the
/// serialized length each pass and is bounded by the leaf count. When no leaf
/// can shrink the frame and it still overflows, the payload is replaced with a
/// tiny stub, which trivially fits. Monotone decrease, bounded below by the stub.
///
/// **Signature choice (`&mut`, double-serialize accepted):** on the common
/// under-budget path this serializes the frame once to decide it fits, then
/// `encrypt_observer_payload` serializes it again — one extra `to_string` of an
/// already-small frame. Reusing that string would mean changing buzz-core's
/// `encrypt_observer_payload` signature or adding a parallel encrypt path; both
/// are out of this change's scope (buzz-core stays untouched). The clean `&mut`
/// signature with one cheap redundant serialize is the deliberate tradeoff.
fn fit_observer_event_to_budget(event: &mut observer::ObserverEvent) {
    if serialized_len(event) <= OBSERVER_MAX_PLAINTEXT_LEN {
        return;
    }

    // Raw size of the payload we are about to trim, captured before mutation so
    // the stub's `originalBytes` reports source bytes discarded, not serialized
    // overflow — consistent with the per-leaf marker's raw byte count.
    let original_payload_bytes = activity::json_serialized_len(&event.payload);

    // Elide the largest shrinkable leaf, reserialize, repeat. Each successful
    // elision strictly shrinks the serialized frame, and a floored leaf can
    // never be re-elided, so the loop is bounded by the leaf count.
    while let Some(leaf) = largest_shrinkable_leaf(&mut event.payload) {
        elide_leaf(leaf);
        if serialized_len(event) <= OBSERVER_MAX_PLAINTEXT_LEN {
            return;
        }
    }

    // No leaf can shrink the frame further and it still overflows: replace the
    // whole payload with a stub that is trivially under-cap.
    event.payload = serde_json::json!({
        "elided": format!("{} payload too large", event.kind),
        "originalBytes": original_payload_bytes,
    });
}

fn serialized_len(event: &observer::ObserverEvent) -> usize {
    activity::json_serialized_len(event)
}

/// Find the longest string leaf that would STRICTLY shrink if elided, returning
/// a mutable handle to it. A leaf shrinks only if `head + marker + tail` is
/// shorter than its current value (the marker-pushback guard); a leaf already at
/// its retained floor fails this test and is skipped, which is what bounds the
/// loop. Returns `None` when no leaf can shrink.
fn largest_shrinkable_leaf(value: &mut serde_json::Value) -> Option<&mut serde_json::Value> {
    // First pass: find the byte length of the best candidate without holding a
    // borrow, then re-descend to return the matching mutable reference. Two
    // immutable-style passes keep the borrow checker happy without unsafe.
    let best_len = max_shrinkable_len(value)?;
    find_leaf_with_len(value, best_len)
}

/// Largest current length among string leaves that can strictly shrink.
fn max_shrinkable_len(value: &serde_json::Value) -> Option<usize> {
    match value {
        serde_json::Value::String(s) if leaf_shrinks(s) => Some(s.len()),
        serde_json::Value::String(_) => None,
        serde_json::Value::Array(items) => items.iter().filter_map(max_shrinkable_len).max(),
        serde_json::Value::Object(map) => map.values().filter_map(max_shrinkable_len).max(),
        _ => None,
    }
}

/// Return the first string leaf whose current length equals `target` and that
/// can strictly shrink. Used after `max_shrinkable_len` to re-acquire a mutable
/// borrow of the chosen leaf.
fn find_leaf_with_len(
    value: &mut serde_json::Value,
    target: usize,
) -> Option<&mut serde_json::Value> {
    match value {
        serde_json::Value::String(s) if s.len() == target && leaf_shrinks(s) => Some(value),
        serde_json::Value::Array(items) => items
            .iter_mut()
            .find_map(|item| find_leaf_with_len(item, target)),
        serde_json::Value::Object(map) => map
            .values_mut()
            .find_map(|item| find_leaf_with_len(item, target)),
        _ => None,
    }
}

/// True when eliding `s` to head + marker + tail yields a strictly shorter raw
/// string. The marker width grows with `N` (bytes removed), so a leaf only
/// marginally larger than the retained ends must NOT be touched.
fn leaf_shrinks(s: &str) -> bool {
    let (head_end, tail_start) = elision_boundaries(s);
    tail_start > head_end && {
        let removed = tail_start - head_end;
        head_end + elision_marker_len(removed) + (s.len() - tail_start) < s.len()
    }
}

/// Replace the middle of a string leaf with `…[elided N bytes]…`, keeping a head
/// and tail slice on UTF-8 char boundaries. `N` is RAW bytes removed.
fn elide_leaf(leaf: &mut serde_json::Value) {
    let serde_json::Value::String(s) = leaf else {
        return;
    };
    let (head_end, tail_start) = elision_boundaries(s);
    let removed = tail_start - head_end;
    let mut elided = String::with_capacity(head_end + 32 + (s.len() - tail_start));
    elided.push_str(&s[..head_end]);
    elided.push_str(&elision_marker(removed));
    elided.push_str(&s[tail_start..]);
    *s = elided;
}

fn elision_marker(removed_bytes: usize) -> String {
    format!("…[elided {removed_bytes} bytes]…")
}

fn elision_marker_len(removed_bytes: usize) -> usize {
    let digits = if removed_bytes == 0 {
        1
    } else {
        removed_bytes.ilog10() as usize + 1
    };
    "…[elided ".len() + digits + " bytes]…".len()
}

/// Byte offsets bounding the elided middle, snapped to char boundaries so we
/// never split a multi-byte char. Returns `(head_end, tail_start)` with
/// `head_end <= tail_start`.
fn elision_boundaries(s: &str) -> (usize, usize) {
    let head_end = floor_char_boundary(s, OBSERVER_LEAF_RETAIN_BYTES.min(s.len()));
    let tail_start = ceil_char_boundary(s, s.len().saturating_sub(OBSERVER_LEAF_RETAIN_BYTES));
    (head_end, tail_start.max(head_end))
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn serialize_observer_plaintext(
    mut event: observer::ObserverEvent,
) -> Result<zeroize::Zeroizing<String>, String> {
    // Trim oversized frames to fit the plaintext cap rather than letting
    // NIP-44 encryption reject and drop them whole (silent telemetry loss).
    fit_observer_event_to_budget(&mut event);
    let plaintext =
        zeroize::Zeroizing::new(serde_json::to_string(&event).map_err(|error| error.to_string())?);
    if plaintext.len() > OBSERVER_MAX_PLAINTEXT_LEN {
        return Err(format!(
            "observer plaintext exceeds {OBSERVER_MAX_PLAINTEXT_LEN} bytes (got {})",
            plaintext.len()
        ));
    }
    Ok(plaintext)
}

async fn publish_relay_observer_plaintext(
    publisher: &RelayEventPublisher,
    keys: &nostr::Keys,
    agent_pubkey_hex: &str,
    recipient_pubkey_hex: &str,
    recipient_pubkey: &PublicKey,
    plaintext: &str,
) {
    let encrypted = match nostr::nips::nip44::encrypt(
        keys.secret_key(),
        recipient_pubkey,
        plaintext,
        nostr::nips::nip44::Version::V2,
    ) {
        Ok(encrypted) => encrypted,
        Err(error) => {
            tracing::warn!("failed to encrypt relay observer event: {error}");
            return;
        }
    };
    let builder = match buzz_sdk::build_agent_observer_frame(
        recipient_pubkey_hex,
        agent_pubkey_hex,
        OBSERVER_FRAME_TELEMETRY,
        &encrypted,
    ) {
        Ok(builder) => builder,
        Err(error) => {
            tracing::warn!("failed to build relay observer event: {error}");
            return;
        }
    };
    let signed = match builder.sign_with_keys(keys) {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!("failed to sign relay observer event: {error}");
            return;
        }
    };
    if let Err(error) = publisher.publish_event(signed).await {
        tracing::warn!("relay observer event dropped: {error}");
    }
}

/// Maximum age (seconds) for an observer control frame to be considered fresh.
const OBSERVER_CONTROL_FRESHNESS_SECS: i64 = 300;

/// Build gateway access when this harness may honour owner-delegated gateways:
/// strict owner mode with a resolved owner and a bound channel thread.
/// Direct-message and unbound sessions never delegate telemetry or control.
fn gateway_access_for(
    config: &Config,
    owner_hex: Option<&str>,
    rest: relay::RestClient,
) -> Option<Arc<gateway::GatewayAccess>> {
    if !matches!(config.respond_to, RespondTo::Owner)
        || !matches!(
            config.bound_session,
            Some(config::BoundSession::Thread { .. })
        )
    {
        return None;
    }
    let owner = PublicKey::from_hex(owner_hex?).ok()?;
    Some(Arc::new(gateway::GatewayAccess::new(
        owner,
        config.keys.public_key(),
        rest,
        config.bound_session.as_ref()?.channel_id(),
    )))
}

/// The sender of an observer control frame when it is a live gateway of this
/// agent's owner, else `None`. The owner's own frames and every lookup
/// failure yield `None`; the handler then accepts only the owner.
async fn delegated_control_sender(
    gateways: Option<&gateway::GatewayAccess>,
    event: &nostr::Event,
    owner_pubkey_hex: &str,
) -> Option<PublicKey> {
    let gateways = gateways?;
    if event.pubkey.to_hex() == owner_pubkey_hex {
        return None;
    }
    match gateways.is_live(&event.pubkey).await {
        Ok(true) => Some(event.pubkey),
        Ok(false) => None,
        Err(error) => {
            tracing::warn!(sender = %event.pubkey, "observer control gateway check failed: {error}");
            None
        }
    }
}

/// Verify one observer control frame and return its decrypted payload when
/// the sender may issue it: the owner may send any command; the verified live
/// gateway named by `gateway` may send only `cancel_turn`.
fn authorized_control_payload(
    keys: &nostr::Keys,
    event: &nostr::Event,
    owner_pubkey_hex: &str,
    gateway: Option<PublicKey>,
) -> Option<serde_json::Value> {
    // Defense-in-depth: verify signature even though the relay already checked.
    if let Err(e) = buzz_core::verify_event(event) {
        tracing::warn!(error = %e, "observer control frame failed signature verification");
        return None;
    }

    let from_gateway = gateway == Some(event.pubkey);
    // Defense-in-depth: verify the sender is the resolved owner or the
    // verified live gateway.
    if event.pubkey.to_hex() != owner_pubkey_hex && !from_gateway {
        tracing::warn!(
            sender = %event.pubkey,
            expected = %owner_pubkey_hex,
            "observer control frame from non-owner — dropping"
        );
        return None;
    }

    // Freshness: reject stale/replayed frames outside ±5 minute window.
    let now = chrono::Utc::now().timestamp();
    let event_ts = event.created_at.as_secs() as i64;
    if (event_ts - now).unsigned_abs() > OBSERVER_CONTROL_FRESHNESS_SECS as u64 {
        tracing::warn!(
            event_ts,
            now,
            "observer control frame outside freshness window — dropping"
        );
        return None;
    }

    let payload = match decrypt_observer_payload::<serde_json::Value>(keys, event) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!("failed to decrypt observer control frame: {error}");
            return None;
        }
    };

    let command_type = payload.get("type").and_then(|value| value.as_str());
    if from_gateway && command_type != Some("cancel_turn") {
        tracing::warn!(
            sender = %event.pubkey,
            command = ?command_type,
            "gateway observer control is limited to cancel_turn — dropping"
        );
        return None;
    }
    Some(payload)
}

/// Handle one observer control frame from the owner or, when `gateway` names
/// its verified sender, from a live owner-delegated gateway. A gateway may
/// only `cancel_turn`: model switches change the owner's cost and settings,
/// and project announcements publish owner-authored content.
#[allow(clippy::too_many_arguments)]
fn handle_relay_observer_control_event(
    keys: &nostr::Keys,
    event: nostr::Event,
    pool: &mut AgentPool,
    observer: Option<&observer::ObserverHandle>,
    owner_pubkey_hex: &str,
    gateway: Option<PublicKey>,
    event_publisher: RelayEventPublisher,
    binding: Option<&config::BoundSession>,
) {
    let Some(payload) = authorized_control_payload(keys, &event, owner_pubkey_hex, gateway) else {
        return;
    };
    let command_type = payload.get("type").and_then(|value| value.as_str());
    match command_type {
        Some("cancel_turn") => {
            handle_cancel_turn_control(&payload, pool, observer, binding);
        }
        Some("switch_model") => {
            handle_switch_model_control(
                &payload,
                pool,
                observer,
                binding.map(config::BoundSession::channel_id),
            );
        }
        Some("publish_project_owner_announcements") => {
            handle_publish_project_owner_announcements_control(
                &payload,
                keys,
                observer,
                event_publisher,
            );
        }
        _ => {
            tracing::debug!(payload = %payload, "ignoring unknown observer control frame");
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectOwnerAnnouncementControl {
    request_id: String,
    announcements: Vec<ProjectOwnerAnnouncementTemplate>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectOwnerAnnouncementTemplate {
    kind: u16,
    content: String,
    created_at: Option<u64>,
    tags: Vec<Vec<String>>,
}

fn handle_publish_project_owner_announcements_control(
    payload: &serde_json::Value,
    keys: &nostr::Keys,
    observer: Option<&observer::ObserverHandle>,
    publisher: RelayEventPublisher,
) {
    let Ok(control) = <ProjectOwnerAnnouncementControl as serde::Deserialize>::deserialize(payload)
    else {
        tracing::warn!("project announcement control frame has an invalid payload");
        return;
    };
    if Uuid::parse_str(&control.request_id).is_err()
        || control.announcements.is_empty()
        || control.announcements.len() > 2
    {
        tracing::warn!("project announcement control frame has invalid request metadata");
        return;
    }

    let keys = keys.clone();
    let observer = observer.cloned();
    tokio::spawn(async move {
        let events = match build_project_owner_announcement_events(control.announcements, &keys) {
            Ok(events) => events,
            Err(error) => {
                emit_project_owner_control_result(
                    observer.as_ref(),
                    &control.request_id,
                    "error",
                    &[],
                    Some(error.to_string()),
                );
                return;
            }
        };
        let mut published_events = Vec::with_capacity(events.len());
        for event in events {
            if let Err(error) = publisher.publish_event(event.clone()).await {
                emit_project_owner_control_result(
                    observer.as_ref(),
                    &control.request_id,
                    "error",
                    &published_events,
                    Some(format!("publish project announcement: {error}")),
                );
                return;
            }
            published_events.push(event);
        }
        emit_project_owner_control_result(
            observer.as_ref(),
            &control.request_id,
            "ok",
            &published_events,
            None,
        );
    });
}

fn build_project_owner_announcement_events(
    announcements: Vec<ProjectOwnerAnnouncementTemplate>,
    keys: &nostr::Keys,
) -> Result<Vec<nostr::Event>> {
    let now = nostr::Timestamp::now().as_secs();
    announcements
        .into_iter()
        .map(|template| {
            if !matches!(template.kind, 30_617 | 30_621) {
                anyhow::bail!("unsupported project announcement kind");
            }
            if !template.tags.iter().any(|tag| {
                tag.first().is_some_and(|value| value == "d")
                    && tag.get(1).is_some_and(|value| !value.trim().is_empty())
            }) {
                anyhow::bail!("project announcement is missing its address");
            }
            let tags = template
                .tags
                .into_iter()
                .map(|tag| {
                    nostr::Tag::parse(tag)
                        .map_err(|error| anyhow::anyhow!("invalid project tag: {error}"))
                })
                .collect::<Result<Vec<_>>>()?;
            let created_at = template.created_at.unwrap_or(now);
            if created_at > now.saturating_add(300) {
                anyhow::bail!("project announcement timestamp is too far in the future");
            }
            nostr::EventBuilder::new(nostr::Kind::Custom(template.kind), template.content)
                .tags(tags)
                .custom_created_at(nostr::Timestamp::from(created_at))
                .sign_with_keys(keys)
                .map_err(|error| anyhow::anyhow!("sign project announcement: {error}"))
        })
        .collect()
}

fn emit_project_owner_control_result(
    observer: Option<&observer::ObserverHandle>,
    request_id: &str,
    status: &str,
    events: &[nostr::Event],
    error: Option<String>,
) {
    let Some(observer) = observer else {
        return;
    };
    observer.emit(
        "control_result",
        None,
        &observer::ObserverContext {
            channel_id: None,
            session_id: None,
            turn_id: None,
            started_at: None,
        },
        serde_json::json!({
            "type": "publish_project_owner_announcements",
            "requestId": request_id,
            "status": status,
            "events": events,
            "error": error,
        }),
    );
}

/// Read a channel control frame's `channelId`. A bound harness refuses every
/// channel except its bound one.
fn control_frame_channel_id(
    payload: &serde_json::Value,
    frame: &str,
    bound_channel: Option<Uuid>,
) -> Option<Uuid> {
    let Some(channel_id) = payload
        .get("channelId")
        .and_then(|value| value.as_str())
        .and_then(|value| value.parse::<Uuid>().ok())
    else {
        tracing::warn!("observer {frame} control frame missing valid channelId");
        return None;
    };
    if bound_channel.is_some_and(|bound| bound != channel_id) {
        tracing::warn!(
            channel_id = %channel_id,
            "observer {frame} control frame outside the bound session — dropping"
        );
        return None;
    }
    Some(channel_id)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelTarget {
    channel_id: Uuid,
    thread_root_event_id: String,
    turn_id: Option<String>,
}

impl CancelTarget {
    fn matches(&self, task: &pool::TaskMeta) -> bool {
        let Some(scope) = task.scope.as_ref() else {
            return false;
        };
        if scope.channel_id() != self.channel_id
            || self
                .turn_id
                .as_ref()
                .is_some_and(|turn| turn != &task.turn_id)
        {
            return false;
        }
        match scope.root_event_id() {
            Some(root) => root == self.thread_root_event_id,
            // DM and channel-policy tasks do not retain a root. Only the
            // exact turn observed for this signed prompt can identify one.
            None => self.turn_id.is_some(),
        }
    }
}

fn handle_cancel_turn_control(
    payload: &serde_json::Value,
    pool: &mut AgentPool,
    observer: Option<&observer::ObserverHandle>,
    binding: Option<&config::BoundSession>,
) {
    // Independent Sandboxes for one provider all receive this frame. Only
    // the addressed task may signal or acknowledge it, even during rollout.
    let (channel_id, status) = if let Some(raw) = payload.get("target") {
        let Ok(target) = <CancelTarget as serde::Deserialize>::deserialize(raw) else {
            return;
        };
        let root = &target.thread_root_event_id;
        if payload.get("channelId").is_some()
            || root.len() != 64
            || !root
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return;
        }
        let Some(task) = pool.task_map_mut().values_mut().find(|task| {
            target.matches(task)
                && binding.is_none_or(|b| task.scope.as_ref().is_some_and(|s| b.accepts(s)))
        }) else {
            return;
        };
        let Some(tx) = task.control_tx.take() else {
            return;
        };
        let status = if tx.send(ControlSignal::Cancel).is_ok() {
            "sent"
        } else {
            "no_active_turn"
        };
        (target.channel_id, status)
    } else {
        // Channel-only desktop controls cannot identify a bound thread.
        if binding
            .and_then(config::BoundSession::thread_root)
            .is_some()
        {
            return;
        }
        let Some(channel_id) = control_frame_channel_id(
            payload,
            "cancel_turn",
            binding.map(config::BoundSession::channel_id),
        ) else {
            return;
        };
        let status = if pool.channel_control_is_ambiguous(channel_id) {
            "ambiguous_target"
        } else if signal_in_flight_task(pool, channel_id, ControlSignal::Cancel) {
            "sent"
        } else {
            "no_active_turn"
        };
        (channel_id, status)
    };
    if let Some(observer) = observer {
        observer.emit(
            "control_result",
            None,
            &observer::ObserverContext {
                channel_id: Some(channel_id.to_string()),
                session_id: None,
                turn_id: None,
                started_at: None,
            },
            serde_json::json!({
                "type": "cancel_turn",
                "status": status,
                "requestId": payload.get("requestId"),
            }),
        );
    }
}

/// Handle a `switch_model` control frame (Phase 3a, Option ii).
///
/// Busy path: deliver `SwitchModel` over the in-flight task's oneshot — the
/// task cancels the turn, sets `desired_model`, and requeues the batch so it
/// re-runs on a fresh session under the new model. A catalog miss surfaces
/// post-cancel via `create_session_and_apply_model` (the turn restarts on the
/// unchanged model + an `unsupported_model` result).
///
/// Idle path: validate against the cached catalog *before* invalidating
/// (pre-cancel guard), then set `desired_model` + invalidate. The override
/// takes visible effect on the agent's next turn.
fn handle_switch_model_control(
    payload: &serde_json::Value,
    pool: &mut AgentPool,
    observer: Option<&observer::ObserverHandle>,
    bound_channel: Option<Uuid>,
) {
    let Some(channel_id) = control_frame_channel_id(payload, "switch_model", bound_channel) else {
        return;
    };
    let Some(model_id) = payload.get("modelId").and_then(|value| value.as_str()) else {
        tracing::warn!("observer switch_model control frame missing modelId");
        return;
    };
    // Opaque per-pick correlator, echoed on every result frame so the Desktop
    // can ignore a replayed result for an earlier pick. Optional: absent on
    // older Desktop clients, in which case the frames simply carry no id.
    let request_id = payload
        .get("requestId")
        .and_then(|value| value.as_str())
        .map(str::to_string);

    // A turn is in flight for this channel iff a task_map entry exists. The
    // agent is moved out of the pool during a turn, so the control oneshot is
    // the only reachable lever; an idle channel has no such entry.
    let turn_in_flight = pool
        .task_map()
        .values()
        .any(|m| m.channel_id == Some(channel_id));

    let status = if pool.channel_control_is_ambiguous(channel_id) {
        // The Desktop protocol names channels, not sessions. Never switch one
        // arbitrary sibling and report a channel-wide success.
        "ambiguous_target"
    } else if turn_in_flight {
        // Busy path: deliver over the oneshot. `false` means the oneshot was
        // already consumed this turn (a prior cancel/interrupt) — the turn is
        // already ending, so the switch cannot land on it.
        if signal_in_flight_task(
            pool,
            channel_id,
            ControlSignal::SwitchModel {
                model_id: model_id.to_string(),
                request_id: request_id.clone(),
            },
        ) {
            "sent"
        } else {
            "turn_ending"
        }
    } else {
        // Idle path: validate against the cached catalog before invalidating.
        match pool.switch_idle_agent_model(channel_id, model_id, request_id.clone()) {
            IdleSwitchResult::AmbiguousTarget => "ambiguous_target",
            IdleSwitchResult::Switched => "switched",
            IdleSwitchResult::UnsupportedModel => "unsupported_model",
            IdleSwitchResult::NoIdleAgent => "no_active_turn",
        }
    };

    if let Some(observer) = observer {
        observer.emit(
            "control_result",
            None,
            &observer::ObserverContext {
                channel_id: Some(channel_id.to_string()),
                session_id: None,
                turn_id: None,
                started_at: None,
            },
            serde_json::json!({
                "type": "switch_model",
                "status": status,
                "modelId": model_id,
                // Echo the correlator on the immediate ack so a `sent` /
                // `turn_ending` / idle-path terminal frame matches the pick.
                "requestId": request_id,
            }),
        );
    }
}

/// Maximum crashes in a 60-second window before a slot's circuit opens.
const CIRCUIT_BREAKER_THRESHOLD: usize = 3;
/// Window for circuit-breaker crash counting.
const CIRCUIT_BREAKER_WINDOW: Duration = Duration::from_secs(60);
/// Cooldown before a tripped circuit breaker allows a probe respawn.
const CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(300); // 5 minutes
/// Base backoff delay for respawn (doubles per recent crash, capped at 30s).
const RESPAWN_BASE_DELAY: Duration = Duration::from_secs(1);
/// Maximum respawn backoff delay.
const RESPAWN_MAX_DELAY: Duration = Duration::from_secs(30);

/// Per-slot circuit breaker state.
///
/// `crash_times` holds timestamps of recent crashes within `CIRCUIT_BREAKER_WINDOW`.
/// `open_until` is set when the threshold is hit; the circuit stays open until that
/// instant, then allows one probe respawn (half-open). If the probe crashes, the
/// circuit re-opens for another `CIRCUIT_BREAKER_COOLDOWN` period.
///
/// All state transitions go through methods on this struct — callers never
/// manipulate `crash_times` or `open_until` directly.
struct SlotCircuit {
    crash_times: Vec<std::time::Instant>,
    open_until: Option<std::time::Instant>,
    /// True while a background respawn/refill task is in flight for this slot.
    /// Prevents duplicate spawns from maintenance ticks that fire before the
    /// previous spawn_and_init completes.
    respawn_in_flight: bool,
}

/// Result of [`SlotCircuit::record_crash`].
enum CrashVerdict {
    /// Respawn is allowed after sleeping for this duration (jittered backoff).
    Respawn(Duration),
    /// Circuit is open — do not respawn.
    CircuitOpen,
    /// Circuit was open but cooldown has elapsed — one probe respawn is allowed
    /// (no backoff sleep). If the probe crashes, the next `record_crash` will
    /// immediately re-open the circuit.
    HalfOpenProbe,
}

impl SlotCircuit {
    /// Record a crash and decide whether to respawn.
    ///
    /// This is the **single canonical path** for all crash → respawn decisions.
    /// Called by `respawn_agent_into`, `recover_panicked_agent`, and slot refill.
    fn record_crash(&mut self) -> CrashVerdict {
        let now = std::time::Instant::now();

        // Half-open: cooldown elapsed → allow one probe.
        if let Some(open_until) = self.open_until {
            if now >= open_until {
                // Pre-seed crash_times to threshold-1 so that if the probe
                // itself crashes on the *next* call, the threshold is hit
                // immediately and the circuit re-opens. This implements a
                // "prove stability for one full window" policy.
                self.crash_times.clear();
                for _ in 0..(CIRCUIT_BREAKER_THRESHOLD - 1) {
                    self.crash_times.push(now);
                }
                self.open_until = None;
                return CrashVerdict::HalfOpenProbe;
            } else {
                return CrashVerdict::CircuitOpen;
            }
        }

        // Record this crash and prune old entries.
        self.crash_times.push(now);
        self.crash_times
            .retain(|&t| now.duration_since(t) < CIRCUIT_BREAKER_WINDOW);

        let recent = self.crash_times.len();

        if recent >= CIRCUIT_BREAKER_THRESHOLD {
            self.open_until = Some(now + CIRCUIT_BREAKER_COOLDOWN);
            return CrashVerdict::CircuitOpen;
        }

        // Exponential backoff: 1s * 2^(recent-1), capped at 30s, with ±20% jitter.
        let base = RESPAWN_BASE_DELAY.saturating_mul(1u32 << (recent - 1).min(5));
        let capped = base.min(RESPAWN_MAX_DELAY);
        let jitter = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as f64)
            / 1_000_000_000.0; // 0.0..1.0
        let factor = 0.8 + jitter * 0.4; // 0.8..1.2
        CrashVerdict::Respawn(capped.mul_f64(factor))
    }

    /// Mark a spawn failure — opens the circuit so the slot isn't retried
    /// on every heartbeat tick. Uses fresh `Instant::now()` so spawn latency
    /// doesn't shorten the effective cooldown.
    fn mark_spawn_failed(&mut self) {
        self.open_until = Some(std::time::Instant::now() + CIRCUIT_BREAKER_COOLDOWN);
    }

    /// Check if an empty slot can be refilled. Unlike `record_crash`, this
    /// does NOT record a new crash — it only checks whether the circuit
    /// allows a respawn attempt.
    ///
    /// Returns `true` if respawn is allowed. For half-open probes, pre-seeds
    /// crash_times so the next crash re-opens immediately. For normal refills
    /// (no circuit was ever opened), crash history is preserved so the breaker
    /// can still trip if the refilled agent crashes quickly.
    fn can_refill(&mut self) -> bool {
        let now = std::time::Instant::now();
        match self.open_until {
            Some(open_until) => {
                if now >= open_until {
                    // Half-open probe: pre-seed crash_times.
                    self.crash_times.clear();
                    for _ in 0..(CIRCUIT_BREAKER_THRESHOLD - 1) {
                        self.crash_times.push(now);
                    }
                    self.open_until = None;
                    true
                } else {
                    false // cooldown not elapsed
                }
            }
            None => true, // no circuit open — normal refill, preserve crash history
        }
    }
}

/// True if any slot has a respawn task in flight. Used to prevent premature
/// "all agents dead" exits — a respawning agent may succeed in seconds.
fn any_respawn_in_flight(crash_history: &[SlotCircuit]) -> bool {
    crash_history.iter().any(|s| s.respawn_in_flight)
}

/// Result of a background respawn task.
struct RespawnResult {
    index: usize,
    /// Tuple: (initialized client, protocol version, agent name).
    result: Result<(AcpClient, u32, String)>,
}

/// Outcome of a non-cancelling steer attempt, forwarded from a per-attempt
/// watcher task (which awaits the `SteerRequest.ack_tx` oneshot) back to
/// the main loop's `select!`. The main loop drives queue side-effects from
/// this — it cannot await the oneshot itself without blocking the relay
/// stream.
///
/// Carries enough identity to operate on the right withheld event in
/// `EventQueue::withheld_native_steer`: `channel_id` is the routing key,
/// `event_id` is the hex id of the single event the steer carried.
struct SteerAckEvent {
    channel_id: Uuid,
    /// Session scope of the steered event — the queue-side withhold/release
    /// and deadline extension target this, not the whole channel.
    scope: scope::SessionScope,
    /// Exact task and in-flight lease generation that accepted the steer, so a
    /// delayed ack cannot extend a replacement turn's deadline on the same scope.
    target: pool::SteerTarget,
    event_id: String,
    /// `Ok` if the read loop sent any of the locked `SteerAck` variants.
    /// `Err` if the oneshot was dropped without a send — should not happen
    /// under the current read-loop drains, but if it ever does the main
    /// loop treats it as `PromptCompletedNeutral` (release withheld, no
    /// fallback signal) to avoid leaking the withheld event.
    ack: std::result::Result<pool::SteerAck, tokio::sync::oneshot::error::RecvError>,
}

/// RAII guard that ensures a `RespawnResult` is sent even if the task panics.
/// Without this, a panicked respawn task would leave `respawn_in_flight = true`
/// permanently, silently losing the slot forever.
struct RespawnGuard {
    index: usize,
    tx: mpsc::Sender<RespawnResult>,
    sent: bool,
}

impl RespawnGuard {
    fn new(index: usize, tx: mpsc::Sender<RespawnResult>) -> Self {
        Self {
            index,
            tx,
            sent: false,
        }
    }

    /// Send the result and disarm the guard. Uses `try_send` (sync) so there
    /// is no await boundary between marking `sent` and actually enqueueing —
    /// cancellation cannot slip between the two.
    fn send(mut self, result: Result<(AcpClient, u32, String)>) {
        // Invariant: try_send succeeds because the channel capacity equals the
        // slot count, and respawn_in_flight guarantees at most one outstanding
        // result per slot. If this ever fails, the channel sizing or the
        // respawn_in_flight guard has drifted — that's a bug, not a transient.
        match self.tx.try_send(RespawnResult {
            index: self.index,
            result,
        }) {
            Ok(()) => self.sent = true,
            Err(e) => {
                tracing::error!(
                    agent = self.index,
                    "respawn result channel full or closed: {e}"
                );
                // Drop will fire and send a failure result as fallback.
            }
        }
    }
}

impl Drop for RespawnGuard {
    fn drop(&mut self) {
        if !self.sent {
            tracing::error!(
                agent = self.index,
                "respawn task exited without sending result — sending failure"
            );
            // Best-effort: try_send in Drop (can't await).
            let _ = self.tx.try_send(RespawnResult {
                index: self.index,
                result: Err(anyhow::anyhow!("respawn task panicked or was cancelled")),
            });
        }
    }
}

//
// Sync env-var propagation must run before the tokio runtime starts so that
// any child processes inherit the correct environment. This must happen in the
// sync entry point — `std::env::set_var` is only safe before tokio spawns
// worker threads (Rust 2024 edition safety requirement).

fn inactivity_expired(
    last_activity: tokio::time::Instant,
    now: tokio::time::Instant,
    bound: Duration,
    turn_in_flight: bool,
) -> bool {
    !bound.is_zero() && !turn_in_flight && now.duration_since(last_activity) >= bound
}

/// Whether a woken lazy pool may be torn back down to the empty-slot state.
///
/// True only when the pool is ready, the idle bound has elapsed with no
/// dispatched turn or heartbeat in flight and no in-flight prompt tasks, no
/// work is queued, and no wake/respawn task is running. The queue and task
/// gates make teardown race-safe with enqueue/wake: an event that landed in
/// the queue (or a wake/respawn already in flight) blocks this decision, so a
/// queued batch is never stranded — the caller's next loop iteration will
/// dispatch or wake it instead.
#[allow(clippy::too_many_arguments)]
fn idle_pool_sleep_due(
    pool_ready: bool,
    last_activity: tokio::time::Instant,
    now: tokio::time::Instant,
    bound: Duration,
    turn_in_flight: bool,
    prompt_tasks_in_flight: bool,
    work_queued: bool,
    wake_or_respawn_in_flight: bool,
) -> bool {
    pool_ready
        && !work_queued
        && !prompt_tasks_in_flight
        && !wake_or_respawn_in_flight
        && inactivity_expired(last_activity, now, bound, turn_in_flight)
}

#[cfg(test)]
mod inactivity_tests {
    use super::*;

    #[test]
    fn zero_disables_expiry_and_in_flight_turns_defer_it() {
        let started = tokio::time::Instant::now();
        let after_bound = started + Duration::from_secs(61);

        assert!(!inactivity_expired(
            started,
            after_bound,
            Duration::ZERO,
            false
        ));
        assert!(!inactivity_expired(
            started,
            after_bound,
            Duration::from_secs(60),
            true
        ));
        assert!(inactivity_expired(
            started,
            after_bound,
            Duration::from_secs(60),
            false
        ));
    }

    #[test]
    fn dispatched_activity_restarts_the_inactivity_bound() {
        let started = tokio::time::Instant::now();
        let dispatched = started + Duration::from_secs(50);
        let checked = started + Duration::from_secs(61);

        assert!(!inactivity_expired(
            dispatched,
            checked,
            Duration::from_secs(60),
            false
        ));
    }
}

#[cfg(test)]
mod idle_pool_sleep_tests {
    use super::*;

    // The all-clear baseline: pool ready, bound elapsed, nothing busy or
    // queued. Every negative case below flips exactly one gate off this.
    fn ready_after_bound() -> (tokio::time::Instant, tokio::time::Instant, Duration) {
        let started = tokio::time::Instant::now();
        (
            started,
            started + Duration::from_secs(61),
            Duration::from_secs(60),
        )
    }

    #[test]
    fn sleeps_when_ready_idle_and_quiet() {
        let (last, now, bound) = ready_after_bound();
        assert!(idle_pool_sleep_due(
            true, last, now, bound, false, false, false, false
        ));
    }

    #[test]
    fn zero_bound_never_sleeps() {
        let (last, now, _) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            true,
            last,
            now,
            Duration::ZERO,
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn not_ready_never_sleeps() {
        // A still-sleeping (or waking) pool must not "re-sleep".
        let (last, now, bound) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            false, last, now, bound, false, false, false, false
        ));
    }

    #[test]
    fn active_turn_defers_sleep() {
        let (last, now, bound) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            true, last, now, bound, true, false, false, false
        ));
    }

    #[test]
    fn in_flight_prompt_task_defers_sleep() {
        let (last, now, bound) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            true, last, now, bound, false, true, false, false
        ));
    }

    #[test]
    fn queued_work_at_boundary_defers_sleep() {
        // Enqueue-at-teardown protection: a batch sitting in the queue blocks
        // teardown so it is never stranded — the loop dispatches it instead.
        let (last, now, bound) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            true, last, now, bound, false, false, true, false
        ));
    }

    #[test]
    fn wake_or_respawn_in_flight_defers_sleep() {
        let (last, now, bound) = ready_after_bound();
        assert!(!idle_pool_sleep_due(
            true, last, now, bound, false, false, false, true
        ));
    }

    #[test]
    fn recent_activity_defers_sleep() {
        // Activity 50s ago under a 60s bound: not yet idle.
        let started = tokio::time::Instant::now();
        let recent = started + Duration::from_secs(50);
        let now = started + Duration::from_secs(59);
        assert!(!idle_pool_sleep_due(
            true,
            recent,
            now,
            Duration::from_secs(60),
            false,
            false,
            false,
            false
        ));
    }

    fn slot(respawn_in_flight: bool) -> SlotCircuit {
        SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight,
        }
    }

    // The call-site signal for the `wake_or_respawn_in_flight` gate is
    // `any_respawn_in_flight(&crash_history)`, NOT `!respawn_tasks.is_empty()`.
    // Regression for the PR #5682 review blocker: completed respawn tasks are
    // never joined from the `respawn_tasks` JoinSet (their payloads arrive
    // out-of-band via `respawn_rx`), so `!is_empty()` stays true forever after
    // the first refill/crash recovery and the pool could never re-sleep. The
    // authoritative signal clears per-slot when the payload is received.
    #[test]
    fn respawn_in_flight_signal_gates_then_clears_for_sleep() {
        let (last, now, bound) = ready_after_bound();

        // A respawn in flight for any slot defers sleep.
        let busy = [slot(false), slot(true), slot(false)];
        assert!(any_respawn_in_flight(&busy));
        assert!(!idle_pool_sleep_due(
            true,
            last,
            now,
            bound,
            false,
            false,
            false,
            any_respawn_in_flight(&busy),
        ));

        // Once the respawn completes (payload received → flag cleared), the
        // signal goes false and the otherwise-quiet pool becomes sleep-eligible
        // — even though a naive `!JoinSet.is_empty()` would still be stuck true.
        let quiet = [slot(false), slot(false), slot(false)];
        assert!(!any_respawn_in_flight(&quiet));
        assert!(idle_pool_sleep_due(
            true,
            last,
            now,
            bound,
            false,
            false,
            false,
            any_respawn_in_flight(&quiet),
        ));
    }

    // The reaper (`respawn_tasks.join_next().now_or_never()` loop) must drain
    // completed handles so the JoinSet does not grow without bound and so
    // `!respawn_tasks.is_empty()` cannot become a permanent busy bit if anyone
    // ever reintroduces it as the gate signal.
    #[tokio::test]
    async fn completed_respawn_tasks_are_reaped_from_the_joinset() {
        let mut respawn_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        respawn_tasks.spawn(async {});
        respawn_tasks.spawn(async {});
        // Let both tasks run to completion.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        // The reaper drains finished handles non-blockingly.
        while respawn_tasks.join_next().now_or_never().flatten().is_some() {}

        assert!(
            respawn_tasks.is_empty(),
            "completed respawn tasks must be reaped so the set does not wedge \
             the idle-sleep gate or grow unbounded"
        );
    }
}

/// Default oldest a caller-supplied replay floor may reach back from startup
/// (`--replay-floor-max-age`). Bounds the stale-event burst when a spawn
/// request sat around (e.g. the desktop slept between the send and this
/// spawn actually running).
#[cfg(test)]
const REPLAY_FLOOR_MAX_AGE_SECS: u64 = 15 * 60;

/// Resolve the startup watermark from process-start time and an optional
/// replay floor (`--replay-floor` / `BUZZ_ACP_REPLAY_FLOOR`).
///
/// A publish-first mention send publishes the triggering message BEFORE this
/// harness spawns, so the watermark must reach back to the send timestamp for
/// the first REQ (`since = watermark − 5s`) to replay that message. Floors
/// older than `max_age` seconds clamp to that bound; floors in
/// the future clamp to `now` (a skewed sender must not push the watermark
/// forward past startup and re-open the blind spot the watermark closes).
fn startup_watermark_with_floor(now_unix: u64, replay_floor: Option<u64>, max_age: u64) -> u64 {
    match replay_floor {
        Some(floor) => floor.clamp(now_unix.saturating_sub(max_age), now_unix),
        None => now_unix,
    }
}

#[cfg(test)]
mod replay_floor_tests {
    use super::{startup_watermark_with_floor, REPLAY_FLOOR_MAX_AGE_SECS};

    const NOW: u64 = 1_700_000_000;

    #[test]
    fn no_floor_keeps_startup_time() {
        assert_eq!(
            startup_watermark_with_floor(NOW, None, REPLAY_FLOOR_MAX_AGE_SECS),
            NOW
        );
    }

    #[test]
    fn recent_floor_moves_watermark_back_to_the_send_timestamp() {
        // The publish-first case: message sent 4s before the harness booted.
        assert_eq!(
            startup_watermark_with_floor(NOW, Some(NOW - 4), REPLAY_FLOOR_MAX_AGE_SECS),
            NOW - 4
        );
    }

    #[test]
    fn stale_floor_clamps_to_the_max_age_bound() {
        assert_eq!(
            startup_watermark_with_floor(
                NOW,
                Some(NOW - REPLAY_FLOOR_MAX_AGE_SECS - 1),
                REPLAY_FLOOR_MAX_AGE_SECS
            ),
            NOW - REPLAY_FLOOR_MAX_AGE_SECS
        );
    }

    #[test]
    fn future_floor_is_ignored() {
        assert_eq!(
            startup_watermark_with_floor(NOW, Some(NOW + 60), REPLAY_FLOOR_MAX_AGE_SECS),
            NOW
        );
    }

    #[test]
    fn early_epoch_now_does_not_underflow() {
        assert_eq!(
            startup_watermark_with_floor(10, Some(0), REPLAY_FLOOR_MAX_AGE_SECS),
            0
        );
    }

    /// A usage-limit continuation replays its failed request even when the
    /// request is older than the default bound.
    #[test]
    fn a_raised_max_age_keeps_an_older_floor() {
        let floor = NOW - 2 * 60 * 60;
        assert_eq!(
            startup_watermark_with_floor(NOW, Some(floor), 3 * 60 * 60),
            floor
        );
    }
}

pub fn run() -> Result<()> {
    let argv0 = std::env::args().next().unwrap_or_default();
    match std::path::Path::new(&argv0)
        .file_stem()
        .and_then(|name| name.to_str())
    {
        Some("git-credential-nostr") => std::process::exit(git_credential_nostr::run()),
        Some("git-sign-nostr") => std::process::exit(git_sign_nostr::run()),
        _ => {}
    }
    config::propagate_legacy_env_vars();
    if is_subcommand("run") {
        let runtime = tokio::runtime::Runtime::new()?;
        let code = runtime.block_on(run_task::run());
        // stdin/file reads can leave a blocking worker pending (for example an
        // open pipe). Bound runtime shutdown; process exit retires those workers.
        runtime.shutdown_timeout(Duration::from_millis(100));
        std::process::exit(code);
    }
    tokio_main()
}

#[tokio::main]
async fn tokio_main() -> Result<()> {
    // Install the ring crypto provider for rustls (required for wss:// connections).
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");
    if is_subcommand("models") {
        // Strip the subcommand token so clap doesn't reject it as a positional.
        // Keeps argv[0] (binary name) and passes everything after the subcommand.
        let filtered: Vec<String> = std::env::args()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, a)| a)
            .collect();
        let args = ModelsArgs::parse_from(&filtered);
        return run_models(args).await;
    }

    if is_subcommand("auth-methods") {
        let filtered: Vec<String> = std::env::args()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, a)| a)
            .collect();
        let args = AuthMethodsArgs::parse_from(&filtered);
        return run_auth_methods(args).await;
    }

    if is_subcommand("authenticate") {
        let filtered: Vec<String> = std::env::args()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, a)| a)
            .collect();
        let args = AuthenticateArgs::parse_from(&filtered);
        return run_authenticate(args).await;
    }

    // Parse before installing the subscriber (its format depends on
    // `--activity-log`), but validate after, so config warnings are not lost.
    let args = config::CliArgs::parse();
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("buzz_acp=info"));
    // Stdout is the ACP transport when buzz-acp is launched as an agent
    // command; every diagnostic, including platform activity, uses stderr.
    if args.activity_log {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(filter.add_directive("buzz_acp::activity=info".parse()?))
            .json()
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(filter)
            .compact()
            .init();
    }
    let config =
        Config::from_args(args).map_err(|e| anyhow::anyhow!("configuration error: {e}"))?;

    // ── Setup-mode early branch ───────────────────────────────────────────────
    //
    // When the desktop determines an agent is not ready (missing credentials,
    // model, or provider), it spawns buzz-acp with BUZZ_ACP_SETUP_PAYLOAD set.
    // We enter the minimal setup-listener path and never start the agent pool.
    if let Some(payload) = setup_mode::SetupPayload::from_env()
        .map_err(|e| anyhow::anyhow!("setup payload error: {e}"))?
    {
        tracing::info!("buzz-acp: setup payload present, entering setup-listener mode");
        return setup_mode::run_setup_listener(config, payload).await;
    }

    // Register termination before creating temporary key material or spawning
    // adapters. During startup cancellation drops the pool and key guard; once
    // ready, the existing main-loop shutdown drains active work first.
    let (shutdown_tx, mut shutdown_rx) = watch::channel(());
    #[cfg(unix)]
    let signals = {
        use tokio::signal::unix::{signal, SignalKind};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    let tx = shutdown_tx.clone();
    let signal_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            let (mut interrupt, mut terminate) = signals;
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
    });
    let checkpoint_on_stop = config.checkpoint_on_stop;
    let observer = if config.activity_log {
        Some(observer::ObserverHandle::for_runtime(
            true,
            config.relay_observer,
        ))
    } else {
        config
            .relay_observer
            .then(observer::ObserverHandle::in_process)
    };
    let (startup_finished, result) = {
        let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
        let harness = run_harness(
            config,
            shutdown_tx,
            shutdown_rx.clone(),
            ready_tx,
            observer.clone(),
        );
        tokio::pin!(harness);
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => (false, Ok(())),
            result = &mut harness => (ready_rx.try_recv().is_ok(), result),
            ready = &mut ready_rx => (ready.is_ok(), harness.await),
        }
    };
    signal_task.abort();
    if startup_finished {
        return result;
    }
    // The startup future has now dropped, killing adapter process groups and
    // removing temporary keys. Existing work still needs a checkpoint even
    // when startup failed or was cancelled before the relay became available.
    let checkpoint_result = if checkpoint_on_stop {
        // Startup has already been torn down; the stop budget starts here.
        checkpoint::save(
            observer.as_ref(),
            tokio::time::Instant::now() + checkpoint::STOP_BUDGET,
        )
        .await
    } else {
        Ok(())
    };
    if let Some(handle) = observer {
        handle.emit(
            "harness_stopped",
            None,
            &observer::ObserverContext::default(),
            serde_json::json!({"reason": if result.is_err() { "startup_failed" } else { "startup_cancelled" }}),
        );
    }
    result.and(checkpoint_result)
}

async fn run_harness(
    config: Config,
    shutdown_tx: watch::Sender<()>,
    mut shutdown_rx: watch::Receiver<()>,
    startup_ready: tokio::sync::oneshot::Sender<()>,
    observer: Option<observer::ObserverHandle>,
) -> Result<()> {
    // Eager adapters inherit the socket before the relay resolves the chat owner.
    // Reject ineligible sessions before preparing tools or spawning any adapter.
    #[cfg(unix)]
    job_events::launch_socket(&config, |key| std::env::var_os(key))?;
    let runtime = AgentRuntime::prepare(config)?;
    let config = runtime.config();

    tracing::info!("buzz-acp starting: {}", config.summary());

    if let Some(handle) = &observer {
        handle.emit(
            "harness_started",
            None,
            &observer::ObserverContext::default(),
            serde_json::json!({
                "relayUrl": config.relay_url,
                "agentCommand": config.agent_command,
                "agentArgs": config.agent_args,
                "parallelism": config.agents,
                "relayObserver": config.relay_observer,
            }),
        );
    }

    let mut pool = if config.lazy_pool {
        AgentPool::from_slots((0..config.agents).map(|_| None).collect())
    } else {
        initialize_agent_pool(&runtime.startup(observer.clone()), None).await?
    };
    let mut pool_ready = !config.lazy_pool;
    let mut pool_lifecycle: PoolLifecycle<AgentPool> = PoolLifecycle::listening();

    // Capture a startup watermark BEFORE connecting to the relay. This timestamp
    // is used for membership notification replay (via startup_watermark) and as
    // the initial subscribe_since for channels discovered at startup. The Subscribe
    // handler falls back to subscribe_since when last_seen is None, closing the
    // blind spot between "agents ready" and "first REQ sent".
    //
    // A publish-first mention send passes the triggering message's send
    // timestamp as a replay floor (`--replay-floor` / `BUZZ_ACP_REPLAY_FLOOR`):
    // the message is already on the relay when this process spawns, so the
    // watermark must reach back to it for the first REQ to replay it — however
    // long the spawn took.
    let now_unix: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let coder_parent = coder::Parent::from_config(config).map(Arc::new);
    // A worker can wait for an account or concurrency slot longer than the
    // ordinary mention window. Its binding admits only this task's thread.
    let replay_age = if coder_parent.is_some() {
        crate::config::MAX_REPLAY_FLOOR_AGE_SECS
    } else {
        config.replay_floor_max_age_secs
    };
    let startup_watermark =
        startup_watermark_with_floor(now_unix, config.replay_floor_unix, replay_age);
    if let Some(floor) = config.replay_floor_unix {
        tracing::info!(
            floor,
            startup_watermark,
            "applying replay floor to startup watermark"
        );
    }

    let pubkey_hex = config.keys.public_key().to_hex();

    // Parse BUZZ_AUTH_TAG into a nostr::Tag for NIP-OA relay membership delegation.
    let relay_auth_tag: Option<nostr::Tag> = std::env::var("BUZZ_AUTH_TAG")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|s| buzz_sdk::nip_oa::parse_auth_tag(&s).ok());

    let mut relay = HarnessRelay::connect(
        &config.relay_url,
        &config.keys,
        &pubkey_hex,
        relay_auth_tag.clone(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("relay connect error: {e}"))?;

    // Tell the relay background task the watermark so it can use
    // `since = watermark - 5s` on the first REQ instead of `since=now`.
    // Best-effort: a failure here is non-fatal (we just lose the startup window
    // protection, which is the same as the pre-fix behaviour).
    if let Err(e) = relay.set_startup_watermark(startup_watermark).await {
        tracing::warn!("failed to set startup watermark: {e}");
    }

    tracing::info!("connected to relay at {}", config.relay_url);

    let relay_rest_client = relay.rest_client();
    let mut author_gate_ctx =
        InboundAuthorGate::connect(&relay_rest_client, &pubkey_hex, "startup").await;

    relay
        .subscribe_membership_notifications()
        .await
        .map_err(|e| anyhow::anyhow!("membership notification subscribe error: {e}"))?;
    tracing::info!("subscribed to membership notifications");

    let presence_publisher = relay.event_publisher();
    let presence_keys = config.keys.clone();

    // Priority: BUZZ_AUTH_TAG (NIP-OA attestation) → --agent-owner flag.
    let startup_owner: Option<String> = resolve_agent_owner(config);
    if let Some(ref owner) = startup_owner {
        tracing::info!("agent owner: {owner}");
    } else {
        tracing::info!("no agent owner configured");
    }
    // Warn if owner-dependent mode but no owner resolved yet.
    if startup_owner.is_none() {
        match &config.respond_to {
            mode @ (RespondTo::OwnerOnly | RespondTo::Owner) => {
                tracing::warn!(
                    "respond-to={mode} but no owner is set — all events will be \
                     dropped. Set BUZZ_AUTH_TAG or --agent-owner, or use --respond-to=anyone."
                );
            }
            RespondTo::Allowlist => {
                tracing::warn!(
                    "respond-to=allowlist but no owner is set — allowlisted pubkeys \
                     will still be accepted, but owner-based matching is unavailable \
                     until owner is resolved."
                );
            }
            _ => {} // anyone/nobody don't depend on owner
        }
    }
    let owner_cache = OwnerCache::new(startup_owner.clone());
    // Owner-delegated gateways are honoured only in strict owner mode, the mode
    // every remote sandbox session runs in. Other modes never consult them.
    let gateway_access = gateway_access_for(config, startup_owner.as_deref(), relay.rest_client());

    let mut relay_observer_control_rx = None;
    let mut relay_observer_publisher_task = None;
    let mut relay_observer_publisher = None;
    if config.relay_observer {
        if let (Some(observer), Some(owner_pubkey_hex)) =
            (observer.clone(), owner_cache.pubkey.clone())
        {
            match PublicKey::from_hex(&owner_pubkey_hex) {
                Ok(owner_pubkey) => {
                    relay_observer_publisher = Some((
                        observer,
                        relay.event_publisher(),
                        config.keys.clone(),
                        pubkey_hex.clone(),
                        owner_pubkey_hex,
                        owner_pubkey,
                    ));
                    relay
                        .subscribe_observer_controls()
                        .await
                        .map_err(|e| anyhow::anyhow!("observer control subscribe error: {e}"))?;
                    relay_observer_control_rx = relay.take_observer_control_rx();
                    tracing::info!("relay observer enabled");
                }
                Err(error) => {
                    tracing::warn!("relay observer disabled: invalid owner pubkey: {error}");
                }
            }
        } else {
            tracing::warn!(
                "relay observer requested but no agent owner was resolved at startup; \
                 observer frames will not be published"
            );
        }
    }

    let channel_info_map = relay
        .discover_channels()
        .await
        .map_err(|e| anyhow::anyhow!("channel discovery error: {e}"))?;

    if let Some(binding) = &config.bound_session {
        binding.validate_channel_metadata(channel_info_map.get(&binding.channel_id()))?;
    }

    #[cfg(unix)]
    let job_events = job_events::start(config, startup_owner.as_deref(), relay_auth_tag)?;

    tracing::info!("discovered {} channel(s)", channel_info_map.len());
    let channel_ids: Vec<Uuid> = channel_info_map.keys().copied().collect();

    let rules = startup_subscription_rules(config)?;

    let channel_filters = config::resolve_channel_filters(config, &channel_ids, &rules);
    if channel_filters.is_empty() {
        tracing::warn!("no channel subscriptions resolved — agent will sit idle");
    }
    let mut subscribed_channel_ids = HashSet::with_capacity(channel_filters.len());
    for (channel_id, filter) in &channel_filters {
        if let Err(e) = relay.subscribe_channel(*channel_id, filter.clone()).await {
            tracing::warn!("failed to subscribe to channel {channel_id}: {e}");
        } else {
            subscribed_channel_ids.insert(*channel_id);
            tracing::info!("subscribed to channel {channel_id}");
        }
    }

    if let Some((observer, publisher, keys, agent_pubkey, _owner_pubkey, owner)) =
        relay_observer_publisher.take()
    {
        relay_observer_publisher_task = Some(spawn_relay_observer_publisher(
            observer,
            publisher,
            keys,
            agent_pubkey,
            owner,
            gateway_access.clone(),
        ));
    }

    let runtime_start_nonce = std::env::var("BUZZ_MANAGED_AGENT_START_NONCE").unwrap_or_default();
    let dedup_mode = config.dedup_mode;
    let mut queue =
        EventQueue::new(dedup_mode).with_in_flight_deadline(config.max_turn_duration_secs);

    // Online means the harness can receive work, not merely that its socket is
    // connected. Publishing after channel subscriptions gives desktop callers
    // a durable readiness boundary before they send a startup mention.
    if config.presence_enabled {
        match publish_presence(&presence_publisher, &presence_keys, "online").await {
            Ok(_) => tracing::info!("presence set to online"),
            Err(e) => tracing::warn!("failed to set initial presence: {e}"),
        }
    }

    if config.lazy_pool {
        emit_runtime_lifecycle(
            observer.as_ref(),
            &runtime_start_nonce,
            &pubkey_hex,
            &config.relay_url,
            "listening",
            None,
        );
    }

    let mut prompt_context = runtime.prompt_context(
        relay.rest_client(),
        channel_info_map,
        SessionMode::Conversation,
    )?;
    #[cfg(unix)]
    if let Some(handle) = &job_events {
        prompt_context.job_usage = handle.usage_sink(std::env::var_os(job_env::USAGE_ROLE))?;
    }
    prompt_context.gateways = gateway_access.clone();
    prompt_context.coder_parent = coder_parent.clone();
    let ctx = Arc::new(prompt_context);
    author_gate_ctx.coder_parent = coder_parent;
    author_gate_ctx.enable_sharing(ctx.sharing.clone());
    author_gate_ctx.enable_gateways(ctx.gateways.clone());
    author_gate_ctx.enable_deny_only(Some(Arc::new(deny_only::DenyOnly::new(
        config.deny_list_manager.or(config.sharing_manager),
        config.siblings_without_deny_list,
        deny_only::Returns::open(
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .as_deref(),
            &config.keys.public_key(),
            deny_only::stale_restore(
                std::env::var("BUZZ_CHECKPOINT_RESTORE_KEY").ok().as_deref(),
                std::env::var("BUZZ_CHECKPOINT_RESTORE_SOURCE")
                    .ok()
                    .as_deref(),
            ),
        ),
    ))));
    let _shared_notice_worker = ctx
        .sharing
        .as_ref()
        .map(|client| client.clone().start_notices());

    if !config.memory_enabled {
        tracing::info!(
            target: "engram::core",
            "NIP-AE core memory injection disabled (re-enable by removing --no-memory / BUZZ_ACP_NO_MEMORY)"
        );
    }

    let mut heartbeat = if config.heartbeat_interval_secs > 0 {
        let interval = Duration::from_secs(config.heartbeat_interval_secs);
        Some(tokio::time::interval_at(
            tokio::time::Instant::now() + interval,
            interval,
        ))
    } else {
        None
    };
    let mut heartbeat_in_flight = false;

    let mut presence_heartbeat = if config.presence_enabled {
        let interval = Duration::from_secs(60);
        Some(tokio::time::interval_at(
            tokio::time::Instant::now() + interval,
            interval,
        ))
    } else {
        None
    };

    let mut typing_refresh = if config.typing_enabled {
        let interval = Duration::from_secs(3);
        Some(tokio::time::interval_at(
            tokio::time::Instant::now() + interval,
            interval,
        ))
    } else {
        None
    };
    let mut typing_channels: HashMap<scope::SessionScope, ThreadTags> = HashMap::new();
    let mut presence_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut turn_checkpoints = checkpoint::TurnCheckpoints::new(
        if config.checkpoint_on_stop {
            Duration::from_secs(config.checkpoint_after_turn_secs)
        } else {
            Duration::ZERO
        },
        observer.clone(),
    );

    // Independent of pool readiness: a never-mentioned lazy agent must still
    // self-terminate. The watch interval is capped so small configured bounds
    // remain reasonably precise without waking long-lived agents frequently.
    let inactivity_bound = Duration::from_secs(config.exit_after_inactivity_secs);
    let mut last_activity = tokio::time::Instant::now();
    let mut admitted_completion_wakes = std::collections::BTreeMap::new();
    // A bound thread session honors the thread's stop and resume controls.
    // The thread subscription is already open, so the startup read overlaps it.
    let (mut thread_controls, mut thread_control_rx) =
        match bound_thread_controls(config, &ctx.rest_client) {
            Some((controls, rx)) => {
                controls.start(&mut queue);
                (Some(controls), Some(rx))
            }
            None => (None, None),
        };
    let mut inactivity_reaper = if inactivity_bound.is_zero() {
        None
    } else {
        let interval = inactivity_bound.min(Duration::from_secs(30));
        Some(tokio::time::interval_at(
            tokio::time::Instant::now() + interval,
            interval,
        ))
    };

    // Idle pool re-sleep: tear a woken lazy pool back down to the empty-slot
    // state after `idle_pool_sleep_bound` of quiet, releasing worker
    // subprocesses. The next accepted event re-wakes it through the same lazy
    // path. Only meaningful under `lazy_pool`; the tick arm additionally gates
    // on `pool_ready`, so a still-sleeping pool never re-sleeps. Reuses the
    // `last_activity` clock the dispatch path already maintains.
    let idle_pool_sleep_bound = if config.lazy_pool {
        Duration::from_secs(config.idle_pool_sleep_secs)
    } else {
        Duration::ZERO
    };
    let mut idle_pool_sleep_reaper = if idle_pool_sleep_bound.is_zero() {
        None
    } else {
        let interval = idle_pool_sleep_bound.min(Duration::from_secs(30));
        Some(tokio::time::interval_at(
            tokio::time::Instant::now() + interval,
            interval,
        ))
    };

    // Runs at the TOP of every loop iteration via Instant check — cannot be
    // starved by the biased select. Slot refill spawns background tasks so
    // spawn_and_init never blocks the main loop.
    let maintenance_interval = Duration::from_secs(30);
    let mut last_maintenance = std::time::Instant::now();

    // Channel for background respawn tasks to return completed agents.
    // Bounded to agent count — at most one respawn per slot in flight.
    let (respawn_tx, mut respawn_rx) = mpsc::channel::<RespawnResult>(config.agents as usize);
    // JoinSet for respawn tasks so shutdown can abort them.
    let mut respawn_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let (wake_tx, mut wake_rx) = mpsc::channel::<(u32, Result<AgentPool, String>)>(1);
    let mut wake_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    // Channel for non-cancelling steer ack watchers to forward outcomes back
    // to the main loop. Each `pool.send_steer(...) == Ok(())` spawns a
    // short-lived task that awaits the `SteerRequest.ack_tx` oneshot and
    // forwards a `SteerAckEvent`. Unbounded because:
    //   1. The producer count is bounded by in-flight goose turns
    //      (`agents` slots, capacity-1 `steer_tx` each), so the channel
    //      cannot legitimately back up under steady state.
    //   2. We must never drop a steer outcome — losing an ack would leak a
    //      withheld event in `EventQueue::withheld_native_steer` until
    //      `IN_FLIGHT_DEADLINE_SECS` expires.
    let (steer_ack_tx, mut steer_ack_rx) = mpsc::unbounded_channel::<SteerAckEvent>();

    // Startup is complete; the main loop now owns graceful shutdown.
    let _ = startup_ready.send(());

    // Track the newest membership notification timestamp per channel.
    // On reconnect the relay replays events newest-first, so the first event
    // per channel is authoritative. Any later event with ts < newest is stale.
    // Exact duplicates (same event ID) are caught by seen_membership_ids.
    //
    // Uses strict `<` (not `<=`) so that legitimate live events at the same
    // second are both processed. The seen_membership_ids set handles exact
    // replays that share the same timestamp.
    let mut membership_newest_ts: HashMap<Uuid, u64> = HashMap::new();
    // Two-generation dedup for membership event replays (bounded, no amnesia).
    // Rotates at 1000 entries instead of clearing the entire set at 2000.
    let mut seen_membership_current: HashSet<String> = HashSet::new();
    let mut seen_membership_previous: HashSet<String> = HashSet::new();

    // Channels the agent has been removed from. When a checked-out agent is
    // returned to the pool, its sessions for these channels are stripped, and
    // failed/panicked batches for these channels are dropped instead of requeued.
    //
    // Cleared on re-add (KIND_MEMBER_ADDED_NOTIFICATION) so re-joined channels
    // regain session affinity.
    //
    // Known limitation: if a batch is in-flight when the channel is removed AND
    // re-added before the batch returns, the stale batch may be requeued. This
    // is acceptable because: (a) the agent is a member again and has access,
    // (b) the events are from the agent's authorized history, (c) the window
    // is extremely narrow (membership changes are rare, prompt turns are seconds),
    // and (d) fixing this would require per-channel epoch tracking on TaskMeta
    // and PromptResult — significant complexity for a benign edge case. If strict
    // causal invalidation is needed, add a monotonic epoch counter per channel
    // and capture it in TaskMeta at dispatch time.
    let mut removed_channels: HashSet<Uuid> = HashSet::new();

    //
    // One SlotCircuit per agent slot. crash_times entries are pruned to the last
    // CIRCUIT_BREAKER_WINDOW on each respawn attempt. The Vec is indexed by
    // agent slot index, so it must be sized to the configured pool capacity
    // (not the live count, which may be smaller after partial startup).
    let mut crash_history: Vec<SlotCircuit> = (0..config.agents as usize)
        .map(|_| SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        })
        .collect();

    //
    // Branches 1 & 2 both need to borrow `pool`, but they access different
    // fields (result_rx vs join_set). We use `rx_and_join_set()` to split the
    // borrow, yielding a typed enum so the outer code can dispatch cleanly.
    let mut job_notifications = job_notifications::Notifications::start(&ctx);
    enum PoolEvent {
        Job(String, Box<nostr::Event>),
        Result(Box<PromptResult>),
        Panic(tokio::task::JoinError),
        SteerAck(SteerAckEvent),
        Wake(u32, Result<AgentPool, String>),
        HoldDeadline,
        Recovery(recovery_wake::RecoveryWake),
        ThreadControl(thread_control::Verdict),
    }

    // Set when the loop stops because the model account cannot run a turn.
    let mut stopped_for_account_limit: Option<&'static str> = None;
    loop {
        if let Some(client) = &ctx.sharing {
            client.recover_abandoned(&queue, &pool).await;
        }
        // Whether buffered work is waiting on a lazy pool. Also gates the
        // retry-deadline sleep arm below: a `Failed` lifecycle keeps its
        // (possibly past) `retry_at` until the next wake, so sleeping on it
        // unconditionally would complete instantly on every iteration — a
        // busy spin — whenever the queued work drained after a failed wake.
        let mut lazy_wake_work_pending = false;
        if config.lazy_pool && !pool_ready {
            lazy_wake_work_pending = queue.has_flushable_work();
            if let Some(attempt) = pool_lifecycle
                .start_wake_if_due(lazy_wake_work_pending, tokio::time::Instant::now())
            {
                emit_runtime_lifecycle(
                    observer.as_ref(),
                    &runtime_start_nonce,
                    &pubkey_hex,
                    &config.relay_url,
                    "waking",
                    None,
                );
                let startup = runtime.startup(observer.clone());
                let wake_tx = wake_tx.clone();
                let wake_shutdown = shutdown_rx.clone();
                wake_tasks.spawn(async move {
                    let result = initialize_agent_pool(&startup, Some(wake_shutdown))
                        .await
                        .map_err(|error| error.to_string());
                    if let Err(error) = wake_tx.send((attempt, result)).await {
                        let (_attempt, result) = error.0;
                        if let Ok(mut abandoned_pool) = result {
                            shutdown_agent_pool(&mut abandoned_pool).await;
                        }
                    }
                });
            }
        }

        let maintenance_due = last_maintenance.elapsed() >= maintenance_interval;
        if pool_ready && maintenance_due {
            last_maintenance = std::time::Instant::now();
            queue.compact_expired_state();

            // Slot refill: spawn background tasks for empty slots whose
            // circuit breaker allows it. spawn_and_init runs off the main
            // loop so it never blocks event processing.
            for (idx, slot) in crash_history.iter_mut().enumerate() {
                if pool.slot_alive(idx) || slot.respawn_in_flight {
                    continue;
                }
                if !slot.can_refill() {
                    continue;
                }
                slot.respawn_in_flight = true;
                tracing::info!(agent = idx, "slot refill: spawning background respawn");
                let cmd = config.agent_command.clone();
                let args = config.agent_args.clone();
                let env = config.persona_env_vars.clone();
                let has_codex = config.has_generated_codex_config;
                let observer = observer.clone();
                let guard = RespawnGuard::new(idx, respawn_tx.clone());
                respawn_tasks.spawn(async move {
                    let result = spawn_and_init(&cmd, &args, &env, has_codex, idx, observer).await;
                    guard.send(result);
                });
            }

            // Flush requeued batches whose retry_after has expired. Without
            // this, a batch requeued during crash recovery can sit idle
            // indefinitely on quiet channels — dispatch_pending is only
            // called on relay events or pool results, neither of which
            // arrive when the channel is silent.
            if queue.has_flushable_work() {
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
            }
        }

        // A turn's save that found its own prompt task still unjoined, or that
        // fell inside the interval, starts at the first idle tick. This tick
        // also runs while a lazy pool sleeps, so the save does not wait for
        // the next event.
        if maintenance_due && turn_checkpoints.is_pending() {
            last_maintenance = std::time::Instant::now();
            if drain_ready_join_results(
                Some(&ctx.rest_client),
                &mut pool,
                &mut queue,
                config,
                &mut heartbeat_in_flight,
                &removed_channels,
                &mut typing_channels,
                &mut crash_history,
                &respawn_tx,
                &mut respawn_tasks,
                observer.clone(),
            )
            .is_exit()
            {
                break;
            }
            turn_checkpoints.at_idle(checkpoint::Busy {
                turn_in_flight: queue.has_in_flight() || heartbeat_in_flight,
                prompt_tasks: !pool.join_set.is_empty(),
                work_queued: queue.has_undispatched_work(),
            });
        }

        // Reap completed respawn handles from the JoinSet. Payloads are
        // delivered out-of-band through `respawn_rx` (selected below), so the
        // JoinSet is never joined by the normal flow — Tokio retains finished
        // tasks until `join_next`, so without this the set grows on every
        // refill/crash recovery and `!respawn_tasks.is_empty()` would stay true
        // forever. Non-blocking (`now_or_never`), same pattern as
        // `drain_ready_join_results` for `pool.join_set`. The authoritative
        // in-flight signal is `any_respawn_in_flight(&crash_history)` (each
        // slot's `respawn_in_flight` is cleared when its payload is received),
        // not JoinSet occupancy.
        while respawn_tasks.join_next().now_or_never().flatten().is_some() {}
        // Retry deadlines are actionable only with idle capacity. A busy pool
        // wakes on its result/respawn instead of spinning on an expired retry.
        let retry_at = if pool_ready && pool.any_idle() {
            queue.next_retry_deadline()
        } else {
            None
        };
        let maintenance_at = (pool_ready || turn_checkpoints.is_pending())
            .then_some(last_maintenance + maintenance_interval);

        // Borrow result_rx and join_set simultaneously via split-borrow helper.
        pool.retain_held_scopes(|scope| queue.has_pending_scope(scope));
        pool.evict_idle_worker_sessions(|scope| {
            queue.has_pending_scope(scope) || queue.is_scope_in_flight(scope)
        });
        let hold_deadline = pool.next_hold_deadline(pool::HOLD_BUSY_OWNER_TIMEOUT);
        let pending_jobs = job_notifications
            .as_ref()
            .is_some_and(job_notifications::Notifications::pending);
        let job_slot_available = job_notifications.as_ref().is_some_and(|jobs| {
            let scope = jobs.scope();
            jobs.can_queue(&queue) && !removed_channels.contains(&scope.channel_id())
        });
        let pool_event: Option<PoolEvent> = {
            let (result_rx, join_set) = pool.rx_and_join_set();
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    tracing::info!("shutting down");
                    break;
                }
                wake = recovery_wake::wait(&mut respawn_rx, retry_at, maintenance_at) => {
                    Some(PoolEvent::Recovery(wake))
                }
                // recv() returning None means all senders dropped (pool was torn down).
                // Break cleanly instead of panicking.
                r = result_rx.recv(), if pool_ready => match r {
                    Some(result) => Some(PoolEvent::Result(Box::new(result))),
                    None => {
                        tracing::info!("result channel closed — exiting main loop");
                        break;
                    }
                },
                // Guard: join_next() returns None immediately when JoinSet is
                // empty, which would cause a tight spin. Only poll when there
                // are in-flight tasks.
                Some((id, event)) = async {
                    match job_notifications.as_mut() {
                        Some(jobs) => jobs.next().await,
                        None => std::future::pending().await,
                    }
                }, if job_slot_available => {
                    Some(PoolEvent::Job(id, Box::new(event)))
                }
                Some(Err(e)) = join_set.join_next(), if !join_set.is_empty() => {
                    Some(PoolEvent::Panic(e))
                }
                // Goose-native steer ack from a watcher task. Outcomes drive
                // queue side-effects (drop / release withheld event) and
                // optionally the cancel+merge fallback signal. See the
                // `Some(PoolEvent::SteerAck(...))` match arm below for the
                // locked semantics (Eva + Max + Perci).
                Some(ack_event) = steer_ack_rx.recv() => {
                    Some(PoolEvent::SteerAck(ack_event))
                }
                Some((attempt, result)) = wake_rx.recv(), if config.lazy_pool && !pool_ready => {
                    Some(PoolEvent::Wake(attempt, result))
                }
                // Gated on pending work: with an empty queue there is nothing
                // for the retry to dispatch, and a past `retry_at` would
                // otherwise complete instantly on every iteration (busy spin).
                // The next accepted event re-enables the arm.
                _ = async {
                    match pool_lifecycle.retry_at() {
                        Some(retry_at) if lazy_wake_work_pending => {
                            tokio::time::sleep_until(retry_at).await
                        }
                        _ => std::future::pending().await,
                    }
                } => None,
                _ = pool::AgentPool::wait_for_hold_deadline(hold_deadline), if pool_ready => {
                    Some(PoolEvent::HoldDeadline)
                },
                Some(verdict) = async {
                    match thread_control_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    Some(PoolEvent::ThreadControl(verdict))
                }
                Some(Err(error)) = wake_tasks.join_next(), if !wake_tasks.is_empty() => {
                    if let Some(attempt) = pool_lifecycle.waking_attempt() {
                        let message = format!("pool wake task failed: {error}");
                        if pool_lifecycle.cancel_wake(
                            attempt,
                            message.clone(),
                            tokio::time::Instant::now(),
                        ) {
                            emit_runtime_lifecycle(
                                observer.as_ref(),
                                &runtime_start_nonce,
                                &pubkey_hex,
                                &config.relay_url,
                                "failed",
                                Some(&message),
                            );
                        }
                    }
                    None
                }
                control_event = async {
                    match relay_observer_control_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx;
                    match control_event {
                        Some(event) => {
                            if let Some(ref owner_hex) = owner_cache.pubkey {
                                let gateway = delegated_control_sender(
                                    gateway_access.as_deref(),
                                    &event,
                                    owner_hex,
                                )
                                .await;
                                handle_relay_observer_control_event(
                                    &config.keys,
                                    event,
                                    &mut pool,
                                    observer.as_ref(),
                                    owner_hex,
                                    gateway,
                                    relay.event_publisher(),
                                    config.bound_session.as_ref(),
                                );
                            } else {
                                tracing::warn!("observer control frame received but no owner resolved — dropping");
                            }
                        }
                        None => {
                            relay_observer_control_rx = None;
                            tracing::warn!("relay observer control channel closed");
                        }
                    }
                    None
                }
                // Remaining branches don't touch pool — evaluated when pool is idle.
                buzz_event = relay.next_event() => {
                    let _ = result_rx; // end split borrow before relay handling
                    match buzz_event {
                        Some(buzz_event) => {
                            let kind_u32 = buzz_event.event.kind.as_u16() as u32;

                            if kind_u32 == KIND_MEMBER_ADDED_NOTIFICATION
                                || kind_u32 == KIND_MEMBER_REMOVED_NOTIFICATION
                            {
                                let ch = buzz_event.channel_id;
                                let ts = buzz_event.event.created_at.as_secs();
                                let eid = buzz_event.event.id.to_hex();

                                // Two-layer membership dedup:
                                //
                                // 1. Exact duplicate rejection (seen_membership_ids):
                                //    Catches the same event replayed on reconnect.
                                //
                                // 2. Timestamp watermark (membership_newest_ts):
                                //    Uses strict `<` so that older events from reconnect
                                //    replay are dropped, but legitimate live events at the
                                //    same second are both processed. This is safe because
                                //    exact duplicates are already caught by layer 1.
                                //
                                // Why not `<=`? That would suppress legitimate live
                                // add→remove (or remove→add) sequences in the same second,
                                // leaving the harness in the wrong membership state.
                                // Two-generation dedup: check both sets before inserting.
                                if seen_membership_current.contains(&eid)
                                    || seen_membership_previous.contains(&eid)
                                {
                                    tracing::debug!(
                                        channel_id = %ch,
                                        kind = kind_u32,
                                        "skipping duplicate membership notification (same event_id)"
                                    );
                                    continue;
                                }
                                seen_membership_current.insert(eid);
                                // Rotate at 1000: current → previous, no amnesia window.
                                if seen_membership_current.len() >= 1000 {
                                    seen_membership_previous =
                                        std::mem::take(&mut seen_membership_current);
                                }
                                if let Some(&newest) = membership_newest_ts.get(&ch) {
                                    if ts < newest {
                                        tracing::debug!(
                                            channel_id = %ch,
                                            kind = kind_u32,
                                            ts,
                                            newest,
                                            "skipping stale membership notification (older than newest)"
                                        );
                                        continue;
                                    }
                                }
                                membership_newest_ts.insert(ch, ts);

                                if kind_u32 == KIND_MEMBER_ADDED_NOTIFICATION {
                                    // Clear removal tracking so sessions are not
                                    // stripped for a legitimately re-added channel.
                                    removed_channels.remove(&ch);

                                    if subscribed_channel_ids.contains(&ch) {
                                        tracing::debug!(channel_id = %ch, "membership notification: channel already subscribed");
                                    } else if let Some(filter) = config::resolve_dynamic_channel_filter(config, ch, &rules) {
                                        tracing::info!(channel_id = %ch, "membership notification: subscribing to new channel");
                                        if let Err(e) = relay.subscribe_channel_from(ch, filter, Some(ts)).await {
                                            tracing::warn!("failed to subscribe to new channel {ch}: {e}");
                                        } else {
                                            subscribed_channel_ids.insert(ch);
                                        }
                                    } else {
                                        tracing::debug!(channel_id = %ch, "membership notification: no matching rules — skipping");
                                    }
                                } else {
                                    subscribed_channel_ids.remove(&ch);
                                    tracing::info!(channel_id = %ch, "membership notification: unsubscribing from channel");
                                    if let Err(e) = relay.unsubscribe_channel(ch).await {
                                        tracing::warn!("failed to unsubscribe from channel {ch}: {e}");
                                    }
                                    // Drain queued events and invalidate sessions for the
                                    // removed channel. Events already in-flight will
                                    // complete normally (the relay may reject actions if
                                    // the agent lost access).
                                    let drained_ids = queue.drain_channel(ch);
                                    let invalidated = if pool_ready {
                                        pool.invalidate_channel_sessions(ch)
                                    } else {
                                        0
                                    };
                                    // Track removed channels so checked-out agents get
                                    // their sessions stripped when they return to the pool.
                                    removed_channels.insert(ch);
                                    // Drop every thread scope's typing entry for
                                    // the removed channel.
                                    typing_channels.retain(|scope, _| scope.channel_id() != ch);
                                    // Best-effort: clean up 👀 on drained events.
                                    // Note: the relay revokes membership before
                                    // emitting the notification, so this DELETE may
                                    // 403 on non-open channels. Stale 👀 in that
                                    // case is a known limitation — fix belongs in
                                    // the relay (clean up bot reactions on removal).
                                    if !drained_ids.is_empty() {
                                        let rc = ctx.rest_client.clone();
                                        let ids = drained_ids.clone();
                                        tokio::spawn(async move {
                                            for eid in &ids {
                                                pool::reaction_remove(&rc, eid, "👀").await;
                                            }
                                        });
                                    }
                                    if !drained_ids.is_empty() || invalidated > 0 {
                                        tracing::info!(
                                            channel_id = %ch,
                                            drained = drained_ids.len(),
                                            invalidated,
                                            "cleaned up after membership removal"
                                        );
                                    }
                                }
                                continue;
                            }

                            if config.ignore_self && buzz_event.event.pubkey.to_hex() == pubkey_hex && !author_gate_ctx.coder_message(&buzz_event.event) {
                                tracing::debug!(channel_id = %buzz_event.channel_id, "dropping self-authored event");
                                continue;
                            }

                            // Control commands also stay inside the bound workspace.
                            if !bound_session_admits(config.bound_session.as_ref(), &buzz_event, None) {
                                continue;
                            }

                            // A thread stop or resume is judged off the loop and
                            // applied when its verdict arrives; it is never a prompt.
                            if thread_controls
                                .as_ref()
                                .is_some_and(|controls| controls.observe(&buzz_event.event))
                            {
                                continue;
                            }

                            // Check: kind:9, content "!shutdown", from owner, mentions THIS agent.
                            let is_shutdown = is_owner_control_command(
                                &buzz_event.event,
                                kind_u32,
                                "!shutdown",
                                &pubkey_hex,
                            );
                            if is_shutdown {
                                let owner = owner_cache.get();
                                if let Some(owner) = owner {
                                    if buzz_event.event.pubkey.to_hex() == *owner {
                                        tracing::info!(
                                            channel_id = %buzz_event.channel_id,
                                            sender = %buzz_event.event.pubkey.to_hex(),
                                            "shutdown command from owner — exiting gracefully"
                                        );
                                        let _ = shutdown_tx.send(());
                                        continue;
                                    }
                                }
                                // Not from owner — fall through to normal prompt handling.
                                // Don't drop it — it's a regular message that happens to
                                // contain "!shutdown" from a non-owner.
                            }

                            // Mirrors !shutdown: kind:9, content "!cancel", from
                            // owner, mentions THIS agent. Must be BEFORE
                            // queue.push() — the event content is moved by push.
                            //
                            // Mode-independent: !cancel fires regardless of
                            // --multiple-event-handling. It is explicit user
                            // intent, not an automatic policy decision.
                            let is_cancel = is_owner_control_command(
                                &buzz_event.event,
                                kind_u32,
                                "!cancel",
                                &pubkey_hex,
                            );
                            if is_cancel {
                                let from_owner = owner_cache.get().is_some_and(|owner| {
                                    buzz_event.event.pubkey.to_hex() == *owner
                                });
                                if from_owner {
                                    // Scope-exact: an owner's !cancel in thread A
                                    // must cancel thread A's turn, never a sibling
                                    // thread running in the same channel. Under
                                    // the default channel policy the scope is the
                                    // channel's sole conversation, so this is
                                    // byte-for-byte the prior behavior.
                                    let scope = scope::SessionScope::derive(
                                        config.session_policy,
                                        buzz_event.channel_id,
                                        is_dm_channel(buzz_event.channel_id, &ctx.channel_info)
                                            .await,
                                        &buzz_event.event,
                                    );
                                    let fired = signal_in_flight_task_for_scope(
                                        &mut pool,
                                        &scope,
                                        ControlSignal::Cancel,
                                    );
                                    if !fired {
                                        tracing::warn!(
                                            channel_id = %buzz_event.channel_id,
                                            scope = %scope.telemetry_label(),
                                            "!cancel received but no in-flight task — no-op"
                                        );
                                    }
                                    continue; // consume event — do NOT push to queue
                                }
                                // Not from owner — fall through to normal prompt handling.
                            }

                            // Mirrors !shutdown / !cancel: kind:9, content
                            // "!rotate", from owner, mentions THIS agent.
                            //
                            // Rotation is explicit owner intent to start the
                            // next turn in this channel with a fresh ACP
                            // session. It is consumed by the harness and never
                            // forwarded to the agent. If a turn is in-flight,
                            // cancel it, drop its triggering batch, and
                            // invalidate the channel session when the task
                            // returns. If idle, invalidate the cached channel
                            // session immediately. Queued future events remain
                            // queued and will create a fresh session on dispatch.
                            let is_rotate = is_owner_control_command(
                                &buzz_event.event,
                                kind_u32,
                                "!rotate",
                                &pubkey_hex,
                            );
                            if is_rotate {
                                let from_owner = owner_cache.get().is_some_and(|owner| {
                                    buzz_event.event.pubkey.to_hex() == *owner
                                });
                                if from_owner {
                                    // Scope-exact: rotate only the thread the
                                    // owner's !rotate belongs to. Under the
                                    // default channel policy the scope is the
                                    // channel's sole conversation, matching the
                                    // prior channel-wide rotate.
                                    let scope = scope::SessionScope::derive(
                                        config.session_policy,
                                        buzz_event.channel_id,
                                        is_dm_channel(buzz_event.channel_id, &ctx.channel_info)
                                            .await,
                                        &buzz_event.event,
                                    );
                                    let fired = signal_in_flight_task_for_scope(
                                        &mut pool,
                                        &scope,
                                        ControlSignal::Rotate,
                                    );
                                    if fired {
                                        tracing::info!(
                                            channel_id = %buzz_event.channel_id,
                                            scope = %scope.telemetry_label(),
                                            "!rotate received — cancelling in-flight turn and rotating session"
                                        );
                                    } else {
                                        let invalidated =
                                            pool.invalidate_scope_session(&scope);
                                        tracing::info!(
                                            channel_id = %buzz_event.channel_id,
                                            scope = %scope.telemetry_label(),
                                            invalidated,
                                            "!rotate received — invalidated idle session for scope"
                                        );
                                    }
                                    continue; // consume event — do NOT push to queue
                                }
                                // Not from owner — fall through to normal prompt handling.
                            }

                            // Coarse security policy: drop events from disallowed
                            // authors before they reach subscription rules or the
                            // agent. Must be AFTER !shutdown (owner can always
                            // shut down regardless of gate mode).
                            //
                            // Both OwnerOnly and Allowlist accept events from
                            // "siblings" — pubkeys whose agent_owner_pubkey
                            // matches this agent's owner (e.g. other bots
                            // launched by the same human). Allowlist adds the
                            // explicit pubkey list on top, for external people;
                            // it never revokes same-owner team bots.
                            // Tell the manager whether this event arrives during a
                            // turn, so a reply is classified as a correction.
                            if let Some(sharing) = &ctx.sharing {
                                sharing.set_turn_running(queue.has_in_flight());
                            }
                            let Some(authorized_event) = authorize_normal_listener_event(
                                &mut author_gate_ctx,
                                buzz_event,
                                &config.respond_to,
                                &config.respond_to_allowlist,
                                &owner_cache,
                                &ctx.channel_info,
                                &ctx.rest_client,
                            )
                            .await?
                            else {
                                continue;
                            };
                            let Some(queued) = admit_to_queue(
                                authorized_event,
                                &rules,
                                &pubkey_hex,
                                config,
                                &ctx.rest_client,
                                &ctx.channel_info,
                                ctx.sharing.as_ref(),
                                &mut admitted_completion_wakes,
                                &author_gate_ctx,
                                thread_controls.as_ref(),
                                &mut queue,
                            )
                            .await
                            else {
                                continue;
                            };
                            // 👀 — immediate "seen" reaction, only if the event
                            // was actually queued (not dropped by DedupMode::Drop).
                            // Fire-and-forget: on rare fast-failure paths the
                            // guard's cleanup may race with this add, leaving a
                            // cosmetic stale 👀. Acceptable — see ReactionGuard docs.
                            queued.mark_seen(&ctx.rest_client);
                            // Event is already queued. The authorized ingress
                            // retains its verified author, resolved scope, and
                            // event data through the optional steer/interrupt
                            // decision.
                            queued.steer_or_interrupt(
                                config.multiple_event_handling,
                                owner_cache.get(),
                                &mut pool,
                                &mut queue,
                                &steer_ack_tx,
                            );
                            if pool_ready {
                                for (scope, thread_tags) in
                                    dispatch_pending(&mut pool, &mut queue, &ctx, &mut last_activity, observer.as_ref())
                                {
                                    typing_channels.insert(scope, thread_tags);
                                }
                            }
                        }
                        None => {
                            tracing::warn!("relay event stream ended — requesting reconnect");
                            if let Err(e) = relay.reconnect().await {
                                tracing::error!("relay background task is gone: {e} — exiting");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                break;
                            }
                        }
                    }
                    None
                }
                _ = async {
                    match inactivity_reaper.as_mut() {
                        Some(timer) => timer.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx;
                    if inactivity_expired(
                        last_activity,
                        tokio::time::Instant::now(),
                        inactivity_bound,
                        queue.has_in_flight()
                            || heartbeat_in_flight
                            || pending_jobs
                            || thread_controls
                                .as_ref()
                                .is_some_and(|controls| controls.owes_results(&queue)),
                    ) {
                        tracing::info!(
                            inactivity_seconds = config.exit_after_inactivity_secs,
                            "inactivity bound reached — exiting gracefully"
                        );
                        let _ = shutdown_tx.send(());
                    }
                    None
                }
                _ = async {
                    match idle_pool_sleep_reaper.as_mut() {
                        Some(timer) => timer.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx; // end split borrow before touching pool
                    // A wake in flight (pool not yet ready) is covered by the
                    // pool_ready gate; respawn tasks and in-flight prompt tasks
                    // are the remaining "busy" signals. Never sleep mid-work:
                    // `has_undispatched_work()` (not `has_flushable_work()`)
                    // keeps `work_queued` true for a retry-throttled batch too,
                    // so a failed turn awaiting backoff is never stranded — the
                    // next iteration dispatches or re-wakes it.
                    if idle_pool_sleep_due(
                        pool_ready,
                        last_activity,
                        tokio::time::Instant::now(),
                        idle_pool_sleep_bound,
                        queue.has_in_flight() || heartbeat_in_flight,
                        !pool.join_set.is_empty(),
                        queue.has_undispatched_work(),
                        !wake_tasks.is_empty()
                            || any_respawn_in_flight(&crash_history),
                    ) {
                        tracing::info!(
                            idle_pool_sleep_seconds = config.idle_pool_sleep_secs,
                            "idle pool sleep bound reached — tearing pool back to lazy state"
                        );
                        shutdown_agent_pool(&mut pool).await;
                        // Return to the exact pre-wake lazy state: empty slots,
                        // Listening lifecycle. The top-of-loop wake path re-wakes
                        // on the next accepted event. No second lifecycle.
                        pool = AgentPool::from_slots(
                            (0..config.agents).map(|_| None).collect(),
                        );
                        pool_ready = false;
                        pool_lifecycle = PoolLifecycle::listening();
                        last_activity = tokio::time::Instant::now();
                        emit_runtime_lifecycle(
                            observer.as_ref(),
                            &runtime_start_nonce,
                            &pubkey_hex,
                            &config.relay_url,
                            "listening",
                            None,
                        );
                    }
                    None
                }
                _ = async {
                    match heartbeat.as_mut() {
                        Some(hb) => hb.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx;
                    if !pool_ready {
                        tracing::debug!("heartbeat_skipped_pool_not_ready");
                    } else if queue.has_flushable_work() {
                        tracing::debug!("heartbeat_skipped_events");
                        for (scope, thread_tags) in
                            dispatch_pending(&mut pool, &mut queue, &ctx, &mut last_activity, observer.as_ref())
                        {
                            typing_channels.insert(scope, thread_tags);
                        }
                    } else if pool.any_idle() {
                        dispatch_heartbeat(&mut pool, &ctx, &mut heartbeat_in_flight);
                    } else {
                        tracing::debug!("heartbeat_skipped_busy");
                    }
                    None
                }
                _ = async {
                    match presence_heartbeat.as_mut() {
                        Some(t) => t.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx;
                    // Abort previous heartbeat if still in flight (prevents race on shutdown).
                    if let Some(h) = presence_task.take() {
                        h.abort();
                    }
                    let pp = presence_publisher.clone();
                    let pk = presence_keys.clone();
                    presence_task = Some(tokio::spawn(async move {
                        if let Err(e) = publish_presence(&pp, &pk, "online").await {
                            tracing::warn!("presence heartbeat failed: {e}");
                        }
                    }));
                    None
                }
                _ = async {
                    match typing_refresh.as_mut() {
                        Some(t) => t.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = result_rx;
                    // Use try_publish (non-blocking) for typing indicators —
                    // they're ephemeral and must not block the main loop during
                    // relay reconnection (#35).
                    for (scope, thread_tags) in &typing_channels {
                        let ch = scope.channel_id();
                        if let Ok(event) = relay.build_typing_event(
                            ch,
                            thread_tags.root_event_id.as_deref(),
                            thread_tags.parent_event_id.as_deref(),
                        ) {
                            if let Err(e) = relay.try_publish_event(event) {
                                tracing::debug!("typing indicator dropped for {ch}: {e}");
                            }
                        }
                    }
                    None
                }
            }
        };

        match pool_event {
            Some(PoolEvent::Recovery(wake)) => {
                match wake {
                    recovery_wake::RecoveryWake::Respawn(rr) => {
                        crash_history[rr.index].respawn_in_flight = false;
                        match rr.result {
                            Ok((acp, protocol_version, agent_name)) => {
                                let agent = OwnedAgent {
                                    index: rr.index,
                                    acp,
                                    state: SessionState::default(),
                                    model_capabilities: None,
                                    desired_model: config.model.clone(),
                                    model_overridden: false,
                                    desired_model_request_id: None,
                                    desired_model_pending_ack: false,
                                    startup_effort: config.effort_level.clone(),
                                    agent_name,
                                    goose_system_prompt_supported: None,
                                    protocol_version,
                                };
                                pool.return_agent(agent);
                                tracing::info!(agent = rr.index, "respawn complete");
                            }
                            Err(e) => {
                                crash_history[rr.index].mark_spawn_failed();
                                tracing::warn!(
                                    agent = rr.index,
                                    "respawn failed: {e} — circuit re-opened"
                                );
                            }
                        }
                    }
                    // Maintenance runs at the top of the next iteration.
                    recovery_wake::RecoveryWake::Maintenance => continue,
                    recovery_wake::RecoveryWake::Retry => {}
                }
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
            }
            Some(PoolEvent::Job(id, event)) => {
                let queued = match job_notifications.as_ref() {
                    Some(jobs) => jobs.queue_event(&id, *event).await,
                    None => None,
                };
                if let Some(queued) = queued {
                    queue.push(queued);
                    if pool_ready {
                        for (scope, thread_tags) in dispatch_pending(
                            &mut pool,
                            &mut queue,
                            &ctx,
                            &mut last_activity,
                            observer.as_ref(),
                        ) {
                            typing_channels.insert(scope, thread_tags);
                        }
                    }
                }
            }
            Some(PoolEvent::Result(result)) => {
                let result_scope = result.source.scope().cloned();
                let action = handle_prompt_result(
                    &mut pool,
                    &mut queue,
                    config,
                    *result,
                    &mut heartbeat_in_flight,
                    &removed_channels,
                    &mut crash_history,
                    &respawn_tx,
                    &mut respawn_tasks,
                    observer.clone(),
                    Some(&ctx.rest_client),
                    &mut last_activity,
                );
                // Stop the typing indicator for the completed turn's exact scope
                // only if the scope is no longer in-flight — a sibling thread in
                // the same channel OR a replacement turn on the same scope (when
                // an expired turn completes late) must keep its indicator.
                if let Some(scope) = result_scope {
                    if !queue.is_scope_in_flight(&scope) {
                        typing_channels.remove(&scope);
                    }
                }
                match action {
                    LoopAction::Continue => {}
                    LoopAction::Exit => break,
                    LoopAction::AccountLimit(exit) => {
                        tracing::warn!(
                            limit = exit.limit.label(),
                            "model account limit reached — stopping the harness"
                        );
                        stopped_for_account_limit = Some(exit.limit.label());
                        if let Some(record) =
                            exit.continuation_record(chrono::Utc::now().timestamp())
                        {
                            checkpoint::record_account_limit(record);
                        }
                        exit.wait_for_notice().await;
                        break;
                    }
                }
                if drain_ready_join_results(
                    Some(&ctx.rest_client),
                    &mut pool,
                    &mut queue,
                    config,
                    &mut heartbeat_in_flight,
                    &removed_channels,
                    &mut typing_channels,
                    &mut crash_history,
                    &respawn_tx,
                    &mut respawn_tasks,
                    observer.clone(),
                )
                .is_exit()
                {
                    break;
                }
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
                // Only after dispatch, so work queued behind this turn counts
                // as busy and the save waits for the next idle point.
                turn_checkpoints.after_turn(checkpoint::Busy {
                    turn_in_flight: queue.has_in_flight() || heartbeat_in_flight,
                    prompt_tasks: !pool.join_set.is_empty(),
                    work_queued: queue.has_undispatched_work(),
                });
            }
            Some(PoolEvent::Panic(join_error)) => {
                tracing::error!("agent task panicked: {join_error}");
                recover_panicked_agent(
                    Some(&ctx.rest_client),
                    &mut pool,
                    &mut queue,
                    config,
                    join_error,
                    &mut heartbeat_in_flight,
                    &removed_channels,
                    &mut typing_channels,
                    &mut crash_history,
                    &respawn_tx,
                    &mut respawn_tasks,
                    observer.clone(),
                );
                if pool.live_count() == 0 && !any_respawn_in_flight(&crash_history) {
                    tracing::error!("all agents dead — exiting");
                    break;
                }
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
            }
            Some(PoolEvent::SteerAck(SteerAckEvent {
                channel_id,
                scope,
                target,
                event_id,
                ack,
            })) => {
                // Mid-turn steer attempt resolved (either transport:
                // `_goose/unstable/session/steer` or `_session/steering`).
                // Locked semantics (Eva + Max + Perci, unanimous on Option X):
                //
                //   Success
                //     The agent received the steer via the non-cancelling
                //     path. Drop the withheld event so normal dispatch
                //     never redelivers it.
                //
                //     Also covers `_session/steering`'s `startedNewTurn`
                //     outcome: the message was delivered, but into a fresh
                //     turn because the one being steered had already
                //     finished. Delivery is what this arm keys on, so the
                //     event is still dropped. The read loop deliberately
                //     does NOT renew its hard deadline in that case (the
                //     awaited turn is settled), while
                //     `extend_in_flight_deadline` below still applies —
                //     the agent really is running more work, so the
                //     channel's in-flight budget should reflect it.
                //
                //   Err(_) where the write never landed (Transport /
                //   ExpectedRunIdMissing):
                //     Delivery state of the underlying message is "never
                //     attempted on the wire". Release withheld back to the
                //     queue front AND issue the cancel+merge fallback so
                //     the message still reaches the agent.
                //
                //   Err(OutcomeRejected { .. })
                //     A `_session/steering` request returned a JSON-RPC
                //     success whose `outcome` was not `injected` or
                //     `startedNewTurn` (codex's `failed`, an unknown value,
                //     or a bare `{}` with no `outcome` at all). The steer
                //     did not land, so this is treated exactly like a write
                //     that never happened: release withheld AND fire the
                //     cancel+merge fallback. Handled by the catch-all
                //     `Err(_)` arm below.
                //
                //   Err(AgentError { code: -32601, .. })
                //     The agent returned method_not_found — it does not
                //     implement the steer extension. Release withheld AND
                //     fire the cancel+merge fallback so the message still
                //     reaches the agent via the universal path.
                //
                //   Err(AgentError { code: other, .. })
                //     The write landed and the agent returned a JSON-RPC
                //     error at the application level (e.g. wrong run id).
                //     The agent's turn is still running (or just completed).
                //     Release withheld for normal dispatch; do NOT fire the
                //     fallback signal — the agent already saw the steer
                //     attempt. If the turn is still running, normal dispatch
                //     re-delivers when it completes. If the turn already
                //     ended, there is nothing to cancel.
                //
                //   PromptCompletedNeutral
                //     The read loop wrote the steer (or was preparing to)
                //     but the prompt completed before the response landed.
                //     Delivery state is unknown — but the prompt completing
                //     means there is no in-flight turn to signal anymore.
                //     Release withheld for normal dispatch; do NOT fire
                //     the fallback signal (it would target a turn that
                //     just ended; normal dispatch already handles
                //     redelivery via the released queue entry).
                //
                //   Err(PromptCompleted)
                //     `SteerError::PromptCompleted` is returned synchronously
                //     by `pool::send_steer` when no task is in flight (handled
                //     in `try_native_steer`'s Err branch, which falls through
                //     to cancel+merge). It is never routed through the ack
                //     channel, so this variant never appears in `SteerAckEvent`.
                //
                //   Watcher Err (oneshot dropped)
                //     Should not happen — the read loop drains
                //     pending_steer on every return path. If it does,
                //     treat as PromptCompletedNeutral to avoid leaking
                //     the withheld event in `withheld_native_steer`.
                let (release_withheld, drop_withheld, signal_fallback) = match &ack {
                    Ok(pool::SteerAck::Success { .. }) => (false, true, false),
                    // -32601 = method_not_found: agent does not implement the
                    // steer extension. Fire cancel+merge so the message still
                    // reaches the agent.
                    Ok(pool::SteerAck::Err(pool::SteerError::AgentError { code, .. }))
                        if *code == -32601 =>
                    {
                        (true, false, true)
                    }
                    // AgentError: write landed, agent rejected it at the
                    // application level (e.g. wrong run id). Release for
                    // normal dispatch; no fallback signal (the turn is still
                    // running or just ended — either way there is nothing to
                    // cancel).
                    Ok(pool::SteerAck::Err(pool::SteerError::AgentError { .. })) => {
                        (true, false, false)
                    }
                    // Transport / ExpectedRunIdMissing / OutcomeRejected: the
                    // steer did not land. Release and fire the cancel+merge
                    // fallback so the message still reaches the agent.
                    Ok(pool::SteerAck::Err(_)) => (true, false, true),
                    Ok(pool::SteerAck::PromptCompletedNeutral) => (true, false, false),
                    Err(_recv_err) => (true, false, false),
                };
                tracing::info!(
                    channel = %channel_id,
                    event_id = %event_id,
                    ?ack,
                    release_withheld,
                    drop_withheld,
                    signal_fallback,
                    "non-cancelling steer ack received"
                );
                if let Ok(pool::SteerAck::Success { session_id }) = &ack {
                    let _ = extend_steered_turn_deadline(
                        &pool,
                        &mut queue,
                        &scope,
                        target,
                        config.max_turn_duration_secs,
                    );
                    if !pool.record_successful_steer(&scope, event_id.clone(), session_id.clone()) {
                        tracing::warn!(
                            channel = %channel_id,
                            event_id = %event_id,
                            "successful steer lost its in-flight delivery ledger"
                        );
                    }
                }
                if drop_withheld {
                    queue.remove_event(&scope, &event_id);
                }
                if release_withheld {
                    queue.release_native_steer(&scope, &event_id);
                }
                if signal_fallback {
                    // Universal cancel+merge fallback. Note: the
                    // queued event has already been released to the
                    // front of `queues[scope]`, so the cancel will pick
                    // it up as part of the merged batch and re-prompt the
                    // agent. Scope-exact so the fallback cancels the
                    // steered event's OWN thread, not a sibling thread
                    // in the same channel.
                    signal_in_flight_task_for_scope(&mut pool, &scope, ControlSignal::Steer);
                }
                // After releasing a withheld event, give dispatch a chance
                // to re-flush. If the prompt is still in flight, the
                // channel stays `in_flight_channels` and `flush_next`
                // skips it — but a Steer fallback signal sent above will
                // tear down the in-flight task; on its completion the
                // queue drains. We still try here in case the in-flight
                // task has already returned.
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
            }
            Some(PoolEvent::Wake(attempt, result)) => {
                let completion = result.as_ref().map(|_| ()).map_err(|error| error.clone());
                if let Err(error) =
                    pool_lifecycle.complete_wake(attempt, result, tokio::time::Instant::now())
                {
                    tracing::warn!(attempt, error, "discarding stale pool wake result");
                    continue;
                }
                match completion {
                    Ok(()) => {
                        pool = pool_lifecycle
                            .take_ready()
                            .expect("successful wake stores a ready pool");
                        pool_ready = true;
                        emit_runtime_lifecycle(
                            observer.as_ref(),
                            &runtime_start_nonce,
                            &pubkey_hex,
                            &config.relay_url,
                            "ready",
                            None,
                        );
                        for (scope, thread_tags) in dispatch_pending(
                            &mut pool,
                            &mut queue,
                            &ctx,
                            &mut last_activity,
                            observer.as_ref(),
                        ) {
                            typing_channels.insert(scope, thread_tags);
                        }
                    }
                    Err(error) => {
                        debug_assert_eq!(pool_lifecycle.failed_error(), Some(error.as_str()));
                        emit_runtime_lifecycle(
                            observer.as_ref(),
                            &runtime_start_nonce,
                            &pubkey_hex,
                            &config.relay_url,
                            "failed",
                            Some(&error),
                        );
                    }
                }
            }
            Some(PoolEvent::HoldDeadline) => {
                // A held thread must make progress even when every unrelated
                // relay/timer source is quiet. The deadline is derived from
                // the pool's first-held stamp, so this dispatch observes
                // `ForkAfterHold` and claims an idle worker immediately.
                for (scope, thread_tags) in dispatch_pending(
                    &mut pool,
                    &mut queue,
                    &ctx,
                    &mut last_activity,
                    observer.as_ref(),
                ) {
                    typing_channels.insert(scope, thread_tags);
                }
            }
            Some(PoolEvent::ThreadControl(verdict)) => {
                if let Some(controls) = thread_controls.as_mut() {
                    apply_thread_control(controls, verdict, &mut pool, &mut queue, &ctx).await;
                    if pool_ready {
                        for (scope, thread_tags) in dispatch_pending(
                            &mut pool,
                            &mut queue,
                            &ctx,
                            &mut last_activity,
                            observer.as_ref(),
                        ) {
                            typing_channels.insert(scope, thread_tags);
                        }
                    }
                }
            }
            None => {} // relay/heartbeat/shutdown branches handled inline above
        }
    }

    // A running background turn checkpoint gets 60s from the start of the
    // stop path, overlapping the drains below rather than adding to the
    // shutdown budget; past that the save on stop cancels it.
    let stop_started = tokio::time::Instant::now();
    let turn_checkpoint_deadline = stop_started + checkpoint::TURN_SAVE_SETTLE;

    // Drain wake tasks gracefully rather than aborting: an in-flight
    // initialize_agent_pool observes the shutdown watch at its biased per-slot
    // select and reaps its partially-spawned agents itself. `shutdown()` here
    // would abort the task mid-init and drop those AcpClients via best-effort
    // Drop — the exact zombie class the eager path's spawn-outside-the-timeout
    // comment exists to prevent. Fire the watch first so exits that bypass the
    // signal handlers (result channel closed, LoopAction::Exit) cancel the wake
    // just as promptly. Timeout is a backstop for a slot stuck outside the
    // select (e.g. in spawn); only then do we fall back to aborting.
    let _ = shutdown_tx.send(());
    let wake_drain = tokio::time::timeout(Duration::from_secs(30), async {
        while wake_tasks.join_next().await.is_some() {}
    })
    .await;
    if wake_drain.is_err() {
        tracing::warn!("wake task did not drain within grace period — aborting");
        wake_tasks.shutdown().await;
    }
    while let Ok((_attempt, result)) = wake_rx.try_recv() {
        if let Ok(mut awakened_pool) = result {
            shutdown_agent_pool(&mut awakened_pool).await;
        }
    }

    tracing::info!("shutdown: waiting for in-flight prompts");
    // 30 s is generous for in-flight prompts to be cancelled; using
    // max_turn_duration here would cause Ctrl+C to hang for up to an hour.
    let grace = Duration::from_secs(30);
    // Best-effort drain of both join_set and result_rx during the grace period.
    // Tasks that finish normally send their OwnedAgent through result_rx — we
    // explicitly shut them down here to reap child processes. If the grace
    // period expires, remaining tasks are aborted and fall back to
    // AcpClient::Drop (start_kill + try_wait — best-effort, not guaranteed).
    let mut drained = HashMap::new();
    let (rx_ref, js_ref) = pool.rx_and_join_set();
    let transcript_tasks = ctx.transcript_tasks.clone();
    let shutdown_result = tokio::time::timeout(grace, async {
        loop {
            tokio::select! {
                result = js_ref.join_next() => {
                    match result {
                        Some(Err(e)) => tracing::warn!("task error during shutdown: {e}"),
                        Some(Ok(())) => {}
                        None => break, // join_set empty
                    }
                }
                maybe_result = rx_ref.recv() => {
                    if let Some(mut pr) = maybe_result {
                        drained.insert(pr.turn_id.clone(),outcome_name(&pr.outcome));
 let idx = pr.agent.index;
                        pr.agent.acp.shutdown().await;
                        tracing::debug!(agent = idx, "reaped checked-out agent on shutdown");
                    }
                    // If None, channel closed — tasks are done.
                }
            }
        }
        // Every finished turn has handed its NIP-AT transcript publish to the
        // tracker; let those finish (each has its own 30 s bound) too.
        transcript_tasks.close();
        transcript_tasks.wait().await;
    })
    .await;
    if shutdown_result.is_err() {
        tracing::warn!(
            unpublished_transcripts = ctx.transcript_tasks.len(),
            "grace period expired, aborting remaining tasks"
        );
        pool.join_set.shutdown().await;
    }
    // Drain any remaining results that arrived after join_set drained but
    // before tasks were aborted.
    while let Ok(mut pr) = pool.result_rx_try_recv() {
        drained.insert(pr.turn_id.clone(), outcome_name(&pr.outcome));
        let idx = pr.agent.index;
        pr.agent.acp.shutdown().await;
        tracing::debug!(agent = idx, "reaped late-arriving agent on shutdown");
    }
    if let Some(handle) = observer.as_ref() {
        for meta in pool.task_map().values() {
            shutdown_terminal(handle, meta, drained.get(&meta.turn_id).copied());
        }
    }
    // Explicitly shut down idle agents still sitting in their slots.
    for slot in pool.agents_mut().iter_mut() {
        if let Some(agent) = slot.take() {
            let idx = agent.index;
            let mut acp = agent.acp;
            acp.shutdown().await;
            tracing::debug!(agent = idx, "reaped idle agent on shutdown");
        }
    }
    drop(pool);

    // Abort any in-flight respawn tasks. They may be sleeping in backoff or
    // running spawn_and_init — either way, we don't want them spawning new
    // children after the main loop has exited. RespawnGuard::Drop sends a
    // failure result for aborted tasks, so respawn_in_flight is cleared.
    respawn_tasks.shutdown().await;

    // Drain any respawn results that completed before the abort. Explicitly
    // shut down returned agents instead of relying on AcpClient::Drop.
    while let Ok(rr) = respawn_rx.try_recv() {
        if let Ok((mut acp, _, _)) = rr.result {
            acp.shutdown().await;
            tracing::debug!(agent = rr.index, "reaped respawned agent on shutdown");
        }
    }

    // Cancel any in-flight presence heartbeat before sending offline.
    if let Some(h) = presence_task.take() {
        h.abort();
        let _ = h.await;
    }

    // Best-effort: set presence to offline before exiting.
    if config.presence_enabled {
        match tokio::time::timeout(
            Duration::from_secs(2),
            publish_presence(&presence_publisher, &presence_keys, "offline"),
        )
        .await
        {
            Ok(Ok(_)) => tracing::info!("presence set to offline"),
            Ok(Err(e)) => tracing::warn!("failed to set offline presence: {e}"),
            Err(_) => tracing::warn!("offline presence timed out"),
        }
    }

    // Offline goes first: the agent stopped accepting work at drain, and the
    // checkpoint may take up to its full timeout. Settle the background save
    // before starting the final save, using the deadline captured at drain.
    turn_checkpoints.settle(turn_checkpoint_deadline).await;
    let checkpoint_result = if config.checkpoint_on_stop {
        checkpoint::save(observer.as_ref(), stop_started + checkpoint::STOP_BUDGET).await
    } else {
        Ok(())
    };

    drain_observer_publisher(relay_observer_publisher_task, observer.as_ref()).await;

    #[cfg(unix)]
    let checkpoint_result = if let Some(handle) = job_events {
        let reporting = handle.drain(Duration::from_secs(5)).await;
        checkpoint_result.and(reporting)
    } else {
        checkpoint_result
    };

    // Graceful relay shutdown — sends WebSocket close frame and waits up to 5s
    // for the background task to finish, rather than aborting immediately (#40).
    relay.shutdown().await;

    if let Some(handle) = &observer {
        let details = match stopped_for_account_limit {
            Some(limit) => serde_json::json!({"reason": "account_limit", "limit": limit}),
            None => serde_json::json!({}),
        };
        handle.emit(
            "harness_stopped",
            None,
            &observer::ObserverContext::default(),
            details,
        );
    }
    tracing::info!("buzz-acp stopped");
    checkpoint_result
}

enum LoopAction {
    Continue,
    Exit,
    /// The model account cannot run another turn: post the notice, then stop.
    AccountLimit(AccountLimitExit),
}

impl LoopAction {
    fn is_exit(&self) -> bool {
        !matches!(self, Self::Continue)
    }
}

/// How long a hosted harness that hit its model account limit waits for the
/// thread notice before it stops. The relay client bounds each request; this
/// bounds the whole post, including an edit-target lookup.
const ACCOUNT_LIMIT_NOTICE_GRACE: Duration = Duration::from_secs(15);

/// A hosted harness stopping because its model account reached a limit.
struct AccountLimitExit {
    limit: account_limit::AccountLimit,
    /// The thread notice being posted; `None` without a relay client, or
    /// when the manager continues the thread and posts the notice.
    notice: Option<tokio::task::JoinHandle<()>>,
    /// For a continued thread: the oldest event of the failed batch, where
    /// the continuation's replay starts.
    floor: Option<u64>,
}

impl AccountLimitExit {
    /// The manager's stop record for a continued thread
    /// (`docs/work-account-routing.md` §Usage limit during a thread).
    fn continuation_record(&self, now: i64) -> Option<serde_json::Value> {
        let floor = self.floor?;
        Some(serde_json::json!({
            "limit": self.limit.label(),
            "resets_at": self.limit.resets_at(now),
            "floor": floor,
        }))
    }

    /// Let the notice land before the stop path; the requester otherwise sees
    /// the agent go silent.
    async fn wait_for_notice(self) {
        let Some(notice) = self.notice else {
            return;
        };
        if tokio::time::timeout(ACCOUNT_LIMIT_NOTICE_GRACE, notice)
            .await
            .is_err()
        {
            tracing::warn!(
                limit = self.limit.label(),
                "account-limit notice did not finish before shutdown"
            );
        }
    }
}

fn event_mentions_agent(event: &nostr::Event, agent_pubkey_hex: &str) -> bool {
    event.tags.iter().any(|t| {
        t.as_slice().first().map(|s| s.as_str()) == Some("p")
            && t.as_slice().get(1).map(|s| s.as_str()) == Some(agent_pubkey_hex)
    })
}

/// Whether a bound workspace admits a relay event; an unbound harness admits
/// everything. Before edit routing resolves (`routed_scope` is `None`), a
/// kind:9 message is checked against its own thread tags and other kinds only
/// by channel. Once routed, the resolved session scope must be the bound thread.
fn bound_session_admits(
    binding: Option<&config::BoundSession>,
    buzz_event: &relay::BuzzEvent,
    routed_scope: Option<&scope::SessionScope>,
) -> bool {
    let Some(binding) = binding else {
        return true;
    };
    if buzz_event.channel_id != binding.channel_id() {
        return false;
    }
    match routed_scope {
        Some(scope) => binding.accepts(scope),
        None if matches!(binding, config::BoundSession::DirectMessage { .. }) => true,
        None => {
            u32::from(buzz_event.event.kind.as_u16()) != KIND_STREAM_MESSAGE
                || binding.accepts(&scope::SessionScope::derive(
                    scope::SessionPolicy::Thread,
                    buzz_event.channel_id,
                    false,
                    &buzz_event.event,
                ))
        }
    }
}

fn is_owner_control_command(
    event: &nostr::Event,
    kind_u32: u32,
    command: &str,
    agent_pubkey_hex: &str,
) -> bool {
    kind_u32 == KIND_STREAM_MESSAGE
        && event.content.trim() == command
        && event_mentions_agent(event, agent_pubkey_hex)
}

// ── signal_in_flight_task ─────────────────────────────────────────────────────

/// Decide which [`ControlSignal`] (if any) to send to an in-flight turn when a
/// new, already-author-gated event arrives for that channel.
///
/// Returns `None` to leave the in-flight turn untouched (the event waits in the
/// queue and is delivered when the turn completes). Author eligibility — owner
/// ∪ allowlist ∪ siblings — is enforced upstream by the inbound author gate, so
/// `Steer`/`Interrupt` apply to every event that reaches this point; only
/// `OwnerInterrupt` re-checks authorship (owner-only) here.
///
/// `owner` is the resolved owner pubkey hex, if known.
fn mode_gate_signal(
    handling: MultipleEventHandling,
    author_hex: &str,
    owner: Option<&str>,
) -> Option<ControlSignal> {
    match handling {
        MultipleEventHandling::Queue => None,
        MultipleEventHandling::Steer => Some(ControlSignal::Steer),
        MultipleEventHandling::Interrupt => Some(ControlSignal::Interrupt),
        MultipleEventHandling::OwnerInterrupt => match owner {
            Some(o) if author_hex == o => Some(ControlSignal::Interrupt),
            _ => None,
        },
    }
}

/// Send a control signal to the in-flight task for `channel_id`.
///
/// Channel-targeted: refuses channels with multiple session scopes. Used only
/// by desktop observer frames (`cancel_turn` / `switch_model`), which carry a
/// bare `channelId` and no thread context. Every thread-aware
/// path — mid-turn steering/interruption and the owner `!cancel` / `!rotate`
/// commands, whose triggering event carries NIP-10 thread tags — uses
/// [`signal_in_flight_task_for_scope`], which targets one exact
/// [`scope::SessionScope`] so a signal for thread A can never hit thread B
/// running in the same channel.
///
/// Returns `true` if a signal was sent, `false` if no in-flight task was found.
fn signal_in_flight_task(
    pool: &mut AgentPool,
    channel_id: uuid::Uuid,
    mode: ControlSignal,
) -> bool {
    if pool.channel_control_is_ambiguous(channel_id) {
        return false;
    }
    let entry = pool
        .task_map_mut()
        .values_mut()
        .find(|m| m.channel_id == Some(channel_id));

    if let Some(meta) = entry {
        if let Some(tx) = meta.control_tx.take() {
            tracing::info!(channel = %channel_id, ?mode, "control signal sent to in-flight task");
            let _ = tx.send(mode);
            return true;
        }
    }
    false
}

/// Thread controls for a bound thread session, read through `rest`.
fn bound_thread_controls(
    config: &Config,
    rest: &relay::RestClient,
) -> Option<(
    thread_control::ThreadControls,
    tokio::sync::mpsc::UnboundedReceiver<thread_control::Verdict>,
)> {
    let Some(config::BoundSession::Thread {
        channel_id,
        thread_root,
    }) = &config.bound_session
    else {
        return None;
    };
    let root = nostr::EventId::from_hex(thread_root).ok()?;
    Some(thread_control::ThreadControls::new(
        *channel_id,
        root,
        Arc::new(rest.clone()),
        rest.keys.clone(),
    ))
}

/// Apply a judged thread control. A pause holds the thread's queue, reports
/// `stopped: paused by <name>`, cancels the running turn (its batch is
/// dropped, so it does not restart), and refuses queued new work. A resume
/// releases the queue; the caller dispatches next.
async fn apply_thread_control(
    controls: &mut thread_control::ThreadControls,
    verdict: thread_control::Verdict,
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    ctx: &PromptContext,
) {
    match controls.apply(verdict, queue) {
        thread_control::Change::Paused { by } => {
            let scope = controls.scope().clone();
            let running = queue.is_scope_in_flight(&scope);
            tracing::info!(scope = %scope.telemetry_label(), %by, running, "thread paused");
            if let (Some(reporter), Some(root)) = (&ctx.progress, scope.root_event_id()) {
                if let Ok(root) = nostr::EventId::from_hex(root) {
                    reporter
                        .paused(scope.channel_id(), root, &by, running)
                        .await;
                }
            }
            signal_in_flight_task_for_scope(pool, &scope, ControlSignal::Cancel);
            controls.refuse_queued(queue);
        }
        thread_control::Change::Resumed => {
            let scope = controls.scope().clone();
            tracing::info!(scope = %scope.telemetry_label(), "thread resumed");
            // An interrupted turn requeued during the pause does not restart.
            let dropped = controls.drop_cancelled(queue);
            controls.refuse(dropped);
            if let (Some(reporter), Some(root)) = (&ctx.progress, scope.root_event_id()) {
                if let Ok(root) = nostr::EventId::from_hex(root) {
                    reporter.resumed(scope.channel_id(), root).await;
                }
            }
        }
        thread_control::Change::None => {}
    }
}

/// Send a control signal to the in-flight task for one exact session scope.
///
/// The scope-precise counterpart of [`signal_in_flight_task`]: mid-turn
/// steer/interrupt must target the thread the triggering event belongs to, not
/// “whichever task the channel happens to have first” — otherwise two threads
/// running concurrently in one channel could steer each other.
///
/// Returns `true` if a signal was sent, `false` if no in-flight task matched.
fn signal_in_flight_task_for_scope(
    pool: &mut AgentPool,
    scope: &scope::SessionScope,
    mode: ControlSignal,
) -> bool {
    let entry = pool
        .task_map_mut()
        .values_mut()
        .find(|m| m.scope.as_ref() == Some(scope));

    if let Some(meta) = entry {
        if let Some(tx) = meta.control_tx.take() {
            tracing::info!(
                channel = %scope.channel_id(),
                scope = %scope.telemetry_label(),
                ?mode,
                "control signal sent to in-flight task (scope-exact)"
            );
            let _ = tx.send(mode);
            return true;
        }
    }
    false
}

/// Attempt the non-cancelling (ACP) steer for a freshly-queued event.
///
/// Caller invariants:
/// - `event` has already been pushed into `EventQueue::queues[channel_id]`
///   via [`EventQueue::push`] — its `event.id` must still be locatable
///   there so [`EventQueue::mark_native_steer_pending`] can move it to the
///   side table.
/// - `multiple_event_handling` resolved to `ControlSignal::Steer`; this
///   function is the non-cancelling fork of that signal.
///
/// Returns `true` if the native attempt was accepted by the read loop
/// (capacity-1 mpsc `try_send` succeeded, event withheld synchronously,
/// ack watcher spawned). On `true` the caller MUST NOT issue the
/// universal cancel+merge `ControlSignal::Steer` fallback — the watcher
/// will issue it from the ack arm if the native attempt fails.
///
/// Returns `false` if `pool.send_steer` failed (no in-flight task,
/// `steer_tx` already full from a prior in-flight steer, or read loop
/// torn down). The caller MUST fall through to
/// `signal_in_flight_task(channel_id, ControlSignal::Steer)` so the
/// event still reaches the agent via the universal path.
///
/// The withheld event is NOT released here on `false` because no withhold
/// was established: `mark_native_steer_pending` only runs on `Ok(())`.
fn try_native_steer(
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    scope: scope::SessionScope,
    be: queue::BatchEvent,
    steer_ack_tx: &mpsc::UnboundedSender<SteerAckEvent>,
) -> bool {
    let channel_id = scope.channel_id();
    // Build the steer body: framing strings come from
    // `queue::native_steer_framing()` (Eva's drift-proof requirement —
    // native and cancel+merge fallback share these so the agent gets the
    // same orientation regardless of transport). The single event block
    // is rendered by `queue::format_event_block`, the same function
    // `queue::format_prompt` uses internally for `[Buzz event: …]`
    // sections, so the rendering also cannot drift.
    //
    // Passing `None` for `channel_info` / `profile_lookup` is intentional:
    // native steer is a *delta* into a live turn — the agent already saw
    // channel context and the actor's profile in the original prompt,
    // duplicating it here would defeat the point of non-cancelling
    // steering (which is to inject only what's new).
    // The caller steers natively only a message that replies where the
    // running turn replies (`ReplyRoute::accepts_steer`), so the turn's own
    // `<context>` still routes the reply. An edit's
    // block names its original (`Edit of:`) and the original's thread root.
    let event_id_hex = be.event.id.to_hex();
    let body = native_steer_body(channel_id, &be);

    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<pool::SteerAck>();
    let request = pool::SteerRequest {
        prompt_blocks: vec![body],
        ack_tx,
    };

    match pool.send_steer_with_target(&scope, request) {
        Ok(target) => {
            // Withhold the queued event synchronously BEFORE spawning
            // the watcher: this closes the race where `mark_complete`
            // clears `in_flight_channels` and a stray `flush_next` could
            // re-deliver the event via normal dispatch. See
            // `EventQueue::mark_native_steer_pending` docs at queue.rs:606.
            let withheld = queue.mark_native_steer_pending(&scope, &event_id_hex);
            if !withheld {
                // Race: the event was already drained out of the queue
                // before we got here (e.g. a concurrent flush picked it
                // up). The steer is on the wire; if it succeeds the
                // agent gets it via the native path AND normal
                // dispatch — duplicate delivery is benign (agent gets
                // the same message twice). Log so this is visible if it
                // ever happens in production.
                tracing::warn!(
                    channel = %channel_id,
                    event_id = %event_id_hex,
                    "native steer accepted by read loop but event was not in queue to withhold \
                     — possible duplicate delivery if steer succeeds"
                );
            }
            let ack_tx_clone = steer_ack_tx.clone();
            let event_id_for_watcher = event_id_hex.clone();
            let scope_for_watcher = scope.clone();
            tokio::spawn(async move {
                let ack = ack_rx.await;
                let _ = ack_tx_clone.send(SteerAckEvent {
                    channel_id,
                    scope: scope_for_watcher,
                    target,
                    event_id: event_id_for_watcher,
                    ack,
                });
            });
            true
        }
        Err(e) => {
            // Structured fixed-reason label from the stock admission owner
            // (`pool::send_steer`): task_absent / sender_absent /
            // mailbox_full / mailbox_closed. Only admission refusals reach
            // this arm — the ack watcher is spawned solely on `Ok(())`, so
            // ack-native write failures are logged by the main loop's
            // SteerAck arm instead and are never conflated with admission.
            // The label never carries request content.
            let reason = e
                .admission_reason()
                .map(|reason| reason.as_str())
                .unwrap_or("unclassified");
            tracing::info!(
                channel = %channel_id,
                reason,
                "non-cancelling steer not accepted — falling back to cancel+merge"
            );
            false
        }
    }
}

/// Extend the in-flight deadline only if the exact task and lease generation
/// that accepted the native steer are still active on `scope`.
fn extend_steered_turn_deadline(
    pool: &AgentPool,
    queue: &mut EventQueue,
    scope: &scope::SessionScope,
    target: pool::SteerTarget,
    max_turn_duration_secs: u64,
) -> bool {
    let Some(meta) = pool.task_map().get(&target.task_id) else {
        return false;
    };
    if meta.scope.as_ref() != Some(scope) {
        return false;
    }
    match (&meta.in_flight_lease, target.lease_generation) {
        (Some(lease), Some(expected_gen)) if lease.generation() == expected_gen => {
            lease.extend_deadline(queue, max_turn_duration_secs)
        }
        (Some(_), _) | (None, Some(_)) => false,
        (None, None) => {
            queue.extend_in_flight_deadline(scope, max_turn_duration_secs);
            true
        }
    }
}

/// Render the prompt delta sent by [`try_native_steer`].
fn native_steer_body(channel_id: Uuid, be: &queue::BatchEvent) -> String {
    let (tag, closing) = queue::native_steer_framing();
    let event_block = queue::format_event_block(channel_id, None, be, None);
    let new_message = prompt_framing::semantic_section(tag, "");
    let event_section = prompt_framing::semantic_section_with_attributes(
        "buzz-event",
        &[("type", be.prompt_tag.as_str())],
        &event_block,
    );
    format!("{new_message}\n\n{event_section}\n\n{closing}")
}

// ── try_native_steer fallback-log tests ───────────────────────────────────────
//
// Regression for the production tracing event `try_native_steer`'s Err arm
// emits before the caller falls back to the universal cancel+merge path. The
// `send_steer` admission-reason tests in pool.rs pin the refusal *labels*
// through `SteerError::admission_reason` alone — mutating this log's `reason`
// field leaves that suite green. These tests instead drive the REAL
// `try_native_steer` (real pool, real queue, real signed event, real steer
// body construction) through each of the four admission refusal branches and
// pin the log itself: the exact reason label, the exact production message,
// exactly the `channel`+`reason` fields (never request or error content), and
// the unchanged `false` return that keeps the caller on the fallback.
#[cfg(test)]
mod try_native_steer_fallback_log_tests {
    use super::*;
    use crate::pool::{SteerRequest, TaskMeta};
    use nostr::{EventBuilder, Keys, Kind};
    use tracing_subscriber::layer::SubscriberExt;

    /// Sentinel carried in the real event content — it flows into the steer
    /// request body `try_native_steer` builds, and the fallback log must
    /// never surface it.
    const SECRET_REQUEST_CONTENT: &str = "SECRET-STEER-REQUEST-CONTENT";

    /// One captured fallback log event: the exact values recorded for the
    /// message/channel/reason fields, plus the names of any field beyond
    /// that fixed vocabulary.
    #[derive(Debug, Default)]
    struct FallbackLog {
        message: Option<String>,
        channel: Option<String>,
        reason: Option<String>,
        unexpected_fields: Vec<String>,
    }

    /// Records event field values (str values via `record_str`, Display and
    /// format_args values via `record_debug`, exactly as tracing routes them)
    /// and collects any field outside the fixed message/channel/reason set.
    #[derive(Debug, Default)]
    struct Recorder {
        log: FallbackLog,
    }

    impl Recorder {
        fn store(&mut self, name: &str, value: String) {
            match name {
                "message" => self.log.message = Some(value),
                "channel" => self.log.channel = Some(value),
                "reason" => self.log.reason = Some(value),
                _ => self.log.unexpected_fields.push(name.to_string()),
            }
        }
    }

    impl tracing::field::Visit for Recorder {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.store(field.name(), value.to_string());
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.store(field.name(), format!("{value:?}"));
        }
    }

    /// Captures INFO events on `buzz_acp` carrying a `reason` field — the
    /// fallback log's signature — mirroring the workspace's Layer+Visit
    /// capture fixture (buzz-agent `count_silent_turn_warnings`).
    struct Capture {
        logs: Arc<std::sync::Mutex<Vec<FallbackLog>>>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != tracing::Level::INFO {
                return;
            }
            if event.metadata().target() != "buzz_acp" {
                return;
            }
            let mut recorder = Recorder::default();
            event.record(&mut recorder);
            if recorder.log.reason.is_some() {
                self.logs
                    .lock()
                    .unwrap()
                    .push(std::mem::take(&mut recorder.log));
            }
        }
    }

    /// Conversation scope for the steered channel — the same shape the
    /// pool.rs admission fixtures use.
    fn steer_scope() -> scope::SessionScope {
        scope::SessionScope::Conversation {
            channel_id: Uuid::nil(),
        }
    }

    /// A real signed kind:20001 stream message whose content becomes part of
    /// the real steer request body `try_native_steer` builds.
    fn stream_event() -> nostr::Event {
        EventBuilder::new(
            Kind::Custom(KIND_STREAM_MESSAGE as u16),
            SECRET_REQUEST_CONTENT,
        )
        .sign_with_keys(&Keys::generate())
        .expect("sign test stream message")
    }

    /// Insert an in-flight task_map entry for `scope` carrying `steer_tx`,
    /// mirroring `mark_agent_busy` — the existing seam for simulating an
    /// in-flight prompt task without spawning a real agent turn (same shape
    /// as the pool.rs `mark_agent_busy_with_steer_tx` fixture).
    fn mark_in_flight_with_steer_tx(
        pool: &mut AgentPool,
        busy_scope: scope::SessionScope,
        steer_tx: Option<tokio::sync::mpsc::Sender<SteerRequest>>,
    ) {
        let abort = pool.join_set.spawn(async {});
        pool.task_map_mut().insert(
            abort.id(),
            TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(busy_scope.channel_id()),
                scope: Some(busy_scope),
                turn_id: "t".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
    }

    /// Drive the REAL `try_native_steer` exactly as the production caller
    /// (`QueuedNormalListenerEvent::steer_or_interrupt`) does — event already
    /// pushed into the queue, steer-eligible event, live steer-ack channel —
    /// under a capturing subscriber. Returns the function's return value and
    /// the fallback logs it emitted on this thread.
    fn try_native_steer_capturing(pool: &mut AgentPool) -> (bool, Vec<FallbackLog>) {
        let busy_scope = steer_scope();
        let event = stream_event();
        let mut queue = EventQueue::new(DedupMode::Queue);
        // Caller invariant: the event is already queued before the steer
        // attempt (see `try_native_steer`'s doc comment).
        assert!(
            queue.push(QueuedEvent {
                channel_id: Uuid::nil(),
                scope: busy_scope.clone(),
                event: event.clone(),
                received_at: std::time::Instant::now(),
                prompt_tag: "mention".into(),
                edit: None,
            }),
            "queued event must be accepted before the steer attempt"
        );
        let (steer_ack_tx, _steer_ack_rx) = mpsc::unbounded_channel::<SteerAckEvent>();
        let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Capture { logs: logs.clone() });
        let returned = tracing::subscriber::with_default(subscriber, || {
            try_native_steer(
                pool,
                &mut queue,
                busy_scope.clone(),
                queue::BatchEvent {
                    event,
                    prompt_tag: "mention".into(),
                    received_at: std::time::Instant::now(),
                    edit: None,
                },
                &steer_ack_tx,
            )
        });
        let logs_out = std::mem::take(&mut *logs.lock().unwrap());
        (returned, logs_out)
    }

    /// Assert the captured logs are exactly one production fallback event for
    /// `expected_reason`: exact message, exact reason, exact channel, no
    /// additional fields, and no request or error content anywhere.
    fn assert_single_fallback_log(logs: &[FallbackLog], expected_reason: &str) {
        assert_eq!(
            logs.len(),
            1,
            "exactly one fallback log must be emitted per refusal, got {logs:?}"
        );
        let log = &logs[0];
        assert_eq!(
            log.message.as_deref(),
            Some("non-cancelling steer not accepted — falling back to cancel+merge"),
            "fallback log message must stay the exact production bytes"
        );
        assert_eq!(
            log.reason.as_deref(),
            Some(expected_reason),
            "fallback log reason must be the exact admission label"
        );
        let expected_channel = Uuid::nil().to_string();
        assert_eq!(
            log.channel.as_deref(),
            Some(expected_channel.as_str()),
            "fallback log channel must be the scope's channel id"
        );
        assert!(
            log.unexpected_fields.is_empty(),
            "fallback log must carry only channel+reason — no request/error \
             content fields: {:?}",
            log.unexpected_fields
        );
        let rendered = format!("{log:?}");
        assert!(
            !rendered.contains(SECRET_REQUEST_CONTENT),
            "fallback log must not leak request content: {rendered}"
        );
    }

    /// No in-flight task owns the scope: `send_steer` refuses with
    /// `PromptCompleted`, classified as `task_absent`.
    #[test]
    fn try_native_steer_logs_task_absent_reason_and_keeps_fallback() {
        let mut pool = AgentPool::from_slots(vec![]);
        let (returned, logs) = try_native_steer_capturing(&mut pool);
        assert!(
            !returned,
            "refused native steer must keep the cancel+merge fallback"
        );
        assert_single_fallback_log(&logs, "task_absent");
    }

    /// The in-flight task has no steer sender installed: `sender_absent`.
    #[tokio::test]
    async fn try_native_steer_logs_sender_absent_reason_and_keeps_fallback() {
        let mut pool = AgentPool::from_slots(vec![]);
        mark_in_flight_with_steer_tx(&mut pool, steer_scope(), None);
        let (returned, logs) = try_native_steer_capturing(&mut pool);
        assert!(
            !returned,
            "refused native steer must keep the cancel+merge fallback"
        );
        assert_single_fallback_log(&logs, "sender_absent");
    }

    /// The capacity-1 steer mailbox already holds one in-flight steer:
    /// `mailbox_full`.
    #[tokio::test]
    async fn try_native_steer_logs_mailbox_full_reason_and_keeps_fallback() {
        let mut pool = AgentPool::from_slots(vec![]);
        let (tx, _rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
        mark_in_flight_with_steer_tx(&mut pool, steer_scope(), Some(tx.clone()));
        let (ack_tx, _ack_rx) = tokio::sync::oneshot::channel::<pool::SteerAck>();
        tx.try_send(SteerRequest {
            prompt_blocks: vec!["first in-flight steer".into()],
            ack_tx,
        })
        .expect("capacity-1 mailbox accepts the first in-flight steer");
        let (returned, logs) = try_native_steer_capturing(&mut pool);
        assert!(
            !returned,
            "refused native steer must keep the cancel+merge fallback"
        );
        assert_single_fallback_log(&logs, "mailbox_full");
    }

    /// The read loop's steer receiver is torn down: `mailbox_closed`.
    #[tokio::test]
    async fn try_native_steer_logs_mailbox_closed_reason_and_keeps_fallback() {
        let mut pool = AgentPool::from_slots(vec![]);
        let (tx, rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
        mark_in_flight_with_steer_tx(&mut pool, steer_scope(), Some(tx));
        drop(rx); // read loop torn down before this steer arrived
        let (returned, logs) = try_native_steer_capturing(&mut pool);
        assert!(
            !returned,
            "refused native steer must keep the cancel+merge fallback"
        );
        assert_single_fallback_log(&logs, "mailbox_closed");
    }
}

// ── dispatch_pending ──────────────────────────────────────────────────────────

/// Flush queued work to available agents.
fn dispatch_pending(
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    ctx: &Arc<PromptContext>,
    last_activity: &mut tokio::time::Instant,
    observer: Option<&observer::ObserverHandle>,
) -> Vec<(scope::SessionScope, ThreadTags)> {
    // Keyed by the exact session scope, not the channel: two threads dispatching
    // concurrently in one channel get distinct typing entries so completing one
    // never clears the other's indicator.
    let mut dispatched_channels = Vec::new();
    // Batches held back this cycle because the worker that owns their thread's
    // session is busy. They stay flushed-out of the queue (in-flight) until we
    // release them at the end so `flush_next` cannot re-pick them mid-loop;
    // releasing requeues them so the next dispatch (when the owner returns, or
    // once the bounded hold expires) reuses that exact session or forks a fresh
    // one instead of starving.
    let mut held: Vec<queue::InFlightBatch> = Vec::new();
    // One clock read for the whole cycle so every batch's bounded-hold window is
    // measured against the same instant.
    let now = tokio::time::Instant::now();
    loop {
        let lease = match queue.flush_next_in_flight() {
            Some(lease) => lease,
            None => break,
        };
        let channel_id = lease.channel_id();
        let scope = lease.scope().clone();
        // Authoritative affinity, variant-gated and bounded: only a `Thread`
        // scope whose session owner is checked out (busy on another turn) is
        // held, and only until `HOLD_BUSY_OWNER_TIMEOUT` elapses. `Conversation`
        // scopes never hold — a busy owner there forks onto another idle worker,
        // so an active channel cannot starve a sibling channel on a shared
        // worker. A held thread that outwaits the window forks a fresh session
        // rather than starve behind an unbounded turn.
        let forked_after_hold = match pool.hold_decision(&scope, now, pool::HOLD_BUSY_OWNER_TIMEOUT)
        {
            pool::HoldDecision::Hold {
                held_for,
                owner_index,
            } => {
                tracing::info!(
                    channel = %channel_id,
                    scope = %scope.telemetry_label(),
                    owner_index,
                    held_for_secs = held_for.as_secs_f64(),
                    "busy-owner hold — thread session owner busy; awaiting its return"
                );
                if let Some(observer) = observer {
                    observer.emit(
                        "busy_owner_hold",
                        None,
                        &observer::context_for(Some(channel_id), None, None),
                        serde_json::json!({
                            "scope": scope.telemetry_label(),
                            "ownerIndex": owner_index,
                            "heldForSecs": held_for.as_secs_f64(),
                            "timeoutSecs": pool::HOLD_BUSY_OWNER_TIMEOUT.as_secs_f64(),
                        }),
                    );
                }
                held.push(lease);
                continue;
            }
            pool::HoldDecision::ForkAfterHold {
                held_for,
                owner_index,
            } => Some((held_for, owner_index)),
            pool::HoldDecision::Dispatch => None,
        };
        let typing_scope = lease
            .batch()
            .events
            .last()
            .map(queue::BatchEvent::routing_thread_tags)
            .unwrap_or_default();
        // Scope-level affinity: reuse the worker that already holds THIS
        // thread's provider session so a temporarily busy worker cannot cause
        // another to open a duplicate session for the same thread.
        let affinity_hit = pool.has_session_for(&scope);
        let mut agent = match pool.try_claim(Some(&scope)) {
            Some(a) => a,
            None => {
                let pending = queue.pending_channels();
                tracing::debug!(pending_channels = pending, "pool_exhausted");
                let _ = lease.requeue_preserving_order(queue);
                break;
            }
        };
        // Consume a bounded hold only after a worker was actually claimed.
        // If every slot is checked out, the expired stamp remains sticky and
        // the worker-return event retries immediately instead of waiting for a
        // fresh timeout window.
        pool.clear_hold(&scope);
        if let Some((held_for, owner_index)) = forked_after_hold {
            tracing::warn!(
                channel = %channel_id,
                scope = %scope.telemetry_label(),
                owner_index,
                held_for_secs = held_for.as_secs_f64(),
                "busy-owner hold expired — forking fresh session on an idle worker"
            );
            if let Some(observer) = observer {
                observer.emit(
                    "busy_owner_hold_forked",
                    None,
                    &observer::context_for(Some(channel_id), None, None),
                    serde_json::json!({
                        "scope": scope.telemetry_label(),
                        "ownerIndex": owner_index,
                        "heldForSecs": held_for.as_secs_f64(),
                    }),
                );
            }
        }
        tracing::debug!(agent = agent.index, channel = %channel_id, scope = %scope.telemetry_label(), affinity_hit, "agent_claimed");

        let batch = lease.batch_arc();
        let recoverable_batch = match ctx.dedup_mode {
            DedupMode::Queue => Some(Arc::clone(&batch)),
            DedupMode::Drop => None,
        };

        let result_tx = pool.result_tx();
        let ctx_clone = Arc::clone(ctx);
        let agent_index = agent.index;

        // Mid-turn non-cancelling steer seam: install the per-turn steer
        // receiver on the read loop so the main loop's mode-gate fork
        // (see the `if accepted && queue.is_channel_in_flight(...)` block
        // in the relay event branch of the main `select!` loop) can drive
        // it via the matching sender stored in `TaskMeta.steer_tx`.
        // Installed for every prompt task: the read loop picks the steer
        // transport at write time from `active_run_id` and the agent's
        // advertised `_session/steering` capability, and acks
        // `ExpectedRunIdMissing` (→ cancel+merge) when it has neither.
        let (tx, rx) = tokio::sync::mpsc::channel::<pool::SteerRequest>(1);
        agent.acp.install_steer_rx(rx);
        let steer_tx = Some(tx);

        // Prompt text is now built inside run_prompt_task (needs async for
        // context fetching). Pass None for prompt_text; batch carries the data.
        let (control_tx, control_rx) = tokio::sync::oneshot::channel::<ControlSignal>();
        let turn_id = Uuid::new_v4().to_string();
        let task_turn_id = turn_id.clone();

        // Assign ownership before moving the worker into the task. If this is
        // a bounded-hold fork, the new generation immediately invalidates the
        // prior busy worker's copy when that worker eventually returns.
        let owner_generation =
            pool.record_scope_owner_with_protected(scope.clone(), agent.index, |candidate| {
                queue.has_pending_scope(candidate) || queue.is_scope_in_flight(candidate)
            });
        agent
            .state
            .set_scope_owner_generation(scope.clone(), owner_generation);
        agent.state.evict_idle_scopes(|candidate| {
            candidate == &scope
                || queue.has_pending_scope(candidate)
                || queue.is_scope_in_flight(candidate)
        });

        agent.prune_session_models();

        // The prompt task records how it routed replies, for the
        // native-steer guard (`EventQueue::in_flight_accepts_steer`).
        let prompt_routing = queue.in_flight_prompt_routing(&scope).unwrap_or_default();
        let handoff_completion = agent.acp.handoff_completion.clone();
        let abort_handle = pool.join_set.spawn(async move {
            pool::run_prompt_task_shared(
                agent,
                Some(batch),
                None,
                ctx_clone,
                result_tx,
                Some(control_rx),
                task_turn_id,
                prompt_routing,
            )
            .await;
        });

        pool.task_map_mut().insert(
            abort_handle.id(),
            pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id,
                recoverable_batch,
                handoff_completion,
                control_tx: Some(control_tx),
                steer_tx,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease),
            },
        );
        dispatched_channels.push((scope, typing_scope));
        *last_activity = tokio::time::Instant::now();
    }
    // Release held batches back to the queue (owner busy). They were flushed
    // out (in-flight) so they could not be re-picked above; requeue preserves
    // their timestamps and releases the in-flight lease, leaving them queued
    // for the next dispatch when the owner frees up.
    for lease in held {
        let _ = lease.requeue_preserving_order(queue);
    }
    tracing::debug!(
        dispatched = dispatched_channels.len(),
        queue_depth = queue.pending_channels(),
        "dispatch_pending"
    );
    dispatched_channels
}

/// Returns `true` when `error` is a non-retryable authentication failure.
///
/// Retrying auth errors is harmful: the token won't self-repair between
/// attempts, so each retry wastes an attempt slot, delays the visible failure,
/// and burns the user's context window. Dead-letter immediately and surface a
/// re-authentication hint instead.
///
/// # Classification rationale
///
/// Auth failures arrive as [`acp::AcpError::AgentError`] with a message
/// surfaced from the upstream CLI. Two narrow patterns reliably identify
/// non-transient auth failures observed in the field:
///
/// - `"Re-authenticate"` — emitted by the Claude CLI when an OAuth token has
///   expired ("OAuth access token has expired. Re-authenticate to continue.").
///   Specific to the auth-expiry flow; does not appear in unrelated errors.
/// - `"API Error: 401"` — present in Claude/Codex HTTP-401 responses; 401 is
///   the standard auth-failure status and does not arise from network blips.
///
/// False positives (misclassifying a transient error as non-retryable) silently
/// drop a user message, which is worse than a false negative (extra retries on
/// an auth error). Both patterns are therefore chosen for high precision.
fn is_auth_error(error: &acp::AcpError) -> bool {
    let acp::AcpError::AgentError { message, .. } = error else {
        return false;
    };
    message.contains("Re-authenticate") || message.contains("API Error: 401")
}

/// Thread placement for a batch's terminal failure notice.
///
/// Channel messages receive a direct reply. An edit follows its verified
/// original message (`edit`): into the original's thread when it is a reply,
/// otherwise as a reply to the original itself — the edited message may be
/// far up the channel, so a top-level notice would be detached from the
/// request. An unverified original is never claimed as a thread root: if it
/// is itself a thread reply, the relay rejects the notice for mismatched
/// ancestry and the user sees nothing. Such a notice posts at top level.
fn failure_notice_thread_tags(
    last: &queue::BatchEvent,
    edit: Option<&queue::ResolvedEdit>,
) -> ThreadTags {
    let tags = queue::routing_thread_tags(&last.event, edit);
    // A retry may finish long after the bridge stopped watching the turn.
    // Anchor the notice to the actual prompt, including a fresh thread root.
    if last.event.kind.as_u16() == 9 {
        let prompt = last.event.id.to_hex();
        return ThreadTags {
            root_event_id: Some(tags.root_event_id.unwrap_or_else(|| prompt.clone())),
            parent_event_id: Some(prompt),
            mentioned_pubkeys: tags.mentioned_pubkeys,
        };
    }
    match (queue::edit_target_id(&last.event), edit) {
        (Some(target), Some(_)) if tags.root_event_id.is_none() => ThreadTags {
            root_event_id: Some(target.clone()),
            parent_event_id: Some(target),
            mentioned_pubkeys: tags.mentioned_pubkeys,
        },
        _ => tags,
    }
}

/// Spawn a task that posts a user-visible failure notice to the relay.
///
/// Shared by the hard-cap immediate dead-letter path and the retries-exhausted
/// dead-letter path so neither duplicates the tokio::spawn block. An edit
/// whose original was not resolved at admission gets one more lookup here, so
/// a transient fetch failure does not detach the notice from its thread.
fn spawn_failure_notice(
    rest_client: Option<&relay::RestClient>,
    batch: &FlushBatch,
    content: String,
) {
    // Detach: the notice is best-effort delivery beside the batch's fate.
    drop(spawn_failure_notice_task(rest_client, batch, content));
}

/// [`spawn_failure_notice`] that returns the posting task, for a caller that
/// stops the harness next and must let the notice land first.
fn spawn_failure_notice_task(
    rest_client: Option<&relay::RestClient>,
    batch: &FlushBatch,
    content: String,
) -> Option<tokio::task::JoinHandle<()>> {
    let rest = rest_client?.clone();
    let last = batch.events.last().cloned()?;
    Some(tokio::spawn(post_prompt_failure(
        rest,
        batch.channel_id,
        last,
        content,
    )))
}

// Requeue can merge newer prompts into the same scope. Each originating
// parent watches its own reply target, even when the final attempt was shared.
fn spawn_exhaustion_notices(
    rest_client: Option<&relay::RestClient>,
    batch: &FlushBatch,
    content: String,
) -> Option<tokio::task::JoinHandle<()>> {
    let rest = rest_client?.clone();
    let events = batch.events.clone();
    let channel_id = batch.channel_id;
    Some(tokio::spawn(async move {
        for event in events {
            post_prompt_failure(rest.clone(), channel_id, event, content.clone()).await;
        }
    }))
}

async fn post_prompt_failure(
    rest: relay::RestClient,
    channel_id: Uuid,
    last: queue::BatchEvent,
    content: String,
) {
    let edit = match last.edit.clone() {
        Some(edit) => Some(edit),
        None if queue::edit_target_id(&last.event).is_some() => {
            edit_routing::resolve_edit(&last.event, channel_id, &rest).await
        }
        None => None,
    };
    let thread_tags = failure_notice_thread_tags(&last, edit.as_ref());
    pool::post_failure_notice(&rest, channel_id, &thread_tags, &content).await;
}

fn outcome_name(outcome: &PromptOutcome) -> &'static str {
    match outcome {
        PromptOutcome::Ok(_) => "ok",
        PromptOutcome::Error(_) => "error",
        PromptOutcome::ProjectContextIndeterminate(_) => "project_context_indeterminate",
        PromptOutcome::Timeout(TimeoutKind::Idle) => "idle_timeout",
        PromptOutcome::Timeout(TimeoutKind::Hard { .. }) => "hard_timeout",
        PromptOutcome::AgentExited => "exited",
        PromptOutcome::Cancelled => "cancelled",
        PromptOutcome::CancelDrainTimeout(_) => "cancel_drain_timeout",
    }
}

// Shutdown bypasses the normal result handler and never queues retries.
fn shutdown_terminal(
    observer: &observer::ObserverHandle,
    meta: &pool::TaskMeta,
    outcome: Option<&str>,
) {
    let context = observer::context_for(meta.channel_id, None, Some(meta.turn_id.clone()));
    let outcome = outcome.unwrap_or("shutdown");
    let payload = serde_json::json!({"outcome":outcome,"fate":"not_requeued","duration_ms":meta.dispatched.elapsed().as_millis()});
    if !matches!(outcome, "ok" | "cancelled") {
        observer.emit(
            "turn_error",
            Some(meta.agent_index),
            &context,
            payload.clone(),
        );
    }
    observer.emit("turn_completed", Some(meta.agent_index), &context, payload);
}

#[allow(clippy::too_many_arguments)]
fn handle_prompt_result(
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    config: &Config,
    mut result: PromptResult,
    heartbeat_in_flight: &mut bool,
    removed_channels: &HashSet<Uuid>,
    crash_history: &mut [SlotCircuit],
    respawn_tx: &mpsc::Sender<RespawnResult>,
    respawn_tasks: &mut tokio::task::JoinSet<()>,
    observer: Option<observer::ObserverHandle>,
    rest_client: Option<&relay::RestClient>,
    last_activity: &mut tokio::time::Instant,
) -> LoopAction {
    // Start a full idle interval when channel work settles, before releasing
    // its in-flight guard. Heartbeats must not keep an otherwise idle pool alive.
    match &result.source {
        PromptSource::Channel(_) => *last_activity = tokio::time::Instant::now(),
        PromptSource::Heartbeat => {}
    }
    let before = pool.task_map().len();
    let agent_index = result.agent.index;
    let removed_meta = pool
        .task_map()
        .iter()
        .find(|(_, meta)| meta.agent_index == agent_index)
        .map(|(task_id, _)| *task_id)
        .and_then(|task_id| pool.task_map_mut().remove(&task_id));
    let (successful_steer_deliveries, duration_ms, mut in_flight_lease) = removed_meta
        .map(|meta| {
            (
                meta.successful_steer_deliveries,
                meta.dispatched.elapsed().as_millis(),
                meta.in_flight_lease,
            )
        })
        .unwrap_or_default();
    let had_lease = in_flight_lease.is_some();
    debug_assert_eq!(before, pool.task_map().len() + 1);
    if let PromptSource::Channel(scope) = &result.source {
        // The task may have invalidated this session before returning. Never
        // resurrect delivery state for a dead session; its replacement must
        // receive fresh standing context and history.
        if let Some(live_session_id) = result.agent.state.sessions.get(scope).cloned() {
            let event_ids = successful_steer_deliveries
                .into_iter()
                .filter(|delivery| delivery.session_id == live_session_id)
                .map(|delivery| delivery.event_id);
            let scope = scope.clone();
            result
                .agent
                .state
                .mark_scope_delivery_success(scope, false, event_ids, []);
        }
    }

    // The hard-timeout death_message (below) must describe the batch's
    // *actual* fate, not just the `recently_active` eligibility flag — a
    // recently-active batch that exhausts the retry budget in queue.requeue()
    // is dead-lettered same as an immediate one, and both differ from a
    // channel-removed drop or a heartbeat call with no batch at all. Each
    // branch below records what actually happened; only the hard-timeout
    // match arm in the death_message construction reads it.
    let mut hard_timeout_fate_suffix: Option<&'static str> = None;
    let mut account_limit_exit: Option<AccountLimitExit> = None;
    let mut fate = "not_requeued";

    // Requeue BEFORE mark_complete: requeue() sets retry_after with a future
    // deadline, and mark_complete() checks for it to decide whether to preserve
    // retry_counts. If mark_complete runs first, retry_counts is cleared and
    // every retry starts at attempt 1 — defeating exponential backoff and
    // dead-letter protection.
    let completion = result.agent.acp.handoff_completion.take();
    let mut completion_requeued = Vec::new();
    if let Some(batch) = result.batch.take() {
        let completion_ids: Vec<_> = batch
            .events
            .iter()
            .chain(&batch.cancelled_events)
            .map(|item| item.event.id)
            .collect();
        // Don't requeue batches for channels the agent was removed from —
        // those events are stale and should be silently dropped.
        if !removed_channels.contains(&batch.channel_id) {
            if matches!(
                result.outcome,
                PromptOutcome::Cancelled | PromptOutcome::CancelDrainTimeout(_)
            ) {
                // Cancel re-prompt: store as cancelled events so flush_next()
                // merges them into the next FlushBatch.cancelled_events,
                // enabling the annotated merged-prompt format. The batch's
                // cancel_reason (set by the pool task per the control signal)
                // selects steer vs interrupt framing. It is always set on this
                // path; if somehow unset, fall back to the gentler Steer framing
                // — consistent with MergeFraming::for_reason(None) and the
                // system default — rather than telling the agent to supersede.
                //
                // CancelDrainTimeout shares this path with Cancelled: a failed
                // 5s drain after a control-signal cancel is a cleanup-deadline
                // problem, not the deterministic hard-cap death below — the
                // original batch must survive with no retry/dead-letter
                // accounting, same as a clean cancel.
                let reason = batch.cancel_reason.unwrap_or(CancelReason::Steer);
                if let Some(mut lease) = in_flight_lease.take() {
                    let batch_channel_id = batch.channel_id;
                    lease.replace_batch(batch);
                    match lease.cancel(queue, reason) {
                        queue::InFlightResolution::Applied => {
                            completion_requeued = completion_ids;
                        }
                        queue::InFlightResolution::Stale => {
                            tracing::warn!(
                                channel_id = %batch_channel_id,
                                agent = agent_index,
                                "ignoring stale cancelled batch — replacement turn owns scope"
                            );
                        }
                    }
                } else {
                    queue.requeue_as_cancelled(batch, reason);
                    completion_requeued = completion_ids;
                }
            } else if matches!(
                result.outcome,
                PromptOutcome::Timeout(TimeoutKind::Hard {
                    recently_active: false
                })
            ) {
                tracing::error!(
                    channel_id = %batch.channel_id,
                    events = batch.events.len(),
                    "dead-lettering batch after hard-cap timeout (no recent activity) — discarding {} events",
                    batch.events.len(),
                );
                let content = format!(
                    "⚠️ I couldn't process the last request (the turn exceeded the maximum duration ({}s)). Please re-send if it's still needed.",
                    config.max_turn_duration_secs
                );
                spawn_failure_notice(rest_client, &batch, content);
                hard_timeout_fate_suffix = Some(" — dead-lettered (no recent activity)");
            } else if matches!(
                result.outcome,
                PromptOutcome::Timeout(TimeoutKind::Hard {
                    recently_active: true
                })
            ) {
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    events = batch.events.len(),
                    "hard-cap timeout with recent activity — requeueing for retry"
                );
                if let Some(mut lease) = in_flight_lease.take() {
                    let batch_channel_id = batch.channel_id;
                    lease.replace_batch(batch);
                    match lease.requeue_with_backoff(queue) {
                        queue::RequeueOutcome::DeadLettered(dead) => {
                            let content = format!(
                                "⚠️ I couldn't process the last request after multiple retries (the turn exceeded the maximum duration ({}s)). Please re-send if it's still needed.",
                                config.max_turn_duration_secs
                            );
                            drop(spawn_exhaustion_notices(rest_client, &dead, content));
                            hard_timeout_fate_suffix =
                                Some(" — dead-lettered (retry budget exhausted)");
                        }
                        queue::RequeueOutcome::Requeued => {
                            completion_requeued = completion_ids;
                            hard_timeout_fate_suffix =
                                Some(" — requeued for retry (recently active)");
                        }
                        queue::RequeueOutcome::Stale(_) => {
                            tracing::warn!(
                                channel_id = %batch_channel_id,
                                agent = agent_index,
                                "ignoring stale hard-timeout retry — replacement turn owns scope"
                            );
                            hard_timeout_fate_suffix =
                                Some(" — stale lease ignored (replacement turn active)");
                        }
                    }
                } else if let Some(dead) = queue.requeue(batch) {
                    let content = format!(
                        "⚠️ I couldn't process the last request after multiple retries (the turn exceeded the maximum duration ({}s)). Please re-send if it's still needed.",
                        config.max_turn_duration_secs
                    );
                    drop(spawn_exhaustion_notices(rest_client, &dead, content));
                    hard_timeout_fate_suffix = Some(" — dead-lettered (retry budget exhausted)");
                } else {
                    completion_requeued = completion_ids;
                    hard_timeout_fate_suffix = Some(" — requeued for retry (recently active)");
                }
            } else if matches!(
                &result.outcome,
                PromptOutcome::Error(acp::AcpError::AgentError { code: -32002, message, .. })
                    if message.contains("model not found")
            ) {
                // Retrying the same missing model cannot repair its configuration.
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    events = batch.events.len(),
                    "dead-lettering batch immediately — model not found"
                );
                let content = "⚠️ I couldn't process the last request: the configured model \
                    wasn't found at the provider's endpoint. Open agent settings, select a \
                    different model from the dropdown, and save your changes. Restart the agent \
                    to apply the new configuration, then re-send your request."
                    .to_string();
                spawn_failure_notice(rest_client, &batch, content);
            } else if matches!(&result.outcome, PromptOutcome::Error(e) if is_auth_error(e)) {
                // Auth errors are non-retryable: the token won't self-repair
                // between retries, so requeueing only wastes attempt slots and
                // delays the visible failure. Dead-letter immediately and tell
                // the user to re-authenticate the CLI.
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    events = batch.events.len(),
                    "dead-lettering batch immediately — non-retryable auth error"
                );
                let content = "⚠️ I couldn't process the last request: authentication failed. \
                    Please re-authenticate the CLI (e.g. run `claude /login` or `codex login`) \
                    and then re-send."
                    .to_string();
                spawn_failure_notice(rest_client, &batch, content);
            } else if matches!(
                &result.outcome,
                PromptOutcome::Error(acp::AcpError::PermissionModeUnavailable(_))
            ) {
                // The adapter cannot run the required mode; a retry or respawn
                // reaches the same refusal. Fail the batch once, visibly.
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    events = batch.events.len(),
                    "dead-lettering batch immediately — required permission mode unavailable"
                );
                let content = "⚠️ I couldn't process the last request: this agent's adapter \
                    does not support the agent-full-access permission mode it is configured \
                    to require. Update the agent runtime or change its permission mode."
                    .to_string();
                spawn_failure_notice(rest_client, &batch, content);
            } else if let PromptOutcome::Error(acp::AcpError::ModelRequestUnverified) =
                result.outcome
            {
                spawn_failure_notice(rest_client, &batch,
                    "⚠️ I couldn't verify the requested model. The request was blocked before it reached the provider. Select a specific model and re-send.".into());
            } else if let PromptOutcome::Error(acp::AcpError::ModelResponseUnverified) =
                result.outcome
            {
                spawn_failure_notice(rest_client, &batch,
                    "⚠️ I withheld the response because I couldn't verify which model the provider used. Check the model settings before re-sending.".into());
            } else if let PromptOutcome::Error(acp::AcpError::ModelDowngrade {
                ref requested,
                ref served,
            }) = result.outcome
            {
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    %requested,
                    %served,
                    "dead-lettering batch immediately — silent upstream model downgrade rejected"
                );
                let content = format!(
                    "⚠️ I rejected the last response because the upstream provider silently \
                     downgraded the model (requested `{requested}`, served `{served}`). \
                     Please re-send the request or switch models/accounts."
                );
                spawn_failure_notice(rest_client, &batch, content);
            } else if let Some(limit) = account_limit::AccountLimit::of(&result.outcome) {
                // No retry succeeds until someone adds credits, the usage
                // window resets, or the agent moves to another account. The
                // original request stays in the relay thread for explicit retry.
                tracing::warn!(
                    channel_id = %batch.channel_id,
                    limit = limit.label(),
                    "dead-lettering batch immediately — model account limit reached"
                );
                let hosted = config.exit_after_inactivity_secs > 0;
                // A hosted Claude subscription runner's manager continues the
                // thread on another account and posts the one notice itself.
                let continued = hosted
                    && config.account_continuation
                    && !matches!(limit, account_limit::AccountLimit::AccountOnHold)
                    && !matches!(
                        &result.outcome,
                        PromptOutcome::Error(acp::AcpError::AgyQuotaNotice(_))
                    );
                let notice = if continued {
                    fate = "continuation";
                    None
                } else {
                    spawn_failure_notice_task(rest_client, &batch, limit.notice())
                };
                // A harness that exits when idle is a hosted Sandbox. Each
                // later turn would fail the same way while the Sandbox holds
                // one of its namespace's session slots, so stop now rather
                // than at the inactivity bound. A local harness keeps running.
                if hosted {
                    let floor = continued
                        .then(|| {
                            batch
                                .events
                                .iter()
                                .map(|e| e.event.created_at.as_secs())
                                .min()
                        })
                        .flatten();
                    account_limit_exit = Some(AccountLimitExit {
                        limit,
                        notice,
                        floor,
                    });
                }
            } else if let Some(mut lease) = in_flight_lease.take() {
                let batch_channel_id = batch.channel_id;
                lease.replace_batch(batch);
                match lease.requeue_with_backoff(queue) {
                    queue::RequeueOutcome::DeadLettered(dead) => {
                        let reason = match &result.outcome {
                            PromptOutcome::Timeout(TimeoutKind::Idle) => {
                                "the turn timed out".to_string()
                            }
                            PromptOutcome::Timeout(TimeoutKind::Hard { .. }) => {
                                "the turn exceeded the maximum duration".to_string()
                            }
                            PromptOutcome::AgentExited => "the agent process exited".to_string(),
                            PromptOutcome::Error(_) => "the worker returned an error".to_string(),
                            PromptOutcome::ProjectContextIndeterminate(reason) => reason.clone(),
                            _ => "repeated failures".to_string(),
                        };
                        let content = format!(
                            "⚠️ I couldn't process the last request after multiple retries ({reason}). Please re-send if it's still needed."
                        );
                        drop(spawn_exhaustion_notices(rest_client, &dead, content));
                    }
                    queue::RequeueOutcome::Requeued => {
                        completion_requeued = completion_ids;
                    }
                    queue::RequeueOutcome::Stale(_) => {
                        tracing::warn!(
                            channel_id = %batch_channel_id,
                            agent = agent_index,
                            "ignoring stale failed batch — replacement turn owns scope"
                        );
                    }
                }
            } else if let Some(dead) = queue.requeue(batch) {
                let reason = match &result.outcome {
                    PromptOutcome::Timeout(TimeoutKind::Idle) => "the turn timed out".to_string(),
                    PromptOutcome::Timeout(TimeoutKind::Hard { .. }) => {
                        "the turn exceeded the maximum duration".to_string()
                    }
                    PromptOutcome::AgentExited => "the agent process exited".to_string(),
                    PromptOutcome::Error(_) => "the worker returned an error".to_string(),
                    PromptOutcome::ProjectContextIndeterminate(reason) => reason.clone(),
                    _ => "repeated failures".to_string(),
                };
                let content = format!(
                    "⚠️ I couldn't process the last request after multiple retries ({reason}). Please re-send if it's still needed."
                );
                drop(spawn_exhaustion_notices(rest_client, &dead, content));
            } else {
                completion_requeued = completion_ids;
            }
        } else {
            tracing::debug!(
                channel_id = %batch.channel_id,
                events = batch.events.len(),
                "dropping failed batch for removed channel"
            );
            hard_timeout_fate_suffix = Some(" — batch dropped (channel removed)");
        }
    }

    if let Some(completion) = completion {
        completion.finish(&completion_requeued);
    }

    match &result.source {
        PromptSource::Channel(scope) => {
            if let Some(lease) = in_flight_lease.take() {
                if matches!(lease.finish(queue), queue::InFlightResolution::Stale) {
                    tracing::warn!(
                        channel_id = %scope.channel_id(),
                        scope = %scope.telemetry_label(),
                        agent = agent_index,
                        "ignoring stale in-flight completion — replacement turn owns scope"
                    );
                }
            } else if !had_lease {
                queue.mark_complete(scope.clone());
            }
        }
        PromptSource::Heartbeat => *heartbeat_in_flight = false,
    }

    // Strip sessions for channels the agent was removed from while this
    // agent was checked out. This covers the gap where invalidate_channel_sessions
    // only touches idle agents.
    for ch in removed_channels {
        result.agent.state.invalidate_channel(ch);
    }

    let outcome_label = outcome_name(&result.outcome);
    let agent_index = result.agent.index;
    // Capture the spawn-time configured model and our PID before the agent is
    // moved into match arms below. `desired_model` reflects the config/persona
    // model at spawn time — it does NOT reflect `session/set_model` overrides,
    // which live in buzz-agent's session state and are what `llm: (model) …`
    // errors carry. The two can legitimately differ; `configured_model=` is
    // still valuable for identifying a stale orphan running an old model.
    let harness_configured_model = result
        .agent
        .desired_model
        .as_deref()
        .unwrap_or("<none>")
        .to_string();
    let harness_pid = std::process::id();

    let channel_id = result.source.channel_id();
    let turn_id = result.turn_id.clone();
    if !completion_requeued.is_empty() {
        fate = if matches!(outcome_label, "cancelled" | "cancel_drain_timeout") {
            "preserved"
        } else {
            "requeued"
        };
    }
    // Both frames carry the decision. Either can be lost during reconnect.
    let emit_terminal = |error_msg: Option<&str>, error_code: Option<i64>| {
        if let Some(observer) = &observer {
            let context = observer::context_for(channel_id, None, Some(turn_id.clone()));
            let terminal =
                serde_json::json!({"outcome":outcome_label,"fate":fate,"duration_ms":duration_ms});
            if let Some(message) = error_msg {
                let mut payload = terminal.clone();
                payload["error"] = serde_json::json!(message);
                if let Some(code) = error_code {
                    payload["code"] = serde_json::json!(code);
                }
                observer.emit("turn_error", Some(agent_index), &context, payload);
            }
            observer.emit("turn_completed", Some(agent_index), &context, terminal);
        }
    };
    if matches!(outcome_label, "ok" | "cancelled") {
        emit_terminal(None, None);
    }
    match result.outcome {
        // Successful prompt — return agent to pool.
        PromptOutcome::Ok(_) => {
            tracing::debug!(
                agent = agent_index,
                outcome = outcome_label,
                "agent_returned"
            );
            pool.return_agent(result.agent);
        }
        // Fatal outcomes: the agent subprocess is dead or poisoned — respawn it.
        PromptOutcome::AgentExited | PromptOutcome::Timeout(_) => {
            tracing::warn!(
                agent = agent_index,
                outcome = outcome_label,
                configured_model = %harness_configured_model,
                pid = harness_pid,
                "agent_returned — respawning"
            );
            let death_message: String = match outcome_label {
                "exited" => "Agent process exited unexpectedly".to_string(),
                "hard_timeout" => {
                    // Neutral wording when no fate was recorded above: a
                    // heartbeat hard timeout carries no batch at all, so
                    // nothing was requeued or dead-lettered.
                    let suffix = hard_timeout_fate_suffix.unwrap_or(" (no batch to retry)");
                    format!(
                        "Agent turn exceeded the maximum duration ({}s){}",
                        config.max_turn_duration_secs, suffix
                    )
                }
                _ => "Agent session timed out due to inactivity".to_string(),
            };
            emit_terminal(Some(&death_message), None);

            let index = result.agent.index;
            let slot_history = &mut crash_history[index];
            if !spawn_respawn_task(
                result.agent,
                config,
                slot_history,
                respawn_tx,
                respawn_tasks,
                observer.clone(),
            ) {
                // Circuit open — slot stays empty until maintenance refill.
                if pool.live_count() == 0 && !any_respawn_in_flight(crash_history) {
                    tracing::error!("all agents dead — exiting");
                    return LoopAction::Exit;
                }
            }
        }
        // Cancel-drain expiry: a control-signal cancel (steer fallback,
        // interrupt, or explicit stop) did not drain within its bounded
        // grace window. The process is poisoned/uncertain like a hard
        // timeout — respawn it — but this is NOT the configured max-turn
        // cap, so the message must name the actual grace, not
        // `max_turn_duration_secs`. The triggering batch's fate (preserved
        // for Steer/Interrupt, dropped for explicit Cancel/Rotate or a
        // removed channel) is decided above — the message stays fate-neutral
        // since it must be true in every case.
        PromptOutcome::CancelDrainTimeout(grace) => {
            tracing::warn!(
                agent = agent_index,
                outcome = outcome_label,
                configured_model = %harness_configured_model,
                pid = harness_pid,
                grace = ?grace,
                "agent_returned — respawning (cancel-drain timeout)"
            );
            let death_message = format!(
                "Agent did not stop within {grace:?} after cancellation; the agent process is being replaced."
            );
            emit_terminal(Some(&death_message), None);

            let index = result.agent.index;
            let slot_history = &mut crash_history[index];
            if !spawn_respawn_task(
                result.agent,
                config,
                slot_history,
                respawn_tx,
                respawn_tasks,
                observer.clone(),
            ) {
                // Circuit open — slot stays empty until maintenance refill.
                if pool.live_count() == 0 && !any_respawn_in_flight(crash_history) {
                    tracing::error!("all agents dead — exiting");
                    return LoopAction::Exit;
                }
            }
        }
        // Errors fall into two categories:
        //
        // 1. Transport-class (Io, WriteTimeout, Timeout, Protocol): the stdio
        //    pipe may be corrupted or the agent desynchronized. These are fatal
        //    to the agent regardless of whether they occurred during session
        //    creation or an active prompt — respawn unconditionally.
        //
        // 2. Application-class (IdleTimeout, HardTimeout, Json): the pipe is
        //    intact but the prompt failed. Return the agent to the pool so it
        //    can be reused for the next event.

        // Intentional cancel — agent is healthy, return it to the pool.
        // No respawn, no retry penalty. The cancelled batch was already stored
        // via requeue_as_cancelled() above and will be merged into the next
        // FlushBatch by flush_next().
        PromptOutcome::Cancelled => {
            tracing::debug!(
                agent = agent_index,
                outcome = outcome_label,
                configured_model = %harness_configured_model,
                pid = harness_pid,
                "agent_returned (cancelled)"
            );
            pool.return_agent(result.agent);
        }
        PromptOutcome::ProjectContextIndeterminate(reason) => {
            tracing::warn!(
                agent = agent_index,
                outcome = outcome_label,
                reason,
                "agent_returned (local project context indeterminate — pipe intact)"
            );
            emit_terminal(Some(&reason), None);
            pool.return_agent(result.agent);
        }
        PromptOutcome::Error(ref e) => {
            let is_transport_error = matches!(
                e,
                acp::AcpError::Io(_)
                    | acp::AcpError::WriteTimeout(_)
                    | acp::AcpError::Timeout(_)
                    | acp::AcpError::Protocol(_)
            );
            let error_code = match &e {
                acp::AcpError::AgentError { code, .. } => Some(*code),
                _ => None,
            };
            if is_transport_error {
                tracing::warn!(
                    agent = agent_index,
                    outcome = outcome_label,
                    configured_model = %harness_configured_model,
                    pid = harness_pid,
                    error = %e,
                    "transport/protocol error — respawning agent"
                );
                emit_terminal(Some(&e.to_string()), error_code);

                let index = result.agent.index;
                let slot_history = &mut crash_history[index];
                if !spawn_respawn_task(
                    result.agent,
                    config,
                    slot_history,
                    respawn_tx,
                    respawn_tasks,
                    observer,
                ) && pool.live_count() == 0
                    && !any_respawn_in_flight(crash_history)
                {
                    tracing::error!("all agents dead — exiting");
                    return LoopAction::Exit;
                }
            } else {
                tracing::warn!(
                    agent = agent_index,
                    outcome = outcome_label,
                    configured_model = %harness_configured_model,
                    pid = harness_pid,
                    error = %e,
                    "agent_returned (application error — pipe intact)"
                );
                emit_terminal(Some(&e.to_string()), error_code);
                pool.return_agent(result.agent);
            }
        }
    }
    match account_limit_exit {
        Some(exit) => LoopAction::AccountLimit(exit),
        None => LoopAction::Continue,
    }
}

#[allow(clippy::too_many_arguments)]
fn recover_panicked_agent(
    rest_client: Option<&relay::RestClient>,
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    config: &Config,
    join_error: tokio::task::JoinError,
    heartbeat_in_flight: &mut bool,
    removed_channels: &HashSet<Uuid>,
    typing_channels: &mut HashMap<scope::SessionScope, ThreadTags>,
    crash_history: &mut [SlotCircuit],
    respawn_tx: &mpsc::Sender<RespawnResult>,
    respawn_tasks: &mut tokio::task::JoinSet<()>,
    observer: Option<observer::ObserverHandle>,
) {
    let task_id = join_error.id();
    let Some(meta) = pool.task_map_mut().remove(&task_id) else {
        tracing::error!("panic for unknown task {task_id:?} — bug");
        return;
    };
    let i = meta.agent_index;

    let completion = meta.handoff_completion.take();
    let mut completion_requeued = Vec::new();
    let had_lease = meta.in_flight_lease.is_some();
    let mut in_flight_lease = meta.in_flight_lease;
    let mut lease_applied = true;
    // Requeue BEFORE mark_complete (same rationale as handle_prompt_result).
    if let Some(batch) = meta.recoverable_batch {
        if let Some(ch) = meta.channel_id {
            if !removed_channels.contains(&ch) {
                let ids: Vec<_> = batch
                    .events
                    .iter()
                    .chain(&batch.cancelled_events)
                    .map(|item| item.event.id)
                    .collect();
                if let Some(mut lease) = in_flight_lease.take() {
                    lease.replace_batch_arc(batch);
                    match lease.requeue_with_backoff(queue) {
                        queue::RequeueOutcome::DeadLettered(dead) => {
                            drop(spawn_exhaustion_notices(rest_client,&dead,"⚠️ I couldn't process the last request after multiple retries (worker task panicked). Check the thread before resending.".into()));
                        }
                        queue::RequeueOutcome::Requeued => {
                            completion_requeued = ids;
                            tracing::warn!("requeued batch for panicked agent {i}");
                        }
                        queue::RequeueOutcome::Stale(_) => {
                            lease_applied = false;
                            tracing::warn!(
                                channel_id = %ch,
                                agent = i,
                                "ignoring stale panic requeue — replacement turn owns scope"
                            );
                        }
                    }
                } else if let Some(dead) = queue.requeue(Arc::unwrap_or_clone(batch)) {
                    drop(spawn_exhaustion_notices(rest_client,&dead,"⚠️ I couldn't process the last request after multiple retries (worker task panicked). Check the thread before resending.".into()));
                } else {
                    completion_requeued = ids;
                    tracing::warn!("requeued batch for panicked agent {i}");
                }
            } else {
                tracing::debug!(
                    channel_id = %ch,
                    "dropping panicked batch for removed channel"
                );
            }
        }
    }

    if let Some(completion) = completion {
        completion.finish(&completion_requeued);
    }

    if let Some(ch) = meta.channel_id {
        if let Some(lease) = in_flight_lease.take() {
            if matches!(lease.finish(queue), queue::InFlightResolution::Stale) {
                lease_applied = false;
                tracing::warn!(
                    channel_id = %ch,
                    agent = i,
                    "ignoring stale panic completion — replacement turn owns scope"
                );
            }
        }
        if lease_applied {
            // Clear the EXACT session scope, not the channel. Passing a bare
            // channel id would resolve to `Conversation(channel_id)` via IntoScope
            // and, under thread policy, leave the actual `Thread(...)` entry wedged
            // in-flight until the ~2h backstop deadline — blocking the batch we
            // just requeued. `meta.scope` is the authoritative in-flight scope.
            match &meta.scope {
                Some(scope) => {
                    // Clear the panicked turn's exact scope so a sibling thread in
                    // the same channel keeps its typing indicator.
                    typing_channels.remove(scope);
                    if !had_lease {
                        queue.mark_complete(scope.clone());
                    }
                }
                None => {
                    typing_channels.retain(|scope, _| scope.channel_id() != ch);
                    if !had_lease {
                        queue.mark_complete(ch);
                    }
                }
            }
            tracing::warn!("cleared wedged in-flight channel {ch} from panicked agent {i}");
        }
    } else {
        *heartbeat_in_flight = false;
        tracing::warn!("cleared wedged heartbeat_in_flight from panicked agent {i}");
    }

    if let Some(ref observer) = observer {
        let context = observer::context_for(meta.channel_id, None, Some(meta.turn_id.clone()));
        let terminal = serde_json::json!({"outcome":"panic","duration_ms":meta.dispatched.elapsed().as_millis(),
            "fate":if completion_requeued.is_empty() {"not_requeued"} else {"requeued"}});
        let mut failure = terminal.clone();
        failure["error"] = serde_json::json!("Agent task panicked");
        observer.emit("turn_error", Some(i), &context, failure);
        observer.emit("turn_completed", Some(i), &context, terminal);
        observer.emit(
            "agent_panic",
            Some(i),
            &observer::context_for(meta.channel_id, None, Some(meta.turn_id)),
            serde_json::json!({
                "outcome": "panic",
                "error": format!("Agent task panicked: {join_error}"),
            }),
        );
    }

    // Panics count as crashes for the circuit breaker.
    // The panicked task already dropped the AcpClient, so we just need to
    // check the circuit and spawn a fresh agent in the background.
    let slot = &mut crash_history[i];

    let delay = match slot.record_crash() {
        CrashVerdict::CircuitOpen => {
            tracing::error!(agent = i, "circuit open after panic — not respawning");
            return;
        }
        CrashVerdict::HalfOpenProbe => {
            tracing::info!(agent = i, "circuit half-open — probe respawn after panic");
            Duration::ZERO
        }
        CrashVerdict::Respawn(d) => {
            tracing::info!(
                agent = i,
                delay_ms = d.as_millis(),
                "respawn backoff after panic"
            );
            d
        }
    };

    // Spawn respawn work off the main loop.
    slot.respawn_in_flight = true;
    let cmd = config.agent_command.clone();
    let args = config.agent_args.clone();
    let env = config.persona_env_vars.clone();
    let has_codex = config.has_generated_codex_config;
    let guard = RespawnGuard::new(i, respawn_tx.clone());
    respawn_tasks.spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let result = spawn_and_init(&cmd, &args, &env, has_codex, i, observer).await;
        guard.send(result);
    });
}

#[allow(clippy::too_many_arguments)]
fn drain_ready_join_results(
    rest_client: Option<&relay::RestClient>,
    pool: &mut AgentPool,
    queue: &mut EventQueue,
    config: &Config,
    heartbeat_in_flight: &mut bool,
    removed_channels: &HashSet<Uuid>,
    typing_channels: &mut HashMap<scope::SessionScope, ThreadTags>,
    crash_history: &mut [SlotCircuit],
    respawn_tx: &mpsc::Sender<RespawnResult>,
    respawn_tasks: &mut tokio::task::JoinSet<()>,
    observer: Option<observer::ObserverHandle>,
) -> LoopAction {
    while let Some(Some(join_result)) = pool.join_set.join_next().now_or_never() {
        if let Err(join_error) = join_result {
            tracing::error!("agent task panicked: {join_error}");
            recover_panicked_agent(
                rest_client,
                pool,
                queue,
                config,
                join_error,
                heartbeat_in_flight,
                removed_channels,
                typing_channels,
                crash_history,
                respawn_tx,
                respawn_tasks,
                observer.clone(),
            );
            if pool.live_count() == 0 && !any_respawn_in_flight(crash_history) {
                return LoopAction::Exit;
            }
        }
    }
    LoopAction::Continue
}

fn dispatch_heartbeat(
    pool: &mut AgentPool,
    ctx: &Arc<PromptContext>,
    heartbeat_in_flight: &mut bool,
) {
    if *heartbeat_in_flight {
        return;
    }
    let agent = match pool.try_claim(None) {
        Some(a) => a,
        None => return,
    };

    let prompt_text = ctx
        .heartbeat_prompt
        .clone()
        .unwrap_or_else(default_heartbeat_prompt);
    let result_tx = pool.result_tx();
    let ctx_clone = Arc::clone(ctx);
    let agent_index = agent.index;
    let turn_id = Uuid::new_v4().to_string();
    let task_turn_id = turn_id.clone();

    let abort_handle = pool.join_set.spawn(async move {
        pool::run_prompt_task(
            agent,
            None,
            Some(prompt_text),
            ctx_clone,
            result_tx,
            None,
            task_turn_id,
            Default::default(),
        )
        .await;
    });

    pool.task_map_mut().insert(
        abort_handle.id(),
        pool::TaskMeta {
            dispatched: std::time::Instant::now(),
            agent_index,
            channel_id: None,
            scope: None,
            turn_id,
            recoverable_batch: None,
            handoff_completion: Default::default(),
            control_tx: None,
            steer_tx: None,
            successful_steer_deliveries: HashSet::new(),
            in_flight_lease: None,
        },
    );
    *heartbeat_in_flight = true;
    tracing::info!(agent = agent_index, "heartbeat_fired");
}

#[cfg(test)]
mod agent_draft_prompt_tests {
    #[test]
    fn shared_base_prompt_teaches_portable_agent_drafts() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.starts_with(
            "You are an agent operating inside Buzz — a Nostr-based messaging platform for human-agent collaboration.\nBuzz is a desktop and mobile collaboration app organized around channels, conversations, and shared work."
        ));
        assert!(prompt.contains("buzz agents draft-create"));
        assert!(prompt.contains("ask for at most two things"));
        assert!(prompt.contains("what it should do day-to-day"));
        assert!(prompt.contains("owner saves it"));
        assert!(prompt.contains("Do not ask about runtime, provider, model, credentials"));
    }

    #[test]
    fn shared_base_prompt_names_current_context_framing() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.contains("## Incoming Turn Contract"));
        assert!(prompt.contains("`Content:` field in the current `<buzz-event>`"));
        assert!(prompt.contains("each event inside `<buzz-events>`"));
        // Bind native-steer wording to its production framing. Interrupt
        // framing is bound through `format_prompt` in the queue tests.
        assert!(prompt.contains(crate::queue::native_steer_framing().0));
        assert!(prompt.contains("Use `<thread-context>` or `<conversation-context>`"));
        assert!(prompt.contains("do not mistake prior messages for the current request"));
        assert!(prompt.contains("Treat `<context>` as authoritative routing"));
        assert!(prompt.contains("supporting structured metadata"));
        assert!(prompt.contains("UUID from `<context>`"));
        assert!(prompt.contains("reply destination supplied in the `<context>` block"));
        assert!(!prompt.contains("`[Context]`"));
    }

    #[test]
    fn shared_base_prompt_teaches_real_newlines_for_multiline_messages() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.contains("pass real newline bytes through stdin"));
        assert!(prompt.contains("single-quoted shell strings preserve `\\n` literally"));
        assert!(prompt.contains("buzz messages send ... --content -"));
    }

    #[test]
    fn shared_base_prompt_teaches_repo_context_and_learning_loop() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.contains("read its root `AGENTS.md`"));
        assert!(prompt.contains("path-local `AGENTS.md`"));
        assert!(
            prompt.contains("product, architecture, and vision documents as design constraints")
        );
        assert!(prompt.contains("CI and live workflow evidence answer different questions"));
        assert!(prompt.contains("record the invariant in the same session"));
        assert!(prompt.contains("update the team's shared guidance"));
    }

    #[test]
    fn shared_base_prompt_teaches_not_to_duplicate_projects() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.contains("do **not** run `buzz projects create`"));
        assert!(prompt.contains("buzz issues create --channel"));
        assert!(prompt.contains("is not a Buzz repository"));
    }

    #[test]
    fn shared_base_prompt_teaches_single_command_mentions_and_preflight() {
        let prompt = include_str!("base_prompt.md");
        assert!(prompt.contains("use the person's **exact display name as shown in Buzz**"));
        assert!(prompt.contains("Do not expand a short display name, infer a surname"));
        assert!(prompt.contains("Preserve it exactly; do not infer, expand, or look up a surname"));
        assert!(prompt.contains("--mention <hex-or-npub>"));
        assert!(prompt.contains("every presentation-only name that should notify"));
        assert!(
            prompt.contains("permits unresolved or ambiguous `@Name` text as presentation-only")
        );
        assert!(prompt.contains("success JSON's `mention_pubkeys`"));
        assert!(prompt.contains("no follow-up verification command is needed"));
        assert!(prompt.contains("stops before sending"));
        assert!(prompt
            .contains("add them explicitly with `buzz channels add-member` only when authorized"));
        assert!(prompt.contains("never changes membership automatically"));
    }
}

fn default_heartbeat_prompt() -> String {
    let now = chrono::Utc::now().to_rfc3339();
    format!(
        "[System: Heartbeat]\nTime: {now}\n\n\
         You have been awakened for a routine heartbeat. You have NO incoming messages or\n\
         active channel context for this turn.\n\n\
         Your tasks:\n\
         1. Run `buzz feed get --types needs_action` to check for pending workflow approvals or\n\
            high-priority requests addressed to you.\n\
         2. Run `buzz feed get --types mentions` to check for unanswered @mentions.\n\
         3. If you find actionable items, address them using the appropriate CLI commands\n\
            (e.g., `buzz workflows approve --token <UUID>`, `buzz messages send`,\n\
            `buzz messages send --reply-to <event-id>`).\n\
         4. If there are no pending actions or mentions, end your turn immediately.\n\n\
         Do not run `buzz channels list` or `buzz messages search` unless you have a specific reason.\n\
         Do not invent work — only act on items surfaced by the feed commands."
    )
}

/// Spawn a background respawn task for a crashed agent slot.
///
/// Does the circuit breaker check synchronously (non-blocking), then spawns
/// the actual shutdown + backoff + spawn_and_init work into a background task.
/// The result comes back through `respawn_tx` so the main loop stays responsive.
///
/// Returns `true` if a respawn task was spawned, `false` if the circuit is open.
fn spawn_respawn_task(
    old_agent: OwnedAgent,
    config: &Config,
    slot: &mut SlotCircuit,
    respawn_tx: &mpsc::Sender<RespawnResult>,
    respawn_tasks: &mut tokio::task::JoinSet<()>,
    observer: Option<observer::ObserverHandle>,
) -> bool {
    let index = old_agent.index;

    // Circuit breaker: record crash, decide whether to respawn.
    let delay = match slot.record_crash() {
        CrashVerdict::CircuitOpen => {
            tracing::error!(agent = index, "circuit open — not respawning");
            return false;
        }
        CrashVerdict::HalfOpenProbe => {
            tracing::info!(agent = index, "circuit half-open — probe respawn");
            Duration::ZERO
        }
        CrashVerdict::Respawn(d) => {
            tracing::info!(agent = index, delay_ms = d.as_millis(), "respawn backoff");
            d
        }
    };

    slot.respawn_in_flight = true;

    // Spawn the actual work (shutdown + sleep + spawn + init) off the main loop.
    let cmd = config.agent_command.clone();
    let args = config.agent_args.clone();
    let env = config.persona_env_vars.clone();
    let has_codex = config.has_generated_codex_config;
    let guard = RespawnGuard::new(index, respawn_tx.clone());
    respawn_tasks.spawn(async move {
        // Shutdown old agent (reap child, prevent zombie).
        let mut agent = old_agent;
        agent.acp.shutdown().await;
        drop(agent);

        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        let result = spawn_and_init(&cmd, &args, &env, has_codex, index, observer).await;
        guard.send(result);
    });

    true
}

fn normalized_agent_name(init_result: &serde_json::Value) -> String {
    init_result
        .get("agentInfo")
        .or_else(|| init_result.get("serverInfo"))
        .and_then(|info| info.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("unknown")
        .trim()
        .to_ascii_lowercase()
}

async fn shutdown_agent_slots(slots: &mut [Option<OwnedAgent>]) {
    for slot in slots {
        if let Some(mut agent) = slot.take() {
            agent.acp.shutdown().await;
        }
    }
}

async fn shutdown_agent_pool(pool: &mut AgentPool) {
    pool.join_set.shutdown().await;
    while let Ok(mut result) = pool.result_rx_try_recv() {
        result.agent.acp.shutdown().await;
    }
    for slot in pool.agents_mut() {
        if let Some(mut agent) = slot.take() {
            agent.acp.shutdown().await;
        }
    }
}

async fn initialize_agent_pool(
    startup: &PoolStartup,
    mut shutdown: Option<watch::Receiver<()>>,
) -> Result<AgentPool> {
    // One agent failing to start must not kill the whole pool.
    // Attempt each spawn under a 60-second timeout; a partial pool is valid.
    let mut agent_slots: Vec<Option<OwnedAgent>> = Vec::with_capacity(startup.agents as usize);
    for i in 0..startup.agents as usize {
        let spawn_result = AcpClient::spawn(
            &startup.command,
            &startup.args,
            &startup.extra_env,
            startup.has_generated_codex_config,
        )
        .await;
        match spawn_result {
            Ok(mut acp) => {
                acp.set_observer(startup.observer.clone(), i);
                let initialize = tokio::time::timeout(Duration::from_secs(60), acp.initialize());
                let initialize_result = match shutdown.as_mut() {
                    Some(shutdown) => tokio::select! {
                        biased;
                        _ = shutdown.changed() => {
                            acp.shutdown().await;
                            shutdown_agent_slots(&mut agent_slots).await;
                            return Err(anyhow::anyhow!("pool initialization cancelled by shutdown"));
                        }
                        result = initialize => result,
                    },
                    None => initialize.await,
                };
                match initialize_result {
                    Ok(Ok(init_result)) => {
                        tracing::info!(agent = i, "agent initialized: {init_result}");
                        let protocol_version =
                            init_result["protocolVersion"].as_u64().unwrap_or(1) as u32;
                        tracing::info!(
                            agent = i,
                            name = init_result
                                .get("agentInfo")
                                .or_else(|| init_result.get("serverInfo"))
                                .and_then(|info| info.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown"),
                            steering_supported = acp.steering_supported(),
                            "agent initialized"
                        );
                        acp.observe_lazy("agent_initialized", || {
                            serde_json::json!({
                                "agentIndex": i,
                                "initializeResult": &init_result,
                            })
                        });
                        let agent_name = normalized_agent_name(&init_result);
                        agent_slots.push(Some(OwnedAgent {
                            index: i,
                            acp,
                            state: SessionState::default(),
                            model_capabilities: None,
                            desired_model: startup.model.clone(),
                            model_overridden: false,
                            desired_model_request_id: None,
                            desired_model_pending_ack: false,
                            startup_effort: startup.effort_level.clone(),
                            agent_name,
                            goose_system_prompt_supported: None,
                            protocol_version,
                        }));
                    }
                    Ok(Err(e)) => {
                        tracing::error!(agent = i, "agent initialize failed: {e}");
                        acp.shutdown().await;
                        agent_slots.push(None);
                    }
                    Err(_) => {
                        tracing::error!(agent = i, "agent timed out during init (60s)");
                        acp.shutdown().await;
                        agent_slots.push(None);
                    }
                }
            }
            Err(e) => {
                tracing::error!(agent = i, "agent failed to spawn: {e}");
                agent_slots.push(None);
            }
        }
    }
    let live_count = agent_slots.iter().filter(|slot| slot.is_some()).count();
    if live_count == 0 {
        return Err(anyhow::anyhow!(
            "all {} agents failed to start — cannot continue",
            startup.agents
        ));
    }
    if live_count < startup.agents as usize {
        tracing::warn!(
            "started {}/{} agents — continuing with reduced pool",
            live_count,
            startup.agents
        );
    }
    tracing::info!("agent_pool_ready agents={}", live_count);
    Ok(AgentPool::from_slots(agent_slots))
}

// ── spawn_and_init ────────────────────────────────────────────────────────────
/// Spawn an agent subprocess and run the MCP `initialize` handshake.
///
/// Takes owned args so it can run in a background `tokio::spawn` task without
/// borrowing `Config`. All respawn/refill paths use this.
async fn spawn_and_init(
    command: &str,
    args: &[String],
    extra_env: &[(String, String)],
    has_generated_codex_config: bool,
    agent_index: usize,
    observer: Option<observer::ObserverHandle>,
) -> Result<(AcpClient, u32, String)> {
    let mut acp = AcpClient::spawn(command, args, extra_env, has_generated_codex_config)
        .await
        .map_err(|e| anyhow::anyhow!("failed to spawn agent: {e}"))?;
    acp.set_observer(observer, agent_index);

    match acp.initialize().await {
        Ok(init_result) => {
            tracing::info!("agent initialized: {init_result}");
            let protocol_version = init_result["protocolVersion"].as_u64().unwrap_or(1) as u32;
            acp.observe_lazy("agent_initialized", || {
                serde_json::json!({
                    "agentIndex": agent_index,
                    "initializeResult": &init_result,
                })
            });
            let agent_name = normalized_agent_name(&init_result);
            Ok((acp, protocol_version, agent_name))
        }
        Err(e) => {
            // Explicitly shut down the spawned child to prevent zombie/leak.
            // Drop only does start_kill + try_wait (best-effort); shutdown()
            // does start_kill + bounded wait (guaranteed reap).
            acp.shutdown().await;
            Err(anyhow::anyhow!("agent initialize failed: {e}"))
        }
    }
}

async fn spawn_auth_client(agent: &AuthAgentArgs) -> Result<AcpClient, acp::AcpError> {
    let agent_args = config::normalize_agent_args(&agent.agent_command, agent.agent_args.clone());
    AcpClient::spawn(&agent.agent_command, &agent_args, &[], false).await
}

fn extract_auth_methods(init_result: &serde_json::Value) -> Vec<serde_json::Value> {
    init_result
        .get("authMethods")
        .and_then(|methods| methods.as_array())
        .cloned()
        .unwrap_or_default()
}

/// `buzz-acp auth-methods` — spawn an adapter, initialize it, print authMethods.
async fn run_auth_methods(args: AuthMethodsArgs) -> Result<()> {
    let mut client = match spawn_auth_client(&args.agent).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: failed to spawn agent: {e}");
            std::process::exit(1);
        }
    };

    let init_result = match tokio::time::timeout(MODELS_TIMEOUT, client.initialize()).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            client.shutdown().await;
            eprintln!("error: agent initialize failed: {e}");
            std::process::exit(1);
        }
        Err(_) => {
            client.shutdown().await;
            eprintln!("error: agent timed out ({MODELS_TIMEOUT:?})");
            std::process::exit(1);
        }
    };

    let methods = extract_auth_methods(&init_result);
    client.shutdown().await;

    if args.json {
        let output = serde_json::json!({ "methods": methods });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if methods.is_empty() {
        println!("No auth methods advertised.");
    } else {
        for method in methods {
            let id = method
                .get("id")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            let name = method
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or(id);
            println!("{id}\t{name}");
        }
    }
    Ok(())
}

/// `buzz-acp authenticate` — invoke one adapter-owned auth method.
async fn run_authenticate(args: AuthenticateArgs) -> Result<()> {
    let mut client = match spawn_auth_client(&args.agent).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: failed to spawn agent: {e}");
            std::process::exit(1);
        }
    };

    let init_result = match tokio::time::timeout(MODELS_TIMEOUT, client.initialize()).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            client.shutdown().await;
            eprintln!("error: agent initialize failed: {e}");
            std::process::exit(1);
        }
        Err(_) => {
            client.shutdown().await;
            eprintln!("error: agent initialize timed out ({MODELS_TIMEOUT:?})");
            std::process::exit(1);
        }
    };

    let supports_method = extract_auth_methods(&init_result)
        .iter()
        .any(|method| method.get("id").and_then(|id| id.as_str()) == Some(args.method_id.as_str()));
    if !supports_method {
        client.shutdown().await;
        eprintln!(
            "error: auth method '{}' is not advertised by this adapter",
            args.method_id
        );
        std::process::exit(1);
    }

    let result =
        tokio::time::timeout(AUTHENTICATE_TIMEOUT, client.authenticate(&args.method_id)).await;

    match result {
        Ok(Ok(_)) => {
            client.shutdown().await;
            Ok(())
        }
        Ok(Err(e)) => {
            client.shutdown().await;
            eprintln!("error: authenticate failed: {e}");
            std::process::exit(1);
        }
        Err(_) => {
            client.shutdown().await;
            eprintln!("error: authenticate timed out ({AUTHENTICATE_TIMEOUT:?})");
            std::process::exit(1);
        }
    }
}

/// Flow: spawn → initialize → session/new → print models → shutdown.
/// No relay connection, no MCP servers, no subscriptions. ~2-5s total.
async fn run_models(args: ModelsArgs) -> Result<()> {
    use acp::{extract_model_config_options, extract_model_state};

    let agent_args = config::normalize_agent_args(&args.agent.agent_command, args.agent.agent_args);
    let cwd = current_working_directory()?;

    // Spawn outside the timeout so we always own the child for cleanup.
    // `models` subcommand doesn't use persona packs — no extra env, no codex config.
    let mut client =
        match AcpClient::spawn(&args.agent.agent_command, &agent_args, &[], false).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: failed to spawn agent: {e}");
                std::process::exit(1);
            }
        };

    // Initialize + session/new under a timeout. Client is owned above,
    // so shutdown() runs on all paths (success, error, timeout).
    let protocol_result = tokio::time::timeout(MODELS_TIMEOUT, async {
        let init = client.initialize().await?;
        let session = client.session_new_full(&cwd, vec![], None, None).await?;
        Ok::<_, acp::AcpError>((init, session))
    })
    .await;

    let (init_result, session_resp) = match protocol_result {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(e)) => {
            client.shutdown().await;
            eprintln!("error: agent communication failed: {e}");
            std::process::exit(1);
        }
        Err(_) => {
            client.shutdown().await;
            eprintln!("error: agent timed out ({MODELS_TIMEOUT:?})");
            std::process::exit(1);
        }
    };

    // Extract agent info from initialize response.
    // ACP spec uses "serverInfo" (MCP heritage); some agents may use "agentInfo".
    let info_obj = init_result
        .get("serverInfo")
        .or_else(|| init_result.get("agentInfo"));
    let agent_name = info_obj
        .and_then(|ai| ai.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let agent_version = info_obj
        .and_then(|ai| ai.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    // Extract model info from session/new response.
    let config_options = extract_model_config_options(&session_resp.raw);
    let model_state = extract_model_state(&session_resp.raw);

    if args.json {
        // Structured JSON output — consumed by Phase 3 `get_agent_models`.
        let output = serde_json::json!({
            "agent": {
                "name": agent_name,
                "version": agent_version,
            },
            "stable": {
                "configOptions": config_options,
            },
            "unstable": model_state.as_ref().map(|ms| serde_json::json!({
                "currentModelId": ms.get("currentModelId"),
                "availableModels": ms.get("availableModels"),
            })),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        // Human-readable output.
        println!("Agent: {} v{}", agent_name, agent_version);
        println!();

        let mut has_models = false;

        if !config_options.is_empty() {
            println!("Models (stable configOptions):");
            for opt in &config_options {
                let config_id = opt
                    .get("id")
                    .or_else(|| opt.get("configId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let display = opt
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(config_id);
                println!("  {display} (id: {config_id})");
                if let Some(options) = opt.get("options").and_then(|v| v.as_array()) {
                    for o in options {
                        let val = o.get("value").and_then(|v| v.as_str()).unwrap_or("?");
                        let name = o.get("name").and_then(|v| v.as_str()).unwrap_or(val);
                        println!("    - {name} (value: {val})");
                    }
                }
            }
            has_models = true;
        }

        if let Some(ref ms) = model_state {
            let current = ms
                .get("currentModelId")
                .and_then(|v| v.as_str())
                .unwrap_or("(none)");
            println!("Models (unstable SessionModelState):");
            println!("  Current: {current}");
            if let Some(available) = ms.get("availableModels").and_then(|v| v.as_array()) {
                println!("  Available:");
                for m in available {
                    let id = m.get("modelId").and_then(|v| v.as_str()).unwrap_or("?");
                    let name = m.get("name").and_then(|v| v.as_str()).unwrap_or(id);
                    let desc = m.get("description").and_then(|v| v.as_str()).unwrap_or("");
                    if desc.is_empty() {
                        println!("    - {name} (id: {id})");
                    } else {
                        println!("    - {name} (id: {id}) — {desc}");
                    }
                }
            }
            has_models = true;
        }

        if !has_models {
            println!("No model information available from this agent.");
        }
    }

    client.shutdown().await;
    Ok(())
}

/// Operator-listed variables the agent's tool shell inherits from the harness.
///
/// Some adapters start MCP children from a cleared environment. `BUZZ_ACP_MCP_FORWARD_ENV`
/// names, comma-separated, the harness variables to pass through, such as an
/// image's model credentials so tools the agent runs can reach its runtime.
/// Unset forwards nothing. Invalid names, and names in `reserved`, which the
/// harness sets itself, are ignored; unset or empty values are skipped.
fn forwarded_mcp_env(
    list: Option<&str>,
    reserved: &[EnvVar],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<EnvVar> {
    let mut forwarded: Vec<EnvVar> = Vec::new();
    for name in list.unwrap_or("").split(',').map(str::trim) {
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        if !valid
            || git::is_managed_env(name)
            || name.starts_with("BUZZ_JOB_EVENT_")
            || reserved
                .iter()
                .chain(&forwarded)
                .any(|entry| entry.name == name)
        {
            continue;
        }
        if let Some(value) = lookup(name).filter(|value| !value.is_empty()) {
            forwarded.push(EnvVar {
                name: name.to_string(),
                value,
            });
        }
    }
    forwarded
}

/// MCP commands that are buzz's own server. A deny-only session passes no
/// other server: data-access servers are the owner's, not the channel's.
const BUZZ_MCP_SERVERS: &[&str] = &["buzz-dev-mcp", "buzz-mcp"];

/// The image's bridge to the owner's Lific bot, and the variable naming the
/// settings file the profile bootstrap writes in the provider-only credential
/// directory. The file holds paths and the gateway URL, so the path may ride
/// on the adapter command line.
const LIFIC_MCP_COMMAND: &str = "/usr/local/bin/buzz-lific-mcp";
const LIFIC_CONFIG_ENV: &str = "BUZZ_ACP_LIFIC_CONFIG";

fn build_mcp_servers(config: &Config) -> Vec<McpServer> {
    mcp_servers_with_env(config, |name| std::env::var(name).ok())
}

fn mcp_servers_with_env(
    config: &Config,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<McpServer> {
    let mut servers: Vec<McpServer> = buzz_mcp_server(config, &lookup).into_iter().collect();
    servers.extend(lific_mcp_server(config, &lookup));
    servers.extend(coder::server(config, &lookup));
    servers
}

/// The owner's Lific bot, only in a full session whose bootstrap enrolled it.
/// A deny-only session never receives it: the bot can change any project.
fn lific_mcp_server(
    config: &Config,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Option<McpServer> {
    if config.deny_only {
        return None;
    }
    let path = lookup(LIFIC_CONFIG_ENV).filter(|path| {
        std::path::Path::new(path).is_absolute()
            && path.ends_with("/.config/buzz-agent/lific.json")
            && !path.split('/').any(|part| part == "..")
    })?;
    Some(McpServer {
        name: "lific".into(),
        command: LIFIC_MCP_COMMAND.into(),
        args: vec!["--config".into(), path],
        env: vec![],
    })
}

fn buzz_mcp_server(config: &Config, lookup: &impl Fn(&str) -> Option<String>) -> Option<McpServer> {
    if config.mcp_command.is_empty() {
        return None;
    }
    let buzz_server = std::path::Path::new(&config.mcp_command)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| BUZZ_MCP_SERVERS.contains(&name));
    if config.deny_only && !buzz_server {
        tracing::warn!("deny-only session: dropping a non-buzz MCP server");
        return None;
    }
    Some(McpServer {
        name: std::path::Path::new(&config.mcp_command)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("mcp")
            .to_string(),
        command: config.mcp_command.clone(),
        args: vec![],
        env: {
            let mut env = vec![
                EnvVar {
                    name: "BUZZ_OUTPUT_FORMAT".into(),
                    value: config::agent_output_format(&config.persona_env_vars),
                },
                EnvVar {
                    name: "BUZZ_RELAY_URL".into(),
                    value: config.relay_url.clone(),
                },
                EnvVar {
                    name: "BUZZ_PRIVATE_KEY".into(),
                    // bech32 encoding of a valid secret key is infallible.
                    // Panic here is correct: injecting a bogus secret would cause
                    // delayed, hard-to-diagnose agent failures downstream.
                    value: config
                        .keys
                        .secret_key()
                        .to_bech32()
                        .expect("secret key bech32 encoding should never fail"),
                },
            ];
            // Forward BUZZ_AUTH_TAG (NIP-OA owner attestation credential)
            // so the MCP server can attach it to every signed event.
            if let Some(auth_tag) = lookup("BUZZ_AUTH_TAG") {
                if !auth_tag.is_empty() {
                    env.push(EnvVar {
                        name: "BUZZ_AUTH_TAG".into(),
                        value: auth_tag,
                    });
                }
            }
            // Preserve the display-name contract for tools. Git authorship is
            // already normalized by the harness bootstrap.
            if let Some(display_name) = lookup("BUZZ_ACP_DISPLAY_NAME") {
                if !display_name.is_empty() {
                    env.push(EnvVar {
                        name: "BUZZ_ACP_DISPLAY_NAME".into(),
                        value: display_name,
                    });
                }
            }
            for (name, value) in &config.persona_env_vars {
                if git::is_managed_env(name) {
                    env.retain(|entry| entry.name != *name);
                    env.push(EnvVar {
                        name: name.clone(),
                        value: value.clone(),
                    });
                }
            }
            // A cleared adapter must see the Pod's bridge before MCP opens
            // the private file, even without a journal or with an old profile.
            #[cfg(unix)]
            if buzz_server {
                if lookup("BUZZ_TOOLS_SOCKET").as_deref() == Some(mcp_env::TOOLS_BRIDGE) {
                    env.push(EnvVar {
                        name: "BUZZ_TOOLS_SOCKET".into(),
                        value: mcp_env::TOOLS_BRIDGE.into(),
                    });
                } else if config.bound_session.is_some() && !config.deny_only {
                    // Only a local tool needs the private job socket.
                    if let Some(path) = lookup(job_env::SOCKET).filter(|p| !p.is_empty()) {
                        env.push(EnvVar {
                            name: job_env::SOCKET.into(),
                            value: path,
                        });
                    }
                }
            }
            let forwarded =
                forwarded_mcp_env(lookup("BUZZ_ACP_MCP_FORWARD_ENV").as_deref(), &env, lookup);
            env.extend(forwarded);
            env.retain(|var| var.name != "BUZZ_CODER_SECRET");
            if lookup("BUZZ_CODER_VERIFY").is_some() {
                // A delegated worker can reply through the harness, but its
                // checkout must never receive the persona signing key.
                env.retain(|var| {
                    !matches!(
                        var.name.as_str(),
                        "BUZZ_PRIVATE_KEY" | "BUZZ_AUTH_TAG" | "NOSTR_PRIVATE_KEY"
                    )
                });
            }
            env
        },
    })
}

#[cfg(test)]
mod heartbeat_base_prompt_tests {
    use super::*;

    // Pins the heartbeat dispatch path (dispatch_heartbeat, ~line 2359): a
    // legacy agent WITH a base_prompt must get <base> prepended to the
    // heartbeat user message. This is
    // the second half of the round-2 regression (the first being initial_message).

    fn heartbeat_standing() -> queue::StandingContext<'static> {
        queue::StandingContext {
            base_prompt: Some("you are a helpful agent"),
            ..Default::default()
        }
    }

    #[test]
    fn test_heartbeat_legacy_agent_gets_base_prepended() {
        // protocol_version 1 + Some(base_prompt): heartbeat prompt is prefixed
        // with the <base> section exactly as the legacy session/new path would.
        let prompt = "[System: Heartbeat]\nrun feed get";
        let composed = pool::prepend_standing_for_legacy(1, &heartbeat_standing(), prompt);
        assert_eq!(
            composed,
            "<base>\nyou are a helpful agent\n</base>\n\n[System: Heartbeat]\nrun feed get"
        );
    }

    #[test]
    fn test_heartbeat_modern_agent_omits_base() {
        // protocol_version 2 gets base_prompt via session/new; the heartbeat
        // prompt is sent verbatim.
        let prompt = "[System: Heartbeat]\nrun feed get";
        let composed = pool::prepend_standing_for_legacy(2, &heartbeat_standing(), prompt);
        assert_eq!(composed, prompt);
    }
}

#[cfg(test)]
mod owner_control_command_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn make_event(kind: u32, content: &str, p_hex: Option<&str>) -> nostr::Event {
        let keys = Keys::generate();
        let tags = match p_hex {
            Some(hex) => vec![Tag::parse(["p", hex]).expect("p tag")],
            None => vec![],
        };
        EventBuilder::new(Kind::Custom(kind as u16), content)
            .tags(tags)
            .sign_with_keys(&keys)
            .unwrap()
    }

    #[test]
    fn owner_control_command_requires_kind_content_and_agent_mention() {
        let agent = "ab".repeat(32);

        let event = make_event(KIND_STREAM_MESSAGE, " !rotate ", Some(&agent));
        assert!(is_owner_control_command(
            &event,
            KIND_STREAM_MESSAGE,
            "!rotate",
            &agent
        ));

        let wrong_kind = make_event(1, "!rotate", Some(&agent));
        assert!(!is_owner_control_command(&wrong_kind, 1, "!rotate", &agent));

        let wrong_content = make_event(KIND_STREAM_MESSAGE, "!cancel", Some(&agent));
        assert!(!is_owner_control_command(
            &wrong_content,
            KIND_STREAM_MESSAGE,
            "!rotate",
            &agent
        ));

        let no_mention = make_event(KIND_STREAM_MESSAGE, "!rotate", None);
        assert!(!is_owner_control_command(
            &no_mention,
            KIND_STREAM_MESSAGE,
            "!rotate",
            &agent
        ));
    }

    #[test]
    fn mode_gate_signal_maps_handling_to_control_signal() {
        let owner = "a".repeat(64);
        let other = "b".repeat(64);

        // Queue: never signals — events wait for the turn to finish.
        assert!(mode_gate_signal(MultipleEventHandling::Queue, &owner, Some(&owner)).is_none());

        // Steer: always steers (eligibility already enforced upstream).
        assert!(matches!(
            mode_gate_signal(MultipleEventHandling::Steer, &other, Some(&owner)),
            Some(ControlSignal::Steer)
        ));
        // Steer even when owner is unknown — gate doesn't re-check authorship.
        assert!(matches!(
            mode_gate_signal(MultipleEventHandling::Steer, &other, None),
            Some(ControlSignal::Steer)
        ));

        // Interrupt: always interrupts for any eligible author.
        assert!(matches!(
            mode_gate_signal(MultipleEventHandling::Interrupt, &other, Some(&owner)),
            Some(ControlSignal::Interrupt)
        ));

        // OwnerInterrupt: interrupts only for the owner.
        assert!(matches!(
            mode_gate_signal(MultipleEventHandling::OwnerInterrupt, &owner, Some(&owner)),
            Some(ControlSignal::Interrupt)
        ));
        assert!(
            mode_gate_signal(MultipleEventHandling::OwnerInterrupt, &other, Some(&owner)).is_none(),
            "owner-interrupt must not fire for a non-owner author"
        );
        assert!(
            mode_gate_signal(MultipleEventHandling::OwnerInterrupt, &owner, None).is_none(),
            "owner-interrupt must not fire when the owner is unknown"
        );
    }

    #[tokio::test]
    async fn signal_in_flight_task_sends_rotate_once() {
        let mut pool = AgentPool::from_slots(vec![]);
        let channel_id = Uuid::new_v4();
        let other_channel_id = Uuid::new_v4();
        let (control_tx, control_rx) = tokio::sync::oneshot::channel();

        let abort_handle = pool.join_set.spawn(async {});
        pool.task_map_mut().insert(
            abort_handle.id(),
            pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope::SessionScope::Conversation { channel_id }),
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(control_tx),
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );

        assert!(!signal_in_flight_task(
            &mut pool,
            other_channel_id,
            ControlSignal::Rotate
        ));
        assert!(signal_in_flight_task(
            &mut pool,
            channel_id,
            ControlSignal::Rotate
        ));
        assert_eq!(control_rx.await.unwrap(), ControlSignal::Rotate);
        assert!(!signal_in_flight_task(
            &mut pool,
            channel_id,
            ControlSignal::Rotate
        ));
    }

    fn thread_scope(channel_id: Uuid, root: &str) -> scope::SessionScope {
        scope::SessionScope::Thread {
            channel_id,
            root_event_id: root.to_string(),
        }
    }

    fn insert_task_meta(
        pool: &mut AgentPool,
        agent_index: usize,
        scope: scope::SessionScope,
        control_tx: tokio::sync::oneshot::Sender<ControlSignal>,
    ) {
        let abort_handle = pool.join_set.spawn(async {});
        pool.task_map_mut().insert(
            abort_handle.id(),
            pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index,
                channel_id: Some(scope.channel_id()),
                scope: Some(scope),
                turn_id: "t".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(control_tx),
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
    }

    #[tokio::test]
    async fn observer_cancel_reaches_only_the_addressed_sandbox_in_a_channel() {
        let channel_id = Uuid::new_v4();
        let root = "a".repeat(64);
        let target = serde_json::json!({
            "channelId": channel_id, "threadRootEventId": root, "turnId": "t"
        });
        let frame =
            serde_json::json!({"type":"cancel_turn", "target": target, "requestId":"cancel-a"});
        // Two Pods subscribe under one agent identity. Each pool sees only
        // one task and would accept a channel-wide cancellation on its own.
        for thread_root in ["b".repeat(64), root.clone()] {
            let mut pool = AgentPool::from_slots(vec![]);
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            insert_task_meta(&mut pool, 0, thread_scope(channel_id, &thread_root), tx);
            let binding = config::BoundSession::Thread {
                channel_id,
                thread_root: thread_root.clone(),
            };
            let observer = observer::ObserverHandle::in_process();
            let deliver = |pool: &mut AgentPool, payload: &serde_json::Value| {
                handle_cancel_turn_control(payload, pool, Some(&observer), Some(&binding))
            };
            for rejected in [
                serde_json::json!({"channelId":channel_id}),
                serde_json::json!({"channelId":channel_id, "target": target}),
                serde_json::json!({"target":null}),
                serde_json::json!({"target":{"channelId":channel_id,"threadRootEventId":thread_root,"turnId":"old"}}),
                serde_json::json!({"target":{"channelId":Uuid::new_v4(),"threadRootEventId":thread_root,"turnId":"t"}}),
            ] {
                deliver(&mut pool, &rejected);
            }
            assert!(observer.snapshot().is_empty());
            assert_eq!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            deliver(&mut pool, &frame);
            if thread_root == root {
                assert_eq!(rx.await.unwrap(), ControlSignal::Cancel);
                let results = observer.snapshot();
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].payload["status"], "sent");
                assert_eq!(results[0].payload["requestId"], "cancel-a");
            } else {
                assert_eq!(
                    rx.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                );
                assert!(observer.snapshot().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn scoped_cancel_without_turn_is_limited_to_the_exact_thread() {
        let channel_id = Uuid::new_v4();
        let root = "a".repeat(64);
        let mut pool = AgentPool::from_slots(vec![]);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let (dm_tx, mut dm_rx) = tokio::sync::oneshot::channel();
        insert_task_meta(&mut pool, 0, thread_scope(channel_id, &root), tx);
        insert_task_meta(
            &mut pool,
            1,
            scope::SessionScope::Conversation { channel_id },
            dm_tx,
        );
        let mut payload = serde_json::json!({"target":{"channelId":channel_id,"threadRootEventId":root,"turnId":null}});
        handle_cancel_turn_control(&payload, &mut pool, None, None);
        assert_eq!(rx.try_recv().unwrap(), ControlSignal::Cancel);
        assert_eq!(
            dm_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        payload["target"]["turnId"] = serde_json::json!("t");
        let binding = config::BoundSession::DirectMessage {
            dm_channel_id: channel_id,
        };
        handle_cancel_turn_control(&payload, &mut pool, None, Some(&binding));
        assert_eq!(dm_rx.try_recv().unwrap(), ControlSignal::Cancel);
    }

    #[tokio::test]
    async fn observer_channel_controls_reject_sibling_sessions_without_signalling() {
        let mut pool = AgentPool::from_slots(vec![]);
        let ch = Uuid::new_v4();
        let a = thread_scope(ch, &"a".repeat(64));
        let b = thread_scope(ch, &"b".repeat(64));
        let (tx_a, mut rx_a) = tokio::sync::oneshot::channel();
        let (tx_b, mut rx_b) = tokio::sync::oneshot::channel();
        insert_task_meta(&mut pool, 0, a.clone(), tx_a);
        insert_task_meta(&mut pool, 1, b.clone(), tx_b);
        let observer = observer::ObserverHandle::in_process();
        let payload = serde_json::json!({
            "channelId": ch.to_string(), "modelId": "new-model", "requestId": "pick-1",
        });

        handle_cancel_turn_control(&payload, &mut pool, Some(&observer), None);
        handle_switch_model_control(&payload, &mut pool, Some(&observer), None);
        let results = observer.snapshot();
        assert_eq!(results.len(), 2);
        for result in results {
            assert_eq!(result.payload["status"], "ambiguous_target");
            assert_eq!(result.payload["requestId"], "pick-1");
            assert_eq!(result.channel_id, Some(ch.to_string()));
        }
        assert_eq!(
            rx_a.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert_eq!(
            rx_b.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );

        // Completion does not make a channel-wide model switch safe: the
        // sibling's retained session is still a distinct target.
        pool.record_scope_owner(a, 0);
        pool.record_scope_owner(b, 1);
        pool.task_map_mut().clear();
        assert_eq!(
            pool.switch_idle_agent_model(ch, "new-model", None),
            IdleSwitchResult::AmbiguousTarget
        );
        assert!(!pool.channel_control_is_ambiguous(Uuid::new_v4()));
    }

    #[tokio::test]
    async fn observer_channel_controls_allow_one_scope_and_ignore_other_channels() {
        for signal in [
            ControlSignal::Cancel,
            ControlSignal::SwitchModel {
                model_id: "new-model".into(),
                request_id: Some("pick-1".into()),
            },
        ] {
            let mut pool = AgentPool::from_slots(vec![]);
            let ch = Uuid::new_v4();
            let scope = scope::SessionScope::Conversation { channel_id: ch };
            pool.record_scope_owner(scope.clone(), 0);
            pool.record_scope_owner(thread_scope(Uuid::new_v4(), &"a".repeat(64)), 1);
            let (tx, rx) = tokio::sync::oneshot::channel();
            insert_task_meta(&mut pool, 0, scope, tx);
            let observer = observer::ObserverHandle::in_process();
            let payload = serde_json::json!({
                "channelId": ch.to_string(), "modelId": "new-model", "requestId": "pick-1",
            });
            match &signal {
                ControlSignal::Cancel => {
                    handle_cancel_turn_control(&payload, &mut pool, Some(&observer), None)
                }
                _ => handle_switch_model_control(&payload, &mut pool, Some(&observer), None),
            }
            assert_eq!(rx.await.unwrap(), signal);
            assert_eq!(observer.snapshot()[0].payload["status"], "sent");
        }
    }

    #[tokio::test]
    async fn bound_harness_drops_observer_channel_controls_for_other_channels() {
        for cancel in [true, false] {
            let mut pool = AgentPool::from_slots(vec![]);
            let bound = Uuid::new_v4();
            let foreign = Uuid::new_v4();
            let (foreign_tx, mut foreign_rx) = tokio::sync::oneshot::channel();
            insert_task_meta(
                &mut pool,
                0,
                scope::SessionScope::Conversation {
                    channel_id: foreign,
                },
                foreign_tx,
            );
            let (bound_tx, bound_rx) = tokio::sync::oneshot::channel();
            insert_task_meta(
                &mut pool,
                1,
                scope::SessionScope::Conversation { channel_id: bound },
                bound_tx,
            );
            let observer = observer::ObserverHandle::in_process();
            for channel_id in [foreign, bound] {
                let payload = serde_json::json!({
                    "channelId": channel_id.to_string(), "modelId": "new-model",
                });
                if cancel {
                    handle_cancel_turn_control(
                        &payload,
                        &mut pool,
                        Some(&observer),
                        Some(&config::BoundSession::DirectMessage {
                            dm_channel_id: bound,
                        }),
                    );
                } else {
                    handle_switch_model_control(&payload, &mut pool, Some(&observer), Some(bound));
                }
            }
            assert_eq!(
                foreign_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            assert!(bound_rx.await.is_ok());
            let results = observer.snapshot();
            assert_eq!(results.len(), 1, "only the bound channel gets a result");
            assert_eq!(results[0].channel_id, Some(bound.to_string()));
        }
    }

    // Fix #2: mid-turn steer/interrupt must target the exact thread scope, not
    // “the first task in the channel” — two threads in one channel must not
    // interrupt each other.
    #[tokio::test]
    async fn signal_in_flight_task_for_scope_targets_only_matching_thread() {
        let mut pool = AgentPool::from_slots(vec![]);
        let ch = Uuid::new_v4();
        let ta = thread_scope(ch, &"a".repeat(64));
        let tb = thread_scope(ch, &"b".repeat(64));
        let (tx_a, rx_a) = tokio::sync::oneshot::channel();
        let (tx_b, rx_b) = tokio::sync::oneshot::channel();
        insert_task_meta(&mut pool, 0, ta.clone(), tx_a);
        insert_task_meta(&mut pool, 1, tb.clone(), tx_b);

        // Signalling thread A must reach A's task only.
        assert!(signal_in_flight_task_for_scope(
            &mut pool,
            &ta,
            ControlSignal::Steer
        ));
        assert_eq!(rx_a.await.unwrap(), ControlSignal::Steer);

        // Thread B's control channel is untouched (still open, no signal).
        assert!(signal_in_flight_task_for_scope(
            &mut pool,
            &tb,
            ControlSignal::Interrupt
        ));
        assert_eq!(rx_b.await.unwrap(), ControlSignal::Interrupt);

        // A scope with no in-flight task returns false.
        assert!(!signal_in_flight_task_for_scope(
            &mut pool,
            &thread_scope(ch, &"c".repeat(64)),
            ControlSignal::Steer
        ));
    }

    // Fix #1: a thread must not get a second provider session when the worker
    // that owns its session is busy on another turn.
    #[tokio::test]
    async fn busy_session_owner_holds_batch_instead_of_forking_session() {
        let mut pool = AgentPool::from_slots(vec![]);
        let ch = Uuid::new_v4();
        let ta = thread_scope(ch, &"a".repeat(64));
        let tb = thread_scope(ch, &"b".repeat(64));

        // Worker 0 owns thread A's session and is currently busy running B.
        pool.record_scope_owner(ta.clone(), 0);
        let (tx_b, _rx_b) = tokio::sync::oneshot::channel();
        insert_task_meta(&mut pool, 0, tb.clone(), tx_b);

        // A new A message must be HELD (owner busy, no idle worker holds A).
        assert!(
            pool.should_hold_for_busy_owner(&ta),
            "owner busy => hold to avoid a duplicate session"
        );

        // A brand-new thread with no recorded owner is never held.
        assert!(!pool.should_hold_for_busy_owner(&thread_scope(ch, &"d".repeat(64))));

        // The bounded hold decision stamps A's first-held time, then forks once
        // the window elapses rather than starving behind the busy owner.
        let now = tokio::time::Instant::now();
        assert!(
            matches!(
                pool.hold_decision(&ta, now, pool::HOLD_BUSY_OWNER_TIMEOUT),
                pool::HoldDecision::Hold { .. }
            ),
            "busy owner within window => hold"
        );
        assert!(pool.held_since_contains(&ta), "hold stamps first-held time");
        assert!(
            matches!(
                pool.hold_decision(
                    &ta,
                    now + pool::HOLD_BUSY_OWNER_TIMEOUT,
                    pool::HOLD_BUSY_OWNER_TIMEOUT
                ),
                pool::HoldDecision::ForkAfterHold { .. }
            ),
            "elapsed window => fork on an idle worker"
        );
        assert!(
            pool.held_since_contains(&ta),
            "expired hold stays sticky until an idle worker is claimed"
        );
        pool.clear_hold(&ta);

        // A conversation scope never holds even with a busy recorded owner —
        // this is the cross-channel head-of-line-blocking regression guard.
        let cs = scope::SessionScope::Conversation { channel_id: ch };
        pool.record_scope_owner(cs.clone(), 0);
        assert_eq!(
            pool.hold_decision(&cs, now, pool::HOLD_BUSY_OWNER_TIMEOUT),
            pool::HoldDecision::Dispatch,
            "conversation scope forks a busy owner rather than holding"
        );

        // Re-stamp A's hold so channel invalidation has an entry to prune.
        assert!(matches!(
            pool.hold_decision(&ta, now, pool::HOLD_BUSY_OWNER_TIMEOUT),
            pool::HoldDecision::Hold { .. }
        ));
        assert!(pool.held_since_contains(&ta));

        // Channel-wide session invalidation prunes the owner directory and the
        // hold stamps so a stale owner can never strand a held batch.
        pool.invalidate_channel_sessions(ch);
        assert!(
            !pool.should_hold_for_busy_owner(&ta),
            "owner directory pruned on channel invalidation"
        );
        assert!(
            !pool.held_since_contains(&ta),
            "hold stamps pruned on channel invalidation"
        );
    }

    #[tokio::test]
    async fn queue_cap_eviction_prunes_orphaned_hold_deadline() {
        let mut pool = AgentPool::from_slots(vec![]);
        let mut queue = EventQueue::new(DedupMode::Queue);
        let channel_id = Uuid::new_v4();
        let held_scope = thread_scope(channel_id, &"a".repeat(64));
        let surviving_scope = thread_scope(channel_id, &"b".repeat(64));

        pool.record_scope_owner(held_scope.clone(), 0);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        insert_task_meta(&mut pool, 0, surviving_scope.clone(), tx);
        assert!(matches!(
            pool.hold_decision(
                &held_scope,
                tokio::time::Instant::now(),
                pool::HOLD_BUSY_OWNER_TIMEOUT
            ),
            pool::HoldDecision::Hold { .. }
        ));

        let oldest = std::time::Instant::now() - Duration::from_secs(1);
        queue.push(queue::QueuedEvent {
            edit: None,
            channel_id,
            scope: held_scope.clone(),
            event: make_event(KIND_STREAM_MESSAGE, "held", None),
            received_at: oldest,
            prompt_tag: "test".into(),
        });
        for i in 0..500 {
            queue.push(queue::QueuedEvent {
                edit: None,
                channel_id,
                scope: surviving_scope.clone(),
                event: make_event(KIND_STREAM_MESSAGE, &format!("new-{i}"), None),
                received_at: std::time::Instant::now(),
                prompt_tag: "test".into(),
            });
        }

        assert!(
            !queue.has_pending_scope(&held_scope),
            "aggregate cap evicts the globally oldest scope"
        );
        pool.retain_held_scopes(|scope| queue.has_pending_scope(scope));
        assert!(
            !pool.held_since_contains(&held_scope),
            "evicted scope cannot leave an immediately-ready deadline behind"
        );
    }

    #[test]
    fn project_owner_control_signs_only_addressable_project_events() {
        let keys = Keys::generate();
        let events = build_project_owner_announcement_events(
            vec![
                ProjectOwnerAnnouncementTemplate {
                    kind: 30_621,
                    content: String::new(),
                    created_at: Some(1),
                    tags: vec![vec!["d".to_string(), "project".to_string()]],
                },
                ProjectOwnerAnnouncementTemplate {
                    kind: 30_617,
                    content: String::new(),
                    created_at: Some(1),
                    tags: vec![vec!["d".to_string(), "repository".to_string()]],
                },
            ],
            &keys,
        )
        .expect("valid project events");

        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.pubkey == keys.public_key()));
        assert!(events.iter().all(|event| event.verify().is_ok()));
    }

    #[test]
    fn project_owner_control_rejects_arbitrary_or_unaddressed_events() {
        let keys = Keys::generate();
        let arbitrary = build_project_owner_announcement_events(
            vec![ProjectOwnerAnnouncementTemplate {
                kind: 1,
                content: String::new(),
                created_at: None,
                tags: vec![vec!["d".to_string(), "project".to_string()]],
            }],
            &keys,
        );
        assert!(arbitrary.is_err());

        let unaddressed = build_project_owner_announcement_events(
            vec![ProjectOwnerAnnouncementTemplate {
                kind: 30_621,
                content: String::new(),
                created_at: None,
                tags: vec![],
            }],
            &keys,
        );
        assert!(unaddressed.is_err());
    }
}

#[cfg(test)]
mod bound_session_admission_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const AGENT: &str = "ab";

    fn buzz_event(
        channel_id: Uuid,
        kind: u16,
        content: &str,
        root: Option<&str>,
    ) -> relay::BuzzEvent {
        let mut tags = vec![Tag::parse(["p", &AGENT.repeat(32)]).unwrap()];
        // NIP-10 treats a lone root marker as top-level, so a reply carries both.
        if let Some(root) = root {
            tags.push(Tag::parse(["e", root, "", "root"]).unwrap());
            tags.push(Tag::parse(["e", &"d".repeat(64), "", "reply"]).unwrap());
        }
        relay::BuzzEvent {
            connection_generation: 0,
            channel_id,
            event: EventBuilder::new(Kind::Custom(kind), content)
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .unwrap(),
        }
    }

    fn binding() -> config::BoundSession {
        config::BoundSession::Thread {
            channel_id: Uuid::new_v4(),
            thread_root: "a".repeat(64),
        }
    }

    #[test]
    fn a_bound_dm_admits_conversation_events_but_no_channel_thread() {
        let channel = Uuid::new_v4();
        let binding = config::BoundSession::DirectMessage {
            dm_channel_id: channel,
        };
        for root in [None, Some("a".repeat(64))] {
            let event = buzz_event(channel, 9, "plain owner DM", root.as_deref());
            assert!(bound_session_admits(Some(&binding), &event, None));
            let dm = scope::SessionScope::derive(
                scope::SessionPolicy::Thread,
                channel,
                true,
                &event.event,
            );
            assert!(bound_session_admits(Some(&binding), &event, Some(&dm)));
            let thread = scope::SessionScope::derive(
                scope::SessionPolicy::Thread,
                channel,
                false,
                &event.event,
            );
            assert!(!bound_session_admits(Some(&binding), &event, Some(&thread)));
        }
        let foreign = buzz_event(Uuid::new_v4(), 9, "another DM", None);
        assert!(!bound_session_admits(Some(&binding), &foreign, None));
    }

    /// The pre-check runs before `!shutdown` / `!cancel`, so an owner command
    /// in a foreign thread or channel never reaches the control handlers.
    #[test]
    fn owner_controls_outside_the_bound_thread_are_dropped() {
        let binding = binding();
        let foreign_root = "b".repeat(64);
        for command in ["!shutdown", "!cancel"] {
            let foreign_thread = buzz_event(
                binding.channel_id(),
                KIND_STREAM_MESSAGE as u16,
                command,
                Some(&foreign_root),
            );
            assert!(is_owner_control_command(
                &foreign_thread.event,
                KIND_STREAM_MESSAGE,
                command,
                &AGENT.repeat(32)
            ));
            assert!(!bound_session_admits(Some(&binding), &foreign_thread, None));

            let foreign_channel = buzz_event(
                Uuid::new_v4(),
                KIND_STREAM_MESSAGE as u16,
                command,
                binding.thread_root(),
            );
            assert!(!bound_session_admits(
                Some(&binding),
                &foreign_channel,
                None
            ));

            let in_thread = buzz_event(
                binding.channel_id(),
                KIND_STREAM_MESSAGE as u16,
                command,
                binding.thread_root(),
            );
            assert!(bound_session_admits(Some(&binding), &in_thread, None));
        }
    }

    #[test]
    fn only_in_thread_prompts_are_admitted() {
        let binding = binding();
        let in_scope = scope::SessionScope::Thread {
            channel_id: binding.channel_id(),
            root_event_id: binding.thread_root().unwrap().to_owned(),
        };
        let reply = buzz_event(
            binding.channel_id(),
            KIND_STREAM_MESSAGE as u16,
            "@agent continue",
            binding.thread_root(),
        );
        assert!(bound_session_admits(Some(&binding), &reply, None));
        assert!(bound_session_admits(
            Some(&binding),
            &reply,
            Some(&in_scope)
        ));

        let foreign_channel_id = Uuid::new_v4();
        let foreign_channel = buzz_event(
            foreign_channel_id,
            KIND_STREAM_MESSAGE as u16,
            "@agent start",
            binding.thread_root(),
        );
        let foreign_scope = scope::SessionScope::Thread {
            channel_id: foreign_channel_id,
            root_event_id: binding.thread_root().unwrap().to_owned(),
        };
        assert!(!bound_session_admits(
            Some(&binding),
            &foreign_channel,
            None
        ));
        assert!(!bound_session_admits(
            Some(&binding),
            &foreign_channel,
            Some(&foreign_scope)
        ));

        // An edit carries its thread on the original, so the pre-check can
        // only check its channel; the routed scope decides admission.
        let edit_kind = buzz_core::kind::KIND_STREAM_MESSAGE_EDIT as u16;
        let edit = buzz_event(binding.channel_id(), edit_kind, "@agent edited", None);
        assert!(bound_session_admits(Some(&binding), &edit, None));
        let edited_foreign_thread = scope::SessionScope::Thread {
            channel_id: binding.channel_id(),
            root_event_id: "c".repeat(64),
        };
        assert!(!bound_session_admits(
            Some(&binding),
            &edit,
            Some(&edited_foreign_thread)
        ));
        let foreign_edit = buzz_event(foreign_channel_id, edit_kind, "@agent edited", None);
        assert!(!bound_session_admits(Some(&binding), &foreign_edit, None));

        assert!(bound_session_admits(None, &foreign_channel, None));
        assert!(bound_session_admits(
            None,
            &foreign_channel,
            Some(&foreign_scope)
        ));
    }
}

#[cfg(test)]
mod owner_cache_tests {
    use super::*;

    #[test]
    fn new_with_some_caches_immediately() {
        let cache = OwnerCache::new(Some("abcd".into()));
        assert_eq!(cache.get(), Some("abcd"));
    }

    #[test]
    fn new_with_none_returns_none() {
        let cache = OwnerCache::new(None);
        assert!(cache.get().is_none());
    }

    #[test]
    fn get_returns_cached_value() {
        let cache = OwnerCache::new(Some("ab".repeat(32)));
        assert_eq!(cache.get(), Some("ab".repeat(32)).as_deref());
    }
}

#[cfg(test)]
mod workflow_owner_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn workflow_event(
        signer: &Keys,
        owner: Option<&str>,
        marker_tags: &[&[&str]],
        workflow_mentions: &[&[&str]],
        p_tags: &[&str],
    ) -> nostr::Event {
        let mut tags = Vec::new();
        for marker in marker_tags {
            tags.push(Tag::parse(marker.iter().copied()).expect("workflow marker"));
        }
        if let Some(owner) = owner {
            tags.push(Tag::parse(["buzz:workflow-owner", owner]).expect("workflow owner tag"));
        }
        for mention in workflow_mentions {
            tags.push(Tag::parse(mention.iter().copied()).expect("workflow mention tag"));
        }
        for recipient in p_tags {
            tags.push(Tag::parse(["p", *recipient]).expect("p tag"));
        }
        EventBuilder::new(Kind::Custom(KIND_STREAM_MESSAGE as u16), "scheduled prompt")
            .tags(tags)
            .sign_with_keys(signer)
            .expect("signed event")
    }

    #[tokio::test]
    async fn relay_identity_refresh_keeps_last_good_key_after_fetch_error() {
        let previous = Keys::generate().public_key().to_hex();
        let client = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: "http://127.0.0.1:0".into(),
            keys: Keys::generate(),
            auth_tag_json: None,
        };

        let (refreshed, completed) =
            refresh_relay_self(&client, Some(previous.clone()), "test").await;
        assert_eq!(refreshed, Some(previous));
        assert!(!completed);
    }

    #[test]
    fn trusted_relay_workflow_uses_owner_for_explicit_target() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = Keys::generate().public_key().to_hex();
        let event = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[&["buzz:workflow-mention", agent.as_str()]],
            &[owner.as_str(), agent.as_str()],
        );

        assert_eq!(
            effective_prompt_author(&event, Some(&relay.public_key().to_hex()), &agent),
            owner
        );
    }

    #[test]
    fn multiple_explicit_targets_each_use_owner() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent_a = Keys::generate().public_key().to_hex();
        let agent_b = Keys::generate().public_key().to_hex();
        let event = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[
                &["buzz:workflow-mention", agent_a.as_str()],
                &["buzz:workflow-mention", agent_b.as_str()],
            ],
            &[owner.as_str(), agent_a.as_str(), agent_b.as_str()],
        );

        for agent in [&agent_a, &agent_b] {
            assert_eq!(
                effective_prompt_author(&event, Some(&relay.public_key().to_hex()), agent),
                owner
            );
        }
    }

    #[test]
    fn owner_as_explicit_target_uses_owner_without_duplicate_p_tag() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let event = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[&["buzz:workflow-mention", owner.as_str()]],
            &[owner.as_str()],
        );

        assert_eq!(
            effective_prompt_author(&event, Some(&relay.public_key().to_hex()), &owner),
            owner
        );
    }

    #[test]
    fn legacy_owner_p_tag_without_explicit_target_keeps_relay_signer() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = owner.clone();
        let event = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[],
            &[owner.as_str()],
        );

        assert_eq!(
            effective_prompt_author(&event, Some(&relay.public_key().to_hex()), &agent),
            relay.public_key().to_hex()
        );
    }

    #[test]
    fn p_tag_without_matching_explicit_target_keeps_relay_signer() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = Keys::generate().public_key().to_hex();
        let other = Keys::generate().public_key().to_hex();
        let event = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[&["buzz:workflow-mention", other.as_str()]],
            &[owner.as_str(), agent.as_str(), other.as_str()],
        );

        assert_eq!(
            effective_prompt_author(&event, Some(&relay.public_key().to_hex()), &agent),
            relay.public_key().to_hex()
        );
    }

    #[test]
    fn forged_or_tampered_workflow_keeps_raw_signer() {
        let relay = Keys::generate();
        let attacker = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = Keys::generate().public_key().to_hex();
        let mentions = [&["buzz:workflow-mention", agent.as_str()][..]];
        let forged = workflow_event(
            &attacker,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &mentions,
            &[agent.as_str()],
        );
        assert_eq!(
            effective_prompt_author(&forged, Some(&relay.public_key().to_hex()), &agent),
            attacker.public_key().to_hex()
        );

        let mut tampered = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &mentions,
            &[agent.as_str()],
        );
        tampered.content = "tampered".into();
        assert_eq!(
            effective_prompt_author(&tampered, Some(&relay.public_key().to_hex()), &agent),
            relay.public_key().to_hex()
        );
    }

    #[test]
    fn malformed_or_ambiguous_metadata_fails_closed() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = Keys::generate().public_key().to_hex();
        let relay_hex = relay.public_key().to_hex();
        let valid_mentions = [&["buzz:workflow-mention", agent.as_str()][..]];

        for event in [
            workflow_event(
                &relay,
                Some(&owner),
                &[],
                &valid_mentions,
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                None,
                &[&["buzz:workflow", "true"]],
                &valid_mentions,
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                Some(&owner),
                &[&["buzz:workflow", "true"], &["buzz:workflow", "true"]],
                &valid_mentions,
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                Some(&owner),
                &[&["buzz:workflow", "true", "extra"]],
                &valid_mentions,
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                Some(&owner),
                &[&["buzz:workflow", "true"]],
                &[&["buzz:workflow-mention", agent.as_str(), "extra"]],
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                Some(&owner),
                &[&["buzz:workflow", "true"]],
                &[
                    &["buzz:workflow-mention", agent.as_str()],
                    &["buzz:workflow-mention", agent.as_str()],
                ],
                &[agent.as_str()],
            ),
            workflow_event(
                &relay,
                Some(&owner),
                &[&["buzz:workflow", "true"]],
                &[&["buzz:workflow-mention", "not-a-pubkey"]],
                &[agent.as_str()],
            ),
        ] {
            assert_eq!(
                effective_prompt_author(&event, Some(&relay_hex), &agent),
                relay_hex
            );
        }

        let duplicate_owner = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &valid_mentions,
            &[agent.as_str()],
        );
        let mut tags: Vec<Tag> = duplicate_owner.tags.iter().cloned().collect();
        tags.push(Tag::parse(["buzz:workflow-owner", owner.as_str()]).expect("duplicate owner"));
        let duplicate_owner =
            EventBuilder::new(Kind::Custom(KIND_STREAM_MESSAGE as u16), "scheduled prompt")
                .tags(tags)
                .sign_with_keys(&relay)
                .expect("signed event");
        assert_eq!(
            effective_prompt_author(&duplicate_owner, Some(&relay_hex), &agent),
            relay_hex
        );
    }

    #[test]
    fn wrong_kind_or_missing_relay_identity_fails_closed() {
        let relay = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let agent = Keys::generate().public_key().to_hex();
        let relay_hex = relay.public_key().to_hex();
        let wrong_kind = EventBuilder::new(Kind::TextNote, "scheduled prompt")
            .tags([
                Tag::parse(["buzz:workflow", "true"]).expect("marker"),
                Tag::parse(["buzz:workflow-owner", owner.as_str()]).expect("owner"),
                Tag::parse(["buzz:workflow-mention", agent.as_str()]).expect("workflow mention"),
            ])
            .sign_with_keys(&relay)
            .expect("signed event");
        assert_eq!(
            effective_prompt_author(&wrong_kind, Some(&relay_hex), &agent),
            relay_hex
        );

        let valid = workflow_event(
            &relay,
            Some(&owner),
            &[&["buzz:workflow", "true"]],
            &[&["buzz:workflow-mention", agent.as_str()]],
            &[agent.as_str()],
        );
        assert_eq!(effective_prompt_author(&valid, None, &agent), relay_hex);
    }
}

#[cfg(test)]
mod author_gate_tests {
    use super::*;

    /// A `RestClient` for tests. The author-gate decisions exercised here all
    /// resolve from the owner pubkey or sibling cache before any HTTP call, so
    /// this client is never actually used to make a request.
    fn dummy_rest_client() -> relay::RestClient {
        relay::RestClient {
            http: reqwest::Client::new(),
            base_url: "http://localhost:0".into(),
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        }
    }

    const OWNER: &str = "00";
    const SIBLING: &str = "11";
    const EXTERNAL: &str = "22";
    const STRANGER: &str = "33";

    /// Shared-sibling test (Decision 4 step 1): owner A's orchestrator is on
    /// the manager's deny-only list. Its mention in a channel and in a DM
    /// reaches A's local `OwnerOnly` agent and is refused there; the same
    /// sibling is admitted when the list does not name it. The production
    /// gate path runs, so removing the check fails this test.
    #[tokio::test]
    async fn deny_only_sibling_is_refused_by_the_owner_only_gate() {
        let owner = nostr::Keys::generate();
        let manager = nostr::Keys::generate();
        let sibling = nostr::Keys::generate();
        let channel = uuid::Uuid::new_v4();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let cache = OwnerCache::new(Some(owner.public_key().to_hex()));
        cache.cache_sibling(sibling.public_key().to_hex(), true);
        let mention = |in_channel: bool| {
            let mut tags = vec![nostr::Tag::parse(["p", agent.as_str()]).unwrap()];
            if in_channel {
                tags.push(nostr::Tag::parse(["h", &channel.to_string()]).unwrap());
            }
            nostr::EventBuilder::new(nostr::Kind::Custom(9), "push it")
                .tags(tags)
                .sign_with_keys(&sibling)
                .unwrap()
        };
        let list = |agents: &[nostr::PublicKey]| {
            serde_json::to_value(vec![buzz_sdk::sharing::deny_list::build(
                &owner.public_key(),
                agents,
            )
            .unwrap()
            .sign_with_keys(&manager)
            .unwrap()])
            .unwrap()
        };
        for (in_channel, listed) in [(true, true), (false, true), (true, false)] {
            let names = if listed {
                vec![sibling.public_key()]
            } else {
                vec![]
            };
            // NIP-11, then every later read answers with the list. The grant
            // read gets no valid grant from it, so only the list decides.
            let (rest_client, server) = nip11_scripted_server(std::collections::VecDeque::from([
                Ok(serde_json::json!({ "self": "aa" })),
                Ok(list(&names)),
            ]))
            .await;
            let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "test").await;
            gate.enable_deny_only(Some(std::sync::Arc::new(crate::deny_only::DenyOnly::new(
                Some(manager.public_key()),
                false,
                None,
            ))));
            let decision = gate
                .evaluate_for_test(
                    &mention(in_channel),
                    &RespondTo::OwnerOnly,
                    &HashSet::new(),
                    !in_channel,
                    &cache,
                    &rest_client,
                )
                .await;
            server.abort();
            assert_eq!(
                decision.deny_only.is_some(),
                listed,
                "{:?}",
                decision.deny_only
            );
            assert_eq!(
                decision.allowed, !listed,
                "in_channel={in_channel} listed={listed}"
            );
        }
    }

    /// Owner + a known sibling, none of them on the explicit allowlist.
    fn cache_with_sibling() -> OwnerCache {
        let cache = OwnerCache::new(Some(OWNER.into()));
        cache.cache_sibling(SIBLING.into(), true);
        cache.cache_sibling(STRANGER.into(), false);
        cache.cache_sibling(EXTERNAL.into(), false);
        cache
    }

    /// Serve a NIP-11 document on a loopback port so `InboundAuthorGate` can be
    /// built through the *same* constructor the listeners use, rather than by
    /// injecting an already-resolved relay identity. This is what makes the
    /// listener-to-gate wiring testable: a gate that never loads its identity
    /// fails these tests instead of silently degrading to the raw signer.
    pub(super) async fn nip11_server(
        document: serde_json::Value,
    ) -> (relay::RestClient, tokio::task::JoinHandle<()>) {
        nip11_scripted_server(std::collections::VecDeque::from([Ok(document)])).await
    }

    /// Serve scripted NIP-11 responses. `Err(())` returns HTTP 500.
    async fn nip11_scripted_server(
        responses: std::collections::VecDeque<Result<serde_json::Value, ()>>,
    ) -> (relay::RestClient, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind NIP-11 test server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let responses = std::sync::Arc::new(tokio::sync::Mutex::new((responses, None)));
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0; 8192];
                let _ = socket.read(&mut request).await;
                let response = {
                    let mut scripted = responses.lock().await;
                    let response = if let Some(next) = scripted.0.pop_front() {
                        Some(next)
                    } else {
                        scripted.1.clone()
                    };
                    if let Some(Ok(document)) = &response {
                        scripted.1 = Some(Ok(document.clone()));
                    }
                    response
                };
                let Some(response) = response else {
                    continue;
                };
                let Ok(document) = response else {
                    let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(response.as_bytes()).await;
                    continue;
                };
                let body = document.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/nostr+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        };
        (rest, server)
    }

    /// Build a gate through the real `connect` path against a NIP-11 document
    /// advertising `relay_hex` as the relay signer. Tests use this instead of
    /// constructing `InboundAuthorGate` literally so that the identity load
    /// stays part of what they cover.
    async fn connected_gate(
        relay_hex: &str,
        agent: &str,
    ) -> (
        InboundAuthorGate,
        relay::RestClient,
        tokio::task::JoinHandle<()>,
    ) {
        let (rest_client, server) = nip11_server(serde_json::json!({ "self": relay_hex })).await;
        let gate = InboundAuthorGate::connect(&rest_client, agent, "test").await;
        (gate, rest_client, server)
    }

    /// A genuine relay-signed workflow dispatch that explicitly targets `agent`
    /// on behalf of `owner` — the exact event shape a scheduled workflow emits.
    pub(super) fn relay_signed_workflow_dispatch(
        relay_keys: &nostr::Keys,
        owner: &str,
        agent: &str,
    ) -> nostr::Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(KIND_STREAM_MESSAGE as u16), "dispatch")
            .tags([
                nostr::Tag::parse(["buzz:workflow", "true"]).expect("workflow marker"),
                nostr::Tag::parse(["buzz:workflow-owner", owner]).expect("workflow owner tag"),
                nostr::Tag::parse(["buzz:workflow-mention", agent]).expect("workflow mention tag"),
                nostr::Tag::parse(["p", agent]).expect("recipient tag"),
            ])
            .sign_with_keys(relay_keys)
            .expect("signed workflow event")
    }

    struct ListenerBoundaryScenario<'a> {
        listener: ListenerBoundary,
        relay_keys: &'a nostr::Keys,
        workflow_owner: &'a str,
        responses: std::collections::VecDeque<Result<serde_json::Value, ()>>,
        event_generation: u64,
        channel_type: &'a str,
        respond_to: RespondTo,
        allowlist: HashSet<String>,
        cache_owner: bool,
        cache_sibling: bool,
    }

    async fn listener_boundary_scenario(
        scenario: ListenerBoundaryScenario<'_>,
    ) -> (Option<String>, bool) {
        let ListenerBoundaryScenario {
            listener,
            relay_keys,
            workflow_owner,
            responses,
            event_generation,
            channel_type,
            respond_to,
            allowlist,
            cache_owner,
            cache_sibling,
        } = scenario;
        let relay_hex = relay_keys.public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let (rest_client, server) = nip11_scripted_server(responses).await;
        let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "listener startup").await;
        let configured_owner = if cache_owner {
            Some(workflow_owner.to_string())
        } else if cache_sibling {
            Some(nostr::Keys::generate().public_key().to_hex())
        } else {
            None
        };
        let owner_cache = OwnerCache::new(configured_owner);
        owner_cache.cache_sibling(relay_hex, false);
        owner_cache.cache_sibling(workflow_owner.to_string(), cache_sibling);
        let channel_id = Uuid::new_v4();
        let channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "workflow".into(),
                    channel_type: channel_type.into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );
        let event = relay::BuzzEvent {
            connection_generation: event_generation,
            channel_id,
            event: relay_signed_workflow_dispatch(relay_keys, workflow_owner, &agent),
        };
        let authorized = match listener {
            ListenerBoundary::Normal => authorize_normal_listener_event(
                &mut gate,
                event,
                &respond_to,
                &allowlist,
                &owner_cache,
                &channel_info,
                &rest_client,
            )
            .await
            .unwrap(),
            ListenerBoundary::Setup => {
                setup_mode::authorize_setup_listener_event(
                    &mut gate,
                    event,
                    &respond_to,
                    &allowlist,
                    &owner_cache,
                    &channel_info,
                    &rest_client,
                )
                .await
            }
        };
        let result = authorized.map(|event| event.into_parts().1);
        server.abort();
        let allowed = result.is_some();
        (result, allowed)
    }

    #[derive(Clone, Copy, Debug)]
    enum ListenerBoundary {
        Normal,
        Setup,
    }

    impl ListenerBoundary {
        fn name(self) -> &'static str {
            match self {
                Self::Normal => "normal",
                Self::Setup => "setup",
            }
        }
    }

    /// Both production listener callables must attribute relay-signed workflow
    /// events to the workflow owner and enforce policy there. A local
    /// `allowed: true` replacement at either call site makes the Nobody case
    /// fail; using the raw relay signer makes the OwnerOnly case fail.
    #[tokio::test]
    async fn production_listener_boundaries_apply_workflow_owner_policy() {
        for listener in [ListenerBoundary::Normal, ListenerBoundary::Setup] {
            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let accepted_workflow_owner = nostr::Keys::generate().public_key().to_hex();
            let accepted = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &accepted_workflow_owner,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({ "self": relay_hex }),
                )]),
                event_generation: 0,
                channel_type: "stream",
                respond_to: RespondTo::OwnerOnly,
                allowlist: HashSet::new(),
                cache_owner: true,
                cache_sibling: false,
            })
            .await;
            assert!(
                accepted.1,
                "{} listener must allow the workflow owner",
                listener.name()
            );
            assert_eq!(
                accepted.0.as_deref(),
                Some(accepted_workflow_owner.as_str()),
                "{} listener must preserve the effective workflow owner",
                listener.name()
            );

            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let denied_workflow_owner = nostr::Keys::generate().public_key().to_hex();
            let denied = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &denied_workflow_owner,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({ "self": relay_hex }),
                )]),
                event_generation: 0,
                channel_type: "stream",
                respond_to: RespondTo::Nobody,
                allowlist: HashSet::new(),
                cache_owner: true,
                cache_sibling: false,
            })
            .await;
            assert!(
                !denied.1,
                "{} listener must enforce respond-to=nobody",
                listener.name()
            );
        }
    }

    #[tokio::test]
    async fn owner_mode_rejects_relay_signed_workflows_in_both_listeners() {
        for listener in [ListenerBoundary::Normal, ListenerBoundary::Setup] {
            let relay_keys = nostr::Keys::generate();
            let owner = nostr::Keys::generate().public_key().to_hex();
            let decision = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &owner,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({"self": relay_keys.public_key().to_hex()}),
                )]),
                event_generation: 0,
                channel_type: "stream",
                respond_to: RespondTo::Owner,
                allowlist: HashSet::new(),
                cache_owner: true,
                cache_sibling: false,
            })
            .await;
            assert!(!decision.1, "strict owner mode must use the actual signer");
        }
    }

    /// Both production boundaries must retain DM classification when composing
    /// trusted workflow attribution with configured author policy. External
    /// allowlist entries and `Anyone` stay denied in a DM; owner and sibling
    /// principals remain allowed; `Nobody` remains absolute.
    #[tokio::test]
    async fn production_listener_boundaries_enforce_dm_author_policy() {
        for listener in [ListenerBoundary::Normal, ListenerBoundary::Setup] {
            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let external = nostr::Keys::generate().public_key().to_hex();
            let external_allowlist = HashSet::from([external.clone()]);
            let denied_external = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &external,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({ "self": relay_hex }),
                )]),
                event_generation: 0,
                channel_type: "dm",
                respond_to: RespondTo::Allowlist,
                allowlist: external_allowlist,
                cache_owner: false,
                cache_sibling: false,
            })
            .await;
            assert!(
                !denied_external.1,
                "{} listener must deny an external allowlist entry in a DM",
                listener.name()
            );

            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let stranger = nostr::Keys::generate().public_key().to_hex();
            let denied_stranger = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &stranger,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({ "self": relay_hex }),
                )]),
                event_generation: 0,
                channel_type: "dm",
                respond_to: RespondTo::Anyone,
                allowlist: HashSet::new(),
                cache_owner: false,
                cache_sibling: false,
            })
            .await;
            assert!(
                !denied_stranger.1,
                "{} listener must deny a stranger in a DM under Anyone",
                listener.name()
            );

            for (principal, cache_owner, cache_sibling, label) in [
                (
                    nostr::Keys::generate().public_key().to_hex(),
                    true,
                    false,
                    "owner",
                ),
                (
                    nostr::Keys::generate().public_key().to_hex(),
                    false,
                    true,
                    "sibling",
                ),
            ] {
                let relay_keys = nostr::Keys::generate();
                let relay_hex = relay_keys.public_key().to_hex();
                let allowed = listener_boundary_scenario(ListenerBoundaryScenario {
                    listener,
                    relay_keys: &relay_keys,
                    workflow_owner: &principal,
                    responses: std::collections::VecDeque::from([Ok(
                        serde_json::json!({ "self": relay_hex }),
                    )]),
                    event_generation: 0,
                    channel_type: "dm",
                    respond_to: RespondTo::Anyone,
                    allowlist: HashSet::new(),
                    cache_owner,
                    cache_sibling,
                })
                .await;
                assert!(
                    allowed.1,
                    "{} listener must allow the {label} in a DM",
                    listener.name()
                );
            }

            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let owner = nostr::Keys::generate().public_key().to_hex();
            let denied_nobody = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &owner,
                responses: std::collections::VecDeque::from([Ok(
                    serde_json::json!({ "self": relay_hex }),
                )]),
                event_generation: 0,
                channel_type: "dm",
                respond_to: RespondTo::Nobody,
                allowlist: HashSet::new(),
                cache_owner: true,
                cache_sibling: false,
            })
            .await;
            assert!(
                !denied_nobody.1,
                "{} listener must enforce Nobody in a DM",
                listener.name()
            );
        }
    }

    /// Both production boundaries must perform the pending generation-zero
    /// refresh before policy evaluation. Bypassing the gate invocation leaves
    /// the relay signer denied and makes this recovery assertion fail.
    #[tokio::test]
    async fn production_listener_boundaries_recover_relay_identity() {
        for listener in [ListenerBoundary::Normal, ListenerBoundary::Setup] {
            let relay_keys = nostr::Keys::generate();
            let relay_hex = relay_keys.public_key().to_hex();
            let workflow_owner = nostr::Keys::generate().public_key().to_hex();
            let result = listener_boundary_scenario(ListenerBoundaryScenario {
                listener,
                relay_keys: &relay_keys,
                workflow_owner: &workflow_owner,
                responses: std::collections::VecDeque::from([
                    Err(()),
                    Err(()),
                    Ok(serde_json::json!({ "self": relay_hex })),
                ]),
                event_generation: 0,
                channel_type: "stream",
                respond_to: RespondTo::OwnerOnly,
                allowlist: HashSet::new(),
                cache_owner: true,
                cache_sibling: false,
            })
            .await;
            assert!(
                result.1,
                "{} listener must recover identity before authorization",
                listener.name()
            );
            assert_eq!(
                result.0.as_deref(),
                Some(workflow_owner.as_str()),
                "{} listener must preserve the recovered workflow owner",
                listener.name()
            );
        }
    }

    /// The listener decision-boundary regression.
    ///
    /// Both listeners call `evaluate_listener_event`; it owns identity refresh,
    /// channel trust, workflow attribution, and policy, with no production-visible
    /// raw-policy helper alongside it. This test drives that exact callable
    /// against a live NIP-11 document, so it fails if identity loading,
    /// effective-author resolution, DM classification, or policy application
    /// regresses. Replacing either listener call with the former raw-signer
    /// `author_allowed` path is now a compile error because that policy is
    /// private to the gate module.
    #[tokio::test]
    async fn test_connected_gate_wakes_owner_only_agent_for_relay_signed_workflow() {
        let relay_keys = nostr::Keys::generate();
        let relay_hex = relay_keys.public_key().to_hex();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let (rest_client, server) = nip11_server(serde_json::json!({ "self": relay_hex })).await;

        let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "test").await;
        assert!(
            gate.has_relay_identity(),
            "the gate must load the relay signing identity during construction"
        );

        let event = relay_signed_workflow_dispatch(&relay_keys, &workflow_owner, &agent);
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner.clone(), true);
        cache.cache_sibling(relay_hex.clone(), false);

        let channel_id = Uuid::new_v4();
        let channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "workflow".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );
        let buzz_event = relay::BuzzEvent {
            connection_generation: 0,
            channel_id,
            event,
        };
        let decision = gate
            .evaluate_listener_event(
                &buzz_event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &cache,
                &channel_info,
                &rest_client,
            )
            .await;

        assert_eq!(
            decision.effective_author, workflow_owner,
            "a connected gate must attribute a relay-signed workflow dispatch to its owner, not the relay signer"
        );
        assert!(
            decision.allowed,
            "an owner-only agent must wake for its own workflow's explicit mention"
        );
        server.abort();
    }

    /// A gate whose relay identity is unavailable must fall back to the raw
    /// signer and stay closed — the documented fail-closed behavior, and the
    /// exact state the wiring regression above proves the listeners avoid.
    #[tokio::test]
    async fn test_gate_without_relay_identity_fails_closed_to_raw_signer() {
        let relay_keys = nostr::Keys::generate();
        let relay_hex = relay_keys.public_key().to_hex();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        // A NIP-11 document with no `self` key: attribution is unavailable.
        let (rest_client, server) = nip11_server(serde_json::json!({ "name": "relay" })).await;

        let gate = InboundAuthorGate::connect(&rest_client, &agent, "test").await;
        assert!(
            !gate.has_relay_identity(),
            "a NIP-11 document without `self` must leave attribution unavailable"
        );

        let event = relay_signed_workflow_dispatch(&relay_keys, &workflow_owner, &agent);
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner, true);
        cache.cache_sibling(relay_hex.clone(), false);

        let decision = gate
            .evaluate_for_test(
                &event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                false,
                &cache,
                &rest_client,
            )
            .await;

        assert_eq!(
            decision.effective_author, relay_hex,
            "without a verified relay identity the gate must fall back to the raw signer"
        );
        assert!(
            !decision.allowed,
            "unattributed relay-signed output must not wake an owner-only agent"
        );
        server.abort();
    }

    /// The first authorized event after reconnect must restore attribution
    /// through the same decision boundary both listeners use, without a
    /// separate identity-refresh call.
    #[tokio::test]
    async fn test_gate_refresh_arms_attribution_after_reconnect() {
        let relay_keys = nostr::Keys::generate();
        let relay_hex = relay_keys.public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();

        // Construct against an unreachable relay: no identity yet.
        let unreachable = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: "http://127.0.0.1:1".into(),
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        };
        let mut gate = InboundAuthorGate::connect(&unreachable, &agent, "test").await;
        assert!(!gate.has_relay_identity());

        let (rest_client, server) = nip11_server(serde_json::json!({ "self": relay_hex })).await;
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let event = relay_signed_workflow_dispatch(&relay_keys, &workflow_owner, &agent);
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner.clone(), true);
        cache.cache_sibling(relay_hex, false);
        let channel_id = Uuid::new_v4();
        let channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "workflow".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );
        let buzz_event = relay::BuzzEvent {
            connection_generation: 1,
            channel_id,
            event,
        };

        let decision = gate
            .evaluate_listener_event(
                &buzz_event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &cache,
                &channel_info,
                &rest_client,
            )
            .await;
        assert_eq!(
            decision.effective_author, workflow_owner,
            "a reconnect refresh must restore delegated workflow attribution"
        );
        assert!(decision.allowed);
        server.abort();
    }

    #[test]
    fn refresh_needed_until_generation_completes() {
        use super::inbound_author_gate::refresh_needed;
        assert!(refresh_needed(None, 0));
        assert!(refresh_needed(None, 1));
        assert!(!refresh_needed(Some(0), 0));
        assert!(refresh_needed(Some(0), 1));
        assert!(!refresh_needed(Some(1), 1));
        assert!(!refresh_needed(Some(1), 0));
        assert!(refresh_needed(Some(1), 2));
    }

    #[tokio::test]
    async fn test_generation_zero_retries_failed_startup_identity() {
        let relay_keys = nostr::Keys::generate();
        let relay_hex = relay_keys.public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        // Both startup probes fail; HTTP then recovers without a WS reconnect.
        let (rest_client, server) = nip11_scripted_server(std::collections::VecDeque::from([
            Err(()),
            Err(()),
            Ok(serde_json::json!({ "self": relay_hex.clone() })),
        ]))
        .await;
        let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "startup").await;
        assert!(!gate.has_relay_identity());
        let channel_id = Uuid::new_v4();
        let owner_cache = OwnerCache::new(Some(workflow_owner.clone()));
        owner_cache.cache_sibling(relay_hex.clone(), false);
        let channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "workflow".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );
        let event = relay::BuzzEvent {
            connection_generation: 0,
            channel_id,
            event: relay_signed_workflow_dispatch(&relay_keys, &workflow_owner, &agent),
        };
        let decision = gate
            .evaluate_listener_event(
                &event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &owner_cache,
                &channel_info,
                &rest_client,
            )
            .await;
        server.abort();
        assert!(
            decision.allowed,
            "a generation-0 workflow wake must recover after the startup NIP-11 failure"
        );
        assert_eq!(decision.effective_author, workflow_owner);
    }

    #[tokio::test]
    async fn test_authoritative_startup_result_completes_generation_zero() {
        let relay_keys = nostr::Keys::generate();
        let next_relay_keys = nostr::Keys::generate();
        let relay_hex = relay_keys.public_key().to_hex();
        let next_relay_hex = next_relay_keys.public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let owner_cache = OwnerCache::new(Some(workflow_owner.clone()));
        owner_cache.cache_sibling(relay_hex.clone(), false);
        owner_cache.cache_sibling(next_relay_hex.clone(), false);
        for identity in [Some(relay_hex.clone()), None] {
            let document = match &identity {
                Some(key) => serde_json::json!({ "self": key }),
                None => serde_json::json!({ "name": "relay without stable identity" }),
            };
            let mut responses = std::collections::VecDeque::from([Ok(document.clone())]);
            if identity.is_none() {
                // A missing `self` probes /info as well as the root.
                responses.push_back(Ok(document));
            }
            responses.push_back(Ok(serde_json::json!({ "self": next_relay_hex.clone() })));
            let (rest_client, server) = nip11_scripted_server(responses).await;
            let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "startup").await;
            assert_eq!(gate.relay_identity_for_test(), identity.as_deref());
            let channel_id = Uuid::new_v4();
            let channel_info = pool::ChannelInfoResolver::new(
                HashMap::from([(
                    channel_id,
                    relay::ChannelInfo {
                        name: "workflow".into(),
                        channel_type: "stream".into(),
                        description: None,
                    },
                )]),
                rest_client.clone(),
            );
            let mut event = relay::BuzzEvent {
                connection_generation: 0,
                channel_id,
                event: relay_signed_workflow_dispatch(&relay_keys, &workflow_owner, &agent),
            };
            for _ in 0..2 {
                let decision = gate
                    .evaluate_listener_event(
                        &event,
                        &RespondTo::OwnerOnly,
                        &HashSet::new(),
                        &owner_cache,
                        &channel_info,
                        &rest_client,
                    )
                    .await;
                assert_eq!(decision.allowed, identity.is_some());
                assert_eq!(
                    gate.relay_identity_for_test(),
                    identity.as_deref(),
                    "an authoritative startup response must not be fetched again at generation 0"
                );
            }
            event.connection_generation = 1;
            event.event = relay_signed_workflow_dispatch(&next_relay_keys, &workflow_owner, &agent);
            let decision = gate
                .evaluate_listener_event(
                    &event,
                    &RespondTo::OwnerOnly,
                    &HashSet::new(),
                    &owner_cache,
                    &channel_info,
                    &rest_client,
                )
                .await;
            assert!(decision.allowed);
            assert_eq!(decision.effective_author, workflow_owner);
            assert_eq!(
                gate.relay_identity_for_test(),
                Some(next_relay_hex.as_str()),
                "a later connection must still refresh after authoritative startup"
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn test_generation_refresh_retries_after_nip11_failure() {
        let old_relay = nostr::Keys::generate();
        let new_relay = nostr::Keys::generate();
        let old_relay_hex = old_relay.public_key().to_hex();
        let new_relay_hex = new_relay.public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let channel_id = uuid::Uuid::new_v4();
        let (rest_client, server) = nip11_scripted_server(std::collections::VecDeque::from([
            Ok(serde_json::json!({ "self": old_relay_hex.clone() })),
            Err(()),
            Err(()),
            Ok(serde_json::json!({ "self": new_relay_hex.clone() })),
        ]))
        .await;
        let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "test").await;
        let owner_cache = OwnerCache::new(Some(workflow_owner.clone()));
        owner_cache.cache_sibling(old_relay_hex.clone(), false);
        owner_cache.cache_sibling(new_relay_hex.clone(), false);
        let channel_info = pool::ChannelInfoResolver::new(
            std::collections::HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "test".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );

        assert_eq!(gate.relay_identity_for_test(), Some(old_relay_hex.as_str()));

        let new_event = relay::BuzzEvent {
            connection_generation: 2,
            channel_id,
            event: relay_signed_workflow_dispatch(&new_relay, &workflow_owner, &agent),
        };
        let first_new = gate
            .evaluate_listener_event(
                &new_event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &owner_cache,
                &channel_info,
                &rest_client,
            )
            .await;
        assert_eq!(gate.relay_identity_for_test(), Some(old_relay_hex.as_str()));
        assert!(
            !first_new.allowed,
            "the new signer must remain fail-closed while NIP-11 is unavailable"
        );

        let recovered = gate
            .evaluate_listener_event(
                &new_event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &owner_cache,
                &channel_info,
                &rest_client,
            )
            .await;
        assert_eq!(gate.relay_identity_for_test(), Some(new_relay_hex.as_str()));
        assert_eq!(recovered.effective_author, workflow_owner);
        assert!(
            recovered.allowed,
            "a later event on the same connection must use the refreshed relay key"
        );

        let stale_old_event = relay::BuzzEvent {
            connection_generation: 2,
            channel_id,
            event: relay_signed_workflow_dispatch(&old_relay, &workflow_owner, &agent),
        };
        let stale = gate
            .evaluate_listener_event(
                &stale_old_event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                &owner_cache,
                &channel_info,
                &rest_client,
            )
            .await;
        assert!(!stale.allowed, "the rotated-away relay key must be evicted");

        server.abort();
    }

    #[tokio::test]
    async fn test_combined_gate_accepts_explicit_trusted_workflow_target_only() {
        let relay = nostr::Keys::generate();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let event =
            nostr::EventBuilder::new(nostr::Kind::Custom(KIND_STREAM_MESSAGE as u16), "dispatch")
                .tags([
                    nostr::Tag::parse(["buzz:workflow", "true"]).expect("workflow marker"),
                    nostr::Tag::parse(["buzz:workflow-owner", workflow_owner.as_str()])
                        .expect("workflow owner tag"),
                    nostr::Tag::parse(["buzz:workflow-mention", agent.as_str()])
                        .expect("workflow mention tag"),
                    nostr::Tag::parse(["p", agent.as_str()]).expect("recipient tag"),
                ])
                .sign_with_keys(&relay)
                .expect("signed workflow event");
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner.clone(), true);

        let (gate, rest_client, server) =
            connected_gate(&relay.public_key().to_hex(), &agent).await;
        let decision = gate
            .evaluate_for_test(
                &event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                false,
                &cache,
                &rest_client,
            )
            .await;
        assert_eq!(decision.effective_author, workflow_owner);
        assert!(
            decision.allowed,
            "a verified workflow owner for an explicitly targeted agent must flow through the existing sibling policy"
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_combined_gate_rejects_owner_p_tag_without_explicit_workflow_target() {
        let relay = nostr::Keys::generate();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let agent = workflow_owner.clone();
        let event =
            nostr::EventBuilder::new(nostr::Kind::Custom(KIND_STREAM_MESSAGE as u16), "dispatch")
                .tags([
                    nostr::Tag::parse(["buzz:workflow", "true"]).expect("workflow marker"),
                    nostr::Tag::parse(["buzz:workflow-owner", workflow_owner.as_str()])
                        .expect("workflow owner tag"),
                    nostr::Tag::parse(["p", agent.as_str()]).expect("legacy owner p tag"),
                ])
                .sign_with_keys(&relay)
                .expect("signed workflow event");
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner, true);
        cache.cache_sibling(relay.public_key().to_hex(), false);

        let (gate, rest_client, server) =
            connected_gate(&relay.public_key().to_hex(), &agent).await;
        let decision = gate
            .evaluate_for_test(
                &event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                false,
                &cache,
                &rest_client,
            )
            .await;
        server.abort();
        assert_eq!(decision.effective_author, relay.public_key().to_hex());
        assert!(
            !decision.allowed,
            "the legacy owner p tag alone must not wake an agent-owned workflow"
        );
    }

    #[tokio::test]
    async fn test_combined_gate_rejects_forged_workflow_attribution() {
        let relay = nostr::Keys::generate();
        let attacker = nostr::Keys::generate();
        let workflow_owner = nostr::Keys::generate().public_key().to_hex();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let event =
            nostr::EventBuilder::new(nostr::Kind::Custom(KIND_STREAM_MESSAGE as u16), "dispatch")
                .tags([
                    nostr::Tag::parse(["buzz:workflow", "true"]).expect("workflow marker"),
                    nostr::Tag::parse(["buzz:workflow-owner", workflow_owner.as_str()])
                        .expect("workflow owner tag"),
                    nostr::Tag::parse(["buzz:workflow-mention", agent.as_str()])
                        .expect("workflow mention tag"),
                    nostr::Tag::parse(["p", agent.as_str()]).expect("recipient tag"),
                ])
                .sign_with_keys(&attacker)
                .expect("signed forged event");
        let cache = cache_with_sibling();
        cache.cache_sibling(workflow_owner, true);
        cache.cache_sibling(attacker.public_key().to_hex(), false);

        let (gate, rest_client, server) =
            connected_gate(&relay.public_key().to_hex(), &agent).await;
        let decision = gate
            .evaluate_for_test(
                &event,
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                false,
                &cache,
                &rest_client,
            )
            .await;
        server.abort();
        assert_eq!(decision.effective_author, attacker.public_key().to_hex());
        assert!(
            !decision.allowed,
            "an attacker-signed workflow event must not borrow trusted owner authority"
        );
    }

    #[tokio::test]
    async fn test_allowlist_accepts_sibling_not_in_allowlist() {
        let cache = cache_with_sibling();
        let allowlist = HashSet::from([EXTERNAL.to_string()]);
        assert!(
            inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                SIBLING,
                false,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "a same-owner sibling must fire a turn under Allowlist even when not listed"
        );
    }

    #[tokio::test]
    async fn test_allowlist_accepts_explicit_external_pubkey() {
        let cache = cache_with_sibling();
        let allowlist = HashSet::from([EXTERNAL.to_string()]);
        assert!(
            inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                EXTERNAL,
                false,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "an explicitly allowlisted external pubkey must still be accepted"
        );
    }

    #[tokio::test]
    async fn test_allowlist_rejects_non_sibling_not_in_allowlist() {
        let cache = cache_with_sibling();
        let allowlist = HashSet::from([EXTERNAL.to_string()]);
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                STRANGER,
                false,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "a non-sibling absent from the allowlist must be dropped"
        );
    }

    #[tokio::test]
    async fn test_allowlist_accepts_owner() {
        let cache = cache_with_sibling();
        let allowlist = HashSet::new();
        assert!(
            inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                OWNER,
                false,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "the owner must always be accepted under Allowlist"
        );
    }

    // The default `respond-to` is OwnerOnly. Under steering, "an ineligible
    // author must NOT steer" is enforced *here* — author_allowed drops the
    // event before it reaches the mode gate — not in the gate itself. These
    // pin that invariant against the default mode.
    #[tokio::test]
    async fn test_owner_only_rejects_stranger_so_no_steer() {
        let cache = cache_with_sibling();
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::OwnerOnly,
                &HashSet::new(),
                STRANGER,
                false,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "under the default OwnerOnly, a stranger must be dropped — so it can never reach the mode gate to steer"
        );
    }

    #[tokio::test]
    async fn strict_owner_rejects_siblings_strangers_and_missing_owner() {
        let cache = cache_with_sibling();
        for is_dm in [false, true] {
            for author in [OWNER, SIBLING, STRANGER] {
                assert_eq!(
                    inbound_author_gate::test_author_allowed(
                        &RespondTo::Owner,
                        &HashSet::new(),
                        author,
                        is_dm,
                        &cache,
                        &dummy_rest_client(),
                    )
                    .await,
                    author == OWNER,
                );
            }
            assert!(
                !inbound_author_gate::test_author_allowed(
                    &RespondTo::Owner,
                    &HashSet::new(),
                    OWNER,
                    is_dm,
                    &OwnerCache::new(None),
                    &dummy_rest_client(),
                )
                .await
            );
        }
    }

    #[tokio::test]
    async fn test_owner_only_admits_owner_and_sibling_to_steer() {
        let cache = cache_with_sibling();
        for (who, label) in [(OWNER, "owner"), (SIBLING, "sibling")] {
            assert!(
                inbound_author_gate::test_author_allowed(
                    &RespondTo::OwnerOnly,
                    &HashSet::new(),
                    who,
                    false,
                    &cache,
                    &dummy_rest_client()
                )
                .await,
                "under default OwnerOnly, the {label} must be admitted so steering can fire"
            );
        }
    }

    // ── DM hardening ──────────────────────────────────────────────────────
    //
    // In a DM, clients auto-p-tag every participant, and an agent can be
    // asked to open a DM with a third party. The gate must therefore ignore
    // the allowlist and `anyone` mode inside DMs: only owner + verified
    // siblings fire turns.

    #[tokio::test]
    async fn test_dm_rejects_allowlisted_external_pubkey() {
        let cache = cache_with_sibling();
        let allowlist = HashSet::from([EXTERNAL.to_string()]);
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                EXTERNAL,
                true,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "an allowlisted external pubkey must NOT fire a turn inside a DM"
        );
    }

    #[tokio::test]
    async fn test_dm_rejects_stranger_under_anyone() {
        let cache = cache_with_sibling();
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::Anyone,
                &HashSet::new(),
                STRANGER,
                true,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "respond_to=anyone must still drop non-owner authors inside a DM"
        );
    }

    #[tokio::test]
    async fn test_dm_admits_owner_and_sibling_in_every_responding_mode() {
        let cache = cache_with_sibling();
        for mode in [
            RespondTo::OwnerOnly,
            RespondTo::Allowlist,
            RespondTo::Anyone,
        ] {
            for (who, label) in [(OWNER, "owner"), (SIBLING, "sibling")] {
                assert!(
                    inbound_author_gate::test_author_allowed(
                        &mode,
                        &HashSet::new(),
                        who,
                        true,
                        &cache,
                        &dummy_rest_client()
                    )
                    .await,
                    "in a DM under {mode}, the {label} must still be admitted"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_dm_nobody_rejects_even_owner() {
        let cache = cache_with_sibling();
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::Nobody,
                &HashSet::new(),
                OWNER,
                true,
                &cache,
                &dummy_rest_client()
            )
            .await,
            "respond_to=nobody must drop everything, DMs included"
        );
    }

    // ── sibling verdict caching ───────────────────────────────────────────
    //
    // A sibling lookup that failed because the relay was unreachable is
    // Indeterminate: it fails closed for that one event but must NOT be
    // cached, or a single relay blip makes this agent silently ignore a
    // same-owner sibling until the process restarts.

    /// Serve one JSON body for every request on a loopback port, as the
    /// `/query` endpoint the sibling check consults.
    async fn sibling_query_server(
        body: serde_json::Value,
    ) -> (relay::RestClient, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sibling query server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0; 8192];
                let _ = socket.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        };
        (rest, server)
    }

    #[tokio::test]
    async fn test_sibling_indeterminate_relay_failure_is_not_cached() {
        let owner = nostr::Keys::generate().public_key().to_hex();
        let author = nostr::Keys::generate().public_key().to_hex();
        let cache = OwnerCache::new(Some(owner));
        assert!(
            !is_owner_or_sibling(&author, &cache, &dummy_rest_client()).await,
            "an unverifiable author must fail closed for this event"
        );
        assert_eq!(
            cache.proven_verdict(&author),
            None,
            "a relay failure must not be cached as a permanent non-sibling verdict"
        );
    }

    #[tokio::test]
    async fn test_sibling_absent_profile_is_indeterminate_and_throttled() {
        let owner = nostr::Keys::generate().public_key().to_hex();
        let author = nostr::Keys::generate().public_key().to_hex();
        let cache = OwnerCache::new(Some(owner));
        let (rest, server) = sibling_query_server(serde_json::json!([])).await;
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(
            cache.proven_verdict(&author),
            None,
            "a missing kind:0 is not a verdict — the profile may not exist or replicate yet"
        );
        assert_eq!(
            cache.sibling_state(&author),
            SiblingCacheState::Throttled,
            "a missing profile is retried under the bounded backoff, not per event"
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_sibling_profile_without_matching_tag_is_cached_negative() {
        let owner = nostr::Keys::generate().public_key().to_hex();
        let author = nostr::Keys::generate().public_key().to_hex();
        let cache = OwnerCache::new(Some(owner));
        let (rest, server) = sibling_query_server(serde_json::json!([{ "tags": [] }])).await;
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(
            cache.proven_verdict(&author),
            Some(false),
            "a fetched profile with no verifying owner attestation is definitive"
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_sibling_valid_auth_tag_is_verified_and_cached() {
        let owner_keys = nostr::Keys::generate();
        let agent_keys = nostr::Keys::generate();
        let author = agent_keys.public_key().to_hex();
        let tag_json =
            buzz_sdk::nip_oa::compute_auth_tag(&owner_keys, &agent_keys.public_key(), "")
                .expect("compute auth tag");
        let tag: serde_json::Value = serde_json::from_str(&tag_json).expect("tag json");
        let profile = serde_json::json!([{ "tags": [tag] }]);
        let cache = OwnerCache::new(Some(owner_keys.public_key().to_hex()));
        let (rest, server) = sibling_query_server(profile).await;
        assert!(
            is_owner_or_sibling(&author, &cache, &rest).await,
            "a kind:0 carrying a valid owner attestation must verify as a sibling"
        );
        assert_eq!(cache.proven_verdict(&author), Some(true));
        server.abort();
    }

    /// A `/query` stand-in that counts requests and answers HTTP 500 (a
    /// non-retriable status, so the harness sees an immediate error rather
    /// than the 2s timeout) until `healthy` is flipped, after which it answers
    /// `200 [{"tags":[]}]` — a fetched profile with no owner attestation, i.e.
    /// a definitive `NotSibling`.
    async fn flaky_sibling_query_server() -> (
        relay::RestClient,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind flaky sibling query server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let healthy = std::sync::Arc::new(AtomicBool::new(false));
        let (server_requests, server_healthy) = (requests.clone(), healthy.clone());
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0; 8192];
                let _ = socket.read(&mut request).await;
                server_requests.fetch_add(1, Ordering::SeqCst);
                let response = if server_healthy.load(Ordering::SeqCst) {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n[{\"tags\":[]}]".to_string()
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        };
        (rest, requests, healthy, server)
    }

    #[tokio::test]
    async fn test_sibling_indeterminate_retry_is_throttled_then_recovers() {
        use std::sync::atomic::Ordering;

        let owner = nostr::Keys::generate().public_key().to_hex();
        let author = nostr::Keys::generate().public_key().to_hex();
        let cache = OwnerCache::with_retry_backoff(
            Some(owner),
            Duration::from_millis(80),
            Duration::from_millis(400),
        );
        let (rest, requests, healthy, server) = flaky_sibling_query_server().await;

        // First contact during the outage: one relay call, denied, not proven.
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(cache.proven_verdict(&author), None);
        assert_eq!(cache.sibling_state(&author), SiblingCacheState::Throttled);

        // A burst of further events inside the retry deadline must be denied
        // WITHOUT another inline relay round-trip — this is what keeps a
        // chatty sibling from stalling the inbound loop during an outage.
        for _ in 0..5 {
            assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "events inside the retry deadline must not re-query the relay"
        );

        // Once the deadline passes the lookup is retried (still failing).
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "deadline expiry re-arms the lookup"
        );
        assert_eq!(cache.sibling_state(&author), SiblingCacheState::Throttled);

        // Relay recovers: after the (now doubled) deadline the retry lands a
        // proven verdict, which is cached and ends the throttling entirely.
        healthy.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert_eq!(
            cache.proven_verdict(&author),
            Some(false),
            "a relay-confirmed verdict replaces the retry deadline"
        );
        assert!(!is_owner_or_sibling(&author, &cache, &rest).await);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            3,
            "a proven verdict is served from cache with no further relay calls"
        );
        server.abort();
    }

    #[test]
    fn test_sibling_indeterminate_backoff_doubles_to_cap() {
        let cache = OwnerCache::with_retry_backoff(
            Some("00".into()),
            Duration::from_secs(5),
            Duration::from_secs(12),
        );
        let observed: Vec<u64> = (0..5)
            .map(|_| cache.note_indeterminate("author").as_secs())
            .collect();
        assert_eq!(
            observed,
            vec![5, 10, 12, 12, 12],
            "consecutive indeterminate lookups back off exponentially up to the cap"
        );
        assert_eq!(cache.sibling_state("author"), SiblingCacheState::Throttled);
        // A proven verdict clears the backoff state.
        cache.cache_sibling("author".into(), true);
        assert_eq!(
            cache.sibling_state("author"),
            SiblingCacheState::Proven(true)
        );
        assert_eq!(
            cache.note_indeterminate("fresh").as_secs(),
            5,
            "backoff is tracked per author"
        );
    }

    /// A cache whose retry deadlines expire almost immediately, filled to the
    /// eviction threshold with proven verdicts for `authors`.
    fn saturated_cache_with_proven(authors: &[String]) -> OwnerCache {
        let cache = OwnerCache::with_retry_backoff(
            Some("00".into()),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        for author in authors {
            cache.cache_sibling(author.clone(), true);
        }
        cache
    }

    #[test]
    fn test_sibling_cache_replacing_an_author_at_capacity_keeps_the_rest() {
        let authors: Vec<String> = (0..OwnerCache::SIBLING_CACHE_CAP)
            .map(|i| format!("author-{i}"))
            .collect();
        let cache = saturated_cache_with_proven(&authors);
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);

        // Re-arming one author's retry deadline at capacity — first arming,
        // then re-arming after it expired — replaces that entry only.
        cache.note_indeterminate(&authors[0]);
        std::thread::sleep(Duration::from_millis(5));
        cache.note_indeterminate(&authors[0]);

        assert_eq!(
            cache.len(),
            OwnerCache::SIBLING_CACHE_CAP,
            "replacing an existing author must not evict anything"
        );
        for author in &authors[1..] {
            assert_eq!(
                cache.sibling_state(author),
                SiblingCacheState::Proven(true),
                "re-arming {} at capacity must keep {author}'s proven verdict",
                authors[0]
            );
        }
    }

    #[test]
    fn test_sibling_cache_new_author_at_capacity_evicts_expired_deadlines_first() {
        let proven: Vec<String> = (1..OwnerCache::SIBLING_CACHE_CAP)
            .map(|i| format!("proven-{i}"))
            .collect();
        let cache = saturated_cache_with_proven(&proven);
        cache.note_indeterminate("expired");
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);
        std::thread::sleep(Duration::from_millis(5));

        // A new author at capacity displaces the one expired deadline, nothing else.
        cache.cache_sibling("newcomer".into(), false);
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);
        assert_eq!(
            cache.sibling_state("newcomer"),
            SiblingCacheState::Proven(false)
        );
        for author in &proven {
            assert_eq!(
                cache.sibling_state(author),
                SiblingCacheState::Proven(true),
                "an expired deadline must be evicted before any proven verdict"
            );
        }

        // With no expired deadlines left, one more new author evicts exactly
        // one entry — never the whole map.
        cache.cache_sibling("newcomer-2".into(), false);
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);
        assert_eq!(
            cache.sibling_state("newcomer-2"),
            SiblingCacheState::Proven(false)
        );
        let retained = proven
            .iter()
            .chain(std::iter::once(&"newcomer".to_string()))
            .filter(|author| cache.sibling_state(author) != SiblingCacheState::Unknown)
            .count();
        assert_eq!(
            retained,
            OwnerCache::SIBLING_CACHE_CAP - 1,
            "a full cache evicts a single entry for a new author"
        );
    }

    #[test]
    fn test_sibling_cache_evicts_one_expired_record_and_keeps_other_backoff_tiers() {
        let cache = OwnerCache::with_retry_backoff(
            Some("00".into()),
            Duration::from_millis(1),
            Duration::from_millis(64),
        );
        // "old" expires first at the base tier; "tiered" has failed three
        // times and climbed to a 4ms deadline.
        assert_eq!(cache.note_indeterminate("old").as_millis(), 1);
        for _ in 0..3 {
            cache.note_indeterminate("tiered");
        }
        let proven: Vec<String> = (2..OwnerCache::SIBLING_CACHE_CAP)
            .map(|i| format!("proven-{i}"))
            .collect();
        for author in &proven {
            cache.cache_sibling(author.clone(), true);
        }
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);
        std::thread::sleep(Duration::from_millis(10)); // both deadlines expired

        // The newcomer takes exactly one slot: the longest-expired record.
        cache.cache_sibling("newcomer".into(), false);
        assert_eq!(cache.len(), OwnerCache::SIBLING_CACHE_CAP);
        for author in &proven {
            assert_eq!(cache.sibling_state(author), SiblingCacheState::Proven(true));
        }
        assert_eq!(
            cache.note_indeterminate("tiered").as_millis(),
            8,
            "the surviving expired record must keep its backoff tier (3 failures → 8ms next)"
        );
        assert_eq!(
            cache.note_indeterminate("old").as_millis(),
            1,
            "only the longest-expired record was evicted, so it restarts at the base tier"
        );
    }

    // ── is_dm_channel resolution ──────────────────────────────────────────

    fn resolver(startup: HashMap<Uuid, relay::ChannelInfo>) -> pool::ChannelInfoResolver {
        pool::ChannelInfoResolver::new(startup, dummy_rest_client())
    }

    #[tokio::test]
    async fn test_is_dm_channel_uses_definitive_startup_metadata() {
        let dm_id = Uuid::new_v4();
        let stream_id = Uuid::new_v4();
        let startup = HashMap::from([
            (
                dm_id,
                relay::ChannelInfo {
                    name: "dm".into(),
                    channel_type: "dm".into(),
                    description: None,
                },
            ),
            (
                stream_id,
                relay::ChannelInfo {
                    name: "stream".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            ),
        ]);
        let resolver = resolver(startup);
        assert!(is_dm_channel(dm_id, &resolver).await);
        assert!(!is_dm_channel(stream_id, &resolver).await);
    }

    #[tokio::test]
    async fn test_is_dm_channel_fails_closed_for_unknown_startup_metadata() {
        let id = Uuid::new_v4();
        let startup = HashMap::from([(
            id,
            relay::ChannelInfo {
                name: "unknown".into(),
                channel_type: "unknown".into(),
                description: None,
            },
        )]);
        assert!(
            is_dm_channel(id, &resolver(startup)).await,
            "missing startup metadata must not be trusted as a stream"
        );
    }

    async fn lazy_resolver_with_response(
        response: serde_json::Value,
    ) -> (
        pool::ChannelInfoResolver,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test HTTP server");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let server_requests = requests.clone();
        let body = response.to_string();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0; 8192];
                let _ = socket.read(&mut request).await;
                server_requests.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        };
        (
            pool::ChannelInfoResolver::new(HashMap::new(), rest),
            requests,
            server,
        )
    }

    #[tokio::test]
    async fn test_is_dm_channel_lazy_resolves_declared_dm_and_caches_it() {
        use std::sync::atomic::Ordering;

        let id = Uuid::new_v4();
        let response = serde_json::json!([{
            "tags": [["d", id.to_string()], ["name", "DM"], ["t", "dm"]]
        }]);
        let (resolver, requests, server) = lazy_resolver_with_response(response).await;

        assert!(is_dm_channel(id, &resolver).await);
        assert!(is_dm_channel(id, &resolver).await);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "author-gate DM classification resolves and caches channel metadata only"
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_discovery_without_metadata_stays_fail_closed_at_author_gate() {
        let id = Uuid::new_v4();
        let discovered = relay::merge_discovered_channels(vec![id], &serde_json::json!([]));
        let channel_info = resolver(discovered);
        let owner_cache = cache_with_sibling();
        let allowlist = HashSet::from([EXTERNAL.to_string()]);

        let is_dm = is_dm_channel(id, &channel_info).await;
        assert!(is_dm, "unknown startup metadata must fail closed as DM");
        assert!(
            !inbound_author_gate::test_author_allowed(
                &RespondTo::Allowlist,
                &allowlist,
                EXTERNAL,
                is_dm,
                &owner_cache,
                &dummy_rest_client(),
            )
            .await,
            "an external author must not pass when startup discovery omitted metadata"
        );
    }

    #[tokio::test]
    async fn test_is_dm_channel_fails_closed_when_lazy_resolution_fails() {
        assert!(
            is_dm_channel(Uuid::new_v4(), &resolver(HashMap::new())).await,
            "an unresolvable channel type must be treated as a DM"
        );
    }
}

#[cfg(test)]
mod observer_snapshot_race_tests {
    use super::*;
    use nostr::Keys;

    fn emit_marker(observer: &observer::ObserverHandle, marker: &str) {
        observer.emit(
            "test_event",
            None,
            &observer::context_for(None, None, None),
            serde_json::json!({ "marker": marker }),
        );
    }

    /// An event emitted between `subscribe()` and `snapshot()` lands in BOTH
    /// the snapshot and the live receiver; the seq high-water dedupe must
    /// deliver it exactly once — and never lose events on either side of it.
    #[tokio::test(start_paused = true)]
    async fn overlap_between_subscribe_and_snapshot_publishes_exactly_once() {
        let observer = observer::ObserverHandle::in_process();
        let agent_keys = Keys::generate();
        let owner_keys = Keys::generate();
        let (publisher, mut published_rx) = RelayEventPublisher::test_pair();

        // Before the publisher starts: replay-buffer only.
        emit_marker(&observer, "before");
        // The race window: emitted after subscribe() but before snapshot(),
        // so it is present in the snapshot AND queued on the receiver.
        let rx = observer.subscribe();
        emit_marker(&observer, "overlap");
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.len(), 2, "overlap event must be in the snapshot");
        // After the snapshot: live receiver only.
        emit_marker(&observer, "after");
        // Close the broadcast channel so the run loop drains and exits.
        drop(observer);

        run_relay_observer_publisher(
            snapshot,
            rx,
            publisher,
            agent_keys.clone(),
            agent_keys.public_key().to_hex(),
            owner_keys.public_key(),
            None,
        )
        .await;

        // The run loop has exited, dropping the publisher; drain the forwarded
        // events until the channel closes (deterministic — no try_recv race
        // with the test_pair forwarding task). With per-tick batching the three
        // events arrive inside batch envelopes (or unwrapped when a drain held
        // exactly one event); unwrap both shapes.
        let mut markers = Vec::new();
        while let Some(event) = published_rx.recv().await {
            let payload: serde_json::Value =
                decrypt_observer_payload(&owner_keys, &event).expect("decrypt published frame");
            match payload["payload"]["events"].as_array() {
                Some(inner) => markers.extend(
                    inner
                        .iter()
                        .map(|e| e["payload"]["marker"].as_str().unwrap().to_string()),
                ),
                None => markers.push(payload["payload"]["marker"].as_str().unwrap().to_string()),
            }
        }
        assert_eq!(
            markers,
            ["before", "overlap", "after"],
            "each event must be published exactly once, in order"
        );
    }
}

#[cfg(test)]
mod observer_publish_queue_tests {
    use super::*;

    fn event(seq: u64, kind: &str, channel: Option<&str>) -> observer::ObserverEvent {
        observer::ObserverEvent {
            seq,
            timestamp: format!("2026-04-29T04:00:{:02}Z", seq.min(59)),
            kind: kind.to_string(),
            agent_index: Some(0),
            channel_id: channel.map(ToOwned::to_owned),
            session_id: Some("session-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            started_at: None,
            payload: serde_json::json!({ "seq": seq }),
        }
    }

    fn queue_of(events: Vec<observer::ObserverEvent>) -> ObserverPublishQueue {
        let mut queue = ObserverPublishQueue::default();
        for event in events {
            queue.ingest(event);
        }
        queue
    }

    /// Collect every frame the queue will produce, one publish slot at a time.
    fn drain_frames(queue: &mut ObserverPublishQueue) -> Vec<observer::ObserverEvent> {
        let mut frames = Vec::new();
        while !queue.is_empty() {
            frames.push(queue.next_frame().expect("queue not empty"));
        }
        frames
    }

    /// Inner seqs of a frame, whether it is an envelope or an unwrapped
    /// singleton.
    fn frame_seqs(frame: &observer::ObserverEvent) -> Vec<u64> {
        match frame.payload.get("events").and_then(|v| v.as_array()) {
            Some(inner) => inner.iter().map(|e| e["seq"].as_u64().unwrap()).collect(),
            None => vec![frame.seq],
        }
    }

    /// Retained bytes computed by WALKING the entries, independently of the
    /// queue's own accumulator. Cap regressions must assert on this, not on
    /// `total_pending_bytes()` — asserting the counter against itself passed
    /// while the process retained ~2x the budget (Sami/Max round 3: each
    /// pending coalescer entry holds the first chunk's text twice, in the
    /// serialized skeleton AND the extracted `text` copy).
    fn walked_retained_bytes(queue: &ObserverPublishQueue) -> usize {
        let fifo: usize = queue
            .events
            .iter()
            .map(|(_, _, event)| serialized_len(event))
            .sum();
        let coalescer: usize = queue
            .coalescer
            .pending
            .iter()
            .map(|pending| serialized_len(&pending.event) + pending.text.len())
            .sum();
        fifo + coalescer
    }

    /// The walker above is itself an instrument, and every cap test asks it
    /// only for `<= CAP` — a blinded walker (missing an arm, or returning 0)
    /// would satisfy all of them while hiding exactly the 2x overshoot it was
    /// added to catch (Sami round 5, M17-M20). Pin it two-sided: it must SEE
    /// the double retention, and it must agree with the accumulator EXACTLY
    /// while both stores are non-empty — neither may drift.
    #[test]
    fn walked_retained_bytes_agrees_with_the_accumulator_exactly() {
        fn chunk(seq: u64, message_id: &str, text: &str) -> observer::ObserverEvent {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": message_id,
                        "content": { "type": "text", "text": text },
                    },
                },
            });
            e
        }

        let text = "w".repeat(7_000);
        let mut queue = ObserverPublishQueue::default();
        // One pending chunk: its text lives in the serialized skeleton AND
        // the extracted copy, so a walker blind to either arm reads short.
        queue.ingest(chunk(1, "message-a", &text));
        assert!(
            walked_retained_bytes(&queue) >= 2 * text.len(),
            "the walker must SEE the first chunk's text twice \
             (skeleton + extracted copy), got {}",
            walked_retained_bytes(&queue)
        );

        // Populate BOTH stores: the non-chunk event flushes message-a into
        // the FIFO and queues itself; fresh pending keys (plus a same-key
        // append) rebuild the coalescer side.
        queue.ingest(event(2, "tool_call", Some("chan-a")));
        queue.ingest(chunk(3, "message-b", &text));
        queue.ingest(chunk(4, "message-b", &text));
        queue.ingest(chunk(5, "message-c", &text));
        assert!(
            !queue.events.is_empty() && !queue.coalescer.pending.is_empty(),
            "both arms must be non-empty for the agreement check to bind"
        );
        assert_eq!(
            queue.total_pending_bytes(),
            walked_retained_bytes(&queue),
            "accumulator and entry-walk must agree exactly: neither may drift"
        );
    }

    /// Two or more pending events for one channel ship as a single batch
    /// envelope whose payload carries every inner event in arrival order.
    #[test]
    fn multiple_events_ship_as_one_envelope_in_order() {
        let mut queue = queue_of(vec![
            event(1, "turn_started", Some("chan-a")),
            event(2, "acp_read", Some("chan-a")),
            event(3, "acp_write", Some("chan-a")),
        ]);

        let frame = queue.next_frame().expect("one frame");
        assert!(queue.is_empty(), "one channel, one publish slot");
        assert_eq!(frame.kind, OBSERVER_BATCH_KIND);
        assert_eq!(frame.seq, 3, "envelope mirrors the last inner event");
        assert_eq!(frame_seqs(&frame), [1, 2, 3], "arrival order preserved");
        let inner = frame.payload["events"].as_array().expect("events array");
        assert_eq!(inner[1]["kind"], "acp_read", "inner events keep their kind");
    }

    /// A single pending event is published unwrapped — no envelope, so
    /// consumers that predate batching still understand quiet periods.
    #[test]
    fn a_single_event_stays_unwrapped() {
        let mut queue = queue_of(vec![event(7, "turn_started", Some("chan-a"))]);
        let frame = queue.next_frame().expect("one frame");
        assert!(queue.is_empty());
        assert_eq!(frame.kind, "turn_started");
        assert_eq!(frame.seq, 7);
    }

    /// An empty queue yields no frame — a tick with nothing pending must not
    /// publish anything.
    #[test]
    fn empty_queue_yields_no_frame() {
        let mut queue = ObserverPublishQueue::default();
        assert!(queue.next_frame().is_none());
        assert!(queue.is_empty());
    }

    /// Frames never mix channels, and each channel's events keep their FIFO
    /// order. Gathering is QUEUE-WIDE: the front event's channel collects its
    /// events from anywhere in the queue (that is what keeps the drain rate
    /// in bytes per slot under interleaving), so cross-channel frame order
    /// MAY differ from arrival order — but a null-channel event is a barrier
    /// nothing gathers across.
    #[test]
    fn frames_never_mix_channels_and_gather_queue_wide() {
        let mut queue = queue_of(vec![
            event(1, "acp_read", Some("chan-a")),
            event(2, "acp_write", Some("chan-a")),
            event(3, "acp_read", Some("chan-b")),
            event(4, "acp_read", Some("chan-a")),
            event(5, "acp_read", None),
        ]);

        let frames = drain_frames(&mut queue);
        assert_eq!(
            frames.len(),
            3,
            "gathered: [1,2,4]@a, [3]@b, [5]@None — one frame each"
        );
        for frame in &frames {
            let channels: HashSet<Option<String>> = match frame.payload.get("events") {
                Some(serde_json::Value::Array(inner)) => inner
                    .iter()
                    .map(|e| e["channelId"].as_str().map(ToOwned::to_owned))
                    .collect(),
                _ => std::iter::once(frame.channel_id.clone()).collect(),
            };
            assert_eq!(channels.len(), 1, "a frame never mixes channels");
        }
        assert_eq!(
            frame_seqs(&frames[0]),
            [1, 2, 4],
            "chan-a gathers queue-wide, FIFO within the channel"
        );
        assert_eq!(frames[0].channel_id.as_deref(), Some("chan-a"));
        assert_eq!(frames[1].kind, "acp_read", "singleton stays unwrapped");
        assert_eq!(frames[1].channel_id.as_deref(), Some("chan-b"));
        assert_eq!(frames[2].channel_id, None);
    }

    /// A NULL-channel event is a barrier: channel events queued BEHIND it
    /// must not gather into a frame ahead of it, so causally-global events
    /// (`agent_panic`-class) keep their exact order against every channel.
    /// The null event itself ships only its contiguous front run.
    #[test]
    fn null_channel_events_are_gather_barriers() {
        let mut queue = queue_of(vec![
            event(1, "acp_read", Some("chan-a")),
            event(2, "acp_read", Some("chan-b")),
            event(3, "agent_panic", None),
            event(4, "acp_write", Some("chan-a")),
        ]);

        let frames = drain_frames(&mut queue);
        let published: Vec<Vec<u64>> = frames.iter().map(frame_seqs).collect();
        assert_eq!(
            published,
            [vec![1], vec![2], vec![3], vec![4]],
            "seq 4 must not gather past the null barrier into frame 1"
        );
    }

    /// The drain-rate regression Sami measured: with two channels strictly
    /// alternating, a front-run packer degrades to ONE event per slot
    /// (~275 B/s regardless of the 64KB frame budget). Queue-wide gathering
    /// must drain an interleaved backlog in ~ceil(events / per-frame-fit)
    /// slots per channel, not one slot per event.
    #[test]
    fn interleaved_channels_drain_at_bytes_per_slot_not_events_per_slot() {
        let mut events = Vec::new();
        for i in 0..100u64 {
            events.push(event(2 * i + 1, "acp_read", Some("chan-a")));
            events.push(event(2 * i + 2, "acp_read", Some("chan-b")));
        }
        let mut queue = queue_of(events);

        let frames = drain_frames(&mut queue);
        assert!(
            frames.len() <= 4,
            "200 tiny alternating events must gather into a few full frames, \
             got {} (front-run packing would need 200 slots)",
            frames.len()
        );
        for frame in &frames {
            assert!(serialized_len(frame) <= OBSERVER_MAX_PLAINTEXT_LEN);
        }
        // Within each channel, FIFO order survives the gather.
        let mut seqs_a = Vec::new();
        let mut seqs_b = Vec::new();
        for frame in &frames {
            match frame.channel_id.as_deref() {
                Some("chan-a") => seqs_a.extend(frame_seqs(frame)),
                Some("chan-b") => seqs_b.extend(frame_seqs(frame)),
                other => panic!("unexpected channel {other:?}"),
            }
        }
        assert!(seqs_a.windows(2).all(|w| w[0] < w[1]), "chan-a FIFO");
        assert!(seqs_b.windows(2).all(|w| w[0] < w[1]), "chan-b FIFO");
        assert_eq!(seqs_a.len() + seqs_b.len(), 200, "nothing lost");
    }

    /// A same-channel backlog that cannot fit one 64KB frame splits across
    /// SUCCESSIVE publish slots — never multiple frames from one slot — with
    /// every frame under the cap and no event lost or reordered.
    #[test]
    fn oversized_backlogs_split_across_publish_slots_under_the_cap() {
        let big_text = "x".repeat(30_000);
        let mut queue = queue_of(
            (1..=6)
                .map(|seq| {
                    let mut e = event(seq, "acp_read", Some("chan-a"));
                    e.payload = serde_json::json!({ "seq": seq, "text": big_text });
                    e
                })
                .collect(),
        );

        let frames = drain_frames(&mut queue);
        assert!(
            frames.len() > 1,
            "six 30KB events cannot fit one 64KB frame"
        );
        let mut seen = Vec::new();
        for frame in &frames {
            assert!(
                serialized_len(frame) <= OBSERVER_MAX_PLAINTEXT_LEN,
                "every emitted frame must fit the plaintext cap"
            );
            seen.extend(frame_seqs(frame));
        }
        assert_eq!(
            seen,
            [1, 2, 3, 4, 5, 6],
            "no event lost or reordered by splitting"
        );
    }

    /// The queue preserves the coalescer's ordering rule: a non-chunk event
    /// force-flushes pending chunk text ahead of itself, so merged chunks can
    /// never leapfrog a tool call that arrived after them.
    #[test]
    fn non_chunk_events_flush_pending_chunks_ahead_of_themselves() {
        fn chunk(seq: u64, text: &str) -> observer::ObserverEvent {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({
                "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "m1",
                    "content": { "text": text },
                }}
            });
            e
        }

        let mut queue = ObserverPublishQueue::default();
        queue.ingest(chunk(1, "hello "));
        queue.ingest(chunk(2, "world"));
        queue.ingest(event(3, "tool_call", Some("chan-a")));

        let frame = queue.next_frame().expect("one frame");
        assert!(queue.is_empty());
        let inner = frame.payload["events"].as_array().expect("batch of 2");
        assert_eq!(inner.len(), 2, "two chunks coalesce into one event");
        assert_eq!(
            inner[0]["payload"]["params"]["update"]["content"]["text"], "hello world",
            "chunk text merged before the tool call"
        );
        assert_eq!(inner[1]["kind"], "tool_call");
        assert!(inner[0]["seq"].as_u64() < inner[1]["seq"].as_u64());
    }

    /// Chunks still pending inside the coalescer (no non-chunk flushed them)
    /// are picked up by the publish slot itself, not stranded.
    #[test]
    fn a_publish_slot_flushes_pending_coalesced_chunks() {
        let mut e = event(1, "acp_read", Some("chan-a"));
        e.payload = serde_json::json!({
            "params": { "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "m1",
                "content": { "text": "buffered" },
            }}
        });
        let mut queue = ObserverPublishQueue::default();
        queue.ingest(e);
        assert!(!queue.is_empty(), "pending chunk counts as queued work");

        let frame = queue.next_frame().expect("chunk must ship");
        assert!(queue.is_empty());
        assert_eq!(
            frame.payload["params"]["update"]["content"]["text"],
            "buffered"
        );
    }

    /// Sami's ceiling assertion: when sustained input outruns the one-frame
    /// drain budget for longer than the queue's byte budget, the OLDEST events
    /// drop with accounting — never silently — and everything that survives
    /// publishes in order with nothing else lost.
    #[test]
    fn over_budget_floods_drop_oldest_with_accounting() {
        let big_text = "y".repeat(10_000);
        let total = 500usize; // ~5MB of ~10KB events > 4MiB budget
        let mut queue = ObserverPublishQueue::default();
        for seq in 1..=total as u64 {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({ "seq": seq, "text": big_text });
            queue.ingest(e);
        }

        assert!(
            queue.dropped_events > 0,
            "a 5MB backlog must overflow the 4MiB budget"
        );
        assert!(
            walked_retained_bytes(&queue) <= OBSERVER_PENDING_QUEUE_MAX_BYTES,
            "eviction must restore the byte budget (entry-walked), got {}",
            walked_retained_bytes(&queue)
        );

        let frames = drain_frames(&mut queue);
        let published: Vec<u64> = frames.iter().flat_map(frame_seqs).collect();
        let expected: Vec<u64> = (queue.dropped_events + 1..=total as u64).collect();
        assert_eq!(
            published, expected,
            "exactly the oldest `dropped_events` events are missing; the rest \
             publish in order"
        );
        assert_eq!(
            published.len() as u64 + queue.dropped_events,
            total as u64,
            "accounting: published + dropped == ingested"
        );
    }

    /// Max's coalescer-bypass regression: a flood of chunks with DISTINCT
    /// messageIds never flushes on its own, so every chunk sits in the
    /// coalescer's pending buffer. TRUE retained bytes — walked from the
    /// entries, never the queue's own accumulator — MUST respect the byte
    /// budget with event-level drop accounting. Pre-fix this retained ~25MB
    /// against the 4 MiB cap with `pending_bytes == 0` and zero drops; the
    /// round-3 refinement (Sami/Max) caught the accumulator itself reading
    /// under cap while true retention was 1.99x over.
    #[test]
    fn distinct_key_chunk_floods_are_bounded_by_the_byte_budget() {
        let big_text = "z".repeat(50_000);
        let total = 500u64; // ~25MB pending chunk text vs a 4MiB budget
        let mut queue = ObserverPublishQueue::default();
        for seq in 1..=total {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": format!("message-{seq}"),
                        "content": { "type": "text", "text": big_text },
                    },
                },
            });
            queue.ingest(e);
        }

        let walked = walked_retained_bytes(&queue);
        assert!(
            walked <= OBSERVER_PENDING_QUEUE_MAX_BYTES,
            "TRUE retained bytes (walked from entries) must respect the cap, \
             got {walked}"
        );
        assert!(
            queue.total_pending_bytes() >= walked,
            "the accumulator must never under-count true retention \
             (accumulator {} < walked {walked})",
            queue.total_pending_bytes()
        );
        assert!(
            queue.dropped_events > 0,
            "a ~25MB distinct-key chunk flood must record drops"
        );
        // Event-level accounting: everything that survives publishes, and
        // survivors + dropped == ingested.
        let frames = drain_frames(&mut queue);
        let survived: u64 = frames.iter().map(|f| frame_seqs(f).len() as u64).sum();
        assert_eq!(
            survived + queue.dropped_events,
            total,
            "accounting: published + dropped == ingested"
        );
        // The survivors are the NEWEST events (drop-oldest).
        let last_frame_seqs = frame_seqs(frames.last().expect("frames"));
        assert_eq!(*last_frame_seqs.last().expect("seqs"), total);
    }

    /// Max's merged-chunk accounting regression: one coalescer entry can
    /// represent MANY generated observer events (same-messageId chunks merge
    /// in place), so evicting it must charge every merged source event to
    /// `dropped_events`, not 1 per retained entry. Pre-fix, evicting an entry
    /// that merged 50 chunks recorded `dropped_events == 1` and 49 generated
    /// events vanished from the accounting.
    #[test]
    fn evicting_a_merged_chunk_entry_accounts_every_source_event() {
        fn chunk(seq: u64, message_id: &str, text: &str) -> observer::ObserverEvent {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": message_id,
                        "content": { "type": "text", "text": text },
                    },
                },
            });
            e
        }

        let mut queue = ObserverPublishQueue::default();
        // 50 × 1KB chunks under ONE messageId merge into a single pending
        // coalescer entry — the oldest item anywhere in the queue.
        let merged_text = "m".repeat(1_000);
        let merged_sources = 50u64;
        for seq in 1..=merged_sources {
            queue.ingest(chunk(seq, "message-merged", &merged_text));
        }
        // Flood with distinct-key 50KB chunks until the byte budget evicts
        // the oldest entries — the merged entry goes first.
        let flood_text = "f".repeat(50_000);
        let flood = 100u64;
        for seq in 1..=flood {
            queue.ingest(chunk(
                merged_sources + seq,
                &format!("message-{seq}"),
                &flood_text,
            ));
        }

        assert!(
            walked_retained_bytes(&queue) <= OBSERVER_PENDING_QUEUE_MAX_BYTES,
            "eviction must restore the byte budget (entry-walked), got {}",
            walked_retained_bytes(&queue)
        );
        let frames = drain_frames(&mut queue);
        assert!(
            !frames
                .iter()
                .flat_map(frame_seqs)
                .any(|seq| seq <= merged_sources),
            "the merged entry (globally oldest) must have been evicted"
        );
        // Every survivor is an unmerged distinct-key chunk (1 source each),
        // so source-event accounting must close exactly: the merged entry's
        // eviction charges all 50 sources.
        let survived: u64 = frames.iter().map(|f| frame_seqs(f).len() as u64).sum();
        assert_eq!(
            survived + queue.dropped_events,
            merged_sources + flood,
            "accounting: published sources + dropped sources == ingested"
        );
    }

    /// Sami's M13 / Max's forced-flush probe: the OTHER eviction arm. A
    /// merged entry FLUSHED into the publish FIFO (by a non-chunk event) must
    /// still charge every absorbed source on eviction — the FIFO stores the
    /// per-entry count precisely so the ledger survives flush. The
    /// coalescer-side regression above never exercises this arm; mutating the
    /// FIFO eviction to `dropped += 1` survived all 687 tests until this one.
    #[test]
    fn evicting_a_flushed_merged_entry_from_the_fifo_accounts_every_source_event() {
        fn chunk(seq: u64, message_id: &str, text: &str) -> observer::ObserverEvent {
            let mut e = event(seq, "acp_read", Some("chan-a"));
            e.payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": message_id,
                        "content": { "type": "text", "text": text },
                    },
                },
            });
            e
        }

        let mut queue = ObserverPublishQueue::default();
        // 50 × 1KB chunks merge under one messageId in the coalescer…
        let merged_text = "m".repeat(1_000);
        let merged_sources = 50u64;
        for seq in 1..=merged_sources {
            queue.ingest(chunk(seq, "message-merged", &merged_text));
        }
        // …then a non-chunk event force-flushes the merged entry into the
        // publish FIFO. From here eviction happens on the FIFO arm.
        queue.ingest(event(merged_sources + 1, "tool_call", Some("chan-a")));
        assert!(
            queue.coalescer.pending.is_empty(),
            "the non-chunk event must have flushed the merged entry"
        );
        assert_eq!(
            queue.events.front().expect("flushed entry queued").1,
            merged_sources,
            "the FIFO front must carry the merged source count"
        );

        // Distinct-key flood forces byte-budget eviction of the FIFO front.
        let flood_text = "f".repeat(50_000);
        let flood = 100u64;
        for seq in 1..=flood {
            queue.ingest(chunk(
                merged_sources + 1 + seq,
                &format!("message-{seq}"),
                &flood_text,
            ));
        }

        assert!(
            walked_retained_bytes(&queue) <= OBSERVER_PENDING_QUEUE_MAX_BYTES,
            "eviction must restore the byte budget (entry-walked), got {}",
            walked_retained_bytes(&queue)
        );
        let frames = drain_frames(&mut queue);
        assert!(
            !frames
                .iter()
                .flat_map(frame_seqs)
                .any(|seq| seq <= merged_sources),
            "the flushed merged entry (globally oldest) must have been evicted"
        );
        // Ledger in source units: survivors are unmerged (1 source each), the
        // evicted merged FIFO entry must charge all 50 sources.
        let survived: u64 = frames.iter().map(|f| frame_seqs(f).len() as u64).sum();
        let ingested = merged_sources + 1 + flood;
        assert_eq!(
            survived + queue.dropped_events,
            ingested,
            "accounting: published sources + dropped sources == ingested"
        );
    }

    /// Under the byte budget the queue is lossless: every ingested event
    /// publishes exactly once.
    #[test]
    fn under_budget_backlogs_are_lossless() {
        let mut queue = queue_of(
            (1..=200)
                .map(|seq| event(seq, "acp_read", Some("chan-a")))
                .collect(),
        );
        let frames = drain_frames(&mut queue);
        let published: Vec<u64> = frames.iter().flat_map(frame_seqs).collect();
        assert_eq!(published, (1..=200).collect::<Vec<u64>>());
        assert_eq!(queue.dropped_events, 0);
    }

    #[test]
    fn incremental_batch_envelope_size_matches_exact_json_serialization() {
        let mut cases = Vec::new();
        // Mix of None/Some fields, started_at present/absent, unicode & JSON-escaped payloads.
        cases.push(observer::ObserverEvent {
            seq: 1,
            timestamp: "2026-04-29T04:00:01Z".into(),
            kind: "acp_read".into(),
            agent_index: Some(0),
            channel_id: Some("chan-a".into()),
            session_id: Some("sess-1".into()),
            turn_id: Some("turn-1".into()),
            started_at: None,
            payload: serde_json::json!({ "text": "hello \"world\"\nline2\t🚀" }),
        });
        cases.push(observer::ObserverEvent {
            seq: 987_654_321,
            timestamp: "2026-04-29T04:00:59.123456Z".into(),
            kind: "turn_liveness".into(),
            agent_index: None,
            channel_id: Some("chan-a".into()),
            session_id: None,
            turn_id: None,
            started_at: Some("2026-04-29T04:00:00Z".into()),
            payload: serde_json::json!({ "nested": [1, true, null, { "k": "v\\slash" }] }),
        });
        cases.push(observer::ObserverEvent {
            seq: 42,
            timestamp: "2026-04-29T04:00:42Z".into(),
            kind: "acp_write".into(),
            agent_index: Some(12),
            channel_id: Some("chan-a".into()),
            session_id: Some("sess-2".into()),
            turn_id: Some("turn-2".into()),
            started_at: Some("2026-04-29T04:00:10Z".into()),
            payload: serde_json::json!({}),
        });

        let mut picked_inner_bytes = 0usize;
        for count in 1..=cases.len() {
            let slice = &cases[..count];
            let last = slice.last().unwrap();
            let event_bytes = serialized_len(last);
            picked_inner_bytes = if count == 1 {
                event_bytes
            } else {
                picked_inner_bytes + 1 + event_bytes
            };
            let predicted = batch_envelope_overhead(last) + picked_inner_bytes;
            let actual = serde_json::to_string(&batch_envelope(slice))
                .expect("serialize batch envelope")
                .len();
            assert_eq!(
                predicted, actual,
                "incremental batch byte count diverged at count={count}"
            );
        }

        for n in [0usize, 1, 9, 10, 99, 100, 999, 1000, 65_535, 1_048_576] {
            assert_eq!(elision_marker_len(n), elision_marker(n).len());
        }
    }
}

#[cfg(test)]
mod observer_publish_cadence_tests {
    use super::*;
    use nostr::Keys;

    /// Let every spawned task (publisher loop, test_pair forwarder) run to
    /// quiescence WITHOUT advancing paused time. `yield_now` keeps this task
    /// runnable, so tokio's auto-advance never fires here — time only moves
    /// when the test says so.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    fn recv_all(rx: &mut tokio::sync::mpsc::Receiver<nostr::Event>) -> Vec<nostr::Event> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        out
    }

    fn count_inner(owner: &Keys, event: &nostr::Event) -> usize {
        let payload: serde_json::Value =
            decrypt_observer_payload(owner, event).expect("decrypt frame");
        match payload["payload"]["events"].as_array() {
            Some(inner) => inner.len(),
            None => 1,
        }
    }

    fn emit_on(observer: &observer::ObserverHandle, channel: Option<uuid::Uuid>, marker: &str) {
        observer.emit(
            "test_event",
            None,
            &observer::context_for(channel, None, None),
            serde_json::json!({ "marker": marker }),
        );
    }

    /// THE regression Max demanded: with a backlog needing multiple frames
    /// (two channels — a frame never mixes channels, so the backlog takes two
    /// publish slots), no frame publishes before its tick. Startup publishes
    /// NOTHING at t=0 (Sami's Finding 1: a full replay buffer must not burst
    /// on reconnect), frame 1 arrives at +1s, frame 2 no earlier than +2s.
    #[tokio::test(start_paused = true)]
    async fn one_frame_per_second_and_no_startup_burst() {
        let observer = observer::ObserverHandle::in_process();
        let agent_keys = Keys::generate();
        let owner_keys = Keys::generate();
        let (publisher, mut published_rx) = RelayEventPublisher::test_pair();

        // Interleave channels so the backlog cannot fit one frame: each run
        // boundary forces a new publish slot.
        let chan_a = uuid::Uuid::new_v4();
        let chan_b = uuid::Uuid::new_v4();
        emit_on(&observer, Some(chan_a), "a1");
        emit_on(&observer, Some(chan_b), "b1");
        emit_on(&observer, Some(chan_a), "a2");

        let rx = observer.subscribe();
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.len(), 3, "all three preloaded in the snapshot");

        let task = tokio::spawn(run_relay_observer_publisher(
            snapshot,
            rx,
            publisher,
            agent_keys.clone(),
            agent_keys.public_key().to_hex(),
            owner_keys.public_key(),
            None,
        ));

        // t=0: nothing may publish, no matter how full the snapshot was.
        settle().await;
        assert_eq!(
            recv_all(&mut published_rx).len(),
            0,
            "startup must not burst at t=0"
        );

        // t=0.999s: still nothing.
        tokio::time::advance(Duration::from_millis(999)).await;
        settle().await;
        assert_eq!(
            recv_all(&mut published_rx).len(),
            0,
            "no frame may publish before the first tick"
        );

        // t=1s: exactly ONE frame — chan-a gathered queue-wide, so a1 AND a2
        // ride the first slot together.
        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        let frames = recv_all(&mut published_rx);
        assert_eq!(frames.len(), 1, "tick 1 publishes exactly one frame");
        assert_eq!(count_inner(&owner_keys, &frames[0]), 2, "a1 + a2 gathered");

        // t=1.5s: between ticks, nothing.
        tokio::time::advance(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(
            recv_all(&mut published_rx).len(),
            0,
            "frame 2 must wait for tick 2"
        );

        // t=2s: the chan-b frame drains on its own tick.
        tokio::time::advance(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(recv_all(&mut published_rx).len(), 1, "tick 2: one frame");

        // Backlog drained; a quiet tick publishes nothing.
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(recv_all(&mut published_rx).len(), 0, "quiet tick is quiet");

        task.abort();
    }

    /// Shutdown is NOT a burst bypass: when the producer closes with a
    /// backlog, the remaining frames still publish one per tick, and the loop
    /// exits only after the queue is empty — paced, lossless, in order.
    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_is_paced_and_lossless() {
        let observer = observer::ObserverHandle::in_process();
        let agent_keys = Keys::generate();
        let owner_keys = Keys::generate();
        let (publisher, mut published_rx) = RelayEventPublisher::test_pair();

        let chan_a = uuid::Uuid::new_v4();
        let chan_b = uuid::Uuid::new_v4();
        emit_on(&observer, Some(chan_a), "a1");
        emit_on(&observer, Some(chan_b), "b1");
        emit_on(&observer, Some(chan_a), "a2");

        let rx = observer.subscribe();
        let snapshot = observer.snapshot();
        let task = tokio::spawn(run_relay_observer_publisher(
            snapshot,
            rx,
            publisher,
            agent_keys.clone(),
            agent_keys.public_key().to_hex(),
            owner_keys.public_key(),
            None,
        ));

        let task = tokio::spawn(async move {
            drain_observer_publisher(Some(task), Some(&observer)).await;
        });

        settle().await;
        assert_eq!(
            recv_all(&mut published_rx).len(),
            0,
            "shutdown drain must not burst at t=0"
        );

        let mut markers = Vec::new();
        for tick in 1..=2 {
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            let frames = recv_all(&mut published_rx);
            assert_eq!(frames.len(), 1, "shutdown tick {tick}: exactly one frame");
            let payload: serde_json::Value =
                decrypt_observer_payload(&owner_keys, &frames[0]).expect("decrypt");
            match payload["payload"]["events"].as_array() {
                Some(inner) => markers.extend(
                    inner
                        .iter()
                        .map(|e| e["payload"]["marker"].as_str().unwrap().to_string()),
                ),
                None => markers.push(payload["payload"]["marker"].as_str().unwrap().to_string()),
            }
        }
        // Gather-packing: chan-a (a1+a2) ships tick 1, chan-b tick 2.
        assert_eq!(markers, ["a1", "a2", "b1"], "paced drain loses nothing");

        // Queue empty + closed: the loop must have exited on its own.
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert!(task.is_finished(), "publisher exits after paced drain");
    }

    /// Pins `MissedTickBehavior::Skip` (Sami's M6 mutant): when the publisher
    /// misses ticks — relay backpressure can stall the tick arm past several
    /// deadlines, since `publish_event` awaits a bounded mpsc — the interval
    /// must fire ONE catch-up tick and realign, not fire once per missed
    /// deadline. With `Burst`, a 10s stall against a multi-frame backlog
    /// would replay all 10 missed ticks back-to-back: an unpaced burst that
    /// bypasses exactly what the pacer exists to prevent.
    #[tokio::test(start_paused = true)]
    async fn missed_ticks_skip_instead_of_bursting() {
        let observer = observer::ObserverHandle::in_process();
        let agent_keys = Keys::generate();
        let owner_keys = Keys::generate();
        let (publisher, mut published_rx) = RelayEventPublisher::test_pair();

        // Three channels => three frames pending (a frame never mixes
        // channels), so a bursting interval would have work for every
        // spurious catch-up tick.
        for chan in 0..3 {
            emit_on(&observer, Some(uuid::Uuid::new_v4()), &format!("c{chan}"));
        }
        let rx = observer.subscribe();
        let snapshot = observer.snapshot();

        let task = tokio::spawn(run_relay_observer_publisher(
            snapshot,
            rx,
            publisher,
            agent_keys.clone(),
            agent_keys.public_key().to_hex(),
            owner_keys.public_key(),
            None,
        ));
        settle().await;

        // Jump 10 seconds in ONE advance — the loop was never polled in
        // between, exactly like a stall across 10 deadlines.
        tokio::time::advance(Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(
            recv_all(&mut published_rx).len(),
            1,
            "Skip: one catch-up frame after a stall — Burst would publish \
             one per missed deadline"
        );

        // The interval realigned: the remaining backlog stays paced.
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(recv_all(&mut published_rx).len(), 1, "paced after realign");

        task.abort();
    }
}

#[cfg(test)]
mod observer_chunk_coalescer_tests {
    use super::*;

    fn chunk_event(
        seq: u64,
        update_type: &str,
        message_id: &str,
        text: &str,
    ) -> observer::ObserverEvent {
        observer::ObserverEvent {
            seq,
            timestamp: format!("2026-04-29T04:00:0{seq}Z"),
            kind: "acp_read".to_string(),
            agent_index: Some(0),
            channel_id: Some("channel-1".to_string()),
            session_id: Some("session-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            started_at: None,
            payload: serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "session-1",
                    "update": {
                        "sessionUpdate": update_type,
                        "messageId": message_id,
                        "content": {
                            "type": "text",
                            "text": text,
                        },
                    },
                },
            }),
        }
    }

    fn non_chunk_event(seq: u64) -> observer::ObserverEvent {
        observer::ObserverEvent {
            seq,
            timestamp: format!("2026-04-29T04:00:0{seq}Z"),
            kind: "turn_started".to_string(),
            agent_index: Some(0),
            channel_id: Some("channel-1".to_string()),
            session_id: Some("session-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            started_at: None,
            payload: serde_json::json!({ "type": "turn_started" }),
        }
    }

    fn chunk_text(event: &observer::ObserverEvent) -> &str {
        event.payload["params"]["update"]["content"]["text"]
            .as_str()
            .expect("chunk text")
    }

    #[test]
    fn coalesces_chunks_until_non_chunk_event() {
        let mut coalescer = ObserverChunkCoalescer::default();

        assert!(coalescer
            .ingest(chunk_event(1, "agent_message_chunk", "message-1", "hello "))
            .is_empty());
        assert!(coalescer
            .ingest(chunk_event(2, "agent_message_chunk", "message-1", "world"))
            .is_empty());

        let events = coalescer.ingest(non_chunk_event(3));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].1.seq, 2);
        assert_eq!(chunk_text(&events[0].1), "hello world");
        assert_eq!(
            events[0].0, 2,
            "a merged entry reports every source chunk it absorbed"
        );
        assert_eq!(events[1].1.kind, "turn_started");
        assert_eq!(events[1].0, 1);
    }

    #[test]
    fn keeps_independent_chunk_streams_separate() {
        let mut coalescer = ObserverChunkCoalescer::default();

        assert!(coalescer
            .ingest(chunk_event(1, "agent_message_chunk", "message-1", "answer"))
            .is_empty());
        assert!(coalescer
            .ingest(chunk_event(
                2,
                "agent_thought_chunk",
                "thought-1",
                "thinking"
            ))
            .is_empty());

        let events = coalescer.flush();
        assert_eq!(events.len(), 2);
        assert_eq!(chunk_text(&events[0].1), "answer");
        assert_eq!(chunk_text(&events[1].1), "thinking");
    }
}

#[cfg(test)]
mod build_mcp_servers_tests {
    use super::*;
    use std::sync::Mutex;

    /// Env-var-touching tests must run serially — env vars are process-global.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(super) fn test_config() -> Config {
        Config {
            keys: nostr::Keys::generate(),
            relay_url: "ws://localhost:3000".into(),
            agent_command: "goose".into(),
            agent_args: vec!["acp".into()],
            mcp_command: "test-mcp-server".into(),
            idle_timeout_secs: config::DEFAULT_IDLE_TIMEOUT_SECS,
            max_turn_duration_secs: config::DEFAULT_MAX_TURN_DURATION_SECS,
            agents: 1,
            heartbeat_interval_secs: 0,
            turn_liveness_secs: 10,
            heartbeat_prompt: None,
            system_prompt: None,
            team_instructions: None,
            initial_message: None,
            subscribe_mode: config::SubscribeMode::All,
            dedup_mode: config::DedupMode::Queue,
            session_policy: scope::SessionPolicy::Channel,
            multiple_event_handling: config::MultipleEventHandling::Queue,
            ignore_self: true,
            kinds_override: None,
            channels_override: None,
            no_mention_filter: false,
            config_path: std::path::PathBuf::from("./buzz-acp.toml"),
            context_message_limit: 12,
            max_turns_per_session: 0,
            presence_enabled: true,
            typing_enabled: true,
            memory_enabled: false,
            shared_memory_enabled: false,
            model: None,
            effort_level: None,
            session_title: None,
            permission_mode: config::PermissionMode::BypassPermissions,
            respond_to: config::RespondTo::Anyone,
            respond_to_allowlist: std::collections::HashSet::new(),
            allowed_respond_to: vec![],
            persona_env_vars: vec![],
            has_generated_codex_config: false,
            relay_observer: false,
            activity_log: false,
            bound_session: None,
            sharing_manager: None,
            deny_list_manager: None,
            siblings_without_deny_list: false,
            deny_only: false,
            checkpoint_on_stop: false,
            checkpoint_after_turn_secs: 0,
            exit_after_inactivity_secs: 0,
            lazy_pool: false,
            idle_pool_sleep_secs: 0,
            replay_floor_unix: None,
            replay_floor_max_age_secs: 15 * 60,
            account_continuation: false,
            agent_owner: None,
            no_base_prompt: false,
            base_prompt_content: None,
            swarm_context: None,
        }
    }

    /// Restores the runner's saved variables and clears fixture ones on drop,
    /// so a panic mid-install cannot leave the process environment altered.
    struct EnvRestore {
        saved: Vec<(std::ffi::OsString, std::ffi::OsString)>,
        fixture: Vec<String>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for name in &self.fixture {
                std::env::remove_var(name);
            }
            for (name, value) in &self.saved {
                std::env::set_var(name, value);
            }
        }
    }

    /// Run `GitEnvironment::install` with `vars` set and the runner's own
    /// `GIT_CONFIG*` / `BUZZ_GIT_IDENTITY` hidden, so an agent session's
    /// inherited identity cannot leak into the result. Caller holds `ENV_LOCK`.
    fn install_git_with_env(
        config: &Config,
        vars: &[(String, String)],
    ) -> anyhow::Result<git::GitEnvironment> {
        let restore = EnvRestore {
            saved: std::env::vars_os()
                .filter(|(name, _)| {
                    name.to_str().is_some_and(|name| {
                        name.starts_with("GIT_CONFIG") || name == "BUZZ_GIT_IDENTITY"
                    })
                })
                .collect(),
            fixture: vars.iter().map(|(name, _)| name.clone()).collect(),
        };
        for (name, _) in &restore.saved {
            std::env::remove_var(name);
        }
        for (name, value) in vars {
            std::env::set_var(name, value);
        }
        git::GitEnvironment::install(
            &config.keys,
            &config.relay_url,
            &std::env::current_exe().unwrap(),
        )
    }

    #[test]
    fn invalid_git_identity_mode_fails_install() {
        let _guard = ENV_LOCK.lock().unwrap();
        let err = install_git_with_env(
            &test_config(),
            &[("BUZZ_GIT_IDENTITY".into(), "human".into())],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("BUZZ_GIT_IDENTITY"), "{err}");
    }

    #[test]
    fn user_mode_mcp_block_drops_inherited_identity_and_signing() {
        let _guard = ENV_LOCK.lock().unwrap();
        let inherited = [
            ("user.name", "Inherited Agent"),
            ("USER.EMAIL", "inherited@example.invalid"),
            ("user.signingKey", "inherited-key"),
            ("GPG.Format", "openpgp"),
            ("GPG.x509.PROGRAM", "inherited-signer"),
            ("commit.gpgsign", "true"),
            ("TAG.GPGSIGN", "true"),
            ("Include.Path", "/tmp/identity.inc"),
            ("INCLUDEIF.gitdir:/.PATH", "/tmp/identity.inc"),
            ("Author.Name", "Inherited Author"),
            ("Author.Email", "author@example.invalid"),
            ("COMMITTER.name", "Inherited Committer"),
            ("committer.EMAIL", "committer@example.invalid"),
            ("gpg.X509.program", "distinct-subsection"),
            ("core.abbrev", "12"),
        ];
        let mut vars = vec![
            ("BUZZ_GIT_IDENTITY".into(), "user".into()),
            ("GIT_CONFIG_COUNT".into(), inherited.len().to_string()),
        ];
        for (i, (key, value)) in inherited.iter().enumerate() {
            vars.push((format!("GIT_CONFIG_KEY_{i}"), key.to_string()));
            vars.push((format!("GIT_CONFIG_VALUE_{i}"), value.to_string()));
        }
        let mut config = test_config();
        let git = install_git_with_env(&config, &vars).unwrap();
        config.persona_env_vars.extend(git.env.iter().cloned());
        let servers = build_mcp_servers(&config);
        let env = &servers[0].env;
        let value_of = |name: &str| {
            env.iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.value.clone())
        };
        let count: usize = value_of("GIT_CONFIG_COUNT").unwrap().parse().unwrap();
        let entries: Vec<(String, String)> = (0..count)
            .map(|i| {
                (
                    value_of(&format!("GIT_CONFIG_KEY_{i}")).unwrap(),
                    value_of(&format!("GIT_CONFIG_VALUE_{i}")).unwrap(),
                )
            })
            .collect();
        for (key, _) in &inherited[..13] {
            assert!(
                !entries.iter().any(|(forwarded, _)| forwarded == key),
                "{key} leaked: {entries:?}"
            );
        }
        for survivor in [
            ("gpg.X509.program", "distinct-subsection"),
            ("core.abbrev", "12"),
        ] {
            assert!(
                entries
                    .iter()
                    .any(|(key, value)| (key.as_str(), value.as_str()) == survivor),
                "{survivor:?} must survive unchanged: {entries:?}"
            );
        }
        for absent in ["user.name", "user.email", "gpg.format", "commit.gpgSign"] {
            assert!(
                !entries.iter().any(|(key, _)| key == absent),
                "user mode must not set {absent}: {entries:?}"
            );
        }
        assert!(
            entries.iter().any(|(key, _)| key == "nostr.keyfile"),
            "{entries:?}"
        );
        assert_eq!(value_of("BUZZ_GIT_IDENTITY").as_deref(), Some("user"));
    }

    #[test]
    fn for_config_replaces_persona_git_identity_with_resolved_mode() {
        let _guard = ENV_LOCK.lock().unwrap();
        let mut config = test_config();
        config
            .persona_env_vars
            .push(("BUZZ_GIT_IDENTITY".into(), "stale".into()));
        let restore = EnvRestore {
            saved: std::env::vars_os()
                .filter(|(name, _)| name == "BUZZ_GIT_IDENTITY")
                .collect(),
            fixture: vec!["BUZZ_GIT_IDENTITY".into()],
        };
        std::env::set_var("BUZZ_GIT_IDENTITY", "user");
        let _git = git::GitEnvironment::for_config(&mut config).unwrap();
        drop(restore);
        let modes: Vec<_> = config
            .persona_env_vars
            .iter()
            .filter(|(name, _)| name == "BUZZ_GIT_IDENTITY")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(modes, ["user"]);
        let servers = build_mcp_servers(&config);
        let forwarded: Vec<_> = servers[0]
            .env
            .iter()
            .filter(|entry| entry.name == "BUZZ_GIT_IDENTITY")
            .map(|entry| entry.value.as_str())
            .collect();
        assert_eq!(forwarded, ["user"]);
    }

    #[test]
    fn deny_only_session_passes_only_buzzs_own_mcp_server() {
        let mut config = test_config();
        config.deny_only = true;
        config.mcp_command = "/usr/local/bin/buzz-dev-mcp".into();
        let servers = build_mcp_servers(&config);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "buzz-dev-mcp");
        for other in ["/usr/local/bin/grafana-mcp", "payments-mcp", "/bin/sh"] {
            config.mcp_command = other.into();
            assert!(
                build_mcp_servers(&config).is_empty(),
                "{other} passed in a deny-only session"
            );
        }
        // A full session keeps its configured server.
        config.deny_only = false;
        assert_eq!(build_mcp_servers(&config).len(), 1);
    }

    #[test]
    fn lific_server_joins_only_a_full_session_with_an_enrolled_config() {
        let mut config = test_config();
        config.mcp_command = "/usr/local/bin/buzz-dev-mcp".into();
        let path = "/home/agent-provider/.config/buzz-agent/lific.json";
        let lookup = |value: &'static str| {
            move |name: &str| (name == LIFIC_CONFIG_ENV).then(|| value.to_string())
        };
        let servers = mcp_servers_with_env(&config, lookup(path));
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[1].name, "lific");
        assert_eq!(servers[1].command, LIFIC_MCP_COMMAND);
        assert_eq!(servers[1].args, ["--config", path]);
        assert!(servers[1].env.is_empty());
        // Without a buzz server the Lific bridge still joins.
        config.mcp_command = String::new();
        assert_eq!(mcp_servers_with_env(&config, lookup(path)).len(), 1);
        for bad in [
            "",
            "lific.json",
            "/tmp/lific.json",
            "/home/agent/.config/buzz-agent/../../../tmp/.config/buzz-agent/lific.json",
        ] {
            assert!(
                mcp_servers_with_env(&config, lookup(bad)).is_empty(),
                "{bad} was accepted"
            );
        }
        // A deny-only session never receives it.
        config.deny_only = true;
        config.mcp_command = "/usr/local/bin/buzz-dev-mcp".into();
        let servers = mcp_servers_with_env(&config, lookup(path));
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "buzz-dev-mcp");
    }

    #[test]
    fn session_new_forwards_complete_git_block_without_duplicate_names() {
        let _guard = ENV_LOCK.lock().unwrap();
        let mut config = test_config();
        let git = install_git_with_env(&config, &[]).unwrap();
        config.persona_env_vars.extend(git.env.iter().cloned());
        let servers = build_mcp_servers(&config);
        let env = &servers[0].env;
        for (name, value) in &git.env {
            let entries: Vec<_> = env.iter().filter(|entry| entry.name == *name).collect();
            assert_eq!(entries.len(), 1, "{name} must appear exactly once");
            assert_eq!(entries[0].value, *value);
        }
        assert!(!env.iter().any(|entry| entry.name == "NOSTR_PRIVATE_KEY"));
        let keyfile = git
            .env
            .windows(2)
            .find(|pair| pair[0].1 == "nostr.keyfile")
            .unwrap()[1]
            .1
            .clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&keyfile).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(std::path::Path::new(&keyfile).exists());
        drop(git);
        assert!(!std::path::Path::new(&keyfile).exists());
    }

    #[test]
    fn listed_harness_variables_reach_the_tool_shell_and_nothing_else() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = test_config();
        let names = [
            "BUZZ_ACP_MCP_FORWARD_ENV",
            "BUZZ_TEST_FORWARD_CLAUDE",
            "BUZZ_TEST_FORWARD_CODEX",
            "BUZZ_TEST_FORWARD_UNLISTED",
        ];
        let saved: Vec<_> = names.iter().map(|n| (*n, std::env::var(n).ok())).collect();
        let shell = |list: Option<&str>| {
            match list {
                Some(list) => std::env::set_var("BUZZ_ACP_MCP_FORWARD_ENV", list),
                None => std::env::remove_var("BUZZ_ACP_MCP_FORWARD_ENV"),
            }
            build_mcp_servers(&config).remove(0).env
        };
        std::env::set_var("BUZZ_TEST_FORWARD_CLAUDE", "synthetic-claude");
        std::env::set_var("BUZZ_TEST_FORWARD_CODEX", "synthetic-codex");
        std::env::set_var("BUZZ_TEST_FORWARD_UNLISTED", "synthetic-unlisted");
        let has = |env: &[EnvVar], name: &str| env.iter().any(|entry| entry.name == name);
        // Default: the shell stays credential-free.
        let env = shell(None);
        assert!(!has(&env, "BUZZ_TEST_FORWARD_CLAUDE") && !has(&env, "BUZZ_TEST_FORWARD_CODEX"));
        // Listed names pass through; unlisted, unset, invalid and the
        // harness's own variables do not.
        let env = shell(Some(
            " BUZZ_TEST_FORWARD_CLAUDE,BUZZ_TEST_FORWARD_CODEX,BUZZ_TEST_FORWARD_UNSET,bad-name,BUZZ_PRIVATE_KEY,BUZZ_TEST_FORWARD_CODEX",
        ));
        let value = |name: &str| {
            env.iter()
                .filter(|entry| entry.name == name)
                .map(|entry| entry.value.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(value("BUZZ_TEST_FORWARD_CLAUDE"), ["synthetic-claude"]);
        assert_eq!(value("BUZZ_TEST_FORWARD_CODEX"), ["synthetic-codex"]);
        assert!(!has(&env, "BUZZ_TEST_FORWARD_UNLISTED") && !has(&env, "BUZZ_TEST_FORWARD_UNSET"));
        assert_eq!(value("BUZZ_PRIVATE_KEY").len(), 1, "never overridden");
        assert_ne!(value("BUZZ_PRIVATE_KEY"), ["synthetic-unlisted"]);
        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn session_new_mcp_server_has_required_fields() {
        let config = test_config();
        let servers = build_mcp_servers(&config);
        assert_eq!(servers.len(), 1);
        let server = &servers[0];
        assert_eq!(server.name, "test-mcp-server");

        let names: Vec<&str> = server.env.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"BUZZ_RELAY_URL"),
            "missing BUZZ_RELAY_URL; got {names:?}"
        );
        assert!(
            names.contains(&"BUZZ_PRIVATE_KEY"),
            "missing BUZZ_PRIVATE_KEY; got {names:?}"
        );
    }

    #[test]
    fn session_new_mcp_server_uses_effective_output_format() {
        let _guard = ENV_LOCK.lock().unwrap();
        let inherited = std::env::var_os("BUZZ_OUTPUT_FORMAT");
        for (operator, persona, expected) in [
            (None, vec![], "agent"),
            (None, vec!["json"], "json"),
            (None, vec!["json", "compact"], "compact"),
            (Some("compact"), vec![], "compact"),
            (Some("json"), vec!["compact"], "json"),
            (Some(""), vec!["json"], ""),
        ] {
            match operator {
                Some(value) => std::env::set_var("BUZZ_OUTPUT_FORMAT", value),
                None => std::env::remove_var("BUZZ_OUTPUT_FORMAT"),
            }
            let mut config = test_config();
            config.persona_env_vars = persona
                .iter()
                .map(|value| ("BUZZ_OUTPUT_FORMAT".into(), (*value).into()))
                .collect();
            let servers = build_mcp_servers(&config);
            match &inherited {
                Some(value) => std::env::set_var("BUZZ_OUTPUT_FORMAT", value),
                None => std::env::remove_var("BUZZ_OUTPUT_FORMAT"),
            }
            let formats: Vec<_> = servers[0]
                .env
                .iter()
                .filter(|entry| entry.name == "BUZZ_OUTPUT_FORMAT")
                .map(|entry| entry.value.as_str())
                .collect();
            assert_eq!(
                formats,
                vec![expected],
                "operator={operator:?}, persona={persona:?}"
            );
        }
    }

    #[test]
    fn session_new_mcp_server_forwards_buzz_auth_tag() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("BUZZ_AUTH_TAG", "test-attestation-tag");
        let config = test_config();
        let servers = build_mcp_servers(&config);
        std::env::remove_var("BUZZ_AUTH_TAG");

        let server = &servers[0];
        let auth_tag_env = server.env.iter().find(|e| e.name == "BUZZ_AUTH_TAG");
        assert!(
            auth_tag_env.is_some(),
            "BUZZ_AUTH_TAG should be forwarded when set"
        );
        assert_eq!(auth_tag_env.unwrap().value, "test-attestation-tag");
    }

    #[test]
    fn session_new_mcp_server_skips_empty_buzz_auth_tag() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("BUZZ_AUTH_TAG", "");
        let config = test_config();
        let servers = build_mcp_servers(&config);
        std::env::remove_var("BUZZ_AUTH_TAG");

        let server = &servers[0];
        let has_auth_tag = server.env.iter().any(|e| e.name == "BUZZ_AUTH_TAG");
        assert!(!has_auth_tag, "empty BUZZ_AUTH_TAG should not be forwarded");
    }

    #[test]
    fn test_display_name_set_is_forwarded_to_mcp_server() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("BUZZ_ACP_DISPLAY_NAME", "Duncan");
        let config = test_config();
        let servers = build_mcp_servers(&config);
        std::env::remove_var("BUZZ_ACP_DISPLAY_NAME");

        let entry = servers[0]
            .env
            .iter()
            .find(|e| e.name == "BUZZ_ACP_DISPLAY_NAME");
        assert_eq!(
            entry.map(|e| e.value.as_str()),
            Some("Duncan"),
            "a set display name should reach the MCP server verbatim"
        );
    }

    #[test]
    fn test_display_name_unset_omits_the_key_entirely() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("BUZZ_ACP_DISPLAY_NAME");
        let config = test_config();
        let servers = build_mcp_servers(&config);

        // Absent, not empty-valued: dev-mcp distinguishes the two and only
        // falls back to the npub when the key is missing or blank.
        assert!(
            !servers[0]
                .env
                .iter()
                .any(|e| e.name == "BUZZ_ACP_DISPLAY_NAME"),
            "unset display name should not add the key"
        );
    }

    #[test]
    fn test_display_name_empty_omits_the_key_entirely() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("BUZZ_ACP_DISPLAY_NAME", "");
        let config = test_config();
        let servers = build_mcp_servers(&config);
        std::env::remove_var("BUZZ_ACP_DISPLAY_NAME");

        assert!(
            !servers[0]
                .env
                .iter()
                .any(|e| e.name == "BUZZ_ACP_DISPLAY_NAME"),
            "empty display name should not be forwarded"
        );
    }

    #[test]
    fn empty_mcp_command_returns_no_servers() {
        let mut config = test_config();
        config.mcp_command = "".into();
        let servers = build_mcp_servers(&config);
        assert!(
            servers.is_empty(),
            "empty mcp_command should produce no MCP servers"
        );
    }

    #[test]
    fn absolute_path_mcp_command_uses_file_stem_as_name() {
        let mut config = test_config();
        config.mcp_command = "/opt/bin/my-mcp-server".into();
        let servers = build_mcp_servers(&config);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "my-mcp-server");
    }

    #[test]
    fn mcp_command_with_no_stem_falls_back_to_mcp() {
        // Path::new("").file_stem() returns None — exercises the unwrap_or("mcp") path.
        let mut config = test_config();
        config.mcp_command = "".into();
        // Empty command returns no servers; test the stem logic directly.
        assert_eq!(
            std::path::Path::new("")
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("mcp"),
            "mcp"
        );

        // Confirm a non-empty command with no stem (e.g. just a dot) also falls back.
        config.mcp_command = ".".into();
        let servers = build_mcp_servers(&config);
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].name, "mcp",
            "Path::new(\".\").file_stem() is None — should fall back to \"mcp\""
        );
    }
}

/// Local admission rules for the normal listener. The relay subscription is
/// derived separately (`config::resolve_channel_filters`); an event must pass
/// both, so each default kind has to be present here too.
fn startup_subscription_rules(config: &Config) -> Result<Vec<SubscriptionRule>> {
    let rules = match config.subscribe_mode {
        SubscribeMode::Mentions => {
            vec![SubscriptionRule {
                name: "mentions".into(),
                channels: filter::ChannelScope::All("all".into()),
                kinds: config
                    .kinds_override
                    .clone()
                    .unwrap_or_else(config::default_mention_kinds),
                require_mention: !config.no_mention_filter,
                filter: None,
                compiled_filter: None,
                consecutive_timeouts: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
                prompt_tag: Some("@mention".into()),
            }]
        }
        SubscribeMode::All => {
            vec![SubscriptionRule {
                name: "all".into(),
                channels: filter::ChannelScope::All("all".into()),
                kinds: config.kinds_override.clone().unwrap_or_default(),
                require_mention: false,
                filter: None,
                compiled_filter: None,
                consecutive_timeouts: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
                prompt_tag: Some("all".into()),
            }]
        }
        SubscribeMode::Config => {
            // load_rules() already warns if the config file has zero rules.
            config::load_rules(&config.config_path)?
        }
    };
    Ok(rules)
}

#[cfg(test)]
mod dispatch_skip_tests {
    use super::*;
    use buzz_sdk::progress::{PROGRESS_TAG, THREAD_CONTROL_TAG};

    /// An owner-signed channel message, optionally carrying a marker tag.
    fn owner_event(owner: &nostr::Keys, agent: &str, marker: Option<&str>) -> nostr::Event {
        let mut tags = vec![nostr::Tag::parse(["p", agent]).expect("p tag")];
        if let Some(name) = marker {
            tags.push(nostr::Tag::parse([name, "1", "working", ""]).expect("marker tag"));
        }
        nostr::EventBuilder::new(nostr::Kind::Custom(KIND_STREAM_MESSAGE as u16), "status")
            .tags(tags)
            .sign_with_keys(owner)
            .expect("signed event")
    }

    /// Through the production listener boundary in `SubscribeMode::All` (and
    /// `Mentions`; the event mentions the agent): an owner's plain message
    /// wakes the agent, but a `buzz-progress` or `buzz-thread-control` event
    /// starts no turn and no setup nudge. Fails when `skips_dispatch` is
    /// removed from either listener.
    #[tokio::test]
    async fn progress_and_thread_control_events_start_no_turn() {
        let owner = nostr::Keys::generate();
        let agent = nostr::Keys::generate().public_key().to_hex();
        let (rest_client, server) = author_gate_tests::nip11_server(serde_json::json!({})).await;
        let channel_id = Uuid::new_v4();
        let channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "team".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            rest_client.clone(),
        );
        let owner_cache = OwnerCache::new(Some(owner.public_key().to_hex()));
        for mode in [SubscribeMode::All, SubscribeMode::Mentions] {
            let mut config = build_mcp_servers_tests::test_config();
            config.subscribe_mode = mode.clone();
            let rules = startup_subscription_rules(&config).expect("rules");
            for marker in [None, Some(PROGRESS_TAG), Some(THREAD_CONTROL_TAG)] {
                let event = relay::BuzzEvent {
                    connection_generation: 0,
                    channel_id,
                    event: owner_event(&owner, &agent, marker),
                };
                let mut gate = InboundAuthorGate::connect(&rest_client, &agent, "test").await;
                let normal = match authorize_normal_listener_event(
                    &mut gate,
                    event.clone(),
                    &RespondTo::Anyone,
                    &HashSet::new(),
                    &owner_cache,
                    &channel_info,
                    &rest_client,
                )
                .await
                .expect("no sharing error")
                {
                    Some(authorized) => AuthorizedNormalListenerEvent(authorized)
                        .match_subscription(&rules, &agent)
                        .await
                        .is_some(),
                    None => false,
                };
                assert_eq!(
                    normal,
                    marker.is_none(),
                    "{mode:?}: event with {marker:?} must start a turn only when unmarked"
                );
                let setup = setup_mode::authorize_setup_listener_event(
                    &mut gate,
                    event,
                    &RespondTo::Anyone,
                    &HashSet::new(),
                    &owner_cache,
                    &channel_info,
                    &rest_client,
                )
                .await
                .is_some();
                assert_eq!(
                    setup,
                    marker.is_none(),
                    "setup listener: event with {marker:?} must nudge only when unmarked"
                );
            }
        }
        server.abort();
    }
}

#[cfg(test)]
mod edit_mention_admission_tests {
    use super::*;
    use crate::edit_routing::test_support::edit_event;

    /// Default normal-mode admission: an edit that newly mentions the agent
    /// matches the startup rule; an edit without the agent's `p` tag does not.
    #[tokio::test]
    async fn default_startup_rules_admit_only_edits_that_mention_the_agent() {
        let mut config = build_mcp_servers_tests::test_config();
        config.subscribe_mode = SubscribeMode::Mentions;
        let agent = config.keys.public_key().to_hex();
        let rules = startup_subscription_rules(&config).expect("mentions rules");
        let channel_id = Uuid::new_v4();
        let target = "ab".repeat(32);

        let mentioned = edit_event(&target, &[["p", agent.as_str()]]);
        assert!(
            filter::match_event(&mentioned, channel_id, &rules, &agent)
                .await
                .is_some(),
            "a mention added by an edit must wake the agent"
        );
        let unmentioned = edit_event(&target, &[]);
        assert!(
            filter::match_event(&unmentioned, channel_id, &rules, &agent)
                .await
                .is_none(),
            "an edit that does not mention the agent must not wake it"
        );
    }
}

#[cfg(test)]
mod edit_native_steer_tests {
    use super::*;
    use crate::edit_routing::test_support::{edit_event, message};

    /// A steered edit renders its original's routing, not the edit's own
    /// bare `e` tag, so the live turn replies in the original's thread.
    #[test]
    fn native_steer_body_carries_edit_original_routing() {
        let root = "ab".repeat(32);
        let original = message(Some(&root));
        let edit = edit_event(&original.id.to_hex(), &[]);
        let be = queue::BatchEvent {
            event: edit.clone(),
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            edit: Some(queue::ResolvedEdit {
                target_event_id: original.id.to_hex(),
                target_thread_tags: queue::parse_thread_tags(&original),
            }),
        };
        let body = native_steer_body(Uuid::new_v4(), &be);
        assert!(
            body.contains(&format!("Edit of: {}", original.id.to_hex())),
            "{body}"
        );
        assert!(body.contains(&format!("root={root}")), "{body}");
    }

    /// The listener hands the steer path the same resolved route it queues.
    #[test]
    fn listener_steer_event_keeps_resolved_edit() {
        let original = message(None);
        let edit = edit_event(&original.id.to_hex(), &[]);
        let channel_id = Uuid::new_v4();
        let resolved = queue::ResolvedEdit {
            target_event_id: original.id.to_hex(),
            target_thread_tags: queue::parse_thread_tags(&original),
        };
        let ingress = NormalListenerIngress {
            buzz_event: relay::BuzzEvent {
                connection_generation: 0,
                channel_id,
                event: edit,
            },
            effective_author: "author".into(),
            prompt_tag: "@mention".into(),
            edit: Some(resolved.clone()),
            returned: None,
        };
        let scope = ingress.session_scope(scope::SessionPolicy::Channel, false);
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let queued = ingress.push(&mut queue, scope, false, false);
        assert_eq!(queued.steer_event.edit, Some(resolved));
        assert_eq!(queued.reaction_target_id, original.id.to_hex());
    }

    /// Drive a routed edit of `original` through the listener's steer decision
    /// while a turn for `running_event` is in flight under the channel policy.
    /// Returns the native steer request, if any, and the control signal sent
    /// to the running turn, if any.
    fn steer_edit_into_running_turn(
        running_event: nostr::Event,
        original: &nostr::Event,
    ) -> (Option<pool::SteerRequest>, Option<ControlSignal>) {
        let edit = edit_event(&original.id.to_hex(), &[]);
        let resolved = queue::ResolvedEdit {
            target_event_id: original.id.to_hex(),
            target_thread_tags: queue::parse_thread_tags(original),
        };
        steer_into_running_turn(false, Some(false), running_event, edit, Some(resolved))
    }

    /// Drive `incoming` through the listener's steer decision while a turn
    /// for `running_event` is in flight in the same conversation session
    /// (the channel policy, or any DM). `prompt_is_dm` is how the running
    /// turn's prompt classified the channel, recorded with a thread-shared
    /// reply anchor; `None` means the prompt has not been formatted yet.
    fn steer_into_running_turn(
        is_dm: bool,
        prompt_is_dm: Option<bool>,
        running_event: nostr::Event,
        incoming: nostr::Event,
        incoming_edit: Option<queue::ResolvedEdit>,
    ) -> (Option<pool::SteerRequest>, Option<ControlSignal>) {
        let channel_id = Uuid::new_v4();
        let ingress =
            |event: nostr::Event, edit: Option<queue::ResolvedEdit>| NormalListenerIngress {
                buzz_event: relay::BuzzEvent {
                    connection_generation: 0,
                    channel_id,
                    event,
                },
                effective_author: "author".into(),
                prompt_tag: "@mention".into(),
                edit,
                returned: None,
            };

        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let running = ingress(running_event, None);
        let scope = running.session_scope(scope::SessionPolicy::Channel, is_dm);
        running.push(&mut queue, scope.clone(), is_dm, false);
        queue.flush_next().expect("running turn");
        assert!(queue.is_scope_in_flight(&scope));
        if let Some(prompt_is_dm) = prompt_is_dm {
            let routing = queue
                .in_flight_prompt_routing(&scope)
                .expect("in-flight turn records its prompt routing");
            routing.record_dm(prompt_is_dm);
            routing.record_trigger_anchor(false);
        }

        let mut pool = AgentPool::from_slots(vec![]);
        let (control_tx, mut control_rx) = tokio::sync::oneshot::channel();
        let (steer_tx, mut steer_rx) = tokio::sync::mpsc::channel(1);
        let task = pool.join_set.spawn(async {});
        pool.task_map_mut().insert(
            task.id(),
            pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "t".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(control_tx),
                steer_tx: Some(steer_tx),
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );

        let incoming_ingress = ingress(incoming, incoming_edit);
        assert_eq!(
            incoming_ingress.session_scope(scope::SessionPolicy::Channel, is_dm),
            scope,
            "one conversation session spans every thread"
        );
        let (ack_tx, _ack_rx) = mpsc::unbounded_channel();
        incoming_ingress
            .push(&mut queue, scope.clone(), is_dm, false)
            .steer_or_interrupt(
                MultipleEventHandling::Steer,
                None,
                &mut pool,
                &mut queue,
                &ack_tx,
            );
        (steer_rx.try_recv().ok(), control_rx.try_recv().ok())
    }

    #[tokio::test]
    async fn routine_results_wait_and_share_the_next_batch() {
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let ingress = |event| NormalListenerIngress {
            buzz_event: relay::BuzzEvent {
                connection_generation: 0,
                channel_id,
                event,
            },
            effective_author: "peer".into(),
            prompt_tag: "@mention".into(),
            edit: None,
            returned: None,
        };
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let running = message(None);
        let root = running.id.to_hex();
        assert!(
            ingress(running)
                .push(&mut queue, scope.clone(), false, false)
                .accepted
        );
        queue.flush_next().expect("active turn");
        let mut pool = AgentPool::from_slots(vec![]);
        let (control_tx, mut control_rx) = tokio::sync::oneshot::channel();
        let task = pool.join_set.spawn(async {});
        pool.task_map_mut().insert(
            task.id(),
            pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "t".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: Some(control_tx),
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let (ack_tx, _ack_rx) = mpsc::unbounded_channel();
        let first = message(Some(&root));
        let second = message(Some(&root));
        let ids = [first.id, second.id];
        for event in [first, second] {
            let queued = ingress(event).push(&mut queue, scope.clone(), false, true);
            assert!(queued.accepted);
            queued.steer_or_interrupt(
                MultipleEventHandling::Steer,
                None,
                &mut pool,
                &mut queue,
                &ack_tx,
            );
        }
        assert!(matches!(
            control_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(queue.flush_next().is_none());
        queue.mark_complete(scope.clone());
        let batch = queue.flush_next().expect("completion batch");
        assert_eq!(
            batch
                .events
                .iter()
                .map(|event| event.event.id)
                .collect::<Vec<_>>(),
            ids
        );
        queue.mark_complete(scope);
        assert!(queue.flush_next().is_none());
    }

    /// A routed edit whose original is in the running turn's thread is
    /// steered natively, carrying the original's route, and the running turn
    /// is not cancelled.
    #[tokio::test]
    async fn routed_edit_in_running_thread_steers_natively() {
        let root = "ab".repeat(32);
        let original = message(Some(&root));
        let (steer, control) = steer_edit_into_running_turn(message(Some(&root)), &original);

        let request = steer.expect("edit is sent as a native steer");
        let body = request.prompt_blocks.join("\n");
        assert!(
            body.contains(&format!("Edit of: {}", original.id.to_hex())),
            "{body}"
        );
        assert!(body.contains(&format!("root={root}")), "{body}");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// Editing the top-level message a turn is working on steers that turn:
    /// replies to the edit belong to the same new thread.
    #[tokio::test]
    async fn edit_of_running_top_level_trigger_steers_natively() {
        let original = message(None);
        let (steer, control) = steer_edit_into_running_turn(original.clone(), &original);

        assert!(steer.is_some(), "edit is sent as a native steer");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// Under the channel policy a turn started from thread A can be running
    /// when an edit whose original is in thread B arrives. A native steer
    /// would leave the turn's `<context>` replying to A, so the edit takes the
    /// cancel+merge path instead; its re-prompt routes replies to B.
    #[tokio::test]
    async fn routed_edit_for_another_thread_cancels_and_merges() {
        let thread_b = "ab".repeat(32);
        let original = message(Some(&thread_b));
        let (steer, control) = steer_edit_into_running_turn(message(None), &original);

        assert!(steer.is_none(), "no native steer into thread A's turn");
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// The same rule covers a top-level original: replies to it open a thread
    /// rooted at the original, not at the running turn's top-level trigger.
    #[tokio::test]
    async fn routed_edit_for_another_top_level_message_cancels_and_merges() {
        let original = message(None);
        let (steer, control) = steer_edit_into_running_turn(message(None), &original);

        assert!(steer.is_none(), "no native steer across top-level threads");
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// A top-level DM message's `<context>` names no reply target, so a
    /// second top-level DM message replies in the same place and is steered
    /// natively into the running turn rather than cancelling it.
    #[tokio::test]
    async fn dm_top_level_follow_up_steers_natively() {
        let (steer, control) =
            steer_into_running_turn(true, Some(true), message(None), message(None), None);

        assert!(steer.is_some(), "DM follow-up is sent as a native steer");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// Where a dispatched turn is held when the follow-up arrives: the agent
    /// never answers the first request with this method.
    enum HoldAt {
        /// Session setup, before the turn's own prompt is formatted.
        SessionNew,
        /// The turn's own prompt is running.
        Prompt,
    }

    /// Dispatch a turn for `running_event` through the production
    /// `dispatch_pending` → `run_prompt_task` path to an agent that holds at
    /// `hold_at`, then drive `incoming` through the real listener admission.
    /// `channel_type` is the channel's metadata (`"dm"` or `"stream"`), known
    /// to the listener and the prompt alike. Returns the native steer request,
    /// if any, and the control signal sent to the running turn, if any.
    async fn steer_into_dispatched_turn(
        channel_type: &str,
        initial_message: Option<&str>,
        hold_at: HoldAt,
        running_event: nostr::Event,
        incoming: nostr::Event,
        profiles: &[nostr::Event],
    ) -> (Option<pool::SteerRequest>, Option<ControlSignal>) {
        let channel_id = Uuid::new_v4();
        let is_dm = channel_type == "dm";
        let capture = std::env::temp_dir().join(format!(
            "buzz-acp-dispatched-steer-{}.ndjson",
            Uuid::new_v4()
        ));
        let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
        let held_method = match hold_at {
            HoldAt::SessionNew => "session/new",
            HoldAt::Prompt => "session/prompt",
        };
        // Record each request and never answer: the turn stays in flight at
        // its first request, which is `held_method`.
        let script = format!(
            r#"while IFS= read -r line; do printf '%s\n' "$line" >> '{quoted_capture}'; done"#
        );
        let acp = acp::AcpClient::spawn("bash", &["-c".into(), script], &[], false)
            .await
            .expect("spawn holding ACP");
        let ingress = |event: nostr::Event| NormalListenerIngress {
            buzz_event: relay::BuzzEvent {
                connection_generation: 0,
                channel_id,
                event,
            },
            effective_author: "author".into(),
            prompt_tag: "@mention".into(),
            edit: None,
            returned: None,
        };
        let running = ingress(running_event);
        let scope = running.session_scope(scope::SessionPolicy::Channel, is_dm);
        let mut agent = pool::OwnedAgent {
            index: 0,
            acp,
            state: pool::SessionState::default(),
            model_capabilities: None,
            desired_model: None,
            model_overridden: false,
            desired_model_request_id: None,
            desired_model_pending_ack: false,
            startup_effort: None,
            agent_name: "dispatched-steer-test-agent".into(),
            goose_system_prompt_supported: None,
            protocol_version: 1,
        };
        if matches!(hold_at, HoldAt::Prompt) {
            agent
                .state
                .sessions
                .insert(scope.clone(), "live-session".into());
        }
        // The relay has no newer metadata, project, or history: every query
        // except a profile lookup returns no events, so the turn keeps the
        // startup channel metadata.
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind relay fixture");
        let base_url = format!("http://{}", relay.local_addr().unwrap());
        let profiles = Arc::new(serde_json::to_string(profiles).expect("profiles json"));
        let relay = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut socket, _) = relay.accept().await.expect("accept relay query");
                let profiles = Arc::clone(&profiles);
                tokio::spawn(async move {
                    let mut request = [0; 16384];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    let body =
                        if String::from_utf8_lossy(&request[..read]).contains("\"kinds\":[0]") {
                            profiles.as_str()
                        } else {
                            "[]"
                        };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let mut ctx = pool::tests::make_prompt_context_no_owner();
        ctx.rest_client.base_url = base_url;
        ctx.initial_message = initial_message.map(str::to_string);
        ctx.channel_info = pool::ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                relay::ChannelInfo {
                    name: "test-channel".into(),
                    channel_type: channel_type.into(),
                    description: None,
                },
            )]),
            ctx.rest_client.clone(),
        );
        let ctx = Arc::new(ctx);
        let mut pool = AgentPool::from_slots(vec![Some(agent)]);
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        running.push(&mut queue, scope.clone(), is_dm, false);
        let mut last_activity = tokio::time::Instant::now();
        let dispatched = dispatch_pending(&mut pool, &mut queue, &ctx, &mut last_activity, None);
        assert_eq!(dispatched.len(), 1, "the running turn is dispatched");

        // The turn has passed every step before `held_method` once that
        // request reaches the agent.
        let held_request = format!("\"{held_method}\"");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !std::fs::read_to_string(&capture)
                .unwrap_or_default()
                .contains(&held_request)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dispatched turn reaches its held request");

        // Observe the listener's decision through the running task's own
        // steer and control channels.
        let (control_tx, mut control_rx) = tokio::sync::oneshot::channel();
        let (steer_tx, mut steer_rx) = tokio::sync::mpsc::channel(1);
        let meta = pool
            .task_map_mut()
            .values_mut()
            .find(|meta| meta.scope.as_ref() == Some(&scope))
            .expect("running task");
        meta.control_tx = Some(control_tx);
        meta.steer_tx = Some(steer_tx);

        let (ack_tx, _ack_rx) = mpsc::unbounded_channel();
        ingress(incoming)
            .push(&mut queue, scope.clone(), is_dm, false)
            .steer_or_interrupt(
                MultipleEventHandling::Steer,
                None,
                &mut pool,
                &mut queue,
                &ack_tx,
            );
        let steer = steer_rx.try_recv().ok();
        let control = control_rx.try_recv().ok();

        pool.join_set.abort_all();
        while pool.join_set.join_next().await.is_some() {}
        relay.abort();
        let _ = std::fs::remove_file(&capture);
        (steer, control)
    }

    /// The DM steer rule depends on the running prompt's own classification,
    /// which travels from the queue turn through `dispatch_pending` into
    /// `run_prompt_task`, which records it. Drive that production handoff
    /// with DM channel metadata, then the real listener admission: a
    /// top-level follow-up must be steered natively.
    #[tokio::test]
    async fn dispatched_dm_turn_records_classification_for_native_steer() {
        let (steer, control) = steer_into_dispatched_turn(
            "dm",
            None,
            HoldAt::Prompt,
            message(None),
            message(None),
            &[],
        )
        .await;

        assert!(steer.is_some(), "DM follow-up is sent as a native steer");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// The prompt task records its classification as soon as channel
    /// metadata resolves, so a top-level DM follow-up during a slow
    /// `session/new` is steered natively too.
    #[tokio::test]
    async fn dm_follow_up_during_session_setup_steers_natively() {
        let (steer, control) = steer_into_dispatched_turn(
            "dm",
            None,
            HoldAt::SessionNew,
            message(None),
            message(None),
            &[],
        )
        .await;

        assert!(steer.is_some(), "DM follow-up is sent as a native steer");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// An `initial_message` setup prompt reads the same steer mailbox, so a
    /// DM follow-up must not be admitted for native steering before that
    /// setup turn finishes; it takes the cancel+merge path.
    #[tokio::test]
    async fn dm_follow_up_before_initial_message_cancels_and_merges() {
        let (steer, control) = steer_into_dispatched_turn(
            "dm",
            Some("set up the session"),
            HoldAt::SessionNew,
            message(None),
            message(None),
            &[],
        )
        .await;

        assert!(
            steer.is_none(),
            "no native steer into the initial_message setup turn"
        );
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// Until a thread turn's prompt is formatted, its reply anchor is
    /// unknown: an agent↔agent turn anchors to its own trigger. A same-thread
    /// follow-up during `session/new` therefore takes the cancel+merge path.
    #[tokio::test]
    async fn channel_same_thread_follow_up_during_setup_cancels_and_merges() {
        let root = "ab".repeat(32);
        let (steer, control) = steer_into_dispatched_turn(
            "stream",
            Some("set up the session"),
            HoldAt::SessionNew,
            message(Some(&root)),
            message(Some(&root)),
            &[],
        )
        .await;

        assert!(
            steer.is_none(),
            "no native steer before the anchor is known"
        );
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// A human-facing thread turn anchors to the thread root, which every
    /// same-thread message shares, so a follow-up is steered natively once
    /// the prompt has recorded that anchor.
    #[tokio::test]
    async fn channel_same_thread_follow_up_during_prompt_steers_natively() {
        let root = "ab".repeat(32);
        let (steer, control) = steer_into_dispatched_turn(
            "stream",
            None,
            HoldAt::Prompt,
            message(Some(&root)),
            message(Some(&root)),
            &[],
        )
        .await;

        assert!(steer.is_some(), "same-thread follow-up is a native steer");
        assert_eq!(
            control, None,
            "native steer must not cancel the running turn"
        );
    }

    /// An agent↔agent thread turn replies under its own trigger. A human's
    /// message in that thread must reply at the thread root, so it takes the
    /// cancel+merge path, whose re-prompt carries its own `<context>`.
    #[tokio::test]
    async fn human_follow_up_to_agent_thread_turn_cancels_and_merges() {
        use nostr::{EventBuilder, Keys, Kind, Tag};
        let root = "ab".repeat(32);
        let agent = Keys::generate();
        let other_agent = Keys::generate();
        let agent_profile = |keys: &Keys| {
            EventBuilder::new(Kind::Metadata, "{}")
                .tags([Tag::parse(["auth", &"cd".repeat(32), "", &"ef".repeat(64)]).unwrap()])
                .sign_with_keys(keys)
                .unwrap()
        };
        let running = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
            "agent asks",
        )
        .tags([
            Tag::parse(["e", root.as_str(), "", "reply"]).unwrap(),
            Tag::parse(["p", other_agent.public_key().to_hex().as_str()]).unwrap(),
        ])
        .sign_with_keys(&agent)
        .unwrap();
        let (steer, control) = steer_into_dispatched_turn(
            "stream",
            None,
            HoldAt::Prompt,
            running,
            message(Some(&root)),
            &[agent_profile(&agent), agent_profile(&other_agent)],
        )
        .await;

        assert!(steer.is_none(), "no native steer into an agent-only turn");
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// A DM thread reply needs a `--reply-to` the running top-level turn's
    /// `<context>` does not carry, so it takes the cancel+merge path.
    #[tokio::test]
    async fn dm_thread_reply_during_top_level_turn_cancels_and_merges() {
        let root = "ab".repeat(32);
        let (steer, control) =
            steer_into_running_turn(true, Some(true), message(None), message(Some(&root)), None);

        assert!(
            steer.is_none(),
            "no native steer into a different DM thread"
        );
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// A DM turn whose prompt was rendered while channel metadata was
    /// unavailable got channel-style `<context>`: its replies go to a thread
    /// rooted at its trigger. The DM rule must not apply once metadata
    /// resolves, so a top-level follow-up takes the cancel+merge path.
    #[tokio::test]
    async fn dm_follow_up_into_channel_formatted_turn_cancels_and_merges() {
        let (steer, control) =
            steer_into_running_turn(true, Some(false), message(None), message(None), None);

        assert!(
            steer.is_none(),
            "steer guard follows the running prompt's classification"
        );
        assert_eq!(control, Some(ControlSignal::Steer));
    }

    /// Before the prompt task records its classification, nothing proves
    /// which `<context>` a turn in a DM (or a channel of unresolved type)
    /// will carry, so the follow-up takes the cancel+merge path.
    #[tokio::test]
    async fn dm_follow_up_before_prompt_classification_cancels_and_merges() {
        let (steer, control) =
            steer_into_running_turn(true, None, message(None), message(None), None);

        assert!(steer.is_none(), "no native steer without a recorded prompt");
        assert_eq!(control, Some(ControlSignal::Steer));
    }
}

#[cfg(test)]
#[path = "deny_only_gate_tests.rs"]
mod deny_only_gate_tests;

#[cfg(test)]
#[path = "sharing/completion/fate_tests.rs"]
mod handoff_fate_tests;

#[cfg(test)]
mod error_outcome_emission_tests {
    //! Pins the policy that error-class outcomes surface to the activity feed
    //! and never to the channel:
    //!
    //! - Channel silence is enforced *structurally* — `handle_prompt_result`
    //!   takes no relay handle, so it has no way to post a channel message. A
    //!   future re-introduction of channel notices would have to add the relay
    //!   parameter back, which these tests' construction would then refuse to
    //!   compile against.
    //! - Feed coverage is the regression-prone half and is asserted at runtime:
    //!   each error outcome must emit exactly one `turn_error` observer event.
    //!   If any branch drops its `emit_turn_error` call, the matching test goes
    //!   red.

    use super::*;
    use crate::acp::{AcpClient, AcpError};
    use crate::observer::ObserverHandle;
    use crate::pool::{
        AgentPool, OwnedAgent, PromptOutcome, PromptResult, PromptSource, TimeoutKind,
    };
    use crate::queue::{BatchEvent, FlushBatch};
    use nostr::{EventBuilder, Keys, Kind};
    use std::collections::HashSet;

    pub(super) fn test_config() -> Config {
        Config {
            keys: nostr::Keys::generate(),
            relay_url: "ws://localhost:3000".into(),
            // `true` exits cleanly, so the async respawn fails fast and
            // harmlessly off the JoinSet — irrelevant to the synchronous
            // feed emission under test.
            agent_command: "true".into(),
            agent_args: vec![],
            mcp_command: "test-mcp-server".into(),
            idle_timeout_secs: config::DEFAULT_IDLE_TIMEOUT_SECS,
            max_turn_duration_secs: config::DEFAULT_MAX_TURN_DURATION_SECS,
            agents: 1,
            heartbeat_interval_secs: 0,
            turn_liveness_secs: 10,
            heartbeat_prompt: None,
            system_prompt: None,
            team_instructions: None,
            initial_message: None,
            subscribe_mode: config::SubscribeMode::All,
            dedup_mode: config::DedupMode::Queue,
            session_policy: scope::SessionPolicy::Channel,
            multiple_event_handling: config::MultipleEventHandling::Queue,
            ignore_self: true,
            kinds_override: None,
            channels_override: None,
            no_mention_filter: false,
            config_path: std::path::PathBuf::from("./buzz-acp.toml"),
            context_message_limit: 12,
            max_turns_per_session: 0,
            presence_enabled: true,
            typing_enabled: true,
            memory_enabled: false,
            shared_memory_enabled: false,
            model: None,
            effort_level: None,
            session_title: None,
            permission_mode: config::PermissionMode::BypassPermissions,
            respond_to: config::RespondTo::Anyone,
            respond_to_allowlist: HashSet::new(),
            allowed_respond_to: vec![],
            persona_env_vars: vec![],
            has_generated_codex_config: false,
            relay_observer: false,
            activity_log: false,
            bound_session: None,
            sharing_manager: None,
            deny_list_manager: None,
            siblings_without_deny_list: false,
            deny_only: false,
            checkpoint_on_stop: false,
            checkpoint_after_turn_secs: 0,
            exit_after_inactivity_secs: 0,
            lazy_pool: false,
            idle_pool_sleep_secs: 0,
            replay_floor_unix: None,
            replay_floor_max_age_secs: 15 * 60,
            account_continuation: false,
            agent_owner: None,
            no_base_prompt: false,
            base_prompt_content: None,
            swarm_context: None,
        }
    }

    #[test]
    fn normalizes_agent_name_from_initialize_result() {
        assert_eq!(
            normalized_agent_name(&serde_json::json!({
                "agentInfo": { "name": " Goose ", "version": "1.43.0" }
            })),
            "goose"
        );
        assert_eq!(
            normalized_agent_name(&serde_json::json!({
                "serverInfo": { "name": "buzz-agent" }
            })),
            "buzz-agent"
        );
    }

    /// Spawn a real but inert agent subprocess (`cat`) so the error paths have
    /// an `OwnedAgent` to move into respawn or return to the pool. The error
    /// branches never talk to the subprocess.
    pub(super) async fn dummy_agent(index: usize) -> OwnedAgent {
        OwnedAgent {
            index,
            acp: AcpClient::spawn("cat", &[], &[], false)
                .await
                .expect("spawn cat as inert agent"),
            state: Default::default(),
            model_capabilities: None,
            desired_model: None,
            model_overridden: false,
            desired_model_request_id: None,
            desired_model_pending_ack: false,
            startup_effort: None,
            agent_name: "unknown".into(),
            goose_system_prompt_supported: None,
            // Error branches under test never read this; 1 is the legacy
            // non-systemPrompt path, the simplest valid value.
            protocol_version: 1,
        }
    }

    fn bind_agent_scope_owner(
        pool: &mut AgentPool,
        agent: &mut OwnedAgent,
        scope: scope::SessionScope,
    ) {
        let generation = pool.record_scope_owner(scope.clone(), agent.index);
        agent.state.set_scope_owner_generation(scope, generation);
    }

    // Exercise result handling and both production idle decisions with a fake clock.
    // No relay or provider is used; cat supplies only an owned process handle.
    async fn assert_completion_idle_window(channel_turn: bool) {
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let mut agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        if channel_turn {
            bind_agent_scope_owner(&mut pool, &mut agent, scope.clone());
        }
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: channel_turn.then_some(channel_id),
                scope: channel_turn.then_some(scope.clone()),
                turn_id: "idle-window".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = !channel_turn;
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let bound = Duration::from_secs(30);
        let mut last_activity = tokio::time::Instant::now();
        tokio::time::advance(bound * 2).await;
        let completed_at = tokio::time::Instant::now();
        let result = PromptResult {
            agent,
            source: if channel_turn {
                PromptSource::Channel(scope)
            } else {
                PromptSource::Heartbeat
            },
            turn_id: "idle-window".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &HashSet::new(),
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut last_activity,
        );
        // Match the main loop: consume finished prompt tasks before the idle check.
        while pool.join_set.join_next().await.is_some() {}
        assert!(pool.task_map().is_empty());
        assert!(!heartbeat_in_flight);
        assert!(!queue.has_undispatched_work());
        let sleep_due = |now| {
            idle_pool_sleep_due(
                true,
                last_activity,
                now,
                bound,
                heartbeat_in_flight,
                !pool.join_set.is_empty(),
                queue.has_undispatched_work(),
                any_respawn_in_flight(&crash_history),
            )
        };
        assert_eq!(sleep_due(completed_at), !channel_turn);
        assert_eq!(
            inactivity_expired(last_activity, completed_at, bound, false),
            !channel_turn
        );
        if channel_turn {
            assert_eq!(last_activity, completed_at);
            assert!(!sleep_due(completed_at + bound - Duration::from_millis(1)));
        }
        assert!(sleep_due(completed_at + bound));
        assert!(inactivity_expired(
            last_activity,
            completed_at + bound,
            bound,
            false
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn completed_channel_turn_gets_a_full_bounded_idle_window() {
        assert_completion_idle_window(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn completed_heartbeat_does_not_extend_the_idle_window() {
        assert_completion_idle_window(false).await;
    }

    #[tokio::test]
    async fn successful_native_steer_is_transferred_to_live_session_delivery_state() {
        let channel_id = Uuid::new_v4();
        let steer_event_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut agent = dummy_agent(0).await;
        agent.state.sessions.insert(
            scope::SessionScope::Conversation { channel_id },
            "live-session".into(),
        );
        agent.state.deliveries.insert(
            scope::SessionScope::Conversation { channel_id },
            Default::default(),
        );

        let mut pool = AgentPool::from_slots(vec![None]);
        bind_agent_scope_owner(
            &mut pool,
            &mut agent,
            scope::SessionScope::Conversation { channel_id },
        );
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope::SessionScope::Conversation { channel_id }),
                turn_id: "test-turn-id".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::from([
                    crate::pool::SuccessfulSteerDelivery {
                        event_id: steer_event_id.into(),
                        session_id: "live-session".into(),
                    },
                ]),
                in_flight_lease: None,
            },
        );

        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        let returned = pool.agents_mut()[0].as_ref().expect("returned agent");
        assert!(
            returned.state.deliveries[&scope::SessionScope::Conversation { channel_id }]
                .delivered_event_ids
                .contains(steer_event_id)
        );
    }

    #[tokio::test]
    async fn in_flight_stale_native_steer_ack_cannot_update_replacement_session() {
        let channel_id = Uuid::new_v4();
        let mut agent = dummy_agent(0).await;
        agent.state.sessions.insert(
            scope::SessionScope::Conversation { channel_id },
            "replacement-session".into(),
        );
        agent.state.deliveries.insert(
            scope::SessionScope::Conversation { channel_id },
            Default::default(),
        );

        let mut pool = AgentPool::from_slots(vec![None]);
        bind_agent_scope_owner(
            &mut pool,
            &mut agent,
            scope::SessionScope::Conversation { channel_id },
        );
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope::SessionScope::Conversation { channel_id }),
                turn_id: "test-turn-id".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::from([
                    crate::pool::SuccessfulSteerDelivery {
                        event_id: "stale-event".into(),
                        session_id: "old-session".into(),
                    },
                ]),
                in_flight_lease: None,
            },
        );

        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        let returned = pool.agents_mut()[0].as_ref().expect("returned agent");
        assert!(
            returned.state.deliveries[&scope::SessionScope::Conversation { channel_id }]
                .delivered_event_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn successful_native_steer_ack_after_task_return_updates_matching_live_session() {
        let channel_id = Uuid::new_v4();
        let steer_event_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut agent = dummy_agent(0).await;
        agent.state.sessions.insert(
            scope::SessionScope::Conversation { channel_id },
            "live-session".into(),
        );
        agent.state.deliveries.insert(
            scope::SessionScope::Conversation { channel_id },
            Default::default(),
        );
        let mut pool = AgentPool::from_slots(vec![Some(agent)]);

        assert!(pool.record_successful_steer(
            &scope::SessionScope::Conversation { channel_id },
            steer_event_id.into(),
            "live-session".into(),
        ));
        let returned = pool.agents_mut()[0].as_ref().expect("idle returned agent");
        assert!(
            returned.state.deliveries[&scope::SessionScope::Conversation { channel_id }]
                .delivered_event_ids
                .contains(steer_event_id)
        );
    }

    #[tokio::test]
    async fn late_native_steer_ack_cannot_update_replacement_session() {
        let channel_id = Uuid::new_v4();
        let mut agent = dummy_agent(0).await;
        agent.state.sessions.insert(
            scope::SessionScope::Conversation { channel_id },
            "replacement-session".into(),
        );
        agent.state.deliveries.insert(
            scope::SessionScope::Conversation { channel_id },
            Default::default(),
        );
        let mut pool = AgentPool::from_slots(vec![Some(agent)]);

        assert!(!pool.record_successful_steer(
            &scope::SessionScope::Conversation { channel_id },
            "stale-event".into(),
            "old-session".into(),
        ));
        let returned = pool.agents_mut()[0].as_ref().expect("replacement agent");
        assert!(
            returned.state.deliveries[&scope::SessionScope::Conversation { channel_id }]
                .delivered_event_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn invalidated_session_does_not_resurrect_successful_steer_delivery_state() {
        let channel_id = Uuid::new_v4();
        let agent = dummy_agent(0).await;
        // No live session: simulates the prompt task invalidating before return.
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope::SessionScope::Conversation { channel_id }),
                turn_id: "test-turn-id".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::from([
                    crate::pool::SuccessfulSteerDelivery {
                        event_id: "stale-event".into(),
                        session_id: "invalidated-session".into(),
                    },
                ]),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        let returned = pool.agents_mut()[0].as_ref().expect("returned agent");
        assert!(!returned
            .state
            .deliveries
            .contains_key(&scope::SessionScope::Conversation { channel_id }));
    }

    /// Drive one error outcome through `handle_prompt_result` and return how
    /// many `turn_error` events it emitted to the observer feed.
    async fn turn_errors_emitted_for(outcome: PromptOutcome) -> usize {
        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);

        // `handle_prompt_result` asserts it removes exactly one in-flight task
        // for the completing agent (the slot was checked out, not idle). Mirror
        // the real dispatch path by registering a TaskMeta keyed on a genuine
        // `task::Id` — only obtainable from inside a spawned task.
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );

        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();

        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation {
                channel_id: Uuid::new_v4(),
            }),
            turn_id: "test-turn-id".to_string(),
            outcome,
            batch: None,
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            None,
            &mut tokio::time::Instant::now(),
        );

        let turn_errors: Vec<_> = observer
            .snapshot()
            .into_iter()
            .filter(|e| e.kind == "turn_error")
            .collect();
        assert!(
            turn_errors
                .iter()
                .all(|event| event.turn_id.as_deref() == Some("test-turn-id")),
            "turn_error must retain the completed turn id"
        );
        let events = observer.snapshot();
        let terminal = events.iter().find(|e| e.kind == "turn_completed").unwrap();
        assert!(terminal.seq > turn_errors[0].seq);
        assert_eq!(
            terminal.payload["outcome"],
            turn_errors[0].payload["outcome"]
        );
        assert_eq!(terminal.payload["fate"], "not_requeued");
        turn_errors.len()
    }

    #[tokio::test]
    async fn agent_exited_emits_exactly_one_feed_event() {
        assert_eq!(turn_errors_emitted_for(PromptOutcome::AgentExited).await, 1);
    }

    #[test]
    fn shutdown_reports_drained_and_aborted_turns() {
        let observer = ObserverHandle::in_process();
        let meta = crate::pool::TaskMeta {
            dispatched: std::time::Instant::now(),
            agent_index: 0,
            channel_id: None,
            scope: None,
            turn_id: "drain".into(),
            recoverable_batch: None,
            handoff_completion: Default::default(),
            control_tx: None,
            steer_tx: None,
            successful_steer_deliveries: HashSet::new(),
            in_flight_lease: None,
        };
        shutdown_terminal(&observer, &meta, Some("ok"));
        shutdown_terminal(
            &observer,
            &crate::pool::TaskMeta {
                turn_id: "abort".into(),
                ..meta
            },
            None,
        );
        let events = observer.snapshot();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].payload["outcome"], "ok");
        assert_eq!(events[1].kind, "turn_error");
        assert_eq!(events[2].kind, "turn_completed");
        assert_eq!(events[2].turn_id.as_deref(), Some("abort"));
        assert_eq!(events[2].payload["outcome"], "shutdown");
    }

    #[tokio::test]
    async fn panic_event_retains_task_turn_id() {
        let mut pool = AgentPool::from_slots(vec![]);
        let channel_id = Uuid::new_v4();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let abort_handle = pool.join_set.spawn(async move {
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        let task_id = abort_handle.id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope::SessionScope::Conversation { channel_id }),
                turn_id: "panic-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        started_rx.await.unwrap();
        abort_handle.abort();
        let join_error = pool.join_set.join_next().await.unwrap().unwrap_err();

        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut typing_channels = HashMap::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();

        recover_panicked_agent(
            None,
            &mut pool,
            &mut queue,
            &config,
            join_error,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut typing_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
        );

        let events = observer.snapshot();
        for kind in ["turn_error", "turn_completed"] {
            let frame = events.iter().find(|e| e.kind == kind).unwrap();
            assert_eq!(frame.turn_id.as_deref(), Some("panic-turn-id"));
            assert_eq!(frame.payload["outcome"], "panic");
        }
        let panic = observer
            .snapshot()
            .into_iter()
            .find(|event| event.kind == "agent_panic")
            .expect("panic recovery emits an observer event");
        assert_eq!(
            panic.channel_id.as_deref(),
            Some(channel_id.to_string().as_str())
        );
        assert_eq!(panic.turn_id.as_deref(), Some("panic-turn-id"));
    }

    // Fix #3: a panicked thread-scoped task must clear its EXACT scope from the
    // in-flight set (via meta.scope), not `Conversation(channel_id)`. Otherwise
    // the requeued batch stays wedged until the ~2h in-flight backstop.
    #[tokio::test]
    async fn panic_recovery_frees_the_exact_thread_scope() {
        let mut pool = AgentPool::from_slots(vec![]);
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Thread {
            channel_id,
            root_event_id: "a".repeat(64),
        };

        // A thread-scoped batch is in flight (queue marks the Thread scope).
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let event = EventBuilder::new(Kind::Custom(9), "x")
            .tags([])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        queue.push(queue::QueuedEvent {
            edit: None,
            channel_id,
            scope: scope.clone(),
            event,
            received_at: std::time::Instant::now(),
            prompt_tag: "t".into(),
        });
        let batch = queue.flush_next().expect("flush thread batch");
        assert!(queue.is_scope_in_flight(&scope));

        // Spawn a task we can panic/abort, wired to the same scope + a
        // recoverable batch so recovery requeues it.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let abort_handle = pool.join_set.spawn(async move {
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        pool.task_map_mut().insert(
            abort_handle.id(),
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "panic-turn-id".to_string(),
                recoverable_batch: Some(Arc::new(batch)),
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        started_rx.await.unwrap();
        abort_handle.abort();
        let join_error = pool.join_set.join_next().await.unwrap().unwrap_err();

        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut typing_channels = HashMap::new();
        // Pre-open the circuit so recovery returns before attempting a real
        // respawn subprocess (mark_complete runs before the circuit check).
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: Some(std::time::Instant::now() + Duration::from_secs(3600)),
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();

        recover_panicked_agent(
            None,
            &mut pool,
            &mut queue,
            &config,
            join_error,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut typing_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
        );

        // The exact Thread scope is freed and the requeued batch is flushable
        // again immediately — not stranded behind a Conversation(channel_id)
        // entry until the backstop deadline.
        assert!(
            !queue.is_scope_in_flight(&scope),
            "panic recovery must clear the exact Thread scope"
        );
        // The requeued batch is queued again (recovery uses `requeue`, which
        // applies a short retry backoff — so it is undispatched work now and
        // becomes flushable once the backoff expires, rather than being stranded
        // in-flight behind the wrong scope until the ~2h backstop).
        assert!(
            queue.has_undispatched_work(),
            "requeued thread batch must be queued (undispatched) after recovery"
        );
    }

    #[tokio::test]
    async fn idle_timeout_emits_exactly_one_feed_event() {
        assert_eq!(
            turn_errors_emitted_for(PromptOutcome::Timeout(TimeoutKind::Idle)).await,
            1
        );
    }

    #[tokio::test]
    async fn hard_timeout_emits_exactly_one_feed_event() {
        assert_eq!(
            turn_errors_emitted_for(PromptOutcome::Timeout(TimeoutKind::Hard {
                recently_active: false
            }))
            .await,
            1
        );
    }

    #[tokio::test]
    async fn cancel_drain_timeout_emits_exactly_one_feed_event() {
        assert_eq!(
            turn_errors_emitted_for(PromptOutcome::CancelDrainTimeout(
                std::time::Duration::from_secs(5)
            ))
            .await,
            1
        );
    }

    /// idle_timeout outcome_label is "idle_timeout"; hard_timeout is "hard_timeout".
    #[tokio::test]
    async fn timeout_outcome_labels_differ() {
        let check_label = |outcome: PromptOutcome, expected_label: &'static str| async move {
            let agent = dummy_agent(0).await;
            let mut pool = AgentPool::from_slots(vec![None]);
            let task_id = pool.join_set.spawn(async {}).id();
            pool.task_map_mut().insert(
                task_id,
                crate::pool::TaskMeta {
                    dispatched: std::time::Instant::now(),
                    agent_index: 0,
                    channel_id: None,
                    scope: None,
                    turn_id: "test-turn-id".to_string(),
                    recoverable_batch: None,
                    handoff_completion: Default::default(),
                    control_tx: None,
                    steer_tx: None,
                    successful_steer_deliveries: HashSet::new(),
                    in_flight_lease: None,
                },
            );
            let mut queue = EventQueue::new(config::DedupMode::Queue);
            let config = test_config();
            let mut heartbeat_in_flight = false;
            let removed_channels = HashSet::new();
            let mut crash_history = vec![SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            }];
            let (respawn_tx, _respawn_rx) = mpsc::channel(8);
            let mut respawn_tasks = tokio::task::JoinSet::new();
            let observer = ObserverHandle::in_process();
            let result = PromptResult {
                agent,
                source: PromptSource::Channel(scope::SessionScope::Conversation {
                    channel_id: Uuid::new_v4(),
                }),
                turn_id: "test-turn-id".to_string(),
                outcome,
                batch: None,
            };
            handle_prompt_result(
                &mut pool,
                &mut queue,
                &config,
                result,
                &mut heartbeat_in_flight,
                &removed_channels,
                &mut crash_history,
                &respawn_tx,
                &mut respawn_tasks,
                Some(observer.clone()),
                None,
                &mut tokio::time::Instant::now(),
            );
            let events = observer.snapshot();
            let turn_error = events.iter().find(|e| e.kind == "turn_error").unwrap();
            assert_eq!(
                turn_error.payload["outcome"].as_str().unwrap(),
                expected_label
            );
        };
        check_label(PromptOutcome::Timeout(TimeoutKind::Idle), "idle_timeout").await;
        check_label(
            PromptOutcome::Timeout(TimeoutKind::Hard {
                recently_active: false,
            }),
            "hard_timeout",
        )
        .await;
        check_label(
            PromptOutcome::CancelDrainTimeout(std::time::Duration::from_secs(5)),
            "cancel_drain_timeout",
        )
        .await;
    }

    #[tokio::test]
    async fn hard_timeout_recently_active_requeues_batch() {
        let channel_id = Uuid::new_v4();
        let make_batch = || {
            let keys = Keys::generate();
            let event = EventBuilder::new(Kind::Custom(9), "test")
                .sign_with_keys(&keys)
                .unwrap();
            FlushBatch {
                channel_id,
                scope: scope::SessionScope::Conversation { channel_id },
                events: vec![BatchEvent {
                    edit: None,
                    event,
                    prompt_tag: "test".into(),
                    received_at: std::time::Instant::now(),
                }],
                cancelled_events: vec![],
                cancel_reason: None,
            }
        };

        let run = |outcome: PromptOutcome, batch: FlushBatch| async move {
            let channel_id = batch.channel_id;
            let agent = dummy_agent(0).await;
            let mut pool = AgentPool::from_slots(vec![None]);
            let task_id = pool.join_set.spawn(async {}).id();
            pool.task_map_mut().insert(
                task_id,
                crate::pool::TaskMeta {
                    dispatched: std::time::Instant::now(),
                    agent_index: 0,
                    channel_id: None,
                    scope: None,
                    turn_id: "test-turn-id".to_string(),
                    recoverable_batch: None,
                    handoff_completion: Default::default(),
                    control_tx: None,
                    steer_tx: None,
                    successful_steer_deliveries: HashSet::new(),
                    in_flight_lease: None,
                },
            );
            let mut queue = EventQueue::new(config::DedupMode::Queue);
            let config = test_config();
            let mut heartbeat_in_flight = false;
            let removed_channels = HashSet::new();
            let mut crash_history = vec![SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            }];
            let (respawn_tx, _respawn_rx) = mpsc::channel(8);
            let mut respawn_tasks = tokio::task::JoinSet::new();
            let result = PromptResult {
                agent,
                source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
                turn_id: "test-turn-id".to_string(),
                outcome,
                batch: Some(batch),
            };
            handle_prompt_result(
                &mut pool,
                &mut queue,
                &config,
                result,
                &mut heartbeat_in_flight,
                &removed_channels,
                &mut crash_history,
                &respawn_tx,
                &mut respawn_tasks,
                None,
                None,
                &mut tokio::time::Instant::now(),
            );
            (
                queue.pending_channels(),
                queue.queued_event_count(channel_id),
            )
        };

        let batch = make_batch();
        let (channels, events) = run(
            PromptOutcome::Timeout(TimeoutKind::Hard {
                recently_active: true,
            }),
            batch,
        )
        .await;
        assert_eq!(
            channels, 1,
            "hard-cap timeout with recent activity must requeue the batch"
        );
        assert_eq!(
            events, 1,
            "hard-cap timeout with recent activity must preserve the event"
        );
    }

    /// The hard-timeout `death_message` must report what actually happened to
    /// the batch, not just the `recently_active` eligibility flag: a
    /// recently-active batch within its retry budget is requeued, so the
    /// observer payload must say so.
    #[tokio::test]
    async fn hard_timeout_recently_active_requeue_success_reports_requeued_for_retry() {
        let channel_id = Uuid::new_v4();
        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event: EventBuilder::new(Kind::Custom(9), "test")
                    .sign_with_keys(&Keys::generate())
                    .unwrap(),
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::Timeout(TimeoutKind::Hard {
                recently_active: true,
            }),
            batch: Some(batch),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            None,
            &mut tokio::time::Instant::now(),
        );

        let events = observer.snapshot();
        let turn_error = events
            .iter()
            .find(|e| e.kind == "turn_error")
            .expect("exactly one turn_error event must be emitted");
        assert_eq!(turn_error.payload["fate"], "requeued");
        assert_eq!(
            turn_error.payload["error"].as_str().unwrap(),
            format!(
                "Agent turn exceeded the maximum duration ({}s) — requeued for retry (recently active)",
                config.max_turn_duration_secs
            ),
        );
        assert_eq!(
            queue.pending_channels(),
            1,
            "batch must be requeued, not dead-lettered, while within the retry budget"
        );
    }

    /// Same recently-active hard timeout, but the channel has already
    /// exhausted its retry budget ([`crate::queue::MAX_RETRIES`] prior
    /// attempts) — `queue.requeue()` dead-letters instead of requeueing, and
    /// the observer payload must report that fate, not the requeue wording
    /// above.
    #[tokio::test]
    async fn hard_timeout_recently_active_budget_exhausted_reports_dead_lettered() {
        let channel_id = Uuid::new_v4();
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        // Simulate MAX_RETRIES prior failed attempts on this channel so the
        // upcoming requeue() call in handle_prompt_result crosses the
        // dead-letter threshold.
        queue.set_retry_count_for_test(channel_id, crate::queue::MAX_RETRIES);

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event: EventBuilder::new(Kind::Custom(9), "final-attempt")
                    .sign_with_keys(&Keys::generate())
                    .unwrap(),
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::Timeout(TimeoutKind::Hard {
                recently_active: true,
            }),
            batch: Some(batch),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            None,
            &mut tokio::time::Instant::now(),
        );

        let events = observer.snapshot();
        let turn_error = events
            .iter()
            .find(|e| e.kind == "turn_error")
            .expect("exactly one turn_error event must be emitted");
        assert_eq!(turn_error.payload["fate"], "not_requeued");
        assert_eq!(
            turn_error.payload["error"].as_str().unwrap(),
            format!(
                "Agent turn exceeded the maximum duration ({}s) — dead-lettered (retry budget exhausted)",
                config.max_turn_duration_secs
            ),
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "batch with an exhausted retry budget must be dead-lettered, not requeued"
        );
    }

    /// Cancel-drain-timeout batches are requeued as cancelled (merge into the
    /// next flush, `CancelReason` preserved) — never dead-lettered like a real
    /// hard-cap. The agent itself is NOT returned to the idle pool: it is
    /// handed to `spawn_respawn_task` instead, mirroring a fatal `Timeout`.
    ///
    /// This reproduces the full steer-fallback incident, not just the
    /// original batch in isolation: the steer ack handler already released
    /// the new triggering event back to `queue` (`lib.rs`'s
    /// `ExpectedRunIdMissing` path) before the cancel-drain expiry fires. The
    /// next `flush_next()` must merge the surviving original event (via
    /// `cancelled_events`) with that already-queued new event (via `events`)
    /// exactly once each — proving no loss and no duplication.
    #[tokio::test]
    async fn cancel_drain_timeout_requeues_batch_and_does_not_return_agent() {
        let keys = Keys::generate();
        let original_event = EventBuilder::new(Kind::Custom(9), "original")
            .sign_with_keys(&keys)
            .unwrap();
        let new_event = EventBuilder::new(Kind::Custom(9), "new")
            .sign_with_keys(&keys)
            .unwrap();
        assert_ne!(
            original_event.id, new_event.id,
            "test fixture must use two distinct events"
        );
        let channel_id = Uuid::new_v4();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event: original_event.clone(),
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: Some(CancelReason::Steer),
        };

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        // The steer ack handler releases the new event to the queue BEFORE
        // signaling the fallback ControlSignal::Steer that ultimately times
        // out on drain — so it is already queued by the time
        // handle_prompt_result runs.
        queue.push(QueuedEvent {
            edit: None,
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            event: new_event.clone(),
            received_at: std::time::Instant::now(),
            prompt_tag: "test".into(),
        });
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();
        let grace = std::time::Duration::from_secs(5);
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::CancelDrainTimeout(grace),
            batch: Some(batch),
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            None,
            &mut tokio::time::Instant::now(),
        );

        // Batch preserved as a cancelled merge, not dead-lettered — same
        // treatment as a normal `Cancelled` outcome. `handle_prompt_result`
        // already called `mark_complete` internally, releasing the channel.
        // `flush_next()` must merge the already-queued new event with the
        // preserved original: each exactly once, in the correct bucket.
        let requeued = queue.flush_next().expect("batch must be requeued");
        assert_eq!(
            requeued.events.len(),
            1,
            "exactly one new event must be in the regular events bucket"
        );
        assert_eq!(
            requeued.events[0].event.id, new_event.id,
            "the regular events bucket must hold the new (already-queued) event"
        );
        assert_eq!(
            requeued.cancelled_events.len(),
            1,
            "exactly one original event must be in the cancelled_events bucket"
        );
        assert_eq!(
            requeued.cancelled_events[0].event.id, original_event.id,
            "the cancelled_events bucket must hold the original (interrupted) event"
        );
        assert_ne!(
            requeued.events[0].event.id, requeued.cancelled_events[0].event.id,
            "the new and original events must not be the same event"
        );
        assert_eq!(
            requeued.cancel_reason,
            Some(CancelReason::Steer),
            "CancelReason must ride through to the requeued batch"
        );

        // Agent must NOT be back in the idle pool — it was handed to respawn.
        assert_eq!(
            pool.live_count(),
            0,
            "agent must not be returned to the pool after a cancel-drain timeout"
        );
        assert_eq!(
            respawn_tasks.len(),
            1,
            "a respawn task must be spawned for the poisoned agent"
        );

        // The observer payload must be fate-neutral: it names the grace and
        // the process replacement, and must NOT claim the batch was
        // preserved — that claim is false for explicit Stop/removed-channel
        // drops (see the sibling dropped-Stop test below), so the same
        // wording is used regardless of fate.
        let events = observer.snapshot();
        let turn_error = events
            .iter()
            .find(|e| e.kind == "turn_error")
            .expect("exactly one turn_error event must be emitted");
        assert_eq!(
            turn_error.payload["outcome"].as_str().unwrap(),
            "cancel_drain_timeout"
        );
        assert_eq!(
            turn_error.payload["error"].as_str().unwrap(),
            format!("Agent did not stop within {grace:?} after cancellation; the agent process is being replaced."),
            "observer message must name the actual grace and must not claim preservation"
        );
        assert_eq!(
            events.iter().filter(|e| e.kind == "turn_error").count(),
            1,
            "exactly one turn_error event must be emitted"
        );
    }

    /// Explicit Stop (`ControlSignal::Cancel`) on cancel-drain expiry drops
    /// the triggering batch — `requeue_cancelled_batch` returns `None` for
    /// `Cancel`/`Rotate`. The observer payload must be the SAME fate-neutral
    /// text as the preserved-Steer case above: it must never claim work was
    /// preserved when it was intentionally discarded. The poisoned agent is
    /// still respawned exactly as in the preserved case.
    #[tokio::test]
    async fn cancel_drain_timeout_dropped_stop_batch_none_same_neutral_payload() {
        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let observer = ObserverHandle::in_process();
        let grace = std::time::Duration::from_secs(5);
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation {
                channel_id: Uuid::new_v4(),
            }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::CancelDrainTimeout(grace),
            // Explicit Stop already dropped the batch upstream in
            // `classify_control_cancel_failure` — `handle_prompt_result`
            // never sees one to requeue.
            batch: None,
        };

        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            None,
            &mut tokio::time::Instant::now(),
        );

        // No batch to merge — the queue has nothing pending for any channel.
        assert_eq!(
            queue.pending_channels(),
            0,
            "a dropped Stop batch must not leave anything queued"
        );

        // Same respawn treatment as the preserved case: never returned idle.
        assert_eq!(
            pool.live_count(),
            0,
            "agent must not be returned to the pool after a cancel-drain timeout"
        );
        assert_eq!(
            respawn_tasks.len(),
            1,
            "a respawn task must be spawned for the poisoned agent"
        );

        // The observer payload is byte-identical to the preserved-Steer case:
        // fate-neutral, naming the grace, with no preservation claim.
        let events = observer.snapshot();
        let turn_error = events
            .iter()
            .find(|e| e.kind == "turn_error")
            .expect("exactly one turn_error event must be emitted");
        assert_eq!(
            turn_error.payload["outcome"].as_str().unwrap(),
            "cancel_drain_timeout"
        );
        assert_eq!(
            turn_error.payload["error"].as_str().unwrap(),
            format!("Agent did not stop within {grace:?} after cancellation; the agent process is being replaced."),
            "observer message must be fate-neutral even though the batch was dropped"
        );
        assert_eq!(
            events.iter().filter(|e| e.kind == "turn_error").count(),
            1,
            "exactly one turn_error event must be emitted"
        );
    }

    #[tokio::test]
    async fn transport_error_emits_exactly_one_feed_event() {
        let io = AcpError::Io(std::io::Error::other("pipe broke"));
        assert_eq!(turn_errors_emitted_for(PromptOutcome::Error(io)).await, 1);
    }

    #[tokio::test]
    async fn application_error_emits_exactly_one_feed_event() {
        let app = AcpError::IdleTimeout(std::time::Duration::from_secs(1));
        assert_eq!(turn_errors_emitted_for(PromptOutcome::Error(app)).await, 1);
    }

    #[tokio::test]
    async fn indeterminate_project_context_requeues_without_poisoning_agent_or_circuit() {
        let channel_id = Uuid::new_v4();
        let session_scope = scope::SessionScope::Conversation { channel_id };
        let event = EventBuilder::new(Kind::Custom(9), "project work")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let batch = FlushBatch {
            channel_id,
            scope: session_scope.clone(),
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };

        let mut agent = dummy_agent(0).await;
        agent
            .state
            .sessions
            .insert(session_scope.clone(), "healthy-session".into());
        let mut pool = AgentPool::from_slots(vec![None]);
        bind_agent_scope_owner(&mut pool, &mut agent, session_scope.clone());
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(session_scope.clone()),
                turn_id: "indeterminate-project".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(session_scope.clone()),
            turn_id: "indeterminate-project".into(),
            outcome: PromptOutcome::ProjectContextIndeterminate(
                "project context is indeterminate".into(),
            ),
            batch: Some(batch),
        };

        assert!(matches!(
            handle_prompt_result(
                &mut pool,
                &mut queue,
                &config,
                result,
                &mut heartbeat_in_flight,
                &removed_channels,
                &mut crash_history,
                &respawn_tx,
                &mut respawn_tasks,
                None,
                None,
                &mut tokio::time::Instant::now(),
            ),
            LoopAction::Continue
        ));

        let returned = pool.agents_mut()[0]
            .as_ref()
            .expect("healthy agent returns to its slot");
        assert_eq!(
            returned
                .state
                .sessions
                .get(&session_scope)
                .map(String::as_str),
            Some("healthy-session")
        );
        assert_eq!(queue.queued_event_count(channel_id), 1);
        assert!(crash_history[0].crash_times.is_empty());
        assert!(crash_history[0].open_until.is_none());
        assert!(!crash_history[0].respawn_in_flight);
        assert!(respawn_tasks.is_empty());
    }

    // ── is_auth_error classification ───────────────────────────────────────

    #[test]
    fn is_auth_error_matches_reauthenticate_message() {
        let e = acp::AcpError::AgentError {
            code: -32000,
            message: "API Error: OAuth access token has expired. Re-authenticate to continue."
                .to_string(),
            data: None,
        };
        assert!(
            is_auth_error(&e),
            "Re-authenticate variant must be classified as auth error"
        );
    }

    #[test]
    fn is_auth_error_matches_401_message() {
        let e = acp::AcpError::AgentError {
            code: -32000,
            message: "Internal error: API Error: 401 OAuth access token has expired.".to_string(),
            data: None,
        };
        assert!(
            is_auth_error(&e),
            "API Error: 401 variant must be classified as auth error"
        );
    }

    #[test]
    fn is_auth_error_rejects_other_agent_error_message() {
        let e = acp::AcpError::AgentError {
            code: -32601,
            message: "Usage credits required for 1M context — turn on usage credits".to_string(),
            data: None,
        };
        assert!(
            !is_auth_error(&e),
            "usage-credit error must NOT be classified as auth error"
        );
    }

    #[test]
    fn is_auth_error_rejects_transport_errors() {
        let io = acp::AcpError::Io(std::io::Error::other("pipe broke"));
        assert!(
            !is_auth_error(&io),
            "I/O error must not be classified as auth error"
        );
        let timeout = acp::AcpError::WriteTimeout(std::time::Duration::from_secs(5));
        assert!(
            !is_auth_error(&timeout),
            "WriteTimeout must not be classified as auth error"
        );
    }

    // ── auth error dead-letter behavior ────────────────────────────────────

    /// An auth-class `PromptOutcome::Error` must dead-letter immediately
    /// (the batch is never requeued) so the user sees a re-auth hint at once
    /// rather than after 10 futile retries.
    #[tokio::test]
    async fn auth_error_dead_letters_immediately_without_requeueing() {
        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "test")
            .sign_with_keys(&keys)
            .unwrap();
        let channel_id = uuid::Uuid::new_v4();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };

        let auth_error = acp::AcpError::AgentError {
            code: -32000,
            message: "API Error: 401 OAuth access token has expired. Re-authenticate to continue."
                .to_string(),
            data: None,
        };

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = std::collections::HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::Error(auth_error),
            batch: Some(batch),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        // The batch must not be requeued: pending_channels returns 0.
        assert_eq!(
            queue.pending_channels(),
            0,
            "auth error must dead-letter immediately — batch must not be requeued"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "auth error must dead-letter immediately — no events should be pending"
        );
    }

    /// An adapter without agent-full-access fails the same way on every retry
    /// and respawn. The batch is dead-lettered once, and the healthy agent
    /// returns to the pool without a crash record or respawn.
    #[tokio::test]
    async fn unavailable_permission_mode_fails_once_without_respawn_or_requeue() {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "test")
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let channel_id = uuid::Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let batch = FlushBatch {
            channel_id,
            scope: scope.clone(),
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let action = handle_prompt_result(
            &mut pool,
            &mut queue,
            &test_config(),
            PromptResult {
                agent: dummy_agent(0).await,
                source: PromptSource::Channel(scope),
                turn_id: "test-turn-id".to_string(),
                outcome: PromptOutcome::Error(acp::AcpError::PermissionModeUnavailable(
                    "the adapter does not advertise agent-full-access".into(),
                )),
                batch: Some(batch),
            },
            &mut false,
            &HashSet::new(),
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(queue.pending_channels(), 0, "batch must not be requeued");
        assert_eq!(queue.queued_event_count(channel_id), 0);
        assert_eq!(
            pool.live_count(),
            1,
            "the healthy agent returns to the pool"
        );
        assert!(
            respawn_tasks.is_empty(),
            "no respawn for a configuration refusal"
        );
        assert!(crash_history[0].crash_times.is_empty());
        assert!(!crash_history[0].respawn_in_flight);
    }

    /// Run a model-not-found turn failure for `event` through
    /// `handle_prompt_result` and capture the real signed notice it posts.
    async fn capture_model_not_found_notice(
        event: nostr::Event,
        edit: Option<queue::ResolvedEdit>,
    ) -> (nostr::Event, relay::RestClient, uuid::Uuid) {
        capture_model_not_found_notice_with_lookup(event, edit, serde_json::json!([])).await
    }

    /// Like [`capture_model_not_found_notice`], but answers any `/query`
    /// lookup made before the notice with `lookup`.
    async fn capture_model_not_found_notice_with_lookup(
        event: nostr::Event,
        edit: Option<queue::ResolvedEdit>,
        lookup: serde_json::Value,
    ) -> (nostr::Event, relay::RestClient, uuid::Uuid) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            keys: Keys::generate(),
            auth_tag_json: None,
        };
        let channel_id = uuid::Uuid::new_v4();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };

        let raw_error = r#"llm model not found: (gpt-6-astra) 404 Not Found: {"error_code":"NOT_FOUND","message":"'gpt-6-astra' does not exist."}"#;
        let model_error = AcpError::AgentError {
            code: -32002,
            message: raw_error.to_string(),
            data: None,
        };
        let expected_error = model_error.to_string();
        let observer = ObserverHandle::in_process();

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = std::collections::HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome: PromptOutcome::Error(model_error),
            batch: Some(batch),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            Some(observer.clone()),
            Some(&rest),
            &mut tokio::time::Instant::now(),
        );

        // The batch must not be requeued: pending_channels returns 0.
        assert_eq!(
            queue.pending_channels(),
            0,
            "model-not-found must stop immediately — batch must not be requeued"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "model-not-found must stop immediately — no events should be pending"
        );

        assert!(
            pool.agents_mut()[0].is_some(),
            "healthy process remains reusable"
        );
        assert!(respawn_tasks.is_empty());
        let errors: Vec<_> = observer
            .snapshot()
            .into_iter()
            .filter(|event| event.kind == "turn_error")
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].payload["code"], -32002);
        assert_eq!(errors[0].payload["error"], expected_error);

        // Capture the real signed notice sent by handle_prompt_result, without a live relay.
        let notice = read_failure_notice(&listener, &lookup).await;
        (notice, rest, channel_id)
    }

    async fn read_failure_notice(
        listener: &tokio::net::TcpListener,
        lookup: &serde_json::Value,
    ) -> nostr::Event {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let notice: nostr::Event = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let is_lookup = line == "POST /query HTTP/1.1\r\n";
                if !is_lookup {
                    assert_eq!(line, "POST /events HTTP/1.1\r\n");
                }
                let mut content_length = None;
                for _ in 0..64 {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let size = content_length.expect("request Content-Length");
                assert!(size < 65536);
                let mut body = vec![0; size];
                reader.read_exact(&mut body).await.unwrap();
                let reply = if is_lookup { lookup.to_string() } else { "{}".to_string() };
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                if !is_lookup {
                    break serde_json::from_slice(&body).unwrap();
                }
            }
        })
        .await
        .expect("failure notice must be posted on the first failure");
        notice
    }

    #[tokio::test]
    async fn merged_retry_exhaustion_replies_to_each_prompt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            keys: Keys::generate(),
            auth_tag_json: None,
        };
        let channel_id = Uuid::new_v4();
        let root = "ab".repeat(32);
        let events = (0..2)
            .map(|_| BatchEvent {
                event: crate::edit_routing::test_support::message(Some(&root)),
                edit: None,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            })
            .collect();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events,
            cancelled_events: vec![],
            cancel_reason: None,
        };
        assert_ne!(batch.events[0].event.id, batch.events[1].event.id);
        let task = spawn_exhaustion_notices(Some(&rest), &batch, "exhausted".into()).unwrap();
        for prompt in &batch.events {
            let notice = read_failure_notice(&listener, &serde_json::Value::Null).await;
            notice.verify().unwrap();
            let tags = queue::parse_thread_tags(&notice);
            assert_eq!(tags.root_event_id.as_ref(), Some(&root));
            assert_eq!(tags.parent_event_id, Some(prompt.event.id.to_hex()));
        }
        task.await.unwrap();
    }

    #[tokio::test]
    async fn failure_notice_replies_to_fresh_prompt() {
        let event = crate::edit_routing::test_support::message(None);
        let prompt = event.id.to_hex();
        let (notice, _, _) = capture_model_not_found_notice(event, None).await;
        let tags = queue::parse_thread_tags(&notice);
        assert_eq!(tags.root_event_id.as_ref(), Some(&prompt));
        assert_eq!(tags.parent_event_id, Some(prompt));
    }

    #[tokio::test]
    async fn model_not_found_posts_recovery_notice_without_retrying() {
        let keys = Keys::generate();
        let root = nostr::EventId::from_byte_array([0xaa; 32]);
        let parent = nostr::EventId::from_byte_array([0xbb; 32]);
        let event = EventBuilder::new(Kind::Custom(9), "test")
            .tags([
                nostr::Tag::parse(["e", &root.to_hex(), "", "root"]).unwrap(),
                nostr::Tag::parse(["e", &parent.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        let prompt = event.id.to_hex();
        let (notice, rest, channel_id) = capture_model_not_found_notice(event, None).await;
        notice.verify().unwrap();
        assert_eq!(notice.pubkey, rest.keys.public_key());
        assert_eq!(notice.kind, Kind::Custom(9));
        assert_eq!(
            notice.content,
            "⚠️ I couldn't process the last request: the configured model wasn't found at the provider's endpoint. Open agent settings, select a different model from the dropdown, and save your changes. Restart the agent to apply the new configuration, then re-send your request."
        );
        let tags = serde_json::to_value(&notice.tags).unwrap();
        assert!(tags
            .as_array()
            .unwrap()
            .iter()
            .any(|tag| tag[0] == "h" && tag[1] == channel_id.to_string()));
        let threading = queue::parse_thread_tags(&notice);
        assert_eq!(threading.root_event_id, Some(root.to_hex()));
        assert_eq!(threading.parent_event_id, Some(prompt));
    }

    /// A terminal failure for an edit posts into the original's thread, not
    /// at channel top level (the edit's bare `e` tag is not a thread link).
    #[tokio::test]
    async fn failure_notice_for_threaded_edit_posts_in_original_thread() {
        let root = "aa".repeat(32);
        let original = crate::edit_routing::test_support::message(Some(&root));
        let edit = crate::edit_routing::test_support::edit_event(&original.id.to_hex(), &[]);
        let resolved = queue::ResolvedEdit {
            target_event_id: original.id.to_hex(),
            target_thread_tags: queue::parse_thread_tags(&original),
        };
        let (notice, _, _) = capture_model_not_found_notice(edit.clone(), Some(resolved)).await;
        notice.verify().unwrap();
        let threading = queue::parse_thread_tags(&notice);
        assert_eq!(threading.root_event_id, Some(root.clone()));
        assert_eq!(threading.parent_event_id, Some(root));
        assert!(!notice_references(&notice, &edit.id.to_hex()));
    }

    /// A top-level edited message gets its notice as a reply to the original.
    #[tokio::test]
    async fn failure_notice_for_top_level_edit_replies_to_original() {
        let original = crate::edit_routing::test_support::message(None);
        let original_id = original.id.to_hex();
        let edit = crate::edit_routing::test_support::edit_event(&original_id, &[]);
        let resolved = queue::ResolvedEdit {
            target_event_id: original_id.clone(),
            target_thread_tags: queue::parse_thread_tags(&original),
        };
        let (notice, _, _) = capture_model_not_found_notice(edit.clone(), Some(resolved)).await;
        let threading = queue::parse_thread_tags(&notice);
        assert_eq!(threading.root_event_id, Some(original_id.clone()));
        assert_eq!(threading.parent_event_id, Some(original_id));
        assert!(!notice_references(&notice, &edit.id.to_hex()));
    }

    /// An original that was unresolved at admission is looked up again for
    /// the notice. A threaded original then gets the notice in its thread.
    #[tokio::test]
    async fn failure_notice_retries_unresolved_edit_lookup() {
        let root = "aa".repeat(32);
        let original = crate::edit_routing::test_support::message(Some(&root));
        let edit = crate::edit_routing::test_support::edit_event(&original.id.to_hex(), &[]);
        let (notice, _, _) = capture_model_not_found_notice_with_lookup(
            edit.clone(),
            None,
            serde_json::json!([original]),
        )
        .await;
        let threading = queue::parse_thread_tags(&notice);
        assert_eq!(threading.root_event_id, Some(root.clone()));
        assert_eq!(threading.parent_event_id, Some(root));
        assert!(!notice_references(&notice, &edit.id.to_hex()));
    }

    /// If the original still cannot be fetched, the notice must not claim the
    /// edit target as a thread root: the target can itself be a thread reply,
    /// and the relay rejects a root that does not match its real ancestry.
    /// The notice posts at channel top level instead.
    #[tokio::test]
    async fn failure_notice_for_unresolved_edit_claims_no_root() {
        let target = "cc".repeat(32);
        let edit = crate::edit_routing::test_support::edit_event(&target, &[]);
        let (notice, _, _) = capture_model_not_found_notice(edit.clone(), None).await;
        let threading = queue::parse_thread_tags(&notice);
        assert_eq!(threading.root_event_id, None);
        assert_eq!(threading.parent_event_id, None);
        assert!(!notice_references(&notice, &target));
        assert!(!notice_references(&notice, &edit.id.to_hex()));
    }

    fn notice_references(notice: &nostr::Event, event_id: &str) -> bool {
        notice.tags.iter().any(|tag| {
            let values = tag.as_slice();
            values.first().map(String::as_str) == Some("e")
                && values.get(1).map(String::as_str) == Some(event_id)
        })
    }

    /// A non-auth application error (e.g. usage credits) must still follow the
    /// standard requeue path so today's behavior is unchanged.
    #[tokio::test]
    async fn non_auth_application_error_is_requeued() {
        assert_application_error_is_requeued(acp::AcpError::AgentError {
            code: -32000,
            message: "Usage credits required for 1M context".to_string(),
            data: None,
        })
        .await;
    }

    #[tokio::test]
    async fn non_model_resource_not_found_is_requeued() {
        assert_application_error_is_requeued(acp::AcpError::AgentError {
            code: -32002,
            message: "Resource not found: session no longer exists".to_string(),
            data: None,
        })
        .await;
    }

    /// A provider rate limit clears on its own, so it keeps the retry path
    /// even though it arrives as the same internal error as a spent account.
    #[tokio::test]
    async fn structured_rate_limit_is_requeued() {
        assert_application_error_is_requeued(acp::AcpError::AgentError {
            code: -32603,
            message: "Internal error".to_string(),
            data: Some(serde_json::json!({"errorKind": "rate_limit"})),
        })
        .await;
    }

    /// Run one turn that failed because the ChatGPT workspace is out of
    /// credits, in the wire shape codex-acp 2.1.1 reports.
    async fn run_out_of_credits_turn(
        exit_after_inactivity_secs: u64,
    ) -> (LoopAction, EventQueue, AgentPool, tokio::task::JoinSet<()>) {
        run_account_limit_turn(exit_after_inactivity_secs, false, out_of_credits()).await
    }

    /// A ChatGPT workspace out of credits, in the wire shape codex-acp 2.1.1
    /// reports.
    fn out_of_credits() -> acp::AcpError {
        acp::AcpError::AgentError {
            code: -32603,
            message: "Internal error".into(),
            data: Some(serde_json::json!({
                "message": "Your workspace is out of credits. Add credits to continue.",
                "codexErrorInfo": "usageLimitExceeded",
            })),
        }
    }

    /// Run one turn that failed with the account limit `error`. The relay
    /// client points at a closed port, so a spawned failure notice shows the
    /// harness decided to post one.
    async fn run_account_limit_turn(
        exit_after_inactivity_secs: u64,
        account_continuation: bool,
        error: acp::AcpError,
    ) -> (LoopAction, EventQueue, AgentPool, tokio::task::JoinSet<()>) {
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: "http://127.0.0.1:9".into(),
            keys: Keys::generate(),
            auth_tag_json: None,
        };
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "build it")
            .custom_created_at(nostr::Timestamp::from(1_700_000_123))
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let channel_id = uuid::Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let batch = FlushBatch {
            channel_id,
            scope: scope.clone(),
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "out-of-credits".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let mut config = test_config();
        config.exit_after_inactivity_secs = exit_after_inactivity_secs;
        config.account_continuation = account_continuation;
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent: dummy_agent(0).await,
            source: PromptSource::Channel(scope),
            turn_id: "out-of-credits".into(),
            outcome: PromptOutcome::Error(error),
            batch: Some(batch),
        };
        let action = handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut false,
            &HashSet::new(),
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            Some(&rest),
            &mut tokio::time::Instant::now(),
        );
        assert!(
            crash_history[0].crash_times.is_empty(),
            "an account limit is not an agent crash"
        );
        (action, queue, pool, respawn_tasks)
    }

    /// A hosted Sandbox whose model account is out of credits stops instead
    /// of retrying for the whole retry budget while it holds a session slot.
    #[tokio::test]
    async fn hosted_harness_stops_when_model_account_is_out_of_credits() {
        let (action, queue, mut pool, respawn_tasks) = run_out_of_credits_turn(900).await;
        let LoopAction::AccountLimit(exit) = action else {
            panic!("a hosted harness must stop on an account limit");
        };
        assert_eq!(exit.limit, account_limit::AccountLimit::OutOfCredits);
        assert_eq!(queue.pending_channels(), 0, "the batch must not be retried");
        assert!(
            pool.agents_mut()[0].is_some(),
            "the healthy agent is returned"
        );
        assert!(respawn_tasks.is_empty(), "no respawn for an account limit");
    }

    /// A Claude subscription runner whose manager continues the thread
    /// records the failed batch's floor for the continuation; a plain hosted
    /// harness records none.
    #[tokio::test]
    async fn a_continued_runner_records_the_failed_batch_floor() {
        let (action, ..) = run_account_limit_turn(900, true, out_of_credits()).await;
        let LoopAction::AccountLimit(exit) = action else {
            panic!("a hosted harness must stop on an account limit");
        };
        assert!(exit.notice.is_none(), "the manager posts the notice");
        assert_eq!(
            exit.continuation_record(1_700_000_200),
            Some(
                serde_json::json!({"limit": "out_of_credits", "resets_at": null,
                "floor": 1_700_000_123u64})
            )
        );
        let (action, ..) = run_account_limit_turn(900, false, out_of_credits()).await;
        let LoopAction::AccountLimit(exit) = action else {
            panic!("a hosted harness must stop on an account limit");
        };
        assert_eq!(exit.continuation_record(1_700_000_200), None);
        assert!(
            exit.notice.is_some(),
            "a plain hosted harness posts its notice"
        );
    }

    #[tokio::test]
    async fn agy_assistant_text_cannot_continue_on_another_account() {
        let error = acp::AcpError::AgyQuotaNotice("5-hour usage limit reached".into());
        let (action, ..) = run_account_limit_turn(900, true, error).await;
        let LoopAction::AccountLimit(exit) = action else {
            panic!("the session should stop");
        };
        assert_eq!(exit.continuation_record(1_700_000_200), None);
        assert!(exit.notice.is_some());
    }

    /// A held account is not a usage limit the manager continues past, so a
    /// Claude subscription runner still posts the hold notice itself.
    /// Mutation: drop the `AccountOnHold` exclusion from `continued` → no
    /// notice, and an on-hold thread goes silent.
    #[tokio::test]
    async fn an_account_on_hold_still_posts_its_notice_under_continuation() {
        let hold = acp::AcpError::AgentError {
            code: -32603,
            message: "Internal error".into(),
            data: Some(serde_json::json!({"errorKind": "account_on_hold"})),
        };
        let (action, ..) = run_account_limit_turn(900, true, hold).await;
        let LoopAction::AccountLimit(exit) = action else {
            panic!("a hosted harness must stop on an account limit");
        };
        assert_eq!(exit.limit, account_limit::AccountLimit::AccountOnHold);
        assert!(exit.notice.is_some(), "the runner posts the hold notice");
        assert_eq!(exit.continuation_record(1_700_000_200), None);
    }

    /// A local harness (no inactivity exit) reports the limit and keeps
    /// serving; its owner can fix the account without restarting it.
    #[tokio::test]
    async fn local_harness_keeps_running_when_model_account_is_out_of_credits() {
        let (action, queue, _pool, _respawn_tasks) = run_out_of_credits_turn(0).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(queue.pending_channels(), 0, "the batch must not be retried");
    }

    /// The stop path never waits on a stuck notice for longer than its grace.
    #[tokio::test(start_paused = true)]
    async fn account_limit_exit_bounds_the_notice_wait() {
        let exit = AccountLimitExit {
            limit: account_limit::AccountLimit::OutOfCredits,
            notice: Some(tokio::spawn(std::future::pending())),
            floor: None,
        };
        let started = tokio::time::Instant::now();
        exit.wait_for_notice().await;
        assert_eq!(started.elapsed(), ACCOUNT_LIMIT_NOTICE_GRACE);
    }

    #[tokio::test]
    async fn unrelated_agent_exit_and_setup_transport_error_still_requeue() {
        assert_retryable_outcome_is_requeued(PromptOutcome::AgentExited).await;
        assert_application_error_is_requeued(acp::AcpError::AgentError {
            code: -32000,
            message: "TLS handshake timed out".into(),
            data: None,
        })
        .await;
    }

    async fn assert_application_error_is_requeued(error: acp::AcpError) {
        assert_retryable_outcome_is_requeued(PromptOutcome::Error(error)).await;
    }

    async fn assert_retryable_outcome_is_requeued(outcome: PromptOutcome) {
        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "test")
            .sign_with_keys(&keys)
            .unwrap();
        let channel_id = uuid::Uuid::new_v4();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "test-turn-id".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = std::collections::HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "test-turn-id".to_string(),
            outcome,
            batch: Some(batch),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut tokio::time::Instant::now(),
        );

        // Retryable outcome: batch IS requeued (first attempt, retry budget > 0).
        assert_eq!(
            queue.pending_channels(),
            1,
            "retryable outcome must requeue the batch for retry"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            1,
            "retryable outcome must preserve the event for retry"
        );
    }

    #[tokio::test]
    async fn model_downgrade_dead_letters_and_posts_notice_without_replay() {
        for error in [
            acp::AcpError::ModelDowngrade {
                requested: "gemini-4-neon-high".into(),
                served: "3.1-flash-lite-05-2026".into(),
            },
            acp::AcpError::ModelRequestUnverified,
            acp::AcpError::ModelResponseUnverified,
        ] {
            assert_model_notice(error).await;
        }
    }

    async fn assert_model_notice(error: acp::AcpError) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (notice_tx, mut notice_rx) = mpsc::channel::<String>(4);
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = notice_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = tx.send(req).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                        .await;
                });
            }
        });

        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "run neon")
            .sign_with_keys(&keys)
            .unwrap();
        let channel_id = uuid::Uuid::new_v4();
        let batch = FlushBatch {
            channel_id,
            scope: scope::SessionScope::Conversation { channel_id },
            events: vec![BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };

        let agent = dummy_agent(0).await;
        let mut pool = AgentPool::from_slots(vec![None]);
        let task_id = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_id,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: None,
                scope: None,
                turn_id: "downgrade-turn".to_string(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: None,
            },
        );
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let mut config = test_config();
        config.exit_after_inactivity_secs = 900;
        let rest = relay::RestClient {
            http: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            keys,
            auth_tag_json: None,
        };
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let expected = match error {
            acp::AcpError::ModelRequestUnverified => Some("blocked before it reached the provider"),
            acp::AcpError::ModelResponseUnverified => Some("withheld the response"),
            _ => None,
        };
        let result = PromptResult {
            agent,
            source: PromptSource::Channel(scope::SessionScope::Conversation { channel_id }),
            turn_id: "downgrade-turn".to_string(),
            outcome: PromptOutcome::Error(error),
            batch: Some(batch),
        };
        let action = handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            result,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            Some(&rest),
            &mut tokio::time::Instant::now(),
        );
        assert!(
            matches!(action, LoopAction::Continue),
            "model downgrade dead-letters without tearing down hosted sandbox"
        );
        assert_eq!(
            queue.pending_channels(),
            0,
            "model downgrade must NOT requeue/replay the batch"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "model downgrade must drop the batch after notice"
        );
        let posted = tokio::time::timeout(std::time::Duration::from_secs(5), notice_rx.recv())
            .await
            .expect("notice timeout")
            .expect("notice posted");
        if let Some(message) = expected {
            assert!(posted.contains(message), "{posted}");
            assert!(!posted.contains("downgraded"), "{posted}");
        } else {
            assert!(
                posted.contains("gemini-4-neon-high") && posted.contains("3.1-flash-lite-05-2026"),
                "failure notice must identify requested and served models: {posted}"
            );
        }
        server.abort();
    }

    fn queued_test_event(
        channel_id: Uuid,
        scope: &scope::SessionScope,
        content: &str,
    ) -> queue::QueuedEvent {
        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), content)
            .sign_with_keys(&keys)
            .unwrap();
        queue::QueuedEvent {
            channel_id,
            scope: scope.clone(),
            event,
            received_at: std::time::Instant::now(),
            prompt_tag: "test".into(),
            edit: None,
        }
    }

    #[tokio::test]
    async fn stale_completion_does_not_clear_replacement_turn_in_handle_prompt_result() {
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![
            SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            },
            SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            },
        ];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let mut last_activity = tokio::time::Instant::now();

        // Turn A starts and acquires generation 1 lease.
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-a")));
        let lease_a = queue.flush_next_in_flight().expect("turn A lease");
        assert_eq!(lease_a.generation(), 1);

        // Turn A's in-flight deadline expires; turn B arrives and acquires generation 2 lease.
        queue.expire_in_flight_for_test(&scope);
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-b")));
        let lease_b = queue.flush_next_in_flight().expect("turn B lease");
        assert_eq!(lease_b.generation(), 2);

        let mut pool = AgentPool::from_slots(vec![None, None]);
        let task_a = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_a,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-a".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_a),
            },
        );
        let task_b = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_b,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 1,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-b".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_b),
            },
        );

        // Turn A completes late: must NOT clear turn B's in-flight ownership.
        let late_a = PromptResult {
            agent: dummy_agent(0).await,
            source: PromptSource::Channel(scope.clone()),
            turn_id: "turn-a".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            late_a,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut last_activity,
        );
        assert!(
            queue.is_scope_in_flight(&scope),
            "late completion of expired turn A must leave replacement turn B in-flight"
        );

        // A third message queued while turn B is still running must stay blocked behind B.
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-c")));
        assert!(
            queue.flush_next_in_flight().is_none(),
            "turn C must not dispatch while replacement turn B owns the scope"
        );

        // Turn B completes normally and releases the scope, allowing turn C to flush.
        let complete_b = PromptResult {
            agent: dummy_agent(1).await,
            source: PromptSource::Channel(scope.clone()),
            turn_id: "turn-b".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            complete_b,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut last_activity,
        );
        assert!(!queue.is_scope_in_flight(&scope));
        let lease_c = queue
            .flush_next_in_flight()
            .expect("turn C flushes after turn B finishes");
        assert_eq!(lease_c.generation(), 3);
        assert_eq!(
            lease_c.finish(&mut queue),
            queue::InFlightResolution::Applied
        );

        // Stale retryable failure from an expired turn must neither requeue nor clear replacement.
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-a2")));
        let lease_a2 = queue.flush_next_in_flight().expect("turn A2 lease");
        let batch_a2 = lease_a2.batch().clone();
        queue.expire_in_flight_for_test(&scope);
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-b2")));
        let lease_b2 = queue.flush_next_in_flight().expect("turn B2 lease");

        let task_a2 = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_a2,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-a2".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_a2),
            },
        );
        let late_a2_err = PromptResult {
            agent: dummy_agent(0).await,
            source: PromptSource::Channel(scope.clone()),
            turn_id: "turn-a2".into(),
            outcome: PromptOutcome::Error(crate::acp::AcpError::Protocol("stale failure".into())),
            batch: Some(batch_a2),
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            late_a2_err,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut last_activity,
        );
        assert!(
            queue.is_scope_in_flight(&scope),
            "stale retryable error must leave replacement turn B2 in-flight"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "stale retryable error must not requeue expired turn A2"
        );
        assert_eq!(
            lease_b2.finish(&mut queue),
            queue::InFlightResolution::Applied
        );
    }

    #[tokio::test]
    async fn stale_panic_recovery_does_not_clear_replacement_turn_or_typing() {
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        let mut queue = EventQueue::new(config::DedupMode::Queue);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut typing_channels = HashMap::from([(scope.clone(), ThreadTags::default())]);
        let mut crash_history = vec![SlotCircuit {
            crash_times: Vec::new(),
            open_until: None,
            respawn_in_flight: false,
        }];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();

        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-a")));
        let lease_a = queue.flush_next_in_flight().expect("turn A lease");
        let batch_a = lease_a.batch().clone();

        queue.expire_in_flight_for_test(&scope);
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-b")));
        let lease_b = queue.flush_next_in_flight().expect("turn B lease");

        let mut pool = AgentPool::from_slots(vec![None]);
        let task_a = pool
            .join_set
            .spawn(async {
                panic!("simulated late panic on expired turn A");
            })
            .id();
        pool.task_map_mut().insert(
            task_a,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-a".into(),
                recoverable_batch: Some(Arc::new(batch_a)),
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: None,
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_a),
            },
        );
        let join_err = pool
            .join_set
            .join_next()
            .await
            .expect("panicked task result")
            .expect_err("task should panic");

        recover_panicked_agent(
            None,
            &mut pool,
            &mut queue,
            &config,
            join_err,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut typing_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
        );

        assert!(
            queue.is_scope_in_flight(&scope),
            "late panic of expired turn A must not clear replacement turn B"
        );
        assert!(
            typing_channels.contains_key(&scope),
            "late panic of expired turn A must not clear replacement turn B's typing indicator"
        );
        assert_eq!(
            queue.queued_event_count(channel_id),
            0,
            "late panic of expired turn A must not requeue its stale batch"
        );
        assert_eq!(
            lease_b.finish(&mut queue),
            queue::InFlightResolution::Applied
        );
    }

    #[tokio::test]
    async fn delayed_native_steer_ack_does_not_extend_replacement_turn_deadline() {
        let channel_id = Uuid::new_v4();
        let scope = scope::SessionScope::Conversation { channel_id };
        // Short initial in-flight budget so a valid 3600s extension is strictly larger.
        let mut queue = EventQueue::new(config::DedupMode::Queue).with_in_flight_deadline(60);
        let config = test_config();
        let mut heartbeat_in_flight = false;
        let removed_channels = HashSet::new();
        let mut crash_history = vec![
            SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            },
            SlotCircuit {
                crash_times: Vec::new(),
                open_until: None,
                respawn_in_flight: false,
            },
        ];
        let (respawn_tx, _respawn_rx) = mpsc::channel(8);
        let mut respawn_tasks = tokio::task::JoinSet::new();
        let mut last_activity = tokio::time::Instant::now();

        // Turn A starts and owns generation 1.
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-a")));
        let lease_a = queue.flush_next_in_flight().expect("turn A lease");
        assert_eq!(lease_a.generation(), 1);

        let mut pool = AgentPool::from_slots(vec![None, None]);
        let (steer_tx_a, mut steer_rx_a) = mpsc::channel::<pool::SteerRequest>(1);
        let task_a = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_a,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 0,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-a".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: Some(steer_tx_a),
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_a),
            },
        );

        // Dispatch a native steer to Turn A, holding its ack until after Turn A returns.
        let (steer_ack_tx, mut steer_ack_rx) = mpsc::unbounded_channel::<SteerAckEvent>();
        let steer_event_a = queued_test_event(channel_id, &scope, "steer-for-a");
        let steer_batch_event_a = BatchEvent {
            event: steer_event_a.event.clone(),
            prompt_tag: steer_event_a.prompt_tag.clone(),
            received_at: steer_event_a.received_at,
            edit: None,
        };
        assert!(queue.push(steer_event_a));
        assert!(try_native_steer(
            &mut pool,
            &mut queue,
            scope.clone(),
            steer_batch_event_a,
            &steer_ack_tx,
        ));
        let steer_req_a = steer_rx_a.recv().await.expect("turn A received steer");

        // Turn A completes and leaves task_map before its steer ack is delivered.
        let complete_a = PromptResult {
            agent: dummy_agent(0).await,
            source: PromptSource::Channel(scope.clone()),
            turn_id: "turn-a".into(),
            outcome: PromptOutcome::Ok(crate::acp::StopReason::EndTurn),
            batch: None,
        };
        handle_prompt_result(
            &mut pool,
            &mut queue,
            &config,
            complete_a,
            &mut heartbeat_in_flight,
            &removed_channels,
            &mut crash_history,
            &respawn_tx,
            &mut respawn_tasks,
            None,
            None,
            &mut last_activity,
        );
        assert!(!queue.is_scope_in_flight(&scope));

        // Turn B starts on the SAME scope with generation 2.
        assert!(queue.push(queued_test_event(channel_id, &scope, "turn-b")));
        let lease_b = queue.flush_next_in_flight().expect("turn B lease");
        assert_eq!(lease_b.generation(), 2);
        let deadline_b_before = queue
            .in_flight_deadline_for_test(&scope)
            .expect("turn B deadline");

        let (steer_tx_b, mut steer_rx_b) = mpsc::channel::<pool::SteerRequest>(1);
        let task_b = pool.join_set.spawn(async {}).id();
        pool.task_map_mut().insert(
            task_b,
            crate::pool::TaskMeta {
                dispatched: std::time::Instant::now(),
                agent_index: 1,
                channel_id: Some(channel_id),
                scope: Some(scope.clone()),
                turn_id: "turn-b".into(),
                recoverable_batch: None,
                handoff_completion: Default::default(),
                control_tx: None,
                steer_tx: Some(steer_tx_b),
                successful_steer_deliveries: HashSet::new(),
                in_flight_lease: Some(lease_b),
            },
        );

        // Turn A's delayed steer ack finally arrives: must NOT extend Turn B's deadline.
        let _ = steer_req_a.ack_tx.send(pool::SteerAck::Success {
            session_id: "session-a".into(),
        });
        let ack_event_a = steer_ack_rx.recv().await.expect("delayed ack from turn A");
        assert!(!extend_steered_turn_deadline(
            &pool,
            &mut queue,
            &scope,
            ack_event_a.target,
            3600,
        ));
        assert_eq!(
            queue.in_flight_deadline_for_test(&scope),
            Some(deadline_b_before),
            "delayed steer ack from completed turn A must leave turn B's deadline unchanged"
        );

        // A live steer ack targeting Turn B itself DOES extend Turn B's deadline.
        let steer_event_b = queued_test_event(channel_id, &scope, "steer-for-b");
        let steer_batch_event_b = BatchEvent {
            event: steer_event_b.event.clone(),
            prompt_tag: steer_event_b.prompt_tag.clone(),
            received_at: steer_event_b.received_at,
            edit: None,
        };
        assert!(queue.push(steer_event_b));
        assert!(try_native_steer(
            &mut pool,
            &mut queue,
            scope.clone(),
            steer_batch_event_b,
            &steer_ack_tx,
        ));
        let steer_req_b = steer_rx_b.recv().await.expect("turn B received steer");
        let _ = steer_req_b.ack_tx.send(pool::SteerAck::Success {
            session_id: "session-b".into(),
        });
        let ack_event_b = steer_ack_rx.recv().await.expect("live ack from turn B");
        assert!(extend_steered_turn_deadline(
            &pool,
            &mut queue,
            &scope,
            ack_event_b.target,
            3600,
        ));
        let deadline_b_after = queue
            .in_flight_deadline_for_test(&scope)
            .expect("turn B extended deadline");
        assert!(
            deadline_b_after > deadline_b_before,
            "live steer ack for active turn B must extend turn B's deadline"
        );
    }
}

#[cfg(test)]
mod observer_payload_trim_tests {
    use super::*;

    fn event_with_payload(kind: &str, payload: serde_json::Value) -> observer::ObserverEvent {
        observer::ObserverEvent {
            seq: 1,
            timestamp: "2026-06-16T00:00:00Z".to_string(),
            kind: kind.to_string(),
            agent_index: Some(0),
            channel_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
            session_id: Some("sess-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            started_at: None,
            payload,
        }
    }

    fn serialized(event: &observer::ObserverEvent) -> String {
        serde_json::to_string(event).unwrap()
    }

    #[test]
    fn test_under_budget_frame_passes_through_byte_identical() {
        let mut event = event_with_payload("acp_read", serde_json::json!({ "body": "small" }));
        let before = serialized(&event);
        fit_observer_event_to_budget(&mut event);
        assert_eq!(
            serialized(&event),
            before,
            "under-budget frame must not be mutated"
        );
    }

    #[test]
    fn test_single_giant_leaf_is_elided_to_fit_with_envelope_intact() {
        let big = "x".repeat(100_000);
        let mut event = event_with_payload("acp_read", serde_json::json!({ "body": big }));
        fit_observer_event_to_budget(&mut event);

        assert!(
            serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN,
            "frame must fit after trimming"
        );
        // Envelope intact.
        assert_eq!(event.kind, "acp_read");
        assert_eq!(event.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(
            event.channel_id.as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert_eq!(event.seq, 1);

        let leaf = event.payload["body"].as_str().unwrap();
        assert!(
            leaf.starts_with(&"x".repeat(OBSERVER_LEAF_RETAIN_BYTES)),
            "head retained"
        );
        assert!(
            leaf.ends_with(&"x".repeat(OBSERVER_LEAF_RETAIN_BYTES)),
            "tail retained"
        );
        // N in the marker is RAW bytes removed: original len minus retained len.
        let removed = 100_000 - leaf.chars().filter(|c| *c == 'x').count();
        assert!(
            leaf.contains(&format!("…[elided {removed} bytes]…")),
            "marker reports raw bytes removed"
        );
    }

    #[test]
    fn test_multi_block_prompt_retains_every_section_header_after_elision() {
        // The real session/prompt fix: format_prompt now emits one block per
        // section, so the observer payload is params.prompt = [{text: "[Base]…"},
        // {text: "[Agent Memory — core]…"}, … {text: "[Buzz event: …]…<huge>"}].
        // An oversized section is its own leaf, so eliding its body keeps the
        // leaf's head-3000 (which begins with the section's [Header] line) — every
        // header survives, so the desktop "Prompt context" panel counts them all.
        // This is the regression the single-fat-leaf shape caused (the trailing
        // [Buzz event] header fell into the elided middle and the count collapsed
        // to 1).
        let sections = [
            "[Base]\nyou are a helpful agent".to_string(),
            "[Agent Instructions]\npersona text".to_string(),
            "[Agent Memory — core]\nremember this".to_string(),
            "[Context]\nScope: thread".to_string(),
            // The triggering event body, oversized on its own.
            format!("[Buzz event: @mention]\nContent: {}", "E".repeat(90_000)),
        ];
        let block_refs: Vec<&str> = sections.iter().map(String::as_str).collect();
        // Mirror the wire shape build_prompt_params produces: each block is its
        // own {type:"text", text} leaf under params.prompt.
        let prompt_blocks: Vec<serde_json::Value> = block_refs
            .iter()
            .map(|text| serde_json::json!({ "type": "text", "text": text }))
            .collect();
        let mut event = event_with_payload(
            "acp_write",
            serde_json::json!({
                "method": "session/prompt",
                "params": { "sessionId": "sess-1", "prompt": prompt_blocks },
            }),
        );
        assert!(
            serialized(&event).len() > OBSERVER_MAX_PLAINTEXT_LEN,
            "precondition: oversized event body pushes the frame over the cap"
        );

        fit_observer_event_to_budget(&mut event);

        assert!(
            serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN,
            "frame must fit after trimming"
        );
        let blocks = event.payload["params"]["prompt"]
            .as_array()
            .expect("prompt array survives");
        let texts: Vec<&str> = blocks.iter().map(|b| b["text"].as_str().unwrap()).collect();
        for header in [
            "[Base]",
            "[Agent Instructions]",
            "[Agent Memory — core]",
            "[Context]",
            "[Buzz event: @mention]",
        ] {
            assert!(
                texts.iter().any(|t| t.starts_with(header)),
                "section header {header} must survive at the head of its own block"
            );
        }
        // The oversized event body was elided in place (header kept, middle cut).
        let event_block = texts
            .iter()
            .find(|t| t.starts_with("[Buzz event: @mention]"))
            .unwrap();
        assert!(
            event_block.contains("…[elided"),
            "the oversized event body is elided, not dropped"
        );
    }

    #[test]
    fn test_multi_leaf_elides_largest_shrinkable_first_and_stops_when_it_fits() {
        // One leaf alone over the cap; a second smaller-but-still-large leaf.
        // Eliding the biggest should suffice, leaving the smaller intact.
        let mut event = event_with_payload(
            "acp_write",
            serde_json::json!({
                "huge": "a".repeat(90_000),
                "medium": "b".repeat(20_000),
            }),
        );
        fit_observer_event_to_budget(&mut event);

        assert!(serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN);
        assert!(
            event.payload["huge"].as_str().unwrap().contains("…[elided"),
            "the largest leaf is elided"
        );
        assert_eq!(
            event.payload["medium"].as_str().unwrap().len(),
            20_000,
            "the smaller leaf is left untouched once the frame fits"
        );
    }

    #[test]
    fn test_coalesced_chunk_nested_leaf_is_reached_by_recursive_walk() {
        // The coalesced-chunk big leaf lives at params.update.content.text,
        // not a top-level field — the walk must recurse to reach it.
        let big = "z".repeat(80_000);
        let mut event = event_with_payload(
            "session_update",
            serde_json::json!({
                "params": {
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "text": big }
                    }
                }
            }),
        );
        fit_observer_event_to_budget(&mut event);

        assert!(serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN);
        let text = event.payload["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("…[elided"), "nested leaf was elided");
    }

    #[test]
    fn test_many_medium_leaves_terminate_via_stub() {
        // Many leaves each too small to shrink on their own (below 2x retain),
        // collectively over the cap. No leaf can strictly shrink, so the trimmer
        // must terminate via the stub rather than loop forever.
        let leaf = "m".repeat(OBSERVER_LEAF_RETAIN_BYTES); // shorter than head+tail → cannot shrink
        let items: Vec<serde_json::Value> = (0..40)
            .map(|_| serde_json::Value::String(leaf.clone()))
            .collect();
        let mut event = event_with_payload("acp_read", serde_json::json!({ "items": items }));
        assert!(
            serialized(&event).len() > OBSERVER_MAX_PLAINTEXT_LEN,
            "precondition: frame is over the cap"
        );

        fit_observer_event_to_budget(&mut event);

        assert!(serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN);
        assert_eq!(
            event.payload["elided"].as_str().unwrap(),
            "acp_read payload too large",
            "fell back to the stub"
        );
        assert!(event.payload.get("originalBytes").is_some());
    }

    #[test]
    fn test_leaf_too_small_to_shrink_is_not_mutated() {
        // A frame already under budget whose only leaf is below the shrink floor:
        // nothing should change. (Under-budget short-circuits, and even if forced,
        // leaf_shrinks would reject it.)
        let short = "s".repeat(OBSERVER_LEAF_RETAIN_BYTES); // == head; cannot strictly shrink
        assert!(
            !leaf_shrinks(&short),
            "a leaf at the retain floor must not shrink"
        );
        let longer = "L".repeat(OBSERVER_LEAF_RETAIN_BYTES * 2 + 100);
        assert!(leaf_shrinks(&longer), "a clearly larger leaf must shrink");
    }

    #[test]
    fn test_utf8_multibyte_leaf_elides_on_char_boundary() {
        // A leaf of 3-byte chars (… = U+2026) — eliding must land on char
        // boundaries and never panic or produce invalid UTF-8.
        let big: String = "…".repeat(40_000); // 120_000 bytes
        let mut event = event_with_payload("acp_read", serde_json::json!({ "body": big }));
        fit_observer_event_to_budget(&mut event);

        assert!(serialized(&event).len() <= OBSERVER_MAX_PLAINTEXT_LEN);
        let leaf = event.payload["body"].as_str().unwrap();
        // Valid UTF-8 by construction (it's a &str); confirm head/tail are whole
        // multi-byte chars and the marker is present.
        assert!(leaf.starts_with('…'));
        assert!(leaf.ends_with('…'));
        assert!(leaf.contains("[elided"));
    }
}
