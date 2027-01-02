//! Storage for a manager-authorized job. The manager pins a deterministic
//! binding hash, and the Pod backs `/run/buzz-job` with a provider-only
//! in-memory `emptyDir` (never mounted in `tools`, never a caller-supplied PVC).
use std::collections::BTreeMap;

use buzz_sdk::job_events::{ScopeGrant, ScopeIds, MAX_GRANT_LIFETIME_SECS};
use buzz_sdk::workflow_draft::{
    ExpectedLaunch, NormalizedWorkflowDraftScope, NormalizedWorkflowProposal,
};
use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, KeyToPath, PodSpec, Secret, SecretVolumeSource, Volume,
    VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::ResourceExt;
use nostr::{EventId, Timestamp};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    config::ProviderConfig,
    lifecycle::{is_checkpoint_key, SANDBOX_BINDING_VERSION},
    naming::{self, AgentIdentity},
    provider::Target,
    sandbox::{Options, Recovery, RecoveryMode},
    wire::{ErrorCode, ProviderError},
};

pub(crate) const PIN: &str = "BUZZ_JOB_EVENT_JOURNAL";
pub(crate) const ISOLATED: &str = "BUZZ_JOB_EVENT_ISOLATED";
pub(crate) const INGEST_URL: &str = "BUZZ_JOB_EVENT_INGEST_URL";
pub(crate) const INGEST_TOKEN_FILE: &str = "BUZZ_JOB_EVENT_INGEST_TOKEN_FILE";
pub(crate) const INGEST_TOKEN: &str = "BUZZ_JOB_EVENT_INGEST_TOKEN";
/// Manager-only secret material for creating the per-Sandbox `0400` ingest
/// token Secret; always stripped in `Target::confine` before `envFrom`.
pub(crate) const INGEST_TOKEN_DATA: &str = "BUZZ_JOB_EVENT_INGEST_TOKEN_DATA";
/// Manager-only prior-attempt journal pin, session, attempt, and checkpoint key
/// for verified cross-attempt direct checkpoint recovery; always stripped in
/// `Target::confine` before `envFrom`.
pub(crate) const PRIOR_PIN: &str = "BUZZ_JOB_EVENT_PRIOR_JOURNAL";
pub(crate) const PRIOR_SESSION: &str = "BUZZ_JOB_EVENT_PRIOR_SESSION";
pub(crate) const PRIOR_ATTEMPT: &str = "BUZZ_JOB_EVENT_PRIOR_ATTEMPT";
pub(crate) const PRIOR_CHECKPOINT_KEY: &str = "BUZZ_JOB_EVENT_PRIOR_CHECKPOINT_KEY";
const REPORTS: &str = "job-observations";
const INGEST_VOLUME: &str = "job-ingest-token";
const ISOLATED_SUFFIX: &str = ":isolated-v1";
const HTTP_INGEST_SUFFIX: &str = ":http-ingest-v1";
const INTENT_V2_PREFIX: &str = "job-journal-v2:";
const INTENT_V1_PREFIX: &str = "job-journal-v1:";
const SOCKET: &str = buzz_sdk::isolation::JOB_JOURNAL_SOCKET;
const VOLUME: &str = "job-journal";
const JOURNAL_SIZE_LIMIT: &str = "4Mi";
const MAX_INGEST_URL_BYTES: usize = 2048;
const MAX_INGEST_TOKEN_BYTES: usize = 4096;
const REFUSED: &str = "managed job journal does not match this launch";
pub(crate) const WORKFLOW_DRAFT: &str = buzz_sdk::isolation::JOB_WORKFLOW_DRAFT_ENV;
pub(crate) const WORKFLOW_PROPOSAL: &str = buzz_sdk::isolation::JOB_WORKFLOW_PROPOSAL_ENV;
const WORKFLOW_PROPOSAL_SUFFIX: &str = ":workflow-proposal-v1";

/// Validate that `prior` and `next` are canonical positive base-10 attempt
/// numbers (`"1"`, `"2"`, ...) where `next` is the immediate next attempt
/// (`prior + 1`).
pub fn is_immediate_next_attempt(prior: &str, next: &str) -> bool {
    let parse = |raw: &str| -> Option<u64> {
        if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        raw.parse::<u64>().ok().filter(|&n| n >= 1)
    };
    match (parse(prior), parse(next)) {
        (Some(p), Some(n)) => p.checked_add(1) == Some(n),
        _ => false,
    }
}

fn format_intent(pin: &str, isolated: bool, has_ingest_token: bool) -> String {
    let mode = if isolated { ISOLATED_SUFFIX } else { "" };
    let ingest = if has_ingest_token {
        HTTP_INGEST_SUFFIX
    } else {
        ""
    };
    format!("{INTENT_V2_PREFIX}{pin}{mode}{ingest}")
}

pub(crate) fn is_valid_ingest_url(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > MAX_INGEST_URL_BYTES
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        || raw.contains('#')
    {
        return false;
    }
    let Some(rest) = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6.is_empty() || !(tail.is_empty() || tail.starts_with(':')) {
            return false;
        }
        ipv6
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    !host.is_empty()
}

fn validate_journal_workflow_draft(
    raw_wf: &str,
    isolated: bool,
    env: &BTreeMap<String, String>,
    owner: &nostr::PublicKey,
    ids: &ScopeIds,
    max_expires: Option<u64>,
    now: u64,
) -> Result<(), &'static str> {
    if !isolated
        || env.contains_key("BUZZ_JOB_EVENT_REVISION")
        || env.contains_key("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION")
        || env.contains_key("BUZZ_JOB_EVENT_PARENT_PR")
        || env.contains_key("BUZZ_JOB_EVENT_READ_ONLY")
        || env.contains_key("BUZZ_JOB_EVENT_REVIEW_PR")
        || env.contains_key(WORKFLOW_PROPOSAL)
    {
        return Err(REFUSED);
    }
    let repo = env.get("BUZZ_JOB_EVENT_REPOSITORY").ok_or(REFUSED)?;
    let parsed: NormalizedWorkflowDraftScope = serde_json::from_str(raw_wf).map_err(|_| REFUSED)?;
    parsed
        .validate(owner, &ids.run, repo, max_expires, now)
        .map_err(|_| REFUSED)
}

#[allow(clippy::too_many_arguments)]
fn validate_journal_workflow_proposal(
    raw_prop: &str,
    isolated: bool,
    env: &BTreeMap<String, String>,
    owner: &nostr::PublicKey,
    agent: &nostr::PublicKey,
    channel_id: &str,
    thread_root: &str,
    ids: &ScopeIds,
    max_expires: Option<u64>,
    now: u64,
) -> Result<(), &'static str> {
    if !isolated
        || env.contains_key("BUZZ_JOB_EVENT_REVISION")
        || env.contains_key("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION")
        || env.contains_key("BUZZ_JOB_EVENT_PARENT_PR")
        || env.contains_key("BUZZ_JOB_EVENT_READ_ONLY")
        || env.contains_key("BUZZ_JOB_EVENT_REVIEW_PR")
        || env.contains_key(WORKFLOW_DRAFT)
        || env
            .keys()
            .any(|k| k.eq_ignore_ascii_case("ORDER_UP_PUBLISH_POLICY"))
    {
        return Err(REFUSED);
    }
    let developer = env
        .get("BUZZ_DEVELOPER_ID")
        .map(String::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or(REFUSED)?;
    let repo = env.get("BUZZ_JOB_EVENT_REPOSITORY").ok_or(REFUSED)?;
    let channel_uuid = Uuid::parse_str(channel_id).map_err(|_| REFUSED)?;
    let thread_root_id = EventId::from_hex(thread_root).map_err(|_| REFUSED)?;
    let parsed: NormalizedWorkflowProposal = serde_json::from_str(raw_prop).map_err(|_| REFUSED)?;
    parsed
        .validate(&ExpectedLaunch {
            developer,
            owner: *owner,
            agent: *agent,
            channel_id: channel_uuid,
            thread_root: thread_root_id,
            scope: ids,
            repository: repo,
            max_expires,
            now,
        })
        .map_err(|_| REFUSED)
}

pub(crate) struct TrustedJournalEnv {
    pin: Option<String>,
    isolated: Option<String>,
    ingest_token_data: Option<String>,
    prior_pin: Option<String>,
    prior_session: Option<String>,
    prior_attempt: Option<String>,
    prior_checkpoint_key: Option<String>,
    has_ingest_token: bool,
    has_ingest_url: bool,
    has_ingest_token_file: bool,
    has_job_socket: bool,
    has_developer_id: bool,
    has_workflow_draft: bool,
    has_workflow_proposal: bool,
}

impl TrustedJournalEnv {
    fn has_any_prior(&self) -> bool {
        self.prior_pin.is_some()
            || self.prior_session.is_some()
            || self.prior_attempt.is_some()
            || self.prior_checkpoint_key.is_some()
    }

    pub(crate) fn from_env_ref(env: &BTreeMap<String, String>) -> Self {
        Self {
            pin: env.get(PIN).cloned(),
            isolated: env.get(ISOLATED).cloned(),
            ingest_token_data: env.get(INGEST_TOKEN_DATA).cloned(),
            prior_pin: env.get(PRIOR_PIN).cloned(),
            prior_session: env.get(PRIOR_SESSION).cloned(),
            prior_attempt: env.get(PRIOR_ATTEMPT).cloned(),
            prior_checkpoint_key: env.get(PRIOR_CHECKPOINT_KEY).cloned(),
            has_ingest_token: env.contains_key(INGEST_TOKEN),
            has_ingest_url: env.contains_key(INGEST_URL),
            has_ingest_token_file: env.contains_key(INGEST_TOKEN_FILE),
            has_job_socket: env.get("BUZZ_JOB_EVENT_SOCKET").map(String::as_str) == Some(SOCKET),
            has_developer_id: env
                .get("BUZZ_DEVELOPER_ID")
                .is_some_and(|id| !id.trim().is_empty()),
            has_workflow_draft: env.contains_key(WORKFLOW_DRAFT),
            has_workflow_proposal: env.contains_key(WORKFLOW_PROPOSAL),
        }
    }

    pub(crate) fn extract_from_env(env: &mut BTreeMap<String, String>) -> Self {
        Self {
            pin: env.remove(PIN),
            isolated: env.remove(ISOLATED),
            ingest_token_data: env.remove(INGEST_TOKEN_DATA),
            prior_pin: env.remove(PRIOR_PIN),
            prior_session: env.remove(PRIOR_SESSION),
            prior_attempt: env.remove(PRIOR_ATTEMPT),
            prior_checkpoint_key: env.remove(PRIOR_CHECKPOINT_KEY),
            has_ingest_token: env.remove(INGEST_TOKEN).is_some(),
            has_ingest_url: env.contains_key(INGEST_URL),
            has_ingest_token_file: env.contains_key(INGEST_TOKEN_FILE),
            has_job_socket: env.get("BUZZ_JOB_EVENT_SOCKET").map(String::as_str) == Some(SOCKET),
            has_developer_id: env
                .get("BUZZ_DEVELOPER_ID")
                .is_some_and(|id| !id.trim().is_empty()),
            has_workflow_draft: env.contains_key(WORKFLOW_DRAFT),
            has_workflow_proposal: env.contains_key(WORKFLOW_PROPOSAL),
        }
    }
}

struct PriorCheckpointRecovery {
    prior_intent: String,
    session: String,
    checkpoint_key: String,
}

pub(crate) struct Journal {
    workflow_proposal_only: bool,
    pin: String,
    isolated: bool,
    ingest_token: Option<String>,
    prior_checkpoint: Option<PriorCheckpointRecovery>,
}

impl Journal {
    pub(crate) fn ingest_secret_name(generation: &str) -> String {
        format!("buzz-job-ingest-{generation}")
    }

    pub(crate) fn ingest_token(&self) -> Option<&str> {
        self.ingest_token.as_deref()
    }

    pub(crate) fn build_ingest_secret(
        identity: &AgentIdentity,
        namespace: &str,
        generation: &str,
        sandbox_name: &str,
        sandbox_uid: &str,
        token: &str,
    ) -> Secret {
        let mut labels = identity.labels();
        labels.insert(
            naming::LABEL_BINDING_VERSION.into(),
            SANDBOX_BINDING_VERSION.into(),
        );
        Secret {
            metadata: ObjectMeta {
                name: Some(Self::ingest_secret_name(generation)),
                namespace: Some(namespace.to_owned()),
                labels: Some(labels),
                annotations: Some(BTreeMap::from([(
                    naming::ANNOTATION_PUBKEY_FULL.into(),
                    identity.pubkey_hex().to_owned(),
                )])),
                owner_references: Some(vec![OwnerReference {
                    api_version: "agents.x-k8s.io/v1beta1".into(),
                    kind: "Sandbox".into(),
                    name: sandbox_name.to_owned(),
                    uid: sandbox_uid.to_owned(),
                    controller: Some(true),
                    block_owner_deletion: Some(false),
                }]),
                ..Default::default()
            },
            string_data: Some(BTreeMap::from([(
                buzz_sdk::isolation::JOB_INGEST_TOKEN_KEY.into(),
                token.to_owned(),
            )])),
            immutable: Some(true),
            type_: Some("Opaque".into()),
            ..Default::default()
        }
    }

    pub(crate) fn check_ingest_secret(
        secret: &Secret,
        identity: &AgentIdentity,
        sandbox_uid: &str,
        token: &str,
    ) -> Result<(), ProviderError> {
        let owner_ok = secret
            .owner_references()
            .iter()
            .any(|owner| owner.uid == sandbox_uid && owner.kind == "Sandbox");
        let pubkey_ok = secret
            .annotations()
            .get(naming::ANNOTATION_PUBKEY_FULL)
            .map(String::as_str)
            == Some(identity.pubkey_hex());
        let token_ok = secret
            .data
            .as_ref()
            .and_then(|data| data.get(buzz_sdk::isolation::JOB_INGEST_TOKEN_KEY))
            .map(|value| value.0.as_slice())
            == Some(token.as_bytes());
        if secret.immutable != Some(true) || !owner_ok || !pubkey_ok || !token_ok {
            return Err(ProviderError::refused(
                ErrorCode::CredentialsMismatch,
                "Sandbox ingest credentials belong to a different Sandbox or token",
            ));
        }
        Ok(())
    }

    pub(crate) fn resolve(
        target: &Target,
        trusted: Option<&TrustedJournalEnv>,
        cfg: &ProviderConfig,
        scope: &Options,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(managed) = target.as_managed() else {
            return Ok(None);
        };
        let Some(trusted) = trusted else {
            return Ok(None);
        };
        let agent = &managed.agent;
        let owner = &managed.owner;
        let defaults = managed.defaults;
        let isolated = match trusted.isolated.as_deref() {
            None => false,
            Some("1") if trusted.pin.is_some() => true,
            _ => return Err(REFUSED),
        };
        let Some(pin) = trusted.pin.as_deref() else {
            if trusted.has_job_socket
                || trusted.has_ingest_url
                || trusted.has_ingest_token_file
                || trusted.ingest_token_data.is_some()
                || trusted.has_ingest_token
                || trusted.has_any_prior()
            {
                return Err(REFUSED);
            }
            if trusted.has_workflow_draft || trusted.has_workflow_proposal {
                return Err(REFUSED);
            }
            return Ok(None);
        };
        let Options::Thread {
            channel_id,
            thread_root,
            ..
        } = scope
        else {
            return Err(REFUSED);
        };
        if !cfg.pod_options.tool_isolation
            || cfg.pod_options.enable_subagents
            || defaults.get("image").and_then(|v| v.as_str()) != Some(cfg.image.as_str())
            || !trusted.has_developer_id
            || env.contains_key("BUZZ_DENY_ONLY")
            || env.contains_key(INGEST_TOKEN)
            || env.get("BUZZ_JOB_EVENT_SOCKET").map(String::as_str) != Some(SOCKET)
        {
            return Err(REFUSED);
        }

        let get = |key: &str| env.get(key).ok_or(REFUSED);
        let ids: ScopeIds =
            serde_json::from_str(get("BUZZ_JOB_EVENT_SCOPE")?).map_err(|_| REFUSED)?;
        ids.validate().map_err(|_| REFUSED)?;

        let ingest_url = env.get(INGEST_URL).map(String::as_str);
        let ingest_token = match ingest_url {
            Some(url) => {
                if !is_valid_ingest_url(url)
                    || env.get(INGEST_TOKEN_FILE).map(String::as_str)
                        != Some(buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH)
                {
                    return Err(REFUSED);
                }
                let raw = trusted
                    .ingest_token_data
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= MAX_INGEST_TOKEN_BYTES)
                    .ok_or(REFUSED)?;
                Some(raw.to_owned())
            }
            None => {
                if env.contains_key(INGEST_TOKEN_FILE) || trusted.ingest_token_data.is_some() {
                    return Err(REFUSED);
                }
                None
            }
        };

        let workflow_draft = env.get(WORKFLOW_DRAFT).map(String::as_str);
        let workflow_proposal = env.get(WORKFLOW_PROPOSAL).map(String::as_str);
        if workflow_draft.is_some() && workflow_proposal.is_some() {
            return Err(REFUSED);
        }
        let workflow_pin = if workflow_draft.is_some() || workflow_proposal.is_some() {
            let wf_pin = resolve_workflow_pin(
                workflow_draft,
                workflow_proposal,
                isolated,
                env,
                cfg,
                owner,
                agent,
                channel_id,
                thread_root,
                &ids,
                ingest_url,
            )?;
            if pin != wf_pin {
                return Err(REFUSED);
            }
            Some(wf_pin)
        } else {
            None
        };

        let has_grant_env =
            env.contains_key("BUZZ_JOB_EVENT_GRANT") || env.contains_key("BUZZ_JOB_EVENT_OWNER");
        let grant_owner = if has_grant_env || ingest_url.is_none() {
            let tag: Vec<String> =
                serde_json::from_str(get("BUZZ_JOB_EVENT_GRANT")?).map_err(|_| REFUSED)?;
            let grant = ScopeGrant::from_tag(&tag, agent).map_err(|_| REFUSED)?;
            let now = Timestamp::now().as_secs();
            grant.check_live(now).map_err(|_| REFUSED)?;
            if grant.expires_at - now > MAX_GRANT_LIFETIME_SECS
                || grant.owner == *owner
                || grant.owner.to_hex() != *get("BUZZ_JOB_EVENT_OWNER")?
                || grant.projects.len() != 1
                || grant.ids_for(&ids.project).as_ref() != Some(&ids)
            {
                return Err(REFUSED);
            }
            Some(grant.owner)
        } else {
            None
        };
        let key_for_scope = |scope_ids: &ScopeIds| -> Result<Vec<u8>, &'static str> {
            if let Some(controller) = grant_owner {
                serde_json::to_vec(&(controller, agent, scope_ids)).map_err(|_| REFUSED)
            } else {
                let url = ingest_url.ok_or(REFUSED)?;
                serde_json::to_vec(&("http-ingest-v1", agent, scope_ids, url)).map_err(|_| REFUSED)
            }
        };
        let relay_url = get("BUZZ_RELAY_URL")?;
        let pin_for_scope = |scope_ids: &ScopeIds| -> Result<String, &'static str> {
            let key = key_for_scope(scope_ids)?;
            let file = hex::encode(Sha256::digest(key));
            let binding = serde_json::to_vec(&(
                &cfg.namespace,
                owner,
                relay_url,
                channel_id,
                thread_root,
                &file,
            ))
            .map_err(|_| REFUSED)?;
            Ok(format!(
                "job-{}",
                &hex::encode(Sha256::digest(binding))[..48]
            ))
        };

        // Bind the manager pin to the full launch context so a binding for one
        // thread, relay, or attempt can never be replayed onto another.
        let expected_pin = pin_for_scope(&ids)?;
        if pin != expected_pin {
            let workflow_matches = workflow_pin.as_deref() == Some(pin);
            if !workflow_matches {
                return Err(REFUSED);
            }
        }

        let prior_checkpoint = if trusted.has_any_prior() {
            if !matches!(
                scope.recovery(),
                Some(Recovery {
                    mode: RecoveryMode::Checkpoint,
                    ..
                })
            ) {
                return Err(REFUSED);
            }
            let (Some(prior_pin), Some(prior_session), Some(prior_attempt), Some(checkpoint_key)) = (
                trusted.prior_pin.as_deref(),
                trusted.prior_session.as_deref(),
                trusted.prior_attempt.as_deref(),
                trusted.prior_checkpoint_key.as_deref(),
            ) else {
                return Err(REFUSED);
            };
            if prior_session == ids.session
                || !is_immediate_next_attempt(prior_attempt, &ids.attempt)
                || !is_checkpoint_key(checkpoint_key)
            {
                return Err(REFUSED);
            }
            let prior_ids = ScopeIds {
                kitchen: ids.kitchen.clone(),
                run: ids.run.clone(),
                session: prior_session.to_owned(),
                attempt: prior_attempt.to_owned(),
                project: ids.project.clone(),
            };
            prior_ids.validate().map_err(|_| REFUSED)?;
            let expected_prior_pin = pin_for_scope(&prior_ids)?;
            if prior_pin != expected_prior_pin {
                return Err(REFUSED);
            }
            Some(PriorCheckpointRecovery {
                prior_intent: format_intent(&expected_prior_pin, isolated, ingest_token.is_some()),
                session: prior_session.to_owned(),
                checkpoint_key: checkpoint_key.to_owned(),
            })
        } else {
            None
        };

        Ok(Some(Self {
            workflow_proposal_only: workflow_proposal.is_some(),
            pin: workflow_pin.unwrap_or(expected_pin),
            isolated,
            ingest_token,
            prior_checkpoint,
        }))
    }

    pub(crate) fn mount(&self, spec: &mut PodSpec, generation: &str) -> Result<(), String> {
        if self.isolated {
            // The tools bridge owns its socket directory. Use a separate per-Pod
            // mount so tools cannot replace the server or forge confirmations.
            let [agent, tools] = spec.containers.as_mut_slice() else {
                return Err(REFUSED.into());
            };
            if agent.name != "agent" || tools.name != "tools" {
                return Err(REFUSED.into());
            }
            spec.volumes.get_or_insert_default().push(Volume {
                name: REPORTS.into(),
                empty_dir: Some(EmptyDirVolumeSource {
                    medium: Some("Memory".into()),
                    size_limit: Some(Quantity("1Mi".into())),
                }),
                ..Default::default()
            });
            for (container, path, read_only) in [
                (agent, buzz_sdk::isolation::OBSERVATIONS_DIR, false),
                (tools, buzz_sdk::isolation::TOOLS_OBSERVATIONS_DIR, true),
            ] {
                container
                    .volume_mounts
                    .get_or_insert_default()
                    .push(VolumeMount {
                        name: REPORTS.into(),
                        mount_path: path.into(),
                        read_only: read_only.then_some(true),
                        ..Default::default()
                    });
            }
        }
        let security = spec.security_context.as_mut().ok_or(REFUSED)?;
        security.fs_group_change_policy = Some("OnRootMismatch".into());
        // Back /run/buzz-job with a Pod-local in-memory emptyDir mounted
        // exclusively on `agent` (UID 10001), never on `tools` (UID 10002).
        spec.volumes.get_or_insert_default().push(Volume {
            name: VOLUME.into(),
            empty_dir: Some(EmptyDirVolumeSource {
                medium: Some("Memory".into()),
                size_limit: Some(Quantity(JOURNAL_SIZE_LIMIT.into())),
            }),
            ..Default::default()
        });
        let agent = spec.containers.first_mut().ok_or(REFUSED)?;
        if agent.name != "agent" {
            return Err(REFUSED.into());
        }
        agent
            .volume_mounts
            .get_or_insert_default()
            .push(VolumeMount {
                name: VOLUME.into(),
                mount_path: buzz_sdk::isolation::JOB_JOURNAL_DIR.into(),
                ..Default::default()
            });
        if self.ingest_token.is_some() {
            // Mount the per-Sandbox read-only ingest token Secret at 0400
            // exclusively on `agent` (UID 10001), NEVER on `tools` (UID 10002).
            spec.volumes.get_or_insert_default().push(Volume {
                name: INGEST_VOLUME.into(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(Self::ingest_secret_name(generation)),
                    default_mode: Some(0o400),
                    optional: Some(false),
                    items: Some(vec![KeyToPath {
                        key: buzz_sdk::isolation::JOB_INGEST_TOKEN_KEY.into(),
                        path: buzz_sdk::isolation::JOB_INGEST_TOKEN_KEY.into(),
                        mode: Some(0o400),
                    }]),
                }),
                ..Default::default()
            });
            agent
                .volume_mounts
                .get_or_insert_default()
                .push(VolumeMount {
                    name: INGEST_VOLUME.into(),
                    mount_path: buzz_sdk::isolation::JOB_INGEST_DIR.into(),
                    read_only: Some(true),
                    ..Default::default()
                });
        }
        if self.isolated {
            // A native sidecar stops when the agent exits so a finished job
            // cannot hold its subscription indefinitely.
            let mut tools = spec.containers.pop().ok_or(REFUSED)?;
            tools.restart_policy = Some("Always".into());
            spec.init_containers = Some(vec![tools]);
        }
        Ok(())
    }

    pub(crate) fn check_previous(pin: &str, next: Option<&Self>) -> Result<(), &'static str> {
        // The previous launch owns the isolation requirement. A manager that
        // lost its settings must not restore this workspace with relay keys.
        let without_proposal = pin.strip_suffix(WORKFLOW_PROPOSAL_SUFFIX).unwrap_or(pin);
        let without_ingest = without_proposal
            .strip_suffix(HTTP_INGEST_SUFFIX)
            .unwrap_or(without_proposal);
        let stripped = without_ingest
            .strip_suffix(ISOLATED_SUFFIX)
            .unwrap_or(without_ingest);
        let valid = stripped.starts_with(INTENT_V2_PREFIX)
            || (stripped.starts_with(INTENT_V1_PREFIX) && stripped.contains('@'));
        if !valid {
            return Err(REFUSED);
        }
        let same_pin = next.is_some_and(|journal| {
            stripped == format!("{INTENT_V2_PREFIX}{}", journal.pin)
                || stripped
                    .split_once('@')
                    .is_some_and(|(claim, _)| claim == format!("{INTENT_V1_PREFIX}{}", journal.pin))
        });
        let had_protected_mode = without_ingest.ends_with(ISOLATED_SUFFIX)
            || without_proposal.ends_with(HTTP_INGEST_SUFFIX)
            || pin.ends_with(WORKFLOW_PROPOSAL_SUFFIX);
        if (had_protected_mode || same_pin)
            && next.is_none_or(|journal| pin != journal.launch_intent())
        {
            return Err(REFUSED);
        }
        Ok(())
    }

    pub(crate) fn verify_recovery_source(
        previous_pin: Option<&str>,
        previous_checkpoint: Option<&str>,
        previous_job_session: Option<&str>,
        next: Option<&Self>,
    ) -> Result<(), ProviderError> {
        if let Some(prior) = next.and_then(|j| j.prior_checkpoint.as_ref()) {
            let Some(pin) = previous_pin else {
                return Err(ProviderError::refused(ErrorCode::ConfigDiffers, REFUSED));
            };
            if pin != prior.prior_intent {
                return Err(ProviderError::refused(ErrorCode::ConfigDiffers, REFUSED));
            }
            if previous_checkpoint != Some(prior.checkpoint_key.as_str()) {
                return Err(ProviderError::refused(
                    ErrorCode::ConfigDiffers,
                    "checkpoint_source.checkpoint_key does not match the ended Sandbox checkpoint",
                ));
            }
            if let Some(recorded_session) = previous_job_session {
                if recorded_session != prior.session {
                    return Err(ProviderError::refused(
                        ErrorCode::ConfigDiffers,
                        "checkpoint_source.session does not match the ended Sandbox session",
                    ));
                }
            }
            return Ok(());
        }
        if let Some(pin) = previous_pin {
            Self::check_previous(pin, next)
                .map_err(|msg| ProviderError::refused(ErrorCode::ConfigDiffers, msg))?;
        }
        Ok(())
    }

    pub(crate) fn intent(&self) -> String {
        format_intent(&self.pin, self.isolated, self.ingest_token.is_some())
    }

    pub(crate) fn launch_intent(&self) -> String {
        let base = self.intent();
        if self.workflow_proposal_only {
            format!("{base}{WORKFLOW_PROPOSAL_SUFFIX}")
        } else {
            base
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_workflow_pin(
    workflow_draft: Option<&str>,
    workflow_proposal: Option<&str>,
    isolated: bool,
    env: &BTreeMap<String, String>,
    cfg: &ProviderConfig,
    owner: &nostr::PublicKey,
    agent: &nostr::PublicKey,
    channel_id: &str,
    thread_root: &str,
    ids: &ScopeIds,
    ingest_url: Option<&str>,
) -> Result<String, &'static str> {
    let get = |key: &str| env.get(key).ok_or(REFUSED);
    let now = Timestamp::now().as_secs();
    let has_grant_env =
        env.contains_key("BUZZ_JOB_EVENT_GRANT") || env.contains_key("BUZZ_JOB_EVENT_OWNER");
    let key = if has_grant_env || ingest_url.is_none() {
        let tag: Vec<String> =
            serde_json::from_str(get("BUZZ_JOB_EVENT_GRANT")?).map_err(|_| REFUSED)?;
        let grant = ScopeGrant::from_tag(&tag, agent).map_err(|_| REFUSED)?;
        grant.check_live(now).map_err(|_| REFUSED)?;
        if grant.expires_at - now > MAX_GRANT_LIFETIME_SECS
            || grant.owner == *owner
            || grant.owner.to_hex() != *get("BUZZ_JOB_EVENT_OWNER")?
            || grant.projects.len() != 1
            || grant.ids_for(&ids.project).as_ref() != Some(ids)
        {
            return Err(REFUSED);
        }
        if let Some(raw_wf) = workflow_draft {
            validate_journal_workflow_draft(
                raw_wf,
                isolated,
                env,
                owner,
                ids,
                Some(grant.expires_at),
                now,
            )?;
            serde_json::to_vec(&("grant-wf-v1", grant.owner, agent, ids, raw_wf))
                .map_err(|_| REFUSED)?
        } else if let Some(raw_prop) = workflow_proposal {
            validate_journal_workflow_proposal(
                raw_prop,
                isolated,
                env,
                owner,
                agent,
                channel_id,
                thread_root,
                ids,
                Some(grant.expires_at),
                now,
            )?;
            serde_json::to_vec(&("grant-wf-proposal-v1", grant.owner, agent, ids, raw_prop))
                .map_err(|_| REFUSED)?
        } else {
            return Err(REFUSED);
        }
    } else {
        let url = ingest_url.ok_or(REFUSED)?;
        if let Some(raw_wf) = workflow_draft {
            validate_journal_workflow_draft(raw_wf, isolated, env, owner, ids, None, now)?;
            serde_json::to_vec(&("http-ingest-wf-v1", agent, ids, url, raw_wf))
                .map_err(|_| REFUSED)?
        } else if let Some(raw_prop) = workflow_proposal {
            validate_journal_workflow_proposal(
                raw_prop,
                isolated,
                env,
                owner,
                agent,
                channel_id,
                thread_root,
                ids,
                None,
                now,
            )?;
            serde_json::to_vec(&("http-ingest-wf-proposal-v1", agent, ids, url, raw_prop))
                .map_err(|_| REFUSED)?
        } else {
            return Err(REFUSED);
        }
    };
    let file = hex::encode(Sha256::digest(key));
    let binding = serde_json::to_vec(&(
        &cfg.namespace,
        owner,
        get("BUZZ_RELAY_URL")?,
        channel_id,
        thread_root,
        &file,
    ))
    .map_err(|_| REFUSED)?;
    Ok(format!(
        "job-{}",
        &hex::encode(Sha256::digest(binding))[..48]
    ))
}

// The API omits an empty EnvVar.value (e.g. the isolated agent's empty
// core.askPass setting). Keep the entry, order and value source mandatory.
fn same_environment(actual: &Container, expected: &Container) -> bool {
    let actual = actual.env.as_deref().unwrap_or_default();
    let expected = expected.env.as_deref().unwrap_or_default();
    actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(a, b)| {
            a.name == b.name
                && a.value_from == b.value_from
                && a.value.as_deref().unwrap_or_default() == b.value.as_deref().unwrap_or_default()
        })
}

// Re-render from trusted launch inputs, not from live Sandbox annotations.
// Compare the mounts in full: an unrelated nested mount could hide a valid
// journal. Ignore API defaults such as imagePullPolicy and scheduling fields.
pub(crate) fn verify(
    actual: Option<&PodSpec>,
    expected: Option<&PodSpec>,
) -> Result<(), &'static str> {
    let actual = actual.ok_or(REFUSED)?;
    let expected = expected.ok_or(REFUSED)?;
    let matches = |a: &[Container], b: &[Container]| {
        a.len() == b.len()
            && a.iter().zip(b).all(|(a, b)| {
                a.name == b.name
                    && a.image == b.image
                    && a.command == b.command
                    && a.args == b.args
                    && a.restart_policy == b.restart_policy
                    && a.security_context == b.security_context
                    && a.volume_mounts == b.volume_mounts
                    && same_environment(a, b)
                    && a.env_from == b.env_from
                    && a.lifecycle == b.lifecycle
            })
    };
    if !matches(&actual.containers, &expected.containers)
        || !matches(
            actual.init_containers.as_deref().unwrap_or_default(),
            expected.init_containers.as_deref().unwrap_or_default(),
        )
        || actual.service_account_name.as_deref().unwrap_or("default") != expected.service_account_name.as_deref().unwrap_or("default")
        || actual.volumes != expected.volumes
        || actual.security_context != expected.security_context
        // Recovery must always create a new Pod with a fresh Pod UID.
        || actual.restart_policy != expected.restart_policy
        || actual.active_deadline_seconds != expected.active_deadline_seconds
        // Kubernetes defaults hostUsers to true when the field is absent.
        || actual.host_users.unwrap_or(true) != expected.host_users.unwrap_or(true)
        || actual.host_pid.unwrap_or_default()
        || actual.host_ipc.unwrap_or_default()
        || actual.host_network.unwrap_or_default()
        || actual.share_process_namespace.unwrap_or_default()
        || actual.automount_service_account_token != Some(false)
        || actual.ephemeral_containers.is_some()
    {
        return Err(REFUSED);
    }
    Ok(())
}

#[cfg(test)]
#[path = "job_journal_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "job_journal_workflow_tests.rs"]
mod workflow_tests;
