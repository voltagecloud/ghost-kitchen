//! Storage for a manager-authorized job. The manager pins a provisioned
//! claim, never a caller-supplied PVC name, directory or command.
use std::collections::BTreeMap;

use buzz_sdk::job_events::{ScopeGrant, ScopeIds, MAX_GRANT_LIFETIME_SECS};
use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, PersistentVolumeClaim, PersistentVolumeClaimVolumeSource,
    PodSpec, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::Api;
use nostr::Timestamp;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{config::ProviderConfig, provider::Target, sandbox::Options};

pub(crate) const PIN: &str = "BUZZ_JOB_EVENT_JOURNAL";
pub(crate) const ISOLATED: &str = "BUZZ_JOB_EVENT_ISOLATED";
const REPORTS: &str = "job-observations";
const ISOLATED_SUFFIX: &str = ":isolated-v1";
const SOCKET: &str = buzz_sdk::isolation::JOB_JOURNAL_SOCKET;
const VOLUME: &str = "job-journal";
const REFUSED: &str = "managed job journal does not match this launch";

// The journal is seeded once by the provisioner. Outbox::open would treat a
// lost file as a new attempt, so even the first start requires a real file.
// No shell interpolation of launch data. Only fixed-length digests and a
// canonical UID reach the positional arguments.
const CHECK: &str = r#"
cd /run/buzz-job
test "$(stat -c %u:%g:%a private)" = 10001:10001:700
test -d private && test ! -L private || exit 1
test -f ".claim-$1" && test ! -L ".claim-$1" || exit 1
file="private/$2.json"
test -f "$file" && test ! -L "$file" && test -s "$file" || exit 1
test "$(stat -c %u:%g:%h "$file")" = 10001:10001:1
"#;

pub(crate) struct Journal {
    claim: String,
    uid: Uuid,
    file: String,
    isolated: bool,
}

impl Journal {
    pub(crate) async fn resolve(
        target: &Target,
        cfg: &ProviderConfig,
        scope: &Options,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<Self>, &'static str> {
        let Target::Managed {
            client,
            agent,
            owner,
            env: trusted,
            defaults,
            ..
        } = target
        else {
            return Ok(None);
        };
        let isolated = match trusted.get(ISOLATED).map(String::as_str) {
            None => false,
            Some("1") if trusted.contains_key(PIN) => true,
            _ => return Err(REFUSED),
        };
        let Some(pin) = trusted.get(PIN) else {
            if trusted.get("BUZZ_JOB_EVENT_SOCKET").map(String::as_str) == Some(SOCKET) {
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
            || trusted
                .get("BUZZ_DEVELOPER_ID")
                .is_none_or(|id| id.trim().is_empty())
            || env.contains_key("BUZZ_DENY_ONLY")
            || env.get("BUZZ_JOB_EVENT_SOCKET").map(String::as_str) != Some(SOCKET)
        {
            return Err(REFUSED);
        }

        let get = |key: &str| env.get(key).ok_or(REFUSED);
        let tag: Vec<String> =
            serde_json::from_str(get("BUZZ_JOB_EVENT_GRANT")?).map_err(|_| REFUSED)?;
        let ids: ScopeIds =
            serde_json::from_str(get("BUZZ_JOB_EVENT_SCOPE")?).map_err(|_| REFUSED)?;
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

        // Match the producer's filename across renewals. Bind the PVC to
        // the wider chat context as well, independent of the grant expiry.
        let key = serde_json::to_vec(&(grant.owner, agent, ids)).map_err(|_| REFUSED)?;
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
        let claim = format!("job-{}", &hex::encode(Sha256::digest(binding))[..48]);
        let (name, raw_uid) = pin.split_once('@').ok_or(REFUSED)?;
        let uid = Uuid::parse_str(raw_uid).map_err(|_| REFUSED)?;
        if name != claim || uid.is_nil() || raw_uid != uid.to_string() {
            return Err(REFUSED);
        }
        let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), &cfg.namespace);
        let pvc = claims
            .get(&claim)
            .await
            .map_err(|_| "managed job journal unavailable")?;
        if pvc.metadata.uid.as_deref() != Some(raw_uid)
            || pvc.metadata.deletion_timestamp.is_some()
            || pvc.status.and_then(|s| s.phase).as_deref() != Some("Bound")
        {
            return Err(REFUSED);
        }
        Ok(Some(Self {
            claim,
            uid,
            file,
            isolated,
        }))
    }

    pub(crate) fn mount(&self, spec: &mut PodSpec) -> Result<(), String> {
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
        spec.volumes.get_or_insert_default().push(Volume {
            name: VOLUME.into(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: self.claim.clone(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mount = VolumeMount {
            name: VOLUME.into(),
            mount_path: "/run/buzz-job".into(),
            ..Default::default()
        };
        let agent = &mut spec.containers[0];
        agent
            .volume_mounts
            .get_or_insert_default()
            .push(mount.clone());
        let mut init = vec![Container {
            name: "check-job-journal".into(),
            image: agent.image.clone(),
            command: Some(vec!["/bin/sh".into(), "-ec".into(), CHECK.into()]),
            args: Some(vec![
                "check".into(),
                self.uid.to_string(),
                self.file.clone(),
            ]),
            volume_mounts: Some(vec![VolumeMount {
                read_only: Some(true),
                ..mount
            }]),
            resources: agent.resources.clone(),
            security_context: agent.security_context.clone(),
            ..Default::default()
        }];
        if self.isolated {
            // Keep the journal guard first. A native sidecar stops when the agent
            // exits so a finished job cannot hold its subscription indefinitely.
            let mut tools = spec.containers.pop().ok_or(REFUSED)?;
            tools.restart_policy = Some("Always".into());
            init.push(tools);
        }
        spec.init_containers = Some(init);
        Ok(())
    }

    pub(crate) fn check_previous(pin: &str, next: Option<&Self>) -> Result<(), &'static str> {
        // The previous launch owns the isolation requirement. A manager that
        // lost its settings must not restore this workspace with relay keys.
        let (claim, _) = pin.split_once('@').ok_or(REFUSED)?;
        let same_claim =
            next.is_some_and(|journal| claim == format!("job-journal-v1:{}", journal.claim));
        if (pin.ends_with(ISOLATED_SUFFIX) || same_claim)
            && next.is_none_or(|journal| pin != journal.intent())
        {
            return Err(REFUSED);
        }
        Ok(())
    }

    pub(crate) fn intent(&self) -> String {
        let mode = if self.isolated { ISOLATED_SUFFIX } else { "" };
        format!("job-journal-v1:{}@{}{mode}", self.claim, self.uid)
    }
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
        || actual.volumes != expected.volumes
        || actual.security_context != expected.security_context
        // An in-place restart can skip the successful init guard and keep
        // the original Pod UID. Recovery must always create a new Pod.
        || actual.restart_policy != expected.restart_policy
        || actual.active_deadline_seconds != expected.active_deadline_seconds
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
