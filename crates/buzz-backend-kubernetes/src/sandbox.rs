//! Agent Sandbox integration. The upstream controller owns the Pod; this
//! provider owns its launch contract and binds credentials to the first Pod UID.
//!
//! Lifecycle (`docs/remote-agents.md` §Sandbox lifecycle): a session that ended
//! — stopped, completed, replaced, lost, or abandoned while binding — is
//! tombstoned by `buzz-sandbox-reaper` and is only ever resumed by an explicit
//! `recovery` deploy, never by an ordinary one. A desktop sends that recovery
//! on a user action; the session manager sends it for a mention in the ended
//! thread signed by the owner or a live owner-delegated gateway, limited to a
//! tombstone that ended before that mention by [`Recovery::ended_before`].

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::BTreeMap;
use std::time::Duration;

use crate::job_journal::Journal;
use crate::lifecycle::{
    annotation, is_checkpoint_key, owned_pod, sandbox_resource, EndedReason, Lifecycle,
    OperatingMode, BIND_TIMEOUT_SECS, CHANNEL, CHECKPOINT, CHECKPOINTING, CHECKPOINTING_DISABLED,
    CHECKPOINTING_ENABLED, CHECKPOINT_SOURCE, ENDED_AT, ENDED_REASON, GENERATION, INITIAL_POD,
    LABEL_SWARM_ID, LIFECYCLE, LIFECYCLE_ENDING, OWNER, RECOVERED_FROM, RESTORE_CHECKPOINT,
    RESTORE_CHECKPOINT_SOURCE, SANDBOX_BINDING_VERSION, SESSION, SWARM_ID, SWARM_OWNED_PATHS,
    SWARM_PARENT_THREAD, SWARM_ROLE, SWARM_WORKER, THREAD,
};
use crate::watch::Observation;
use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::{EnvVar, EnvVarSource, ObjectFieldSelector, Pod, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions};
use kube::core::DynamicObject;
use kube::{Client, ResourceExt};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::wire::{ErrorCode, ProviderError};
use crate::{config::ProviderConfig, intent::Fingerprint, naming, pod};

#[path = "brain.rs"]
mod brain;

#[path = "sandbox_start.rs"]
mod startup;

#[path = "sandbox_recovery.rs"]
mod recovery_journal;

/// Secret env key carrying the checkpoint a recovered session restores from.
/// Always present (empty unless recovering) so its *key* is part of every
/// fingerprint and a later ordinary deploy matches the recovered Sandbox.
pub const RESTORE_KEY_ENV: &str = "BUZZ_CHECKPOINT_RESTORE_KEY";
/// Where the restore key came from ([`crate::lifecycle::CHECKPOINT_SOURCE`]),
/// or empty when unknown. Written only into the bound Secret, from the
/// Sandbox, so it is not part of the launch fingerprint. The harness keeps
/// its handoff-return claims complete only for a final save (`receipt` or
/// `quarantine`).
pub const RESTORE_SOURCE_ENV: &str = "BUZZ_CHECKPOINT_RESTORE_SOURCE";
/// Bound-Secret env keys populated post-fingerprint from Sandbox swarm annotations
/// so non-swarm follow-ups on the worker thread keep identical fingerprints.
pub const SWARM_ID_ENV: &str = "BUZZ_SWARM_ID";
pub const SWARM_WORKER_ENV: &str = "BUZZ_SWARM_WORKER";
pub const SWARM_PARENT_THREAD_ENV: &str = "BUZZ_SWARM_PARENT_THREAD";
pub const SWARM_ROLE_ENV: &str = "BUZZ_SWARM_ROLE";
pub const SWARM_OWNED_PATHS_ENV: &str = "BUZZ_SWARM_OWNED_PATHS";

/// Job reporting settings bound to one launch attempt.
pub(crate) const JOB_EVENT_PREFIX: &str = "BUZZ_JOB_EVENT_";

/// How long one deploy waits for its binding, and then for startup.
const DEPLOY_DEADLINE_SECS: u64 = 120;
/// Allowance for skew between this host's clock and the apiserver's.
const CLOCK_SKEW_SECS: i64 = 60;
/// Longest a recovery waits for the ended Sandbox and its Pod to go: one full
/// drain grace. The binding and startup waits follow it, and the whole
/// recovery must end inside the operation deadline the desktop enforces when it
/// invokes the provider ([`crate::gc::OPERATION_DEADLINE_SECS`]). A Pod still
/// draining after this is refused as `session_deleting`; a retry resumes from
/// the recovery journal.
const RECOVERY_DELETE_WAIT_SECS: u64 = crate::config::TERMINATION_GRACE_SECONDS as u64;
/// Allowance for apiserver round trips outside the timed waits.
const DEADLINE_MARGIN_SECS: u64 = 60;
/// Longest one recovery deploy can take: the delete wait, then the binding and
/// startup waits.
pub const RECOVERY_BUDGET_SECS: u64 =
    RECOVERY_DELETE_WAIT_SECS + 2 * DEPLOY_DEADLINE_SECS + DEADLINE_MARGIN_SECS;
const _: () = assert!(RECOVERY_BUDGET_SECS <= crate::gc::OPERATION_DEADLINE_SECS as u64);

/// How an ended session is resumed. Sent on explicit user action (a desktop
/// recovery, or an owner or delegated-gateway mention in the thread), or for a
/// verified handoff or result between the owner's own agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecoveryMode {
    /// Restore the tombstone's verified checkpoint into a new session.
    Checkpoint,
    /// Start a new session with an empty workspace.
    Fresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    pub mode: RecoveryMode,
    /// Unix seconds, set by the session manager for a mention. Recover only a
    /// tombstone whose [`ENDED_AT`] is earlier. A session that ended after
    /// the mention, such as one the user stopped or one this mention already
    /// recovered, is refused as `session_ended`.
    #[serde(default)]
    pub ended_before: Option<i64>,
    /// Set by the session manager when an agent, not a person, asks. A session
    /// that someone stopped, or that ended for an unknown reason, is refused as
    /// `session_ended`.
    #[serde(default)]
    pub unless_stopped: bool,
}

/// Optional swarm lineage attached to a thread-scoped Sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmMeta {
    pub swarm_id: String,
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_paths: Vec<String>,
}

/// Immutable workspace scope plus an optional explicit recovery request.
#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Options {
    /// A published channel thread.
    Thread {
        /// Canonical channel UUID.
        channel_id: String,
        /// Canonical published root event ID.
        thread_root: String,
        /// Explicit recovery of an ended workspace.
        #[serde(default)]
        recovery: Option<Recovery>,
        /// Optional swarm lineage for routing-layer swarm workers.
        #[serde(default)]
        swarm: Option<SwarmMeta>,
    },
    /// An entire direct-message conversation, independent of message IDs.
    DirectMessage {
        /// Canonical direct-message channel UUID.
        dm_channel_id: String,
        /// Explicit recovery of an ended workspace.
        #[serde(default)]
        recovery: Option<Recovery>,
    },
}

impl Options {
    fn channel_id(&self) -> &str {
        match self {
            Self::Thread { channel_id, .. } => channel_id,
            Self::DirectMessage { dm_channel_id, .. } => dm_channel_id,
        }
    }

    fn recovery(&self) -> Option<Recovery> {
        match self {
            Self::Thread { recovery, .. } | Self::DirectMessage { recovery, .. } => *recovery,
        }
    }

    // Keep the existing checkpoint/reaper annotations as canonical 64-hex keys.
    // DM identity is domain-separated from every published thread's identity.
    fn scope_key(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Thread { thread_root, .. } => thread_root.into(),
            Self::DirectMessage { dm_channel_id, .. } => {
                hex::encode(Sha256::digest(format!("dm:{dm_channel_id}").as_bytes())).into()
            }
        }
    }

    fn name(&self, identity: &naming::AgentIdentity) -> String {
        self.sandbox_name(identity.pubkey_hex())
    }

    /// Deterministic Sandbox name for an agent's lowercase 64-hex public key.
    pub fn sandbox_name(&self, agent_pubkey_hex: &str) -> String {
        let key = match self {
            Self::Thread {
                channel_id,
                thread_root,
                ..
            } => format!("{channel_id}:{thread_root}"),
            Self::DirectMessage { dm_channel_id, .. } => format!("dm:{dm_channel_id}"),
        };
        let scope = Sha256::digest(key.as_bytes());
        format!(
            "buzz-agent-{}-{}",
            &agent_pubkey_hex[..12],
            &hex::encode(scope)[..12]
        )
    }

    /// Parse a legacy thread scope or an explicit direct-message scope.
    pub fn parse(value: &serde_json::Value) -> Result<Option<Self>, String> {
        let Some(value) = value.get("sandbox") else {
            return Ok(None);
        };
        if value == &serde_json::Value::Bool(false) {
            return Ok(None);
        }
        if let Some(recovery) = value.get("recovery") {
            Recovery::deserialize(recovery).map_err(|_| {
                "sandbox recovery must be {\"mode\":\"checkpoint\"} or {\"mode\":\"fresh\"}"
                    .to_string()
            })?;
        }
        let options = Self::deserialize(value).map_err(|_| {
            "sandbox requires channel_id and thread_root, or dm_channel_id for a direct message"
                .to_string()
        })?;
        if uuid::Uuid::parse_str(options.channel_id())
            .map(|id| id.to_string())
            .ok()
            .as_deref()
            != Some(options.channel_id())
        {
            return Err("sandbox channel_id must be a canonical UUID".into());
        }
        if let Self::Thread {
            thread_root, swarm, ..
        } = &options
        {
            if thread_root.len() != 64
                || !thread_root
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err("sandbox thread_root must be a lowercase 64-character event ID".into());
            }
            if let Some(meta) = swarm {
                if uuid::Uuid::parse_str(&meta.swarm_id)
                    .map(|id| id.to_string())
                    .ok()
                    .as_deref()
                    != Some(meta.swarm_id.as_str())
                {
                    return Err("sandbox swarm.swarm_id must be a canonical UUID".into());
                }
                let bytes = meta.worker.as_bytes();
                let valid_worker = (1..=32).contains(&bytes.len())
                    && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
                    && bytes.iter().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                    });
                if !valid_worker {
                    return Err("sandbox swarm.worker must be a valid roster name".into());
                }
                if let Some(parent) = &meta.parent_thread_root {
                    if parent.len() != 64
                        || !parent
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    {
                        return Err(
                            "sandbox swarm.parent_thread_root must be a lowercase 64-character event ID"
                                .into(),
                        );
                    }
                }
                if let Some(role) = &meta.role {
                    if !matches!(role.as_str(), "builder" | "verifier" | "research") {
                        return Err(
                            "sandbox swarm.role must be one of builder, verifier, or research"
                                .into(),
                        );
                    }
                }
                if meta.owned_paths.len() > 32
                    || meta.owned_paths.iter().any(|p| {
                        p.is_empty()
                            || p.len() > 256
                            || p.trim() != p
                            || p.starts_with('/')
                            || p.ends_with('/')
                            || p.contains('\\')
                            || p.chars().any(char::is_control)
                            || p.split('/')
                                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
                    })
                {
                    return Err(
                        "sandbox swarm.owned_paths must contain at most 32 normalized relative paths"
                            .into(),
                    );
                }
            }
        }
        Ok(Some(options))
    }
}

fn api(client: Client, namespace: &str) -> Api<DynamicObject> {
    Api::namespaced_with(client, namespace, &sandbox_resource())
}

fn reason_is(error: &kube::Error, reason: &str) -> bool {
    matches!(error, kube::Error::Api(e) if e.reason == reason)
}

/// Session-specific inputs to [`build`] beyond the launch contract.
struct NewSession<'a> {
    generation: &'a str,
    checkpointing: bool,
    restore: Option<&'a str>,
    /// The tombstone's checkpoint source for `restore`.
    restore_source: Option<&'a str>,
    recovered_from: Option<&'a str>,
}

fn session_pod(
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    generation: &str,
    fingerprints: &Fingerprints,
) -> Result<Pod, String> {
    let mut child = pod::build_pod(identity, cfg, generation, &fingerprints.current);
    // The bare-Pod grace (`TERMINATION_GRACE_SECONDS`) already covers the
    // drain and the harness's 120s checkpoint; keep it so the template
    // matches the fingerprinted intent.
    let spec = child.spec.as_mut().ok_or("agent Pod has no spec")?;
    if let Some(journal) = &fingerprints.journal {
        journal.mount(spec, generation)?;
    } else if !cfg.pod_options.brain_reader_accounts.is_empty() {
        brain::mount(spec, cfg.image.as_str());
    }
    spec.containers[0].termination_message_policy = Some("File".into());
    spec.containers[0]
        .env
        .get_or_insert_with(Vec::new)
        .push(EnvVar {
            name: "BUZZ_SANDBOX_POD_UID".into(),
            value_from: Some(EnvVarSource {
                field_ref: Some(ObjectFieldSelector {
                    api_version: Some("v1".into()),
                    field_path: "metadata.uid".into(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
    if let Some(irsa) = &cfg.pod_options.eks_irsa {
        irsa.project(&mut child, &cfg.namespace)?;
    }
    Ok(child)
}

const JOURNAL_PIN: &str = "sandbox.voltage.cloud/job-journal";

fn build(
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    scope: &Options,
    owner: &str,
    session: &NewSession<'_>,
    fingerprints: &Fingerprints,
) -> Result<DynamicObject, String> {
    let generation = session.generation;
    let name = scope.name(identity);
    let mut child = session_pod(identity, cfg, generation, fingerprints)?;
    child.metadata.name = Some(name.clone());
    // Older bare-Pod providers must refuse these controller-owned resources.
    child.labels_mut().insert(
        naming::LABEL_BINDING_VERSION.into(),
        SANDBOX_BINDING_VERSION.into(),
    );
    if let Options::Thread {
        swarm: Some(meta), ..
    } = scope
    {
        child
            .labels_mut()
            .insert(LABEL_SWARM_ID.into(), meta.swarm_id.clone());
    }
    let annotations = child.metadata.annotations.get_or_insert_with(BTreeMap::new);
    annotations.extend([
        (OWNER.into(), owner.into()),
        (CHANNEL.into(), scope.channel_id().to_owned()),
        (THREAD.into(), scope.scope_key().into_owned()),
        (SESSION.into(), generation.into()),
        (GENERATION.into(), generation.into()),
        (
            CHECKPOINTING.into(),
            if session.checkpointing {
                CHECKPOINTING_ENABLED
            } else {
                CHECKPOINTING_DISABLED
            }
            .into(),
        ),
    ]);
    if let Options::Thread {
        swarm: Some(meta), ..
    } = scope
    {
        annotations.insert(SWARM_ID.into(), meta.swarm_id.clone());
        annotations.insert(SWARM_WORKER.into(), meta.worker.clone());
        if let Some(parent) = &meta.parent_thread_root {
            annotations.insert(SWARM_PARENT_THREAD.into(), parent.clone());
        }
        if let Some(role) = &meta.role {
            annotations.insert(SWARM_ROLE.into(), role.clone());
        }
        if !meta.owned_paths.is_empty() {
            if let Ok(encoded) = serde_json::to_string(&meta.owned_paths) {
                annotations.insert(SWARM_OWNED_PATHS.into(), encoded);
            }
        }
    }
    if let Some(journal) = &fingerprints.journal {
        annotations.insert(JOURNAL_PIN.into(), journal.intent());
    }
    if let Some(key) = session.restore {
        annotations.insert(RESTORE_CHECKPOINT.into(), key.into());
        if let Some(source) = session.restore_source {
            annotations.insert(RESTORE_CHECKPOINT_SOURCE.into(), source.into());
        }
    }
    if let Some(previous) = session.recovered_from {
        annotations.insert(RECOVERED_FROM.into(), previous.into());
    }
    let mut sandbox = DynamicObject::new(&name, &sandbox_resource());
    sandbox.metadata = child.metadata.clone();
    sandbox.data = json!({"spec": {
        "operatingMode": "Running",
        "service": false,
        "podTemplate": {
            "metadata": {"labels": child.metadata.labels, "annotations": child.metadata.annotations},
            "spec": child.spec,
        },
    }});
    Ok(sandbox)
}

/// The Sandbox belongs to this agent, owner, and thread. Recovery cannot fix a
/// mismatch here, so the error does not offer it.
fn verify_identity(
    sandbox: &DynamicObject,
    identity: &naming::AgentIdentity,
    scope: &Options,
    owner: &str,
) -> Result<(), ProviderError> {
    let labels = sandbox.labels();
    let marked = labels.get(naming::LABEL_MANAGED_BY).map(String::as_str)
        == Some(naming::MANAGED_BY)
        && labels
            .get(naming::LABEL_BINDING_VERSION)
            .map(String::as_str)
            == Some(SANDBOX_BINDING_VERSION);
    let scope_key = scope.scope_key();
    let matches = [
        (naming::ANNOTATION_PUBKEY_FULL, identity.pubkey_hex()),
        (OWNER, owner),
        (CHANNEL, scope.channel_id()),
        (THREAD, scope_key.as_ref()),
    ]
    .into_iter()
    .all(|(key, expected)| annotation(sandbox, key) == Some(expected));
    if !marked || !matches {
        return Err(ProviderError::refused(
            ErrorCode::IdentityMismatch,
            "Sandbox belongs to a different agent, owner, or thread",
        ));
    }
    Ok(())
}

/// Launch fingerprints a live Sandbox may carry and still be reused.
struct Fingerprints {
    journal: Option<Journal>,
    /// Every key this version writes, including [`RESTORE_KEY_ENV`].
    current: Fingerprint,
    /// The same launch from a provider that predates [`RESTORE_KEY_ENV`].
    /// Accepted only on reuse, so Sandboxes created before this version keep
    /// working while desktop versions are mixed; never written.
    legacy: Fingerprint,
}

impl Fingerprints {
    #[cfg(test)]
    fn new(cfg: &ProviderConfig, env: &BTreeMap<String, String>) -> Self {
        Self::for_launch(cfg, env, None)
    }

    fn for_launch(
        cfg: &ProviderConfig,
        env: &BTreeMap<String, String>,
        journal: Option<Journal>,
    ) -> Self {
        // Coder delegation is bound to the first Pod's immutable Secret.
        // A follow-up on a worker thread or a pre-upgrade parent can reuse
        // that Pod without changing its role or granting it a new key.
        let keys = env
            .keys()
            .filter(|name| {
                !matches!(
                    name.as_str(),
                    "BUZZ_CODER_MANAGER"
                        | "BUZZ_CODER_CONNECTOR_HELP"
                        | "BUZZ_CODER_CONNECTOR_ACCESS"
                        | "BUZZ_CODER_SECRET"
                        | "BUZZ_CODER_PARENT"
                        | "BUZZ_CODER_VERIFY"
                )
            })
            .cloned();
        let mut template = pod::intent_template(cfg, keys);
        template.job_journal = journal.as_ref().map(Journal::intent);
        if journal.is_some() {
            // Jobs never mount the reader. Enrolling an interactive session
            // must not invalidate a running job on the same account.
            template.pod_options.brain_reader_accounts.clear();
        }
        let current = template.fingerprint();
        let legacy = if journal.is_some() {
            current.clone()
        } else {
            template.env_keys.retain(|key| key != RESTORE_KEY_ENV);
            template.fingerprint()
        };
        Self {
            journal,
            current,
            legacy,
        }
    }

    fn accepts(&self, sandbox: &DynamicObject) -> bool {
        let recorded = annotation(sandbox, naming::ANNOTATION_CREATE_INTENT);
        recorded == Some(self.current.as_str()) || recorded == Some(self.legacy.as_str())
    }
}

/// The Sandbox is a live session this deploy may reuse. Every refusal names the
/// lifecycle state so the desktop can offer the right explicit action.
fn verify_live(sandbox: &DynamicObject, fingerprints: &Fingerprints) -> Result<(), ProviderError> {
    let refused = |code, message: &str| Err(ProviderError::refused(code, message));
    if sandbox.metadata.deletion_timestamp.is_some() {
        return refused(
            ErrorCode::SessionDeleting,
            "Sandbox is being deleted; retry once it is gone",
        );
    }
    match Lifecycle::of(sandbox) {
        Lifecycle::Ended => {
            // The reason comes from the cluster; only a known spelling is
            // repeated to the user.
            let message = match annotation(sandbox, ENDED_REASON).and_then(EndedReason::parse) {
                Some(reason) => format!(
                    "Sandbox session ended ({}); explicit recovery is required",
                    reason.as_str()
                ),
                None => "Sandbox session ended; explicit recovery is required".into(),
            };
            return refused(ErrorCode::SessionEnded, &message);
        }
        Lifecycle::Ending => {
            return refused(
                ErrorCode::SessionEnding,
                "Sandbox session is ending; recover it explicitly once it has ended",
            )
        }
        Lifecycle::Unrecognized => {
            return refused(
                ErrorCode::LifecycleUnknown,
                "Sandbox has a lifecycle this provider does not know; update Buzz",
            )
        }
        Lifecycle::Live => {}
    }
    if OperatingMode::of(sandbox) != OperatingMode::Running {
        return refused(
            ErrorCode::SessionNotRunning,
            "Sandbox is not an active managed session; explicit recovery is required",
        );
    }
    if !fingerprints.accepts(sandbox) {
        return Err(config_differs());
    }
    Ok(())
}

fn config_differs() -> ProviderError {
    ProviderError::refused(
        ErrorCode::ConfigDiffers,
        "Sandbox launch configuration differs; end the session, then explicit recovery is required",
    )
}

/// Per-deploy handles and invariants.
struct Session<'a> {
    sandboxes: Api<DynamicObject>,
    pods: Api<Pod>,
    secrets: Api<Secret>,
    name: String,
    identity: &'a naming::AgentIdentity,
    scope: &'a Options,
    owner: &'a str,
    fingerprints: Fingerprints,
}

impl<'a> Session<'a> {
    fn new(
        client: Client,
        namespace: &str,
        identity: &'a naming::AgentIdentity,
        scope: &'a Options,
        owner: &'a str,
        fingerprints: Fingerprints,
    ) -> Self {
        Self {
            sandboxes: api(client.clone(), namespace),
            pods: Api::namespaced(client.clone(), namespace),
            secrets: Api::namespaced(client, namespace),
            name: scope.name(identity),
            identity,
            scope,
            owner,
            fingerprints,
        }
    }
}

/// Reuses a running, identically scoped Sandbox. Ended, replaced, or lost
/// sessions are never redeployed implicitly: only `scope.recovery` replaces a
/// tombstone. Namespace creation remains Terraform's concern.
#[cfg(test)]
pub async fn deploy(
    client: Client,
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    scope: &Options,
    owner: &str,
    env: BTreeMap<String, String>,
) -> Result<String, ProviderError> {
    deploy_gated(
        client,
        identity,
        cfg,
        scope,
        owner,
        env,
        Admission::default(),
    )
    .await
    .map(|deployed| deployed.name)
}

pub(crate) struct Admission<'a, 'b, O: crate::provider::BindObserver = crate::provider::NoObserver>
{
    pub gate: Option<&'a crate::provider::CredentialGate>,
    pub observer: Option<&'b mut O>,
    pub journal: Option<Journal>,
}

impl Default for Admission<'_, '_, crate::provider::NoObserver> {
    fn default() -> Self {
        Self {
            gate: None,
            observer: None,
            journal: None,
        }
    }
}

/// Identity of the bound Sandbox generation returned directly by [`deploy_gated`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployedSandbox {
    pub name: String,
    pub generation: String,
    pub pod_uid: String,
}

/// [`deploy`], running `gate` at the credential admission of the generation
/// it binds and returning the exact bound Sandbox generation and Pod UID.
pub(crate) async fn deploy_gated<O: crate::provider::BindObserver>(
    client: Client,
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    scope: &Options,
    owner: &str,
    mut env: BTreeMap<String, String>,
    Admission {
        gate,
        observer,
        journal,
    }: Admission<'_, '_, O>,
) -> Result<DeployedSandbox, ProviderError> {
    if cfg.pod_options.active_deadline_seconds.is_none() {
        return Err("Sandbox requires pod_options.active_deadline_seconds".into());
    }
    if cfg.pod_options.staging_test_profile.is_some() {
        if journal.is_some() {
            return Err("staging_test_profile cannot be used with controller job journals".into());
        }
        if matches!(scope, Options::Thread { swarm: Some(_), .. }) {
            return Err("staging_test_profile cannot be used for swarm workers".into());
        }
        if scope.recovery().is_some() {
            return Err(ProviderError::refused(
                ErrorCode::ConfigDiffers,
                "staging_test_profile requires a fresh isolated session and cannot recover an ended Sandbox",
            ));
        }
        if let Some(forbidden) = env
            .keys()
            .find(|key| crate::staging_test::is_forbidden_staging_test_env_key(key))
        {
            return Err(format!(
                "staging_test_profile refuses credential, profile, checkpoint, or TLS-override env var {forbidden}"
            )
            .into());
        }
    }
    let checkpointing = apply_session_env(scope, &mut env)?;
    if cfg.pod_options.staging_test_profile.is_some() && checkpointing {
        return Err(
            "staging_test_profile requires BUZZ_SANDBOX_CHECKPOINT=disabled and no checkpoint storage"
                .into(),
        );
    }
    let fingerprints = Fingerprints::for_launch(cfg, &env, journal);
    let session = Session::new(client, &cfg.namespace, identity, scope, owner, fingerprints);
    let mut existing = session
        .sandboxes
        .get_opt(&session.name)
        .await
        .map_err(|e| format!("read Sandbox: {e}"))?;
    if existing.is_none() {
        if let Some(tombstone) = recovery_journal::load(&session).await? {
            if scope.recovery().is_none() {
                return Err(ProviderError::refused(
                    ErrorCode::RecoveryInterrupted,
                    "Sandbox recovery was interrupted; explicit recovery is required",
                ));
            }
            existing = Some(tombstone);
        }
    }
    if cfg.pod_options.staging_test_profile.is_some() && existing.is_some() {
        return Err(ProviderError::refused(
            ErrorCode::ConfigDiffers,
            "staging_test_profile requires a fresh isolated thread with no existing Sandbox",
        ));
    }
    let sandbox = match (existing, scope.recovery()) {
        (Some(tombstone), Some(recovery)) => {
            recover(&session, cfg, tombstone, recovery, checkpointing).await?
        }
        (Some(existing), None) => existing,
        (
            None,
            Some(Recovery {
                mode: RecoveryMode::Checkpoint,
                ..
            }),
        ) => {
            return Err(ProviderError::refused(
                ErrorCode::NoEndedSession,
                "no ended session exists for this thread to recover; start fresh instead",
            ))
        }
        (None, _) => create_new(&session, cfg, checkpointing).await?,
    };
    verify_identity(&sandbox, identity, scope, owner)?;
    verify_live(&sandbox, &session.fingerprints)?;
    if let Some(observer) = observer {
        if annotation(&sandbox, INITIAL_POD).is_none() {
            observer.record(&sandbox).await?;
        }
    }
    let previous = annotation(&sandbox, RECOVERED_FROM).map(str::to_string);
    let result = bind(&session, cfg, sandbox, env, gate).await;
    if result.is_ok() {
        if let Some(previous) = previous {
            recovery_journal::clear(&session, &previous).await;
        }
    }
    result
}

/// Opt-out for launches that knowingly run without a stop checkpoint.
const CHECKPOINT_OPT_OUT: &str = "BUZZ_SANDBOX_CHECKPOINT";

/// Status reason and code only: an apiserver message can echo object data,
/// and these calls handle the launch Secret.
fn api_failure(error: &kube::Error) -> String {
    match error {
        kube::Error::Api(status) => format!("{} ({})", status.reason, status.code),
        other => other.to_string(),
    }
}

/// Thread-session env shared by every deploy. Returns whether
/// checkpoint-on-stop is configured. The workspace is an `emptyDir` on a
/// `restartPolicy: Never` Pod, so the stop checkpoint is the only copy that
/// outlives the process; refuse to launch without its storage unless the
/// caller opts out explicitly.
fn apply_session_env(scope: &Options, env: &mut BTreeMap<String, String>) -> Result<bool, String> {
    let opted_out = env.get(CHECKPOINT_OPT_OUT).map(String::as_str) == Some("disabled");
    // A blank value is as unusable as a missing one: the save would fail at stop.
    let configured = |key: &str| env.get(key).is_some_and(|value| !value.trim().is_empty());
    let checkpointing =
        !opted_out && configured("BUZZ_CHECKPOINT_BUCKET") && configured("BUZZ_CHECKPOINT_PREFIX");
    if !opted_out && !checkpointing {
        return Err(format!(
            "Sandbox requires BUZZ_CHECKPOINT_BUCKET and BUZZ_CHECKPOINT_PREFIX in the agent \
             environment, or {CHECKPOINT_OPT_OUT}=disabled to launch without a stop checkpoint"
        ));
    }
    env.insert("BUZZ_ACP_ACTIVITY_LOG".into(), "true".into());
    env.insert("BUZZ_ACP_RESPOND_TO".into(), "owner".into());
    env.insert("BUZZ_ACP_ALLOWED_RESPOND_TO".into(), "owner".into());
    env.insert(
        "BUZZ_ACP_BOUND_SESSION".into(),
        match scope {
            Options::Thread {
                channel_id,
                thread_root,
                ..
            } => json!({"channel_id": channel_id, "thread_root": thread_root}),
            Options::DirectMessage { dm_channel_id, .. } => json!({"dm_channel_id": dm_channel_id}),
        }
        .to_string(),
    );
    env.insert("BUZZ_ACP_SESSION_POLICY".into(), "thread".into());
    env.insert(
        "BUZZ_ACP_SUBSCRIBE".into(),
        match scope {
            Options::Thread { .. } => "mentions",
            Options::DirectMessage { .. } => "all",
        }
        .into(),
    );
    env.insert("BUZZ_ACP_CHANNELS".into(), scope.channel_id().to_owned());
    env.insert("BUZZ_ACP_HEARTBEAT_INTERVAL".into(), "0".into());
    if checkpointing {
        env.insert("BUZZ_ACP_CHECKPOINT_ON_STOP".into(), "true".into());
    }
    // Include the binding keys in the fingerprint without hashing their
    // values; both are filled in from the Sandbox when the Secret is written.
    env.insert("BUZZ_SANDBOX_INITIAL_POD_UID".into(), String::new());
    env.insert(RESTORE_KEY_ENV.into(), String::new());
    Ok(checkpointing)
}

async fn create_new(
    session: &Session<'_>,
    cfg: &ProviderConfig,
    checkpointing: bool,
) -> Result<DynamicObject, ProviderError> {
    let identity = session.identity;
    if session
        .pods
        .get_opt(&session.name)
        .await
        .map_err(|e| format!("check Pod collision: {e}"))?
        .is_some()
        || !session
            .pods
            .list(&ListParams::default().labels(&identity.selector()))
            .await
            .map_err(|e| format!("check existing agent consumers: {e}"))?
            .items
            .iter()
            .all(|pod| {
                pod.labels()
                    .get(naming::LABEL_BINDING_VERSION)
                    .map(String::as_str)
                    == Some(SANDBOX_BINDING_VERSION)
                    && pod.annotations().get(OWNER).map(String::as_str) == Some(session.owner)
                    && pod.owner_references().iter().any(|r| {
                        r.api_version == "agents.x-k8s.io/v1beta1"
                            && r.kind == "Sandbox"
                            && r.controller == Some(true)
                    })
            })
    {
        return Err(ProviderError::refused(
            ErrorCode::AgentPodExists,
            "agent already has a Pod; stop and recover it explicitly before using Sandbox",
        ));
    }
    let generation = uuid::Uuid::new_v4().simple().to_string();
    let new = NewSession {
        generation: &generation,
        checkpointing,
        restore: None,
        restore_source: None,
        recovered_from: None,
    };
    let desired = build(
        identity,
        cfg,
        session.scope,
        session.owner,
        &new,
        &session.fingerprints,
    )?;
    match session
        .sandboxes
        .create(&PostParams::default(), &desired)
        .await
    {
        Ok(created) => Ok(created),
        Err(e) if reason_is(&e, "AlreadyExists") => session
            .sandboxes
            .get(&session.name)
            .await
            .map_err(|e| format!("read concurrent Sandbox: {e}").into()),
        Err(e) => Err(format!(
            "create Sandbox (install the Agent Sandbox v1beta1 CRD/controller first): {e}"
        )
        .into()),
    }
}

/// Replace an Ended tombstone, or finish binding its journaled replacement.
/// A live workspace is never discarded.
async fn recover(
    session: &Session<'_>,
    cfg: &ProviderConfig,
    tombstone: DynamicObject,
    recovery: Recovery,
    checkpointing: bool,
) -> Result<DynamicObject, ProviderError> {
    verify_identity(&tombstone, session.identity, session.scope, session.owner)?;
    let check_journal = |previous: &DynamicObject| {
        if let Some(pin) = annotation(previous, JOURNAL_PIN) {
            Journal::check_previous(pin, session.fingerprints.journal.as_ref())?;
        }
        Ok::<(), ProviderError>(())
    };
    if Lifecycle::of(&tombstone) == Lifecycle::Live {
        if let Some(previous) = annotation(&tombstone, RECOVERED_FROM).map(str::to_string) {
            if let Some(recorded) = recovery_journal::load(session)
                .await?
                .filter(|recorded| annotation(recorded, GENERATION) == Some(&previous))
            {
                // Creation already succeeded. Deploy still validates the live
                // session and binds its original Pod before clearing the journal.
                check_journal(&recorded)?;
                let restore = match recovery.mode {
                    RecoveryMode::Fresh => None,
                    RecoveryMode::Checkpoint => annotation(&recorded, CHECKPOINT),
                };
                return same_recovery(tombstone, &previous, restore);
            }
        }
    }
    let refused = |code, message: &str| Err(ProviderError::refused(code, message));
    if tombstone.metadata.deletion_timestamp.is_some() {
        return refused(
            ErrorCode::SessionDeleting,
            "Sandbox is being deleted; retry once it is gone",
        );
    }
    match Lifecycle::of(&tombstone) {
        Lifecycle::Ended if OperatingMode::of(&tombstone) == OperatingMode::Suspended => {}
        Lifecycle::Ending => {
            return refused(
                ErrorCode::SessionEnding,
                "Sandbox session is still ending; recover it once it has ended",
            )
        }
        Lifecycle::Unrecognized => {
            return refused(
                ErrorCode::LifecycleUnknown,
                "Sandbox has a lifecycle this provider does not know; update Buzz",
            )
        }
        Lifecycle::Ended | Lifecycle::Live => {
            return refused(
                ErrorCode::SessionActive,
                "recovery requires an ended session; this Sandbox is still active, so end it first",
            )
        }
    }
    if let Some(before) = recovery.ended_before {
        // A tombstone without a readable end time is not provably older.
        let ended = annotation(&tombstone, ENDED_AT)
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp());
        if !ended.is_some_and(|ended| ended < before) {
            return refused(
                ErrorCode::SessionEnded,
                "this session ended after the mention that requested its recovery; send a new mention to recover it",
            );
        }
    }
    if recovery.unless_stopped
        && annotation(&tombstone, ENDED_REASON)
            .and_then(EndedReason::parse)
            .is_none_or(|reason| reason == EndedReason::Stopped)
    {
        return refused(
            ErrorCode::SessionEnded,
            "this session was stopped; only its owner can recover it",
        );
    }
    // A tombstone and its persisted recovery copy both pin the original
    // volume. Never accept a new PVC UID for the same attempt, even if the
    // manager has rediscovered the claim by name.
    check_journal(&tombstone)?;
    if cfg.pod_options.staging_test_profile.is_some() {
        return Err(ProviderError::refused(
            ErrorCode::ConfigDiffers,
            "staging_test_profile requires a fresh isolated session and cannot recover an ended Sandbox",
        ));
    }
    let previous = annotation(&tombstone, GENERATION)
        .ok_or("ended Sandbox has no generation")?
        .to_string();
    let restore = match recovery.mode {
        RecoveryMode::Fresh => None,
        RecoveryMode::Checkpoint => {
            if tombstone
                .labels()
                .contains_key(crate::staging_test::STAGING_TEST_PROFILE_LABEL)
            {
                return Err(ProviderError::refused(
                    ErrorCode::NoCheckpoint,
                    "staging-test sessions never produce checkpoints for standard session recovery",
                ));
            }
            Some(
                annotation(&tombstone, CHECKPOINT)
                    .filter(|key| is_checkpoint_key(key))
                    .ok_or_else(|| {
                        ProviderError::refused(
                            ErrorCode::NoCheckpoint,
                            "this session has no verified checkpoint; start fresh instead",
                        )
                    })?
                    .to_string(),
            )
        }
    };
    // Persist the recovery pointer before deleting its only durable source.
    // A retry can resume even if deletion succeeds and creation never runs.
    recovery_journal::preserve(session, &tombstone).await?;
    let uid = tombstone.metadata.uid.clone();
    let preconditions = Preconditions {
        uid: uid.clone(),
        resource_version: tombstone.metadata.resource_version.clone(),
    };
    match session
        .sandboxes
        .delete(
            &session.name,
            &DeleteParams {
                preconditions: Some(preconditions),
                ..Default::default()
            },
        )
        .await
    {
        Ok(_) => {}
        Err(e) if reason_is(&e, "NotFound") => {}
        Err(e) if reason_is(&e, "Conflict") => {
            return Err("Sandbox changed during recovery; retry".into())
        }
        Err(e) => return Err(format!("delete ended Sandbox: {e}").into()),
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(RECOVERY_DELETE_WAIT_SECS);
    let still_deleting = || {
        refused(
            ErrorCode::SessionDeleting,
            "the ended Sandbox is still being deleted; retry recovery",
        )
    };
    loop {
        match session
            .sandboxes
            .get_opt(&session.name)
            .await
            .map_err(|e| format!("observe ended Sandbox deletion: {e}"))?
        {
            Some(current) if current.metadata.uid == uid => {
                if tokio::time::Instant::now() >= deadline {
                    return still_deleting();
                }
                crate::watch::object_changed(
                    &session.sandboxes,
                    &session.name,
                    Observation::Present(current.metadata.resource_version.as_deref()),
                    deadline,
                    Duration::from_secs(1),
                )
                .await;
            }
            // A concurrent recovery of the same tombstone already won.
            Some(current) => return same_recovery(current, &previous, restore.as_deref()),
            None => {
                // Background garbage collection can leave the old Pod after
                // its Sandbox disappears. Do not race it with a new owner.
                let child = session
                    .pods
                    .get_opt(&session.name)
                    .await
                    .map_err(|e| format!("observe ended Sandbox Pod deletion: {e}"))?;
                match child {
                    None => break,
                    Some(child) if owned_pod(&child, &tombstone) => {
                        if tokio::time::Instant::now() >= deadline {
                            return still_deleting();
                        }
                        crate::watch::object_changed(
                            &session.pods,
                            &session.name,
                            Observation::Present(child.metadata.resource_version.as_deref()),
                            deadline,
                            Duration::from_secs(1),
                        )
                        .await;
                    }
                    Some(_) => {
                        return refused(
                            ErrorCode::ForeignPod,
                            "a foreign Pod occupies the recovered Sandbox name; the recovery journal is kept for operator cleanup",
                        )
                    }
                }
            }
        }
    }
    let generation = uuid::Uuid::new_v4().simple().to_string();
    let restore_source = restore
        .as_ref()
        .and_then(|_| annotation(&tombstone, CHECKPOINT_SOURCE));
    let new = NewSession {
        generation: &generation,
        checkpointing,
        restore: restore.as_deref(),
        restore_source,
        recovered_from: Some(&previous),
    };
    // A usage-limit continuation or an owner follow-up carries the thread
    // scope alone. Retain worker lineage across a replacement Pod so that
    // recovery cannot promote a worker into a new delegating parent.
    let recovered_scope = match (session.scope, annotation(&tombstone, SWARM_ID)) {
        (
            Options::Thread {
                channel_id,
                thread_root,
                swarm: None,
                ..
            },
            Some(id),
        ) => Some(Options::Thread {
            channel_id: channel_id.clone(),
            thread_root: thread_root.clone(),
            recovery: None,
            swarm: Some(SwarmMeta {
                swarm_id: id.to_owned(),
                worker: annotation(&tombstone, SWARM_WORKER)
                    .ok_or("missing swarm worker")?
                    .to_owned(),
                parent_thread_root: annotation(&tombstone, SWARM_PARENT_THREAD).map(str::to_owned),
                role: annotation(&tombstone, SWARM_ROLE).map(str::to_owned),
                owned_paths: annotation(&tombstone, SWARM_OWNED_PATHS)
                    .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                    .unwrap_or_default(),
            }),
        }),
        _ => None,
    };
    let desired = build(
        session.identity,
        cfg,
        recovered_scope.as_ref().unwrap_or(session.scope),
        session.owner,
        &new,
        &session.fingerprints,
    )?;
    match session
        .sandboxes
        .create(&PostParams::default(), &desired)
        .await
    {
        Ok(created) => Ok(created),
        Err(e) if reason_is(&e, "AlreadyExists") => {
            let current = session
                .sandboxes
                .get(&session.name)
                .await
                .map_err(|e| format!("read concurrent Sandbox: {e}"))?;
            same_recovery(current, &previous, restore.as_deref())
        }
        Err(e) => Err(format!("create recovered Sandbox: {e}").into()),
    }
}

/// A replacement created by a recovery of `previous` is reused only for the
/// same request. Binding it for the other mode would then clear the journal:
/// a checkpoint request would bind an empty workspace and delete the last
/// record of its key.
fn same_recovery(
    replacement: DynamicObject,
    previous: &str,
    restore: Option<&str>,
) -> Result<DynamicObject, ProviderError> {
    if annotation(&replacement, RECOVERED_FROM) != Some(previous) {
        return Err(ProviderError::refused(
            ErrorCode::SessionReplaced,
            "another session replaced the ended Sandbox during recovery",
        ));
    }
    let underway = annotation(&replacement, RESTORE_CHECKPOINT);
    if underway != restore {
        let mode = if underway.is_some() {
            "checkpoint"
        } else {
            "fresh"
        };
        return Err(ProviderError::refused(
            ErrorCode::RecoveryModeConflict,
            format!("a {mode} recovery of this session is already in progress; end it first"),
        ));
    }
    Ok(replacement)
}

/// The reaper ends a never-started binding once its Pod is
/// [`BIND_TIMEOUT_SECS`] old, by a CAS on the Sandbox that a Secret write does
/// not bump. A deploy stops resuming early enough to write the Secret and see
/// the container start before then.
fn resume_window_closed(pod: &Pod, now: DateTime<Utc>) -> bool {
    let window = BIND_TIMEOUT_SECS - DEPLOY_DEADLINE_SECS as i64 - CLOCK_SKEW_SECS;
    pod.metadata
        .creation_timestamp
        .as_ref()
        .is_some_and(|created| now - created.0 >= chrono::Duration::seconds(window))
}

fn container_started(pod: &Pod) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|containers| containers.iter().find(|c| c.name == "agent"))
        .is_some_and(|c| {
            c.restart_count > 0
                || c.last_state
                    .as_ref()
                    .is_some_and(|s| s.terminated.is_some() || s.running.is_some())
                || c.state
                    .as_ref()
                    .is_some_and(|s| s.terminated.is_some() || s.running.is_some())
        })
}

/// Why the controller has not created the Sandbox's Pod, from its `Ready`
/// condition. A quota refusal is the usual cause: say which limit is full.
fn pod_not_created(sandbox: &DynamicObject) -> String {
    let message = sandbox.data["status"]["conditions"]
        .as_array()
        .and_then(|conditions| {
            conditions
                .iter()
                .find(|c| c["type"] == "Ready" && c["status"] != "True")
        })
        .and_then(|ready| ready["message"].as_str())
        .unwrap_or_default();
    if message.contains("exceeded quota: primary-sessions") {
        "All of your agent sessions are in use. End an idle session, or wait for one to finish, then retry".into()
    } else if let Some(quota) = message
        .split("exceeded quota: ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
    {
        format!("Your agent namespace quota `{quota}` is full. End an idle session, or wait for one to finish, then retry")
    } else {
        "Sandbox controller has not created its Pod; inspect the Sandbox and retry".into()
    }
}

/// The first write consumes the environment. Retries reuse the same Secret
/// after the loop verifies that the original Pod still owns this binding.
enum LaunchCredentials {
    Pending(BTreeMap<String, String>),
    Bound(Box<Secret>),
}

impl LaunchCredentials {
    fn into_secret(self, build: impl FnOnce(BTreeMap<String, String>) -> Secret) -> Box<Secret> {
        match self {
            Self::Pending(env) => Box::new(build(env)),
            Self::Bound(secret) => secret,
        }
    }
}

/// Bind credentials to the Sandbox's first Pod and wait for it to start.
///
/// Resumable: a session bound to its first Pod whose Secret is missing and
/// whose container never started is completed by whichever deploy observes
/// it, with the Sandbox's own generation and an ownerRef to that Pod.
async fn bind(
    session: &Session<'_>,
    cfg: &ProviderConfig,
    mut sandbox: DynamicObject,
    env: BTreeMap<String, String>,
    gate: Option<&crate::provider::CredentialGate>,
) -> Result<DeployedSandbox, ProviderError> {
    let identity = session.identity;
    let name = &session.name;
    let generation = annotation(&sandbox, GENERATION)
        .ok_or("Sandbox generation is missing")?
        .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(DEPLOY_DEADLINE_SECS);
    let expected_relay = env.get("BUZZ_RELAY_URL").cloned();
    let expected_job_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(key, _)| key.starts_with(JOB_EVENT_PREFIX))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut credentials = LaunchCredentials::Pending(env);
    let mut expected_pod: Option<Pod> = None;
    loop {
        let expired = tokio::time::Instant::now() >= deadline;
        let Some(child) = session
            .pods
            .get_opt(name)
            .await
            .map_err(|e| format!("read Sandbox Pod: {e}"))?
        else {
            if annotation(&sandbox, INITIAL_POD).is_some() {
                return Err(ProviderError::refused(
                    ErrorCode::PodLost,
                    "Sandbox lost its original Pod; explicit recovery is required",
                ));
            }
            if !expired && startup::wait_for_creation(&session.pods, name, deadline).await? {
                // Re-read before binding so the usual ownership and journal checks apply.
                continue;
            }
            // The controller records why it could not create the Pod.
            let current = session.sandboxes.get_opt(name).await.ok().flatten();
            return Err(pod_not_created(current.as_ref().unwrap_or(&sandbox)).into());
        };
        if !owned_pod(&child, &sandbox) {
            return Err(ProviderError::refused(
                ErrorCode::ForeignPod,
                "Pod is not owned by this Sandbox",
            ));
        }
        if session.fingerprints.journal.is_some() {
            let expected = match expected_pod.as_ref() {
                Some(expected) => expected,
                None => expected_pod.insert(session_pod(
                    identity,
                    cfg,
                    &generation,
                    &session.fingerprints,
                )?),
            };
            crate::job_journal::verify(child.spec.as_ref(), expected.spec.as_ref())?;
        }
        let uid = child.metadata.uid.as_deref().ok_or("Pod UID is missing")?;
        if child.metadata.deletion_timestamp.is_some()
            || child
                .status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .is_some_and(|p| matches!(p, "Failed" | "Succeeded"))
        {
            return Err(ProviderError::refused(
                ErrorCode::PodEnded,
                "Sandbox session ended; explicit recovery is required",
            ));
        }
        let Some(initial_uid) = annotation(&sandbox, INITIAL_POD) else {
            // resourceVersion makes this an atomic first-Pod binding. A
            // concurrent deploy must retry and observe the winner's binding.
            sandbox
                .annotations_mut()
                .insert(INITIAL_POD.into(), uid.into());
            match session
                .sandboxes
                .replace(name, &PostParams::default(), &sandbox)
                .await
            {
                Ok(bound) => {
                    sandbox = bound;
                }
                Err(e) if reason_is(&e, "Conflict") => {
                    sandbox = refresh(session, &generation).await?;
                    if expired {
                        return Err(
                            "Sandbox kept changing during credential binding; retry deploy".into(),
                        );
                    }
                }
                Err(e) => return Err(format!("bind Sandbox to its first Pod: {e}").into()),
            }
            continue;
        };
        if uid != initial_uid {
            return Err(ProviderError::refused(
                ErrorCode::PodReplaced,
                "Sandbox Pod was replaced; credentials remain bound to the original session, explicit recovery is required",
            ));
        }
        let secret_name = identity.secret_name(&generation);
        let secret =
            session.secrets.get_opt(&secret_name).await.map_err(|e| {
                format!("could not check Sandbox launch Secret: {}", api_failure(&e))
            })?;
        let sandbox_uid = sandbox
            .metadata
            .uid
            .as_deref()
            .ok_or("Sandbox UID is missing")?;
        if let Some(secret) = secret {
            check_secret_expected(
                &secret,
                identity,
                uid,
                expected_relay.as_deref(),
                &expected_job_env,
            )?;
            if let Some(token) = session
                .fingerprints
                .journal
                .as_ref()
                .and_then(Journal::ingest_token)
            {
                let ingest_name = Journal::ingest_secret_name(&generation);
                let ingest_secret = session
                    .secrets
                    .get_opt(&ingest_name)
                    .await
                    .map_err(|e| {
                        format!("could not check Sandbox ingest Secret: {}", api_failure(&e))
                    })?
                    .ok_or_else(|| {
                        ProviderError::refused(
                            ErrorCode::CredentialsMissing,
                            "Sandbox ingest credentials are missing; explicit recovery is required",
                        )
                    })?;
                Journal::check_ingest_secret(&ingest_secret, identity, sandbox_uid, token)?;
            }
            return startup::wait_for_start(&session.pods, &sandbox, name, uid)
                .await
                .map(|name| DeployedSandbox {
                    name,
                    generation: generation.clone(),
                    pod_uid: uid.to_owned(),
                });
        }
        if container_started(&child) {
            return Err(ProviderError::refused(
                ErrorCode::CredentialsMissing,
                "Sandbox credentials are missing from a started session; explicit recovery is required",
            ));
        }
        if expired {
            return Err(ProviderError::refused(
                ErrorCode::BindingIncomplete,
                "Sandbox credential binding is incomplete; retry deploy",
            ));
        }
        if resume_window_closed(&child, Utc::now()) {
            return Err(ProviderError::refused(
                ErrorCode::BindingExpired,
                "Sandbox credential binding is too old to resume; explicit recovery is required once the session has ended",
            ));
        }
        // Credential admission: this generation's Sandbox already exists, so
        // a revocation that commits after this check finds it and ends it
        // before its container starts.
        if let Some(gate) = gate {
            gate.admit().await?;
        }
        if let Some(token) = session
            .fingerprints
            .journal
            .as_ref()
            .and_then(Journal::ingest_token)
        {
            let ingest_secret = Journal::build_ingest_secret(
                identity,
                &cfg.namespace,
                &generation,
                name,
                sandbox_uid,
                token,
            );
            match session
                .secrets
                .create(&PostParams::default(), &ingest_secret)
                .await
            {
                Ok(_) => {}
                Err(e) if reason_is(&e, "AlreadyExists") => {}
                Err(e) => {
                    return Err(format!(
                        "could not create Sandbox ingest credentials ({}); retry deploy",
                        api_failure(&e)
                    )
                    .into());
                }
            }
        }
        let secret = credentials
            .into_secret(|env| bound_secret(identity, cfg, &sandbox, &generation, name, uid, env));
        match session
            .secrets
            .create(&PostParams::default(), &secret)
            .await
        {
            // Either way, the next pass re-reads and verifies what was stored.
            Ok(_) => {}
            Err(e) if reason_is(&e, "AlreadyExists") => {}
            Err(e) => {
                // The write may have succeeded despite a lost response.
                // Keep the Pod binding so retries verify the same session.
                return Err(format!(
                    "could not create bound Sandbox credentials ({}); retry deploy",
                    api_failure(&e)
                )
                .into());
            }
        }
        credentials = LaunchCredentials::Bound(secret);
    }
}

/// Re-read a Sandbox after a lost CAS and re-check what the binding relies on.
async fn refresh(session: &Session<'_>, generation: &str) -> Result<DynamicObject, ProviderError> {
    let sandbox = session
        .sandboxes
        .get(&session.name)
        .await
        .map_err(|e| format!("refresh Sandbox binding: {e}"))?;
    verify_identity(&sandbox, session.identity, session.scope, session.owner)?;
    verify_live(&sandbox, &session.fingerprints)?;
    if annotation(&sandbox, GENERATION) != Some(generation) {
        return Err(ProviderError::refused(
            ErrorCode::SessionReplaced,
            "Sandbox generation changed; explicit recovery is required",
        ));
    }
    Ok(sandbox)
}

fn bound_secret(
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    sandbox: &DynamicObject,
    generation: &str,
    name: &str,
    uid: &str,
    mut env: BTreeMap<String, String>,
) -> Secret {
    env.insert("BUZZ_MANAGED_AGENT_START_NONCE".into(), generation.into());
    env.insert("BUZZ_SANDBOX_INITIAL_POD_UID".into(), uid.into());
    // The restore key comes from the Sandbox, never from the request, so a
    // resumed binding keeps the recovery its Sandbox was created with.
    env.insert(
        RESTORE_KEY_ENV.into(),
        annotation(sandbox, RESTORE_CHECKPOINT)
            .unwrap_or_default()
            .into(),
    );
    env.insert(
        RESTORE_SOURCE_ENV.into(),
        annotation(sandbox, RESTORE_CHECKPOINT)
            .and(annotation(sandbox, RESTORE_CHECKPOINT_SOURCE))
            .unwrap_or_default()
            .into(),
    );
    // Swarm lineage is copied from the Sandbox annotations post-fingerprint so
    // non-swarm follow-ups on the worker thread keep matching fingerprints.
    if let Some(swarm_id) = annotation(sandbox, SWARM_ID) {
        env.remove("BUZZ_CODER_SECRET");
        env.remove("BUZZ_CODER_MANAGER");
        env.insert(SWARM_ID_ENV.into(), swarm_id.into());
    }
    // An opt-in handoff hint belongs to the parent Pod's immutable
    // delegation grant. Add it after fingerprinting so enabling it cannot
    // make an existing thread look like its owner's settings changed.
    let discovery = env.remove("BUZZ_CODER_CONNECTOR_ACCESS");
    if let Some(help) = env.remove("BUZZ_CODER_CONNECTOR_HELP") {
        if env.contains_key("BUZZ_CODER_MANAGER") && env.contains_key("BUZZ_CODER_SECRET") {
            if discovery.as_deref() == Some("1") && !env.contains_key("BUZZ_JOB_EVENT_SCOPE") {
                env.insert("BUZZ_CODER_CONNECTOR_ACCESS".into(), "1".into());
            }
            let team = env.entry("BUZZ_ACP_TEAM_INSTRUCTIONS".into()).or_default();
            if !team.is_empty() {
                team.push_str("\n\n");
            }
            team.push_str(&help);
        }
    }
    if let Some(worker) = annotation(sandbox, SWARM_WORKER) {
        env.insert(SWARM_WORKER_ENV.into(), worker.into());
    }
    if let Some(parent) = annotation(sandbox, SWARM_PARENT_THREAD) {
        env.insert(SWARM_PARENT_THREAD_ENV.into(), parent.into());
    }
    if let Some(role) = annotation(sandbox, SWARM_ROLE) {
        env.insert(SWARM_ROLE_ENV.into(), role.into());
    }
    if let Some(owned_paths) = annotation(sandbox, SWARM_OWNED_PATHS) {
        env.insert(SWARM_OWNED_PATHS_ENV.into(), owned_paths.into());
    }
    let mut secret = pod::build_secret(identity, &cfg.namespace, generation, env);
    secret.labels_mut().insert(
        naming::LABEL_BINDING_VERSION.into(),
        SANDBOX_BINDING_VERSION.into(),
    );
    secret.metadata.owner_references = Some(vec![OwnerReference {
        api_version: "v1".into(),
        kind: "Pod".into(),
        name: name.into(),
        uid: uid.into(),
        controller: Some(true),
        block_owner_deletion: Some(false),
    }]);
    secret
}

#[cfg(test)]
fn check_secret(
    secret: &Secret,
    identity: &naming::AgentIdentity,
    uid: &str,
    env: &BTreeMap<String, String>,
) -> Result<(), ProviderError> {
    let job_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(key, _)| key.starts_with(JOB_EVENT_PREFIX))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    check_secret_expected(
        secret,
        identity,
        uid,
        env.get("BUZZ_RELAY_URL").map(String::as_str),
        &job_env,
    )
}

fn check_secret_expected(
    secret: &Secret,
    identity: &naming::AgentIdentity,
    uid: &str,
    expected_relay: Option<&str>,
    expected_job_env: &BTreeMap<String, String>,
) -> Result<(), ProviderError> {
    if secret.immutable != Some(true)
        || !secret
            .owner_references()
            .iter()
            .any(|owner| owner.uid == uid && owner.kind == "Pod")
        || secret
            .annotations()
            .get(naming::ANNOTATION_PUBKEY_FULL)
            .map(String::as_str)
            != Some(identity.pubkey_hex())
    {
        return Err(ProviderError::refused(
            ErrorCode::CredentialsMismatch,
            "Sandbox credentials belong to a different Pod or agent",
        ));
    }
    let saved_relay = secret
        .data
        .as_ref()
        .and_then(|data| data.get("BUZZ_RELAY_URL"))
        .map(|value| value.0.as_slice());
    if saved_relay != expected_relay.map(str::as_bytes) {
        return Err(ProviderError::refused(
            ErrorCode::RelayDiffers,
            "Sandbox belongs to a different relay; use a new thread or explicit recovery",
        ));
    }
    // The launch fingerprint covers names only. Compare both ordered maps
    // here so a retry cannot attach to a different job attempt's reporter.
    let saved = secret
        .data
        .iter()
        .flatten()
        .filter(|(key, _)| key.starts_with(JOB_EVENT_PREFIX))
        .map(|(key, value)| (key, value.0.as_slice()));
    let requested = expected_job_env
        .iter()
        .map(|(key, value)| (key, value.as_bytes()));
    if !saved.eq(requested) {
        return Err(config_differs());
    }
    Ok(())
}

/// What `stop` left behind; the `state` of its response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StopState {
    /// Suspended and draining; the reaper writes the tombstone.
    Ending,
    /// Already a tombstone.
    Ended,
    /// No Sandbox exists for this thread.
    Absent,
}

/// Read-and-patch attempts before `stop` gives up on a changing Sandbox.
const STOP_ATTEMPTS: u32 = 5;
/// Base pause after a conflicting `stop` patch; grows per attempt.
const STOP_BACKOFF_MS: u64 = 100;

/// End a (possibly wedged) session: one CAS merge patch sets
/// `lifecycle=ending`, reason `stopped`, and `operatingMode: Suspended`. The
/// controller then deletes the Pod (SIGTERM, so the harness still gets its
/// checkpoint window). The normal stop remains `!shutdown`.
pub async fn stop(
    client: Client,
    identity: &naming::AgentIdentity,
    namespace: &str,
    scope: &Options,
    owner: &str,
) -> Result<(String, StopState), ProviderError> {
    if scope.recovery().is_some() {
        return Err("stop does not accept a recovery mode".into());
    }
    let name = scope.name(identity);
    stop_named(
        client,
        namespace,
        &name,
        owner,
        Some(identity.pubkey_hex()),
        Some(scope),
    )
    .await
}

/// End a managed Sandbox session by name without needing the agent's private
/// key. Verifies Buzz management labels, `owner`, and optional `expected_agent`
/// / `expected_scope` annotations before applying the CAS suspend patch.
pub async fn stop_named(
    client: Client,
    namespace: &str,
    name: &str,
    owner: &str,
    expected_agent: Option<&str>,
    expected_scope: Option<&Options>,
) -> Result<(String, StopState), ProviderError> {
    stop_named_generation(
        client,
        namespace,
        name,
        owner,
        expected_agent,
        expected_scope,
        None,
    )
    .await
}

/// Like [`stop_named`], additionally fencing against stopping a replacement
/// Sandbox from a newer generation when `expected_generation` is `Some`.
///
/// If the live Sandbox carries a different `sandbox.voltage.cloud/generation`
/// annotation, returns `Ok((name, StopState::Ended))` without modifying it so a
/// delayed retry never suspends a recovered same-name worker.
pub async fn stop_named_generation(
    client: Client,
    namespace: &str,
    name: &str,
    owner: &str,
    expected_agent: Option<&str>,
    expected_scope: Option<&Options>,
    expected_generation: Option<&str>,
) -> Result<(String, StopState), ProviderError> {
    let sandboxes = api(client, namespace);
    for attempt in 1..=STOP_ATTEMPTS {
        let Some(sandbox) = sandboxes
            .get_opt(name)
            .await
            .map_err(|e| format!("read Sandbox: {e}"))?
        else {
            return Ok((name.to_owned(), StopState::Absent));
        };
        let labels = sandbox.labels();
        let marked = labels.get(naming::LABEL_MANAGED_BY).map(String::as_str)
            == Some(naming::MANAGED_BY)
            && labels
                .get(naming::LABEL_BINDING_VERSION)
                .map(String::as_str)
                == Some(SANDBOX_BINDING_VERSION);
        let owner_ok = annotation(&sandbox, OWNER) == Some(owner);
        let agent_ok = expected_agent.is_none_or(|agent| {
            annotation(&sandbox, naming::ANNOTATION_PUBKEY_FULL) == Some(agent)
        });
        let scope_ok = expected_scope.is_none_or(|scope| {
            let scope_key = scope.scope_key();
            annotation(&sandbox, CHANNEL) == Some(scope.channel_id())
                && annotation(&sandbox, THREAD) == Some(scope_key.as_ref())
        });
        if !marked || !owner_ok || !agent_ok || !scope_ok {
            return Err(ProviderError::refused(
                ErrorCode::IdentityMismatch,
                "Sandbox belongs to a different agent, owner, or thread",
            ));
        }
        if let Some(expected_gen) = expected_generation {
            if annotation(&sandbox, GENERATION) != Some(expected_gen) {
                return Ok((name.to_owned(), StopState::Ended));
            }
        }
        match Lifecycle::of(&sandbox) {
            Lifecycle::Ended => return Ok((name.to_owned(), StopState::Ended)),
            Lifecycle::Ending => return Ok((name.to_owned(), StopState::Ending)),
            // Never overwrite a record this version does not understand.
            Lifecycle::Unrecognized => {
                return Err(ProviderError::refused(
                    ErrorCode::LifecycleUnknown,
                    "Sandbox has a lifecycle this provider does not know; update Buzz",
                ))
            }
            Lifecycle::Live => {}
        }
        let patch = json!({
            "metadata": {
                "resourceVersion": sandbox.metadata.resource_version,
                "annotations": {
                    (LIFECYCLE): LIFECYCLE_ENDING,
                    (ENDED_REASON): EndedReason::Stopped.as_str(),
                },
            },
            "spec": {"operatingMode": "Suspended"},
        });
        match sandboxes
            .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => return Ok((name.to_owned(), StopState::Ending)),
            Err(e) if reason_is(&e, "Conflict") => {
                if attempt < STOP_ATTEMPTS {
                    // Jittered, so concurrent writers stop colliding.
                    let jitter = rand::rng().random_range(0..=STOP_BACKOFF_MS);
                    let pause = STOP_BACKOFF_MS * u64::from(attempt) + jitter;
                    tokio::time::sleep(Duration::from_millis(pause)).await;
                }
            }
            Err(e) => return Err(format!("stop Sandbox: {e}").into()),
        }
    }
    Err("Sandbox kept changing while stopping; retry".into())
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
