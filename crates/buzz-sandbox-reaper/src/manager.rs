//! The session manager's request admission (`docs/remote-agents.md` §Relay
//! transport): authorize each kind 24210 request, deduplicate it by
//! `request_id`, and run it against the namespace of its verified owner.
//!
//! Admission is synchronous and holds the state lock only briefly; the relay
//! loop publishes the replies it decides and spawns the operations it starts.
//! Nothing here logs: the caller logs an [`Admission`]'s event id, op and
//! code, never content.

use crate::codex_login::Change;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use buzz_backend_kubernetes::provider::{self, Target};
use buzz_backend_kubernetes::wire::{ErrorCode, ProviderError, Request, Response};
use buzz_session_control::{open_request, ManagerError, Op, OpenedRequest, RefusalCode, WireError};
use nostr::{Event, EventId, Keys, PublicKey, Timestamp};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{is_dns_label, is_owner, CONFIG_VERSION};
use crate::enroll::{self, Enrollment};
use crate::mobile_launch::{Registration, Start};

/// How long received event ids and finished responses are kept.
pub const REPLAY_WINDOW_SECS: u64 = 600;
/// Received event ids kept at once. Only authorized, fresh events count.
pub const MAX_SEEN: usize = 10_000;
/// Requests tracked at once, running or finished.
pub const MAX_REQUESTS: usize = 1_024;
/// Requests running at once.
pub const MAX_RUNNING: usize = 16;
/// Events waiting for one running request: the first and its retries.
pub const MAX_WAITERS: usize = 8;

// A replay must still be in the cache whenever its `created_at` would pass
// the freshness check.
const _: () = assert!(REPLAY_WINDOW_SECS > 2 * buzz_session_control::MAX_CREATED_AT_SKEW_SECS);
const _: () = assert!(REPLAY_WINDOW_SECS > buzz_session_control::EXPIRATION_SECS);

/// The session manager's configuration (`serve`), parsed from the JSON file
/// mounted from the Terraform-managed ConfigMap `sandbox-manager-config`. It
/// is the only source of the developers the manager serves and of the
/// namespace each one's requests may touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerConfig {
    /// Owner pubkey to its developer.
    developers: HashMap<PublicKey, Developer>,
    /// Shared immutable developer list in deterministic config order.
    developers_list: Arc<[Developer]>,
    /// Shared immutable `(owner, developer)` list in deterministic config order.
    owned_developers_list: Arc<[(PublicKey, Developer)]>,
    /// Job controller pubkey to its developer's owner pubkey.
    job_controllers: HashMap<PublicKey, PublicKey>,
    private_workers: BTreeMap<PublicKey, crate::private_workers::PrivateWorker>,
    /// The bucket every developer's checkpoints go to, under `<id>/`.
    checkpoint_bucket: String,
    /// Enable only after deploying a matching shared-task agent image.
    shared_tasks: bool,
    /// Enable hosted Paseo reservation and enrollment (`paseo.rs`). Enable after
    /// creating the `buzz-paseo` namespace and Secret Role.
    paseo_daemons: bool,
    /// Where the daemons and the Paseo apps meet, `host:port`, always TLS.
    paseo_relay_endpoint: String,
    /// Work account routing switch. Off unless
    /// the configuration enables it (`docs/work-account-routing.md`).
    pub(crate) routing: crate::routing::Policy,
    /// Where deny-only profiles are written. Unset only in tests.
    deny_only_store: crate::routing::ProfileStore,
    /// Safety bounds for always-on routing-layer swarms.
    swarm_limits: crate::swarm::SwarmLimits,
}

/// One configured developer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Developer {
    /// The Terraform `developers` key.
    pub id: String,
    /// The configured owner of this developer's hosted identity.
    pub owner: PublicKey,
    pub namespace: String,
    /// The secret `enroll` writes the developer's profile to.
    pub profile_secret_arn: String,
    /// The secret's region, from its ARN.
    pub region: String,
    /// Where a session that non-owners can wake runs. `None` refuses such a
    /// start (`voltage/paseo-public-workspaces.md`, Decision 4 step 1).
    pub deny_only: Option<crate::deny_only::Sandbox>,
    /// Optional trusted job controller pubkey (distinct from `owner`) allowed
    /// to bind scoped NIP-JE grants via `Op::JobBind`.
    pub job_controller: Option<PublicKey>,
    /// Optional opt-in Staging Tester sandbox policy (`LDEV-169`), disabled by default.
    pub staging_test: Option<crate::staging_test::Policy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    /// Checked before the schema, in [`ManagerConfig::parse`].
    #[allow(dead_code)]
    version: u32,
    /// Developer ID (the Terraform `developers` key) to its binding.
    developers: BTreeMap<String, DeveloperEntry>,
    #[serde(default)]
    private_workers: BTreeMap<String, crate::private_workers::PrivateWorker>,
    /// The checkpoint bucket, shared by every developer under `<id>/`.
    checkpoint_bucket: String,
    #[serde(default)]
    shared_tasks: bool,
    #[serde(default)]
    paseo_daemons: bool,
    #[serde(default)]
    paseo_relay_endpoint: Option<String>,
    /// Work account routing is on unless an operator sets this to `false`,
    /// the emergency kill switch.
    #[serde(default)]
    work_account_routing: Option<bool>,
    /// The hosted Claude subscription route. On by default when
    /// `claude_runner` is configured; `false` is the kill switch. Explicitly
    /// `true` needs `work_account_routing` and `claude_runner`.
    #[serde(default)]
    claude_subscription_routing: Option<bool>,
    #[serde(default)]
    claude_runner: Option<ClaudeRunnerEntry>,
    /// Deprecated and ignored; managed job journals use Pod-local memory emptyDir.
    /// Accepted on parse so existing ConfigMaps do not fail startup.
    #[serde(default)]
    #[allow(dead_code)]
    job_journal_storage_class: Option<String>,
    /// Optional safety-limit overrides for routing-layer swarms.
    #[serde(default)]
    swarm_limits: crate::swarm::SwarmLimits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeRunnerEntry {
    service_account: String,
    signin_service_account: String,
    storage_class: String,
    storage_size: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeveloperEntry {
    /// The developer's Buzz owner pubkey (64 lowercase hex).
    owner_pubkey: String,
    namespace: String,
    /// Where `enroll` writes the developer's profile.
    profile_secret_arn: String,
    /// The routed profile: the profile without model credentials. A Claude
    /// subscription runner reads only this one.
    #[serde(default)]
    routed_profile_secret_arn: Option<String>,
    /// The deny-only Sandbox: its ServiceAccount and the profile without
    /// write or data credentials, which the manager writes.
    #[serde(default)]
    deny_only: Option<crate::deny_only::Sandbox>,
    /// Optional trusted job controller pubkey (64 lowercase hex, distinct from `owner_pubkey`).
    #[serde(default)]
    job_controller_pubkey: Option<String>,
    /// Optional opt-in Staging Tester sandbox policy (`LDEV-169`), disabled by default.
    #[serde(default)]
    staging_test: Option<crate::staging_test::Config>,
}

/// Why the manager configuration was refused. Names fields, never values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManagerConfigError {
    #[error("invalid manager config: {0}")]
    Malformed(String),
    #[error("unsupported config version {0} (expected {CONFIG_VERSION})")]
    UnsupportedVersion(u64),
    #[error("developers must list at least one developer")]
    NoDevelopers,
    #[error("checkpoint_bucket is invalid")]
    InvalidCheckpointBucket,
    #[error("developers.{developer}.{field} is invalid")]
    InvalidField {
        developer: String,
        field: &'static str,
    },
    /// The owner selects the namespace, so it must select only one.
    #[error("developers.{developer}.owner_pubkey belongs to another developer too")]
    DuplicateOwner { developer: String },
    #[error("paseo_relay_endpoint must be host:port, without a scheme or path")]
    InvalidPaseoRelayEndpoint,
}

/// An S3 bucket name: 3 to 63 lowercase letters, digits, dots, and hyphens,
/// starting and ending with a letter or digit.
fn is_bucket_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|b| edge(b) || *b == b'.' || *b == b'-')
        && bytes.first().is_some_and(edge)
        && bytes.last().is_some_and(edge)
}

/// Terraform's developer ID rule: 1-32 of `[a-z0-9-]`, starting and ending
/// with a letter or digit.
fn is_developer_id(id: &str) -> bool {
    id.len() <= 32 && is_dns_label(id)
}

/// `profile.py`'s `secret_region`: the region of a profile secret that
/// belongs to `developer`, `arn:aws:secretsmanager:<region>:<account>:secret:
/// voltage/staging/agents/<developer>/profile-<6 letters or digits>`. Checked
/// at load, so one developer's owner can never reach another's secret.
fn profile_secret_region<'a>(arn: &'a str, developer: &str) -> Option<&'a str> {
    agent_secret_region(arn, developer, "profile")
}

/// The region of `voltage/staging/agents/<developer>/<leaf>-xxxxxx`.
fn agent_secret_region<'a>(arn: &'a str, developer: &str, leaf: &str) -> Option<&'a str> {
    let (region, rest) = arn
        .strip_prefix("arn:aws:secretsmanager:")?
        .split_once(':')?;
    let (account, name) = rest.split_once(":secret:")?;
    let suffix = name
        .strip_prefix("voltage/staging/agents/")?
        .strip_prefix(developer)?
        .strip_prefix('/')?
        .strip_prefix(leaf)?
        .strip_prefix('-')?;
    let valid = !region.is_empty()
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && suffix.len() == 6
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric());
    valid.then_some(region)
}

/// The Claude runner settings, when `claude_subscription_routing` is on. It
/// is on by default when work account routing is on and `claude_runner` is
/// configured; `Some(false)` turns it off. An explicit `Some(true)` needs work
/// account routing and a complete `claude_runner`.
fn claude_runner(
    routing: bool,
    enabled: Option<bool>,
    entry: Option<ClaudeRunnerEntry>,
    profiles: BTreeMap<PublicKey, crate::routing::RoutedProfile>,
) -> Result<Option<crate::routing::ClaudeRunner>, ManagerConfigError> {
    let invalid = |field: &str| ManagerConfigError::Malformed(format!("{field} is invalid"));
    let enabled = enabled.unwrap_or(routing && entry.is_some());
    if !enabled {
        return Ok(None);
    }
    if !routing {
        return Err(invalid(
            "claude_subscription_routing without work_account_routing",
        ));
    }
    let entry = entry.ok_or_else(|| invalid("claude_runner"))?;
    for (field, value) in [
        ("claude_runner.service_account", &entry.service_account),
        (
            "claude_runner.signin_service_account",
            &entry.signin_service_account,
        ),
        ("claude_runner.storage_class", &entry.storage_class),
    ] {
        if !is_dns_label(value) || value.starts_with("silverbullet-") {
            return Err(invalid(field));
        }
    }
    if entry.service_account == entry.signin_service_account {
        return Err(invalid("claude_runner.signin_service_account"));
    }
    let size = entry.storage_size.as_str();
    let digits = size.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    if !matches!(&size[digits.len()..], "Mi" | "Gi")
        || digits.is_empty()
        || digits.len() > 4
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid("claude_runner.storage_size"));
    }
    Ok(Some(crate::routing::ClaudeRunner {
        service_account: entry.service_account,
        signin_service_account: entry.signin_service_account,
        storage_class: entry.storage_class,
        storage_size: entry.storage_size,
        profiles,
        store: crate::routing::ProfileStore::default(),
    }))
}

impl ManagerConfig {
    /// Parse and validate. The version is checked before the schema, so a
    /// newer file is refused as such.
    pub fn parse(text: &str) -> Result<Self, ManagerConfigError> {
        let malformed = |e: serde_json::Error| ManagerConfigError::Malformed(e.to_string());
        let value: serde_json::Value = serde_json::from_str(text).map_err(malformed)?;
        match value.get("version").and_then(serde_json::Value::as_u64) {
            Some(version) if version == u64::from(CONFIG_VERSION) => {}
            Some(version) => return Err(ManagerConfigError::UnsupportedVersion(version)),
            None => return Err(ManagerConfigError::Malformed("version is required".into())),
        }
        let file: ConfigFile = serde_json::from_value(value).map_err(malformed)?;
        if !crate::private_workers::validate(&file.private_workers) {
            return Err(ManagerConfigError::Malformed(
                "private_workers is invalid".into(),
            ));
        }
        if file.developers.is_empty() {
            return Err(ManagerConfigError::NoDevelopers);
        }
        if !is_bucket_name(&file.checkpoint_bucket) {
            return Err(ManagerConfigError::InvalidCheckpointBucket);
        }
        let mut developers = HashMap::new();
        let mut developers_list = Vec::with_capacity(file.developers.len());
        let mut owned_developers_list = Vec::with_capacity(file.developers.len());
        let mut job_controllers = HashMap::new();
        let mut routed_profiles = BTreeMap::new();
        for (id, developer) in file.developers {
            let invalid = |field| ManagerConfigError::InvalidField {
                developer: id.clone(),
                field,
            };
            if !is_developer_id(&id) {
                return Err(invalid("id"));
            }
            let owner = is_owner(&developer.owner_pubkey)
                .then(|| PublicKey::from_hex(&developer.owner_pubkey).ok())
                .flatten()
                .ok_or_else(|| invalid("owner_pubkey"))?;
            let job_controller = match developer.job_controller_pubkey {
                Some(raw) => {
                    let key = is_owner(&raw)
                        .then(|| PublicKey::from_hex(&raw).ok())
                        .flatten()
                        .filter(|k| *k != owner)
                        .ok_or_else(|| invalid("job_controller_pubkey"))?;
                    if job_controllers.insert(key, owner).is_some() {
                        return Err(invalid("job_controller_pubkey"));
                    }
                    Some(key)
                }
                None => None,
            };
            if !is_dns_label(&developer.namespace) {
                return Err(invalid("namespace"));
            }
            let region = profile_secret_region(&developer.profile_secret_arn, &id)
                .ok_or_else(|| invalid("profile_secret_arn"))?
                .to_string();
            if let Some(arn) = developer.routed_profile_secret_arn {
                let routed_region = agent_secret_region(&arn, &id, "routed-profile")
                    .filter(|routed| *routed == region)
                    .ok_or_else(|| invalid("routed_profile_secret_arn"))?;
                routed_profiles.insert(
                    owner,
                    crate::routing::RoutedProfile {
                        legacy: developer.profile_secret_arn.clone(),
                        routed: arn.clone(),
                        region: routed_region.to_owned(),
                    },
                );
            }
            if let Some(sandbox) = &developer.deny_only {
                if agent_secret_region(&sandbox.profile_secret_arn, &id, "deny-only-profile")
                    != Some(region.as_str())
                {
                    return Err(invalid("deny_only.profile_secret_arn"));
                }
                if !is_dns_label(&sandbox.service_account) {
                    return Err(invalid("deny_only.service_account"));
                }
            }
            let staging_test = match developer.staging_test {
                Some(cfg) => Some(
                    crate::staging_test::Policy::validate(cfg, owner, job_controller)
                        .map_err(invalid)?,
                ),
                None => None,
            };
            let entry = Developer {
                id: id.clone(),
                owner,
                namespace: developer.namespace,
                profile_secret_arn: developer.profile_secret_arn,
                region,
                deny_only: developer.deny_only,
                job_controller,
                staging_test,
            };
            if developers.insert(owner, entry.clone()).is_some() {
                return Err(ManagerConfigError::DuplicateOwner { developer: id });
            }
            owned_developers_list.push((owner, entry.clone()));
            developers_list.push(entry);
        }
        // A job controller key must never match any developer's chat owner key.
        if job_controllers.keys().any(|k| developers.contains_key(k)) {
            return Err(ManagerConfigError::Malformed(
                "job_controller_pubkey collides with a developer owner_pubkey".into(),
            ));
        }
        let paseo_relay_endpoint = file
            .paseo_relay_endpoint
            .unwrap_or_else(|| crate::paseo::RELAY_ENDPOINT.to_owned());
        if !crate::paseo::is_relay_endpoint(&paseo_relay_endpoint) {
            return Err(ManagerConfigError::InvalidPaseoRelayEndpoint);
        }
        if !file.swarm_limits.is_valid() {
            return Err(ManagerConfigError::Malformed(
                "swarm_limits contains out-of-range values".into(),
            ));
        }
        let mut private_workers = BTreeMap::new();
        for (agent, worker) in file.private_workers {
            if let Ok(key) = PublicKey::from_hex(&agent) {
                private_workers.insert(key, worker);
            }
        }
        let private = private_workers.keys().copied().collect();
        Ok(Self {
            developers,
            developers_list: Arc::from(developers_list),
            owned_developers_list: Arc::from(owned_developers_list),
            job_controllers,
            private_workers,
            checkpoint_bucket: file.checkpoint_bucket,
            shared_tasks: file.shared_tasks,
            paseo_daemons: file.paseo_daemons,
            paseo_relay_endpoint,
            routing: crate::routing::Policy {
                enabled: file.work_account_routing.unwrap_or(true),
                claude: claude_runner(
                    file.work_account_routing.unwrap_or(true),
                    file.claude_subscription_routing,
                    file.claude_runner,
                    routed_profiles,
                )?,
                // Only a runner's own start profile may report isolation.
                credential_isolation: false,
                connectors: Default::default(),
                requested: Default::default(),
                private,
            },
            deny_only_store: crate::routing::ProfileStore::default(),
            swarm_limits: file.swarm_limits,
        })
    }

    /// Whether enrollment provisions each developer's Paseo daemon.
    /// Give the Claude runner the store it writes routed profiles to.
    pub fn with_profile_store(
        mut self,
        store: std::sync::Arc<dyn crate::enroll::ProfileStore>,
    ) -> Self {
        if let Some(runner) = self.routing.claude.as_mut() {
            runner.store = crate::routing::ProfileStore(Some(store.clone()));
        }
        self.deny_only_store = crate::routing::ProfileStore(Some(store));
        self
    }

    pub fn paseo_daemons(&self) -> bool {
        self.paseo_daemons
    }

    /// Whether this manager admits shared tasks, and so reads and writes its
    /// deny-only lists.
    pub fn shared_tasks(&self) -> bool {
        self.shared_tasks
    }

    /// The Paseo relay endpoint the pairing offers name (`host:port`).
    pub fn paseo_relay_endpoint(&self) -> &str {
        &self.paseo_relay_endpoint
    }

    /// The developer whose owner key is `owner`.
    pub fn developer(&self, owner: &PublicKey) -> Option<&Developer> {
        self.developers.get(owner)
    }

    /// The developer whose configured developer ID is `id`.
    pub fn developer_by_id(&self, id: &str) -> Option<&Developer> {
        self.developers.values().find(|dev| dev.id == id)
    }

    /// The developer whose configured trusted job controller key is `controller`.
    pub fn developer_by_job_controller(&self, controller: &PublicKey) -> Option<&Developer> {
        let owner = self.job_controllers.get(controller)?;
        self.developers.get(owner)
    }

    /// The launch environment every Sandbox of `developer` gets, whatever the
    /// request sends: where its profile and checkpoints are. The image needs
    /// the profile to start, and a Sandbox deploy is refused without
    /// checkpoint storage.
    pub fn launch_env(&self, developer: &Developer) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".to_string(), developer.id.clone()),
            (
                "BUZZ_DEVELOPER_PROFILE_ARN".to_string(),
                developer.profile_secret_arn.clone(),
            ),
            (
                "BUZZ_CHECKPOINT_BUCKET".to_string(),
                self.checkpoint_bucket.clone(),
            ),
            (
                "BUZZ_CHECKPOINT_PREFIX".to_string(),
                format!("{}/", developer.id),
            ),
        ])
    }

    /// The checkpoint prefix of `developer`'s deny-only sessions, below the
    /// developer prefix of [`Self::launch_env`]. The deny-only role reaches
    /// only this prefix.
    pub fn deny_only_checkpoint_prefix(&self, developer: &Developer) -> String {
        format!(
            "{}/{}",
            developer.id,
            crate::evidence::DENY_ONLY_CHECKPOINTS
        )
    }

    /// How many developers the manager serves.
    pub fn len(&self) -> usize {
        self.developers.len()
    }

    /// Borrow the configured developers without cloning.
    pub fn developers_slice(&self) -> &[Developer] {
        &self.developers_list
    }

    /// Borrow each configured developer with its owner key without cloning.
    pub fn owned_developers_slice(&self) -> &[(PublicKey, Developer)] {
        &self.owned_developers_list
    }

    /// Bind the broker to the same configured developers as the relay.
    pub fn developers(&self) -> impl Iterator<Item = Developer> + '_ {
        self.developers_list.iter().cloned()
    }

    /// Each configured developer with the owner key it is bound to.
    #[cfg(test)]
    pub fn owned_developers(&self) -> impl Iterator<Item = (PublicKey, Developer)> + '_ {
        self.owned_developers_list.iter().cloned()
    }
}

/// Who a reply goes to: the request's signer, `e`-tagging its event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiter {
    pub requester: PublicKey,
    pub event: EventId,
}

/// One request's idempotency key: its signer and `request_id`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestKey {
    signer: PublicKey,
    request_id: String,
}

/// An authorized request ready to run.
pub struct Job {
    pub key: RequestKey,
    pub work: Work,
}

/// What a job runs.
pub enum Work {
    /// Direct-owner edit of an existing registration.
    AgentConfig {
        owner: PublicKey,
        developer: Developer,
        request: crate::agent_config::Request,
    },
    /// Reserve one shared task. This operation cannot start or stop a provider.
    Admit {
        owner: PublicKey,
        agent: PublicKey,
        namespace: String,
        request: crate::shared_tasks::Request,
    },
    /// Bind a controller-signed NIP-JE grant and private journal PVC to one thread launch.
    JobBind {
        developer: Developer,
        controller: PublicKey,
        request: crate::job_binding::JobBindRequest,
    },
    /// A provider protocol request, against the owner's namespace.
    Provider {
        request: Request,
        target: Target,
        registration: Option<Registration>,
        /// The verified owner's developer, whose Paseo daemon lists the
        /// registered agents.
        developer: Developer,
    },
    /// An owner-authorized start using a registered launch identity.
    Start {
        start: Start,
        target: Target,
        developer: Developer,
    },
    /// Steps 5 and 6 of enrollment: the merge, the GitHub login check and
    /// the write.
    Enroll {
        developer: Developer,
        profile: serde_json::Value,
        login: Option<Change>,
        git: Option<crate::paseo::DaemonCredentials>,
    },
    /// The `profile` operation: describe the developer's stored profile.
    Profile { developer: Developer },
    /// Direct-owner work account and account list edits.
    Accounts {
        owner: PublicKey,
        developer: Developer,
        request: crate::work_accounts::Request,
    },
    /// An agent-attested request with a second signature from its live Pod.
    Delegate {
        developer: Developer,
        agent: PublicKey,
        proof: nostr::Event,
    },
    /// Routing-layer swarm control (`Op::Swarm`). Signed by `owner` directly or
    /// by `owner`'s verified live delegated gateway (`requester`).
    Swarm {
        owner: PublicKey,
        requester: PublicKey,
        developer: Developer,
        request: buzz_session_control::swarm::Request,
    },
    /// An owner-level operation signed by `key`, which is no configured
    /// owner. Admission found it in the gateway index as `owner`'s hosted
    /// gateway and checked it against [`parse_gateway_payload`]; the job
    /// confirms the binding against the owner's daemon Secret before it runs.
    Gateway {
        key: PublicKey,
        owner: PublicKey,
        payload: GatewayPayload,
    },
}

/// Pre-parsed payload carried by [`Work::Gateway`], avoiding whole-`Value`
/// cloning and duplicate deserialization while preserving exact refusal order.
pub(crate) enum GatewayPayload {
    Profile { valid: bool },
    WorkAccounts(Result<crate::work_accounts::Request, ()>),
    Swarm(Result<buzz_session_control::swarm::Request, ()>),
}

/// How often the manager brings every hosted Paseo daemon's work accounts
/// to the owner's account store ([`Manager::deliver_work_accounts`]).
pub(crate) const WORK_ACCOUNT_DELIVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What an owner's enrolled hosted gateway may do in the owner's name.
/// Read the profile, and the work account/swarm operations their
/// `gateway_may()` allows. Revoking an account, replacing the pool,
/// `agentconfig`, `start`, and `enroll` stay owner-key only.
fn parse_gateway_payload(
    op: Op,
    payload: &serde_json::Value,
) -> Result<GatewayPayload, serde_json::Value> {
    let denied = || {
        refusal(
            ErrorCode::SignerMismatch,
            "this operation needs the owner key; run it from your personal host",
        )
    };
    match op {
        Op::Profile => Ok(GatewayPayload::Profile {
            valid: payload.as_object().is_some_and(serde_json::Map::is_empty),
        }),
        // Replacing credentials stays owner-key only until its hosted write
        // boundary is decided: the default profile holds GitHub, SSH signing,
        // model and vault credentials.
        // An invalid request is refused after enrollment/delegation checks as
        // it is for the owner.
        Op::WorkAccounts => match crate::work_accounts::Request::deserialize(payload) {
            Ok(request) if request.gateway_may() => Ok(GatewayPayload::WorkAccounts(Ok(request))),
            Ok(_) => Err(denied()),
            Err(_) => Ok(GatewayPayload::WorkAccounts(Err(()))),
        },
        Op::Swarm => match buzz_session_control::swarm::Request::deserialize(payload) {
            Ok(request) if request.gateway_may() => Ok(GatewayPayload::Swarm(Ok(request))),
            Ok(_) => Err(denied()),
            Err(_) => Ok(GatewayPayload::Swarm(Err(()))),
        },
        _ => Err(denied()),
    }
}

impl Work {
    /// Run to the `done` response.
    pub async fn run(self, manager: &Manager) -> serde_json::Value {
        match self {
            Work::AgentConfig {
                owner,
                developer,
                request,
            } => {
                request
                    .run(manager.client.clone(), &developer.namespace, owner)
                    .await
            }
            Work::Admit {
                owner,
                agent,
                namespace,
                request,
            } => {
                manager
                    .admit_shared(owner, agent, &namespace, &request)
                    .await
            }
            Work::JobBind {
                developer,
                controller,
                request,
            } => crate::job_binding::bind(manager, &developer, controller, request).await,
            Work::Provider {
                mut request,
                mut target,
                registration,
                developer,
            } => {
                if let Err(error) =
                    crate::private_workers::enforce(manager, &request, &mut target).await
                {
                    return error;
                }
                let route = if let (Request::Deploy(deploy), Some(managed)) =
                    (&request, target.as_managed())
                {
                    match crate::routing::plan_provider_deploy(
                        managed.client,
                        managed.namespace,
                        &manager.config.routing,
                        managed.owner,
                        deploy,
                    )
                    .await
                    {
                        Ok(route) => Some(route),
                        Err(error) => return error,
                    }
                } else {
                    None
                };
                let (delivery, first) =
                    route.map_or((None, false), |route| (route.delivery, route.first));
                // A first deploy that routes automatically binds its
                // registration before its Sandbox starts.
                if let (Some(_), true, Some(registration), Some(managed)) =
                    (&delivery, first, &registration, target.as_managed())
                {
                    if let Err(error) = crate::auto_routing::bind_new(
                        managed.client,
                        managed.namespace,
                        registration,
                    )
                    .await
                    {
                        return error;
                    }
                }
                if let Some(delivery) = &delivery {
                    if let Err(error) = delivery.apply(&mut request, &mut target) {
                        return error;
                    }
                }
                let enforce_outcome = match crate::deny_only::enforce(
                    manager,
                    &developer,
                    &mut request,
                    &mut target,
                    crate::deny_only::StartCaller::AgentDeploy,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => return error,
                };
                if let Err(error) =
                    crate::job_binding::apply(&developer, &request, &mut target).await
                {
                    drop(enforce_outcome.hold);
                    return error;
                }
                crate::swarm::coder::enable(
                    manager,
                    &request,
                    &mut target,
                    crate::mobile_launch::Authority::inherited(delivery.is_some()),
                );
                let save_target = registration.is_some().then(|| {
                    target
                        .as_managed()
                        .map(|managed| (managed.client.clone(), managed.namespace.to_owned()))
                });
                let mut response = response_value(&provider::run_owned(request, target).await);
                drop(enforce_outcome.hold);
                if response["ok"] == true && enforce_outcome.allow_registration_save {
                    if let (Some(registration), Some(Some((client, namespace)))) =
                        (registration, save_target)
                    {
                        if let Err(error) = registration.save(client, &namespace).await {
                            return error;
                        }
                        if let Err(error) = manager.enrollment.agents_changed(&developer).await {
                            // Deployment and its registration already succeeded. Keep
                            // that result authoritative; only the derived daemon list
                            // needs recovery from the durable registration on enroll.
                            response["paseo_sync"] = error;
                        }
                    }
                }
                response
            }
            Work::Start {
                start,
                mut target,
                developer,
            } => {
                let (client, namespace, owner, agent) = match target.as_managed() {
                    Some(managed) => (
                        managed.client.clone(),
                        managed.namespace.to_owned(),
                        managed.owner,
                        managed.agent,
                    ),
                    None => {
                        return refusal(
                            ErrorCode::InvalidStart,
                            "mobile starts require a managed target",
                        );
                    }
                };
                if let Some(profile_name) = start.staging_test_profile() {
                    let (channel, thread_root) = start.conversation();
                    let authorized = match crate::staging_test::authorize(
                        manager,
                        &developer,
                        owner,
                        agent,
                        profile_name,
                        channel,
                        thread_root,
                    )
                    .await
                    {
                        Ok(authorized) => authorized,
                        Err(error) => return error,
                    };
                    let mut launch = match start.request_staging_test(client, &namespace).await {
                        Ok(launch) => launch,
                        Err(error) => return error,
                    };
                    if let Err(error) = authorized.apply(&mut launch.request, &mut target) {
                        return error;
                    }
                    let response =
                        response_value(&provider::run_owned(launch.request, target).await);
                    return manager.finish_start(&developer, response).await;
                }
                let mut launch = match start
                    .request(client, &namespace, &manager.config.routing)
                    .await
                {
                    Ok(launch) => launch,
                    Err(error) => return error,
                };
                if let Err(error) =
                    crate::private_workers::enforce(manager, &launch.request, &mut target).await
                {
                    return error;
                }
                if let Err(error) = launch.bind(&mut target) {
                    return error;
                }
                let caller = crate::deny_only::StartCaller::of(&launch);
                let list_hold = match crate::deny_only::enforce(
                    manager,
                    &developer,
                    &mut launch.request,
                    &mut target,
                    caller,
                )
                .await
                {
                    Ok(outcome) => outcome.hold,
                    Err(error) => return error,
                };
                if let Err(error) =
                    crate::job_binding::apply(&developer, &launch.request, &mut target).await
                {
                    drop(list_hold);
                    return error;
                }
                crate::swarm::coder::enable(
                    manager,
                    &launch.request,
                    &mut target,
                    launch.authority,
                );
                let response = response_value(&provider::run_owned(launch.request, target).await);
                drop(list_hold);
                manager.finish_start(&developer, response).await
            }
            Work::Enroll {
                developer,
                profile,
                login,
                git,
            } => match (login, git) {
                (login, Some(git)) => {
                    manager
                        .enrollment
                        .run_with_daemon(&developer, profile, login, Some(git))
                        .await
                }
                (Some(login), None) => {
                    manager
                        .enrollment
                        .run_with_login(&developer, profile, Some(login))
                        .await
                }
                (None, None) => manager.enrollment.run(&developer, profile).await,
            },
            Work::Profile { developer } => manager.enrollment.describe(&developer).await,
            Work::Gateway {
                key,
                owner,
                payload,
            } => {
                // The index may be stale: only the owner's own daemon Secret
                // decides, read for this one owner.
                match manager.private_gateways(owner).await {
                    Ok(gateways) if gateways.contains(&key) => {}
                    Ok(_) => {
                        // The index is stale for this key: drop it, so its next
                        // request is refused at admission at no cost.
                        manager.gateways.forget(&key);
                        return refusal(
                            ErrorCode::UnauthorizedOwner,
                            "the request's owner is not a developer this manager serves",
                        );
                    }
                    Err(_) => {
                        return ManagerError::new(
                            RefusalCode::GatewayUnavailable,
                            "the hosted gateway's enrollment could not be read; retry",
                        )
                        .to_value();
                    }
                }
                let Some(developer) = manager.config.developer(&owner) else {
                    return refusal(
                        ErrorCode::UnauthorizedOwner,
                        "the request's owner is not a developer this manager serves",
                    );
                };
                // The second record: the owner still delegates to this key,
                // so a revoked or expired grant stops it as it stops launches.
                use crate::gateway_delegation::Unknown;
                let relay = manager.enrollment.buzz_relay().unwrap_or_default();
                match manager
                    .delegations
                    .live(&manager.client, &developer.namespace, relay, owner, key)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return refusal(
                            ErrorCode::UnauthorizedOwner,
                            "your owner no longer delegates to this hosted daemon; renew its grant from your personal host",
                        )
                    }
                    Err(Unknown::Unavailable) => {
                        return ManagerError::new(
                            RefusalCode::GatewayUnavailable,
                            "the hosted gateway's delegation could not be read; retry",
                        )
                        .to_value();
                    }
                    Err(Unknown::NoIdentity) => {
                        return ManagerError::new(
                            RefusalCode::GatewayUnverified,
                            "register an agent from your personal host first, so the manager can confirm this daemon's delegation",
                        )
                        .to_value();
                    }
                }
                let (work, strip_paseo) = match payload {
                    GatewayPayload::Profile { valid: true } => (
                        Work::Profile {
                            developer: developer.clone(),
                        },
                        true,
                    ),
                    GatewayPayload::Profile { valid: false } => {
                        return refusal(
                            ErrorCode::InvalidProfile,
                            "the profile payload must be {}",
                        );
                    }
                    GatewayPayload::WorkAccounts(Ok(request)) => (
                        Work::Accounts {
                            owner,
                            developer: developer.clone(),
                            request,
                        },
                        false,
                    ),
                    GatewayPayload::WorkAccounts(Err(())) => {
                        return serde_json::json!({"ok": false, "code": "invalid_work_accounts",
                            "error": "The work account request is invalid."});
                    }
                    GatewayPayload::Swarm(Ok(request)) => (
                        Work::Swarm {
                            owner,
                            requester: key,
                            developer: developer.clone(),
                            request,
                        },
                        false,
                    ),
                    GatewayPayload::Swarm(Err(())) => {
                        return serde_json::json!({
                            "ok": false,
                            "code": "swarm_invalid",
                            "error": "invalid swarm request payload"
                        });
                    }
                };
                let mut response = Box::pin(work.run(manager)).await;
                // The pairing credentials belong to whichever daemon
                // holds the Secret when it is read; a gateway gets
                // the enrollment status only.
                if strip_paseo {
                    if let Some(response) = response.as_object_mut() {
                        response.remove("paseo");
                    }
                }
                response
            }
            Work::Delegate {
                developer,
                agent,
                proof,
            } => crate::swarm::coder::handle(manager, &developer, agent, proof).await,
            Work::Swarm {
                owner,
                requester,
                developer,
                request,
            } => crate::swarm::handler::serialize_outcome(
                crate::swarm::handler::handle(manager, owner, requester, &developer, request).await,
            ),
            Work::Accounts {
                owner,
                developer,
                request,
            } => {
                let context = crate::claude_signin::Context {
                    client: manager.client.clone(),
                    namespace: &developer.namespace,
                    owner,
                    runner: manager
                        .config
                        .routing
                        .claude
                        .as_ref()
                        .filter(|_| manager.config.routing.enabled),
                    defaults: &manager.defaults,
                    control: &crate::claude_signin::control_key(&manager.keys),
                    link: &crate::claude_signin::HttpLink,
                    codex_broker: manager.codex_broker.as_deref(),
                };
                if let crate::work_accounts::Request::SetCredentials { credentials } = request {
                    let parsed = match crate::paseo::DaemonCredentials::parse(Some(&credentials)) {
                        Ok(Some(parsed)) => parsed,
                        Ok(None) => {
                            return crate::work_accounts::failed(RefusalCode::InvalidWorkAccounts);
                        }
                        Err(crate::paseo::Failed(code)) => {
                            let message = match code {
                                RefusalCode::InvalidGitReadToken => {
                                    "the Paseo GitHub read token must be a fine-grained token (github_pat_...)"
                                }
                                RefusalCode::InvalidDaemonViaPair => {
                                    "provide both Paseo via profile (valid TOML) and vault token, or clear both"
                                }
                                _ => "the daemon credentials request is invalid",
                            };
                            return ManagerError::new(code, message).to_value();
                        }
                    };
                    return manager
                        .enrollment
                        .update_daemon_credentials(&developer, &parsed)
                        .await;
                }
                if let Some(action) = request.signin() {
                    use crate::work_accounts::SignIn;
                    // A finished sign-in may rename the account it marks ready.
                    let finishes = matches!(action, SignIn::Status(_) | SignIn::Cancel(..));
                    let result = match action {
                        SignIn::Start(account, flow) => {
                            crate::claude_signin::start(&context, account, flow).await
                        }
                        SignIn::Status(account) => {
                            crate::claude_signin::status(&context, account).await
                        }
                        SignIn::Code(account, attempt, code) => {
                            crate::claude_signin::code(&context, account, attempt, code).await
                        }
                        SignIn::Cancel(account, attempt) => {
                            crate::claude_signin::cancel(&context, account, attempt).await
                        }
                    };
                    let reply = result.unwrap_or_else(|error| error);
                    // The sign-in result is saved and only the alias the
                    // daemon shows can change, so a failed delivery keeps the
                    // reply: the periodic pass delivers it from the store.
                    if finishes && reply["ok"] == true && reply["state"] == "ready" {
                        let _ = manager.enrollment.work_accounts_changed(&developer).await;
                    }
                    return reply;
                }
                if request.automatic() {
                    return crate::auto_routing::run(
                        request,
                        manager.client.clone(),
                        &developer.namespace,
                        owner,
                        &manager.config.routing,
                    )
                    .await;
                }
                if matches!(request, crate::work_accounts::Request::EnableCodex { .. })
                    && !manager
                        .config
                        .routing
                        .claude
                        .as_ref()
                        .is_some_and(|runner| runner.profiles.contains_key(&owner))
                {
                    return crate::routing::Refusal::Undeliverable.reply(None);
                }
                let revoked = request.revokes().map(str::to_owned);
                let discarded = request.discards().map(str::to_owned);
                let delivers = request.changes_delivery();
                let reply = request
                    .run(
                        manager.client.clone(),
                        &developer.namespace,
                        owner,
                        manager.config.routing.enabled,
                    )
                    .await;
                if let (Some(account), true) = (discarded, reply["ok"] == true) {
                    if let Some(key) = crate::routing::claude_key(&account) {
                        crate::claude_signin::delete_signin_pod_if_any(
                            &manager.client,
                            &developer.namespace,
                            key,
                        )
                        .await;
                    }
                }
                // A revoked Claude account loses its volume and every
                // session holding it. A revoked Codex account loses its
                // broker Secret (`buzz-codex-broker-<key>`), any sign-in Pod,
                // and every session on it. A revoked Gemini account ends any
                // sign-in Pod and every session on it. A failed cleanup is
                // reported; revoking again repeats it.
                if let (Some(account), true) = (revoked, reply["ok"] == true) {
                    if let Some(key) = crate::routing::claude_key(&account) {
                        let provider = crate::work_accounts::Store::load(
                            manager.client.clone(),
                            &developer.namespace,
                            owner,
                        )
                        .await
                        .map(|store| store.get(&account).map(|a| a.provider.clone()));
                        let cleaned = match provider {
                            Ok(Some(provider)) => {
                                match crate::routing::Provider::parse(&provider) {
                                    Some(crate::routing::Provider::Claude) => {
                                        crate::claude_signin::revoked(
                                            &manager.client,
                                            &developer.namespace,
                                            key,
                                        )
                                        .await
                                    }
                                    Some(
                                        provider @ (crate::routing::Provider::Gemini
                                        | crate::routing::Provider::Codex),
                                    ) => {
                                        let broker_deleted = if provider
                                            == crate::routing::Provider::Codex
                                        {
                                            let res = if let Some(broker) = &manager.codex_broker {
                                                broker.revoke(&developer.namespace, &account).await
                                            } else {
                                                crate::codex_broker_k8s::delete_secret(
                                                    &manager.client,
                                                    &developer.namespace,
                                                    &account,
                                                )
                                                .await
                                            };
                                            res.map_err(|_| {
                                                crate::work_accounts::failed(
                                                    RefusalCode::WorkAccountRevokeIncomplete,
                                                )
                                            })
                                        } else {
                                            Ok(())
                                        };
                                        crate::claude_signin::delete_signin_pod_if_any(
                                            &manager.client,
                                            &developer.namespace,
                                            key,
                                        )
                                        .await;
                                        let sessions_ended = crate::routing::revoked_sessions(
                                            &manager.client,
                                            &developer.namespace,
                                            provider.account_label(),
                                            key,
                                        )
                                        .await
                                        .map_err(|()| {
                                            crate::work_accounts::failed(
                                                RefusalCode::WorkAccountRevokeIncomplete,
                                            )
                                        });
                                        broker_deleted.and(sessions_ended)
                                    }
                                    None => Ok(()),
                                }
                            }
                            Ok(None) => Ok(()),
                            Err(error) => Err(error),
                        };
                        if let Err(error) = cleaned {
                            return error;
                        }
                    }
                }
                let mut reply = reply;
                crate::claude_signin::mark_cleanup(
                    &manager.client,
                    &developer.namespace,
                    &mut reply,
                )
                .await;
                // The owner's hosted Paseo assistant uses the accounts with a
                // subscription token. Delivery runs after a revoke's cleanup,
                // so a failing daemon Secret never blocks the cleanup. A saved
                // change the daemon has not received is reported; repeating
                // the request, or the periodic pass, delivers it.
                if delivers && reply["ok"] == true {
                    if let Err(error) = manager.enrollment.work_accounts_changed(&developer).await {
                        return error;
                    }
                }
                reply
            }
        }
    }
}

/// What to do with one received event.
pub enum Admission {
    /// No reply is possible or due: the event is not addressed to this
    /// manager, does not verify, or does not decrypt to an envelope.
    Ignore { event: EventId, error: WireError },
    /// Reply `done` with this response and stop.
    Done {
        to: Waiter,
        request_id: String,
        op: Option<Op>,
        /// A refusal carries its `code`.
        response: serde_json::Value,
    },
    /// A duplicate of a running request: reply `accepted`; its `done`
    /// follows when the original finishes.
    Joined {
        to: Waiter,
        request_id: String,
        op: Op,
    },
    /// Reply `accepted`, run the job, then [`Manager::complete`] it.
    Start {
        to: Waiter,
        request_id: String,
        op: Op,
        job: Box<Job>,
    },
}

/// The manager's identity, configuration and request state.
pub struct Manager {
    keys: Keys,
    config: ManagerConfig,
    client: kube::Client,
    /// `provider_config` fields set on every request (`--sandbox-provider-config`).
    defaults: Arc<serde_json::Map<String, serde_json::Value>>,
    enrollment: Enrollment,
    state: Mutex<State>,
    /// The relay boundary of deny-only reads and list writes.
    deny_relay: std::sync::Arc<dyn crate::deny_only::Relay>,
    /// The manager's relay and attestation, for its own list writes.
    list_relay: Option<crate::deny_only::ManagerRelay>,
    /// Serializes list read-modify-writes, so two starts cannot lose an agent.
    deny_list: tokio::sync::Mutex<()>,
    /// Hosted gateway keys by owner, for admission.
    gateways: crate::gateway_index::GatewayIndex,
    /// Reads an owner's live gateway delegations.
    delegations: Box<dyn crate::gateway_delegation::Delegations>,
    /// Wakeup handle for the routing-layer swarm scheduler.
    swarm: crate::swarm::Coordinator,
    /// Where usage reports come from, when installed (`usage::run`).
    usage: Option<std::sync::Arc<dyn crate::usage::Source>>,
    /// Per-account K8s-Secret-CAS Codex refresh broker, when configured.
    codex_broker: Option<std::sync::Arc<crate::codex_broker_k8s::WorkAccountCodexBroker>>,
}

#[derive(Default)]
struct State {
    /// Received event id to when it was received.
    seen: HashMap<EventId, Timestamp>,
    /// Expiry queue for `seen`, kept sorted ascending by timestamp for O(1)
    /// amortized pruning on monotonic clocks and exact parity under clock skew.
    seen_expiry: VecDeque<(u64, EventId)>,
    requests: HashMap<RequestKey, Tracked>,
    /// Expiry queue for `Progress::Done` entries in `requests`, sorted ascending.
    done_expiry: VecDeque<(u64, RequestKey)>,
    running: usize,
}

struct Tracked {
    /// SHA-256 of the op and payload, so a reused `request_id` with a
    /// different request is refused instead of answered from another one.
    fingerprint: [u8; 32],
    progress: Progress,
}

enum Progress {
    Running {
        waiters: Vec<Waiter>,
    },
    Done {
        response: Arc<serde_json::Value>,
        at: Timestamp,
    },
}

pub(crate) fn refusal(code: ErrorCode, message: &str) -> serde_json::Value {
    response_value(&Response::failed(ProviderError::refused(code, message)))
}

/// The response as reply JSON. The response types are plain data, so this
/// cannot fail in practice; a hand-built refusal is still conforming.
pub fn response_value(response: &Response) -> serde_json::Value {
    serde_json::to_value(response).unwrap_or_else(
        |_| serde_json::json!({"ok": false, "error": "could not serialize a response"}),
    )
}

fn op_matches(op: Op, request: &Request) -> bool {
    matches!(
        (op, request),
        (Op::Info, Request::Info) | (Op::Deploy, Request::Deploy(_)) | (Op::Stop, Request::Stop(_))
    )
}

// Only a verified parent may start a new full session. A journaled answer
// can wake its delegator, or restore the session the delegator had in this
// thread, without granting authority to start a new one.
enum OwnerHandoff {
    Parent,
    Return,
    Neither,
}

/// Who may restore the thread's ended session with this trigger.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovers {
    /// Nobody: a teammate's task or a scheduled prompt.
    No,
    /// The owner, in person or through their gateway.
    Person,
    /// Another agent of the owner, with a verified handoff or result.
    Agent,
}

/// Refusals of a session that is on its way to `session_ended`: its process
/// exited or its Pod is gone, and the reaper has not recorded that yet.
fn still_ending(response: &serde_json::Value) -> bool {
    matches!(
        ManagerError::from_reply_value(response).and_then(ManagerError::into_code),
        Some(
            RefusalCode::SessionEnding
                | RefusalCode::SessionActive
                | RefusalCode::PodEnded
                | RefusalCode::PodLost
                | RefusalCode::PodReplaced
        )
    )
}

impl Manager {
    /// Registry discovery uses only the manager's configured namespaces.
    pub(crate) fn mention_bindings(&self) -> impl Iterator<Item = (PublicKey, &Developer)> {
        self.config
            .developers
            .iter()
            .map(|(owner, developer)| (*owner, developer))
    }

    /// Share the confined manager's existing Kubernetes client with its inbox.
    pub(crate) fn cluster(&self) -> kube::Client {
        self.client.clone()
    }

    /// Sharing expands task invocation only when the matching harness rollout
    /// is enabled. Owner lifecycle operations retain their separate checks.
    pub(crate) fn sharing_enabled(&self) -> bool {
        self.config.shared_tasks
    }

    /// See [`ManagerConfig::deny_only_checkpoint_prefix`].
    pub(crate) fn deny_only_checkpoint_prefix(&self, developer: &Developer) -> String {
        self.config.deny_only_checkpoint_prefix(developer)
    }

    pub(crate) fn shared_tasks_enabled(&self) -> bool {
        self.config.shared_tasks
    }

    /// Write deny-only lists to `url` with the manager key and `auth`.
    pub fn with_list_relay(mut self, url: &str, auth: Option<nostr::Tag>) -> Self {
        self.list_relay = Some(crate::deny_only::ManagerRelay {
            url: url.to_owned(),
            auth,
        });
        self
    }

    /// Refresh the availability cache from `source` (`usage::run`).
    pub(crate) fn with_usage_source(
        mut self,
        source: std::sync::Arc<dyn crate::usage::Source>,
    ) -> Self {
        self.usage = Some(source);
        self
    }

    /// Attach the per-account K8s-Secret-CAS Codex refresh broker.
    pub(crate) fn with_codex_broker(
        mut self,
        broker: std::sync::Arc<crate::codex_broker_k8s::WorkAccountCodexBroker>,
    ) -> Self {
        self.codex_broker = Some(broker);
        self
    }

    pub(crate) fn usage_source(&self) -> Option<std::sync::Arc<dyn crate::usage::Source>> {
        self.usage.clone()
    }

    #[cfg(test)]
    pub(crate) fn with_deny_relay(
        mut self,
        relay: std::sync::Arc<dyn crate::deny_only::Relay>,
    ) -> Self {
        self.deny_relay = relay;
        self
    }

    pub(crate) fn deny_relay(&self) -> &dyn crate::deny_only::Relay {
        self.deny_relay.as_ref()
    }

    pub(crate) async fn deny_list_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.deny_list.lock().await
    }

    /// The manager key on its relay, or `None` when no relay is configured.
    pub(crate) fn list_signer(&self) -> Option<crate::deny_only::Signer<'_>> {
        self.list_relay
            .as_ref()
            .map(|relay| crate::deny_only::Signer {
                relay: &relay.url,
                keys: &self.keys,
                auth: relay.auth.as_ref(),
            })
    }

    pub(crate) fn kube(&self) -> kube::Client {
        self.client.clone()
    }

    /// Every configured owner.
    pub(crate) fn owners(&self) -> impl Iterator<Item = PublicKey> + '_ {
        self.config.developers.keys().copied()
    }

    /// Write `developer`'s deny-only profile: the developer profile without
    /// the GitHub login, the via and 1Password credentials, the Lific client
    /// certificate and the SSH signing key. Written only when it differs.
    pub(crate) async fn sync_deny_only_profile(&self, developer: &Developer) -> Result<(), ()> {
        let sandbox = developer.deny_only.as_ref().ok_or(())?;
        let store = self.config.deny_only_store.0.as_ref().ok_or(())?;
        let full = store
            .get(&developer.profile_secret_arn, &developer.region)
            .await
            .map_err(|_| ())?
            .ok_or(())?;
        let mut value: serde_json::Value = serde_json::from_str(&full.text).map_err(|_| ())?;
        let text = zeroize::Zeroizing::new(
            serde_json::to_string(&crate::deny_only::strip_profile(&mut value)?).map_err(|_| ())?,
        );
        let current = store
            .get(&sandbox.profile_secret_arn, &developer.region)
            .await
            .map_err(|_| ())?;
        if current.is_none_or(|current| *current.text != *text) {
            store
                .put(&sandbox.profile_secret_arn, &developer.region, &text)
                .await
                .map_err(|_| ())?;
        }
        Ok(())
    }

    /// Start the agent for one mention. The trigger's signer is the owner, a
    /// live owner-delegated gateway, a relay-proven gateway workflow owner
    /// (`delegation`, freshly verified for this trigger), or a shared requester.
    ///
    /// When the thread's session has ended, a mention signed by the owner or
    /// a live delegated gateway is the explicit recovery request a desktop
    /// recovery action would send: the provider restores the tombstone's
    /// checkpoint if the session ended before the mention, and the recovered
    /// session replays it. A verified handoff or result between the owner's own
    /// agents restores it too, unless someone stopped it. While such a session
    /// is still ending, the refusal carries `"restoring": true`: the caller
    /// should ask again. A relay-signed scheduled workflow prompt or a shared
    /// requester's mention never recovers a session; it gets the ordinary
    /// refusal.
    #[cfg(test)]
    pub(crate) async fn start_mention(
        &self,
        owner: PublicKey,
        agent: PublicKey,
        relay: &str,
        event: &Event,
        delegation: Option<&crate::mobile_launch::GatewayRequest>,
    ) -> serde_json::Value {
        self.start_observed(
            owner,
            agent,
            relay,
            event,
            delegation,
            None::<&mut provider::NoObserver>,
        )
        .await
    }

    pub(crate) async fn start_observed<O: provider::BindObserver>(
        &self,
        owner: PublicKey,
        agent: PublicKey,
        relay: &str,
        event: &Event,
        delegation: Option<&crate::mobile_launch::GatewayRequest>,
        mut observer: Option<&mut O>,
    ) -> serde_json::Value {
        let Some(developer) = self.config.developer(&owner) else {
            return refusal(ErrorCode::UnauthorizedOwner, "owner is not configured");
        };
        let delegation = delegation.filter(|request| request.delegation.owner() == owner);
        let (admitted, recovers) = if event.pubkey == owner {
            (
                Start::admit_event(agent, relay, event, owner, Timestamp::now().as_secs()),
                Recovers::Person,
            )
        } else if let Some(delegation) = delegation {
            // A scheduled workflow prompt is signed by the relay, not the
            // gateway. It is not a person asking to restore the thread.
            (
                Start::gateway_event(agent, relay, event, delegation, Timestamp::now().as_secs()),
                match delegation.workflow_relay {
                    None => Recovers::Person,
                    Some(_) => Recovers::No,
                },
            )
        } else {
            let request = crate::shared_tasks::Request {
                relay_url: relay.into(),
                trigger: event.clone(),
                turn_running: false,
            };
            match self
                .authorize_shared(owner, agent, &developer.namespace, &request)
                .await
            {
                Ok((task, _, handoff)) => {
                    let (channel, root) =
                        (task.scope.channel.to_string(), task.scope.root.to_hex());
                    let full = match handoff {
                        OwnerHandoff::Parent => true,
                        // The delegator keeps the profile its thread has. With
                        // no session to restore, the answer starts nothing full.
                        OwnerHandoff::Return => {
                            match crate::deny_only::thread_ran_full(
                                &self.client,
                                developer,
                                agent,
                                &channel,
                                &root,
                            )
                            .await
                            {
                                Ok(full) => full,
                                Err(()) => {
                                    return serde_json::json!({"ok":false,"code":"shared_task_retry",
                                        "error":"could not read the thread's session"})
                                }
                            }
                        }
                        OwnerHandoff::Neither => false,
                    };
                    let recovers = match handoff {
                        OwnerHandoff::Parent | OwnerHandoff::Return => Recovers::Agent,
                        OwnerHandoff::Neither => Recovers::No,
                    };
                    let start = Start::shared(task, relay, event);
                    (start.map(|start| start.with_parent(full)), recovers)
                }
                Err(error) => (Err(error), Recovers::No),
            }
        };
        let start = match admitted {
            Ok(start) => start,
            Err(error) => return error,
        };
        let first = start
            .request(
                self.client.clone(),
                &developer.namespace,
                &self.config.routing,
            )
            .await;
        let response = self
            .run_observed(developer, owner, agent, first, observer.as_deref_mut())
            .await;
        let refusal_code =
            ManagerError::from_reply_value(&response).and_then(ManagerError::into_code);
        // Direct-job Sandboxes carry job-event env + isolated pod options without
        // a `job-bind-*` Secret, so an ordinary mention launch hits `config_differs`
        // against the live job Sandbox. Recognize that already-live direct-job
        // Sandbox as running cleanly so mentions/worker does not post a spurious
        // SETTINGS_ADVISORY into the active job thread.
        if refusal_code == Some(RefusalCode::ConfigDiffers)
            && self
                .live_direct_job_sandbox(developer, owner, agent, start.scope())
                .await
        {
            return serde_json::json!({"ok": true, "already_running": true});
        }
        // An ordinary deploy never resumes an ended session. `recovery_interrupted`
        // means a recovery deleted the tombstone and stopped; recovering again
        // finishes it from the provider's recovery journal.
        let ended = matches!(
            refusal_code,
            Some(RefusalCode::SessionEnded | RefusalCode::RecoveryInterrupted)
        );
        let wait = |mut response: serde_json::Value| {
            if recovers == Recovers::Agent && still_ending(&response) {
                response["restoring"] = true.into();
            }
            response
        };
        if !ended || recovers == Recovers::No {
            return wait(response);
        }
        let (client, namespace) = (self.client.clone(), &developer.namespace);
        let recovery = if recovers == Recovers::Agent {
            start
                .agent_recovery(client, namespace, &self.config.routing)
                .await
        } else {
            start
                .recovery(client, namespace, &self.config.routing)
                .await
        };
        wait(
            self.run_observed(developer, owner, agent, recovery, observer)
                .await,
        )
    }

    /// Whether a live, running direct-job Sandbox (`job-journal` volume) already
    /// serves `(owner, agent, channel, thread)` in `developer.namespace`.
    async fn live_direct_job_sandbox(
        &self,
        developer: &Developer,
        owner: PublicKey,
        agent: PublicKey,
        scope: &serde_json::Value,
    ) -> bool {
        let (Some(channel), Some(root)) = (
            scope["channel_id"].as_str().filter(|c| !c.is_empty()),
            scope["thread_root"].as_str().filter(|r| !r.is_empty()),
        ) else {
            return false;
        };
        let agent_hex = agent.to_hex();
        let owner_hex = owner.to_hex();
        let api: kube::Api<kube::core::DynamicObject> = kube::Api::namespaced_with(
            self.client.clone(),
            &developer.namespace,
            &buzz_backend_kubernetes::lifecycle::sandbox_resource(),
        );
        let Ok(list) = api
            .list(&kube::api::ListParams::default().labels(&format!(
                "sandbox.voltage.cloud/agent-pubkey={}",
                &agent_hex[..32]
            )))
            .await
        else {
            return false;
        };
        list.items.iter().any(|sandbox| {
            use buzz_backend_kubernetes::lifecycle::{self, Lifecycle, OperatingMode};
            let has_job_journal = sandbox.data["spec"]["podTemplate"]["spec"]["volumes"]
                .as_array()
                .is_some_and(|volumes| {
                    volumes
                        .iter()
                        .any(|volume| volume["name"].as_str() == Some("job-journal"))
                });
            has_job_journal
                && sandbox.metadata.deletion_timestamp.is_none()
                && Lifecycle::of(sandbox) == Lifecycle::Live
                && OperatingMode::of(sandbox) == OperatingMode::Running
                && lifecycle::annotation(sandbox, lifecycle::ANNOTATION_PUBKEY_FULL)
                    == Some(agent_hex.as_str())
                && lifecycle::annotation(sandbox, lifecycle::OWNER) == Some(owner_hex.as_str())
                && lifecycle::annotation(sandbox, lifecycle::CHANNEL) == Some(channel)
                && lifecycle::annotation(sandbox, lifecycle::THREAD) == Some(root)
        })
    }

    /// Run one checked start launch for `agent` of `owner`: bind it to its
    /// account, deploy it in the developer's namespace, and keep the start.
    pub(crate) async fn run_launch(
        &self,
        developer: &Developer,
        owner: PublicKey,
        agent: PublicKey,
        launch: Result<crate::mobile_launch::Launch, serde_json::Value>,
    ) -> serde_json::Value {
        self.run_observed(
            developer,
            owner,
            agent,
            launch,
            None::<&mut provider::NoObserver>,
        )
        .await
    }

    pub(crate) async fn run_observed<O: provider::BindObserver>(
        &self,
        developer: &Developer,
        owner: PublicKey,
        agent: PublicKey,
        launch: Result<crate::mobile_launch::Launch, serde_json::Value>,
        observer: Option<&mut O>,
    ) -> serde_json::Value {
        self.run_managed_launch(developer, owner, agent, launch, None, observer)
            .await
            .0
    }

    /// Run one swarm worker launch with an optional inactivity timeout override
    /// and bind observer, sharing the exact deny-only and controller job-binding
    /// policy path with ordinary launches and returning the bound Sandbox's
    /// exact generation and Pod UID directly from the provider operation.
    pub(crate) async fn run_swarm_launch<O: provider::BindObserver>(
        &self,
        developer: &Developer,
        owner: PublicKey,
        agent: PublicKey,
        launch: Result<crate::mobile_launch::Launch, serde_json::Value>,
        swarm: &crate::swarm::store::SwarmRecord,
        observer: Option<&mut O>,
    ) -> (serde_json::Value, Option<provider::DeployedSandbox>) {
        self.run_managed_launch(developer, owner, agent, launch, Some(swarm), observer)
            .await
    }

    async fn run_managed_launch<O: provider::BindObserver>(
        &self,
        developer: &Developer,
        owner: PublicKey,
        agent: PublicKey,
        launch: Result<crate::mobile_launch::Launch, serde_json::Value>,
        swarm: Option<&crate::swarm::store::SwarmRecord>,
        observer: Option<&mut O>,
    ) -> (serde_json::Value, Option<provider::DeployedSandbox>) {
        let mut defaults = Arc::clone(&self.defaults);
        if let Some(secs) = swarm.and_then(|s| s.worker_inactivity_seconds) {
            Arc::make_mut(&mut defaults).insert("inactivity_seconds".into(), secs.into());
        }
        let mut target = Target::ManagedShared {
            client: self.client.clone(),
            namespace: developer.namespace.clone(),
            agent,
            owner,
            defaults,
            env: self.shared_env(developer),
            gate: None,
        };
        let mut launch = match launch {
            Ok(launch) => launch,
            Err(error) => return (error, None),
        };
        if let Err(error) = launch.bind(&mut target) {
            return (error, None);
        }
        let caller = crate::deny_only::StartCaller::of(&launch);
        let list_hold = match crate::deny_only::enforce(
            self,
            developer,
            &mut launch.request,
            &mut target,
            caller,
        )
        .await
        {
            Ok(outcome) => outcome.hold,
            Err(error) => return (error, None),
        };
        if let Err(error) = crate::job_binding::apply(developer, &launch.request, &mut target).await
        {
            drop(list_hold);
            return (error, None);
        }
        if let Some(swarm) = swarm {
            if let Some(key) = swarm.coder {
                if let Err(error) =
                    crate::swarm::coder::configure_worker(&mut target, key, swarm.requester)
                {
                    return (error, None);
                }
            }
        } else {
            crate::swarm::coder::enable(self, &launch.request, &mut target, launch.authority);
        }
        let (raw_response, deployed) =
            provider::run_observed_detailed(launch.request, target, observer).await;
        let response = response_value(&raw_response);
        drop(list_hold);
        (self.finish_start(developer, response).await, deployed)
    }

    /// The manager's routing policy.
    pub(crate) fn routing(&self) -> &crate::routing::Policy {
        &self.config.routing
    }

    pub(crate) fn swarm_limits(&self) -> &crate::swarm::SwarmLimits {
        &self.config.swarm_limits
    }

    pub(crate) fn swarm_coordinator(&self) -> &crate::swarm::Coordinator {
        &self.swarm
    }

    pub(crate) fn developers_slice(&self) -> &[Developer] {
        self.config.developers_slice()
    }

    #[cfg(test)]
    pub(crate) fn developers(&self) -> impl Iterator<Item = Developer> + '_ {
        self.config.developers()
    }

    /// Preserve a successful start and refresh its derived Paseo provider list.
    async fn finish_start(
        &self,
        developer: &Developer,
        mut response: serde_json::Value,
    ) -> serde_json::Value {
        if response["ok"] == true {
            // The durable registration permits a later start/enroll to retry
            // this refresh. Never report a committed deploy as failed.
            let synced = self.enrollment.agents_changed(developer).await;
            if let Err(error) = synced {
                response["paseo_sync"] = error;
            }
        }
        response
    }

    pub fn new(
        keys: Keys,
        config: ManagerConfig,
        client: kube::Client,
        enrollment: Enrollment,
    ) -> Self {
        let enrollment_hosts_daemons = enrollment.hosts_daemons();
        Self {
            keys,
            config,
            client,
            defaults: Arc::new(serde_json::Map::new()),
            enrollment,
            state: Mutex::default(),
            deny_relay: std::sync::Arc::new(crate::deny_only::WsRelay),
            list_relay: None,
            deny_list: tokio::sync::Mutex::new(()),
            // Without hosted daemons there is no gateway to find.
            gateways: crate::gateway_index::GatewayIndex::new(!enrollment_hosts_daemons),
            delegations: Box::new(crate::gateway_delegation::RelayDelegations),
            swarm: crate::swarm::Coordinator::default(),
            usage: None,
            codex_broker: None,
        }
    }

    pub(crate) fn client(&self) -> &kube::Client {
        &self.client
    }

    pub(crate) fn config(&self) -> &ManagerConfig {
        &self.config
    }

    pub(crate) fn defaults(&self) -> &Arc<serde_json::Map<String, serde_json::Value>> {
        &self.defaults
    }

    pub(crate) fn default_relay_url(&self) -> Option<&str> {
        self.list_relay.as_ref().map(|relay| relay.url.as_str())
    }

    pub(crate) fn has_job_controllers(&self) -> bool {
        self.config
            .developers_slice()
            .iter()
            .any(|dev| dev.job_controller.is_some())
    }

    pub(crate) async fn prune_expired_job_bindings(&self, now_unix: u64) {
        let namespaces: std::collections::BTreeSet<&str> = self
            .config
            .developers_slice()
            .iter()
            .filter(|dev| dev.job_controller.is_some())
            .map(|dev| dev.namespace.as_str())
            .collect();
        for namespace in namespaces {
            crate::job_binding::prune_expired(self.client(), namespace, now_unix).await;
        }
    }

    /// Set the `provider_config` fields the manager decides for every
    /// request, replacing the request's own. Checked by
    /// [`provider::check_managed_defaults`] first.
    pub fn with_sandbox_defaults(
        mut self,
        defaults: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.defaults = Arc::new(defaults);
        self
    }

    pub fn keys(&self) -> &Keys {
        &self.keys
    }

    /// Authorize `event` and decide its reply (steps in
    /// `docs/remote-agents.md` §Relay transport, in order).
    pub fn admit(&self, event: &Event, now: Timestamp) -> Admission {
        // 1. The signature, addressing, tags and envelope.
        let opened = match open_request(event, &self.keys) {
            Ok(opened) => opened,
            Err(error) => return self.unopened(event, error),
        };
        let op = opened.request.op;
        let to = Waiter {
            requester: opened.signer,
            event: opened.event_id,
        };
        let answer = |response: serde_json::Value| Admission::Done {
            to,
            request_id: opened.request.request_id.clone(),
            op: Some(op),
            response,
        };
        let refused = |code: ErrorCode, message: &str| answer(refusal(code, message));
        // 2 and 7. The owner: attested by the signer, or the signer itself for
        // `enroll`. Either way a configured developer.
        let owner = match self.owner(&opened) {
            Ok(owner) => owner,
            Err((code, message)) => return refused(code, message),
        };
        // 3. The payload acts for the signer: its agent key, or for `enroll`
        // a valid profile of the signing owner's developer. A key that is no
        // configured owner may still be an owner's enrolled hosted gateway
        // for an owner-level operation; enrollment names that owner when the
        // job runs ([`Work::Gateway`]).
        let owner_level = matches!(
            op,
            Op::Enroll | Op::Profile | Op::AgentConfig | Op::WorkAccounts | Op::Swarm
        );
        let work = if op == Op::JobBind {
            let Some(developer) = self.config.developer_by_job_controller(&opened.signer) else {
                return refused(
                    ErrorCode::UnauthorizedOwner,
                    "the signer is not a configured job controller",
                );
            };
            let request = match crate::job_binding::JobBindRequest::deserialize(
                &opened.request.payload,
            ) {
                Ok(request) => request,
                Err(_) => {
                    return answer(serde_json::json!({
                        "ok": false,
                        "code": "job_bind_invalid",
                        "error": "jobbind requires agent, channel_id, thread_root, relay_url, scope, and grant_tag"
                    }))
                }
            };
            Work::JobBind {
                developer: developer.clone(),
                controller: opened.signer,
                request,
            }
        } else {
            match self.config.developer(&owner) {
                // Decided here, before freshness, replay and the request table
                // are charged: a key that is no owner's gateway costs nothing.
                None if owner_level => match self.gateways.lookup(&opened.signer) {
                    crate::gateway_index::Lookup::Owner(owner)
                        if self.config.developer(&owner).is_some() =>
                    {
                        let payload = match parse_gateway_payload(op, &opened.request.payload) {
                            Ok(payload) => payload,
                            Err(refusal) => return answer(refusal),
                        };
                        Work::Gateway {
                            key: opened.signer,
                            owner,
                            payload,
                        }
                    }
                    crate::gateway_index::Lookup::Loading => {
                        return answer(serde_json::json!({"ok": false,
                            "code": "gateway_unavailable",
                            "error": "the hosted gateway's enrollment could not be read; retry"}))
                    }
                    _ => {
                        return refused(
                            ErrorCode::UnauthorizedOwner,
                            "the request's owner is not a developer this manager serves",
                        )
                    }
                },
                None => {
                    return refused(
                        ErrorCode::UnauthorizedOwner,
                        "the request's owner is not a developer this manager serves",
                    )
                }
                Some(developer) if owner_level => {
                    match self.owner_work(op, &opened.request.payload, owner, owner, developer) {
                        Ok(work) => work,
                        Err(response) => return answer(response),
                    }
                }
                Some(developer) => {
                    if op == Op::Delegate {
                        let Ok(proof) = nostr::Event::deserialize(&opened.request.payload) else {
                            return refused(ErrorCode::SignerMismatch, "invalid coder proof");
                        };
                        if proof.created_at != opened.created_at
                            || proof.id.to_hex() != opened.request.request_id
                            || proof.kind.as_u16() != buzz_session_control::KIND
                            || proof.verify().is_err()
                            || self.private_worker(opened.signer).is_some()
                        {
                            return refused(ErrorCode::SignerMismatch, "invalid coder proof");
                        }
                        Work::Delegate {
                            developer: developer.clone(),
                            agent: opened.signer,
                            proof,
                        }
                    } else if op == Op::Admit {
                        if self.private_worker(opened.signer).is_some() || !self.config.shared_tasks
                        {
                            return answer(
                                serde_json::json!({"ok":false,"code":"shared_task_denied","error":"shared tasks are not enabled on this manager"}),
                            );
                        }
                        let request = match crate::shared_tasks::Request::deserialize(
                            &opened.request.payload,
                        ) {
                            Ok(request) => request,
                            Err(_) => {
                                return answer(
                                    serde_json::json!({"ok":false,"code":"shared_task_denied","error":"admit requires relay_url and the original signed trigger"}),
                                )
                            }
                        };
                        Work::Admit {
                            owner,
                            agent: opened.signer,
                            namespace: developer.namespace.clone(),
                            request,
                        }
                    } else if op == Op::Start {
                        let start = match Start::admit(
                            &opened.request.payload,
                            owner,
                            opened.created_at.as_secs(),
                        ) {
                            Ok(start) => start,
                            Err(response) => return answer(response),
                        };
                        let target = Target::ManagedShared {
                            client: self.client.clone(),
                            namespace: developer.namespace.clone(),
                            agent: start.agent(),
                            owner,
                            defaults: Arc::clone(&self.defaults),
                            env: self.shared_env(developer),
                            gate: None,
                        };
                        Work::Start {
                            start,
                            target,
                            developer: developer.clone(),
                        }
                    } else {
                        let registration = if op == Op::Deploy {
                            match Registration::new(
                                owner,
                                opened.signer,
                                opened.request.payload["agent"].clone(),
                            ) {
                                Ok(registration) => Some(registration),
                                Err(response) => return answer(response),
                            }
                        } else {
                            None
                        };
                        match self.payload(&opened) {
                            // 6. The namespace comes from the verified owner, never the request.
                            Ok(request) => {
                                let thread = match &request {
                                    Request::Deploy(d) | Request::Stop(d) => {
                                        d.provider_config["sandbox"]["thread_root"].is_string()
                                    }
                                    Request::Info => false,
                                };
                                let env = if thread {
                                    self.shared_env(developer)
                                } else {
                                    self.config.launch_env(developer)
                                };
                                Work::Provider {
                                    request,
                                    registration,
                                    developer: developer.clone(),
                                    target: Target::ManagedShared {
                                        client: self.client.clone(),
                                        namespace: developer.namespace.clone(),
                                        agent: opened.signer,
                                        owner,
                                        defaults: Arc::clone(&self.defaults),
                                        env,
                                        gate: None,
                                    },
                                }
                            }
                            Err(response) => return answer(response),
                        }
                    }
                }
            }
        };
        // 4. Freshness.
        if opened.check_fresh(now).is_err() {
            return refused(
                ErrorCode::StaleRequest,
                "the request is more than 60 seconds from the manager's clock, or has expired",
            );
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.prune(now);
        // 5. Replay.
        if state.seen.contains_key(&opened.event_id) {
            return refused(
                ErrorCode::ReplayedRequest,
                "this request event was already received; send a new event to retry",
            );
        }
        if state.seen.len() >= MAX_SEEN {
            return refused(ErrorCode::ManagerBusy, "the session manager is busy; retry");
        }
        state.record_seen(opened.event_id, now);
        // Idempotency by request_id, scoped to the signer.
        let key = RequestKey {
            signer: opened.signer,
            request_id: opened.request.request_id.clone(),
        };
        let fingerprint = fingerprint(&opened);
        if let Some(tracked) = state.requests.get_mut(&key) {
            if tracked.fingerprint != fingerprint {
                return refused(
                    ErrorCode::RequestIdReused,
                    "this request_id was already used for a different request",
                );
            }
            return match &mut tracked.progress {
                Progress::Running { waiters } if waiters.len() >= MAX_WAITERS => {
                    refused(ErrorCode::ManagerBusy, "the session manager is busy; retry")
                }
                Progress::Running { waiters } => {
                    waiters.push(to);
                    Admission::Joined {
                        to,
                        request_id: key.request_id,
                        op,
                    }
                }
                // A gateway's binding is confirmed only by a job. A finished
                // response is not delivered again without one, because the
                // daemon Secret may have changed since; the gateway sends
                // a new request instead.
                Progress::Done { .. } if matches!(work, Work::Gateway { .. }) => {
                    answer(serde_json::json!({"ok": false, "code": "gateway_retry",
                        "error": "this request already finished; send it again as a new request"}))
                }
                Progress::Done { response, .. } => answer((**response).clone()),
            };
        }
        if state.running >= MAX_RUNNING || state.requests.len() >= MAX_REQUESTS {
            return refused(ErrorCode::ManagerBusy, "the session manager is busy; retry");
        }
        state.running += 1;
        state.requests.insert(
            key.clone(),
            Tracked {
                fingerprint,
                progress: Progress::Running { waiters: vec![to] },
            },
        );
        Admission::Start {
            to,
            request_id: key.request_id.clone(),
            op,
            job: Box::new(Job { key, work }),
        }
    }

    /// Record a finished request's response and return everyone waiting for
    /// it. A later duplicate is answered from the record.
    pub fn complete(
        &self,
        key: &RequestKey,
        response: impl Into<Arc<serde_json::Value>>,
        now: Timestamp,
    ) -> Vec<Waiter> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.running = state.running.saturating_sub(1);
        let Some(tracked) = state.requests.get_mut(key) else {
            return Vec::new();
        };
        let progress = std::mem::replace(
            &mut tracked.progress,
            Progress::Done {
                response: response.into(),
                at: now,
            },
        );
        state.record_done(key.clone(), now);
        match progress {
            Progress::Running { waiters } => waiters,
            Progress::Done { .. } => Vec::new(),
        }
    }

    /// The refusal for an event that verified but could not be fully read,
    /// or [`Admission::Ignore`] when no reply can be addressed.
    fn unopened(&self, event: &Event, error: WireError) -> Admission {
        let (code, request_id) = match &error {
            WireError::UnsupportedVersion { request_id, .. } => {
                (ErrorCode::UnsupportedVersion, request_id.clone())
            }
            WireError::UnsupportedOp { request_id } => {
                (ErrorCode::UnsupportedOp, request_id.clone())
            }
            _ => {
                return Admission::Ignore {
                    event: event.id,
                    error,
                };
            }
        };
        Admission::Done {
            to: Waiter {
                requester: event.pubkey,
                event: event.id,
            },
            request_id,
            op: None,
            response: refusal(code, &error.to_string()),
        }
    }

    /// Step 3 of an owner-level operation (`enroll`, `profile`,
    /// `agentconfig`, `workaccounts`): its work for the verified `owner` and
    /// their `developer`.
    fn owner_work(
        &self,
        op: Op,
        payload: &serde_json::Value,
        owner: PublicKey,
        requester: PublicKey,
        developer: &Developer,
    ) -> Result<Work, serde_json::Value> {
        Ok(if op == Op::Enroll {
            let login = match Change::parse(payload.get("codex_login")) {
                Ok(login) => login,
                Err(error) => return Err(refusal(ErrorCode::InvalidProfile, &error.to_string())),
            };
            let git = match crate::paseo::DaemonCredentials::parse(payload.get("paseo")) {
                Ok(git) => git,
                Err(_) => {
                    return Err(refusal(
                        ErrorCode::InvalidProfile,
                        "invalid daemon credentials",
                    ))
                }
            };
            match enroll::admit_profile(payload, &owner, developer) {
                Ok(profile) => Work::Enroll {
                    developer: developer.clone(),
                    profile,
                    login,
                    git,
                },
                Err((code, message)) => return Err(refusal(code, message)),
            }
        } else if op == Op::AgentConfig {
            let request = match crate::agent_config::Request::deserialize(payload) {
                Ok(request) => request,
                Err(_) => {
                    return Err(refusal(
                        ErrorCode::InvalidProfile,
                        "invalid agent settings request",
                    ))
                }
            };
            Work::AgentConfig {
                owner,
                developer: developer.clone(),
                request,
            }
        } else if op == Op::WorkAccounts {
            let request = match crate::work_accounts::Request::deserialize(payload) {
                Ok(request) => request,
                Err(_) => {
                    return Err(
                        serde_json::json!({"ok": false, "code": "invalid_work_accounts",
                        "error": "The work account request is invalid."}),
                    )
                }
            };
            Work::Accounts {
                owner,
                developer: developer.clone(),
                request,
            }
        } else if op == Op::Swarm {
            let request = match buzz_session_control::swarm::Request::deserialize(payload) {
                Ok(request) => request,
                Err(_) => {
                    return Err(serde_json::json!({
                        "ok": false,
                        "code": "swarm_invalid",
                        "error": "invalid swarm request payload"
                    }))
                }
            };
            Work::Swarm {
                owner,
                requester,
                developer: developer.clone(),
                request,
            }
        } else if op == Op::Profile {
            if payload.as_object().is_none_or(|map| !map.is_empty()) {
                return Err(refusal(
                    ErrorCode::InvalidProfile,
                    "the profile payload must be {}",
                ));
            }
            Work::Profile {
                developer: developer.clone(),
            }
        } else {
            return Err(refusal(
                ErrorCode::SignerMismatch,
                "this operation is not an owner-level operation",
            ));
        })
    }

    /// Steps 2 and 7: the verified owner.
    fn owner(&self, opened: &OpenedRequest) -> Result<PublicKey, (ErrorCode, &'static str)> {
        if matches!(
            opened.request.op,
            Op::Enroll
                | Op::Profile
                | Op::Start
                | Op::AgentConfig
                | Op::WorkAccounts
                | Op::JobBind
                | Op::Swarm
        ) {
            // The profile is owner-level: an agent key's attestation is not enough.
            if opened.auth_tag.is_some() {
                return Err((
                    ErrorCode::SignerMismatch,
                    "enroll, profile, start, agentconfig, workaccounts, jobbind and swarm must be signed directly",
                ));
            }
            return Ok(opened.signer);
        }
        let tag = opened.auth_tag.as_deref().ok_or((
            ErrorCode::UnauthorizedOwner,
            "the request carries no owner attestation",
        ))?;
        buzz_sdk::nip_oa::verify_auth_tag_for_event(
            tag,
            &opened.signer,
            buzz_session_control::KIND,
            opened.created_at.as_secs(),
        )
        .map_err(|_| {
            (
                ErrorCode::UnauthorizedOwner,
                "the owner attestation does not verify for the signer",
            )
        })
    }

    pub(crate) fn shared_env(&self, developer: &Developer) -> BTreeMap<String, String> {
        let mut env = self.config.launch_env(developer);
        if self.config.shared_tasks {
            env.insert(
                "BUZZ_ACP_SHARING_MANAGER".into(),
                self.keys.public_key().to_hex(),
            );
        }
        env
    }

    pub(crate) async fn admit_shared(
        &self,
        owner: PublicKey,
        agent: PublicKey,
        namespace: &str,
        request: &crate::shared_tasks::Request,
    ) -> serde_json::Value {
        match self
            .authorize_shared(owner, agent, namespace, request)
            .await
        {
            Ok((task, attribution, handoff)) => {
                serde_json::json!({"ok":true,"owner_handoff":!matches!(handoff, OwnerHandoff::Neither),
                "request":task.origin.request,"origin_agent":task.origin.agent,
                "human":task.human,"channel":task.scope.channel,"thread_root":task.scope.root,
                "requester":attribution.requester.to_hex(),"kind":attribution.kind.as_str()})
            }
            Err(error) => error,
        }
    }

    /// Refuse another user's shared turn in a thread pinned to an owner-only
    /// subscription. A failed pin read is retryable.
    pub(crate) async fn claude_turn_check(
        &self,
        owner: PublicKey,
        agent: PublicKey,
        namespace: &str,
        relay_url: &str,
        task: &buzz_sdk::sharing::policy::Task,
    ) -> Result<(), (&'static str, serde_json::Value)> {
        let configured = self.config.routing.enabled;
        if !configured || task.human == owner {
            return Ok(());
        }
        let retry = || {
            serde_json::json!({"ok":false,"code":"shared_task_retry",
                "error":"authorization lookup failed temporarily; permission has not been determined; retry this task"})
        };
        let relay = crate::mobile_launch::relay_endpoint(relay_url).map_err(|_| {
            (
                "relay_url",
                serde_json::json!({"ok":false,"code":"shared_task_denied","error":"invalid relay"}),
            )
        })?;
        match crate::routing::thread_on_owner_subscription(
            &self.client,
            namespace,
            owner,
            agent,
            &relay,
            (&task.scope.channel.to_string(), &task.scope.root.to_hex()),
            &self.config.routing,
        )
        .await
        {
            Ok(false) => Ok(()),
            Ok(true) => Err(("claude_owner_only", crate::routing::owner_only())),
            Err(()) => Err(("claude_pin", retry())),
        }
    }

    // Called only after fresh policy verification. Missing proof leaves the
    // normal sender rules intact. Invalid proof never falls back to them.
    async fn verify_handoff_parent(
        &self,
        task: &buzz_sdk::sharing::policy::Task,
        request: &crate::shared_tasks::Request,
    ) -> Result<bool, serde_json::Value> {
        use crate::mobile_launch::{relay_endpoint, Registration};
        use buzz_sdk::sharing::task::{completion, session_key};
        let denied = || serde_json::json!({"ok":false,"code":"shared_task_denied","error":"a current full owner session is required for this handoff"});
        let retry = || serde_json::json!({"ok":false,"code":"shared_task_retry","error":"could not verify parent session"});
        let Some(key) =
            session_key(&request.trigger, Timestamp::now().as_secs()).map_err(|_| denied())?
        else {
            return Ok(false);
        };
        if !task.handoff
            || task.requester_owner != Some(task.owner)
            || task.origin_owner != task.owner
            || task.human != task.owner
            || completion(&request.trigger).ok() != Some(None)
        {
            return Err(denied());
        }
        let dev = self.config.developer(&task.owner).ok_or_else(denied)?;
        let root = task.scope.root.to_hex();
        let relay = crate::swarm::coder::parent_relay(
            self,
            dev,
            task.requester,
            key,
            &task.scope.channel.to_string(),
            &root,
            crate::swarm::coder::ParentUse::Handoff,
        )
        .await
        .map_err(|err| {
            let code = ManagerError::from_reply_value(&err).and_then(ManagerError::into_code);
            if code == Some(RefusalCode::DelegationUnavailable) {
                retry()
            } else {
                denied()
            }
        })?;
        if relay_endpoint(&request.relay_url).ok() != Some(relay.clone())
            || crate::deny_only::thread_ran_deny_only(
                &self.client,
                dev,
                task.agent,
                task.scope.channel,
                &root,
            )
            .await
            .map_err(|_| retry())?
        {
            return Err(denied());
        }
        // The Pod may outlive revocation of its enrollment.
        let registrations: kube::Api<k8s_openapi::api::core::v1::Secret> =
            kube::Api::namespaced(self.kube(), &dev.namespace);
        let name = Registration::name(task.owner, task.requester, &relay);
        let saved = registrations
            .get_opt(&name)
            .await
            .map_err(|_| retry())?
            .ok_or_else(denied)?;
        let identity = crate::mentions::Identity::read(saved, &dev.namespace, task.owner, &relay)
            .map_err(|_| denied())?;
        if identity.keys.public_key() != task.requester {
            return Err(denied());
        }
        Ok(true)
    }

    async fn authorize_shared(
        &self,
        owner: PublicKey,
        agent: PublicKey,
        namespace: &str,
        request: &crate::shared_tasks::Request,
    ) -> Result<
        (
            buzz_sdk::sharing::policy::Task,
            buzz_sdk::sharing::attribution::Attribution,
            OwnerHandoff,
        ),
        serde_json::Value,
    > {
        use buzz_sdk::sharing::policy::Error as PolicyError;
        if self.private_worker(agent).is_some() || !self.config.shared_tasks {
            return Err(
                serde_json::json!({"ok":false,"code":"shared_task_denied","error":"shared tasks are not enabled on this manager"}),
            );
        }
        let result=tokio::time::timeout(std::time::Duration::from_secs(40),async {
            let owned = self.config.owned_developers_slice();
            let developers = &owned[..owned.len().min(crate::paseo::MAX_DAEMON_IDENTITIES + 1)];
            let daemon_keys = self.enrollment.shared_daemon_keys(developers).await.map_err(|error| ("identity_snapshot", error))?;
            let (task,identity)=match crate::shared_tasks::verify(self.client.clone(),namespace,owner,agent,request,&daemon_keys).await {
                Ok(verified)=>verified,
                Err(crate::shared_tasks::Failure{stage,error:PolicyError::Denied(reason)})=>return Err((stage,serde_json::json!({"ok":false,"code":"shared_task_denied","error":reason}))),
                Err(crate::shared_tasks::Failure{stage,error:PolicyError::Unavailable})=>return Err((stage,serde_json::json!({"ok":false,"code":"shared_task_retry","error":"authorization lookup failed temporarily; permission has not been determined; retry this task"}))),
            };
            Enrollment::check_shared_human(&daemon_keys, &task).map_err(|error| ("managed_gateway", error))?;
            // Deny-only (voltage/paseo-public-workspaces.md, Decision 4 step 1):
            // no work from a deny-only agent, whatever origin it cites, and no
            // non-owner task in a session that started with full credentials.
            // A return passes the sender check only when the admission
            // journal classifies it as one, and its admission below is then
            // bound to that classification. The completion tag alone counts
            // for nothing.
            let is_return=task.handoff
                && buzz_sdk::sharing::task::completion(&request.trigger).ok().flatten().is_some()
                && match self.config.developer(&task.origin_owner) {
                    Some(origin)=>crate::shared_budget::is_return(self.client.clone(),&origin.namespace,&request.relay_url,&task,Timestamp::now().as_secs()).await.unwrap_or(false),
                    None=>false,
                };
            let reader=crate::deny_only::Signer{relay:&identity.relay,keys:&identity.keys,auth:Some(&identity.auth)};
            let verified_parent=self.verify_handoff_parent(&task,request).await.map_err(|err|("parent_session",err))?;
            if !verified_parent && !is_return {
                crate::deny_only::check_sender(self,Some(&reader),&task).await.map_err(|error| ("deny_only_sender", error))?;
            }
            if task.human != owner {
                let developer=self.config.developer(&owner).ok_or(("owner",serde_json::json!({"ok":false,"code":"shared_task_denied","error":"owner is not configured"})))?;
                match crate::deny_only::runs_full(&self.client,developer,agent,&task.scope.channel.to_string(),&task.scope.root.to_hex()).await {
                    Ok(false)=>{}
                    Ok(true)=>return Err(("shared_after_start",serde_json::json!({"ok":false,"code":"shared_after_start","error":crate::deny_only::shared_after_start(&owner)}))),
                    Err(())=>return Err(("session_profile",serde_json::json!({"ok":false,"code":"shared_task_retry","error":"authorization lookup failed temporarily; permission has not been determined; retry this task"}))),
                }
            }
            // Reject a shared turn pinned to an owner-only subscription
            // before any budget is spent.
            self.claude_turn_check(owner, agent, namespace, &request.relay_url, &task).await?;
            let Some(origin)=self.config.developer(&task.origin_owner) else {
                return Err(("origin_owner",serde_json::json!({"ok":false,"code":"shared_task_denied","error":"the initial agent must use this session manager"})));
            };
            match crate::shared_budget::admit(self.client.clone(),&origin.namespace,&request.relay_url,(&task,&request.trigger.content),Timestamp::now().as_secs(),is_return,request.turn_running).await {
                Ok(attribution)=>{
                    if let Some(gateway)=task.gateway {
                        tracing::info!(%gateway, human = %task.human, %agent, trigger = %request.trigger.id,
                            "shared task admitted on behalf of a delegated gateway's owner");
                    }
                    let handoff = if verified_parent {
                        OwnerHandoff::Parent
                    } else if is_return && task.human == owner && task.origin_owner == owner
                        && task.requester_owner == Some(owner) {
                        OwnerHandoff::Return
                    } else {
                        OwnerHandoff::Neither
                    };
                    Ok((task,attribution,handoff))
                }
                Err(error) => {
                    let code = match error {
                        crate::shared_budget::Error::Storage => RefusalCode::SharedTaskRetry,
                        crate::shared_budget::Error::Duplicate => {
                            RefusalCode::SharedHandoffDuplicate
                        }
                        _ => RefusalCode::SharedTaskDenied,
                    };
                    Err(("budget", ManagerError::new(code, error.to_string()).to_value()))
                }
            }
        }).await;
        let result = result.unwrap_or_else(|_| {
            Err((
                "timeout",
                ManagerError::new(
                    RefusalCode::SharedTaskRetry,
                    "task authorization timed out; retry this task",
                )
                .to_value(),
            ))
        });
        result.map_err(|(stage, mut response)| {
            let parsed = ManagerError::from_reply_value(&response);
            let code = parsed.as_ref().and_then(ManagerError::code);
            let retryable = code == Some(&RefusalCode::SharedTaskRetry);
            response["retryable"] = serde_json::json!(retryable);
            // Fixed refusal strings and public identifiers only: never task text.
            tracing::warn!(
                stage,
                code = code.map(RefusalCode::metric_label),
                reason = parsed.as_ref().and_then(ManagerError::error_message),
                %owner,
                %agent,
                trigger = %request.trigger.id,
                "shared task admission refused"
            );
            response
        })
    }

    /// Step 3: parse the provider request and bind its agent key to the
    /// signer. The response is the refusal to send otherwise.
    fn payload(&self, opened: &OpenedRequest) -> Result<Request, serde_json::Value> {
        let request = provider::parse(&opened.request.payload)
            .map_err(|response| response_value(&response))?;
        if !op_matches(opened.request.op, &request) {
            return Err(response_value(&Response::error(
                "the request op does not match its payload",
            )));
        }
        let nsec = match &request {
            Request::Deploy(deploy) | Request::Stop(deploy) => &deploy.agent.private_key_nsec,
            Request::Info => return Ok(request),
        };
        let agent = Keys::parse(nsec).map(|keys| keys.public_key());
        if agent.ok() != Some(opened.signer) {
            return Err(refusal(
                ErrorCode::SignerMismatch,
                "the payload's agent key is not the request signer",
            ));
        }
        Ok(request)
    }
}

fn push_sorted<K>(queue: &mut VecDeque<(u64, K)>, ts: u64, key: K) {
    if queue.back().is_none_or(|(last, _)| *last <= ts) {
        queue.push_back((ts, key));
    } else {
        let pos = queue
            .iter()
            .rposition(|(existing, _)| *existing <= ts)
            .map_or(0, |i| i + 1);
        queue.insert(pos, (ts, key));
    }
}

impl State {
    fn record_seen(&mut self, id: EventId, now: Timestamp) {
        self.seen.insert(id, now);
        push_sorted(&mut self.seen_expiry, now.as_secs(), id);
    }

    fn record_done(&mut self, key: RequestKey, now: Timestamp) {
        push_sorted(&mut self.done_expiry, now.as_secs(), key);
    }

    /// Forget event ids and finished requests older than the replay window.
    fn prune(&mut self, now: Timestamp) {
        let cutoff = now.as_secs().saturating_sub(REPLAY_WINDOW_SECS);
        while let Some(&(ts, _)) = self.seen_expiry.front() {
            if ts >= cutoff {
                break;
            }
            if let Some((entry_ts, id)) = self.seen_expiry.pop_front() {
                if self
                    .seen
                    .get(&id)
                    .is_some_and(|recorded| recorded.as_secs() == entry_ts)
                {
                    self.seen.remove(&id);
                }
            }
        }
        while let Some((ts, _)) = self.done_expiry.front() {
            if *ts >= cutoff {
                break;
            }
            if let Some((entry_ts, key)) = self.done_expiry.pop_front() {
                let expired = matches!(
                    self.requests.get(&key),
                    Some(Tracked {
                        progress: Progress::Done { at, .. },
                        ..
                    }) if at.as_secs() == entry_ts
                );
                if expired {
                    self.requests.remove(&key);
                }
            }
        }
    }
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fingerprint(opened: &OpenedRequest) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(opened.request.op.as_str());
    hasher.update([0]);
    // A retry carries the same payload, so it serializes identically.
    let mut writer = Sha256Writer(hasher);
    let _ = serde_json::to_writer(&mut writer, &opened.request.payload);
    writer.0.finalize().into()
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

impl Manager {
    pub(crate) fn private_worker(
        &self,
        agent: PublicKey,
    ) -> Option<&crate::private_workers::PrivateWorker> {
        self.config.private_workers.get(&agent)
    }

    /// Refresh the hosted Paseo daemon's work accounts Secret after a store
    /// change. No-op (`Ok(())`) when hosted Paseo daemons are disabled.
    pub(crate) async fn notify_work_accounts_changed(
        &self,
        developer: &Developer,
    ) -> Result<(), serde_json::Value> {
        self.enrollment.work_accounts_changed(developer).await
    }

    /// Deliver every configured developer's hosted work accounts to their
    /// Paseo daemon now, then every [`WORK_ACCOUNT_DELIVERY`], until `stop`.
    /// A store change whose delivery failed is repaired by the next pass,
    /// including after a restart, without the client's retry.
    pub(crate) async fn deliver_work_accounts(&self, stop: tokio_util::sync::CancellationToken) {
        if !self.enrollment.hosts_daemons() {
            return;
        }
        loop {
            self.enrollment
                .reconcile_work_accounts(self.config.developers_slice())
                .await;
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(WORK_ACCOUNT_DELIVERY) => {}
            }
        }
    }

    /// The hosted gateway index admission reads.
    pub(crate) fn gateways(&self) -> &crate::gateway_index::GatewayIndex {
        &self.gateways
    }

    /// Rebuild the gateway index from every developer's daemon Secret, in
    /// batches the daemon reader accepts. A batch that fails is read one
    /// developer at a time, so one bad Secret leaves only its own gateway
    /// unknown. If nothing could be read, the previous index stays.
    pub(crate) async fn refresh_gateways(&self) -> Result<(), serde_json::Value> {
        let developers = self.config.owned_developers_slice();
        let (mut gateways, mut read, mut failure) = (Vec::new(), 0usize, None);
        for batch in developers.chunks(crate::paseo::MAX_DAEMON_IDENTITIES) {
            match self.enrollment.shared_daemon_keys(batch).await {
                Ok(found) => {
                    gateways.extend(found);
                    read += batch.len();
                }
                Err(_) => {
                    for developer in batch {
                        match self
                            .enrollment
                            .shared_daemon_keys(std::slice::from_ref(developer))
                            .await
                        {
                            Ok(found) => {
                                gateways.extend(found);
                                read += 1;
                            }
                            Err(error) => {
                                tracing::warn!(developer = %developer.1.id,
                                    "a daemon Secret could not be read for the gateway index; its gateway stays unknown");
                                failure = Some(error);
                            }
                        }
                    }
                }
            }
        }
        if let (0, Some(error)) = (read, failure) {
            return Err(error);
        }
        self.gateways.replace(&gateways);
        Ok(())
    }

    pub(crate) async fn private_gateways(
        &self,
        owner: PublicKey,
    ) -> Result<Vec<PublicKey>, serde_json::Value> {
        let developer = self
            .config
            .developer(&owner)
            .ok_or_else(|| serde_json::json!({"ok":false}))?;
        let gateways = self
            .enrollment
            .shared_daemon_keys(&[(owner, developer.clone())])
            .await?;
        Ok(gateways
            .into_iter()
            .filter(|gateway| gateway.owner == owner)
            .map(|gateway| gateway.key)
            .collect())
    }
}
