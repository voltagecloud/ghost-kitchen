//! The one work account resolution every launch path runs before dispatch
//! (`docs/work-account-routing.md` §Thread pins and launches).
//!
//! A version 1 registration launches as before. A routed registration needs
//! routing enabled, a thread, and an eligible account. The first launch of a
//! thread pins an account with a create-only write; every later launch of
//! that thread, recovery included, uses the pin. Only a usage-limit
//! continuation may change a pin. Nothing here falls back to the developer's
//! profile or API billing.
//!
//! A Claude subscription account serves only its subscriber's own requests
//! (`docs/work-account-routing.md` §Claude Code subscription). Its
//! credential never moves: a launch pinned to it runs as that account's
//! runner, the one Pod that mounts the account's volume.
use std::collections::BTreeMap;

use buzz_backend_kubernetes::{lifecycle, provider::Target, wire};
use buzz_session_control::work_accounts::{
    DataTier, Entry, Fallback, Pool, Route, Selector, Status,
};
use buzz_session_control::{ManagerError, RefusalCode};
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::{
    api::{ListParams, PostParams},
    Api,
};
use nostr::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::mobile_launch::{Registration, RegistrationRouting};
use crate::work_accounts::{hex, AccountToken, CodexBrokerGrant, Store};

/// Label on every thread pin Secret.
pub(crate) const PIN_LABEL: &str = "buzz.voltage.cloud/work-pin";
/// Label naming the worker a pin belongs to, for the owner's editor.
pub(crate) const PIN_WORKER_LABEL: &str = "buzz.voltage.cloud/work-pin-worker";
const PIN_KEY: &str = "pin.json";
/// Pins read by one editor listing.
const MAX_PIN_LIST: u32 = 200;

/// Supported routed work-account subscription providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Provider {
    Claude,
    Codex,
    Gemini,
    Grok,
}

impl Provider {
    /// Every supported subscription provider.
    pub(crate) const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Gemini, Self::Grok];

    /// Parse a wire/stored provider identifier.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "grok" => Some(Self::Grok),
            _ => None,
        }
    }

    /// Canonical lowercase wire/storage spelling.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
        }
    }

    /// Human-readable display name for thread notices.
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini",
            Self::Grok => "Grok",
        }
    }

    /// Kubernetes label keying Pods/Sandboxes running on an account of this provider.
    pub(crate) const fn account_label(self) -> &'static str {
        match self {
            Self::Claude => buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL,
            Self::Codex => buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL,
            Self::Gemini => buzz_backend_kubernetes::GEMINI_ACCOUNT_LABEL,
            Self::Grok => buzz_backend_kubernetes::GROK_ACCOUNT_LABEL,
        }
    }

    /// Providers whose login a tool run by the agent can read today (same UID,
    /// forwarded MCP environment, readable account volume). A non-owner turn on
    /// one of them needs a runner that proves credential isolation.
    pub(crate) const fn tool_readable(self) -> bool {
        match self {
            Self::Claude | Self::Codex => true,
            Self::Gemini | Self::Grok => false,
        }
    }

    /// Providers whose accounts serve only the owner, whatever the runner.
    pub(crate) const fn owner_only(self) -> bool {
        match self {
            Self::Gemini | Self::Grok => true,
            Self::Claude | Self::Codex => false,
        }
    }

    /// Providers a usage-limit continuation can move off.
    pub(crate) const fn continues(self) -> bool {
        match self {
            Self::Claude | Self::Codex | Self::Gemini | Self::Grok => true,
        }
    }

    /// Whether `requester` may run on an entry of this provider. The owner always
    /// may. A shared requester never uses Gemini, and uses Claude and Codex
    /// only on a runner with `credential_isolation`.
    pub(crate) const fn serves(self, requester: Requester, credential_isolation: bool) -> bool {
        match requester {
            Requester::Owner => true,
            Requester::Shared => {
                !self.owner_only() && (credential_isolation || !self.tool_readable())
            }
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `requester` may run on an entry of `provider`. The owner always
/// may. A shared requester never uses Gemini, and uses Claude and Codex
/// only on a runner with `credential_isolation`. The requester never picks
/// the account: this only filters the owner's own list.
pub(crate) fn serves(requester: Requester, provider: Provider, credential_isolation: bool) -> bool {
    provider.serves(requester, credential_isolation)
}

/// The manager's routing switch, from its configuration. Routing is on
/// unless the configuration sets `work_account_routing: false`. Any account
/// the owner connects may route; a provider-reported org is display
/// information only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub(crate) enabled: bool,
    pub(crate) connectors: crate::connectors::Routing,
    /// Launch-local, derived from a verified trigger. Never a wire setting.
    pub(crate) requested: crate::connectors::Apps,
    /// The hosted Claude subscription runner, behind its own switch
    /// (`claude_subscription_routing`). `None` refuses every Claude route.
    pub(crate) claude: Option<ClaudeRunner>,
    /// The runner proves a credential isolation boundary: tools cannot read
    /// the provider login (separate user and mount namespace, or a broker).
    /// Reported by the harness and manager start profile. `false` everywhere
    /// until a runner proves it; a shared turn then never reaches the
    /// owner's Claude or Codex account.
    pub(crate) credential_isolation: bool,
    /// Operator-enrolled pilot workers. They never route automatically.
    pub(crate) private: std::collections::BTreeSet<PublicKey>,
}

impl Policy {
    /// Routing on, with no Claude runner.
    #[cfg(test)]
    pub(crate) fn on() -> Self {
        Self {
            enabled: true,
            claude: None,
            credential_isolation: false,
            connectors: Default::default(),
            requested: Default::default(),
            private: Default::default(),
        }
    }
}

/// The hosted Claude runner's settings, from the manager configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeRunner {
    /// The ServiceAccount a work runner Pod runs as.
    pub(crate) service_account: String,
    /// The ServiceAccount a sign-in runner Pod runs as. It has no AWS role.
    pub(crate) signin_service_account: String,
    /// The StorageClass of account volumes.
    pub(crate) storage_class: String,
    /// The size of one account volume.
    pub(crate) storage_size: String,
    /// Each owner's routed profile: the developer profile without model
    /// credentials. A Claude route of an owner without one is refused.
    pub(crate) profiles: BTreeMap<PublicKey, RoutedProfile>,
    /// Where the routed profiles are read and written. `None` only in
    /// tests that never launch a runner.
    pub(crate) store: ProfileStore,
}

/// One owner's developer profile and the routed copy a runner reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoutedProfile {
    pub(crate) legacy: String,
    pub(crate) routed: String,
    pub(crate) region: String,
}

/// The manager's profile store, for writing routed profiles.
#[derive(Clone, Default)]
pub struct ProfileStore(pub(crate) Option<std::sync::Arc<dyn crate::enroll::ProfileStore>>);

impl std::fmt::Debug for ProfileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "ProfileStore(set)"
        } else {
            "ProfileStore(unset)"
        })
    }
}

impl PartialEq for ProfileStore {
    fn eq(&self, other: &Self) -> bool {
        self.0.is_some() == other.0.is_some()
    }
}

impl Eq for ProfileStore {}

/// Write the owner's routed profile: the developer profile with no model
/// credentials and no Codex login, so a runner can never bill anything but
/// its account's own sign-in. Written only when it differs.
pub(crate) async fn sync_routed_profile(
    store: &ProfileStore,
    profile: &RoutedProfile,
) -> Result<(), Value> {
    let failed = || Refusal::Store.reply(None);
    let store = store.0.as_ref().ok_or_else(failed)?;
    let legacy = store
        .get(&profile.legacy, &profile.region)
        .await
        .map_err(|_| failed())?
        .ok_or_else(|| Refusal::NotEnrolled.reply(None))?;
    let mut value: Value = serde_json::from_str(&legacy.text).map_err(|_| failed())?;
    let object = value.as_object_mut().ok_or_else(failed)?;
    object.remove("codex_login");
    object.insert("models".into(), json!({}));
    let text = zeroize::Zeroizing::new(serde_json::to_string(&value).map_err(|_| failed())?);
    let current = store
        .get(&profile.routed, &profile.region)
        .await
        .map_err(|_| failed())?;
    if current.is_none_or(|current| *current.text != *text) {
        store
            .put(&profile.routed, &profile.region, &text)
            .await
            .map_err(|_| failed())?;
    }
    Ok(())
}

/// Who asked for a launch, for the Claude owner-only rule. The owner, the
/// owner's live delegated gateway, the owner's own scheduled workflow, and
/// the owner's agents are `Owner`. A shared requester is `Shared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Requester {
    Owner,
    Shared,
}

/// Why a routed launch cannot start. Each variant is a fixed, sanitized
/// reason: no alias, org, or credential detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Disabled,
    NeedsThread,
    Unknown,
    ProviderMismatch,
    Revoked,
    OnHold,
    NotEnrolled,
    /// Every entry is exhausted. The earliest known reset, if any.
    Exhausted(Option<u64>),
    Undeliverable,
    /// An agent-signed deploy names another relay spelling than the
    /// worker's routed registration.
    RelayMismatch,
    /// The list selects from the owner's pool, and no ready pool account
    /// matches it.
    PoolUnavailable,
    /// A Claude subscription account serves only its owner's requests, and
    /// no other entry could serve this one.
    OwnerOnly,
    /// No available account is cleared for the worker's data sensitivity tier.
    DataTierDenied,
    /// The Claude route is not enabled on this manager.
    ClaudeDisabled,
    /// The account's runner is serving another thread.
    Busy,
    ContinuationChanged,
    /// The worker routes automatically, and none of the owner's connected
    /// accounts is ready.
    AutoUnavailable,
    Inventory,
    MissingApps,
    Store,
}

impl Refusal {
    /// Every refusal, for looking up a code's fixed text.
    const ALL: [Self; 20] = [
        Self::Disabled,
        Self::NeedsThread,
        Self::Unknown,
        Self::ProviderMismatch,
        Self::Revoked,
        Self::OnHold,
        Self::NotEnrolled,
        Self::Exhausted(None),
        Self::Undeliverable,
        Self::RelayMismatch,
        Self::PoolUnavailable,
        Self::OwnerOnly,
        Self::DataTierDenied,
        Self::ClaudeDisabled,
        Self::Busy,
        Self::ContinuationChanged,
        Self::AutoUnavailable,
        Self::Inventory,
        Self::MissingApps,
        Self::Store,
    ];

    /// The fixed, sanitized reason a final refusal `code` shows in a thread.
    /// `None` for a code that is not a final routing refusal.
    pub(crate) fn notice(code: &RefusalCode) -> Option<&'static str> {
        Self::ALL
            .iter()
            .filter(|refusal| !refusal.retryable())
            .map(Self::parts)
            .find(|(known, _)| known == code)
            .map(|(_, text)| text)
    }

    pub(crate) fn code(&self) -> RefusalCode {
        self.parts().0
    }

    fn retryable(&self) -> bool {
        matches!(self, Self::Store | Self::Busy)
    }

    /// The refusal reply. `entry` is the 1-based list position, when known.
    pub(crate) fn reply(&self, entry: Option<usize>) -> Value {
        let (code, error) = self.parts();
        let mut reply = json!({"ok": false, "code": code, "error": error,
            "retryable": self.retryable()});
        if let Some(entry) = entry {
            reply["entry"] = entry.into();
        }
        if let Self::Exhausted(Some(reset)) = self {
            reply["resets_at"] = (*reset).into();
        }
        reply
    }

    pub(crate) fn parts(&self) -> (RefusalCode, &'static str) {
        match self {
            Self::Disabled => (RefusalCode::WorkAccountRoutingDisabled,
                "This worker uses work accounts, and routing is not enabled on this Sandbox manager. Ask the operator to turn it on, or set this worker to its developer profile in Ghost Kitchen Setup."),
            Self::NeedsThread => (RefusalCode::WorkAccountNeedsThread,
                "A worker that uses work accounts starts only in a Buzz thread."),
            Self::Unknown => (RefusalCode::WorkAccountUnavailable,
                "A work account in this worker's list no longer exists. Update the list in Ghost Kitchen Setup."),
            Self::ProviderMismatch => (RefusalCode::WorkAccountProviderMismatch,
                "A work account in this worker's list belongs to another provider. Update the list in Ghost Kitchen Setup."),
            Self::Revoked => (RefusalCode::WorkAccountRevoked,
                "A work account in this worker's list was revoked. Update the list in Ghost Kitchen Setup."),
            Self::OnHold => (RefusalCode::WorkAccountOnHold,
                "The provider put a work account in this worker's list on hold. Reconnect it in Ghost Kitchen Setup."),
            Self::NotEnrolled => (RefusalCode::WorkAccountNotEnrolled,
                "A work account in this worker's list has no enrolled sign-in. Finish connecting it in Ghost Kitchen Setup."),
            Self::Exhausted(_) => (RefusalCode::WorkAccountsExhausted,
                "Every work account in this worker's list is at its usage limit."),
            Self::Undeliverable => (RefusalCode::WorkAccountUnsupported,
                "This Sandbox manager cannot start this provider's work account yet."),
            Self::RelayMismatch => (RefusalCode::WorkAccountRelayMismatch,
                "This worker uses work accounts on another relay address. Deploy it with its registered relay address."),
            Self::PoolUnavailable => (RefusalCode::WorkAccountsPoolUnavailable,
                "This worker selects from your work account pool, and no ready account in the pool matches. Add or reconnect an account, or change the pool, in Ghost Kitchen Setup."),
            Self::OwnerOnly => (RefusalCode::WorkAccountOwnerOnly,
                "This worker's subscription serves only its owner's own requests, and no other work account in its list can take this one."),
            Self::DataTierDenied => (RefusalCode::WorkAccountDataTierDenied,
                "This work account is not cleared for this worker's data sensitivity tier. Raise the account's tier or lower the worker's tier in Ghost Kitchen Setup."),
            Self::ClaudeDisabled => (RefusalCode::WorkAccountClaudeDisabled,
                "This worker uses a Claude subscription, and Claude subscription routing is not enabled on this Sandbox manager."),
            Self::Busy => (RefusalCode::WorkAccountBusy,
                "Another thread has reserved this worker's Claude subscription. Wait for it to finish or choose another available worker."),
            Self::ContinuationChanged => (RefusalCode::WorkAccountContinuationChanged,
                "Work account routing changed while the thread was waiting. Mention the worker again to start it."),
            Self::Inventory => (RefusalCode::WorkAccountAppsUnknown,
                "I couldn't verify connector access on your available Codex accounts. Retry or check the account connection in Ghost Kitchen Setup."),
            Self::MissingApps => (RefusalCode::WorkAccountAppsMissing,
                "No available Codex account in your routing pool has all the requested apps enabled and accessible. Check the connections in Codex or split the request by app."),
            Self::AutoUnavailable => (RefusalCode::WorkAccountsAutoUnavailable,
                "This worker uses your work accounts automatically, and none of them is ready. Connect or reconnect an account in Ghost Kitchen Setup, or set this worker to its developer profile there."),
            Self::Store => (RefusalCode::WorkAccountStoreFailed,
                "Work account routing could not be read or updated; retry."),
        }
    }
}

/// Check one entry against the owner's store. The account's org never
/// gates a launch.
fn check(route: &Route, store: &Store) -> Result<(), Refusal> {
    check_at(route, store, nostr::Timestamp::now().as_secs())
}

fn check_at(route: &Route, store: &Store, now: u64) -> Result<(), Refusal> {
    let account = store.get(&route.account).ok_or(Refusal::Unknown)?;
    if account.provider != route.provider {
        return Err(Refusal::ProviderMismatch);
    }
    match account.status {
        Status::Revoked => Err(Refusal::Revoked),
        Status::OnHold => Err(Refusal::OnHold),
        Status::Pending => Err(Refusal::NotEnrolled),
        Status::Ready if account.is_token_expired(now) => Err(Refusal::OnHold),
        Status::Ready => Ok(()),
    }
}

/// What a selection reads besides the worker's list: the owner's pool for
/// selector entries and `fallback: pool`, the providers this launch can run,
/// and the thread's spread key.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pooling<'a> {
    /// The owner's tiers, highest priority first. An automatic list passes
    /// the pool it computed ([`crate::auto_routing::auto_pool`]).
    pub(crate) pool: &'a Pool,
    /// What follows an exhausted list.
    pub(crate) fallback: Fallback,
    /// Providers this launch can start ([`compatible_providers`]). A pool
    /// account of any other provider is skipped.
    pub(crate) compatible: &'a [Provider],
    /// Spreads new threads across the free accounts of a tier: the same
    /// thread always gets the same account of the same free set.
    pub(crate) spread: u64,
    /// Required data sensitivity tier for this worker. Accounts whose effective
    /// `max_data_tier` is lower are skipped (and fail closed if none qualifies).
    pub(crate) data_tier: DataTier,
}

/// The spread key of a thread ([`Pooling::spread`]).
pub(crate) fn spread(channel: &str, root: &str) -> u64 {
    let hash = Sha256::digest(format!("work-spread\n{channel}\n{root}").as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&hash[..8]);
    u64::from_be_bytes(bytes)
}

/// What a walk has seen so far, for its refusal when nothing is selected.
#[derive(Debug, Default)]
struct Walk {
    earliest: Option<u64>,
    /// An entry or pool account that the requester may not use.
    skipped: bool,
    /// An entry or pool account whose data tier clearance is too low.
    tier_denied: bool,
    /// An entry or pool account that the requester may use.
    considered: bool,
    busy: bool,
    /// An account skipped because its time-limited Claude token expired.
    expired: bool,
}

impl Walk {
    fn exhausted(&mut self, reset: Option<u64>) {
        self.earliest = match (self.earliest, reset) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    /// Nothing was selected. Every considered account was exhausted or
    /// busy; with none considered, no ready pool account matched.
    fn refusal(self) -> Refusal {
        if self.skipped && !self.considered {
            Refusal::OwnerOnly
        } else if self.tier_denied && !self.considered {
            Refusal::DataTierDenied
        } else if self.busy {
            Refusal::Busy
        } else if self.considered {
            Refusal::Exhausted(self.earliest)
        } else if self.expired {
            Refusal::OnHold
        } else {
            Refusal::PoolUnavailable
        }
    }
}

/// Select from the owner's pool for `selector`: the first tier with a ready,
/// matching account that is neither exhausted nor busy, and within it the
/// free account the thread's spread key picks. Revoked, on-hold, expired, and
/// not-enrolled pool accounts are skipped: a pool is a preference, not a
/// list of named accounts. A tier is passed when none of its matching
/// accounts has capacity: each is exhausted, or a busy Claude runner, as a
/// busy list entry is passed. The walk records a busy runner, so selection
/// refuses with the retryable `Busy` only when no later tier, entry, or
/// fallback has a free account.
#[expect(
    clippy::too_many_arguments,
    reason = "select's inputs, shared by every entry of one walk"
)]
fn from_pool(
    selector: &Selector,
    store: &Store,
    pooling: &Pooling<'_>,
    requester: Requester,
    credential_isolation: bool,
    exhausted: &impl Fn(&str) -> Option<Option<u64>>,
    busy: &impl Fn(&Route) -> bool,
    now: u64,
    walk: &mut Walk,
) -> Option<Route> {
    for tier in &pooling.pool.tiers {
        let mut free = Vec::new();
        for id in tier {
            let Some(account) = store.get(id) else {
                continue;
            };
            let Some(provider) = Provider::parse(&account.provider) else {
                continue;
            };
            if account.status != Status::Ready
                || account.is_token_expired(now)
                || selector
                    .provider
                    .as_deref()
                    .is_some_and(|wanted| wanted != account.provider)
                || !pooling.compatible.contains(&provider)
            {
                continue;
            }
            if !serves(requester, provider, credential_isolation) {
                walk.skipped = true;
                continue;
            }
            if !account.allows_data_tier(pooling.data_tier) {
                walk.tier_denied = true;
                continue;
            }
            walk.considered = true;
            let route = Route {
                provider: account.provider.clone(),
                account: account.id.clone(),
                model: selector.model.clone(),
            };
            match exhausted(&route.account) {
                Some(reset) => walk.exhausted(reset),
                None if busy(&route) => walk.busy = true,
                None => free.push(route),
            }
        }
        if !free.is_empty() {
            let len = u64::try_from(free.len()).unwrap_or(u64::MAX);
            let index = usize::try_from(pooling.spread % len).unwrap_or_default();
            return Some(free.swap_remove(index));
        }
    }
    None
}

/// Select the first entry with quota. `exhausted` returns `Some(reset)` for
/// an account marked exhausted; `busy` is true for a Claude account whose
/// runner serves another thread. Only quota, a busy runner, and an expired
/// Claude token move selection on: any other failing account entry fails the
/// launch, so a revoked first entry never falls through to the second. A
/// selector entry selects from the owner's pool ([`from_pool`]). After the
/// last entry, `fallback: pool` selects from the whole pool the same way.
/// When a busy entry was skipped and no other entry is left, the launch is
/// the retryable `Busy`.
///
/// A shared requester skips every entry [`serves`] refuses: Gemini always,
/// Claude and Codex unless `credential_isolation`. If no other entry is
/// left, the launch is refused.
#[cfg(test)]
pub(crate) fn select(
    routes: &[Entry],
    store: &Store,
    pooling: &Pooling<'_>,
    requester: Requester,
    credential_isolation: bool,
    exhausted: impl Fn(&str) -> Option<Option<u64>>,
    busy: impl Fn(&Route) -> bool,
) -> Result<Route, (Refusal, Option<usize>)> {
    select_at(
        routes,
        store,
        pooling,
        requester,
        credential_isolation,
        exhausted,
        busy,
        nostr::Timestamp::now().as_secs(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "select's inputs plus deterministic clock for expiry checks"
)]
pub(crate) fn select_at(
    routes: &[Entry],
    store: &Store,
    pooling: &Pooling<'_>,
    requester: Requester,
    credential_isolation: bool,
    exhausted: impl Fn(&str) -> Option<Option<u64>>,
    busy: impl Fn(&Route) -> bool,
    now: u64,
) -> Result<Route, (Refusal, Option<usize>)> {
    let mut walk = Walk::default();
    for (index, entry) in routes.iter().enumerate() {
        let route = match entry {
            Entry::Account(route) => route,
            Entry::Select(entry) => {
                let selected = from_pool(
                    &entry.select,
                    store,
                    pooling,
                    requester,
                    credential_isolation,
                    &exhausted,
                    &busy,
                    now,
                    &mut walk,
                );
                match selected {
                    Some(route) => return Ok(route),
                    None => continue,
                }
            }
        };
        if Provider::parse(&route.provider)
            .is_some_and(|provider| !serves(requester, provider, credential_isolation))
        {
            walk.skipped = true;
            continue;
        }
        if store.get(&route.account).is_some_and(|account| {
            account.provider == route.provider
                && account.status == Status::Ready
                && account.is_token_expired(now)
        }) {
            walk.expired = true;
            continue;
        }
        if store.get(&route.account).is_some_and(|account| {
            account.provider == route.provider
                && account.status == Status::Ready
                && !account.allows_data_tier(pooling.data_tier)
        }) {
            walk.tier_denied = true;
            continue;
        }
        walk.considered = true;
        check_at(route, store, now).map_err(|refusal| (refusal, Some(index + 1)))?;
        match exhausted(&route.account) {
            Some(reset) => walk.exhausted(reset),
            None if busy(route) => walk.busy = true,
            None => return Ok(route.clone()),
        }
    }
    if pooling.fallback == Fallback::Pool {
        if let Some(route) = from_pool(
            &Selector::default(),
            store,
            pooling,
            requester,
            credential_isolation,
            &exhausted,
            &busy,
            now,
            &mut walk,
        ) {
            return Ok(route);
        }
    }
    Err((walk.refusal(), None))
}

/// A thread's pinned account. Deliberately holds no credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub(crate) version: u32,
    pub(crate) owner: PublicKey,
    pub(crate) agent: PublicKey,
    pub(crate) relay: String,
    pub(crate) channel_id: String,
    pub(crate) thread_root: String,
    pub(crate) provider: String,
    pub(crate) account: String,
    #[serde(default)]
    pub(crate) model: Option<String>,
    /// `first_launch` today; a usage-limit continuation adds its own reason.
    pub(crate) reason: String,
    pub(crate) pinned_at: u64,
    /// Keep the same access requirement on a usage-limit move.
    #[serde(default, skip_serializing_if = "crate::connectors::Apps::is_empty")]
    pub(crate) apps: crate::connectors::Apps,
}

impl Pin {
    fn route(&self) -> Route {
        Route {
            provider: self.provider.clone(),
            account: self.account.clone(),
            model: self.model.clone(),
        }
    }
}

pub(crate) fn worker_key(owner: PublicKey, agent: PublicKey, relay: &str) -> String {
    hex(&Sha256::digest(format!("work-pin\n{owner}\n{agent}\n{relay}").as_bytes())[..20])
}

/// The pin Secret's name for one thread of one worker.
pub(crate) fn pin_name(
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
    channel: &str,
    root: &str,
) -> String {
    let hash = Sha256::digest(format!(
        "work-pin\n{owner}\n{agent}\n{relay}\n{channel}\n{root}"
    ));
    format!("buzz-work-pin-{}", hex(&hash[..20]))
}

fn is_pin_labelled(secret: &Secret) -> bool {
    secret
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(PIN_LABEL))
        .map(String::as_str)
        == Some("v1")
}

/// The pin in `secret`, if it binds exactly this worker and thread.
fn parse_pin(secret: &Secret, expected: &Pin, name: &str) -> Option<Pin> {
    if !is_pin_labelled(secret) || secret.metadata.name.as_deref() != Some(name) {
        return None;
    }
    let pin: Pin = serde_json::from_slice(&secret.data.as_ref()?.get(PIN_KEY)?.0).ok()?;
    let bound = pin.version == 1
        && pin.owner == expected.owner
        && pin.agent == expected.agent
        && pin.relay == expected.relay
        && pin.channel_id == expected.channel_id
        && pin.thread_root == expected.thread_root
        && pin.route().valid();
    bound.then_some(pin)
}

/// The account a routed launch uses, after its pin is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pinned {
    pub(crate) route: Route,
    /// Refuse a login replacement between inventory and delivery.
    checked_revision: Option<String>,
}

/// Resolve the account of a launch of `saved` in thread `scope`. `None` is a
/// launch that keeps the developer's profile: a worker without a custom list
/// that does not route automatically (`crate::auto_routing`). A routed
/// launch, custom or automatic, returns its pinned account or the refusal
/// reply; it never returns `None`, except for a shared requester of an
/// automatic worker in a thread without a pin, which launches as before.
pub(crate) async fn resolve(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
    scope: &Value,
    requester: Requester,
    expected: Option<&Pinned>,
) -> Result<Option<Pinned>, Value> {
    let mut bound = None;
    resolve_binding(
        client, namespace, policy, saved, scope, requester, expected, &mut bound,
    )
    .await
}

/// [`resolve`], which also reports in `bound` the binding write it made
/// ([`crate::auto_routing::fence`]), if any.
#[expect(
    clippy::too_many_arguments,
    reason = "resolve's inputs plus the binding it reports"
)]
pub(crate) async fn resolve_binding(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
    scope: &Value,
    requester: Requester,
    expected: Option<&Pinned>,
    bound: &mut Option<crate::auto_routing::Binding>,
) -> Result<Option<Pinned>, Value> {
    resolve_binding_with_apps(
        client, namespace, policy, None, saved, scope, requester, expected, bound,
    )
    .await
}

/// [`resolve_binding`] with an optional per-launch connector app override,
/// avoiding cloning the cluster [`Policy`] on every mention with requested apps.
#[expect(
    clippy::too_many_arguments,
    reason = "resolve's inputs plus optional per-launch apps and reported binding"
)]
pub(crate) async fn resolve_binding_with_apps(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    requested: Option<&crate::connectors::Apps>,
    saved: &Registration,
    scope: &Value,
    requester: Requester,
    expected: Option<&Pinned>,
    bound: &mut Option<crate::auto_routing::Binding>,
) -> Result<Option<Pinned>, Value> {
    use crate::auto_routing::{Effective, Setting};
    let thread = scope["channel_id"]
        .as_str()
        .filter(|c| !c.is_empty())
        .zip(scope["thread_root"].as_str().filter(|r| !r.is_empty()));
    let required_tier = saved.effective_data_tier();
    let (routes, loaded, auto_pool, fallback, tier_blocked) = match saved.routing() {
        Some(RegistrationRouting::CustomListV2(custom)) => (
            custom.routes.to_vec(),
            None,
            None,
            custom.policy.fallback,
            false,
        ),
        Some(RegistrationRouting::UnroutedV1 | RegistrationRouting::AutomaticV2(_)) => {
            // Automatic routing covers channel threads. A direct-message session of
            // a worker without a custom list keeps the developer profile, as before,
            // without reading any routing state; an explicit `auto`, like a custom
            // list, needs a thread.
            if thread.is_none() && saved.mode != Some(Setting::Auto) {
                return Ok(None);
            }
            let effective =
                crate::auto_routing::effective(client, namespace, policy, saved).await?;
            let unrouted = |store, live_only| {
                unrouted(
                    client, namespace, saved, thread, store, requester, live_only, policy,
                )
            };
            match effective {
                Effective::Auto {
                    routes,
                    pool,
                    store,
                    tier_blocked,
                } => (
                    routes,
                    Some(store),
                    Some(pool),
                    Fallback::None,
                    tier_blocked,
                ),
                _ if expected.is_some() => return Err(Refusal::ContinuationChanged.reply(None)),
                Effective::Disconnected(store) => return unrouted(Some(store), false).await,
                Effective::Off => return unrouted(None, true).await,
                Effective::Developer => return Ok(None),
            }
        }
        None => return Err(Refusal::Store.reply(None)),
    };
    let auto = loaded.is_some();
    if !policy.enabled {
        return Err(Refusal::Disabled.reply(None));
    }
    let (Some(channel), Some(root)) = (
        scope["channel_id"].as_str().filter(|c| !c.is_empty()),
        scope["thread_root"].as_str().filter(|r| !r.is_empty()),
    ) else {
        return Err(Refusal::NeedsThread.reply(None));
    };
    let store = match loaded {
        Some(store) => store,
        None => Store::load(client.clone(), namespace, saved.owner)
            .await
            .map_err(|_| Refusal::Store.reply(None))?,
    };
    // A custom list selects from the owner's pool and follows its own
    // fallback; an automatic list is one selector over the pool computed for
    // it, with nothing after it.
    let pool = auto_pool.unwrap_or_else(|| store.pool.clone());
    let mut pooling = Pooling {
        pool: &pool,
        fallback,
        compatible: compatible_providers(saved),
        spread: spread(channel, root),
        data_tier: required_tier,
    };
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = pin_name(saved.owner, saved.agent, &saved.relay, channel, root);
    let template = Pin {
        version: 1,
        owner: saved.owner,
        agent: saved.agent,
        relay: saved.relay.clone(),
        channel_id: channel.into(),
        thread_root: root.into(),
        provider: String::new(),
        account: String::new(),
        model: None,
        reason: "first_launch".into(),
        apps: Default::default(),
        pinned_at: nostr::Timestamp::now().as_secs(),
    };
    let read = |secret: Option<Secret>| match secret {
        None => Ok(None),
        Some(secret) => parse_pin(&secret, &template, &name)
            .map(Some)
            .ok_or_else(|| Refusal::Store.reply(None)),
    };
    let now = template.pinned_at;
    let marks = crate::marks::load(client, namespace, saved.owner)
        .await
        .map_err(|()| Refusal::Store.reply(None))?;
    let exhausted = |account: &str| marks.exhausted(account, now);
    let own = (saved.agent, channel, root);
    let existing = api
        .get_opt(&name)
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    // An automatic list holds only owner-only subscriptions. A shared
    // requester keeps the developer profile in a thread without a pin, as
    // before; a pinned thread refuses it below.
    if auto && requester == Requester::Shared && existing.is_none() {
        return Ok(None);
    }
    if let Some(expected) = expected {
        if expected
            .checked_revision
            .as_ref()
            .is_some_and(|revision| *revision != store.revision)
        {
            return Err(Refusal::ContinuationChanged.reply(None));
        }
        let pin = read(existing)?
            .filter(|pin| pin.route() == expected.route && exhausted(&pin.account).is_none())
            .ok_or_else(|| Refusal::ContinuationChanged.reply(None))?;
        return pinned(
            pin,
            &store,
            requester,
            policy.credential_isolation,
            required_tier,
        );
    }
    // A live session of this thread on the developer profile keeps it until
    // it ends: changing its route would refuse its redeploy. Its next
    // session routes automatically.
    let live = if auto {
        live_route(client, namespace, own).await?
    } else {
        None
    };
    if live == Some(None) {
        return Ok(None);
    }
    if auto && existing.is_some() {
        // A pinned thread is bound too: a retry after a failed binding,
        // or a registration that a concurrent unrouted deploy saved since,
        // never launches an unbound worker on the account.
        *bound = crate::auto_routing::fence(client, namespace, saved).await?;
    }
    let current = existing
        .as_ref()
        .map(|secret| parse_pin(secret, &template, &name).ok_or_else(|| Refusal::Store.reply(None)))
        .transpose()?;
    let empty_apps = crate::connectors::Apps::default();
    let required = match current.as_ref() {
        Some(pin) => &pin.apps,
        None if auto && requester == Requester::Owner && policy.connectors.enabled(namespace) => {
            requested.unwrap_or(&policy.requested)
        }
        _ => &empty_apps,
    };
    let filtered;
    let selecting = current
        .as_ref()
        .is_none_or(|pin| exhausted(&pin.account).is_some());
    if !required.is_empty() && (selecting || live.is_none()) {
        if requester != Requester::Owner {
            return Err(Refusal::OwnerOnly.reply(None));
        }
        // A new session of a pinned thread must recheck that account alone.
        // A custom list installed after the first pin must not be bypassed.
        let pinned_pool;
        let candidates = match current.as_ref() {
            Some(pin) if !selecting => {
                check_at(&pin.route(), &store, now).map_err(|refusal| refusal.reply(None))?;
                if !store
                    .get(&pin.account)
                    .is_some_and(|account| account.allows_data_tier(required_tier))
                {
                    return Err(Refusal::DataTierDenied.reply(None));
                }
                pinned_pool = Pool {
                    tiers: vec![vec![pin.account.clone()]],
                };
                &pinned_pool
            }
            _ if auto => &pool,
            _ => return Err(Refusal::ContinuationChanged.reply(None)),
        };
        use crate::connectors::{Check, ProbeError, LOOKUP_TIMEOUT};
        let started = tokio::time::Instant::now();
        let checked = tokio::time::timeout(
            LOOKUP_TIMEOUT,
            policy
                .connectors
                .eligible(namespace, &store, candidates, required, exhausted),
        )
        .await;
        // A reconnect or pool edit invalidates negative evidence as well as
        // matches. Check before logging or returning either outcome.
        let latest = Store::load(client.clone(), namespace, saved.owner).await?;
        let result = if latest.revision != store.revision {
            Err(Check::Unverified(required.clone(), ProbeError::RoutingChanged).reply())
        } else {
            checked.unwrap_or_else(|_| {
                Err(Check::Unverified(required.clone(), ProbeError::Timeout).reply())
            })
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        filtered = match result {
            Ok((pool, failure)) => {
                tracing::info!(
                    namespace, requested = ?required, elapsed_ms,
                    probe_error = failure.map(ProbeError::reason),
                    "connector routing found a matching account"
                );
                pool
            }
            Err(reply) => {
                let code = ManagerError::reply_code(&reply).map(|code| code.metric_label());
                tracing::warn!(
                    namespace,
                    elapsed_ms,
                    code,
                    check = %reply["connector_check"],
                    "connector routing refused launch"
                );
                return Err(reply);
            }
        };
        pooling.pool = &filtered;
    }
    if let (Some(secret), Some(pin)) = (existing, current.as_ref()) {
        // Recovery and later starts keep the pin, even after a list change.
        // Only a usage-limit mark on the pinned account moves it: the
        // thread continues on the next eligible account of the list.
        // The move applies to every requester, within the owner's own list;
        // a requester the pin's provider does not serve is refused first.
        let can_continue = Provider::parse(&pin.provider).is_some_and(|provider| {
            provider.continues() && serves(requester, provider, policy.credential_isolation)
        });
        if !can_continue || exhausted(&pin.account).is_none() {
            return pinned(
                pin.clone(),
                &store,
                requester,
                policy.credential_isolation,
                required_tier,
            );
        }
        check_at(&pin.route(), &store, now).map_err(|refusal| refusal.reply(None))?;
        if auto && routes.is_empty() {
            return Err(if tier_blocked {
                Refusal::DataTierDenied.reply(None)
            } else {
                Refusal::AutoUnavailable.reply(None)
            });
        }
        let busy = busy_accounts(client, namespace, policy, &store, &routes, &pooling, own).await?;
        let route = select_at(
            &routes,
            &store,
            &pooling,
            requester,
            policy.credential_isolation,
            exhausted,
            |route| busy.contains(&route.account),
            now,
        )
        .map_err(|(refusal, entry)| refusal.reply(entry))?;
        // Validate the saved launch and the destination before moving the pin.
        let next = Pinned {
            route,
            checked_revision: (!pin.apps.is_empty()).then(|| store.revision.clone()),
        };
        deliver(client, namespace, policy, saved, scope, &next).await?;
        return repin(
            &api,
            &name,
            secret,
            pin.clone(),
            next.route,
            now,
            &store,
            requester,
            policy.credential_isolation,
            required_tier,
        )
        .await;
    }
    if auto && routes.is_empty() {
        return Err(if tier_blocked {
            Refusal::DataTierDenied.reply(None)
        } else {
            Refusal::AutoUnavailable.reply(None)
        });
    }
    if auto {
        // Bind the worker before its first automatic pin
        // (`auto_routing::fence`).
        *bound = crate::auto_routing::fence(client, namespace, saved).await?;
    }
    let busy = busy_accounts(client, namespace, policy, &store, &routes, &pooling, own).await?;
    let route = select_at(
        &routes,
        &store,
        &pooling,
        requester,
        policy.credential_isolation,
        exhausted,
        |route| busy.contains(&route.account),
        now,
    )
    .map_err(|(refusal, entry)| refusal.reply(entry))?;
    // Never strand a new thread on a provider this launch cannot run.
    // Direct deploys can change the command after the owner saved a list.
    if !Provider::parse(&route.provider)
        .is_some_and(|provider| compatible_providers(saved).contains(&provider))
    {
        return Err(Refusal::ProviderMismatch.reply(None));
    }
    let mut pin = template.clone();
    pin.apps = required.clone();
    pin.provider = route.provider;
    pin.account = route.account;
    pin.model = route.model;
    let mut secret = Secret {
        string_data: Some(BTreeMap::from([(
            PIN_KEY.into(),
            serde_json::to_string(&pin).map_err(|_| Refusal::Store.reply(None))?,
        )])),
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    secret.metadata.name = Some(name.clone());
    secret.metadata.namespace = Some(namespace.into());
    let mut labels = BTreeMap::from([
        (PIN_LABEL.into(), "v1".into()),
        (
            PIN_WORKER_LABEL.into(),
            worker_key(saved.owner, saved.agent, &saved.relay),
        ),
    ]);
    if auto {
        // Tells this pin from a custom list's (`auto_routing::cleared`).
        labels.insert(
            crate::auto_routing::PIN_SOURCE_LABEL.into(),
            crate::auto_routing::PIN_SOURCE_AUTO.into(),
        );
    }
    secret.metadata.labels = Some(labels);
    match api.create(&PostParams::default(), &secret).await {
        Ok(_) => pinned(
            pin,
            &store,
            requester,
            policy.credential_isolation,
            required_tier,
        ),
        // A concurrent launch of this thread pinned first. Use its pin.
        Err(kube::Error::Api(error)) if error.code == 409 => {
            match read(
                api.get_opt(&name)
                    .await
                    .map_err(|_| Refusal::Store.reply(None))?,
            )? {
                Some(pin) if !required.is_empty() && !required.is_subset(&pin.apps) => {
                    Err(Refusal::ContinuationChanged.reply(None))
                }
                Some(pin) => pinned(
                    pin,
                    &store,
                    requester,
                    policy.credential_isolation,
                    required_tier,
                ),
                None => Err(Refusal::Store.reply(None)),
            }
        }
        Err(_) => Err(Refusal::Store.reply(None)),
    }
}

/// A thread launch of a worker that does not route automatically now. A
/// thread its automatic list pinned keeps the pin, so its billing never
/// switches inside a session: after the owner's last account is revoked
/// always (the launch fails with the account's reason), and after the owner
/// chose the developer profile (`live_only`) while the thread's session is
/// live. Any other launch keeps the developer profile.
#[expect(
    clippy::too_many_arguments,
    reason = "one caller; the values are the launch's own and its routing state"
)]
async fn unrouted(
    client: &kube::Client,
    namespace: &str,
    saved: &Registration,
    thread: Option<(&str, &str)>,
    store: Option<Store>,
    requester: Requester,
    live_only: bool,
    policy: &Policy,
) -> Result<Option<Pinned>, Value> {
    let Some((channel, root)) = thread else {
        return Ok(None);
    };
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = pin_name(saved.owner, saved.agent, &saved.relay, channel, root);
    let Some(secret) = api
        .get_opt(&name)
        .await
        .map_err(|_| Refusal::Store.reply(None))?
    else {
        return Ok(None);
    };
    let automatic = secret
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(crate::auto_routing::PIN_SOURCE_LABEL))
        .map(String::as_str)
        == Some(crate::auto_routing::PIN_SOURCE_AUTO);
    // A disconnected owner's thread fails on its automatic pin. A live
    // session keeps any pin it runs on, custom or automatic.
    if !automatic && !live_only {
        return Ok(None);
    }
    let template = Pin {
        version: 1,
        owner: saved.owner,
        agent: saved.agent,
        relay: saved.relay.clone(),
        channel_id: channel.into(),
        thread_root: root.into(),
        provider: String::new(),
        account: String::new(),
        model: None,
        reason: String::new(),
        apps: Default::default(),
        pinned_at: 0,
    };
    let pin = parse_pin(&secret, &template, &name).ok_or_else(|| Refusal::Store.reply(None))?;
    if live_only {
        // Only a session that runs on the pinned account keeps it. A later
        // session on the developer profile, or none, uses the profile.
        let live = live_route(client, namespace, (saved.agent, channel, root)).await?;
        let key = claude_key(&pin.account);
        if key.is_none() || live.flatten().as_deref() != key {
            return Ok(None);
        }
        // The operator switch refuses it: its billing never changes
        // silently, and the switch never delivers an account.
        if !policy.enabled {
            return Err(Refusal::Disabled.reply(None));
        }
    }
    // Read after the live check: a thread whose session ended uses the
    // developer profile even while the account store is unreadable.
    let store = match store {
        Some(store) => store,
        None => Store::load(client.clone(), namespace, saved.owner)
            .await
            .map_err(|_| Refusal::Store.reply(None))?,
    };
    pinned(
        pin,
        &store,
        requester,
        policy.credential_isolation,
        saved.effective_data_tier(),
    )
}

/// The route of this thread's live session: `None` without a Sandbox that
/// has not ended, `Some(None)` for one on the developer profile, and
/// `Some(Some(key))` for one on the account `key`. The Sandbox, not its
/// Pod, is the session: it is live before its Pod exists, and its Pod
/// template carries the account label that admission binds.
async fn live_route(
    client: &kube::Client,
    namespace: &str,
    own: (PublicKey, &str, &str),
) -> Result<Option<Option<String>>, Value> {
    let (agent, channel, root) = own;
    let hex = agent.to_hex();
    let api: Api<kube::core::DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &lifecycle::sandbox_resource());
    let sessions = api
        .list(&ListParams::default().labels(&format!(
            "sandbox.voltage.cloud/agent-pubkey={}",
            &hex[..32]
        )))
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    Ok(sessions
        .items
        .iter()
        .find(|sandbox| {
            lifecycle::annotation(sandbox, lifecycle::ANNOTATION_PUBKEY_FULL) == Some(hex.as_str())
                && lifecycle::Lifecycle::of(sandbox) != lifecycle::Lifecycle::Ended
                && lifecycle::annotation(sandbox, lifecycle::CHANNEL) == Some(channel)
                && lifecycle::annotation(sandbox, lifecycle::THREAD) == Some(root)
        })
        .map(|sandbox| {
            let labels = &sandbox.data["spec"]["podTemplate"]["metadata"]["labels"];
            Provider::ALL
                .into_iter()
                .map(Provider::account_label)
                .find_map(|label| labels[label].as_str().map(str::to_owned))
        }))
}

/// Move a thread's pin off its exhausted account to `route`, replacing only
/// the pin version read. Accept a concurrent move only to the validated route.
#[expect(
    clippy::too_many_arguments,
    reason = "one caller; the values are the pin's read state and its checks"
)]
async fn repin(
    api: &Api<Secret>,
    name: &str,
    secret: Secret,
    current: Pin,
    route: Route,
    now: u64,
    store: &Store,
    requester: Requester,
    isolation: bool,
    required_tier: DataTier,
) -> Result<Option<Pinned>, Value> {
    let mut pin = current.clone();
    pin.provider = route.provider;
    pin.account = route.account;
    pin.model = route.model;
    pin.reason = crate::marks::LimitKind::UsageLimit.as_str().into();
    pin.pinned_at = now;
    let mut next = Secret {
        metadata: secret.metadata.clone(),
        string_data: Some(BTreeMap::from([(
            PIN_KEY.into(),
            serde_json::to_string(&pin).map_err(|_| Refusal::Store.reply(None))?,
        )])),
        type_: secret.type_.clone(),
        ..Default::default()
    };
    next.metadata.managed_fields = None;
    match api.replace(name, &PostParams::default(), &next).await {
        Ok(_) => pinned(pin, store, requester, isolation, required_tier),
        Err(kube::Error::Api(error)) if error.code == 409 => {
            let moved = api
                .get_opt(name)
                .await
                .map_err(|_| Refusal::Store.reply(None))?
                .and_then(|secret| parse_pin(&secret, &current, name))
                .filter(|moved| moved.route() == pin.route() && moved.apps == pin.apps)
                .ok_or_else(|| Refusal::ContinuationChanged.reply(None))?;
            pinned(moved, store, requester, isolation, required_tier)
        }
        Err(_) => Err(Refusal::Store.reply(None)),
    }
}

/// Check a pinned account again. A pin never falls through to another
/// entry, a shared requester reaches a thread pinned to Claude or Codex
/// only on a runner with `credential_isolation`, never one pinned to Gemini
/// or Grok, and the pinned account must remain cleared for `required_tier`.
fn pinned(
    pin: Pin,
    store: &Store,
    requester: Requester,
    credential_isolation: bool,
    required_tier: DataTier,
) -> Result<Option<Pinned>, Value> {
    let route = pin.route();
    if Provider::parse(&route.provider)
        .is_some_and(|provider| !serves(requester, provider, credential_isolation))
    {
        return Err(Refusal::OwnerOnly.reply(None));
    }
    check(&route, store).map_err(|refusal| refusal.reply(None))?;
    if !store
        .get(&route.account)
        .is_some_and(|account| account.allows_data_tier(required_tier))
    {
        return Err(Refusal::DataTierDenied.reply(None));
    }
    Ok(Some(Pinned {
        route,
        checked_revision: (!pin.apps.is_empty()).then(|| store.revision.clone()),
    }))
}

/// How a Codex work account authenticates in an agent pod: either a
/// per-account refresh broker grant (`BUZZ_ROUTED_CODEX_GRANT`) or a legacy
/// workspace access token (`BUZZ_ROUTED_CODEX_TOKEN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexCredential {
    Token(AccountToken),
    Grant(CodexBrokerGrant),
}

/// How a routed launch reaches its account. Login values redact Debug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    Codex {
        key: String,
        service_account: String,
        profile: String,
        credential: CodexCredential,
        model: Option<String>,
        effort: Option<String>,
        policy_active: bool,
        admission: Admission,
    },
    Gemini {
        key: String,
        login: crate::work_accounts::GeminiLogin,
        model: Option<String>,
        effort: Option<String>,
        policy_active: bool,
        admission: Admission,
    },
    Grok {
        key: String,
        login: crate::work_accounts::GrokLogin,
        model: Option<String>,
        effort: Option<String>,
        policy_active: bool,
        admission: Admission,
    },
    Claude {
        key: String,
        service_account: String,
        profile: String,
        /// The runner proves credential isolation, so it keeps the sharing
        /// manager and admits shared turns.
        isolated: bool,
        /// When set, delivers the shared Claude subscription setup token
        /// (`sk-ant-oat01-...`) via the pod's launch Secret without mounting
        /// a 1-pod EBS PVC or taking the `runner_busy` lock.
        token: Option<AccountToken>,
        model: Option<String>,
        effort: Option<String>,
        policy_active: bool,
        admission: Admission,
    },
}

/// What a delivery re-checks at credential admission
/// ([`buzz_backend_kubernetes::provider::CredentialGate`]): the pinned route
/// of `owner`'s store, and the exact sign-in delivered for Gemini, Codex, or
/// token-shared Claude.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Admission {
    owner: PublicKey,
    route: Route,
    required_tier: DataTier,
    /// Optional worker identity `(agent, relay)` used to re-read any live
    /// registration tier raise before credential delivery.
    worker: Option<(PublicKey, String)>,
    login: Option<crate::work_accounts::GeminiLogin>,
    grok_login: Option<crate::work_accounts::GrokLogin>,
    codex: Option<AccountToken>,
    codex_grant: Option<CodexBrokerGrant>,
    claude_token: Option<AccountToken>,
}

impl Admission {
    /// Refuse unless the route is still ready in the owner's current store,
    /// still cleared for the greater of the launch snapshot's `required_tier`
    /// and the worker's live registration `data_tier`, and still holds the
    /// delivered sign-in. Runs after the launch's Sandbox exists; revocation
    /// lists Sandboxes after its store write ([`revoked_sessions`]), so one of
    /// the two always sees the other.
    pub(crate) async fn admit(
        &self,
        client: &kube::Client,
        namespace: &str,
    ) -> Result<(), wire::ProviderError> {
        let refuse = |refusal: Refusal| {
            let (code, error) = refusal.parts();
            wire::ProviderError::from(format!("{code}: {error}"))
        };
        let mut effective_required = self.required_tier;
        if let Some((agent, relay)) = &self.worker {
            let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
            let reg_name = Registration::name(self.owner, *agent, relay);
            let live_secret = api
                .get_opt(&reg_name)
                .await
                .map_err(|_| refuse(Refusal::Store))?;
            if let Some(secret) = live_secret {
                let live_reg: Registration = secret
                    .data
                    .as_ref()
                    .and_then(|data| data.get(crate::mobile_launch::DATA_KEY))
                    .and_then(|data| serde_json::from_slice(&data.0).ok())
                    .ok_or_else(|| refuse(Refusal::Store))?;
                if !crate::mobile_launch::labelled(&secret, &live_reg)
                    || live_reg.owner != self.owner
                    || live_reg.agent != *agent
                    || live_reg.relay != *relay
                {
                    return Err(refuse(Refusal::Store));
                }
                effective_required = effective_required.max(live_reg.effective_data_tier());
            }
        }
        let store = Store::load(client.clone(), namespace, self.owner)
            .await
            .map_err(|_| refuse(Refusal::Store))?;
        check(&self.route, &store).map_err(refuse)?;
        if !store
            .get(&self.route.account)
            .is_some_and(|account| account.allows_data_tier(effective_required))
        {
            return Err(refuse(Refusal::DataTierDenied));
        }
        if self.codex.is_some()
            && store
                .get(&self.route.account)
                .and_then(|a| a.worker_token())
                != self.codex.as_ref()
        {
            return Err(refuse(Refusal::NotEnrolled));
        }
        if self.codex_grant.is_some()
            && store.get(&self.route.account).and_then(|a| a.codex_grant())
                != self.codex_grant.as_ref()
        {
            return Err(refuse(Refusal::NotEnrolled));
        }
        if self.claude_token.is_some()
            && store
                .get(&self.route.account)
                .and_then(|a| a.claude_token())
                != self.claude_token.as_ref()
        {
            return Err(refuse(Refusal::NotEnrolled));
        }
        if self.login.is_some()
            && store
                .get(&self.route.account)
                .and_then(|account| account.gemini_login.as_ref())
                != self.login.as_ref()
        {
            return Err(refuse(Refusal::NotEnrolled));
        }
        if self.grok_login.is_some()
            && store
                .get(&self.route.account)
                .and_then(|account| account.grok_login.as_ref())
                != self.grok_login.as_ref()
        {
            return Err(refuse(Refusal::NotEnrolled));
        }
        Ok(())
    }

    fn gate(
        &self,
        client: &kube::Client,
        namespace: &str,
    ) -> buzz_backend_kubernetes::provider::CredentialGate {
        let (admission, client, namespace) = (self.clone(), client.clone(), namespace.to_owned());
        buzz_backend_kubernetes::provider::CredentialGate::new(move || {
            let (admission, client, namespace) =
                (admission.clone(), client.clone(), namespace.clone());
            async move { admission.admit(&client, &namespace).await }
        })
    }
}

/// Variables a Claude runner must never inherit from the request: any of
/// them would bill something other than the account's own sign-in, or admit
/// turns that are not the owner's.
const RUNNER_STRIPPED: &[&str] = &[
    "BUZZ_ACP_SHARING_MANAGER",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CONFIG_DIR",
    "BUZZ_DEVELOPER_PROFILE_ARN",
    "XAI_API_KEY",
    "GROK_API_KEY",
    "GROK_TOKEN",
    "GROK_HOME",
    "GROK_AGENT_SECRET",
    buzz_backend_kubernetes::CLAUDE_LAUNCH_TOKEN,
    buzz_backend_kubernetes::CLAUDE_RUNNER,
    buzz_backend_kubernetes::CODEX_LAUNCH_GRANT,
    buzz_backend_kubernetes::GROK_LAUNCH_LOGIN,
];

/// The subscription provider whose harness a launch command runs, if any.
/// A routed launch of any of these harnesses can run on an account of any of
/// these providers: delivery replaces the harness with the account's own
/// ([`Delivery::apply`]), so a worker is never bound to one subscription.
pub(crate) fn harness_provider(command: Option<&str>) -> Option<Provider> {
    match command.and_then(|cmd| cmd.rsplit('/').next()) {
        Some("claude-agent-acp") => Some(Provider::Claude),
        Some("codex-acp" | "codex") => Some(Provider::Codex),
        Some("agy") => Some(Provider::Gemini),
        Some("grok") => Some(Provider::Grok),
        _ => None,
    }
}

/// The harness provider of a command that a Claude or Codex delivery can
/// replace, or the provider-mismatch refusal.
fn switchable(command: Option<&str>) -> Result<Provider, Value> {
    harness_provider(command).ok_or_else(|| Refusal::ProviderMismatch.reply(None))
}

/// Which account types this launch can use, independent of enrollment or quota.
/// The order editor and first pin must agree with the checks in [`deliver`].
/// The worker's own provider comes first.
pub(crate) fn compatible_providers(saved: &Registration) -> &'static [Provider] {
    let launch = &saved.payload["launch"];
    match harness_provider(launch["command"].as_str()) {
        Some(Provider::Codex) => &[
            Provider::Codex,
            Provider::Claude,
            Provider::Gemini,
            Provider::Grok,
        ],
        Some(Provider::Claude) => &[
            Provider::Claude,
            Provider::Codex,
            Provider::Gemini,
            Provider::Grok,
        ],
        Some(Provider::Gemini) => &[
            Provider::Gemini,
            Provider::Claude,
            Provider::Codex,
            Provider::Grok,
        ],
        Some(Provider::Grok) => &[
            Provider::Grok,
            Provider::Claude,
            Provider::Codex,
            Provider::Gemini,
        ],
        None if launch.is_object() => &[Provider::Gemini, Provider::Grok],
        None => &[],
    }
}

/// Environment variables that set a harness's model. A model saved for one
/// provider never reaches another provider's harness.
const MODEL_KEYS: &[&str] = &["BUZZ_ACP_MODEL", "ANTHROPIC_MODEL", "BUZZ_AGENT_MODEL"];
/// Environment variable that sets ACP reasoning effort (`buzz-acp`).
const EFFORT_KEY: &str = "BUZZ_ACP_EFFORT_LEVEL";

/// The model a routed launch runs: explicit route/selector override, then
/// owner `model_policy[level][provider]` when active, else the worker's own
/// model when the account's provider runs the worker's own harness, else the
/// provider's default. Scrubs stale model settings from `maps` whenever a
/// policy/override applies or the harness switched providers.
fn route_model(
    resolved: Option<&String>,
    own_harness: bool,
    policy_active: bool,
    maps: &mut [&mut BTreeMap<String, String>],
) -> Option<String> {
    if resolved.is_some() || !own_harness || policy_active {
        for map in maps.iter_mut() {
            map.retain(|name, _| !MODEL_KEYS.iter().any(|key| name.eq_ignore_ascii_case(key)));
        }
    }
    resolved.cloned()
}

/// The reasoning effort a routed launch runs: `model_policy[level][provider]`
/// when active, else the worker's own `BUZZ_ACP_EFFORT_LEVEL` on the same
/// harness, else provider default. Scrubs stale effort settings when policy
/// is active or switching providers.
fn route_effort(
    resolved: Option<&String>,
    own_harness: bool,
    policy_active: bool,
    maps: &mut [&mut BTreeMap<String, String>],
) -> Option<String> {
    if resolved.is_some() || !own_harness || policy_active {
        for map in maps.iter_mut() {
            map.retain(|name, _| !name.eq_ignore_ascii_case(EFFORT_KEY));
        }
    }
    resolved.cloned()
}

// Reconstruct the provider and its owner-only policy at the managed boundary.
// Neither the live request nor the saved environment chooses a login.
fn strip_codex_overrides(map: &mut BTreeMap<String, String>) {
    map.retain(|name, _| {
        let name = name.to_ascii_uppercase();
        ![
            "CODEX_",
            "OPENAI_",
            "XAI_",
            "GROK_",
            "BUZZ_WORKER_",
            "BUZZ_ACP_RESPOND_TO",
            "BUZZ_ROUTED_",
            "LD_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            && !RUNNER_STRIPPED.contains(&name.as_str())
            && !matches!(
                name.as_str(),
                "BUZZ_ACP_AGENT_ARGS"
                    | "BUZZ_ACP_AGENT_COMMAND"
                    | "BUZZ_ACP_LAUNCH_PREFIX"
                    | "BUZZ_CLAUDE_SUBSCRIPTION_RUNNER"
                    | "BUZZ_CODEX_SUBSCRIPTION_RUNNER"
                    | "BUZZ_ACP_MCP_FORWARD_ENV"
                    | "GEMINI_API_KEY"
                    | "GOOGLE_API_KEY"
                    | "OPENROUTER_API_KEY"
                    | "AGY_ADC_AUTH"
                    | "PATH"
                    | "HOME"
            )
    });
}

impl Delivery {
    /// Bind the launch to its runner. The manager's target decides the
    /// ServiceAccount, volume, and profile; the request keeps none of the
    /// variables in [`RUNNER_STRIPPED`]. A pilot private worker never runs
    /// on a Claude subscription.
    pub(crate) fn apply(
        &self,
        request: &mut wire::Request,
        target: &mut Target,
    ) -> Result<(), Value> {
        let (wire::Request::Deploy(deploy), Some(mut managed)) = (request, target.as_managed_mut())
        else {
            return Err(Refusal::Undeliverable.reply(None));
        };
        let (Self::Gemini { admission, .. }
        | Self::Grok { admission, .. }
        | Self::Claude { admission, .. }
        | Self::Codex { admission, .. }) = self;
        *managed.gate = Some(admission.gate(managed.client, managed.namespace));
        if managed
            .defaults()
            .get("service_account")
            .and_then(Value::as_str)
            .is_some_and(|account| account.starts_with("silverbullet-"))
        {
            return Err(Refusal::Undeliverable.reply(None));
        }
        let (defaults, env) = managed.defaults_and_env_mut();
        if let Self::Codex {
            key,
            service_account,
            profile,
            credential,
            model,
            effort,
            policy_active,
            ..
        } = self
        {
            let launch = deploy
                .agent
                .launch
                .as_mut()
                .ok_or_else(|| Refusal::ProviderMismatch.reply(None))?;
            let harness = switchable(launch.command.as_deref())?;
            launch.command = Some("codex-acp".into());
            launch.args.clear();
            deploy.agent.respond_to = Some("owner-only".into());
            deploy.agent.respond_to_allowlist = None;
            let mut maps = [
                &mut launch.env,
                &mut launch.policy_env,
                &mut deploy.agent.env_vars,
                &mut *env,
            ];
            for map in maps.iter_mut() {
                strip_codex_overrides(map);
            }
            let resolved_model = route_model(
                model.as_ref(),
                harness == Provider::Codex,
                *policy_active,
                &mut maps,
            );
            let resolved_effort = route_effort(
                effort.as_ref(),
                harness == Provider::Codex,
                *policy_active,
                &mut maps,
            );
            if let Some(model) = resolved_model {
                env.insert("BUZZ_ACP_MODEL".into(), model);
            }
            if let Some(effort) = resolved_effort {
                env.insert(EFFORT_KEY.into(), effort);
            }
            defaults.insert("service_account".into(), service_account.clone().into());
            defaults.insert("codex_account".into(), key.clone().into());
            if let Some(options) = defaults
                .get_mut("pod_options")
                .and_then(Value::as_object_mut)
            {
                options.insert("enable_subagents".into(), false.into());
            }
            env.insert("BUZZ_DEVELOPER_PROFILE_ARN".into(), profile.clone());
            env.insert(buzz_backend_kubernetes::CODEX_RUNNER.into(), "1".into());
            match credential {
                CodexCredential::Token(token) => {
                    env.remove(buzz_backend_kubernetes::CODEX_LAUNCH_GRANT);
                    env.insert(
                        buzz_backend_kubernetes::CODEX_LAUNCH_TOKEN.into(),
                        token.value().to_owned(),
                    );
                }
                CodexCredential::Grant(grant) => {
                    env.remove(buzz_backend_kubernetes::CODEX_LAUNCH_TOKEN);
                    let payload =
                        serde_json::to_string(grant).map_err(|_| Refusal::Store.reply(None))?;
                    env.insert(buzz_backend_kubernetes::CODEX_LAUNCH_GRANT.into(), payload);
                }
            }
            env.insert("BUZZ_ACP_ACCOUNT_CONTINUATION".into(), "true".into());
            return Ok(());
        }
        if let Self::Gemini {
            key,
            login,
            model,
            effort,
            policy_active,
            ..
        } = self
        {
            let launch = deploy
                .agent
                .launch
                .as_mut()
                .ok_or_else(|| Refusal::Undeliverable.reply(None))?;
            let harness = harness_provider(launch.command.as_deref());
            launch.command = Some("/usr/local/bin/agy".into());
            launch.args = vec!["acp".into(), "--disable-telemetry".into()];
            deploy.agent.respond_to = Some("owner-only".into());
            deploy.agent.respond_to_allowlist = None;
            let strip = |map: &mut BTreeMap<String, String>| {
                map.retain(|name, _| {
                    !["AGY_", "GEMINI_", "GOOGLE_", "ANTIGRAVITY_", "BUZZ_WORKER_"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                        && !matches!(
                            name.as_str(),
                            "BUZZ_ACP_SHARING_MANAGER"
                                | "BUZZ_ACP_AGENT_ARGS"
                                | "BUZZ_ACP_AGENT_COMMAND"
                                | "DBUS_SESSION_BUS_ADDRESS"
                        )
                });
            };
            strip(&mut launch.env);
            strip(&mut launch.policy_env);
            strip(&mut deploy.agent.env_vars);
            env.remove("BUZZ_ACP_SHARING_MANAGER");
            // Gemini delivery always replaces the command, so only a model
            // saved for agy itself stays without an entry model or policy.
            let mut maps = [
                &mut launch.env,
                &mut launch.policy_env,
                &mut deploy.agent.env_vars,
                &mut *env,
            ];
            let resolved_model = route_model(
                model.as_ref(),
                harness == Some(Provider::Gemini),
                *policy_active,
                &mut maps,
            );
            let resolved_effort = route_effort(
                effort.as_ref(),
                harness == Some(Provider::Gemini),
                *policy_active,
                &mut maps,
            );
            if let Some(model) = resolved_model {
                env.insert("BUZZ_ACP_MODEL".into(), model);
            }
            if let Some(effort) = resolved_effort {
                env.insert(EFFORT_KEY.into(), effort);
            }
            env.insert(
                buzz_backend_kubernetes::GEMINI_LAUNCH_LOGIN.into(),
                login.value().to_owned(),
            );
            env.insert("BUZZ_ACP_ACCOUNT_CONTINUATION".into(), "true".into());
            defaults.insert("gemini_account".into(), key.clone().into());
            if let Some(options) = defaults
                .get_mut("pod_options")
                .and_then(Value::as_object_mut)
            {
                options.insert("enable_subagents".into(), false.into());
            }
            return Ok(());
        }
        if let Self::Grok {
            key,
            login,
            model,
            effort,
            policy_active,
            ..
        } = self
        {
            let launch = deploy
                .agent
                .launch
                .as_mut()
                .ok_or_else(|| Refusal::Undeliverable.reply(None))?;
            let harness = harness_provider(launch.command.as_deref());
            launch.command = Some("/usr/local/bin/grok".into());
            launch.args = vec![
                "agent".into(),
                "--always-approve".into(),
                "--no-leader".into(),
                "stdio".into(),
            ];
            deploy.agent.respond_to = Some("owner-only".into());
            deploy.agent.respond_to_allowlist = None;
            let strip = |map: &mut BTreeMap<String, String>| {
                map.retain(|name, _| {
                    !["XAI_", "GROK_", "BUZZ_WORKER_"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                        && !matches!(
                            name.as_str(),
                            "BUZZ_ACP_SHARING_MANAGER"
                                | "BUZZ_ACP_AGENT_ARGS"
                                | "BUZZ_ACP_AGENT_COMMAND"
                                | "DBUS_SESSION_BUS_ADDRESS"
                        )
                });
            };
            strip(&mut launch.env);
            strip(&mut launch.policy_env);
            strip(&mut deploy.agent.env_vars);
            env.remove("BUZZ_ACP_SHARING_MANAGER");
            let mut maps = [
                &mut launch.env,
                &mut launch.policy_env,
                &mut deploy.agent.env_vars,
                &mut *env,
            ];
            let resolved_model = route_model(
                model.as_ref(),
                harness == Some(Provider::Grok),
                *policy_active,
                &mut maps,
            );
            let resolved_effort = route_effort(
                effort.as_ref(),
                harness == Some(Provider::Grok),
                *policy_active,
                &mut maps,
            );
            if let Some(model) = resolved_model {
                env.insert("BUZZ_ACP_MODEL".into(), model);
            }
            if let Some(effort) = resolved_effort {
                env.insert(EFFORT_KEY.into(), effort);
            }
            env.insert(
                buzz_backend_kubernetes::GROK_LAUNCH_LOGIN.into(),
                login.value().to_owned(),
            );
            env.insert("BUZZ_ACP_ACCOUNT_CONTINUATION".into(), "true".into());
            defaults.insert("grok_account".into(), key.clone().into());
            if let Some(options) = defaults
                .get_mut("pod_options")
                .and_then(Value::as_object_mut)
            {
                options.insert("enable_subagents".into(), false.into());
            }
            return Ok(());
        }
        let Self::Claude {
            key,
            service_account,
            profile,
            isolated,
            token,
            model,
            effort,
            policy_active,
            ..
        } = self
        else {
            unreachable!("Gemini delivery handled above");
        };
        let launch = deploy
            .agent
            .launch
            .as_mut()
            .ok_or_else(|| Refusal::ProviderMismatch.reply(None))?;
        let harness = switchable(launch.command.as_deref())?;
        if harness != Provider::Claude {
            launch.command = Some("claude-agent-acp".into());
            launch.args.clear();
        }
        let mut maps = [
            &mut launch.env,
            &mut launch.policy_env,
            &mut deploy.agent.env_vars,
            &mut *env,
        ];
        if harness != Provider::Claude {
            // Another harness's own settings stay off a Claude runner, at
            // every tier that cross-provider delivery scrubs.
            for map in maps.iter_mut() {
                map.retain(|name, _| {
                    let name = name.to_ascii_uppercase();
                    !name.starts_with("CODEX_")
                        && !name.starts_with("OPENAI_")
                        && !name.starts_with("XAI_")
                        && !name.starts_with("GROK_")
                });
            }
        }
        let resolved_model = route_model(
            model.as_ref(),
            harness == Provider::Claude,
            *policy_active,
            &mut maps,
        );
        let resolved_effort = route_effort(
            effort.as_ref(),
            harness == Provider::Claude,
            *policy_active,
            &mut maps,
        );
        if let Some(model) = resolved_model {
            env.insert("BUZZ_ACP_MODEL".into(), model);
        }
        if let Some(effort) = resolved_effort {
            env.insert(EFFORT_KEY.into(), effort);
        }
        let strip = |map: &mut BTreeMap<String, String>| {
            map.retain(|name, _| {
                !RUNNER_STRIPPED
                    .iter()
                    .any(|stripped| name.eq_ignore_ascii_case(stripped))
            })
        };
        strip(&mut deploy.agent.env_vars);
        if let Some(launch) = deploy.agent.launch.as_mut() {
            strip(&mut launch.env);
            strip(&mut launch.policy_env);
        }
        defaults.insert("service_account".into(), service_account.clone().into());
        defaults.insert("claude_account".into(), key.clone().into());
        if let Some(token) = token {
            // Token-shared Claude pods skip the 1-pod EBS PVC mount completely.
            defaults.insert("claude_account_volume".into(), false.into());
            env.insert(
                buzz_backend_kubernetes::CLAUDE_LAUNCH_TOKEN.into(),
                token.value().to_owned(),
            );
        }
        if let Some(options) = defaults
            .get_mut("pod_options")
            .and_then(Value::as_object_mut)
        {
            options.insert("enable_subagents".into(), false.into());
        }
        // Without credential isolation the harness cannot admit a shared
        // turn: tools could read the account login.
        if !isolated {
            env.remove("BUZZ_ACP_SHARING_MANAGER");
        }
        env.insert("BUZZ_DEVELOPER_PROFILE_ARN".into(), profile.clone());
        env.insert(buzz_backend_kubernetes::CLAUDE_RUNNER.into(), "1".into());
        // The manager continues a runner's thread after a usage limit
        // (`crate::continuation`), so the harness leaves the notice to it.
        env.insert("BUZZ_ACP_ACCOUNT_CONTINUATION".into(), "true".into());
        Ok(())
    }
}

/// How long a revoke waits for the unstarted generations it ended to be gone.
const FENCE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
const FENCE_POLL: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(5)
} else {
    std::time::Duration::from_secs(1)
};

/// After an account's revocation is stored: end every session that carries
/// the account `key` under `label`, and report success only once none is
/// left (`docs/work-account-routing.md` §Revocation and new generations).
///
/// The work is rebuilt from the cluster on every call, so a retry, or a
/// fresh manager after a restart, resumes it: a Sandbox and its Pods carry
/// the account label from creation, so a Pod whose Sandbox is already gone,
/// a Pod that started during an earlier cleanup, and a Sandbox whose Pod
/// does not exist yet are all found. Nothing is exempt by launch phase.
/// Each object is deleted with its own UID as a precondition, so a
/// same-name replacement without the label is never touched; one with the
/// label is a generation on the revoked account, which admission refuses,
/// and is ended too.
///
/// A launch that creates its Sandbox after the last list reads the revoked
/// store at credential admission ([`Admission`]) and is refused. A deletion
/// only starts when DELETE returns, so success waits until the list is
/// empty: the API server removes a gracefully deleted Pod only after the
/// kubelet reports its containers stopped. This function never force
/// deletes; a force deletion by someone else can remove a Pod object
/// earlier. `Err` leaves the store revoked; a retried revoke repeats this.
pub(crate) async fn revoked_sessions(
    client: &kube::Client,
    namespace: &str,
    label: &str,
    key: &str,
) -> Result<(), ()> {
    use kube::api::{DeleteParams, Preconditions, PropagationPolicy};
    fn gone<T>(result: Result<T, kube::Error>) -> Result<(), ()> {
        match result {
            Ok(_) => Ok(()),
            // Already gone, or another object now holds the name.
            Err(kube::Error::Api(error)) if error.code == 404 || error.code == 409 => Ok(()),
            Err(_) => Err(()),
        }
    }
    fn bound(uid: &str) -> DeleteParams {
        DeleteParams {
            preconditions: Some(Preconditions {
                uid: Some(uid.to_owned()),
                resource_version: None,
            }),
            ..DeleteParams::default()
        }
    }
    let sandboxes: Api<kube::core::DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &lifecycle::sandbox_resource());
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let selector = ListParams::default().labels(&format!("{label}={key}"));
    let labelled = |labels: Option<&BTreeMap<String, String>>| {
        labels
            .and_then(|labels| labels.get(label))
            .is_some_and(|value| value == key)
    };
    let deadline = tokio::time::Instant::now() + FENCE_DEADLINE;
    loop {
        let mut pending = None;
        for sandbox in sandboxes.list(&selector).await.map_err(|_| ())?.items {
            let (Some(name), Some(uid), true) = (
                sandbox.metadata.name.as_deref(),
                sandbox.metadata.uid.as_deref(),
                labelled(sandbox.metadata.labels.as_ref()),
            ) else {
                continue;
            };
            pending = Some((
                true,
                name.to_owned(),
                sandbox.metadata.resource_version.clone(),
            ));
            if sandbox.metadata.deletion_timestamp.is_none() {
                let mut params = bound(uid);
                params.propagation_policy = Some(PropagationPolicy::Foreground);
                gone(sandboxes.delete(name, &params).await)?;
            }
        }
        for pod in pods.list(&selector).await.map_err(|_| ())?.items {
            let (Some(name), Some(uid), true) = (
                pod.metadata.name.as_deref(),
                pod.metadata.uid.as_deref(),
                labelled(pod.metadata.labels.as_ref()),
            ) else {
                continue;
            };
            pending = Some((
                false,
                name.to_owned(),
                pod.metadata.resource_version.clone(),
            ));
            if pod.metadata.deletion_timestamp.is_none() {
                let mut params = bound(uid);
                params.grace_period_seconds = Some(1);
                gone(pods.delete(name, &params).await)?;
            }
        }
        let Some((sandbox, name, version)) = pending else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(());
        }
        // Every matching object must disappear. Watch one outstanding deletion
        // and re-list both kinds on wake, including any replacement generations.
        use buzz_backend_kubernetes::watch::{object_changed, Observation};
        let observed = Observation::Present(version.as_deref());
        if sandbox {
            object_changed(&sandboxes, &name, observed, deadline, FENCE_POLL).await;
        } else {
            object_changed(&pods, &name, observed, deadline, FENCE_POLL).await;
        }
    }
}

/// The volume key of a Claude account: its ID without the prefix.
pub(crate) fn claude_key(account: &str) -> Option<&str> {
    account
        .strip_prefix(buzz_session_control::work_accounts::ACCOUNT_ID_PREFIX)
        .filter(|key| buzz_backend_kubernetes::is_claude_account_key(key))
}

/// Whether `pod` mounts the `claude-account-<key>` PVC (or is a sign-in Pod,
/// or has no `spec` in a synthetic test fixture). Token-shared Claude Pods
/// have a populated `spec` with no `claude-account-*` PVC and never hold the
/// account volume.
fn mounts_claude_volume(pod: &Pod, key: &str) -> bool {
    if pod
        .metadata
        .labels
        .as_ref()
        .is_some_and(|labels| labels.contains_key(crate::claude_signin::SIGNIN_LABEL))
    {
        return true;
    }
    let Some(spec) = pod.spec.as_ref() else {
        return true;
    };
    let expected = crate::claude_signin::claim(key);
    spec.volumes.as_deref().unwrap_or_default().iter().any(|v| {
        v.persistent_volume_claim
            .as_ref()
            .is_some_and(|claim| claim.claim_name == expected)
    })
}

/// The account key a live Pod holds on its volume, unless the Pod is this
/// thread's own session. A sign-in runner always counts; a token-shared Claude
/// Pod mounts no volume and never counts.
fn held_key_ref<'a>(pod: &'a Pod, own: Option<(&str, &str, &str)>) -> Option<&'a str> {
    let key = pod
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL))
        .map(String::as_str)?;
    if !mounts_claude_volume(pod, key) {
        return None;
    }
    let ended = pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        .is_some_and(|phase| matches!(phase, "Succeeded" | "Failed"));
    if ended {
        return None;
    }
    let annotations = pod.metadata.annotations.as_ref();
    let mine = own.is_some_and(|(agent_hex, channel, root)| {
        annotations.is_some_and(|annotations| {
            annotations
                .get(lifecycle::ANNOTATION_PUBKEY_FULL)
                .map(String::as_str)
                == Some(agent_hex)
                && annotations.get(lifecycle::CHANNEL).map(String::as_str) == Some(channel)
                && annotations.get(lifecycle::THREAD).map(String::as_str) == Some(root)
        })
    });
    (!mine).then_some(key)
}

#[cfg(test)]
fn held_key(pod: &Pod, own: Option<(PublicKey, &str, &str)>) -> Option<String> {
    let agent_hex = own.map(|(agent, _, _)| agent.to_hex());
    let own_ref = own
        .zip(agent_hex.as_deref())
        .map(|((_, c, r), hex)| (hex, c, r));
    held_key_ref(pod, own_ref).map(str::to_owned)
}

/// Whether a live Pod other than this thread's own session holds the
/// account's volume. A sign-in runner always counts.
pub(crate) async fn runner_busy(
    client: &kube::Client,
    namespace: &str,
    key: &str,
    own: Option<(PublicKey, &str, &str)>,
) -> Result<bool, Value> {
    let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pods = api
        .list(&ListParams::default().labels(&format!(
            "{}={key}",
            buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL
        )))
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    let agent_hex = own.map(|(agent, _, _)| agent.to_hex());
    let own_ref = own
        .zip(agent_hex.as_deref())
        .map(|((_, c, r), hex)| (hex, c, r));
    Ok(pods
        .items
        .iter()
        .any(|pod| held_key_ref(pod, own_ref) == Some(key)))
}

/// The legacy PVC-backed Claude accounts that a selection of `routes` can
/// reach and whose runner serves another thread, by account ID: its account
/// entries, and the pool's accounts when it has a selector or falls back to
/// the pool. Token-shared Claude accounts (`claude_token` present) never
/// mount a 1-pod PVC and are never busy. Lists Pods only when one of them is
/// a legacy PVC Claude account and the Claude route is on.
async fn busy_accounts(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    store: &Store,
    routes: &[Entry],
    pooling: &Pooling<'_>,
    own: (PublicKey, &str, &str),
) -> Result<std::collections::BTreeSet<String>, Value> {
    let pooled =
        pooling.fallback == Fallback::Pool || routes.iter().any(|entry| entry.account().is_none());
    let claude: Vec<(&str, &str)> = routes
        .iter()
        .filter_map(Entry::account)
        .map(|route| route.account.as_str())
        .chain(
            pooling
                .pool
                .tiers
                .iter()
                .flatten()
                .filter(|_| pooled)
                .map(String::as_str),
        )
        .filter(|id| {
            store.get(id).is_some_and(|account| {
                account.provider == Provider::Claude.as_str() && account.claude_token().is_none()
            })
        })
        .filter_map(|id| Some((id, claude_key(id)?)))
        .collect();
    if claude.is_empty() || policy.claude.is_none() {
        return Ok(Default::default());
    }
    let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pods = api
        .list(&ListParams::default().labels(buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL))
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    let agent_hex = own.0.to_hex();
    let own_ref = Some((agent_hex.as_str(), own.1, own.2));
    let held: std::collections::BTreeSet<&str> = pods
        .items
        .iter()
        .filter_map(|pod| held_key_ref(pod, own_ref))
        .collect();
    Ok(claude
        .into_iter()
        .filter(|(_, key)| held.contains(key))
        .map(|(account, _)| account.to_owned())
        .collect())
}

/// Deliver the pinned work account. Unsupported providers stop before launch.
pub(crate) async fn deliver(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
    scope: &Value,
    pinned: &Pinned,
) -> Result<Delivery, Value> {
    let provider = Provider::parse(&pinned.route.provider)
        .ok_or_else(|| Refusal::Undeliverable.reply(None))?;
    let required_tier = saved.effective_data_tier();
    match provider {
        Provider::Gemini => {
            if !saved.payload["launch"].is_object() {
                return Err(Refusal::Undeliverable.reply(None));
            }
            let store = Store::load(client.clone(), namespace, saved.owner).await?;
            check(&pinned.route, &store).map_err(|refusal| refusal.reply(None))?;
            if !store
                .get(&pinned.route.account)
                .is_some_and(|account| account.allows_data_tier(required_tier))
            {
                return Err(Refusal::DataTierDenied.reply(None));
            }
            let login = store
                .get(&pinned.route.account)
                .and_then(|account| account.gemini_login.clone())
                .ok_or_else(|| Refusal::NotEnrolled.reply(None))?;
            let key =
                claude_key(&pinned.route.account).ok_or_else(|| Refusal::Unknown.reply(None))?;
            let policy_active = store.model_policy.is_some() || saved.level.is_some();
            let resolved = crate::model_policy::resolve_target(
                pinned.route.model.as_deref(),
                store.model_policy.as_ref(),
                saved.level.as_deref(),
                Provider::Gemini,
            );
            Ok(Delivery::Gemini {
                key: key.to_owned(),
                login: login.clone(),
                model: resolved.model,
                effort: resolved.effort,
                policy_active,
                admission: Admission {
                    owner: saved.owner,
                    route: pinned.route.clone(),
                    required_tier,
                    worker: Some((saved.agent, saved.relay.clone())),
                    login: Some(login),
                    grok_login: None,
                    codex: None,
                    codex_grant: None,
                    claude_token: None,
                },
            })
        }
        Provider::Grok => {
            if !saved.payload["launch"].is_object() {
                return Err(Refusal::Undeliverable.reply(None));
            }
            let store = Store::load(client.clone(), namespace, saved.owner).await?;
            check(&pinned.route, &store).map_err(|refusal| refusal.reply(None))?;
            if !store
                .get(&pinned.route.account)
                .is_some_and(|account| account.allows_data_tier(required_tier))
            {
                return Err(Refusal::DataTierDenied.reply(None));
            }
            let login = store
                .get(&pinned.route.account)
                .and_then(|account| account.grok_login.clone())
                .ok_or_else(|| Refusal::NotEnrolled.reply(None))?;
            let key =
                claude_key(&pinned.route.account).ok_or_else(|| Refusal::Unknown.reply(None))?;
            let policy_active = store.model_policy.is_some() || saved.level.is_some();
            let resolved = crate::model_policy::resolve_target(
                pinned.route.model.as_deref(),
                store.model_policy.as_ref(),
                saved.level.as_deref(),
                Provider::Grok,
            );
            Ok(Delivery::Grok {
                key: key.to_owned(),
                login: login.clone(),
                model: resolved.model,
                effort: resolved.effort,
                policy_active,
                admission: Admission {
                    owner: saved.owner,
                    route: pinned.route.clone(),
                    required_tier,
                    worker: Some((saved.agent, saved.relay.clone())),
                    login: None,
                    grok_login: Some(login),
                    codex: None,
                    codex_grant: None,
                    claude_token: None,
                },
            })
        }
        Provider::Codex => {
            switchable(saved.payload["launch"]["command"].as_str())?;
            let store = Store::load(client.clone(), namespace, saved.owner).await?;
            if pinned
                .checked_revision
                .as_ref()
                .is_some_and(|revision| *revision != store.revision)
            {
                return Err(Refusal::Inventory.reply(None));
            }
            check(&pinned.route, &store).map_err(|refusal| refusal.reply(None))?;
            let account = store
                .get(&pinned.route.account)
                .ok_or_else(|| Refusal::Unknown.reply(None))?;
            if !account.allows_data_tier(required_tier) {
                return Err(Refusal::DataTierDenied.reply(None));
            }
            let (credential, codex_token, codex_grant) = if let Some(grant) = account.codex_grant()
            {
                (
                    CodexCredential::Grant(grant.clone()),
                    None,
                    Some(grant.clone()),
                )
            } else if let Some(token) = account.worker_token() {
                (
                    CodexCredential::Token(token.clone()),
                    Some(token.clone()),
                    None,
                )
            } else {
                return Err(Refusal::NotEnrolled.reply(None));
            };
            // The existing runner IAM role can read only the model-free profile.
            // A Codex runner mounts no account volume.
            let runner = policy
                .claude
                .as_ref()
                .ok_or_else(|| Refusal::Undeliverable.reply(None))?;
            let profile = runner
                .profiles
                .get(&saved.owner)
                .ok_or_else(|| Refusal::Undeliverable.reply(None))?;
            let key =
                claude_key(&pinned.route.account).ok_or_else(|| Refusal::Unknown.reply(None))?;
            sync_routed_profile(&runner.store, profile).await?;
            let policy_active = store.model_policy.is_some() || saved.level.is_some();
            let resolved = crate::model_policy::resolve_target(
                pinned.route.model.as_deref(),
                store.model_policy.as_ref(),
                saved.level.as_deref(),
                Provider::Codex,
            );
            Ok(Delivery::Codex {
                key: key.into(),
                credential,
                model: resolved.model,
                effort: resolved.effort,
                policy_active,
                service_account: runner.service_account.clone(),
                profile: profile.routed.clone(),
                admission: Admission {
                    owner: saved.owner,
                    route: pinned.route.clone(),
                    required_tier,
                    worker: Some((saved.agent, saved.relay.clone())),
                    login: None,
                    grok_login: None,
                    codex: codex_token,
                    codex_grant,
                    claude_token: None,
                },
            })
        }
        Provider::Claude => {
            let runner = policy
                .claude
                .as_ref()
                .ok_or_else(|| Refusal::ClaudeDisabled.reply(None))?;
            let profile = runner
                .profiles
                .get(&saved.owner)
                .ok_or_else(|| Refusal::ClaudeDisabled.reply(None))?;
            switchable(saved.payload["launch"]["command"].as_str())?;
            let store = Store::load(client.clone(), namespace, saved.owner).await?;
            check(&pinned.route, &store).map_err(|refusal| refusal.reply(None))?;
            if !store
                .get(&pinned.route.account)
                .is_some_and(|account| account.allows_data_tier(required_tier))
            {
                return Err(Refusal::DataTierDenied.reply(None));
            }
            let key =
                claude_key(&pinned.route.account).ok_or_else(|| Refusal::Unknown.reply(None))?;
            let token = store
                .get(&pinned.route.account)
                .and_then(|account| account.claude_token())
                .cloned();
            // Only legacy PVC-only Claude accounts (no setup token) require the 1-pod
            // `runner_busy` lock. Setup-token Claude accounts share across unlimited
            // concurrent pods via each pod's launch Secret.
            if token.is_none() {
                let channel = scope["channel_id"].as_str().unwrap_or_default();
                let root = scope["thread_root"].as_str().unwrap_or_default();
                if runner_busy(client, namespace, key, Some((saved.agent, channel, root))).await? {
                    return Err(Refusal::Busy.reply(None));
                }
            }
            sync_routed_profile(&runner.store, profile).await?;
            let policy_active = store.model_policy.is_some() || saved.level.is_some();
            let resolved = crate::model_policy::resolve_target(
                pinned.route.model.as_deref(),
                store.model_policy.as_ref(),
                saved.level.as_deref(),
                Provider::Claude,
            );
            Ok(Delivery::Claude {
                key: key.to_owned(),
                service_account: runner.service_account.clone(),
                profile: profile.routed.clone(),
                isolated: policy.credential_isolation,
                token: token.clone(),
                model: resolved.model,
                effort: resolved.effort,
                policy_active,
                admission: Admission {
                    owner: saved.owner,
                    route: pinned.route.clone(),
                    required_tier,
                    worker: Some((saved.agent, saved.relay.clone())),
                    login: None,
                    grok_login: None,
                    codex: None,
                    codex_grant: None,
                    claude_token: token,
                },
            })
        }
    }
}

/// Resolve and deliver in one step, as every launch path calls it. `None`
/// is a version 1 launch.
pub(crate) async fn route_launch(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
    scope: &Value,
    requester: Requester,
    expected: Option<&Pinned>,
) -> Result<Option<Delivery>, Value> {
    match resolve(client, namespace, policy, saved, scope, requester, expected).await? {
        Some(pinned) => deliver(client, namespace, policy, saved, scope, &pinned)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// [`route_launch`] with an optional per-launch connector app override.
#[expect(
    clippy::too_many_arguments,
    reason = "route_launch inputs plus optional per-launch requested apps"
)]
pub(crate) async fn route_launch_for_apps(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    requested: Option<&crate::connectors::Apps>,
    saved: &Registration,
    scope: &Value,
    requester: Requester,
    expected: Option<&Pinned>,
) -> Result<Option<Delivery>, Value> {
    let mut bound = None;
    match resolve_binding_with_apps(
        client, namespace, policy, requested, saved, scope, requester, expected, &mut bound,
    )
    .await?
    {
        Some(pinned) => deliver(client, namespace, policy, saved, scope, &pinned)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// The refusal for a shared turn pinned to an owner's subscription.
pub(crate) fn owner_only() -> Value {
    Refusal::OwnerOnly.reply(None)
}

/// Whether the thread's pin for this worker names an owner-only subscription.
/// Shared turns in such a thread are refused. A pin that exists but cannot
/// be parsed counts; a failed read is `Err`, which the caller retries.
pub(crate) async fn thread_on_owner_subscription(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
    thread: (&str, &str),
    policy: &Policy,
) -> Result<bool, ()> {
    let (claude_enabled, credential_isolation) =
        (policy.claude.is_some(), policy.credential_isolation);
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = pin_name(owner, agent, relay, thread.0, thread.1);
    match api.get_opt(&name).await {
        Ok(None) => Ok(false),
        Ok(Some(secret)) => Ok(secret
            .data
            .as_ref()
            .and_then(|data| data.get(PIN_KEY))
            .and_then(|data| serde_json::from_slice::<Pin>(&data.0).ok())
            .is_none_or(|pin| match Provider::parse(&pin.provider) {
                Some(Provider::Gemini | Provider::Grok) => true,
                Some(Provider::Claude) => !credential_isolation && claude_enabled,
                Some(Provider::Codex) => !credential_isolation,
                None => false,
            })),
        Err(_) => Err(()),
    }
}

/// The worker's thread pins, for the owner's editor.
pub(crate) async fn list_pins(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
) -> Result<Vec<Pin>, Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let selector = format!(
        "{PIN_LABEL}=v1,{PIN_WORKER_LABEL}={}",
        worker_key(owner, agent, relay)
    );
    let page = api
        .list(&ListParams::default().labels(&selector).limit(MAX_PIN_LIST))
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    Ok(page
        .items
        .iter()
        .filter_map(|secret| {
            if !is_pin_labelled(secret) {
                return None;
            }
            let pin: Pin = serde_json::from_slice(&secret.data.as_ref()?.get(PIN_KEY)?.0).ok()?;
            if pin.version != 1
                || pin.owner != owner
                || pin.agent != agent
                || pin.relay != relay
                || !pin.route().valid()
            {
                return None;
            }
            let name = pin_name(owner, agent, relay, &pin.channel_id, &pin.thread_root);
            (secret.metadata.name.as_deref() == Some(name.as_str())).then_some(pin)
        })
        .collect())
}

/// Routed registrations read by one agent-signed deploy check.
pub(crate) const MAX_ROUTED_LIST: u32 = 256;

/// Pages of [`MAX_ROUTED_LIST`] read before a registration list fails.
const MAX_ROUTED_PAGES: usize = 16;

/// Every registration Secret of `version` in the namespace, read page by
/// page. A failed read, or more than [`MAX_ROUTED_PAGES`] pages, fails
/// closed with the retryable store refusal.
pub(crate) async fn list_registrations(
    api: &Api<Secret>,
    version: u32,
) -> Result<Vec<Secret>, Value> {
    let selector = format!(
        "{}={}",
        crate::mobile_launch::LABEL,
        crate::mobile_launch::label_value(version)
    );
    let mut items = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_ROUTED_PAGES {
        let mut params = ListParams::default()
            .labels(&selector)
            .limit(MAX_ROUTED_LIST);
        if let Some(token) = &token {
            params = params.continue_token(token);
        }
        let page = api
            .list(&params)
            .await
            .map_err(|_| Refusal::Store.reply(None))?;
        items.extend(page.items);
        token = page.metadata.continue_.filter(|token| !token.is_empty());
        if token.is_none() {
            return Ok(items);
        }
    }
    Err(Refusal::Store.reply(None))
}

/// Route an agent-signed thread deploy with the stored registration's list.
/// A new or unrouted agent launches as version 1.
///
/// The registration name binds the relay spelling, so the check lists every
/// routed (`v2`) registration in the namespace instead of trusting the
/// request's relay URL. A routed registration of this owner and agent on any
/// other relay spelling refuses the deploy. Every unreadable input fails
/// closed.
#[cfg(test)]
pub(crate) async fn route_provider_deploy(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    owner: PublicKey,
    deploy: &buzz_backend_kubernetes::wire::DeployRequest,
) -> Result<Option<Delivery>, Value> {
    plan_provider_deploy(client, namespace, policy, owner, deploy)
        .await
        .map(|route| route.delivery)
}

/// How [`plan_provider_deploy`] routes an agent-signed deploy.
pub(crate) struct DeployRoute {
    /// The account the deploy launches on, if any.
    pub(crate) delivery: Option<Delivery>,
    /// The worker had no registration on the deploy's relay spelling when
    /// the deploy was planned. A routed first deploy must bind one before
    /// its Sandbox starts ([`crate::auto_routing::bind_new`]).
    pub(crate) first: bool,
}

/// [`route_provider_deploy`], and whether the deploy is the worker's first.
pub(crate) async fn plan_provider_deploy(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    owner: PublicKey,
    deploy: &buzz_backend_kubernetes::wire::DeployRequest,
) -> Result<DeployRoute, Value> {
    let relay = crate::mobile_launch::relay_endpoint(&deploy.agent.relay_url)
        .map_err(|_| Refusal::Store.reply(None))?;
    let agent = nostr::Keys::parse(&deploy.agent.private_key_nsec)
        .map_err(|_| Refusal::Store.reply(None))?
        .public_key();
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let mut routed = None;
    let mut bound = None;
    for secret in &list_registrations(&api, 2).await? {
        // A `v2` body that cannot be read might be this worker's; validate the
        // full registration (including `payload` JSON recursion depth) so the
        // fail-closed scan never skips or trusts an unreadable Secret.
        let saved: Registration = secret
            .data
            .as_ref()
            .and_then(|data| data.get(crate::mobile_launch::DATA_KEY))
            .and_then(|data| serde_json::from_slice(&data.0).ok())
            .ok_or_else(|| Refusal::Store.reply(None))?;
        if saved.owner != owner || saved.agent != agent {
            continue;
        }
        let Some(routing) = saved.routing() else {
            return Err(Refusal::Store.reply(None));
        };
        if !crate::mobile_launch::labelled(secret, &saved)
            || secret.metadata.name.as_deref()
                != Some(Registration::name(owner, agent, &saved.relay).as_str())
        {
            return Err(Refusal::Store.reply(None));
        }
        match routing {
            RegistrationRouting::AutomaticV2(auto) => {
                // A bound automatic setting applies on its own relay spelling.
                if saved.relay == relay {
                    bound = Some(auto.setting());
                }
                continue;
            }
            RegistrationRouting::CustomListV2(_) => {
                if saved.relay != relay {
                    return Err(Refusal::RelayMismatch.reply(None));
                }
                routed = Some((saved, secret.metadata.resource_version.clone()));
            }
            RegistrationRouting::UnroutedV1 => return Err(Refusal::Store.reply(None)),
        }
    }
    match routed {
        Some((mut saved, scanned)) => {
            // The list routes only while it is current: a clear or change
            // saved since the scan refuses the deploy as retryable.
            let current = api
                .get_opt(&Registration::name(owner, agent, &relay))
                .await
                .map_err(|_| Refusal::Store.reply(None))?
                .and_then(|secret| secret.metadata.resource_version);
            if scanned.is_none() || current != scanned {
                return Err(Refusal::Store.reply(None));
            }
            // A direct deploy carries its own command, which can differ from the snapshot.
            saved.payload["launch"] = deploy
                .agent
                .launch
                .as_ref()
                .map_or(Value::Null, |launch| json!({"command": launch.command}));
            let delivery = route_launch(
                client,
                namespace,
                policy,
                &saved,
                &deploy.provider_config["sandbox"],
                // The owner's agents act for the owner.
                Requester::Owner,
                None,
            )
            .await?;
            Ok(DeployRoute {
                delivery,
                first: false,
            })
        }
        None => {
            // A descriptor for another launch owner never routes
            // automatically: its owner could neither start nor manage the
            // worker, and no pin or binding is written for it.
            if policy.enabled
                && deploy
                    .agent
                    .launch
                    .as_ref()
                    .and_then(|launch| launch.owner_pubkey.as_deref())
                    != Some(owner.to_hex().as_str())
            {
                return Err(crate::auto_routing::launch_owner_mismatch());
            }
            // An unrouted worker may route automatically. Its setting is the
            // annotation of its registration on this relay spelling, which
            // a first deploy has not written yet; `off` on any spelling of
            // this worker wins. Eligibility reads what this deploy launches,
            // not the snapshot.
            // The exact registration decides: the scan above can be older,
            // so a setting or list saved since then is never missed.
            let (first, bound, mode, level, data_tier) =
                match deploy_setting(&api, owner, agent, &relay).await? {
                    Some((automatic, mode, level, data_tier)) => {
                        (false, automatic, mode, level, data_tier)
                    }
                    None if bound.is_some() => return Err(Refusal::Store.reply(None)),
                    None => (true, None, None, None, None),
                };
            let launch = deploy.agent.launch.as_ref().map_or(Value::Null, |launch| {
                json!({"command": launch.command, "env": launch.env,
                    "policy_env": launch.policy_env})
            });
            let mut saved = Registration {
                version: 1,
                owner,
                agent,
                relay,
                payload: json!({"respond_to": deploy.agent.respond_to,
                    "respond_to_allowlist": deploy.agent.respond_to_allowlist,
                    "launch": launch}),
                routes: Vec::new(),
                policy: Default::default(),
                automatic: bound,
                cross_provider: bound.is_some(),
                level,
                data_tier,
                mode,
            };
            saved.sync_version();
            let delivery = route_launch(
                client,
                namespace,
                policy,
                &saved,
                &deploy.provider_config["sandbox"],
                Requester::Owner,
                None,
            )
            .await?;
            Ok(DeployRoute { delivery, first })
        }
    }
}

/// The automatic routing setting an agent-signed deploy follows: the
/// registration's on the request's relay spelling, as its bound setting
/// and its full setting, or `None` without a registration there. A
/// registration that fails validation, or that has a list (saved since the
/// deploy's scan), refuses the deploy as retryable. An `off` on another
/// spelling of the worker wins in [`crate::auto_routing::plan`].
async fn deploy_setting(
    api: &Api<Secret>,
    owner: PublicKey,
    agent: PublicKey,
    relay: &str,
) -> Result<
    Option<(
        Option<crate::auto_routing::Setting>,
        Option<crate::auto_routing::Setting>,
        Option<String>,
        Option<DataTier>,
    )>,
    Value,
> {
    let Some(secret) = api
        .get_opt(&Registration::name(owner, agent, relay))
        .await
        .map_err(|_| Refusal::Store.reply(None))?
    else {
        return Ok(None);
    };
    let saved: Registration = secret
        .data
        .as_ref()
        .and_then(|data| data.get(crate::mobile_launch::DATA_KEY))
        .and_then(|data| serde_json::from_slice(&data.0).ok())
        .ok_or_else(|| Refusal::Store.reply(None))?;
    let Some(routing) = saved.routing() else {
        return Err(Refusal::Store.reply(None));
    };
    if !crate::mobile_launch::labelled(&secret, &saved)
        || saved.owner != owner
        || saved.agent != agent
        || saved.relay != relay
    {
        return Err(Refusal::Store.reply(None));
    }
    let automatic = match routing {
        RegistrationRouting::UnroutedV1 => None,
        RegistrationRouting::AutomaticV2(auto) => Some(auto.setting()),
        RegistrationRouting::CustomListV2(_) => return Err(Refusal::Store.reply(None)),
    };
    let mode = crate::auto_routing::setting_of(&secret, &saved)
        .map_err(|()| Refusal::Store.reply(None))?;
    Ok(Some((automatic, mode, saved.level, saved.data_tier)))
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
