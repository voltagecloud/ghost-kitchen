//! Manager-side binding of controller-signed NIP-JE job grants.
//!
//! Only a developer's configured `job_controller_pubkey` (strictly distinct
//! from the human chat owner and agent keys) may register a job binding via
//! `Op::JobBind`. Ordinary launches without a binding stay unchanged.
//!
//! When a bound thread launches (via `Work::Provider` or `Work::Start`), the
//! manager injects the verified `BUZZ_JOB_EVENT_*` settings into
//! `Target::Managed.env` and enables `pod_options.tool_isolation = true` with
//! `enable_subagents = false` per launch—working uniformly across direct,
//! Claude, Codex, and Gemini routed subscriptions. The Sandbox Pod backs
//! `/run/buzz-job` with a provider-only in-memory `emptyDir` instead of a
//! per-attempt PVC or seed Pod.

use std::collections::BTreeMap;

use buzz_backend_kubernetes::provider::Target;
use buzz_backend_kubernetes::wire::Request;
use buzz_sdk::isolation::JOB_JOURNAL_SOCKET;
use buzz_sdk::job_events::{ScopeGrant, ScopeIds, MAX_GRANT_LIFETIME_SECS};
use k8s_openapi::api::core::v1::Secret;
use kube::api::{DeleteParams, ListParams, PostParams, Preconditions};
use kube::{Api, Client};
use nostr::{EventId, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::manager::{Developer, Manager};

pub(crate) const BINDING_LABEL: &str = "buzz.voltage.cloud/job-binding";
pub(crate) const EXPIRES_LABEL: &str = "buzz.voltage.cloud/job-expires-at";
pub(crate) const WORKFLOW_DRAFT_REPLAY_LABEL: &str = "buzz.voltage.cloud/workflow-draft-replay";
pub(crate) const WORKFLOW_DRAFT_EXPIRES_LABEL: &str =
    "buzz.voltage.cloud/workflow-draft-expires-at";
const DATA_KEY: &str = "binding.json";
const JOURNAL_SOCKET: &str = JOB_JOURNAL_SOCKET;
/// Grace window after grant expiry before reaping an unused job-binding Secret.
const REAP_GRACE_SECS: u64 = 15 * 60;

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

const MAX_REPOSITORY_BYTES: usize = 256;

/// Controller-pinned parent PR for a draft-only stacked child branch.
///
/// The parent branch ref is always resolved server-side from GitHub; callers
/// never supply a branch ref.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ParentPrPin {
    /// Positive GitHub pull request number in the assigned repository.
    pub number: u64,
    /// Full lowercase 40-character hex commit SHA of the pinned parent PR head.
    pub expected_sha: String,
}

impl ParentPrPin {
    /// Validate that the PR number is a positive GitHub PR integer and
    /// `expected_sha` is a full lowercase 40-hex commit SHA.
    pub fn is_valid(&self) -> bool {
        (1..10_000_000_000).contains(&self.number)
            && self.expected_sha.len() == 40
            && self
                .expected_sha
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

pub(crate) fn validate_repository(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.len() > MAX_REPOSITORY_BYTES
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    Some(trimmed)
}

/// Controller-pinned pull request for an isolated read-only review job.
///
/// The PR head commit is verified server-side against GitHub before releasing
/// any source pack; callers never supply a writable branch or signing lease.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPrPin {
    /// Positive GitHub pull request number in the assigned repository.
    pub number: u64,
    /// Full lowercase 40-character hex commit SHA of the pinned review PR head.
    pub expected_sha: String,
}

impl ReviewPrPin {
    /// Validate that the PR number is a positive GitHub PR integer and
    /// `expected_sha` is a full lowercase 40-hex commit SHA.
    pub fn is_valid(&self) -> bool {
        (1..10_000_000_000).contains(&self.number)
            && self.expected_sha.len() == 40
            && self
                .expected_sha
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// Signed `Op::JobBind` payload sent by a developer's configured job controller.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobBindRequest {
    pub agent: PublicKey,
    pub channel_id: Uuid,
    pub thread_root: EventId,
    pub relay_url: String,
    pub scope: ScopeIds,
    pub grant_tag: Vec<String>,
    #[serde(default = "default_isolated")]
    pub isolated: bool,
    #[serde(default)]
    pub allow_open_revision: bool,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub parent_pr: Option<ParentPrPin>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub review_pr: Option<ReviewPrPin>,
}

fn default_isolated() -> bool {
    true
}

/// Durable binding persisted in a dedicated namespaced Secret (never inside
/// registration Secrets and never carrying any signing key).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredBinding {
    version: u32,
    controller: PublicKey,
    agent: PublicKey,
    channel_id: Uuid,
    thread_root: EventId,
    relay_url: String,
    scope: ScopeIds,
    grant_tag: Vec<String>,
    claim: String,
    expires_at: u64,
    isolated: bool,
    #[serde(default)]
    allow_open_revision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_pr: Option<ParentPrPin>,
    #[serde(default)]
    read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_pr: Option<ReviewPrPin>,
}

fn refused(code: &str, error: &str) -> Value {
    json!({"ok": false, "code": code, "error": error})
}

pub(crate) fn journal_pin_with_key(
    developer: &Developer,
    channel_id: &str,
    thread_root: &str,
    relay_url: &str,
    key_bytes: &[u8],
) -> Result<String, Value> {
    let file = hex_encode(Sha256::digest(key_bytes));
    let binding = serde_json::to_vec(&(
        &developer.namespace,
        developer.owner,
        relay_url,
        channel_id,
        thread_root,
        &file,
    ))
    .map_err(|_| refused("job_bind_invalid", "invalid job journal binding"))?;
    Ok(format!(
        "job-{}",
        &hex_encode(Sha256::digest(binding))[..48]
    ))
}

/// Deterministic journal binding pin matching
/// `buzz_backend_kubernetes::job_journal::Journal::resolve` byte-for-byte.
pub(crate) fn journal_pin(
    developer: &Developer,
    controller: PublicKey,
    request: &JobBindRequest,
    relay_url: &str,
) -> Result<String, Value> {
    let key = serde_json::to_vec(&(controller, request.agent, &request.scope))
        .map_err(|_| refused("job_bind_invalid", "invalid job scope"))?;
    journal_pin_with_key(
        developer,
        &request.channel_id.to_string(),
        &request.thread_root.to_hex(),
        relay_url,
        &key,
    )
}

fn binding_secret_name(
    namespace: &str,
    agent: PublicKey,
    channel_id: &str,
    thread_root: &str,
    relay_url: &str,
) -> Result<String, Value> {
    let key = serde_json::to_vec(&(
        "job-bind-v1",
        namespace,
        agent.to_hex(),
        channel_id,
        thread_root,
        relay_url,
    ))
    .map_err(|_| refused("job_bind_invalid", "invalid job binding key"))?;
    Ok(format!(
        "job-bind-{}",
        &hex_encode(Sha256::digest(key))[..48]
    ))
}

pub(crate) fn validate_grant(
    developer: &Developer,
    controller: PublicKey,
    agent: PublicKey,
    scope: &ScopeIds,
    grant_tag: &[String],
    now: u64,
) -> Result<ScopeGrant, Value> {
    if developer.job_controller != Some(controller) || controller == developer.owner {
        return Err(refused(
            "job_controller_denied",
            "caller is not the configured job controller for this developer",
        ));
    }
    if agent == controller || agent == developer.owner {
        return Err(refused(
            "job_bind_invalid",
            "agent key must be distinct from controller and chat owner",
        ));
    }
    let grant = ScopeGrant::from_tag(grant_tag, &agent)
        .map_err(|_| refused("job_bind_invalid", "invalid job scope grant"))?;
    grant
        .check_live(now)
        .map_err(|_| refused("job_bind_expired", "job scope grant is expired"))?;
    if grant.expires_at.saturating_sub(now) > MAX_GRANT_LIFETIME_SECS
        || grant.owner != controller
        || grant.projects.len() != 1
        || grant.ids_for(&scope.project).as_ref() != Some(scope)
    {
        return Err(refused(
            "job_bind_invalid",
            "job scope grant does not match controller or single-project scope",
        ));
    }
    Ok(grant)
}

/// Handle `Op::JobBind`: validate the controller-signed grant and persist the
/// launch binding Secret (without creating any per-attempt PVC or seed Pod).
pub(crate) async fn bind(
    manager: &Manager,
    developer: &Developer,
    controller: PublicKey,
    request: JobBindRequest,
) -> Value {
    match bind_inner(manager, developer, controller, request).await {
        Ok(value) => value,
        Err(err) => err,
    }
}

async fn bind_inner(
    manager: &Manager,
    developer: &Developer,
    controller: PublicKey,
    request: JobBindRequest,
) -> Result<Value, Value> {
    let now = Timestamp::now().as_secs();
    let relay_url = crate::mobile_launch::relay_endpoint(&request.relay_url)
        .map_err(|_| refused("job_bind_invalid", "invalid relay_url"))?;
    if request.relay_url.trim() != relay_url {
        return Err(refused(
            "job_bind_invalid",
            "relay_url must be canonical (no trailing slash or uppercase host)",
        ));
    }
    if request.channel_id.is_nil() {
        return Err(refused("job_bind_invalid", "channel_id must be non-nil"));
    }
    if let Some(repo) = request.repository.as_deref() {
        if validate_repository(repo).is_none() {
            return Err(refused("job_bind_invalid", "invalid repository"));
        }
    }
    if let Some(parent_pr) = &request.parent_pr {
        if !request.isolated
            || request.allow_open_revision
            || request.read_only
            || request.repository.is_none()
            || !parent_pr.is_valid()
        {
            return Err(refused("job_bind_invalid", "invalid parent_pr scope"));
        }
    }
    if request.read_only
        && (!request.isolated
            || request.allow_open_revision
            || request.parent_pr.is_some()
            || request.repository.is_none())
    {
        return Err(refused("job_bind_invalid", "invalid read_only scope"));
    }
    if let Some(review_pr) = &request.review_pr {
        if !request.read_only
            || !request.isolated
            || request.allow_open_revision
            || request.parent_pr.is_some()
            || request.repository.is_none()
            || !review_pr.is_valid()
        {
            return Err(refused("job_bind_invalid", "invalid review_pr scope"));
        }
    }
    let grant = validate_grant(
        developer,
        controller,
        request.agent,
        &request.scope,
        &request.grant_tag,
        now,
    )?;

    let claim = journal_pin(developer, controller, &request, &relay_url)?;
    let secret_name = binding_secret_name(
        &developer.namespace,
        request.agent,
        &request.channel_id.to_string(),
        &request.thread_root.to_hex(),
        &relay_url,
    )?;

    let secrets: Api<Secret> = Api::namespaced(manager.client().clone(), &developer.namespace);
    if let Some(existing) = secrets.get_opt(&secret_name).await.map_err(|_| {
        refused(
            "job_bind_unavailable",
            "could not inspect existing job binding",
        )
    })? {
        if let Some(prev) = parse_binding_secret(&existing) {
            if prev.expires_at > now {
                if prev.controller == controller
                    && prev.agent == request.agent
                    && prev.channel_id == request.channel_id
                    && prev.thread_root == request.thread_root
                    && prev.relay_url == relay_url
                    && prev.scope == request.scope
                    && prev.grant_tag == request.grant_tag
                    && prev.claim == claim
                    && prev.isolated == request.isolated
                    && prev.allow_open_revision == request.allow_open_revision
                    && prev.repository == request.repository
                    && prev.parent_pr == request.parent_pr
                    && prev.read_only == request.read_only
                    && prev.review_pr == request.review_pr
                {
                    let mut reply = json!({
                        "ok": true,
                        "claim": prev.claim,
                        "expires_at": prev.expires_at,
                        "isolated": prev.isolated,
                        "allow_open_revision": prev.allow_open_revision,
                    });
                    if let Some(repo) = &prev.repository {
                        reply["repository"] = json!(repo);
                    }
                    if let Some(parent_pr) = &prev.parent_pr {
                        reply["parent_pr"] = json!(parent_pr);
                    }
                    if prev.read_only {
                        reply["read_only"] = json!(true);
                    }
                    if let Some(review_pr) = &prev.review_pr {
                        reply["review_pr"] = json!(review_pr);
                    }
                    return Ok(reply);
                }
                return Err(refused(
                    "job_binding_conflict",
                    "active job binding already exists for this thread with different parameters",
                ));
            }
        } else {
            return Err(refused(
                "job_binding_conflict",
                "existing job binding secret is unreadable",
            ));
        }
    }

    let stored = StoredBinding {
        version: 1,
        controller,
        agent: request.agent,
        channel_id: request.channel_id,
        thread_root: request.thread_root,
        relay_url: relay_url.clone(),
        scope: request.scope,
        grant_tag: request.grant_tag,
        claim: claim.clone(),
        expires_at: grant.expires_at,
        isolated: request.isolated,
        allow_open_revision: request.allow_open_revision,
        repository: request.repository.clone(),
        parent_pr: request.parent_pr.clone(),
        read_only: request.read_only,
        review_pr: request.review_pr.clone(),
    };
    save_binding_secret(
        manager.client(),
        &developer.namespace,
        &secret_name,
        &stored,
        now,
    )
    .await?;

    let mut reply = json!({
        "ok": true,
        "claim": claim,
        "expires_at": grant.expires_at,
        "isolated": request.isolated,
        "allow_open_revision": request.allow_open_revision,
    });
    if let Some(repo) = &request.repository {
        reply["repository"] = json!(repo);
    }
    if let Some(parent_pr) = &request.parent_pr {
        reply["parent_pr"] = json!(parent_pr);
    }
    if request.read_only {
        reply["read_only"] = json!(true);
    }
    if let Some(review_pr) = &request.review_pr {
        reply["review_pr"] = json!(review_pr);
    }
    Ok(reply)
}

async fn save_binding_secret(
    client: &Client,
    namespace: &str,
    name: &str,
    stored: &StoredBinding,
    now: u64,
) -> Result<(), Value> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let text = serde_json::to_string(stored)
        .map_err(|_| refused("job_bind_invalid", "could not encode job binding"))?;
    let mut secret = Secret {
        string_data: Some(BTreeMap::from([(DATA_KEY.into(), text)])),
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    secret.metadata.name = Some(name.to_owned());
    secret.metadata.namespace = Some(namespace.to_owned());
    secret.metadata.labels = Some(BTreeMap::from([
        (BINDING_LABEL.into(), "true".into()),
        (EXPIRES_LABEL.into(), stored.expires_at.to_string()),
    ]));

    match secrets.create(&PostParams::default(), &secret).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(err)) if err.code == 409 => {
            let existing = secrets.get(name).await.map_err(|_| {
                refused(
                    "job_bind_unavailable",
                    "could not read existing job binding",
                )
            })?;
            if let Some(prev) = parse_binding_secret(&existing) {
                if prev == *stored {
                    return Ok(());
                }
                if prev.expires_at <= now {
                    // Prior binding expired; replace atomically using its resourceVersion
                    // so concurrent binds/launches never observe a missing Secret window.
                    secret.metadata.resource_version = existing.metadata.resource_version;
                    secrets
                        .replace(name, &PostParams::default(), &secret)
                        .await
                        .map_err(|_| {
                            refused(
                                "job_bind_unavailable",
                                "could not replace expired job binding",
                            )
                        })?;
                    return Ok(());
                }
            }
            Err(refused(
                "job_binding_conflict",
                "active job binding already exists for this thread with different parameters",
            ))
        }
        Err(_) => Err(refused(
            "job_bind_unavailable",
            "could not save job binding",
        )),
    }
}

fn parse_binding_secret(secret: &Secret) -> Option<StoredBinding> {
    if secret
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(BINDING_LABEL))
        .map(String::as_str)
        != Some("true")
    {
        return None;
    }
    let bytes = secret.data.as_ref()?.get(DATA_KEY)?;
    serde_json::from_slice(&bytes.0).ok()
}

/// Only enable usage for an operator-selected kitchen with a compatible
/// receiver. Order Up currently binds implementation jobs only.
pub(crate) fn configure_usage(env: &mut BTreeMap<String, String>, kitchen: &str) {
    let configured = std::env::var("BUZZ_ORDER_UP_USAGE_KITCHEN").ok();
    apply_usage_policy(env, kitchen, configured.as_deref());
}

fn apply_usage_policy(env: &mut BTreeMap<String, String>, kitchen: &str, configured: Option<&str>) {
    const ROLE: &str = "BUZZ_JOB_EVENT_USAGE_ROLE";
    env.remove(ROLE);
    if !kitchen.is_empty() && configured == Some(kitchen) {
        env.insert(ROLE.into(), "implement".into());
    }
}

/// If a verified, live controller-issued job binding exists for this managed
/// deploy target, inject the `BUZZ_JOB_EVENT_*` environment variables and enable
/// `pod_options.tool_isolation = true` + `enable_subagents = false` per launch.
///
/// Leaves ordinary interactive launches untouched when no binding exists.
pub(crate) async fn apply(
    developer: &Developer,
    request: &Request,
    target: &mut Target,
) -> Result<(), Value> {
    let Some(controller) = developer.job_controller else {
        return Ok(());
    };
    let Request::Deploy(deploy) = request else {
        return Ok(());
    };
    let Some((client, namespace, agent, deny_only)) = target.as_managed().map(|managed| {
        (
            managed.client.clone(),
            managed.namespace.to_owned(),
            managed.agent,
            managed.env.contains_key("BUZZ_DENY_ONLY"),
        )
    }) else {
        return Ok(());
    };
    if deny_only {
        return Ok(());
    }
    let Some(channel_id) = deploy.provider_config["sandbox"]["channel_id"].as_str() else {
        return Ok(());
    };
    let Some(thread_root) = deploy.provider_config["sandbox"]["thread_root"].as_str() else {
        return Ok(());
    };
    let Ok(relay_url) = crate::mobile_launch::relay_endpoint(&deploy.agent.relay_url) else {
        return Ok(());
    };
    let secret_name = binding_secret_name(&namespace, agent, channel_id, thread_root, &relay_url)?;
    let secrets: Api<Secret> = Api::namespaced(client, &namespace);
    let Some(secret) = secrets
        .get_opt(&secret_name)
        .await
        .map_err(|_| refused("job_bind_unavailable", "could not inspect job binding"))?
    else {
        return Ok(());
    };
    let stored = parse_binding_secret(&secret)
        .ok_or_else(|| refused("job_bind_invalid", "stored job binding is corrupt"))?;

    let now = Timestamp::now().as_secs();
    validate_grant(
        developer,
        controller,
        agent,
        &stored.scope,
        &stored.grant_tag,
        now,
    )?;
    if stored.controller != controller
        || stored.agent != agent
        || stored.channel_id.to_string() != channel_id
        || stored.thread_root.to_hex() != thread_root
        || stored.relay_url != relay_url
    {
        return Err(refused(
            "job_bind_invalid",
            "stored job binding does not match launch target",
        ));
    }

    let grant_json = serde_json::to_string(&stored.grant_tag)
        .map_err(|_| refused("job_bind_invalid", "could not serialize job grant"))?;
    let scope_json = serde_json::to_string(&stored.scope)
        .map_err(|_| refused("job_bind_invalid", "could not serialize job scope"))?;

    let Some(mut managed) = target.as_managed_mut() else {
        return Ok(());
    };
    let (defaults, env) = managed.defaults_and_env_mut();

    if !stored.read_only {
        configure_usage(env, &stored.scope.kitchen);
    } else {
        env.remove("BUZZ_JOB_EVENT_USAGE_ROLE");
    }
    env.insert("BUZZ_JOB_EVENT_OWNER".into(), controller.to_hex());
    env.insert("BUZZ_JOB_EVENT_GRANT".into(), grant_json);
    env.insert("BUZZ_JOB_EVENT_SCOPE".into(), scope_json);
    env.insert("BUZZ_JOB_EVENT_SOCKET".into(), JOURNAL_SOCKET.into());
    env.insert("BUZZ_JOB_EVENT_JOURNAL".into(), stored.claim);
    if stored.isolated {
        env.insert("BUZZ_JOB_EVENT_ISOLATED".into(), "1".into());
    }
    if stored.allow_open_revision {
        env.insert("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION".into(), "1".into());
    }
    if let Some(repo) = stored.repository.as_deref() {
        if validate_repository(repo).is_none() {
            return Err(refused(
                "job_bind_invalid",
                "stored job binding repository is invalid",
            ));
        }
        env.insert("BUZZ_JOB_EVENT_REPOSITORY".into(), repo.to_owned());
    }
    if let Some(parent_pr) = &stored.parent_pr {
        if !stored.isolated
            || stored.allow_open_revision
            || stored.read_only
            || stored.repository.is_none()
            || !parent_pr.is_valid()
        {
            return Err(refused(
                "job_bind_invalid",
                "stored job binding parent_pr is invalid",
            ));
        }
        let parent_json = serde_json::to_string(parent_pr)
            .map_err(|_| refused("job_bind_invalid", "could not serialize parent_pr"))?;
        env.insert("BUZZ_JOB_EVENT_PARENT_PR".into(), parent_json);
    }
    if stored.read_only {
        if !stored.isolated
            || stored.allow_open_revision
            || stored.parent_pr.is_some()
            || stored.repository.is_none()
        {
            return Err(refused(
                "job_bind_invalid",
                "stored job binding read_only scope is invalid",
            ));
        }
        env.insert("BUZZ_JOB_EVENT_READ_ONLY".into(), "1".into());
    }
    if let Some(review_pr) = &stored.review_pr {
        if !stored.read_only
            || !stored.isolated
            || stored.allow_open_revision
            || stored.parent_pr.is_some()
            || stored.repository.is_none()
            || !review_pr.is_valid()
        {
            return Err(refused(
                "job_bind_invalid",
                "stored job binding review_pr is invalid",
            ));
        }
        let review_json = serde_json::to_string(review_pr)
            .map_err(|_| refused("job_bind_invalid", "could not serialize review_pr"))?;
        env.insert("BUZZ_JOB_EVENT_REVIEW_PR".into(), review_json);
    }

    // Enable tool isolation and disable subagents per-launch so job observations
    // work uniformly across direct, Claude, Codex, and Gemini routed launches
    // without changing normal interactive developer sandboxes.
    if let Some(options) = defaults
        .get_mut("pod_options")
        .and_then(Value::as_object_mut)
    {
        options.insert("tool_isolation".into(), Value::Bool(true));
        options.insert("enable_subagents".into(), Value::Bool(false));
    } else {
        defaults.insert(
            "pod_options".into(),
            json!({"tool_isolation": true, "enable_subagents": false}),
        );
    }
    Ok(())
}

/// Atomically record single-use consumption of a verified owner-signed
/// workflow draft authorization in `namespace`.
///
/// The immutable Secret is created before Sandbox launch and survives pod
/// restarts and concurrent direct-job requests; duplicate use fails closed
/// with `workflow_draft_replay` (HTTP 409).
pub(crate) async fn consume_workflow_draft_replay(
    client: &Client,
    namespace: &str,
    event_id: EventId,
    expires_at: u64,
) -> Result<(), Value> {
    let key = serde_json::to_vec(&("workflow-draft-replay-v1", namespace, event_id.to_hex()))
        .map_err(|_| {
            refused(
                "invalid_workflow_draft",
                "invalid workflow draft replay key",
            )
        })?;
    let name = format!("wf-draft-{}", &hex_encode(Sha256::digest(key))[..48]);
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let mut secret = Secret {
        string_data: Some(BTreeMap::from([
            ("event_id".into(), event_id.to_hex()),
            ("expires_at".into(), expires_at.to_string()),
        ])),
        immutable: Some(true),
        type_: Some("Opaque".into()),
        ..Default::default()
    };
    secret.metadata.name = Some(name);
    secret.metadata.namespace = Some(namespace.to_owned());
    secret.metadata.labels = Some(BTreeMap::from([
        (WORKFLOW_DRAFT_REPLAY_LABEL.into(), "true".into()),
        (WORKFLOW_DRAFT_EXPIRES_LABEL.into(), expires_at.to_string()),
    ]));

    match secrets.create(&PostParams::default(), &secret).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(err)) if err.code == 409 => Err(refused(
            "workflow_draft_replay",
            "workflow draft authorization has already been used",
        )),
        Err(_) => Err(refused(
            "workflow_draft_replay_unavailable",
            "could not record workflow draft replay marker",
        )),
    }
}

/// Best-effort cleanup of expired job-binding and workflow-draft replay
/// Secrets in `namespace`.
pub(crate) async fn prune_expired(client: &Client, namespace: &str, now_unix: u64) {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    for (selector_label, expires_label) in [
        (BINDING_LABEL, EXPIRES_LABEL),
        (WORKFLOW_DRAFT_REPLAY_LABEL, WORKFLOW_DRAFT_EXPIRES_LABEL),
    ] {
        if let Ok(list) = secrets
            .list(&ListParams::default().labels(&format!("{selector_label}=true")))
            .await
        {
            for secret in list {
                let expired = secret
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(expires_label))
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|exp| exp.saturating_add(REAP_GRACE_SECS) <= now_unix);
                if expired {
                    if let Some(name) = secret.metadata.name.as_deref() {
                        let mut params = DeleteParams::background();
                        if secret.metadata.uid.is_some()
                            || secret.metadata.resource_version.is_some()
                        {
                            params = params.preconditions(Preconditions {
                                uid: secret.metadata.uid.clone(),
                                resource_version: secret.metadata.resource_version.clone(),
                            });
                        }
                        let _ = secrets.delete(name, &params).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{Admission, Manager, ManagerConfig};
    use buzz_backend_kubernetes::{provider, sandbox_fake, wire::Response};
    use buzz_session_control::{build_request, Op, Request as Envelope};
    use nostr::{nips::nip19::ToBech32, Keys};

    #[test]
    fn usage_requires_an_explicit_matching_kitchen() {
        let key = "BUZZ_JOB_EVENT_USAGE_ROLE";
        for configured in [None, Some(""), Some("another")] {
            let mut env = BTreeMap::from([(key.to_owned(), "review".to_owned())]);
            apply_usage_policy(&mut env, "widgets", configured);
            assert!(!env.contains_key(key));
        }
        let mut env = BTreeMap::new();
        apply_usage_policy(&mut env, "widgets", Some("widgets"));
        assert_eq!(env[key], "implement");
    }

    fn test_config(owner: &Keys, controller: Option<&Keys>) -> Value {
        let mut dev = json!({
            "owner_pubkey": owner.public_key().to_hex(),
            "namespace": "agent-ns-dev",
            "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf",
        });
        if let Some(ctrl) = controller {
            dev["job_controller_pubkey"] = ctrl.public_key().to_hex().into();
        }
        json!({
            "version": 1,
            "checkpoint_bucket": "agent-checkpoints-dev",
            "developers": { "dev": dev },
        })
    }

    #[test]
    fn config_rejects_owner_collision_and_accepts_distinct_job_controller() {
        let owner = Keys::generate();
        let ctrl = Keys::generate();
        // Distinct controller key parses cleanly.
        let cfg = ManagerConfig::parse(&test_config(&owner, Some(&ctrl)).to_string()).unwrap();
        assert_eq!(
            cfg.developer_by_job_controller(&ctrl.public_key())
                .map(|d| d.owner),
            Some(owner.public_key())
        );
        // Same key as chat owner is refused.
        assert!(ManagerConfig::parse(&test_config(&owner, Some(&owner)).to_string()).is_err());
        // Deprecated job_journal_storage_class is accepted and ignored so existing ConfigMaps load cleanly.
        let mut legacy = test_config(&owner, Some(&ctrl));
        legacy["job_journal_storage_class"] = "gp3".into();
        assert!(ManagerConfig::parse(&legacy.to_string()).is_ok());
    }

    #[tokio::test]
    async fn job_bind_auth_enforces_controller_only_and_applies_uniformly_across_subscriptions() {
        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let controller = Keys::generate();
        let agent = Keys::generate();
        let stranger = Keys::generate();
        let now_ts = Timestamp::now();
        let now = now_ts.as_secs();

        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let cfg =
            ManagerConfig::parse(&test_config(&owner, Some(&controller)).to_string()).unwrap();
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600, "enable_subagents": true}
        }))
        .unwrap();
        let manager = Manager::new(
            mgr_keys.clone(),
            cfg,
            client.clone(),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(defaults.clone());

        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xcd; 32]);
        let relay = "wss://relay.example.invalid";
        let grant = ScopeGrant::sign(
            &controller,
            &agent.public_key(),
            ("kitchen-1", "run-1", "session-1", "attempt-1"),
            &["widgets"],
            now + 3600,
        )
        .unwrap();
        let scope = grant.ids_for("widgets").unwrap();
        let grant_tag = grant.to_tag().unwrap().to_vec();

        let test_dev = Developer {
            id: "dev".into(),
            owner: owner.public_key(),
            namespace: "agent-ns-dev".into(),
            profile_secret_arn: "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into(),
            region: "us-west-2".into(),
            deny_only: None,
            job_controller: Some(controller.public_key()),
        };
        let bind_req_1 = JobBindRequest {
            agent: agent.public_key(),
            channel_id,
            thread_root,
            relay_url: relay.into(),
            scope: scope.clone(),
            grant_tag: grant_tag.clone(),
            isolated: true,
            allow_open_revision: false,
            repository: None,
            parent_pr: None,
            read_only: false,
            review_pr: None,
        };
        let claim = journal_pin(&test_dev, controller.public_key(), &bind_req_1, relay).unwrap();

        let bind_payload = json!({
            "agent": agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "relay_url": relay,
            "scope": scope,
            "grant_tag": grant_tag,
            "isolated": true,
        });

        // Human chat owner and stranger are refused at admission.
        for bad_signer in [&owner, &stranger] {
            let ev = build_request(
                bad_signer,
                &mgr_keys.public_key(),
                None,
                &Envelope::new(Op::JobBind, "req-bad", bind_payload.clone()),
                now_ts,
            )
            .unwrap();
            let adm = manager.admit(&ev, now_ts);
            assert!(
                matches!(adm, Admission::Done { ref response, .. } if response["code"] == "unauthorized_owner"),
                "non-controller must be refused"
            );
        }

        // Configured job controller succeeds without creating any PVC or seed Pod.
        let ev = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-bind-1", bind_payload.clone()),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job, .. } = manager.admit(&ev, now_ts) else {
            panic!("expected Op::JobBind to be admitted for configured controller");
        };
        let reply = job.work.run(&manager).await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["claim"], claim);
        assert!(reply.get("claim_uid").is_none());
        {
            let current = state.lock().unwrap();
            assert!(
                current.claims.is_empty(),
                "Op::JobBind must not create PVCs"
            );
            assert!(
                current.pods.is_empty(),
                "Op::JobBind must not create seed pods"
            );
        }

        // Idempotent retry with identical parameters succeeds.
        let ev_retry = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-bind-2", bind_payload),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job: job2, .. } = manager.admit(&ev_retry, now_ts) else {
            panic!("expected retry to be admitted");
        };
        assert_eq!(job2.work.run(&manager).await["ok"], true);

        // Conflicting active attempt on the same thread is refused.
        let grant_other = ScopeGrant::sign(
            &controller,
            &agent.public_key(),
            ("kitchen-1", "run-1", "session-1", "attempt-2"),
            &["widgets"],
            now + 3600,
        )
        .unwrap();
        let scope_other = grant_other.ids_for("widgets").unwrap();
        let conflict_payload = json!({
            "agent": agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "relay_url": relay,
            "scope": scope_other,
            "grant_tag": grant_other.to_tag().unwrap().to_vec(),
            "isolated": true,
        });
        let ev_conflict = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-bind-conflict", conflict_payload),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job: job_c, .. } = manager.admit(&ev_conflict, now_ts) else {
            panic!("expected conflict op admitted for work check");
        };
        let conflict_reply = job_c.work.run(&manager).await;
        assert_eq!(conflict_reply["ok"], false);
        assert_eq!(conflict_reply["code"], "job_binding_conflict");

        // Now verify `apply` + `provider::run` works uniformly for direct AND all 4 routed subscriptions!
        let developer = Developer {
            id: "dev".into(),
            owner: owner.public_key(),
            namespace: "agent-ns-dev".into(),
            profile_secret_arn: "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into(),
            region: "us-west-2".into(),
            deny_only: None,
            job_controller: Some(controller.public_key()),
        };
        for account_field in [
            None,
            Some("claude_account"),
            Some("codex_account"),
            Some("gemini_account"),
            Some("grok_account"),
        ] {
            let mut per_defaults = defaults.clone();
            if let Some(field) = account_field {
                per_defaults.insert(field.into(), json!("a".repeat(26)));
            }
            let deploy_req: Request = serde_json::from_value(json!({
                "op": "deploy",
                "agent": {
                    "relay_url": relay,
                    "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                    "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                    "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
                },
                "provider_config": {
                    "sandbox": {
                        "channel_id": channel_id.to_string(),
                        "thread_root": thread_root.to_hex()
                    }
                }
            }))
            .unwrap();
            let fresh_state = sandbox_fake::Shared::default();
            {
                let mut f = fresh_state.lock().unwrap();
                let s = state.lock().unwrap();
                f.secrets = s.secrets.clone();
            }
            let mut target = Target::Managed {
                client: sandbox_fake::client(&fresh_state),
                namespace: "agent-ns-dev".into(),
                agent: agent.public_key(),
                owner: owner.public_key(),
                defaults: per_defaults,
                env: BTreeMap::from([
                    ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
                    ("BUZZ_SANDBOX_CHECKPOINT".into(), "disabled".into()),
                ]),
                gate: None,
            };
            apply(&developer, &deploy_req, &mut target)
                .await
                .unwrap_or_else(|e| panic!("apply failed for {account_field:?}: {e}"));
            let resp = provider::run(deploy_req, &target).await;
            assert!(
                matches!(resp, Response::Deploy(_)),
                "deploy failed for {account_field:?}: {resp:?}"
            );
        }

        // Unbound thread stays completely unchanged (enable_subagents stays true, no job env).
        let unbound_req: Request = serde_json::from_value(json!({
            "op": "deploy",
            "agent": {
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
            },
            "provider_config": {
                "sandbox": {
                    "channel_id": Uuid::new_v4().to_string(),
                    "thread_root": "e".repeat(64)
                }
            }
        }))
        .unwrap();
        let mut unbound_target = Target::Managed {
            client: client.clone(),
            namespace: "agent-ns-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults: defaults.clone(),
            env: BTreeMap::from([("BUZZ_DEVELOPER_ID".into(), "dev".into())]),
            gate: None,
        };
        apply(&developer, &unbound_req, &mut unbound_target)
            .await
            .unwrap();
        if let Target::Managed { defaults, env, .. } = unbound_target {
            assert_eq!(defaults["pod_options"]["enable_subagents"], true);
            assert!(defaults["pod_options"].get("tool_isolation").is_none());
            assert!(env.keys().all(|k| !k.starts_with("BUZZ_JOB_EVENT_")));
        }

        // Agent signer and auth_tag-bearing controller event are both refused.
        let agent_ev = build_request(
            &agent,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-agent", json!({})),
            now_ts,
        )
        .unwrap();
        assert!(matches!(
            manager.admit(&agent_ev, now_ts),
            Admission::Done { ref response, .. } if response["code"] == "unauthorized_owner"
        ));
        let auth_tag =
            buzz_sdk::nip_oa::compute_auth_tag(&owner, &controller.public_key(), "").unwrap();
        let tagged_ev = build_request(
            &controller,
            &mgr_keys.public_key(),
            Some(&auth_tag),
            &Envelope::new(Op::JobBind, "req-tagged", json!({})),
            now_ts,
        )
        .unwrap();
        assert!(matches!(
            manager.admit(&tagged_ev, now_ts),
            Admission::Done { ref response, .. } if response["code"] == "signer_mismatch"
        ));

        // BUZZ_DENY_ONLY launch is left untouched even when a thread binding exists.
        let deny_req: Request = serde_json::from_value(json!({
            "op": "deploy",
            "agent": {
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
            },
            "provider_config": {
                "sandbox": {
                    "channel_id": channel_id.to_string(),
                    "thread_root": thread_root.to_hex()
                }
            }
        }))
        .unwrap();
        let mut deny_target = Target::Managed {
            client: client.clone(),
            namespace: "agent-ns-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults: defaults.clone(),
            env: BTreeMap::from([
                ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
                ("BUZZ_DENY_ONLY".into(), "1".into()),
            ]),
            gate: None,
        };
        apply(&developer, &deny_req, &mut deny_target)
            .await
            .unwrap();
        if let Target::Managed { env, .. } = deny_target {
            assert!(env.keys().all(|k| !k.starts_with("BUZZ_JOB_EVENT_")));
        }
    }

    #[tokio::test]
    async fn allow_open_revision_propagates_only_when_controller_enables_it() {
        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let controller = Keys::generate();
        let agent = Keys::generate();
        let now_ts = Timestamp::now();
        let now = now_ts.as_secs();

        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let cfg =
            ManagerConfig::parse(&test_config(&owner, Some(&controller)).to_string()).unwrap();
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600}
        }))
        .unwrap();
        let manager = Manager::new(
            mgr_keys.clone(),
            cfg,
            client.clone(),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(defaults.clone());

        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xab; 32]);
        let relay = "wss://relay.example.invalid";
        let grant = ScopeGrant::sign(
            &controller,
            &agent.public_key(),
            ("kitchen-1", "run-2", "session-2", "attempt-2"),
            &["widgets"],
            now + 3600,
        )
        .unwrap();
        let scope = grant.ids_for("widgets").unwrap();
        let grant_tag = grant.to_tag().unwrap().to_vec();

        let bind_payload = json!({
            "agent": agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "relay_url": relay,
            "scope": scope,
            "grant_tag": grant_tag,
            "isolated": true,
            "allow_open_revision": true,
        });
        let ev = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-open-rev", bind_payload),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job, .. } = manager.admit(&ev, now_ts) else {
            panic!("expected admit");
        };
        let reply = job.work.run(&manager).await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["allow_open_revision"], true);

        let developer = Developer {
            id: "dev".into(),
            owner: owner.public_key(),
            namespace: "agent-ns-dev".into(),
            profile_secret_arn: "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into(),
            region: "us-west-2".into(),
            deny_only: None,
            job_controller: Some(controller.public_key()),
        };
        let deploy_req: Request = serde_json::from_value(json!({
            "op": "deploy",
            "agent": {
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
            },
            "provider_config": {
                "sandbox": {
                    "channel_id": channel_id.to_string(),
                    "thread_root": thread_root.to_hex()
                }
            }
        }))
        .unwrap();
        let mut target = Target::Managed {
            client: client.clone(),
            namespace: "agent-ns-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults,
            env: BTreeMap::from([("BUZZ_DEVELOPER_ID".into(), "dev".into())]),
            gate: None,
        };
        apply(&developer, &deploy_req, &mut target).await.unwrap();
        if let Target::Managed { env, .. } = target {
            assert_eq!(
                env.get("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION")
                    .map(String::as_str),
                Some("1")
            );
        }
    }

    #[tokio::test]
    async fn parent_pr_job_bind_validates_conflicts_and_propagates_draft_only() {
        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let controller = Keys::generate();
        let agent = Keys::generate();
        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0x77; 32]);
        let relay = "wss://relay.example.invalid";
        let now = Timestamp::now().as_secs();
        let now_ts = Timestamp::from(now);
        let expected_sha = "0123456789abcdef0123456789abcdef01234567";

        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let cfg =
            ManagerConfig::parse(&test_config(&owner, Some(&controller)).to_string()).unwrap();
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600}
        }))
        .unwrap();
        let manager = Manager::new(
            mgr_keys.clone(),
            cfg,
            client.clone(),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(defaults.clone());

        let grant = ScopeGrant::sign(
            &controller,
            &agent.public_key(),
            ("k", "7ef97d08-d2d5-4106-a84a-1441aa47e98a", "s", "1"),
            &["ghost-kitchen"],
            now + 1800,
        )
        .unwrap();
        let scope = grant.ids_for("ghost-kitchen").unwrap();
        let grant_tag = grant.to_tag().unwrap().to_vec();
        let valid_payload = json!({
            "agent": agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "relay_url": relay,
            "scope": scope,
            "grant_tag": grant_tag,
            "isolated": true,
            "allow_open_revision": false,
            "repository": "voltagecloud/ghost-kitchen",
            "parent_pr": {
                "number": 280,
                "expected_sha": expected_sha
            }
        });

        // Rejection paths: open revision, non-isolated, missing repo, bad number,
        // uppercase SHA, or caller-supplied ref.
        let mut open_rev = valid_payload.clone();
        open_rev["allow_open_revision"] = json!(true);
        let mut non_iso = valid_payload.clone();
        non_iso["isolated"] = json!(false);
        let mut no_repo = valid_payload.clone();
        no_repo.as_object_mut().unwrap().remove("repository");
        let mut bad_num = valid_payload.clone();
        bad_num["parent_pr"]["number"] = json!(0);
        let mut upper_sha = valid_payload.clone();
        upper_sha["parent_pr"]["expected_sha"] = json!(expected_sha.to_uppercase());
        let mut caller_ref = valid_payload.clone();
        caller_ref["parent_pr"]["ref"] = json!("feat/untrusted");

        for (idx, bad) in [open_rev, non_iso, no_repo, bad_num, upper_sha, caller_ref]
            .into_iter()
            .enumerate()
        {
            let ev = build_request(
                &controller,
                &mgr_keys.public_key(),
                None,
                &Envelope::new(Op::JobBind, format!("req-bad-{idx}"), bad),
                now_ts,
            )
            .unwrap();
            let reply = match manager.admit(&ev, now_ts) {
                Admission::Done { response, .. } => response,
                Admission::Start { job, .. } => job.work.run(&manager).await,
                Admission::Ignore { .. } | Admission::Joined { .. } => {
                    panic!("unexpected admission for case {idx}")
                }
            };
            assert_eq!(
                reply["ok"], false,
                "expected refusal for case {idx}: {reply}"
            );
            assert_eq!(reply["code"], "job_bind_invalid");
        }

        // Valid bind succeeds and is idempotent.
        for req_id in ["req-parent-1", "req-parent-2"] {
            let ev = build_request(
                &controller,
                &mgr_keys.public_key(),
                None,
                &Envelope::new(Op::JobBind, req_id, valid_payload.clone()),
                now_ts,
            )
            .unwrap();
            let Admission::Start { job, .. } = manager.admit(&ev, now_ts) else {
                panic!("expected admit");
            };
            let reply = job.work.run(&manager).await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(
                reply["parent_pr"],
                json!({"number": 280, "expected_sha": expected_sha})
            );
        }

        // Conflicting parent_pr on the same thread returns job_binding_conflict.
        let mut conflict = valid_payload.clone();
        conflict["parent_pr"]["number"] = json!(281);
        let ev_conflict = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-parent-conflict", conflict),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job, .. } = manager.admit(&ev_conflict, now_ts) else {
            panic!("expected admit");
        };
        let conflict_reply = job.work.run(&manager).await;
        assert_eq!(conflict_reply["code"], "job_binding_conflict");

        // Applying the stored binding injects repository + parent_pr and never allow_open_revision.
        let developer = Developer {
            id: "dev".into(),
            owner: owner.public_key(),
            namespace: "agent-ns-dev".into(),
            profile_secret_arn: "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into(),
            region: "us-west-2".into(),
            deny_only: None,
            job_controller: Some(controller.public_key()),
        };
        let deploy_req: Request = serde_json::from_value(json!({
            "op": "deploy",
            "agent": {
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
            },
            "provider_config": {
                "sandbox": {
                    "channel_id": channel_id.to_string(),
                    "thread_root": thread_root.to_hex()
                }
            }
        }))
        .unwrap();
        let mut target = Target::Managed {
            client: client.clone(),
            namespace: "agent-ns-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults,
            env: BTreeMap::from([("BUZZ_DEVELOPER_ID".into(), "dev".into())]),
            gate: None,
        };
        apply(&developer, &deploy_req, &mut target).await.unwrap();
        if let Target::Managed { env, .. } = target {
            assert_eq!(
                env.get("BUZZ_JOB_EVENT_REPOSITORY").map(String::as_str),
                Some("voltagecloud/ghost-kitchen")
            );
            assert_eq!(
                serde_json::from_str::<Value>(env.get("BUZZ_JOB_EVENT_PARENT_PR").unwrap())
                    .unwrap(),
                json!({"number": 280, "expected_sha": expected_sha})
            );
            assert!(!env.contains_key("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION"));
        }
    }

    #[tokio::test]
    async fn job_bind_enforces_read_only_review_scope_and_pr_pin() {
        let mgr_keys = Keys::generate();
        let owner = Keys::generate();
        let controller = Keys::generate();
        let agent = Keys::generate();
        let now_ts = Timestamp::now();
        let now = now_ts.as_secs();

        let state = sandbox_fake::Shared::default();
        let client = sandbox_fake::client(&state);
        let cfg =
            ManagerConfig::parse(&test_config(&owner, Some(&controller)).to_string()).unwrap();
        let image = format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64));
        let defaults: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "image": image,
            "service_account": "agent-workspace",
            "pod_options": {"active_deadline_seconds": 3600, "enable_subagents": true}
        }))
        .unwrap();
        let manager = Manager::new(
            mgr_keys.clone(),
            cfg,
            client.clone(),
            crate::enroll::tests::offline(Default::default()),
        )
        .with_sandbox_defaults(defaults.clone());

        let channel_id = Uuid::new_v4();
        let thread_root = EventId::from_byte_array([0xde; 32]);
        let relay = "wss://relay.example.invalid";
        let grant = ScopeGrant::sign(
            &controller,
            &agent.public_key(),
            ("kitchen-1", "run-review-1", "session-1", "attempt-1"),
            &["frontend-turbo"],
            now + 3600,
        )
        .unwrap();
        let scope = grant.ids_for("frontend-turbo").unwrap();
        let grant_tag = grant.to_tag().unwrap().to_vec();
        let expected_sha = "fdba639bda96b0c1437da623a25c7f5eba4db8b9";

        let valid_payload = json!({
            "agent": agent.public_key().to_hex(),
            "channel_id": channel_id,
            "thread_root": thread_root.to_hex(),
            "relay_url": relay,
            "scope": scope,
            "grant_tag": grant_tag,
            "isolated": true,
            "read_only": true,
            "repository": "voltagecloud/frontend-turbo",
            "review_pr": {
                "number": 2928,
                "expected_sha": expected_sha,
            }
        });

        let mut bad_non_isolated = valid_payload.clone();
        bad_non_isolated["isolated"] = json!(false);
        let mut bad_open_rev = valid_payload.clone();
        bad_open_rev["allow_open_revision"] = json!(true);
        let mut bad_no_repo = valid_payload.clone();
        bad_no_repo.as_object_mut().unwrap().remove("repository");
        let mut bad_parent = valid_payload.clone();
        bad_parent["parent_pr"] = json!({"number": 2927, "expected_sha": expected_sha});
        let mut bad_pr_without_ro = valid_payload.clone();
        bad_pr_without_ro["read_only"] = json!(false);
        let mut bad_num = valid_payload.clone();
        bad_num["review_pr"]["number"] = json!(0);
        let mut bad_upper = valid_payload.clone();
        bad_upper["review_pr"]["expected_sha"] = json!(expected_sha.to_uppercase());
        let mut bad_short = valid_payload.clone();
        bad_short["review_pr"]["expected_sha"] = json!("a".repeat(39));

        for (idx, bad) in [
            bad_non_isolated,
            bad_open_rev,
            bad_no_repo,
            bad_parent,
            bad_pr_without_ro,
            bad_num,
            bad_upper,
            bad_short,
        ]
        .into_iter()
        .enumerate()
        {
            let ev = build_request(
                &controller,
                &mgr_keys.public_key(),
                None,
                &Envelope::new(Op::JobBind, format!("req-ro-bad-{idx}"), bad),
                now_ts,
            )
            .unwrap();
            let reply = match manager.admit(&ev, now_ts) {
                Admission::Done { response, .. } => response,
                Admission::Start { job, .. } => job.work.run(&manager).await,
                Admission::Ignore { .. } | Admission::Joined { .. } => {
                    panic!("unexpected admission for case {idx}")
                }
            };
            assert_eq!(
                reply["ok"], false,
                "expected refusal for case {idx}: {reply}"
            );
            assert_eq!(reply["code"], "job_bind_invalid");
        }

        // Valid bind succeeds and is idempotent.
        for req_id in ["req-ro-1", "req-ro-2"] {
            let ev = build_request(
                &controller,
                &mgr_keys.public_key(),
                None,
                &Envelope::new(Op::JobBind, req_id, valid_payload.clone()),
                now_ts,
            )
            .unwrap();
            let Admission::Start { job, .. } = manager.admit(&ev, now_ts) else {
                panic!("expected admit");
            };
            let reply = job.work.run(&manager).await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["read_only"], true);
            assert_eq!(
                reply["review_pr"],
                json!({"number": 2928, "expected_sha": expected_sha})
            );
        }

        // Conflicting review_pr on the same thread returns job_binding_conflict.
        let mut conflict = valid_payload.clone();
        conflict["review_pr"]["number"] = json!(2929);
        let ev_conflict = build_request(
            &controller,
            &mgr_keys.public_key(),
            None,
            &Envelope::new(Op::JobBind, "req-ro-conflict", conflict),
            now_ts,
        )
        .unwrap();
        let Admission::Start { job, .. } = manager.admit(&ev_conflict, now_ts) else {
            panic!("expected admit");
        };
        let conflict_reply = job.work.run(&manager).await;
        assert_eq!(conflict_reply["code"], "job_binding_conflict");

        let developer = Developer {
            id: "dev".into(),
            owner: owner.public_key(),
            namespace: "agent-ns-dev".into(),
            profile_secret_arn: "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".into(),
            region: "us-west-2".into(),
            deny_only: None,
            job_controller: Some(controller.public_key()),
        };
        let deploy_req: Request = serde_json::from_value(json!({
            "op": "deploy",
            "agent": {
                "relay_url": relay,
                "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
                "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap(),
                "launch": { "owner_pubkey": owner.public_key().to_hex(), "env": {} }
            },
            "provider_config": {
                "sandbox": {
                    "channel_id": channel_id.to_string(),
                    "thread_root": thread_root.to_hex()
                }
            }
        }))
        .unwrap();
        let mut target = Target::Managed {
            client: client.clone(),
            namespace: "agent-ns-dev".into(),
            agent: agent.public_key(),
            owner: owner.public_key(),
            defaults,
            env: BTreeMap::from([
                ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
                ("BUZZ_JOB_EVENT_USAGE_ROLE".into(), "implement".into()),
            ]),
            gate: None,
        };
        apply(&developer, &deploy_req, &mut target).await.unwrap();
        if let Target::Managed { env, defaults, .. } = target {
            assert_eq!(
                env.get("BUZZ_JOB_EVENT_READ_ONLY").map(String::as_str),
                Some("1")
            );
            assert_eq!(
                env.get("BUZZ_JOB_EVENT_ISOLATED").map(String::as_str),
                Some("1")
            );
            assert_eq!(
                env.get("BUZZ_JOB_EVENT_REPOSITORY").map(String::as_str),
                Some("voltagecloud/frontend-turbo")
            );
            assert_eq!(
                serde_json::from_str::<Value>(env.get("BUZZ_JOB_EVENT_REVIEW_PR").unwrap())
                    .unwrap(),
                json!({"number": 2928, "expected_sha": expected_sha})
            );
            assert!(!env.contains_key("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION"));
            assert!(!env.contains_key("BUZZ_JOB_EVENT_USAGE_ROLE"));
            assert_eq!(defaults["pod_options"]["tool_isolation"], true);
            assert_eq!(defaults["pod_options"]["enable_subagents"], false);
        }
    }
}
