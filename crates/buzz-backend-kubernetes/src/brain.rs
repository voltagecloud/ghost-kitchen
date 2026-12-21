//! Only a native sidecar gets the projected workload identity. It has no
//! writable directory in common with the agent, tools or checkpoint storage.
use crate::pod;
use k8s_openapi::api::core::v1::{
    Capabilities, ConfigMapVolumeSource, Container, EmptyDirVolumeSource, PodSpec,
    ResourceRequirements, SecurityContext, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

fn mount_at(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.into(),
        mount_path: path.into(),
        read_only: read_only.then_some(true),
        ..Default::default()
    }
}

pub(super) fn mount(spec: &mut PodSpec, image: &str) {
    spec.volumes.get_or_insert_default().extend([
        pod::workload_token_volume("brain-identity"),
        Volume {
            name: "brain-code".into(),
            config_map: Some(ConfigMapVolumeSource {
                name: "brain-cli".into(),
                default_mode: Some(0o644),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "brain-notes".into(),
            empty_dir: Some(EmptyDirVolumeSource {
                size_limit: Some(Quantity("300Mi".into())),
                ..Default::default()
            }),
            ..Default::default()
        },
    ]);
    for container in &mut spec.containers {
        container
            .volume_mounts
            .get_or_insert_default()
            .push(mount_at("brain-notes", "/opt/voltage-brain", true));
    }
    let resources = |cpu: &str, memory: &str, storage: &str| {
        [
            ("cpu".into(), Quantity(cpu.into())),
            ("memory".into(), Quantity(memory.into())),
            ("ephemeral-storage".into(), Quantity(storage.into())),
        ]
        .into()
    };
    spec.init_containers
        .get_or_insert_default()
        .push(Container {
            name: "brain-reader".into(),
            image: Some(image.into()),
            restart_policy: Some("Always".into()),
            command: Some(
                [
                    "/usr/bin/python3",
                    "-BsE",
                    "/opt/brain/mirror.py",
                    "--session",
                ]
                .map(String::from)
                .to_vec(),
            ),
            volume_mounts: Some(vec![
                mount_at("brain-identity", "/var/run/secrets/buzz-cluster", true),
                mount_at("brain-code", "/opt/brain", true),
                mount_at("brain-notes", "/cache", false),
            ]),
            resources: Some(ResourceRequirements {
                requests: Some(resources("20m", "48Mi", "32Mi")),
                limits: Some(resources("300m", "128Mi", "300Mi")),
                ..Default::default()
            }),
            security_context: Some(SecurityContext {
                run_as_non_root: Some(true),
                allow_privilege_escalation: Some(false),
                read_only_root_filesystem: Some(true),
                capabilities: Some(Capabilities {
                    drop: Some(vec!["ALL".into()]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use nostr::nips::nip19::ToBech32;

    #[test]
    fn only_enrolled_runners_get_read_only_files_and_no_extra_credentials() {
        let keys = nostr::Keys::generate();
        let identity =
            naming::AgentIdentity::from_nsec(&keys.secret_key().to_bech32().unwrap()).unwrap();
        for (sa, routed, isolated, enabled) in [
            ("runner", true, false, true),
            ("runner", true, true, true),
            ("denied", true, false, false),
            ("runner", false, false, false),
        ] {
            let mut options = json!({
                "namespace":"dev", "service_account":sa,
                "image":format!("example.com/agent@sha256:{}", "a".repeat(64)),
                "pod_options":{
                    "tool_isolation":isolated,
                    "eks_irsa":{"region":"us-west-2","roles":{"dev/runner":"role","dev/denied":"other"}},
                    "brain_reader_accounts":["other/denied","dev/runner"]
                }
            });
            if routed {
                options["codex_account"] = json!("a".repeat(26));
            }
            let cfg = crate::config::parse(&options).unwrap();
            let fps = Fingerprints::new(&cfg, &BTreeMap::new());
            options["pod_options"]
                .as_object_mut()
                .unwrap()
                .remove("brain_reader_accounts");
            let plain = crate::config::parse(&options).unwrap();
            assert_eq!(
                fps.current != Fingerprints::new(&plain, &BTreeMap::new()).current,
                enabled
            );
            let pod = session_pod(&identity, &cfg, "session", &fps).unwrap();
            let spec = pod.spec.unwrap();
            assert_eq!(spec.automount_service_account_token, Some(false));
            assert_eq!(spec.containers.len(), if isolated { 2 } else { 1 });
            for c in &spec.containers {
                let mounts = c.volume_mounts.as_ref().unwrap();
                assert!(!mounts
                    .iter()
                    .any(|m| m.name == "brain-identity" || m.name == "brain-code"));
                let notes = mounts.iter().find(|m| m.name == "brain-notes");
                assert_eq!(notes.is_some(), enabled);
                if let Some(m) = notes {
                    assert_eq!(m.read_only, Some(true));
                    assert_eq!(m.mount_path, "/opt/voltage-brain");
                }
            }
            assert_eq!(spec.init_containers.is_some(), enabled);
            if enabled {
                let reader = &spec.init_containers.as_ref().unwrap()[0];
                assert_eq!(reader.restart_policy.as_deref(), Some("Always"));
                assert!(reader.env_from.is_none() && reader.env.is_none());
                let mounts = reader.volume_mounts.as_ref().unwrap();
                assert_eq!(mounts.len(), 3);
                assert!(mounts
                    .iter()
                    .any(|m| m.name == "brain-identity" && m.read_only == Some(true)));
                assert_eq!(
                    pod.metadata.annotations.unwrap()["eks.amazonaws.com/skip-containers"],
                    "agent,tools,brain-reader"
                );
            }
        }
    }
}
