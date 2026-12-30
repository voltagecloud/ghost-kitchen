//! Owner-authorized mobile starts. Launch credentials stay in a namespaced
//! Secret on the manager's substrate, never on the phone or in relay history.

use std::collections::BTreeMap;

use buzz_backend_kubernetes::{provider, wire};
use k8s_openapi::api::core::v1::Secret;
use kube::{api::PostParams, Api};
use nostr::{Event, Keys, PublicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::manager::refusal;
use buzz_session_control::work_accounts::{routes_valid, Entry, ListPolicy};

pub(crate) const DATA_KEY: &str = "launch.json";
pub(crate) const LABEL: &str = "buzz.voltage.cloud/mobile-launch";
/// Label selector for registrations of every version. Readers then check
/// the label against the stored version with [`labelled`].
pub(crate) const SELECTOR: &str = LABEL;

/// The label value a registration of `version` is stored under. A routed
/// (version 2) registration is labelled `v2`. Managers older than work
/// account routing read and write only `v1`, so they neither launch a routed
/// worker with the developer's profile nor overwrite its list.
pub(crate) const fn label_value(version: u32) -> &'static str {
    if version >= 2 {
        "v2"
    } else {
        "v1"
    }
}

fn label_of(secret: &Secret) -> Option<&str> {
    secret
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(LABEL))
        .map(String::as_str)
}

/// Whether `secret` carries a registration label this manager reads.
pub(crate) fn is_registration(secret: &Secret) -> bool {
    matches!(label_of(secret), Some("v1" | "v2"))
}

/// Whether `secret`'s label matches the version of its parsed `saved` body.
pub(crate) fn labelled(secret: &Secret, saved: &Registration) -> bool {
    label_of(secret) == Some(label_value(saved.version))
}
/// Frozen legacy channel for existing Paseo providers. New launches never write it.
pub(crate) const CHANNEL_ANNOTATION: &str = "buzz.voltage.cloud/paseo-channel";
/// How far a mention's `created_at`, its signer's clock, may run ahead of this
/// manager's clock. Admission refuses a mention further ahead. A mention's
/// recovery subtracts the same allowance ([`Start::recovery`]), so it only
/// restores a session that ended before the mention was first admitted. A
/// mention sent within this allowance after its session ended gets the
/// ordinary refusal; the next mention recovers.
const MAX_CLOCK_LEAD_SECS: u64 = 60;

fn store_failed() -> Value {
    refusal(
        wire::ErrorCode::LaunchStoreFailed,
        "the saved mobile launch could not be read or updated; retry",
    )
}

pub(crate) fn relay_endpoint(text: &str) -> Result<String, Value> {
    let url = url::Url::parse(text).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "wss" | "ws") || url.host_str().is_none() {
        return Err(invalid());
    }
    // Desktop supports relay paths and queries. Preserve the full endpoint
    // in the community binding; distinct paths on one host must not collide.
    if url.path() == "/" && url.query().is_none() && url.fragment().is_none() {
        Ok(url.as_str().trim_end_matches('/').to_owned())
    } else {
        Ok(url.to_string())
    }
}

/// A channel ID as the relay writes it: a lowercase, hyphenated UUID.
pub(crate) fn is_channel_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

fn invalid() -> Value {
    refusal(
        wire::ErrorCode::InvalidStart,
        "start requires the owner's signed channel message addressing this agent",
    )
}

/// A launch snapshot registered by a successful, agent-signed deploy.
/// Deliberately has no Debug implementation: the payload contains credentials.
///
/// Version 1 launches with the developer's profile. Version 2 adds the
/// owner's ordered work account list (`docs/work-account-routing.md`) and is
/// stored under the `v2` label ([`label_value`]). An older manager lists,
/// starts, and saves only `v1` registrations, so it refuses a routed worker
/// instead of starting it with the developer's profile or dropping its list.
/// An older manager's agent-signed `Deploy` never reads the registration, so
/// a rollback past this version needs every list cleared first.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub(crate) version: u32,
    pub(crate) owner: PublicKey,
    pub(crate) agent: PublicKey,
    pub(crate) relay: String,
    pub(crate) payload: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) routes: Vec<Entry>,
    /// The list's fallback and review policy. Only a version 2 list has one.
    #[serde(default, skip_serializing_if = "ListPolicy::is_default")]
    pub(crate) policy: ListPolicy,
    /// The setting of a worker that may route automatically: `auto`, or
    /// `default` (follow the owner's default). It is in the body, stored as
    /// version 2, so an older manager, which refuses unknown body fields and
    /// any unreadable `v2` registration, refuses the worker instead of
    /// launching it on the developer profile, and cannot clear a list under
    /// a stale setting (`docs/work-account-routing.md` §Mixed versions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) automatic: Option<crate::auto_routing::Setting>,
    /// Written with every automatic setting by managers that route
    /// automatically across providers. A manager that routes only the
    /// worker's own provider refuses this unknown field, so after a
    /// rollback it refuses the worker instead of launching it on the
    /// developer profile. A binding without it, from such a manager, is
    /// rewritten before the worker's next automatic pin
    /// ([`crate::auto_routing::fence`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cross_provider: bool,
    /// Optional persona complexity level (`standard`, `deep`, etc.) resolved
    /// against the owner's `ModelPolicy` on routed launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) level: Option<String>,
    /// The worker's setting: [`Self::automatic`], or `off` from the
    /// registration Secret's annotation
    /// ([`crate::auto_routing::MODE_ANNOTATION`]). `off` means what an older
    /// manager's clear means, so it may stay readable by one. `None` is a
    /// worker never configured: it follows the owner's default.
    #[serde(skip)]
    pub(crate) mode: Option<crate::auto_routing::Setting>,
}

/// Valid automatic routing body setting persisted in a version 2 registration.
/// (`Setting::Off` lives only in the Secret annotation, never the JSON body.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutomaticSetting {
    Auto,
    Default,
}

impl AutomaticSetting {
    pub(crate) const fn from_setting(setting: crate::auto_routing::Setting) -> Option<Self> {
        match setting {
            crate::auto_routing::Setting::Auto => Some(Self::Auto),
            crate::auto_routing::Setting::Default => Some(Self::Default),
            crate::auto_routing::Setting::Off => None,
        }
    }

    pub(crate) const fn into_setting(self) -> crate::auto_routing::Setting {
        match self {
            Self::Auto => crate::auto_routing::Setting::Auto,
            Self::Default => crate::auto_routing::Setting::Default,
        }
    }
}

/// Validated custom account list state of a version 2 [`Registration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CustomListRouting<'a> {
    pub(crate) routes: &'a [Entry],
    pub(crate) policy: &'a ListPolicy,
}

/// Validated automatic routing state of a version 2 [`Registration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutomaticRouting {
    pub(crate) setting: AutomaticSetting,
    pub(crate) cross_provider: bool,
}

impl AutomaticRouting {
    pub(crate) const fn setting(self) -> crate::auto_routing::Setting {
        self.setting.into_setting()
    }
}

/// Validated routing mode of a [`Registration`] body.
///
/// Captures the exact v1/v2 K8s Secret JSON invariants:
/// - `UnroutedV1`: version 1, empty routes, default policy, no automatic body
///   setting, `cross_provider == false`.
/// - `CustomListV2`: version 2, non-empty valid routes, no automatic body
///   setting, `cross_provider == false`.
/// - `AutomaticV2`: version 2, empty routes, default policy, automatic setting
///   (`auto` or `default`), optional `cross_provider` marker (legacy bindings
///   from older managers may have `cross_provider == false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistrationRouting<'a> {
    UnroutedV1,
    CustomListV2(CustomListRouting<'a>),
    AutomaticV2(AutomaticRouting),
}

#[cfg(test)]
impl RegistrationRouting<'_> {
    pub(crate) const fn version(self) -> u32 {
        match self {
            Self::UnroutedV1 => 1,
            Self::CustomListV2(_) | Self::AutomaticV2(_) => 2,
        }
    }

    pub(crate) const fn label_value(self) -> &'static str {
        label_value(self.version())
    }
}

impl Registration {
    /// Bind a desktop launch snapshot to its verified owner, agent and relay.
    pub fn new(owner: PublicKey, agent: PublicKey, payload: Value) -> Result<Self, Value> {
        let relay = payload["relay_url"]
            .as_str()
            .and_then(|text| relay_endpoint(text).ok())
            .ok_or_else(|| {
                refusal(
                    wire::ErrorCode::InvalidLaunchRegistration,
                    "desktop launch registration requires a valid ws:// or wss:// relay URL",
                )
            })?;
        Ok(Self {
            version: 1,
            owner,
            agent,
            relay,
            payload,
            routes: Vec::new(),
            policy: ListPolicy::default(),
            automatic: None,
            cross_provider: false,
            level: None,
            mode: None,
        })
    }

    /// Classify the registration's stored routing state, or `None` if its
    /// fields violate v1/v2 invariants (invalid version, conflicting routes
    /// and automatic setting, invalid routes/level, or stray `cross_provider`
    /// marker).
    pub(crate) fn routing(&self) -> Option<RegistrationRouting<'_>> {
        if !self
            .level
            .as_deref()
            .is_none_or(crate::model_policy::is_level_name)
        {
            return None;
        }
        let unrouted = self.routes.is_empty() && self.policy.is_default();
        match (self.version, self.automatic) {
            (1, None) if unrouted && !self.cross_provider => Some(RegistrationRouting::UnroutedV1),
            (2, None)
                if !self.routes.is_empty()
                    && routes_valid(&self.routes)
                    && !self.cross_provider =>
            {
                Some(RegistrationRouting::CustomListV2(CustomListRouting {
                    routes: &self.routes,
                    policy: &self.policy,
                }))
            }
            (2, Some(setting)) if unrouted => {
                let setting = AutomaticSetting::from_setting(setting)?;
                Some(RegistrationRouting::AutomaticV2(AutomaticRouting {
                    setting,
                    cross_provider: self.cross_provider,
                }))
            }
            _ => None,
        }
    }

    /// A version this manager reads: 1 without a list or automatic
    /// setting, or 2 with either a valid list or an automatic setting.
    pub(crate) fn supported(&self) -> bool {
        self.routing().is_some()
    }

    /// The version a list and automatic setting are stored as, and the
    /// cross-provider marker every automatic setting carries.
    pub(crate) fn sync_version(&mut self) {
        self.version = if self.routes.is_empty() && self.automatic.is_none() {
            1
        } else {
            2
        };
        self.cross_provider = self.automatic.is_some();
    }

    /// Replace the owner's account list and its policy. An empty list drops
    /// the policy; a list replaces any automatic setting.
    pub(crate) fn set_routes(&mut self, routes: Vec<Entry>, policy: ListPolicy) {
        self.policy = if routes.is_empty() {
            ListPolicy::default()
        } else {
            self.automatic = None;
            policy
        };
        self.routes = routes;
        self.sync_version();
    }

    /// Set the worker's own setting. `auto` and `default` go in the body;
    /// `off` is the caller's annotation. A custom list keeps no setting.
    pub(crate) fn set_setting(&mut self, setting: Option<crate::auto_routing::Setting>) {
        use crate::auto_routing::Setting;
        self.mode = setting;
        self.automatic = setting.filter(|s| *s != Setting::Off && self.routes.is_empty());
        self.sync_version();
    }

    pub(crate) fn name(owner: PublicKey, agent: PublicKey, relay: &str) -> String {
        let hash = Sha256::digest(format!("{owner}\n{agent}\n{relay}").as_bytes());
        let hex: String = hash[..20].iter().map(|b| format!("{b:02x}")).collect();
        format!("buzz-mobile-launch-{hex}")
    }

    /// One atomic create or resourceVersion-checked replace. A conflict is
    /// bounded; a failed save is returned instead of claiming full success.
    pub async fn save(&self, client: kube::Client, namespace: &str) -> Result<(), Value> {
        self.write(client, namespace, false).await.map(|_| ())
    }

    /// Create the registration only if it is missing. Whether it was
    /// created: an existing one, even one created concurrently, is never
    /// replaced ([`crate::auto_routing::bind_new`]).
    pub(crate) async fn create(
        &self,
        client: kube::Client,
        namespace: &str,
    ) -> Result<bool, Value> {
        self.write(client, namespace, true).await
    }

    async fn write(
        &self,
        client: kube::Client,
        namespace: &str,
        create_only: bool,
    ) -> Result<bool, Value> {
        let api: Api<Secret> = Api::namespaced(client, namespace);
        let name = Self::name(self.owner, self.agent, &self.relay);
        for _ in 0..3 {
            let prior = api.get_opt(&name).await.map_err(|_| store_failed())?;
            if create_only && prior.is_some() {
                return Ok(false);
            }
            // Only the direct owner edits the account list. An agent-signed
            // redeploy keeps it; an unreadable prior list is never dropped.
            // The automatic setting is the owner's too, and is kept.
            let PriorRegistration {
                routes,
                policy,
                automatic,
                level,
            } = match prior.as_ref().and_then(|s| s.data.as_ref()?.get(DATA_KEY)) {
                Some(data) => prior_routes(&data.0).ok_or_else(store_failed)?,
                None => PriorRegistration::default(),
            };
            let mut saved = Self {
                version: 1,
                owner: self.owner,
                agent: self.agent,
                relay: self.relay.clone(),
                payload: self.payload.clone(),
                routes: Vec::new(),
                policy: ListPolicy::default(),
                automatic: None,
                cross_provider: false,
                level: level.or_else(|| self.level.clone()),
                mode: None,
            };
            saved.set_routes(routes, policy);
            // A first save may carry a binding ([`crate::auto_routing::bind_new`]).
            saved.automatic = automatic
                .or(self.automatic.filter(|_| prior.is_none()))
                .filter(|_| saved.routes.is_empty());
            saved.sync_version();
            let text = serde_json::to_string(&saved).map_err(|_| store_failed())?;
            if prior.as_ref().is_some_and(|prior| !is_registration(prior)) {
                return Err(store_failed());
            }
            let mut secret = Secret {
                string_data: Some(BTreeMap::from([(DATA_KEY.into(), text)])),
                type_: Some("Opaque".into()),
                ..Default::default()
            };
            secret.metadata.name = Some(name.clone());
            secret.metadata.namespace = Some(namespace.into());
            secret.metadata.labels = Some(BTreeMap::from([(
                LABEL.into(),
                label_value(saved.version).into(),
            )]));
            // Preserve legacy annotations and registration age across redeploys.
            secret.metadata.annotations =
                prior.as_ref().and_then(|s| s.metadata.annotations.clone());
            if let Some(annotations) = &mut secret.metadata.annotations {
                annotations.remove(crate::agent_config::EDIT_MARKER);
            }
            secret.metadata.creation_timestamp = prior
                .as_ref()
                .and_then(|s| s.metadata.creation_timestamp.clone());
            secret.metadata.resource_version = prior
                .as_ref()
                .and_then(|s| s.metadata.resource_version.clone());
            let saved = if prior.is_some() {
                api.replace(&name, &PostParams::default(), &secret).await
            } else {
                api.create(&PostParams::default(), &secret).await
            };
            match saved {
                Ok(_) => return Ok(true),
                Err(kube::Error::Api(error)) if error.code == 409 => {}
                Err(_) => return Err(store_failed()),
            }
        }
        Err(store_failed())
    }
}

/// The account list, policy and automatic setting in a stored
/// registration's JSON, or None when any cannot be read. A registration
/// without a list has an empty one and the default policy.
#[derive(Default, Deserialize)]
struct PriorRegistration {
    #[serde(default)]
    routes: Vec<Entry>,
    #[serde(default)]
    policy: ListPolicy,
    #[serde(default)]
    automatic: Option<crate::auto_routing::Setting>,
    #[serde(default)]
    level: Option<String>,
}

fn prior_routes(data: &[u8]) -> Option<PriorRegistration> {
    let prior: PriorRegistration = serde_json::from_slice(data).ok()?;
    (routes_valid(&prior.routes)
        && prior
            .level
            .as_deref()
            .is_none_or(crate::model_policy::is_level_name))
    .then_some(prior)
}

/// Access to the owner's profile is broader than interactive discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Authority {
    /// The channel's sharing grant determines the profile.
    Managed,
    /// Full profile, including scheduled workflows and verified handoffs.
    Owner,
    /// A person started the thread directly or through a live gateway.
    Interactive,
}

impl Authority {
    /// A continuation or delegated launch retains the full profile only.
    pub(crate) fn inherited(full: bool) -> Self {
        if full {
            Self::Owner
        } else {
            Self::Managed
        }
    }

    pub(crate) fn full(self) -> bool {
        self != Self::Managed
    }
}

/// A verified owner mention, with its immutable channel and thread binding.
pub(crate) struct Start {
    owner: PublicKey,
    agent: PublicKey,
    relay: String,
    scope: Value,
    replay_floor: u64,
    /// Whether the owner or a shared requester asked, for the Claude
    /// owner-only rule.
    requester: crate::routing::Requester,
    authority: Authority,
    /// How far back the harness may replay (`BUZZ_ACP_REPLAY_FLOOR_MAX_AGE`).
    /// Only a usage-limit continuation sets it; its failed request can be
    /// older than the harness's 15-minute default.
    replay_max_age: Option<u64>,
    apps: crate::connectors::Apps,
    /// Explicit opt-in staging test profile name, accepted ONLY on direct
    /// owner-signed `Op::Start` (`Start::admit`). Never populated by mentions,
    /// gateways, shared tasks, direct jobs, swarms, or continuations.
    staging_test_profile: Option<String>,
}

impl Start {
    pub(crate) fn scope(&self) -> &Value {
        &self.scope
    }

    pub(crate) fn staging_test_profile(&self) -> Option<&str> {
        self.staging_test_profile.as_deref()
    }
}

/// The exact registration revision and route chosen before the continuation notice.
pub(crate) struct Continuation {
    pub(crate) pinned: crate::routing::Pinned,
    revision: String,
}

#[cfg(test)]
impl Continuation {
    pub(crate) fn revision(&self) -> &str {
        &self.revision
    }
}

/// A checked launch and how a routed one reaches its account.
#[derive(Debug)]
pub(crate) struct Launch {
    pub(crate) request: wire::Request,
    pub(crate) delivery: Option<crate::routing::Delivery>,
    pub(crate) authority: Authority,
}

impl Launch {
    /// Bind a routed launch to its account. Run after every other target
    /// adjustment, so the routed settings win.
    pub(crate) fn bind(&mut self, target: &mut provider::Target) -> Result<(), Value> {
        match &self.delivery {
            Some(delivery) => delivery.apply(&mut self.request, target),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartPayload {
    agent_pubkey: PublicKey,
    relay_url: String,
    trigger: Event,
    #[serde(default)]
    staging_test_profile: Option<String>,
}

/// Fresh gateway authority, optionally carrying the relay identity needed to
/// reverify workflow provenance. This context is never accepted from the wire.
pub(crate) struct GatewayRequest {
    pub(crate) delegation: buzz_sdk::gateway::Live,
    pub(crate) workflow_relay: Option<PublicKey>,
}

impl Start {
    /// Verify gateway authority again at the launch boundary. A workflow may
    /// act only for its proven gateway owner, never for an arbitrary tagged key.
    #[cfg(test)]
    pub(crate) fn gateway(
        payload: impl std::borrow::Borrow<Value>,
        request: &GatewayRequest,
        request_time: u64,
    ) -> Result<Self, Value> {
        let parsed = StartPayload::deserialize(payload.borrow()).map_err(|_| invalid())?;
        if parsed.staging_test_profile.is_some() {
            return Err(invalid());
        }
        Self::gateway_event(
            parsed.agent_pubkey,
            &parsed.relay_url,
            &parsed.trigger,
            request,
            request_time,
        )
    }

    /// Verify gateway authority again at the launch boundary directly from a
    /// verified [`Event`], avoiding JSON Value round-trips.
    pub(crate) fn gateway_event(
        agent_pubkey: PublicKey,
        relay_url: &str,
        trigger: &Event,
        request: &GatewayRequest,
        request_time: u64,
    ) -> Result<Self, Value> {
        let Some(relay) = request.workflow_relay else {
            if !request.delegation.is_live_at(request_time) {
                return Err(invalid());
            }
            return Self::admit_signed_event(
                agent_pubkey,
                relay_url,
                trigger,
                request.delegation.owner(),
                request.delegation.gateway(),
                request_time,
            );
        };
        if !request.delegation.is_live_at(request_time)
            || agent_pubkey == request.delegation.gateway()
            || buzz_sdk::workflow::gateway_owner(trigger, relay, agent_pubkey)
                != Some(request.delegation.gateway())
        {
            return Err(invalid());
        }
        let mut start = Self::admit_signed_event(
            agent_pubkey,
            relay_url,
            trigger,
            request.delegation.owner(),
            relay,
            request_time,
        )?;
        start.apps.clear();
        start.authority = Authority::Owner;
        Ok(start)
    }
    /// Only after manager validation of the live same-owner parent and budget,
    /// or of a journaled result for a thread that already ran with the full
    /// profile.
    pub(crate) fn with_parent(mut self, verified: bool) -> Self {
        self.authority = Authority::inherited(verified);
        self
    }

    /// Construct a confined launch only after fresh sharing verification and
    /// atomic budget admission. This never manufactures an owner-signed event.
    pub(crate) fn shared(
        task: buzz_sdk::sharing::policy::Task,
        relay: &str,
        event: &Event,
    ) -> Result<Self, Value> {
        if task.trigger != event.id || task.requester != event.pubkey {
            return Err(invalid());
        }
        let scope = json!({"channel_id":task.scope.channel,"thread_root":task.scope.root});
        provider::check_sandbox_scope(&json!({"sandbox":scope})).map_err(|_| invalid())?;
        Ok(Self {
            owner: task.owner,
            agent: task.agent,
            relay: relay_endpoint(relay)?,
            scope,
            replay_floor: event.created_at.as_secs(),
            // The verified human the task acts for. Only the owner's own
            // request, through a gateway or handoff, may use the owner's
            // Claude subscription.
            requester: if task.human == task.owner {
                crate::routing::Requester::Owner
            } else {
                crate::routing::Requester::Shared
            },
            authority: Authority::Managed,
            apps: Default::default(),
            replay_max_age: None,
            staging_test_profile: None,
        })
    }

    /// Verify the owner's signed mention and derive its immutable thread scope.
    pub fn admit(
        payload: impl std::borrow::Borrow<Value>,
        owner: PublicKey,
        request_time: u64,
    ) -> Result<Self, Value> {
        let parsed = StartPayload::deserialize(payload.borrow()).map_err(|_| invalid())?;
        let staging_test_profile = match parsed.staging_test_profile {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed != raw {
                    return Err(invalid());
                }
                Some(raw)
            }
        };
        let mut start = Self::admit_signed_event(
            parsed.agent_pubkey,
            &parsed.relay_url,
            &parsed.trigger,
            owner,
            owner,
            request_time,
        )?;
        start.staging_test_profile = staging_test_profile;
        Ok(start)
    }

    /// Direct-event variant of [`Self::admit`] avoiding JSON Value round-trips.
    pub(crate) fn admit_event(
        agent_pubkey: PublicKey,
        relay_url: &str,
        trigger: &Event,
        owner: PublicKey,
        request_time: u64,
    ) -> Result<Self, Value> {
        Self::admit_signed_event(agent_pubkey, relay_url, trigger, owner, owner, request_time)
    }

    /// Verify a live owner-delegated gateway's signed mention and derive its
    /// immutable thread scope. The launch runs exactly as the owner's own
    /// mention would: same namespace, registration, and identity policy. The
    /// gateway can never address itself or the owner as the agent.
    #[cfg(test)]
    pub(crate) fn delegated(
        payload: impl std::borrow::Borrow<Value>,
        delegation: &buzz_sdk::gateway::Live,
        request_time: u64,
    ) -> Result<Self, Value> {
        if !delegation.is_live_at(request_time) {
            return Err(invalid());
        }
        let parsed = StartPayload::deserialize(payload.borrow()).map_err(|_| invalid())?;
        if parsed.staging_test_profile.is_some() {
            return Err(invalid());
        }
        Self::admit_signed_event(
            parsed.agent_pubkey,
            &parsed.relay_url,
            &parsed.trigger,
            delegation.owner(),
            delegation.gateway(),
            request_time,
        )
    }

    /// The channel and thread a `signer`'s mention would bind, for replies and
    /// durable journaling only. This confers no launch authority.
    pub(crate) fn thread_of_event(
        agent_pubkey: PublicKey,
        relay_url: &str,
        trigger: &Event,
        owner: PublicKey,
        signer: PublicKey,
        request_time: u64,
    ) -> Result<(String, String), Value> {
        let start = Self::admit_signed_event(
            agent_pubkey,
            relay_url,
            trigger,
            owner,
            signer,
            request_time,
        )?;
        let (channel, root) = start.conversation();
        Ok((channel.into(), root.into()))
    }

    fn admit_signed_event(
        agent_pubkey: PublicKey,
        relay_url: &str,
        event: &Event,
        owner: PublicKey,
        signer: PublicKey,
        request_time: u64,
    ) -> Result<Self, Value> {
        let agent_hex = agent_pubkey.to_hex();
        let tags: Vec<&[String]> = event.tags.iter().map(|tag| tag.as_slice()).collect();
        let channels: Vec<_> = tags
            .iter()
            .filter(|t| t.first().map(String::as_str) == Some("h"))
            .collect();
        let addressed = tags.iter().any(|t| {
            t.first().map(String::as_str) == Some("p")
                && t.get(1).map(String::as_str) == Some(agent_hex.as_str())
        });
        if event.verify().is_err()
            || event.pubkey != signer
            || agent_pubkey == owner
            || agent_pubkey == signer
            || !matches!(event.kind.as_u16(), 9 | 40002)
            || event.created_at.as_secs() > request_time.saturating_add(MAX_CLOCK_LEAD_SECS)
            || !addressed
            || channels.len() != 1
            || channels[0].len() != 2
        {
            return Err(invalid());
        }
        let marked = |marker: &str| -> Vec<&str> {
            tags.iter()
                .filter(|t| {
                    t.first().map(String::as_str) == Some("e")
                        && t.get(3).map(String::as_str) == Some(marker)
                })
                .filter_map(|t| t.get(1).map(String::as_str))
                .collect()
        };
        let roots = marked("root");
        let replies = marked("reply");
        let unmarked = tags.iter().any(|tag| {
            tag.first().map(String::as_str) == Some("e")
                && !matches!(
                    tag.get(3).map(String::as_str),
                    Some("root" | "reply" | "mention")
                )
        });
        if roots.len() > 1 || replies.len() > 1 || unmarked {
            return Err(invalid());
        }
        let id = event.id.to_hex();
        let root = roots.first().or(replies.first()).copied().unwrap_or(&id);
        let scope = json!({"channel_id": channels[0][1], "thread_root": root});
        provider::check_sandbox_scope(&json!({"sandbox": scope})).map_err(|_| invalid())?;
        Ok(Self {
            owner,
            agent: agent_pubkey,
            relay: relay_endpoint(relay_url)?,
            scope,
            replay_floor: event.created_at.as_secs(),
            requester: crate::routing::Requester::Owner,
            authority: Authority::Interactive,
            apps: crate::connectors::requested(&event.content),
            replay_max_age: None,
            staging_test_profile: None,
        })
    }

    /// The manager's own continuation of a Claude runner's thread after its
    /// account reached a usage limit (`crate::continuation`). It acts for the
    /// owner: only the owner's requests ever run on a Claude subscription.
    /// The replay starts at `floor`, the failed request, which the caller
    /// has already bounded to [`crate::continuation::MAX_FLOOR_AGE`]. The
    /// harness measures its window from its own start, which can come many
    /// minutes after the continuation began, so the window is that whole
    /// bound rather than the floor's age now.
    pub(crate) fn continuation(
        owner: PublicKey,
        agent: PublicKey,
        relay: &str,
        (channel, root): (&str, &str),
        floor: u64,
        owner_started: bool,
    ) -> Result<Self, Value> {
        let scope = json!({"channel_id": channel, "thread_root": root});
        provider::check_sandbox_scope(&json!({"sandbox": scope})).map_err(|_| invalid())?;
        Ok(Self {
            owner,
            agent,
            relay: relay_endpoint(relay)?,
            scope,
            replay_floor: floor,
            requester: crate::routing::Requester::Owner,
            authority: Authority::inherited(owner_started),
            apps: Default::default(),
            replay_max_age: Some(crate::continuation::MAX_FLOOR_AGE),
            staging_test_profile: None,
        })
    }

    /// A direct controller-authenticated job launch (`POST /v1/jobs/start`)
    /// bypassing Nostr mention-launch and `job-bind-*` Secrets while reusing
    /// registration verification and work-account routing.
    pub(crate) fn direct_job(
        owner: PublicKey,
        agent: PublicKey,
        relay: &str,
        channel_id: &str,
        thread_root: &str,
        replay_floor: u64,
    ) -> Result<Self, Value> {
        let scope = json!({"channel_id": channel_id, "thread_root": thread_root});
        provider::check_sandbox_scope(&json!({"sandbox": scope})).map_err(|_| invalid())?;
        Ok(Self {
            owner,
            agent,
            relay: relay_endpoint(relay)?,
            scope,
            replay_floor,
            requester: crate::routing::Requester::Owner,
            // A controller job or a swarm worker is not a person's start:
            // the channel's sharing grant decides its profile.
            authority: Authority::Managed,
            apps: Default::default(),
            replay_max_age: None,
            staging_test_profile: None,
        })
    }

    /// A routing-layer swarm worker launch (`Op::Swarm`), attaching swarm
    /// annotations to the thread-scoped Sandbox while reusing registration
    /// verification and work-account routing.
    pub(crate) fn swarm(
        owner: PublicKey,
        agent: PublicKey,
        relay: &str,
        channel_id: &str,
        thread_root: &str,
        replay_floor: u64,
        meta: buzz_backend_kubernetes::provider::SwarmMeta,
    ) -> Result<Self, Value> {
        let scope = json!({
            "channel_id": channel_id,
            "thread_root": thread_root,
            "swarm": meta,
        });
        provider::check_sandbox_scope(&json!({"sandbox": scope})).map_err(|_| invalid())?;
        Ok(Self {
            owner,
            agent,
            relay: relay_endpoint(relay)?,
            scope,
            replay_floor,
            requester: crate::routing::Requester::Owner,
            authority: Authority::Managed,
            apps: Default::default(),
            replay_max_age: None,
            staging_test_profile: None,
        })
    }

    /// Only the scheduler supplies the brief of a verified, admitted worker.
    pub(crate) fn with_brief(mut self, brief: &str) -> Self {
        self.apps = crate::connectors::requested(brief);
        self
    }

    /// The addressed agent, used to confine the managed provider target.
    pub fn agent(&self) -> PublicKey {
        self.agent
    }

    /// Verified channel and thread for an ordinary startup failure reply.
    pub(crate) fn conversation(&self) -> (&str, &str) {
        (
            self.scope["channel_id"].as_str().unwrap_or_default(),
            self.scope["thread_root"].as_str().unwrap_or_default(),
        )
    }

    /// Read only the verified owner's namespace. Recheck all saved identity
    /// bindings and attestation before invoking the ordinary confined provider.
    pub async fn request(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
    ) -> Result<Launch, Value> {
        self.deploy(client, namespace, routing, None, None).await
    }

    /// Build a fresh, unrouted launch from the registered worker Secret for an
    /// authorized staging-test recording session. Skips work-account routing so
    /// no routed profile, AWS Secrets Manager ARN, or account volume is attached.
    pub(crate) async fn request_staging_test(
        &self,
        client: kube::Client,
        namespace: &str,
    ) -> Result<Launch, Value> {
        let (saved, _) = self.saved(client, namespace).await?;
        let mut payload = json!({
            "op": "deploy",
            "agent": saved.payload,
            "provider_config": {
                "sandbox": self.scope.clone(),
                "identity_policy": {"agent_pubkey": self.agent, "owner_pubkey": self.owner},
            }
        });
        for tier in ["env", "policy_env"] {
            if let Some(env) = payload
                .get_mut("agent")
                .and_then(|a| a.get_mut("launch"))
                .and_then(|launch| launch.get_mut(tier))
                .and_then(Value::as_object_mut)
            {
                env.retain(|key, _| {
                    !key.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR")
                        && !key.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR_MAX_AGE")
                });
            }
        }
        payload["agent"]["launch"]["env"]["BUZZ_ACP_REPLAY_FLOOR"] =
            self.replay_floor.to_string().into();
        let request = provider::parse(&payload).map_err(|_| store_failed())?;
        let wire::Request::Deploy(deploy) = &request else {
            return Err(store_failed());
        };
        provider::check_sandbox_request(deploy).map_err(|_| store_failed())?;
        Ok(Launch {
            request,
            delivery: None,
            authority: self.authority,
        })
    }

    /// The same launch as [`Start::request`], as a checkpoint recovery of the
    /// thread's ended session. The provider restores the tombstone's
    /// checkpoint only if the session ended before this mention, less
    /// [`MAX_CLOCK_LEAD_SECS`]. Admission bounds `created_at` to that lead,
    /// so the bound is never later than this mention's first admission. A
    /// session that ended after it is never undone: neither one the user
    /// stopped after the mention was delivered, nor one this mention already
    /// recovered. Only the owner's or a live delegated gateway's mention may
    /// send it; see [`Start::agent_recovery`] for the owner's own agents.
    pub async fn recovery(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
    ) -> Result<Launch, Value> {
        // The replay floor is the mention's `created_at`.
        let ended_before = self.replay_floor.saturating_sub(MAX_CLOCK_LEAD_SECS);
        let recovery = json!({"mode": "checkpoint", "ended_before": ended_before});
        self.deploy(client, namespace, routing, Some(recovery), None)
            .await
    }

    /// A checkpoint recovery for a verified handoff or result between the
    /// owner's own agents. A result is sent once, so it must also recover a
    /// session that ended just before or after it. What bounds it instead is
    /// that it never recovers a session someone stopped.
    pub(crate) async fn agent_recovery(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
    ) -> Result<Launch, Value> {
        let recovery = json!({"mode": "checkpoint", "unless_stopped": true});
        self.deploy(client, namespace, routing, Some(recovery), None)
            .await
    }

    /// Resolve the thread's account without launching: the continuation
    /// moves the pin off an exhausted account here, before its notice.
    pub(crate) async fn pin(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
    ) -> Result<Option<Continuation>, Value> {
        let (saved, revision) = self.saved(client.clone(), namespace).await?;
        let revision = revision.ok_or_else(store_failed)?;
        let mut bound = None;
        let pinned = crate::routing::resolve_binding(
            &client,
            namespace,
            routing,
            &saved,
            &self.scope,
            self.requester,
            None,
            &mut bound,
        )
        .await?;
        let Some(pinned) = pinned else {
            return Ok(None);
        };
        // Resolving can bind an unbound worker ([`crate::auto_routing::fence`]),
        // which advances the revision. Carry the revision of that write when
        // it replaced the one read here, so the continuation's own write
        // never reads as an owner edit; any other change refuses recovery.
        let revision = match bound {
            Some(bound) if bound.read == revision => bound.written,
            _ => revision,
        };
        Ok(Some(Continuation { pinned, revision }))
    }

    /// Recover the thread's ended session on its pinned account, for a
    /// continuation. `mode` is `checkpoint`, or `fresh` when the session left
    /// no checkpoint. Only a tombstone that ended before `ended_before` is
    /// recovered; the continuation sets it just past the stopped session's
    /// own end, so a session that another path started and ended later is
    /// never recovered here.
    pub(crate) async fn continue_session(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
        continuation: &Continuation,
        mode: &str,
        ended_before: i64,
    ) -> Result<Launch, Value> {
        let recovery = json!({"mode": mode, "ended_before": ended_before});
        self.deploy(
            client,
            namespace,
            routing,
            Some(recovery),
            Some(continuation),
        )
        .await
    }

    /// The saved registration of this start, with every identity binding
    /// checked again.
    async fn saved(
        &self,
        client: kube::Client,
        namespace: &str,
    ) -> Result<(Registration, Option<String>), Value> {
        let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
        let name = Registration::name(self.owner, self.agent, &self.relay);
        let secret = api.get_opt(&name).await.map_err(|_| store_failed())?.ok_or_else(|| {
            refusal(wire::ErrorCode::LaunchNotRegistered,
                "start this agent once from desktop after the manager upgrade to register mobile launches")
        })?;
        let data = secret
            .data
            .as_ref()
            .and_then(|d| d.get(DATA_KEY))
            .ok_or_else(store_failed)?;
        let mut saved: Registration =
            serde_json::from_slice(&data.0).map_err(|_| store_failed())?;
        if !labelled(&secret, &saved) {
            return Err(store_failed());
        }
        saved.mode =
            crate::auto_routing::setting_of(&secret, &saved).map_err(|()| store_failed())?;
        let key = saved.payload["private_key_nsec"]
            .as_str()
            .ok_or_else(store_failed)?;
        if !saved.supported()
            || saved.owner != self.owner
            || saved.agent != self.agent
            || saved.relay != self.relay
            || Keys::parse(key).map(|keys| keys.public_key()).ok() != Some(self.agent)
            || relay_endpoint(
                saved.payload["relay_url"]
                    .as_str()
                    .ok_or_else(store_failed)?,
            )? != self.relay
        {
            return Err(store_failed());
        }
        Ok((saved, secret.metadata.resource_version))
    }

    async fn deploy(
        &self,
        client: kube::Client,
        namespace: &str,
        routing: &crate::routing::Policy,
        recovery: Option<Value>,
        continuation: Option<&Continuation>,
    ) -> Result<Launch, Value> {
        let (saved, revision) = self.saved(client.clone(), namespace).await?;
        if continuation.is_some_and(|selected| revision.as_ref() != Some(&selected.revision)) {
            return Err(crate::routing::Refusal::ContinuationChanged.reply(None));
        }
        // Every start path, recovery included, resolves the same thread pin
        // before anything reaches a provider.
        let requested = (!self.apps.is_empty()).then_some(&self.apps);
        let delivery = crate::routing::route_launch_for_apps(
            &client,
            namespace,
            routing,
            requested,
            &saved,
            &self.scope,
            self.requester,
            continuation.map(|selected| &selected.pinned),
        )
        .await?;
        if let Some(selected) = continuation {
            // Delivery can perform provider and profile reads. Observe any
            // registration edit made during those reads before starting recovery.
            let (_, latest_revision) = self.saved(client, namespace).await?;
            if latest_revision.as_ref() != Some(&selected.revision) {
                return Err(crate::routing::Refusal::ContinuationChanged.reply(None));
            }
        }
        let mut scope = self.scope.clone();
        if let Some(recovery) = recovery {
            scope["recovery"] = recovery;
        }
        let mut payload = json!({"op": "deploy", "agent": saved.payload,
            "provider_config": {"sandbox": scope,
                "identity_policy": {"agent_pubkey": self.agent, "owner_pubkey": self.owner}}});
        // Replay is invocation state. Never retain an earlier thread's floor.
        for tier in ["env", "policy_env"] {
            if let Some(env) = payload
                .get_mut("agent")
                .and_then(|a| a.get_mut("launch"))
                .and_then(|launch| launch.get_mut(tier))
                .and_then(Value::as_object_mut)
            {
                env.retain(|key, _| {
                    !key.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR")
                        && !key.eq_ignore_ascii_case("BUZZ_ACP_REPLAY_FLOOR_MAX_AGE")
                });
            }
        }
        payload["agent"]["launch"]["env"]["BUZZ_ACP_REPLAY_FLOOR"] =
            self.replay_floor.to_string().into();
        if let Some(max_age) = self.replay_max_age {
            payload["agent"]["launch"]["env"]["BUZZ_ACP_REPLAY_FLOOR_MAX_AGE"] =
                max_age.to_string().into();
        }
        let request = provider::parse(&payload).map_err(|_| store_failed())?;
        let wire::Request::Deploy(deploy) = &request else {
            return Err(store_failed());
        };
        provider::check_sandbox_request(deploy).map_err(|_| store_failed())?;
        Ok(Launch {
            request,
            delivery,
            authority: self.authority,
        })
    }
}

#[cfg(test)]
mod tests;
