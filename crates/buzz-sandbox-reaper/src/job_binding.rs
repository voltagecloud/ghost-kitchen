//! Manager-side binding of controller-signed NIP-JE job grants and private
//! per-attempt journal PVCs.
//!
//! Only a developer's configured `job_controller_pubkey` (strictly distinct
//! from the human chat owner and agent keys) may register a job binding via
//! `Op::JobBind`. Ordinary launches without a binding stay unchanged.
//!
//! When a bound thread launches (via `Work::Provider` or `Work::Start`), the
//! manager injects the verified `BUZZ_JOB_EVENT_*` settings into
//! `Target::Managed.env` and enables `pod_options.tool_isolation = true` with
//! `enable_subagents = false` per launch—working uniformly across direct,
//! Claude, Codex, and Gemini routed subscriptions.

use std::collections::BTreeMap;
use std::time::Duration;

use buzz_backend_kubernetes::provider::Target;
use buzz_backend_kubernetes::wire::Request;
use buzz_sdk::isolation::{JOB_JOURNAL_SOCKET, PROVIDER_GID, PROVIDER_UID};

const RUN_AS_UID: i64 = PROVIDER_UID as i64;
const RUN_AS_GID: i64 = PROVIDER_GID as i64;

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
use buzz_sdk::job_events::{ScopeGrant, ScopeIds, MAX_GRANT_LIFETIME_SECS};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, PersistentVolumeClaim, PersistentVolumeClaimSpec,
    PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec, ResourceRequirements,
    SeccompProfile, Secret, SecurityContext, Toleration, Volume, VolumeMount,
    VolumeResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};
use nostr::{EventId, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::manager::{Developer, Manager};

pub(crate) const BINDING_LABEL: &str = "buzz.voltage.cloud/job-binding";
pub(crate) const JOURNAL_LABEL: &str = "buzz.voltage.cloud/job-journal";
pub(crate) const EXPIRES_LABEL: &str = "buzz.voltage.cloud/job-expires-at";
const DATA_KEY: &str = "binding.json";
const JOURNAL_SOCKET: &str = JOB_JOURNAL_SOCKET;
const JOURNAL_SIZE: &str = "64Mi";
/// Grace window after grant expiry before reaping an unused journal PVC.
const REAP_GRACE_SECS: u64 = 15 * 60;
// Include cluster scale-up, CSI registration and volume attachment on cold nodes.
// The hosted receiver waits 210 seconds, leaving room for cleanup and the reply.
const SEED_TIMEOUT: Duration = Duration::from_secs(180);
const SEED_POLL: Duration = Duration::from_millis(250);

/// Seed script executed once by a rootless `10001:10001` Pod to initialize a
/// newly provisioned journal PVC. Matches `job_journal.rs::CHECK` byte-for-byte.
const SEED_SCRIPT: &str = r#"
set -eu
cd /run/buzz-job
marker=".claim-$1"
file="private/$2.json"
if [ -f "$marker" ] && [ -f "$file" ]; then
    exit 0
fi
umask 077
mkdir -p private
chmod g-s,u=rwx,go= private
: > "$marker"
chmod 0600 "$marker"
printf '%s' '{"next_seq":0,"pending":[]}' > "$file"
chmod 0600 "$file"
"#;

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
    claim_uid: Uuid,
    expires_at: u64,
    isolated: bool,
}

fn refused(code: &str, error: &str) -> Value {
    json!({"ok": false, "code": code, "error": error})
}

/// Deterministic journal filename and PVC name matching
/// `buzz_backend_kubernetes::job_journal::Journal::resolve` byte-for-byte.
pub(crate) fn journal_names(
    developer: &Developer,
    controller: PublicKey,
    request: &JobBindRequest,
    relay_url: &str,
) -> Result<(String, String), Value> {
    let key = serde_json::to_vec(&(controller, request.agent, &request.scope))
        .map_err(|_| refused("job_bind_invalid", "invalid job scope"))?;
    let file = hex_encode(Sha256::digest(key));
    let binding = serde_json::to_vec(&(
        &developer.namespace,
        developer.owner,
        relay_url,
        request.channel_id.to_string(),
        request.thread_root.to_hex(),
        &file,
    ))
    .map_err(|_| refused("job_bind_invalid", "invalid job journal binding"))?;
    let claim = format!("job-{}", &hex_encode(Sha256::digest(binding))[..48]);
    Ok((file, claim))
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

fn validate_grant(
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

/// Handle `Op::JobBind`: validate the controller-signed grant, ensure and seed
/// the private `job-<48-hex>` PVC, and persist the launch binding Secret.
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
    let grant = validate_grant(
        developer,
        controller,
        request.agent,
        &request.scope,
        &request.grant_tag,
        now,
    )?;

    let (file, claim) = journal_names(developer, controller, &request, &relay_url)?;
    let secret_name = binding_secret_name(
        &developer.namespace,
        request.agent,
        &request.channel_id.to_string(),
        &request.thread_root.to_hex(),
        &relay_url,
    )?;

    // Pre-check any existing binding before creating or seeding a PVC so a
    // conflicting active attempt never leaks an orphan PVC.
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
                {
                    return Ok(json!({
                        "ok": true,
                        "claim": prev.claim,
                        "claim_uid": prev.claim_uid.to_string(),
                        "expires_at": prev.expires_at,
                        "isolated": prev.isolated,
                    }));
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

    let claim_uid = ensure_journal_pvc(
        manager.client(),
        &developer.namespace,
        &claim,
        grant.expires_at,
        manager.job_journal_storage_class(),
    )
    .await?;

    if manager.should_seed_job_journal() {
        let image = manager
            .sandbox_defaults()
            .get("image")
            .and_then(Value::as_str)
            .ok_or_else(|| refused("job_journal_unavailable", "manager has no agent image"))?;
        seed_journal_pvc(
            manager.client(),
            &developer.namespace,
            image,
            manager.sandbox_defaults(),
            &claim,
            claim_uid,
            &file,
        )
        .await?;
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
        claim_uid,
        expires_at: grant.expires_at,
        isolated: request.isolated,
    };
    save_binding_secret(
        manager.client(),
        &developer.namespace,
        &secret_name,
        &stored,
        now,
    )
    .await?;

    Ok(json!({
        "ok": true,
        "claim": claim,
        "claim_uid": claim_uid.to_string(),
        "expires_at": grant.expires_at,
        "isolated": request.isolated,
    }))
}

async fn ensure_journal_pvc(
    client: &Client,
    namespace: &str,
    claim: &str,
    expires_at: u64,
    storage_class: Option<&str>,
) -> Result<Uuid, Value> {
    let api: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    let mut pvc = PersistentVolumeClaim {
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".into()]),
            storage_class_name: storage_class.map(str::to_owned),
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".into(),
                    Quantity(JOURNAL_SIZE.into()),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    pvc.metadata.name = Some(claim.to_owned());
    pvc.metadata.namespace = Some(namespace.to_owned());
    pvc.metadata.labels = Some(BTreeMap::from([
        (JOURNAL_LABEL.into(), "true".into()),
        (EXPIRES_LABEL.into(), expires_at.to_string()),
    ]));

    let created = match api.create(&PostParams::default(), &pvc).await {
        Ok(p) => p,
        Err(kube::Error::Api(err)) if err.code == 409 => {
            let existing = api.get(claim).await.map_err(|_| {
                refused(
                    "job_journal_unavailable",
                    "could not inspect job journal PVC",
                )
            })?;
            // Extend EXPIRES_LABEL when re-binding an existing journal PVC so
            // prune_expired cannot reap an active re-bound journal using the prior expiry.
            let prior_expiry = existing
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(EXPIRES_LABEL))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if prior_expiry < expires_at && existing.metadata.deletion_timestamp.is_none() {
                let patch = json!({
                    "metadata": {
                        "labels": {
                            EXPIRES_LABEL: expires_at.to_string(),
                        }
                    }
                });
                let _ = api
                    .patch(claim, &PatchParams::default(), &Patch::Merge(&patch))
                    .await;
            }
            existing
        }
        Err(_) => {
            return Err(refused(
                "job_journal_unavailable",
                "could not create job journal PVC",
            ))
        }
    };
    if created.metadata.deletion_timestamp.is_some()
        || created
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(JOURNAL_LABEL))
            .map(String::as_str)
            != Some("true")
    {
        return Err(refused(
            "job_journal_unavailable",
            "existing PVC is not an active managed job journal",
        ));
    }
    let raw_uid = created
        .metadata
        .uid
        .as_deref()
        .ok_or_else(|| refused("job_journal_unavailable", "job journal PVC missing UID"))?;
    let uid = Uuid::parse_str(raw_uid)
        .map_err(|_| refused("job_journal_unavailable", "invalid job journal PVC UID"))?;
    if uid.is_nil() {
        return Err(refused(
            "job_journal_unavailable",
            "nil job journal PVC UID",
        ));
    }
    Ok(uid)
}

// WaitForFirstConsumer binds the journal in the seed pod's zone. A worker
// with a zonal account disk must be able to mount both disks on one node.
// Only an operator can set these per-namespace hints, never a job request.
fn seed_selector(
    mut selector: Option<BTreeMap<String, String>>,
    namespace: &str,
    zones: Option<&str>,
) -> Result<Option<BTreeMap<String, String>>, Value> {
    const ZONE: &str = "topology.kubernetes.io/zone";
    let invalid = || {
        refused(
            "job_journal_unavailable",
            "invalid journal zone configuration",
        )
    };
    let Some(zones) = zones else {
        return Ok(selector);
    };
    let zones: BTreeMap<String, String> = serde_json::from_str(zones).map_err(|_| invalid())?;
    if let Some(zone) = zones.get(namespace) {
        let labels = selector.get_or_insert_default();
        if zone.is_empty()
            || zone.len() > 63
            || !zone.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !zone.ends_with(|c: char| c.is_ascii_alphanumeric())
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            || labels
                .get(ZONE)
                .is_some_and(|configured| configured != zone)
        {
            return Err(invalid());
        }
        labels.insert(ZONE.into(), zone.clone());
    }
    Ok(selector)
}

async fn seed_journal_pvc(
    client: &Client,
    namespace: &str,
    image: &str,
    defaults: &serde_json::Map<String, Value>,
    claim: &str,
    claim_uid: Uuid,
    file: &str,
) -> Result<(), Value> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pod_name = format!("seed-{claim}");
    let pod_opts = defaults.get("pod_options").and_then(Value::as_object);
    let node_selector: Option<BTreeMap<String, String>> = pod_opts
        .and_then(|o| o.get("node_selector"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let zones =
        std::env::var_os("BUZZ_JOB_JOURNAL_ZONES").map(|s| s.to_string_lossy().into_owned());
    let node_selector = seed_selector(node_selector, namespace, zones.as_deref())?;
    let tolerations: Option<Vec<Toleration>> = pod_opts
        .and_then(|o| o.get("tolerations"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let service_account_name = defaults
        .get("service_account")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let priority_class_name = pod_opts
        .and_then(|o| o.get("priority_class_name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let seed_pod = Pod {
        metadata: kube::core::ObjectMeta {
            name: Some(pod_name.clone()),
            namespace: Some(namespace.to_owned()),
            labels: Some(BTreeMap::from([
                (JOURNAL_LABEL.into(), "seed".into()),
                (
                    "app.kubernetes.io/managed-by".into(),
                    "buzz-backend-kubernetes".into(),
                ),
            ])),
            ..Default::default()
        },
        spec: Some(PodSpec {
            restart_policy: Some("Never".into()),
            service_account_name,
            automount_service_account_token: Some(false),
            active_deadline_seconds: Some(60),
            node_selector,
            tolerations,
            priority_class_name,
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(RUN_AS_UID),
                run_as_group: Some(RUN_AS_GID),
                fs_group: Some(RUN_AS_GID),
                fs_group_change_policy: Some("OnRootMismatch".into()),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            containers: vec![Container {
                name: "seed-job-journal".into(),
                image: Some(image.to_owned()),
                command: Some(vec!["/bin/sh".into(), "-ec".into(), SEED_SCRIPT.into()]),
                args: Some(vec!["seed".into(), claim_uid.to_string(), file.to_owned()]),
                volume_mounts: Some(vec![VolumeMount {
                    name: "job-journal".into(),
                    mount_path: "/run/buzz-job".into(),
                    ..Default::default()
                }]),
                resources: Some(ResourceRequirements {
                    requests: Some(BTreeMap::from([
                        ("cpu".into(), Quantity("50m".into())),
                        ("memory".into(), Quantity("64Mi".into())),
                        ("ephemeral-storage".into(), Quantity("64Mi".into())),
                    ])),
                    limits: Some(BTreeMap::from([
                        ("cpu".into(), Quantity("200m".into())),
                        ("memory".into(), Quantity("128Mi".into())),
                        ("ephemeral-storage".into(), Quantity("64Mi".into())),
                    ])),
                    ..Default::default()
                }),
                security_context: Some(SecurityContext {
                    allow_privilege_escalation: Some(false),
                    read_only_root_filesystem: Some(true),
                    capabilities: Some(Capabilities {
                        drop: Some(vec!["ALL".into()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            volumes: Some(vec![Volume {
                name: "job-journal".into(),
                persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                    claim_name: claim.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let deadline = tokio::time::Instant::now() + SEED_TIMEOUT;
    match pods.create(&PostParams::default(), &seed_pod).await {
        Ok(_) => {}
        Err(kube::Error::Api(err)) if err.code == 409 => {
            // A prior Failed or terminating seed pod would cause the loop below
            // to immediately observe the stale Failed status and abort bind.
            if let Ok(existing) = pods.get(&pod_name).await {
                let phase = existing.status.as_ref().and_then(|s| s.phase.as_deref());
                let stale = existing.metadata.deletion_timestamp.is_some()
                    || matches!(phase, Some("Failed"));
                if stale {
                    let _ = pods.delete(&pod_name, &DeleteParams::default()).await;
                    while tokio::time::Instant::now() < deadline {
                        match pods.get(&pod_name).await {
                            Err(kube::Error::Api(e)) if e.code == 404 => break,
                            _ => tokio::time::sleep(SEED_POLL).await,
                        }
                    }
                    match pods.create(&PostParams::default(), &seed_pod).await {
                        Ok(_) => {}
                        Err(kube::Error::Api(e)) if e.code == 409 => {}
                        Err(_) => {
                            return Err(refused(
                                "job_journal_unavailable",
                                "could not restart job journal seed pod",
                            ))
                        }
                    }
                }
            }
        }
        Err(_) => {
            return Err(refused(
                "job_journal_unavailable",
                "could not start job journal seed pod",
            ))
        }
    }

    let outcome = loop {
        match pods.get(&pod_name).await {
            Ok(p) => match p.status.and_then(|s| s.phase).as_deref() {
                Some("Succeeded") => break Ok(()),
                Some("Failed") => {
                    break Err(refused(
                        "job_journal_unavailable",
                        "job journal seed pod failed",
                    ))
                }
                _ => {}
            },
            Err(_) => {
                break Err(refused(
                    "job_journal_unavailable",
                    "lost track of job journal seed pod",
                ))
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(refused(
                "job_journal_unavailable",
                "timed out waiting for job journal seed pod",
            ));
        }
        tokio::time::sleep(SEED_POLL).await;
    };
    let _ = pods.delete(&pod_name, &DeleteParams::background()).await;
    outcome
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
    let Target::Managed {
        client,
        namespace,
        agent,
        defaults,
        env,
        ..
    } = target
    else {
        return Ok(());
    };
    if env.contains_key("BUZZ_DENY_ONLY") {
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
    let secret_name = binding_secret_name(namespace, *agent, channel_id, thread_root, &relay_url)?;
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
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
        *agent,
        &stored.scope,
        &stored.grant_tag,
        now,
    )?;
    if stored.controller != controller
        || stored.agent != *agent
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

    env.insert("BUZZ_JOB_EVENT_OWNER".into(), controller.to_hex());
    env.insert("BUZZ_JOB_EVENT_GRANT".into(), grant_json);
    env.insert("BUZZ_JOB_EVENT_SCOPE".into(), scope_json);
    env.insert("BUZZ_JOB_EVENT_SOCKET".into(), JOURNAL_SOCKET.into());
    env.insert(
        "BUZZ_JOB_EVENT_JOURNAL".into(),
        format!("{}@{}", stored.claim, stored.claim_uid),
    );
    if stored.isolated {
        env.insert("BUZZ_JOB_EVENT_ISOLATED".into(), "1".into());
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

/// Best-effort cleanup of expired job-binding Secrets and unmounted expired
/// `job-journal` PVCs in `namespace`. Never deletes a PVC referenced by any Pod.
pub(crate) async fn prune_expired(client: &Client, namespace: &str, now_unix: u64) {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    if let Ok(list) = secrets
        .list(&ListParams::default().labels(&format!("{BINDING_LABEL}=true")))
        .await
    {
        for secret in list {
            let expired = secret
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(EXPIRES_LABEL))
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|exp| exp.saturating_add(REAP_GRACE_SECS) <= now_unix);
            if expired {
                if let Some(name) = secret.metadata.name.as_deref() {
                    let _ = secrets.delete(name, &DeleteParams::background()).await;
                }
            }
        }
    }

    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), namespace);
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let Ok(pvc_list) = claims
        .list(&ListParams::default().labels(&format!("{JOURNAL_LABEL}=true")))
        .await
    else {
        return;
    };
    let Ok(pod_list) = pods.list(&ListParams::default()).await else {
        return;
    };
    let in_use: std::collections::HashSet<String> = pod_list
        .into_iter()
        .filter_map(|p| p.spec.and_then(|s| s.volumes))
        .flatten()
        .filter_map(|v| v.persistent_volume_claim.map(|c| c.claim_name))
        .collect();
    for pvc in pvc_list {
        let Some(name) = pvc.metadata.name.as_deref() else {
            continue;
        };
        if in_use.contains(name) || pvc.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let expired = pvc
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(EXPIRES_LABEL))
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|exp| exp.saturating_add(REAP_GRACE_SECS) <= now_unix);
        if expired {
            let _ = claims.delete(name, &DeleteParams::background()).await;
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
    fn journal_zone_preserves_pool_and_other_homes_and_refuses_conflicts() {
        let base = Some(BTreeMap::from([("workload".into(), "agents".into())]));
        let map = Some(r#"{"home-a":"zone-a"}"#);
        assert_eq!(seed_selector(base.clone(), "home-a", None).unwrap(), base);
        assert_eq!(seed_selector(base.clone(), "home-b", map).unwrap(), base);
        let pinned = seed_selector(base.clone(), "home-a", map).unwrap();
        let labels = pinned.as_ref().unwrap();
        assert_eq!(labels["topology.kubernetes.io/zone"], "zone-a");
        assert_eq!(labels["workload"], "agents");
        assert_eq!(
            seed_selector(pinned.clone(), "home-a", map).unwrap(),
            pinned
        );
        for bad in [
            "{",
            r#"{"home-a":"zone-b"}"#,
            r#"{"home-a":"bad/value"}"#,
            r#"{"home-a":""}"#,
        ] {
            assert!(seed_selector(pinned.clone(), "home-a", Some(bad)).is_err());
        }
        assert!(seed_selector(base, "home-a", Some(r#"{"home-a":"bad/value"}"#)).is_err());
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
        // Invalid storage class is refused.
        let mut bad_sc = test_config(&owner, Some(&ctrl));
        bad_sc["job_journal_storage_class"] = "BAD_SC".into();
        assert!(ManagerConfig::parse(&bad_sc.to_string()).is_err());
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
        .with_sandbox_defaults(defaults.clone())
        .without_job_journal_seed();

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
        };
        // Pre-insert the deterministic Bound PVC with a real UUID (simulating EKS/k3d).
        let (_, claim) =
            journal_names(&test_dev, controller.public_key(), &bind_req_1, relay).unwrap();
        let claim_uid = Uuid::new_v4();
        state.lock().unwrap().claims.insert(
            claim.clone(),
            json!({
                "apiVersion": "v1",
                "kind": "PersistentVolumeClaim",
                "metadata": {
                    "name": claim,
                    "namespace": "agent-ns-dev",
                    "uid": claim_uid.to_string(),
                    "labels": {
                        JOURNAL_LABEL: "true",
                        EXPIRES_LABEL: grant.expires_at.to_string(),
                    }
                },
                "status": {"phase": "Bound"}
            }),
        );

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

        // Configured job controller succeeds.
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
        assert_eq!(reply["claim_uid"], claim_uid.to_string());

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
        let bind_req_other = JobBindRequest {
            agent: agent.public_key(),
            channel_id,
            thread_root,
            relay_url: relay.into(),
            scope: scope_other.clone(),
            grant_tag: grant_other.to_tag().unwrap().to_vec(),
            isolated: true,
        };
        let (_, claim_other) =
            journal_names(&test_dev, controller.public_key(), &bind_req_other, relay).unwrap();
        state.lock().unwrap().claims.insert(
            claim_other.clone(),
            json!({
                "apiVersion": "v1",
                "kind": "PersistentVolumeClaim",
                "metadata": {
                    "name": claim_other,
                    "namespace": "agent-ns-dev",
                    "uid": Uuid::new_v4().to_string(),
                    "labels": { JOURNAL_LABEL: "true" }
                },
                "status": {"phase": "Bound"}
            }),
        );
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

        // Now verify `apply` + `provider::run` works uniformly for direct AND all 3 routed subscriptions!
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
                f.claims = s.claims.clone();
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

    #[test]
    fn seed_script_clears_inherited_setgid_and_satisfies_journal_check() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Simulate kubelet fsGroup=10001 setgid mount root (02770).
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o2770)).unwrap();
        let uid = Uuid::new_v4().to_string();
        let file = "a".repeat(64);
        let script = SEED_SCRIPT.replace("/run/buzz-job", &dir.path().display().to_string());
        let status = std::process::Command::new("/bin/sh")
            .args(["-ec", &script, "seed", &uid, &file])
            .status()
            .unwrap();
        assert!(status.success(), "SEED_SCRIPT failed: {status}");
        let private_mode = std::fs::symlink_metadata(dir.path().join("private"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(
            private_mode, 0o700,
            "setgid bit must be cleared on private/"
        );
        let marker = dir.path().join(format!(".claim-{uid}"));
        assert!(marker.is_file());
        let journal_path = dir.path().join("private").join(format!("{file}.json"));
        let journal_bytes = std::fs::read(&journal_path).unwrap();
        assert_eq!(journal_bytes, br#"{"next_seq":0,"pending":[]}"#);
        let journal_mode = std::fs::symlink_metadata(&journal_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(journal_mode, 0o600);
    }
}
