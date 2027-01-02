//! Automatic work account routing (`docs/work-account-routing.md`
//! §Automatic routing).
//!
//! A worker without a custom list selects from its owner's ready accounts,
//! of any provider, once its owner has connected one: the owner's pool, or
//! without one a single tier of every ready account. The worker's harness
//! follows the selected account's provider ([`crate::routing::Delivery`]),
//! so a worker is never bound to one subscription. The pool is computed at
//! each launch from the owner's store, so it follows accounts as they become
//! ready, are added, put on hold, revoked, or exhausted, with no UI open and
//! no stored copy to go stale. A custom list always wins.
//!
//! A worker that may route automatically is bound: its `auto` or `default`
//! setting is a `v2` body field, which older managers refuse, so they never
//! launch it on the developer profile. `off` is an annotation on a `v1`
//! registration, which older managers keep and which means what their own
//! clear means. The owner's default is a separate manager-only Secret, so
//! no older manager rewrites or drops it.
use std::collections::{BTreeMap, BTreeSet};

use buzz_session_control::work_accounts::{DataTier, Entry, Pool, PoolEntry, Status};
use buzz_session_control::{ManagerError, RefusalCode};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    api::{ListParams, PostParams},
    Api,
};
use nostr::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::mobile_launch::{Registration, RegistrationRouting};
use crate::routing::{Policy, Provider, Refusal, PIN_LABEL, PIN_WORKER_LABEL};
use crate::work_accounts::{hex, Store};

/// The annotation on a registration Secret whose worker the owner set to
/// `off`. `auto` and `default` are in the body ([`Registration::automatic`]).
pub(crate) const MODE_ANNOTATION: &str = "buzz.voltage.cloud/work-routing";
/// Label on the owner's default Secret.
const DEFAULT_LABEL: &str = "buzz.voltage.cloud/work-routing-default";
const DEFAULT_KEY: &str = "routing.json";
/// Label on a pin that an automatic list created. A pin without it came
/// from a custom list.
pub(crate) const PIN_SOURCE_LABEL: &str = "buzz.voltage.cloud/work-pin-source";
pub(crate) const PIN_SOURCE_AUTO: &str = "auto";

/// Providers this manager can deliver to a hosted worker.
const AUTO_PROVIDERS: &[Provider] = &Provider::ALL;

/// The owner's default for workers that follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    /// Select from the owner's ready accounts.
    Auto,
    /// Keep the developer profile.
    Off,
}

/// A worker's own setting, as the owner chose it. A worker without one
/// (legacy or new) follows the owner's default too, but only an absent
/// setting can be an older manager's clear ([`cleared`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Setting {
    Auto,
    Off,
    /// Follow the owner's default, chosen explicitly.
    Default,
}

impl Setting {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Default => "default",
        }
    }
}

/// Whether `secret`'s annotation sets the worker to `off`. Any other
/// value, for example from a newer manager, is an error, so a launch fails
/// closed.
pub(crate) fn mode_of(secret: &Secret) -> Result<Option<Setting>, ()> {
    match secret
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(MODE_ANNOTATION))
        .map(String::as_str)
    {
        None => Ok(None),
        Some("off") => Ok(Some(Setting::Off)),
        Some(_) => Err(()),
    }
}

/// The setting of the worker `saved` read from `secret`: its body's
/// automatic setting or the `off` annotation. Both at once is an error.
pub(crate) fn setting_of(secret: &Secret, saved: &Registration) -> Result<Option<Setting>, ()> {
    match (saved.automatic, mode_of(secret)?) {
        (Some(_), Some(_)) => Err(()),
        (automatic, off) => Ok(automatic.or(off)),
    }
}

/// Write or remove the `off` annotation on a registration Secret.
pub(crate) fn annotate_off(secret: &mut Secret, off: bool) {
    let annotations = secret.metadata.annotations.get_or_insert_default();
    if off {
        annotations.insert(MODE_ANNOTATION.into(), "off".into());
    } else {
        annotations.remove(MODE_ANNOTATION);
    }
}

/// Why a worker keeps its developer profile. Each has a fixed code that
/// Ghost Kitchen Setup explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// The operator turned work account routing off on this manager.
    RoutingOff,
    /// The owner set this worker to its developer profile.
    WorkerOff,
    /// The owner's default is the developer profile.
    OwnerOff,
    /// An older manager cleared this worker's custom list. Ambiguous: the
    /// owner reviews it in Ghost Kitchen Setup.
    Cleared,
    /// The worker responds to other people, and a subscription serves only
    /// its owner.
    Shared,
    /// An operator-enrolled pilot worker.
    Private,
    /// The worker's harness uses no subscription this manager can route.
    NoHarness,
    /// The worker's provider has no hosted delivery on this manager yet.
    Unsupported,
    /// The owner has connected no account.
    NoAccounts,
}

impl Why {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::RoutingOff => "routing_off",
            Self::WorkerOff => "worker_off",
            Self::OwnerOff => "owner_off",
            Self::Cleared => "cleared_list",
            Self::Shared => "shared",
            Self::Private => "private_worker",
            Self::NoHarness => "no_subscription_harness",
            Self::Unsupported => "provider_unsupported",
            Self::NoAccounts => "no_connected_account",
        }
    }
}

/// How one worker's launches route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    /// The owner's custom list.
    Custom,
    /// The developer profile, as before routing.
    Developer(Why),
    /// The owner's ready accounts that the worker's harness can switch to and
    /// that are cleared for the worker's data tier, by pool tier
    /// ([`auto_pool`]). Empty when no connected account is ready and cleared:
    /// the launch then fails.
    Auto { pool: Pool, tier_blocked: bool },
}

/// A launch variable as the worker's harness sees it.
fn setting<'a>(saved: &'a Registration, name: &str) -> Option<&'a str> {
    let launch = &saved.payload["launch"];
    launch["env"][name]
        .as_str()
        .or_else(|| launch["policy_env"][name].as_str())
}

/// The subscription provider of the worker's harness, or why it has none.
fn harness(saved: &Registration) -> Result<Provider, Why> {
    crate::routing::harness_provider(saved.payload["launch"]["command"].as_str())
        .ok_or(Why::NoHarness)
}

/// Whether the worker may answer someone other than its owner. Any value
/// that is not an owner-only mode counts, so an unknown one is shared.
fn shared(saved: &Registration) -> bool {
    let private = |mode: &str| matches!(mode, "" | "owner-only" | "owner" | "nobody");
    let payload = &saved.payload;
    payload["respond_to"].as_str().is_some_and(|m| !private(m))
        || !payload["respond_to"].is_null() && !payload["respond_to"].is_string()
        || payload["respond_to_allowlist"]
            .as_array()
            .is_some_and(|list| !list.is_empty())
        || setting(saved, "BUZZ_ACP_RESPOND_TO").is_some_and(|m| !private(m))
        || setting(saved, "BUZZ_ACP_RESPOND_TO_ALLOWLIST").is_some_and(|l| !l.is_empty())
}

/// The checks that need no store: a custom list, the worker's own `off`,
/// the operator switch, and the worker's harness and audience.
fn candidate(saved: &Registration, policy: &Policy) -> Result<Provider, Plan> {
    if !saved.routes.is_empty() {
        return Err(Plan::Custom);
    }
    if saved.mode == Some(Setting::Off) {
        return Err(Plan::Developer(Why::WorkerOff));
    }
    // The operator switch returns a worker that never routed to the
    // developer profile. A bound worker's launch is refused instead
    // ([`crate::routing::resolve`]): its billing never changes silently.
    if !policy.enabled && saved.automatic.is_none() {
        return Err(Plan::Developer(Why::RoutingOff));
    }
    if policy.private.contains(&saved.agent) {
        return Err(Plan::Developer(Why::Private));
    }
    let provider = harness(saved).map_err(Plan::Developer)?;
    if !AUTO_PROVIDERS.contains(&provider) {
        return Err(Plan::Developer(Why::Unsupported));
    }
    if shared(saved) {
        return Err(Plan::Developer(Why::Shared));
    }
    Ok(provider)
}

/// Whether the owner revoked an account that closes automatic routing for
/// this worker: any provider in [`AUTO_PROVIDERS`] when the worker is
/// already bound for cross-provider routing (`cross_provider`), or
/// otherwise only `provider`, the worker's own harness provider. A revoked
/// account of another provider leaves an unbound worker that never routed
/// on its developer profile. A Codex account counts only after worker
/// enrollment.
fn revoked(store: &Store, provider: Provider, cross_provider: bool) -> bool {
    store.accounts.iter().any(|account| {
        let Some(account_provider) = Provider::parse(&account.provider) else {
            return false;
        };
        let matches_provider = if cross_provider {
            AUTO_PROVIDERS.contains(&account_provider)
        } else {
            account_provider == provider
        };
        matches_provider
            && account.status == Status::Revoked
            && (account_provider != Provider::Codex || account.codex_worker.is_some())
    })
}

/// Whether the owner has connected an account of a provider hosted workers
/// can use: one that is ready or on hold. A pending account has never
/// signed in; a revoked one was disconnected. Kept independent of
/// `required_tier` so connecting accounts never fails open to the developer
/// profile when an account's tier clearance is below a worker's tier.
fn connected(store: &Store) -> bool {
    store.accounts.iter().any(|account| {
        Provider::parse(&account.provider)
            .is_some_and(|provider| AUTO_PROVIDERS.contains(&provider))
            && matches!(account.status, Status::Ready | Status::OnHold)
    })
}

/// Whether the owner has at least one ready, non-expired, compatible account
/// whose data tier clearance is too low for `required_tier`.
fn has_ready_tier_blocked(store: &Store, compatible: &[Provider], required_tier: DataTier) -> bool {
    let now = nostr::Timestamp::now().as_secs();
    store.accounts.iter().any(|account| {
        account.status == Status::Ready
            && !account.is_token_expired(now)
            && Provider::parse(&account.provider)
                .is_some_and(|provider| compatible.contains(&provider))
            && !account.allows_data_tier(required_tier)
    })
}

/// The pool an automatic list selects from: the owner's pool tiers, or
/// without a pool one tier of every account in connection order, keeping
/// only ready accounts whose provider `compatible` names and whose
/// effective `max_data_tier` clears `required_tier`. Empty tiers are
/// dropped. Selection still skips exhausted and busy accounts at launch.
pub(crate) fn auto_pool(store: &Store, compatible: &[Provider], required_tier: DataTier) -> Pool {
    let now = nostr::Timestamp::now().as_secs();
    let usable = |id: &String| {
        store.get(id).is_some_and(|account| {
            account.status == Status::Ready
                && !account.is_token_expired(now)
                && account.allows_data_tier(required_tier)
                && Provider::parse(&account.provider)
                    .is_some_and(|provider| compatible.contains(&provider))
        })
    };
    let tiers: Vec<Vec<String>> = if store.pool.is_empty() {
        vec![store
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect()]
    } else {
        store.pool.tiers.clone()
    };
    Pool {
        tiers: tiers
            .into_iter()
            .map(|tier| tier.into_iter().filter(usable).collect::<Vec<_>>())
            .filter(|tier| !tier.is_empty())
            .collect(),
    }
}

/// The one entry of an automatic list: a selector over its pool, or none
/// when the pool is empty.
pub(crate) fn auto_routes(pool: &Pool) -> Vec<Entry> {
    if pool.is_empty() {
        Vec::new()
    } else {
        vec![Entry::Select(PoolEntry::default())]
    }
}

/// The owner's default and the workers set to `off`, each read once per
/// call site.
pub(crate) struct Defaults {
    owner: PublicKey,
    loaded: Option<OwnerDefault>,
    off: Option<BTreeSet<PublicKey>>,
}

impl Defaults {
    pub(crate) fn new(owner: PublicKey) -> Self {
        Self {
            owner,
            loaded: None,
            off: None,
        }
    }

    async fn get(&mut self, client: &kube::Client, namespace: &str) -> Result<Mode, Value> {
        if let Some(loaded) = &self.loaded {
            return Ok(loaded.mode);
        }
        let loaded = OwnerDefault::load(client, namespace, self.owner).await?;
        let mode = loaded.mode;
        self.loaded = Some(loaded);
        Ok(mode)
    }

    /// Whether `agent` is set to `off` on any relay spelling.
    async fn off(
        &mut self,
        client: &kube::Client,
        namespace: &str,
        agent: PublicKey,
    ) -> Result<bool, Value> {
        if self.off.is_none() {
            self.off = Some(off_workers(client, namespace, self.owner).await?);
        }
        Ok(self.off.as_ref().is_some_and(|off| off.contains(&agent)))
    }
}

/// The owner's workers set to `off` on any relay spelling. A registration's
/// name binds its relay spelling, so a worker can have one per spelling, and
/// an `off` on any of them wins. `off` is only ever stored on a `v1`
/// registration. Bodies that cannot be read are skipped; an unknown setting
/// or a failed list fails closed.
async fn off_workers(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
) -> Result<BTreeSet<PublicKey>, Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let page = crate::routing::list_registrations(&api, 1).await?;
    let mut off = BTreeSet::new();
    for secret in &page {
        let mode = mode_of(secret);
        if matches!(mode, Ok(setting) if setting != Some(Setting::Off)) {
            continue;
        }
        let Some(saved) = secret
            .data
            .as_ref()
            .and_then(|data| data.get(crate::mobile_launch::DATA_KEY))
            .and_then(|data| serde_json::from_slice::<Registration>(&data.0).ok())
        else {
            continue;
        };
        if saved.owner == owner && mode.map_err(|()| store_failed())? == Some(Setting::Off) {
            off.insert(saved.agent);
        }
    }
    Ok(off)
}

/// How `saved`'s launches route, with the owner's `store`. Launches and the
/// owner's preview both use this.
pub(crate) async fn plan(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
    store: &Store,
    defaults: &mut Defaults,
) -> Result<Plan, Value> {
    let provider = match candidate(saved, policy) {
        Ok(provider) => provider,
        Err(plan) => return Ok(plan),
    };
    if let Some(why) = off(client, namespace, saved, defaults).await? {
        return Ok(Plan::Developer(why));
    }
    let explicit = saved.mode == Some(Setting::Auto);
    let required_tier = saved.effective_data_tier();
    let compatible = crate::routing::compatible_providers(saved);
    if !connected(store) {
        // Only an owner who never connected an account keeps the developer
        // profile. An explicit `auto`, a worker already bound for
        // cross-provider routing after any account is revoked, and an
        // unbound worker whose own harness provider was revoked fail until
        // an account is ready: their billing never changes silently.
        if explicit || revoked(store, provider, saved.cross_provider) {
            return Ok(Plan::Auto {
                pool: Pool::default(),
                tier_blocked: false,
            });
        }
        return Ok(Plan::Developer(Why::NoAccounts));
    }
    if saved.mode.is_none() && cleared(client, namespace, saved).await? {
        return Ok(Plan::Developer(Why::Cleared));
    }
    let pool = auto_pool(store, compatible, required_tier);
    let tier_blocked = pool.is_empty() && has_ready_tier_blocked(store, compatible, required_tier);
    Ok(Plan::Auto { pool, tier_blocked })
}

/// Why `saved` is set to the developer profile: `off` on another relay
/// spelling of the worker, or the owner's default `off` that it follows.
/// Reads no account store.
async fn off(
    client: &kube::Client,
    namespace: &str,
    saved: &Registration,
    defaults: &mut Defaults,
) -> Result<Option<Why>, Value> {
    if saved.mode != Some(Setting::Off) && defaults.off(client, namespace, saved.agent).await? {
        return Ok(Some(Why::WorkerOff));
    }
    if saved.mode != Some(Setting::Auto) && defaults.get(client, namespace).await? == Mode::Off {
        return Ok(Some(Why::OwnerOff));
    }
    Ok(None)
}

/// How a launch of a worker without a custom list routes.
pub(crate) enum Effective {
    /// The automatic list, the pool it selects from, and the store both
    /// were read from.
    Auto {
        routes: Vec<Entry>,
        pool: Pool,
        store: Store,
        tier_blocked: bool,
    },
    /// The owner never connected an account. A
    /// new thread keeps the developer profile; a thread with an automatic
    /// pin still fails on it ([`crate::routing::resolve`]).
    Disconnected(Store),
    /// The owner set the worker, or the owner's default, to the developer
    /// profile. A thread whose automatic pin has a live session keeps it
    /// until the session ends ([`crate::routing::resolve`]).
    Off,
    /// The developer profile.
    Developer,
}

/// How a launch of `saved` routes. The caller handles a custom list itself.
pub(crate) async fn effective(
    client: &kube::Client,
    namespace: &str,
    policy: &Policy,
    saved: &Registration,
) -> Result<Effective, Value> {
    // Skip the store read for a worker that can never route automatically.
    match candidate(saved, policy) {
        Err(Plan::Developer(Why::WorkerOff)) => return Ok(Effective::Off),
        Err(_) => return Ok(Effective::Developer),
        Ok(_) => {}
    }
    // A worker set to the developer profile reads no account store, so an
    // unreadable store never blocks it ([`crate::routing::resolve`] reads
    // it only for a live pinned session).
    let mut defaults = Defaults::new(saved.owner);
    if off(client, namespace, saved, &mut defaults)
        .await?
        .is_some()
    {
        return Ok(Effective::Off);
    }
    let store = Store::load(client.clone(), namespace, saved.owner)
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    Ok(
        match plan(client, namespace, policy, saved, &store, &mut defaults).await? {
            Plan::Auto { pool, tier_blocked } => Effective::Auto {
                routes: auto_routes(&pool),
                pool,
                store,
                tier_blocked,
            },
            Plan::Developer(Why::NoAccounts) => Effective::Disconnected(store),
            Plan::Developer(Why::WorkerOff | Why::OwnerOff) => Effective::Off,
            Plan::Custom | Plan::Developer(_) => Effective::Developer,
        },
    )
}

/// Bind `planned`, a worker about to route automatically: store `default`
/// in its registration body unless it already has a setting, with the
/// cross-provider marker ([`Registration::cross_provider`]). From then on
/// an older manager refuses the worker instead of launching it on the
/// developer profile, and the kill switch or a revoked last account refuses
/// it too. A worker without a registration (a first agent-signed deploy) is
/// bound by [`bind_new`] before its Sandbox starts. A registration whose
/// list or setting changed since the launch was planned refuses the launch
/// as retryable, so a stale plan never pins. Each write is checked against
/// the revision read. A binding write returns the revision it read and the
/// one it wrote.
pub(crate) async fn fence(
    client: &kube::Client,
    namespace: &str,
    planned: &Registration,
) -> Result<Option<Binding>, Value> {
    use crate::mobile_launch::{label_value, labelled, DATA_KEY, LABEL};
    let (owner, agent, relay) = (planned.owner, planned.agent, planned.relay.as_str());
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = Registration::name(owner, agent, relay);
    for _ in 0..3 {
        let Some(mut secret) = api.get_opt(&name).await.map_err(|_| store_failed())? else {
            return Ok(None);
        };
        let mut saved: Registration = secret
            .data
            .as_ref()
            .and_then(|data| data.get(DATA_KEY))
            .and_then(|data| serde_json::from_slice(&data.0).ok())
            .ok_or_else(store_failed)?;
        saved.mode = setting_of(&secret, &saved).map_err(|()| store_failed())?;
        let Some(routing) = saved.routing() else {
            return Err(store_failed());
        };
        if !labelled(&secret, &saved)
            || saved.owner != owner
            || saved.agent != agent
            || saved.relay != relay
            || saved.effective_data_tier() != planned.effective_data_tier()
        {
            return Err(store_failed());
        }
        match routing {
            RegistrationRouting::CustomListV2(_) => return Err(store_failed()),
            // A binding written by a manager that routed only the worker's own
            // provider lacks the cross-provider marker, so that manager would
            // read it after a rollback and could launch on the developer
            // profile. Rewrite it with the marker before any automatic pin.
            RegistrationRouting::AutomaticV2(auto) if auto.cross_provider => {
                // Still verify planned.mode matches stored mode below before returning Ok(None).
                let _ = match (planned.mode, saved.mode) {
                    (_, Some(Setting::Off)) => return Err(store_failed()),
                    (planned, Some(stored)) if planned == Some(stored) => stored,
                    (None, Some(Setting::Default)) => Setting::Default,
                    (None, None) => Setting::Default,
                    _ => return Err(store_failed()),
                };
                return Ok(None);
            }
            RegistrationRouting::UnroutedV1 | RegistrationRouting::AutomaticV2(_) => {}
        }
        let setting = match (planned.mode, saved.mode) {
            (_, Some(Setting::Off)) => return Err(store_failed()),
            (planned, Some(stored)) if planned == Some(stored) => stored,
            // A concurrent launch bound it first.
            (None, Some(Setting::Default)) => Setting::Default,
            (None, None) => Setting::Default,
            _ => return Err(store_failed()),
        };
        saved.set_setting(Some(setting));
        let text = serde_json::to_vec(&saved).map_err(|_| store_failed())?;
        secret
            .data
            .get_or_insert_default()
            .insert(DATA_KEY.into(), k8s_openapi::ByteString(text));
        secret
            .metadata
            .labels
            .get_or_insert_default()
            .insert(LABEL.into(), label_value(saved.version).into());
        secret.metadata.managed_fields = None;
        let read = secret.metadata.resource_version.clone();
        match api.replace(&name, &PostParams::default(), &secret).await {
            Ok(written) => {
                return Ok(read
                    .zip(written.metadata.resource_version)
                    .map(|(read, written)| Binding { read, written }))
            }
            Err(kube::Error::Api(error)) if error.code == 409 => {}
            Err(_) => return Err(store_failed()),
        }
    }
    Err(store_failed())
}

/// Bind a worker's first agent-signed deploy that routes automatically
/// before its Sandbox starts. The deploy was planned when the worker had no
/// registration on its relay spelling ([`crate::routing::plan_provider_deploy`]),
/// so the worker gets one bound to `default`, from the deploy's own snapshot.
/// A registration that appeared since then is bound as planned, a worker
/// never configured, and keeps its snapshot; an owner's change in between
/// refuses the launch as retryable. If the deploy then fails, the bound
/// registration stays; a later deploy replaces its snapshot. A deploy whose
/// descriptor names another launch owner is refused before any write: its
/// owner could neither start nor manage the registration.
pub(crate) async fn bind_new(
    client: &kube::Client,
    namespace: &str,
    registration: &Registration,
) -> Result<(), Value> {
    if registration.payload["launch"]["owner_pubkey"].as_str()
        != Some(registration.owner.to_hex().as_str())
    {
        return Err(launch_owner_mismatch());
    }
    let snapshot = || {
        Registration::new(
            registration.owner,
            registration.agent,
            registration.payload.clone(),
        )
    };
    let mut bound = snapshot()?;
    bound.data_tier = registration.data_tier;
    bound.set_setting(Some(Setting::Default));
    // Only a create: a registration created concurrently keeps its
    // snapshot, its setting, and any owner change since.
    bound.create(client.clone(), namespace).await?;
    // That registration can be an unbound first save. Bind it as planned.
    let mut planned = snapshot()?;
    planned.data_tier = registration.data_tier;
    planned.set_setting(None);
    fence(client, namespace, &planned).await.map(|_| ())
}

/// A binding write of [`fence`]: the registration revision it replaced,
/// and the revision it wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub(crate) read: String,
    pub(crate) written: String,
}

/// A deploy whose descriptor names another launch owner than the verified
/// one, refused before any pin or registration write.
pub(crate) fn launch_owner_mismatch() -> Value {
    json!({"ok": false, "code": "launch_owner_mismatch",
        "error": "The deploy's launch owner is not the verified owner, so it cannot use work accounts.",
        "retryable": false})
}

/// Whether an unannotated worker has a pin from a custom list: an older
/// manager routed it and then cleared its list. That owner chose the
/// developer profile once, so the worker keeps it until the owner decides.
/// A manager with automatic routing writes `off` on every clear, so only
/// older clears are ambiguous.
async fn cleared(
    client: &kube::Client,
    namespace: &str,
    saved: &Registration,
) -> Result<bool, Value> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    // `!=` also selects pins without the label: every custom list's pin.
    let selector = format!(
        "{PIN_LABEL}=v1,{PIN_WORKER_LABEL}={},{PIN_SOURCE_LABEL}!={PIN_SOURCE_AUTO}",
        crate::routing::worker_key(saved.owner, saved.agent, &saved.relay)
    );
    let page = api
        .list(&ListParams::default().labels(&selector).limit(1))
        .await
        .map_err(|_| Refusal::Store.reply(None))?;
    Ok(!page.items.is_empty())
}

/// The owner's default and the revision it was read at. An absent Secret
/// is `auto` at the empty revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerDefault {
    pub(crate) mode: Mode,
    pub(crate) revision: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultFile {
    version: u32,
    owner: PublicKey,
    default: Mode,
}

/// The owner's default Secret name.
fn default_name(owner: PublicKey) -> String {
    let hash = Sha256::digest(format!("work-routing\n{owner}").as_bytes());
    format!("buzz-work-routing-{}", hex(&hash[..20]))
}

fn store_failed() -> Value {
    Refusal::Store.reply(None)
}

impl OwnerDefault {
    /// Read `owner`'s default. One that does not bind this owner and name
    /// fails closed.
    pub(crate) async fn load(
        client: &kube::Client,
        namespace: &str,
        owner: PublicKey,
    ) -> Result<Self, Value> {
        let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
        let name = default_name(owner);
        let Some(secret) = api.get_opt(&name).await.map_err(|_| store_failed())? else {
            return Ok(Self {
                mode: Mode::Auto,
                revision: String::new(),
            });
        };
        let labelled = secret
            .metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get(DEFAULT_LABEL))
            .map(String::as_str)
            == Some("v1");
        let file: DefaultFile = secret
            .data
            .as_ref()
            .and_then(|data| data.get(DEFAULT_KEY))
            .and_then(|data| serde_json::from_slice(&data.0).ok())
            .ok_or_else(store_failed)?;
        if !labelled
            || file.version != 1
            || file.owner != owner
            || secret.metadata.name.as_deref() != Some(&name)
        {
            return Err(store_failed());
        }
        Ok(Self {
            mode: file.default,
            revision: secret.metadata.resource_version.unwrap_or_default(),
        })
    }

    /// Write `mode` if the default is still at `revision`. The empty
    /// revision creates it. A lost response is safe to retry: a conflict
    /// whose stored value already equals `mode` is that write's success.
    pub(crate) async fn write(
        client: &kube::Client,
        namespace: &str,
        owner: PublicKey,
        revision: &str,
        mode: Mode,
    ) -> Result<Self, Value> {
        let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
        let name = default_name(owner);
        let text = serde_json::to_string(&DefaultFile {
            version: 1,
            owner,
            default: mode,
        })
        .map_err(|_| store_failed())?;
        let mut secret = Secret {
            string_data: Some(BTreeMap::from([(DEFAULT_KEY.into(), text)])),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secret.metadata.name = Some(name.clone());
        secret.metadata.namespace = Some(namespace.into());
        secret.metadata.labels = Some(BTreeMap::from([(DEFAULT_LABEL.into(), "v1".into())]));
        let written = if revision.is_empty() {
            api.create(&PostParams::default(), &secret).await
        } else {
            secret.metadata.resource_version = Some(revision.into());
            api.replace(&name, &PostParams::default(), &secret).await
        };
        match written {
            Ok(written) => Ok(Self {
                mode,
                revision: written.metadata.resource_version.unwrap_or_default(),
            }),
            Err(kube::Error::Api(error)) if error.code == 409 => {
                let current = Self::load(client, namespace, owner).await?;
                if current.mode == mode {
                    return Ok(current);
                }
                Err(conflict())
            }
            Err(_) => Err(store_failed()),
        }
    }
}

fn conflict() -> Value {
    json!({"ok": false, "code": "work_accounts_conflict",
        "error": "Work accounts changed. Refresh and review before retrying."})
}

/// One worker's row in the owner's preview: its own setting, what its
/// launches use, the accounts of an automatic list, and why a worker keeps
/// its developer profile.
pub(crate) fn row(saved: &Registration, revision: Option<&str>, plan: &Plan) -> Value {
    let setting = match (&saved.routes.is_empty(), saved.mode) {
        (false, _) => "custom",
        (true, Some(setting)) => setting.as_str(),
        (true, None) => "default",
    };
    let mut row = json!({"agent": saved.agent, "name": crate::agent_config::name(saved),
        "revision": revision, "setting": setting});
    if let Some(level) = &saved.level {
        row["level"] = json!(level);
    }
    if let Some(data_tier) = saved.data_tier {
        row["data_tier"] = json!(data_tier);
    }
    match plan {
        Plan::Custom => {
            let accounts: Vec<&str> = saved
                .routes
                .iter()
                .filter_map(Entry::account)
                .map(|route| route.account.as_str())
                .collect();
            row["uses"] = "custom".into();
            row["accounts"] = json!(accounts);
        }
        Plan::Developer(why) => {
            row["uses"] = "developer".into();
            row["reason"] = why.code().into();
            if *why == Why::Cleared {
                row["review"] = true.into();
            }
        }
        // An automatic row names no provider: its launches select across
        // providers, in pool order. A manager that routed only the
        // worker's own provider named it.
        Plan::Auto { pool, tier_blocked } => {
            let accounts: Vec<&String> = pool.tiers.iter().flatten().collect();
            row["uses"] = "auto".into();
            row["accounts"] = json!(accounts);
            if accounts.is_empty() {
                row["reason"] = if *tier_blocked {
                    "data_tier_denied"
                } else {
                    "no_ready_account"
                }
                .into();
            }
        }
    }
    row
}

/// While the operator switch is off, a routed or bound worker's launches
/// are refused: its row says so.
fn disabled(mut row: Value, policy: &Policy) -> Value {
    if !policy.enabled && matches!(row["uses"].as_str(), Some("auto" | "custom")) {
        row["reason"] = "routing_disabled".into();
    }
    row
}

/// Run a routing action (`routing`, `set_default`, `set_mode`) for
/// `owner`, the verified owner or the owner's enrolled hosted gateway.
pub(crate) async fn run(
    request: crate::work_accounts::Request,
    client: kube::Client,
    namespace: &str,
    owner: PublicKey,
    policy: &Policy,
) -> Value {
    match execute(request, &client, namespace, owner, policy).await {
        Ok(value) | Err(value) => value,
    }
}

async fn execute(
    request: crate::work_accounts::Request,
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    policy: &Policy,
) -> Result<Value, Value> {
    use crate::work_accounts::{failed, Request};
    // While the operator switch is off, an owner may still read the
    // preview and choose the developer profile for a worker: that is how a
    // refused bound worker recovers.
    let recovery = matches!(
        request,
        Request::Routing { .. }
            | Request::SetMode {
                mode: Setting::Off,
                ..
            }
    );
    if !policy.enabled && !recovery {
        return Err(failed(RefusalCode::WorkAccountsDisabled));
    }
    let invalid = || failed(RefusalCode::InvalidWorkAccounts);
    let unavailable = || failed(RefusalCode::WorkAccountsUnavailable);
    let mut defaults = Defaults::new(owner);
    match request {
        Request::Routing { relay } => {
            let relay = crate::mobile_launch::relay_endpoint(&relay).map_err(|_| invalid())?;
            let store = Store::load(client.clone(), namespace, owner).await?;
            let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
            let (saved, truncated) =
                crate::agent_config::registrations(&api, owner, &relay, namespace).await?;
            let mut workers = Vec::with_capacity(saved.len());
            for (saved, revision) in &saved {
                let plan = plan(client, namespace, policy, saved, &store, &mut defaults)
                    .await
                    .map_err(|_| unavailable())?;
                workers.push(disabled(row(saved, revision.as_deref(), &plan), policy));
            }
            let default = OwnerDefault::load(client, namespace, owner)
                .await
                .map_err(|_| unavailable())?;
            Ok(
                json!({"ok": true, "default": default.mode, "default_revision": default.revision,
                "workers": workers, "workers_truncated": truncated}),
            )
        }
        Request::SetDefault { revision, default } => {
            if revision.len() > 256 {
                return Err(invalid());
            }
            let current = OwnerDefault::load(client, namespace, owner)
                .await
                .map_err(|_| unavailable())?;
            let written = if current.revision != revision {
                // A retried write whose value already holds succeeded.
                if current.mode != default {
                    return Err(conflict());
                }
                current
            } else {
                OwnerDefault::write(client, namespace, owner, &revision, default)
                    .await
                    .map_err(|error| match ManagerError::reply_code(&error) {
                        Some(RefusalCode::WorkAccountsConflict) => error,
                        _ => unavailable(),
                    })?
            };
            Ok(json!({"ok": true, "default": written.mode, "default_revision": written.revision}))
        }
        Request::SetMode {
            agent,
            relay,
            revision,
            mode,
        } => {
            let relay = crate::mobile_launch::relay_endpoint(&relay).map_err(|_| invalid())?;
            if revision.is_empty() || revision.len() > 256 {
                return Err(invalid());
            }
            let mode = Some(mode);
            // Every setting leaves the custom list: `auto` and `off` replace
            // it, and `default` follows the owner's default. The write needs
            // no other read, so a failed preview read never blocks it.
            let (secret, saved) = crate::work_accounts::rewrite(
                client,
                (namespace, owner, agent, &relay),
                &revision,
                |saved| saved.routes.is_empty() && saved.mode == mode,
                |saved| {
                    saved.set_routes(Vec::new(), Default::default());
                    saved.set_setting(mode);
                },
            )
            .await?;
            // The setting is saved. A failed preview read must not report
            // the write as failed, so the row says only that.
            let revision = secret.metadata.resource_version.as_deref();
            let preview = match Store::load(client.clone(), namespace, owner).await {
                Ok(store) => plan(client, namespace, policy, &saved, &store, &mut defaults).await,
                Err(error) => Err(error),
            };
            let worker = match preview {
                Ok(plan) => disabled(row(&saved, revision, &plan), policy),
                Err(_) => {
                    let mut worker = row(&saved, revision, &Plan::Developer(Why::NoAccounts));
                    worker["uses"] = "unknown".into();
                    worker["reason"] = "preview_unavailable".into();
                    worker
                }
            };
            Ok(json!({"ok": true, "worker": worker}))
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
#[path = "auto_routing_tests.rs"]
mod tests;
