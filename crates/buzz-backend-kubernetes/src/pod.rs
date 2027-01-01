//! Pod and Secret construction (spec §Pod shape, §K8s Secrets).
//!
//! The builder is pure: it turns resolved inputs into API objects and performs
//! no I/O, so every normative field is a unit assertion.

use crate::config::{
    ProviderConfig, CLAUDE_ACCOUNT_CLAIM_PREFIX, CLAUDE_ACCOUNT_LABEL, CLAUDE_ACCOUNT_PATH,
    GIT_MIRROR_DIR_ENV, GIT_MIRROR_MOUNT_PATH, PROFILE_FILE_ENV, PROFILE_FILE_PATH,
    PROFILE_MOUNT_PATH, RESTART_POLICY, RUN_AS_GID, RUN_AS_UID, TERMINATION_GRACE_SECONDS,
    TOOLS_RUN_AS_UID, TOOLS_SOCKET_DIR, TOOLS_SOCKET_PATH, WORKSPACE_PATH,
};
use crate::intent::{Fingerprint, IntentTemplate};
use crate::naming::{
    AgentIdentity, ANNOTATION_CREATE_INTENT, ANNOTATION_IMAGE, ANNOTATION_PUBKEY_FULL,
};
use k8s_openapi::api::core::v1::{
    Capabilities, ConfigMapProjection, Container, DownwardAPIProjection, DownwardAPIVolumeFile,
    EmptyDirVolumeSource, EnvFromSource, EnvVar, KeyToPath, ObjectFieldSelector,
    PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec, ProjectedVolumeSource,
    ResourceRequirements, SeccompProfile, Secret, SecretEnvSource, SecretVolumeSource,
    SecurityContext, ServiceAccountTokenProjection, Volume, VolumeMount, VolumeProjection,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use std::collections::BTreeMap;

/// Volume name for the agent's writable workspace.
const WORKSPACE_VOLUME: &str = "workspace";

/// The container name. Fixed: log and exec tooling addresses it by name.
const CONTAINER_NAME: &str = "agent";

/// Where an orchestrating agent finds its sub-agent credentials (§Sub-agents):
/// `token`, `ca.crt`, and `namespace`. Deliberately not the default
/// ServiceAccount path, so tools do not pick the token up implicitly.
pub const SUBAGENT_TOKEN_PATH: &str = "/var/run/secrets/buzz-subagents";
/// Lifetime of the projected token; the kubelet rotates it before expiry.
pub const SUBAGENT_TOKEN_SECONDS: i64 = 600;
const SUBAGENT_TOKEN_VOLUME: &str = "subagent-token";
/// Volume name of a Claude subscription runner's account directory.
const CLAUDE_ACCOUNT_VOLUME: &str = "claude-account";
/// Volume name for a projected developer profile Secret (provider-only).
const PROFILE_SECRET_VOLUME: &str = "buzz-profile";
/// Volume name for a read-only cluster bare Git mirror PVC (provider-only).
const GIT_MIRROR_VOLUME: &str = "buzz-git-mirror";
/// Volume name and mount path for an optional memory-backed `/dev/shm`.
const SHM_VOLUME: &str = "dshm";
const TOOLS_SHM_VOLUME: &str = "tools-dshm";
const SHM_PATH: &str = "/dev/shm";

/// Container, volume and mount names for tool isolation.
const TOOLS_CONTAINER_NAME: &str = "tools";
const TOOLS_SOCKET_VOLUME: &str = "tools-socket";
/// Provider-only mounts that shadow the shared workspace's login directories.
const PROVIDER_PRIVATE_MOUNTS: [(&str, &str); 4] = [
    ("provider-codex", "/home/agent/.codex"),
    ("provider-claude", "/home/agent/.claude"),
    ("provider-gemini", "/home/agent/.gemini"),
    ("provider-grok", "/home/agent/.grok"),
];

/// Provider-only HOME under tool isolation. It is a separate emptyDir the tools
/// container does not mount, so `~/.gitconfig` and the like cannot be planted.
const PROVIDER_HOME_VOLUME: &str = "provider-home";
const PROVIDER_HOME_PATH: &str = buzz_sdk::isolation::PROVIDER_HOME_PATH;
/// Git settings the provider's git runs with. `GIT_CONFIG_COUNT` entries are
/// command-line scope and win over the workspace's `.git/config`, which tools
/// can write: no fsmonitor, hooks, credential helper, ssh command, pager,
/// editor, askpass, external diff/attributes/LFS filters, or external protocol helpers.
const PROVIDER_GIT_CONFIG: [(&str, &str); 13] = [
    ("core.fsmonitor", "false"),
    ("core.hooksPath", "/dev/null"),
    ("credential.helper", ""),
    ("core.sshCommand", "ssh"),
    ("core.pager", "cat"),
    ("core.editor", "true"),
    ("core.askPass", ""),
    ("protocol.ext.allow", "never"),
    ("diff.external", ""),
    ("core.attributesFile", "/dev/null"),
    ("filter.lfs.clean", ""),
    ("filter.lfs.smudge", ""),
    ("filter.lfs.process", ""),
];

/// Environment that gives the provider its own HOME, Claude config directory
/// (which holds `~/.claude.json`) and git configuration, none of it writable
/// by tools. A Claude account runner keeps its account directory.
fn provider_home_env(has_claude_account: bool) -> Vec<EnvVar> {
    let var = |name: &str, value: &str| EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    };
    let mut env = vec![
        var("HOME", PROVIDER_HOME_PATH),
        var(
            "GIT_CONFIG_GLOBAL",
            &format!("{PROVIDER_HOME_PATH}/.gitconfig"),
        ),
        var("GIT_CONFIG_NOSYSTEM", "1"),
        var("GIT_CONFIG_COUNT", &PROVIDER_GIT_CONFIG.len().to_string()),
    ];
    for (i, (key, value)) in PROVIDER_GIT_CONFIG.iter().enumerate() {
        env.push(var(&format!("GIT_CONFIG_KEY_{i}"), key));
        env.push(var(&format!("GIT_CONFIG_VALUE_{i}"), value));
    }
    if !has_claude_account {
        env.push(var("CLAUDE_CONFIG_DIR", "/home/agent/.claude"));
    }
    env
}

/// `PATH` of the tools container. Excludes `/opt/buzz-heavy/bin` so builds run
/// ungated and container memory/cgroup limits bound resource usage instead of
/// a node-local FIFO TCP lock. The image's `ENV PATH` cannot be read from
/// here, so this must track the non-heavy-gate entries in
/// `voltage/images/buzz-agent/Dockerfile` (the tools container omits the
/// image's sbin directories on purpose).
const TOOLS_PATH: &str = "/opt/buzz-runtimes/node_modules/.bin:/usr/local/bin:/usr/bin:/bin";

/// Container-level `Localhost` seccomp override when configured; `None`
/// inherits the Pod-level `RuntimeDefault` profile.
fn container_seccomp_profile(cfg: &ProviderConfig) -> Option<SeccompProfile> {
    cfg.pod_options
        .seccomp_localhost_profile
        .as_ref()
        .map(|profile| SeccompProfile {
            type_: "Localhost".to_string(),
            localhost_profile: Some(profile.clone()),
        })
}

/// Container-level `procMount` when explicitly configured.
fn container_proc_mount(cfg: &ProviderConfig) -> Option<String> {
    cfg.pod_options
        .proc_mount
        .map(|mode| mode.as_str().to_string())
}

/// Tools container for `pod_options.tool_isolation`: own UID, no
/// credential environment, no account or token volume, only the workspace and
/// the socket directory (plus optional `/dev/shm`). Pure; each property is a
/// unit assertion.
fn tools_container(cfg: &ProviderConfig, resources: &ResourceRequirements) -> Container {
    let env = |name: &str, value: &str| EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        ..Default::default()
    };
    let mut mounts = vec![
        VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_PATH.to_string(),
            ..Default::default()
        },
        VolumeMount {
            name: TOOLS_SOCKET_VOLUME.to_string(),
            mount_path: TOOLS_SOCKET_DIR.to_string(),
            ..Default::default()
        },
    ];
    if cfg.pod_options.shm_size_limit.is_some() {
        mounts.push(VolumeMount {
            name: TOOLS_SHM_VOLUME.to_string(),
            mount_path: SHM_PATH.to_string(),
            ..Default::default()
        });
    }
    Container {
        name: TOOLS_CONTAINER_NAME.to_string(),
        image: Some(cfg.image.as_str().to_string()),
        command: Some(vec!["/usr/local/bin/buzz-tools-bridge".to_string()]),
        working_dir: Some(WORKSPACE_PATH.to_string()),
        // No `env_from`: the per-attempt Secret holds the provider's
        // environment. Everything here is an explicit, non-secret value.
        env: Some(vec![
            env("HOME", WORKSPACE_PATH),
            env("LANG", "C.UTF-8"),
            env("PATH", TOOLS_PATH),
            env("PLAYWRIGHT_BROWSERS_PATH", "/opt/playwright-browsers"),
            env("WALKTHROUGH_CACHE", "/opt/walkthrough-video"),
            env("BUZZ_TOOLS_SOCKET", TOOLS_SOCKET_PATH),
        ]),
        resources: Some(resources.clone()),
        volume_mounts: Some(mounts),
        security_context: Some(SecurityContext {
            run_as_user: Some(TOOLS_RUN_AS_UID),
            run_as_group: Some(RUN_AS_GID + 1),
            run_as_non_root: Some(true),
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            seccomp_profile: container_seccomp_profile(cfg),
            proc_mount: container_proc_mount(cfg),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A short-lived API token. Only mount in the container that needs it.
pub(super) fn workload_token_volume(name: &str) -> Volume {
    Volume {
        name: name.to_string(),
        projected: Some(ProjectedVolumeSource {
            default_mode: Some(0o644),
            sources: Some(vec![
                VolumeProjection {
                    service_account_token: Some(ServiceAccountTokenProjection {
                        path: "token".to_string(),
                        expiration_seconds: Some(SUBAGENT_TOKEN_SECONDS),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                VolumeProjection {
                    config_map: Some(ConfigMapProjection {
                        name: "kube-root-ca.crt".to_string(),
                        items: Some(vec![KeyToPath {
                            key: "ca.crt".to_string(),
                            path: "ca.crt".to_string(),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                VolumeProjection {
                    downward_api: Some(DownwardAPIProjection {
                        items: Some(vec![DownwardAPIVolumeFile {
                            path: "namespace".to_string(),
                            field_ref: Some(ObjectFieldSelector {
                                api_version: Some("v1".to_string()),
                                field_path: "metadata.namespace".to_string(),
                            }),
                            ..Default::default()
                        }]),
                    }),
                    ..Default::default()
                },
            ]),
        }),
        ..Default::default()
    }
}

/// Build the per-attempt Secret holding the resolved environment.
///
/// `immutable: true` — the Secret is written once per attempt and never
/// updated, which is what lets the pod's `envFrom` reference be treated as an
/// atomic binding to this exact payload (§K8s Secrets).
pub fn build_secret(
    identity: &AgentIdentity,
    namespace: &str,
    generation: &str,
    env: BTreeMap<String, String>,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(identity.secret_name(generation)),
            namespace: Some(namespace.to_string()),
            labels: Some(identity.labels()),
            annotations: Some(
                [(
                    ANNOTATION_PUBKEY_FULL.to_string(),
                    identity.pubkey_hex().to_string(),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        },
        string_data: Some(env),
        immutable: Some(true),
        ..Default::default()
    }
}

/// Build the pod for one create attempt.
///
/// The `fingerprint` is computed from [`intent_template`] over a type that
/// cannot contain the generation or any Secret value, so it is stable across
/// attempts of the same configuration.
pub fn build_pod(
    identity: &AgentIdentity,
    cfg: &ProviderConfig,
    generation: &str,
    fingerprint: &Fingerprint,
) -> Pod {
    let annotations: BTreeMap<String, String> = [
        (
            ANNOTATION_PUBKEY_FULL.to_string(),
            identity.pubkey_hex().to_string(),
        ),
        (
            ANNOTATION_CREATE_INTENT.to_string(),
            fingerprint.as_str().to_string(),
        ),
        (ANNOTATION_IMAGE.to_string(), cfg.image.as_str().to_string()),
    ]
    .into_iter()
    .collect();

    let mut requests: BTreeMap<String, Quantity> = [
        (
            "cpu".to_string(),
            Quantity(cfg.resources.cpu_request.clone()),
        ),
        (
            "memory".to_string(),
            Quantity(cfg.resources.memory_request.clone()),
        ),
    ]
    .into_iter()
    .collect();
    let mut limits: BTreeMap<String, Quantity> = [(
        "memory".to_string(),
        Quantity(cfg.resources.memory_limit.clone()),
    )]
    .into_iter()
    .collect();
    if let Some(cpu_limit) = &cfg.resources.cpu_limit {
        limits.insert("cpu".to_string(), Quantity(cpu_limit.clone()));
    }

    if let Some(value) = &cfg.pod_options.ephemeral_storage_request {
        requests.insert("ephemeral-storage".into(), Quantity(value.clone()));
    }
    if let Some(value) = &cfg.pod_options.ephemeral_storage_limit {
        limits.insert("ephemeral-storage".into(), Quantity(value.clone()));
    }

    let resources = ResourceRequirements {
        requests: Some(requests),
        limits: Some(limits),
        ..Default::default()
    };
    let mounts_claude_volume = cfg.claude_account.is_some() && cfg.claude_account_volume;
    let container = Container {
        name: CONTAINER_NAME.to_string(),
        image: Some(cfg.image.as_str().to_string()),
        // No `command`/`args`: the image's entrypoint execs the harness as
        // PID 1 (§Entrypoint). Overriding it here would be how a provider
        // accidentally puts a shell in front of the signal receiver.
        env_from: Some(vec![EnvFromSource {
            secret_ref: Some(SecretEnvSource {
                name: identity.secret_name(generation),
                optional: Some(false),
            }),
            ..Default::default()
        }]),
        resources: Some(resources.clone()),
        volume_mounts: Some({
            let mut mounts = vec![VolumeMount {
                name: WORKSPACE_VOLUME.to_string(),
                mount_path: WORKSPACE_PATH.to_string(),
                ..Default::default()
            }];
            if cfg.pod_options.enable_subagents {
                mounts.push(VolumeMount {
                    name: SUBAGENT_TOKEN_VOLUME.to_string(),
                    mount_path: SUBAGENT_TOKEN_PATH.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                });
            }
            if mounts_claude_volume {
                mounts.push(VolumeMount {
                    name: CLAUDE_ACCOUNT_VOLUME.to_string(),
                    mount_path: CLAUDE_ACCOUNT_PATH.to_string(),
                    ..Default::default()
                });
            }
            if cfg.pod_options.profile_secret_name.is_some() {
                mounts.push(VolumeMount {
                    name: PROFILE_SECRET_VOLUME.to_string(),
                    mount_path: PROFILE_MOUNT_PATH.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                });
            }
            if cfg.pod_options.git_mirror_claim.is_some() {
                mounts.push(VolumeMount {
                    name: GIT_MIRROR_VOLUME.to_string(),
                    mount_path: GIT_MIRROR_MOUNT_PATH.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                });
            }
            if cfg.pod_options.shm_size_limit.is_some() {
                mounts.push(VolumeMount {
                    name: SHM_VOLUME.to_string(),
                    mount_path: SHM_PATH.to_string(),
                    ..Default::default()
                });
            }
            if cfg.pod_options.tool_isolation {
                mounts.push(VolumeMount {
                    name: TOOLS_SOCKET_VOLUME.to_string(),
                    mount_path: TOOLS_SOCKET_DIR.to_string(),
                    read_only: Some(true),
                    ..Default::default()
                });
                // Provider-only login and settings directories: the same
                // paths in the tools container are the shared workspace, so a
                // tool cannot plant or read the provider's files there.
                mounts.push(VolumeMount {
                    name: PROVIDER_HOME_VOLUME.to_string(),
                    mount_path: PROVIDER_HOME_PATH.to_string(),
                    ..Default::default()
                });
                for (name, path) in PROVIDER_PRIVATE_MOUNTS {
                    mounts.push(VolumeMount {
                        name: name.to_string(),
                        mount_path: path.to_string(),
                        ..Default::default()
                    });
                }
            }
            mounts
        }),
        // Not a secret: only where the native binary keeps its own login.
        env: {
            let mut env: Vec<EnvVar> = if mounts_claude_volume {
                vec![EnvVar {
                    name: "CLAUDE_CONFIG_DIR".into(),
                    value: Some(CLAUDE_ACCOUNT_PATH.into()),
                    ..Default::default()
                }]
            } else {
                Vec::new()
            };
            if cfg.pod_options.tool_isolation {
                // Container `env` wins over `envFrom`, so these hold whatever
                // the Secret says: tools go through the bridge, MCP children
                // are forwarded the socket path and no model credential.
                for (name, value) in [
                    ("BUZZ_TOOLS_SOCKET", TOOLS_SOCKET_PATH),
                    ("BUZZ_ACP_MCP_FORWARD_ENV", "BUZZ_TOOLS_SOCKET"),
                    ("CLAUDE_CODE_SHELL", "/usr/local/bin/buzz-tools-shell"),
                ] {
                    env.push(EnvVar {
                        name: name.into(),
                        value: Some(value.into()),
                        ..Default::default()
                    });
                }
                env.extend(provider_home_env(mounts_claude_volume));
            }
            if cfg.pod_options.profile_secret_name.is_some() {
                env.push(EnvVar {
                    name: PROFILE_FILE_ENV.into(),
                    value: Some(PROFILE_FILE_PATH.into()),
                    ..Default::default()
                });
            }
            if cfg.pod_options.git_mirror_claim.is_some() {
                env.push(EnvVar {
                    name: GIT_MIRROR_DIR_ENV.into(),
                    value: Some(GIT_MIRROR_MOUNT_PATH.into()),
                    ..Default::default()
                });
            }
            (!env.is_empty()).then_some(env)
        },
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                ..Default::default()
            }),
            seccomp_profile: container_seccomp_profile(cfg),
            proc_mount: container_proc_mount(cfg),
            // `readOnlyRootFilesystem` is deliberately unset: the sprig
            // toolchain writes outside the workspace mount (§Pod shape).
            ..Default::default()
        }),
        ..Default::default()
    };

    // Pilot traffic is separate from the ordinary/shared identity labels.
    // Admission binds this marker to the dedicated, operator-enrolled account.
    let mut labels = identity.labels();
    if cfg
        .service_account
        .as_deref()
        .and_then(|sa| sa.strip_prefix("silverbullet-"))
        == Some(&identity.pubkey_hex()[..12])
    {
        labels.insert(
            "voltage.cloud/silverbullet-private".into(),
            identity.label_pubkey().into(),
        );
    }
    // Admission binds a Claude account volume to the Pod carrying its key.
    if let Some(key) = &cfg.codex_account {
        labels.insert(crate::CODEX_ACCOUNT_LABEL.into(), key.clone());
    }
    if let Some(key) = &cfg.gemini_account {
        labels.insert(crate::GEMINI_ACCOUNT_LABEL.into(), key.clone());
    }
    if let Some(key) = &cfg.grok_account {
        labels.insert(crate::GROK_ACCOUNT_LABEL.into(), key.clone());
    }
    if let Some(key) = &cfg.claude_account {
        labels.insert(CLAUDE_ACCOUNT_LABEL.into(), key.clone());
    }
    Pod {
        metadata: ObjectMeta {
            name: Some(identity.pod_name()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(labels),
            annotations: Some(annotations),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: {
                let mut containers = vec![container];
                if cfg.pod_options.tool_isolation {
                    containers.push(tools_container(cfg, &resources));
                }
                containers
            },
            // Explicit: a shared PID namespace would expose the provider's
            // /proc to every tool.
            share_process_namespace: Some(false),
            host_users: cfg.pod_options.host_users,
            node_selector: (!cfg.pod_options.node_selector.is_empty())
                .then(|| cfg.pod_options.node_selector.clone()),
            tolerations: (!cfg.pod_options.tolerations.is_empty())
                .then(|| cfg.pod_options.tolerations.iter().map(Into::into).collect()),
            active_deadline_seconds: cfg.pod_options.active_deadline_seconds,
            priority_class_name: cfg.pod_options.priority_class_name.clone(),
            restart_policy: Some(RESTART_POLICY.to_string()),
            termination_grace_period_seconds: Some(TERMINATION_GRACE_SECONDS),
            // The agent runs prompted, untrusted code while holding an nsec;
            // an ambient ServiceAccount token would be an API-stealable
            // credential it never needs (§Pod shape hardening). Naming a
            // service account selects a scheduling/RBAC identity and MUST NOT
            // re-enable token mounting.
            automount_service_account_token: Some(false),
            service_account_name: cfg.service_account.clone(),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(RUN_AS_UID),
                run_as_group: Some(RUN_AS_GID),
                fs_group: Some(RUN_AS_GID),
                fs_group_change_policy: cfg
                    .pod_options
                    .tool_isolation
                    .then(|| "OnRootMismatch".to_string()),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            volumes: Some({
                let mut volumes = vec![Volume {
                    name: WORKSPACE_VOLUME.to_string(),
                    empty_dir: Some(EmptyDirVolumeSource {
                        size_limit: cfg.pod_options.workspace_size_limit.clone().map(Quantity),
                        ..Default::default()
                    }),
                    ..Default::default()
                }];
                if cfg.pod_options.enable_subagents {
                    volumes.push(workload_token_volume(SUBAGENT_TOKEN_VOLUME));
                }
                if mounts_claude_volume {
                    if let Some(key) = &cfg.claude_account {
                        volumes.push(Volume {
                            name: CLAUDE_ACCOUNT_VOLUME.to_string(),
                            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                                claim_name: format!("{CLAUDE_ACCOUNT_CLAIM_PREFIX}{key}"),
                                // The API omits the default false on read-back.
                                read_only: None,
                            }),
                            ..Default::default()
                        });
                    }
                }
                if let Some(secret_name) = &cfg.pod_options.profile_secret_name {
                    volumes.push(Volume {
                        name: PROFILE_SECRET_VOLUME.to_string(),
                        secret: Some(SecretVolumeSource {
                            secret_name: Some(secret_name.clone()),
                            default_mode: Some(0o400),
                            optional: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                }
                if let Some(claim_name) = &cfg.pod_options.git_mirror_claim {
                    volumes.push(Volume {
                        name: GIT_MIRROR_VOLUME.to_string(),
                        persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                            claim_name: claim_name.clone(),
                            read_only: Some(true),
                        }),
                        ..Default::default()
                    });
                }
                if let Some(limit) = &cfg.pod_options.shm_size_limit {
                    let shm = |name: &str| Volume {
                        name: name.to_string(),
                        empty_dir: Some(EmptyDirVolumeSource {
                            medium: Some("Memory".to_string()),
                            size_limit: Some(Quantity(limit.clone())),
                        }),
                        ..Default::default()
                    };
                    volumes.push(shm(SHM_VOLUME));
                    if cfg.pod_options.tool_isolation {
                        volumes.push(shm(TOOLS_SHM_VOLUME));
                    }
                }
                if cfg.pod_options.tool_isolation {
                    volumes.push(Volume {
                        name: TOOLS_SOCKET_VOLUME.to_string(),
                        empty_dir: Some(EmptyDirVolumeSource {
                            medium: Some("Memory".to_string()),
                            size_limit: Some(Quantity("1Mi".to_string())),
                        }),
                        ..Default::default()
                    });
                    volumes.push(Volume {
                        name: PROVIDER_HOME_VOLUME.to_string(),
                        empty_dir: Some(EmptyDirVolumeSource {
                            // Provider caches and toolchain state share this private
                            // home. 64 MiB evicted active workers during normal startup.
                            size_limit: Some(Quantity("2Gi".to_string())),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    for (name, _) in PROVIDER_PRIVATE_MOUNTS {
                        volumes.push(Volume {
                            name: name.to_string(),
                            empty_dir: Some(EmptyDirVolumeSource {
                                size_limit: Some(Quantity("64Mi".to_string())),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                    }
                }
                volumes
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The create-intent template for this configuration (§Deploy State Machine).
pub fn intent_template(
    cfg: &ProviderConfig,
    env_keys: impl IntoIterator<Item = String>,
) -> IntentTemplate {
    let mut template = IntentTemplate::new(
        &cfg.namespace,
        &cfg.image,
        &cfg.resources,
        cfg.service_account.as_deref(),
        env_keys,
    );
    template.pod_options = cfg.pod_options.clone();
    if let Some(irsa) = &mut template.pod_options.eks_irsa {
        irsa.retain_role(
            &cfg.namespace,
            cfg.service_account.as_deref().unwrap_or_default(),
        );
    }
    template.claude_account = cfg.claude_account.clone();
    template.claude_account_shared = cfg.claude_account.is_some() && !cfg.claude_account_volume;
    template.gemini_account = cfg.gemini_account.clone();
    template.codex_account = cfg.codex_account.clone();
    template.grok_account = cfg.grok_account.clone();
    template
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    fn identity() -> AgentIdentity {
        use nostr::nips::nip19::ToBech32;
        let keys = nostr::Keys::generate();
        AgentIdentity::from_nsec(&keys.secret_key().to_bech32().unwrap()).unwrap()
    }

    fn provider_config() -> ProviderConfig {
        config::parse(&serde_json::json!({
            "namespace": "buzz-agents-test",
            "image": format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64)),
        }))
        .unwrap()
    }

    fn pod() -> Pod {
        let cfg = provider_config();
        build_pod(
            &identity(),
            &cfg,
            "gen00001",
            &intent_template(&cfg, ["BUZZ_RELAY_URL".to_string()]).fingerprint(),
        )
    }

    fn spec(pod: &Pod) -> &PodSpec {
        pod.spec.as_ref().unwrap()
    }

    /// Every hardening default from §Pod shape, asserted individually so a
    /// dropped one names itself.
    #[test]
    fn hardening_defaults_are_all_present() {
        let pod = pod();
        let spec = spec(&pod);
        assert_eq!(spec.automount_service_account_token, Some(false));

        let sc = spec
            .security_context
            .as_ref()
            .expect("pod security context");
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(RUN_AS_UID));
        assert_ne!(sc.run_as_user, Some(0), "root UID");
        assert_eq!(sc.run_as_group, Some(RUN_AS_GID));
        assert_eq!(
            sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );

        let csc = spec.containers[0]
            .security_context
            .as_ref()
            .expect("container sc");
        assert_eq!(csc.allow_privilege_escalation, Some(false));
        assert_eq!(
            csc.capabilities.as_ref().and_then(|c| c.drop.clone()),
            Some(vec!["ALL".to_string()])
        );
        assert_ne!(csc.privileged, Some(true));
    }

    /// The forbidden host-namespace and hostPath escapes, asserted as absence.
    #[test]
    fn never_uses_host_namespaces_or_host_paths() {
        let pod = pod();
        let spec = spec(&pod);
        assert!(spec.host_pid.is_none() || spec.host_pid == Some(false));
        assert!(spec.host_network.is_none() || spec.host_network == Some(false));
        assert!(spec.host_ipc.is_none() || spec.host_ipc == Some(false));
        for volume in spec.volumes.as_ref().unwrap() {
            assert!(
                volume.host_path.is_none(),
                "hostPath volume {}",
                volume.name
            );
        }
    }

    /// `Never` only. `OnFailure` is gated on the harness exit-code contract
    /// *and* a crash-loop classification row (`:1121-1139`); the config layer
    /// refuses `inactivity_seconds: 0` so this arm is unreachable, and the
    /// assertion keeps it that way.
    #[test]
    fn restart_policy_is_never() {
        assert_eq!(spec(&pod()).restart_policy.as_deref(), Some("Never"));
    }

    /// Allow the harness to drain and run its 120s shutdown checkpoint.
    #[test]
    fn declares_the_checkpoint_shutdown_budget() {
        assert_eq!(spec(&pod()).termination_grace_period_seconds, Some(300));
    }

    /// The pod must not override the image's entrypoint: the image execs the
    /// harness as PID 1, and a `command` here is how a shell ends up in front
    /// of the signal receiver (§Entrypoint).
    #[test]
    fn does_not_override_the_image_entrypoint() {
        let pod = pod();
        let container = &spec(&pod).containers[0];
        assert!(container.command.is_none(), "overrode the entrypoint");
        assert!(container.args.is_none());
    }

    #[test]
    fn irsa_intent_tracks_only_the_projected_role_and_region() {
        let mut cfg = provider_config();
        cfg.service_account = Some("worker".into());
        let mut irsa = serde_json::json!({
            "region":"us-west-2", "roles":{"buzz-agents-test/worker":"role-a"}
        });
        let mut fingerprint = |value: &serde_json::Value| {
            cfg.pod_options.eks_irsa = Some(serde_json::from_value(value.clone()).unwrap());
            intent_template(&cfg, ["A".into()]).fingerprint()
        };
        let original = fingerprint(&irsa);
        irsa["roles"]["another-namespace/worker"] = "role-b".into();
        irsa["roles"]["buzz-agents-test/other"] = "role-c".into();
        assert_eq!(original, fingerprint(&irsa));
        irsa["roles"]["buzz-agents-test/worker"] = "role-d".into();
        assert_ne!(original, fingerprint(&irsa));
        irsa["roles"]["buzz-agents-test/worker"] = "role-a".into();
        irsa["region"] = "us-east-1".into();
        assert_ne!(original, fingerprint(&irsa));
    }

    #[test]
    fn workspace_is_an_emptydir_mounted_at_home() {
        let pod = pod();
        let spec = spec(&pod);
        let volume = &spec.volumes.as_ref().unwrap()[0];
        assert!(volume.empty_dir.is_some());
        assert!(volume.persistent_volume_claim.is_none());
        let mount = &spec.containers[0].volume_mounts.as_ref().unwrap()[0];
        assert_eq!(mount.name, volume.name);
        assert_eq!(mount.mount_path, WORKSPACE_PATH);
    }

    #[test]
    fn subagent_token_is_opt_in_short_lived_and_off_the_default_path() {
        let mut cfg = provider_config();
        let fp = intent_template(&cfg, ["A".into()]).fingerprint();
        let plain = build_pod(&identity(), &cfg, "g", &fp);
        assert_eq!(spec(&plain).volumes.as_ref().unwrap().len(), 1);
        assert_eq!(
            spec(&plain).containers[0]
                .volume_mounts
                .as_ref()
                .unwrap()
                .len(),
            1
        );

        cfg.pod_options.enable_subagents = true;
        let changed = intent_template(&cfg, ["A".into()]).fingerprint();
        let pod = build_pod(&identity(), &cfg, "g", &changed);
        let spec = spec(&pod);
        // Still no ambient token at the default ServiceAccount path.
        assert_eq!(spec.automount_service_account_token, Some(false));
        let volume = &spec.volumes.as_ref().unwrap()[1];
        let sources = volume.projected.as_ref().unwrap().sources.as_ref().unwrap();
        let token = sources[0].service_account_token.as_ref().unwrap();
        assert_eq!(token.expiration_seconds, Some(SUBAGENT_TOKEN_SECONDS));
        assert!(token.audience.is_none());
        let mount = &spec.containers[0].volume_mounts.as_ref().unwrap()[1];
        assert_eq!(mount.name, volume.name);
        assert_eq!(mount.mount_path, SUBAGENT_TOKEN_PATH);
        assert_eq!(mount.read_only, Some(true));
        assert_ne!(
            SUBAGENT_TOKEN_PATH,
            "/var/run/secrets/kubernetes.io/serviceaccount"
        );
    }

    /// A Claude runner mounts exactly its account's claim at the config
    /// directory, outside the checkpointed workspace, and carries the key
    /// admission checks. Every other Pod is unchanged.
    #[test]
    fn a_claude_runner_mounts_only_its_account_volume() {
        let plain = provider_config();
        let baseline = intent_template(&plain, ["A".into()]).fingerprint();
        let mut cfg = plain.clone();
        let key = "abcdefghijklmnopqrstuvwxyz".to_string();
        cfg.claude_account = Some(key.clone());
        let changed = intent_template(&cfg, ["A".into()]).fingerprint();
        assert_ne!(baseline, changed);
        let pod = build_pod(&identity(), &cfg, "g", &changed);
        let spec = spec(&pod);
        let claims: Vec<_> = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|v| v.persistent_volume_claim.as_ref())
            .collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].claim_name, format!("claude-account-{key}"));
        let container = &spec.containers[0];
        let mount = container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "claude-account")
            .unwrap();
        assert_eq!(mount.mount_path, CLAUDE_ACCOUNT_PATH);
        assert!(!CLAUDE_ACCOUNT_PATH.starts_with(WORKSPACE_PATH));
        let env = container.env.as_ref().unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].name, "CLAUDE_CONFIG_DIR");
        assert_eq!(env[0].value.as_deref(), Some(CLAUDE_ACCOUNT_PATH));
        assert_eq!(
            pod.metadata.labels.as_ref().unwrap()[CLAUDE_ACCOUNT_LABEL],
            key
        );
        // The plain Pod has no claim, no env, and no account label.
        let pod = build_pod(&identity(), &plain, "g", &baseline);
        assert!(spec_of(&pod).containers[0].env.is_none());
        assert!(!pod
            .metadata
            .labels
            .as_ref()
            .unwrap()
            .contains_key(CLAUDE_ACCOUNT_LABEL));
        assert!(spec_of(&pod)
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|v| v.persistent_volume_claim.is_none()));
    }

    fn spec_of(pod: &Pod) -> &PodSpec {
        pod.spec.as_ref().unwrap()
    }

    #[test]
    fn a_claude_account_key_is_checked_and_excludes_subagents() {
        let base = serde_json::json!({
            "namespace": "buzz-agents-test",
            "image": format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64)),
        });
        for bad in [
            "wa_abcdefghijklmnopqrstuvwxyz",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "abc",
            "../x",
        ] {
            let mut cfg = base.clone();
            cfg["claude_account"] = bad.into();
            assert!(config::parse(&cfg).is_err(), "{bad}");
        }
        let mut cfg = base.clone();
        cfg["claude_account"] = "a".repeat(26).into();
        cfg["service_account"] = "claude-runner".into();
        assert!(config::parse(&cfg).is_ok());
        cfg["pod_options"] = serde_json::json!({"enable_subagents": true});
        assert!(config::parse(&cfg).is_err());
    }

    #[test]
    fn each_optional_pod_control_changes_intent() {
        let cfg = provider_config();
        let baseline = intent_template(&cfg, ["A".into()]).fingerprint();
        for value in [
            serde_json::json!({"node_selector": {"kubernetes.io/arch": "amd64"}}),
            serde_json::json!({"tolerations": [{"key": "architecture", "operator": "Equal", "value": "x86", "effect": "NoSchedule"}]}),
            serde_json::json!({"workspace_size_limit": "2Gi"}),
            serde_json::json!({"ephemeral_storage_request": "3Gi"}),
            serde_json::json!({"ephemeral_storage_limit": "4Gi"}),
            serde_json::json!({"active_deadline_seconds": 28800}),
            serde_json::json!({"enable_subagents": true}),
            serde_json::json!({"priority_class_name": "agent-session"}),
            serde_json::json!({"profile_secret_name": "alice-profile"}),
            serde_json::json!({"git_mirror_claim": "buzz-git-mirror"}),
        ] {
            let mut changed = cfg.clone();
            changed.pod_options = serde_json::from_value(value).unwrap();
            assert_ne!(
                intent_template(&changed, ["A".into()]).fingerprint(),
                baseline
            );
        }
        let original = serde_json::to_value(intent_template(&cfg, ["A".into()])).unwrap();
        assert!(original.get("pod_options").is_none());
    }

    #[test]
    fn priority_class_reaches_the_pod_without_changing_default_intent() {
        let mut cfg = provider_config();
        assert!(serde_json::to_value(&cfg.pod_options)
            .unwrap()
            .get("priority_class_name")
            .is_none());
        cfg.pod_options.priority_class_name = Some("agent-session".into());
        let identity = identity();
        let fingerprint = intent_template(&cfg, ["A".into()]).fingerprint();
        let pod = build_pod(&identity, &cfg, "generation", &fingerprint);
        assert_eq!(
            pod.spec.unwrap().priority_class_name.as_deref(),
            Some("agent-session")
        );
    }

    #[test]
    fn optional_placement_storage_and_lifetime_reach_pod_and_intent() {
        let mut cfg = provider_config();
        let baseline = intent_template(&cfg, ["A".into()]).fingerprint();
        cfg.pod_options = serde_json::from_value(serde_json::json!({
            "node_selector": {"kubernetes.io/arch": "amd64"},
            "tolerations": [{"key": "architecture", "operator": "Equal",
                "value": "x86", "effect": "NoSchedule"}],
            "workspace_size_limit": "2Gi",
            "ephemeral_storage_request": "3Gi",
            "ephemeral_storage_limit": "4Gi",
            "active_deadline_seconds": 28800
        }))
        .unwrap();
        let fp = intent_template(&cfg, ["A".into()]).fingerprint();
        assert_ne!(fp, baseline);
        let pod = build_pod(&identity(), &cfg, "g", &fp);
        let spec = spec(&pod);
        assert_eq!(
            spec.node_selector.as_ref().unwrap()["kubernetes.io/arch"],
            "amd64"
        );
        assert_eq!(
            spec.tolerations.as_ref().unwrap()[0].value.as_deref(),
            Some("x86")
        );
        assert_eq!(spec.active_deadline_seconds, Some(28800));
        assert_eq!(
            spec.volumes.as_ref().unwrap()[0]
                .empty_dir
                .as_ref()
                .unwrap()
                .size_limit,
            Some(Quantity("2Gi".into()))
        );
        let resources = spec.containers[0].resources.as_ref().unwrap();
        assert_eq!(
            resources.requests.as_ref().unwrap()["ephemeral-storage"],
            Quantity("3Gi".into())
        );
        assert_eq!(
            resources.limits.as_ref().unwrap()["ephemeral-storage"],
            Quantity("4Gi".into())
        );
    }

    #[test]
    fn a_token_shared_claude_pod_labels_account_without_pvc_or_config_dir_override() {
        let mut cfg = provider_config();
        let key = "abcdefghijklmnopqrstuvwxyz".to_string();
        cfg.claude_account = Some(key.clone());
        cfg.claude_account_volume = false;
        cfg.pod_options.tool_isolation = true;
        let fp = intent_template(&cfg, ["A".into()]).fingerprint();

        let mut pvc_cfg = cfg.clone();
        pvc_cfg.claude_account_volume = true;
        assert_ne!(fp, intent_template(&pvc_cfg, ["A".into()]).fingerprint());

        let pod = build_pod(&identity(), &cfg, "g", &fp);
        let spec = spec(&pod);
        assert_eq!(
            pod.metadata.labels.as_ref().unwrap()[CLAUDE_ACCOUNT_LABEL],
            key
        );
        assert!(spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|v| v.persistent_volume_claim.is_none()));
        let agent = &spec.containers[0];
        assert!(agent
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .all(|m| m.name != CLAUDE_ACCOUNT_VOLUME && m.mount_path != CLAUDE_ACCOUNT_PATH));
        let claude_dir = agent
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "CLAUDE_CONFIG_DIR")
            .and_then(|v| v.value.as_deref());
        assert_eq!(claude_dir, Some("/home/agent/.claude"));
    }

    #[test]
    fn resources_carry_the_configured_requests_and_limits() {
        let default_cfg = provider_config();
        let default_pod = build_pod(
            &identity(),
            &default_cfg,
            "g",
            &Fingerprint::from_annotation("f"),
        );
        let default_r = spec(&default_pod).containers[0].resources.as_ref().unwrap();
        assert_eq!(
            default_r.requests.as_ref().unwrap()["cpu"],
            Quantity("1".into())
        );
        assert_eq!(
            default_r.requests.as_ref().unwrap()["memory"],
            Quantity("2Gi".into())
        );
        assert!(!default_r.limits.as_ref().unwrap().contains_key("cpu"));
        assert_eq!(
            default_r.limits.as_ref().unwrap()["memory"],
            Quantity("4Gi".into())
        );

        let mut cfg = provider_config();
        cfg.resources.cpu_limit = Some("4".into());
        let pod = build_pod(&identity(), &cfg, "g", &Fingerprint::from_annotation("f"));
        let r = spec(&pod).containers[0].resources.as_ref().unwrap();
        assert_eq!(r.requests.as_ref().unwrap()["cpu"], Quantity("1".into()));
        assert_eq!(
            r.requests.as_ref().unwrap()["memory"],
            Quantity("2Gi".into())
        );
        assert_eq!(r.limits.as_ref().unwrap()["cpu"], Quantity("4".into()));
        assert_eq!(r.limits.as_ref().unwrap()["memory"], Quantity("4Gi".into()));
    }

    /// `envFrom` must point at this attempt's Secret and must NOT be optional:
    /// an optional reference starts the container with no identity at all,
    /// turning a missing-Secret bug into an agent that silently cannot
    /// authenticate.
    #[test]
    fn env_from_references_this_attempts_secret_and_is_required() {
        let id = identity();
        let cfg = provider_config();
        let pod = build_pod(&id, &cfg, "gen00042", &Fingerprint::from_annotation("f"));
        let source = &spec(&pod).containers[0].env_from.as_ref().unwrap()[0];
        let secret_ref = source.secret_ref.as_ref().unwrap();
        assert_eq!(secret_ref.name, id.secret_name("gen00042"));
        assert_eq!(secret_ref.optional, Some(false));
        assert!(source.config_map_ref.is_none());
    }

    /// Identity, ownership marker, and the recorded intent all travel on the
    /// pod — the GC and reconciliation fences read exactly these.
    #[test]
    fn pod_carries_identity_marker_and_recorded_intent() {
        let id = identity();
        let cfg = provider_config();
        let fp = intent_template(&cfg, ["A".to_string()]).fingerprint();
        let pod = build_pod(&id, &cfg, "g", &fp);
        let meta = &pod.metadata;
        assert_eq!(meta.name.as_deref(), Some(id.pod_name().as_str()));
        assert_eq!(meta.namespace.as_deref(), Some("buzz-agents-test"));
        assert_eq!(meta.labels.as_ref().unwrap(), &id.labels());
        let ann = meta.annotations.as_ref().unwrap();
        assert_eq!(ann[ANNOTATION_PUBKEY_FULL], id.pubkey_hex());
        assert_eq!(ann[ANNOTATION_CREATE_INTENT], fp.as_str());
        assert_eq!(ann[ANNOTATION_IMAGE], cfg.image.as_str());
    }

    /// The Secret is immutable and marker-bearing: immutability is what makes
    /// the pod's `envFrom` an atomic binding, and the marker is what GC
    /// requires before it will delete anything.
    #[test]
    fn secret_is_immutable_marked_and_holds_the_env() {
        let id = identity();
        let env: BTreeMap<String, String> =
            [("BUZZ_RELAY_URL".to_string(), "wss://r".to_string())].into();
        let secret = build_secret(&id, "ns", "gen1", env.clone());
        assert_eq!(secret.immutable, Some(true));
        assert_eq!(secret.string_data.as_ref().unwrap(), &env);
        assert_eq!(
            secret.metadata.name.as_deref(),
            Some(id.secret_name("gen1").as_str())
        );
        assert_eq!(secret.metadata.labels.as_ref().unwrap(), &id.labels());
        assert_eq!(
            secret.metadata.annotations.as_ref().unwrap()[ANNOTATION_PUBKEY_FULL],
            id.pubkey_hex()
        );
        // `data` must stay unset — setting both is an apiserver rejection.
        assert!(secret.data.is_none());
    }

    /// Naming a service account selects a scheduling identity; it must not
    /// re-enable token mounting (§Pod shape hardening, `:1221-1225`).
    #[test]
    fn service_account_does_not_re_enable_token_mounting() {
        let mut cfg = provider_config();
        cfg.service_account = Some("agent-sa".into());
        let pod = build_pod(&identity(), &cfg, "g", &Fingerprint::from_annotation("f"));
        assert_eq!(spec(&pod).service_account_name.as_deref(), Some("agent-sa"));
        assert_eq!(spec(&pod).automount_service_account_token, Some(false));
    }

    #[test]
    fn private_route_marker_requires_the_identitys_dedicated_service_account() {
        let id = identity();
        let pilot_account = format!("silverbullet-{}", &id.pubkey_hex()[..12]);
        for account in [
            None,
            Some("agent-workspace"),
            Some("silverbullet-other"),
            Some(pilot_account.as_str()),
        ] {
            let mut cfg = provider_config();
            cfg.service_account = account.map(str::to_owned);
            let pod = build_pod(&id, &cfg, "g", &Fingerprint::from_annotation("f"));
            let marker = pod
                .metadata
                .labels
                .as_ref()
                .unwrap()
                .get("voltage.cloud/silverbullet-private")
                .map(String::as_str);
            assert_eq!(
                marker,
                (account == Some(pilot_account.as_str())).then_some(id.label_pubkey())
            );
        }
    }

    /// The fingerprint recorded on the pod is the one the classifier will
    /// recompute — pinned end-to-end so a builder change that forgets to feed
    /// the template a field cannot pass silently.
    #[test]
    fn recorded_fingerprint_matches_a_fresh_computation() {
        let cfg = provider_config();
        let keys = ["BUZZ_RELAY_URL".to_string(), "GOOSE_MODE".to_string()];
        let fp = intent_template(&cfg, keys.clone()).fingerprint();
        let pod = build_pod(&identity(), &cfg, "gen-a", &fp);
        let recorded = Fingerprint::from_annotation(
            &pod.metadata.annotations.as_ref().unwrap()[ANNOTATION_CREATE_INTENT],
        );
        assert_eq!(recorded, intent_template(&cfg, keys).fingerprint());
    }

    /// Two attempts differing only in generation must record the *same*
    /// fingerprint, or the divergence discriminator fires on every deploy and
    /// the never-started row deletes healthy pending pods.
    #[test]
    fn generation_does_not_change_the_recorded_fingerprint() {
        let cfg = provider_config();
        let keys = ["BUZZ_RELAY_URL".to_string()];
        let a = intent_template(&cfg, keys.clone()).fingerprint();
        let b = intent_template(&cfg, keys).fingerprint();
        let id = identity();
        let pod_a = build_pod(&id, &cfg, "gen-1", &a);
        let pod_b = build_pod(&id, &cfg, "gen-2", &b);
        let read =
            |p: &Pod| p.metadata.annotations.as_ref().unwrap()[ANNOTATION_CREATE_INTENT].clone();
        assert_eq!(read(&pod_a), read(&pod_b));
        // ...while the Secret they reference differs.
        let secret_of = |p: &Pod| {
            spec(p).containers[0].env_from.as_ref().unwrap()[0]
                .secret_ref
                .as_ref()
                .unwrap()
                .name
                .clone()
        };
        assert_ne!(secret_of(&pod_a), secret_of(&pod_b));
    }

    fn isolated_pod(extra: serde_json::Value) -> Pod {
        let mut raw = serde_json::json!({
            "namespace": "buzz-agents-test",
            "image": format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64)),
            "pod_options": {"tool_isolation": true},
        });
        if let Some(extra) = extra.as_object() {
            for (k, v) in extra {
                raw[k] = v.clone();
            }
        }
        let cfg = config::parse(&raw).unwrap();
        build_pod(
            &identity(),
            &cfg,
            "gen00001",
            &intent_template(&cfg, ["BUZZ_RELAY_URL".to_string()]).fingerprint(),
        )
    }

    fn container<'a>(pod: &'a Pod, name: &str) -> &'a Container {
        spec(pod)
            .containers
            .iter()
            .find(|c| c.name == name)
            .unwrap()
    }

    #[test]
    fn default_pod_has_no_tools_container() {
        let pod = pod();
        assert_eq!(spec(&pod).containers.len(), 1);
    }

    /// The provider container is first and keeps the Secret; the tools
    /// container has a distinct UID and none of the credential sources.
    #[test]
    fn tools_container_holds_no_credential_source() {
        let pod = isolated_pod(serde_json::json!({"claude_account": "a".repeat(26)}));
        let spec = spec(&pod);
        assert_eq!(
            spec.containers[0].name, CONTAINER_NAME,
            "provider stays first"
        );
        assert!(spec.containers[0].env_from.is_some());
        let tools = container(&pod, "tools");
        assert!(tools.env_from.is_none(), "no envFrom Secret in tools");
        for var in tools.env.as_ref().unwrap() {
            assert!(var.value_from.is_none(), "{}", var.name);
            let upper = var.name.to_ascii_uppercase();
            for bad in [
                "TOKEN",
                "KEY",
                "SECRET",
                "CODEX",
                "CLAUDE",
                "GEMINI",
                "OPENAI",
                "ANTHROPIC",
            ] {
                assert!(!upper.contains(bad), "credential-looking env {}", var.name);
            }
        }
        let mounted: Vec<&str> = tools
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(mounted, [WORKSPACE_VOLUME, TOOLS_SOCKET_VOLUME]);
        let paths: Vec<&str> = tools
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.mount_path.as_str())
            .collect();
        assert!(!paths.contains(&CLAUDE_ACCOUNT_PATH));
        // The Claude account volume exists but only the provider mounts it.
        let provider_mounts = spec.containers[0].volume_mounts.as_ref().unwrap();
        assert!(provider_mounts
            .iter()
            .any(|m| m.name == CLAUDE_ACCOUNT_VOLUME));
    }

    #[test]
    fn tools_container_path_omits_heavy_gate_shims() {
        let pod = isolated_pod(serde_json::json!({}));
        let tools = container(&pod, TOOLS_CONTAINER_NAME);
        let path = tools
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "PATH")
            .and_then(|v| v.value.as_deref())
            .unwrap();
        // The image's own `ENV PATH` is the source of truth for the remaining
        // entries: every directory in the tools PATH must appear in the image
        // PATH in the same relative order, while `/opt/buzz-heavy/bin` is
        // omitted so builds are not serialized on the node-local TCP gate.
        let dockerfile = include_str!("../../../voltage/images/buzz-agent/Dockerfile");
        let image_path = dockerfile
            .lines()
            .find(|l| l.starts_with("ENV HOME=") && l.contains(" PATH="))
            .and_then(|l| l.split(" PATH=").nth(1))
            .expect("Dockerfile sets ENV PATH");
        let image_dirs: Vec<&str> = image_path.split(':').collect();
        let dirs: Vec<&str> = path.split(':').collect();
        assert!(
            !dirs.contains(&"/opt/buzz-heavy/bin"),
            "tools PATH must omit /opt/buzz-heavy/bin: {path}"
        );
        assert_eq!(
            dirs[0], "/opt/buzz-runtimes/node_modules/.bin",
            "tools PATH should start with runtime binaries: {path}"
        );
        let in_image_order: Vec<&str> = image_dirs
            .iter()
            .copied()
            .filter(|d| dirs.contains(d))
            .collect();
        assert_eq!(
            in_image_order, dirs,
            "tools PATH drifted from the image PATH"
        );
        let env_value = |name: &str| {
            tools
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|v| v.name == name)
                .and_then(|v| v.value.as_deref())
        };
        assert_eq!(
            env_value("PLAYWRIGHT_BROWSERS_PATH"),
            Some("/opt/playwright-browsers")
        );
        assert_eq!(
            env_value("WALKTHROUGH_CACHE"),
            Some("/opt/walkthrough-video")
        );
    }

    #[test]
    fn tools_container_runs_as_a_distinct_non_root_uid() {
        let pod = isolated_pod(serde_json::json!({}));
        let sc = container(&pod, "tools").security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_user, Some(TOOLS_RUN_AS_UID));
        assert_ne!(sc.run_as_user, Some(RUN_AS_UID));
        assert_ne!(sc.run_as_user, Some(0));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().and_then(|c| c.drop.clone()),
            Some(vec!["ALL".to_string()])
        );
        assert_ne!(sc.privileged, Some(true));
    }

    #[test]
    fn pid_namespace_is_not_shared() {
        let pod = isolated_pod(serde_json::json!({}));
        assert_eq!(spec(&pod).share_process_namespace, Some(false));
        assert_ne!(spec(&pod).host_pid, Some(true));
    }

    #[test]
    fn subagent_token_is_not_mounted_in_tools() {
        let pod = isolated_pod(serde_json::json!({
            "service_account": "sa",
            "pod_options": {"tool_isolation": true, "enable_subagents": true},
        }));
        let tools = container(&pod, "tools");
        assert!(tools
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .all(|m| m.name != SUBAGENT_TOKEN_VOLUME));
        assert!(container(&pod, CONTAINER_NAME)
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == SUBAGENT_TOKEN_VOLUME));
    }

    /// The provider forwards only the socket path to MCP children, whatever
    /// the Secret says, and shadows the shared login directories privately.
    #[test]
    fn provider_forwards_no_model_credential_and_shadows_login_dirs() {
        let pod = isolated_pod(serde_json::json!({}));
        let provider = container(&pod, CONTAINER_NAME);
        let env = provider.env.as_ref().unwrap();
        let value = |n: &str| {
            env.iter()
                .find(|v| v.name == n)
                .and_then(|v| v.value.as_deref())
        };
        assert_eq!(value("BUZZ_ACP_MCP_FORWARD_ENV"), Some("BUZZ_TOOLS_SOCKET"));
        assert_eq!(value("BUZZ_TOOLS_SOCKET"), Some(TOOLS_SOCKET_PATH));
        assert_eq!(
            value("CLAUDE_CODE_SHELL"),
            Some("/usr/local/bin/buzz-tools-shell")
        );
        let mounts = provider.volume_mounts.as_ref().unwrap();
        assert!(mounts.iter().any(|m| m.name == TOOLS_SOCKET_VOLUME
            && m.mount_path == TOOLS_SOCKET_DIR
            && m.read_only == Some(true)));
        assert_eq!(
            spec(&pod)
                .security_context
                .as_ref()
                .and_then(|sc| sc.fs_group_change_policy.as_deref()),
            Some("OnRootMismatch")
        );
        for (name, path) in PROVIDER_PRIVATE_MOUNTS {
            assert!(mounts
                .iter()
                .any(|m| m.name == name && m.mount_path == path));
            assert!(!container(&pod, "tools")
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == name));
        }
    }

    /// The provider's HOME and git configuration must be private to it: removing
    /// any of these lets a tool plant `~/.gitconfig`, `.git/config` hooks or
    /// `~/.claude.json` that later run in the provider.
    #[test]
    fn provider_has_private_home_and_locked_git_config() {
        let pod = isolated_pod(serde_json::json!({}));
        let provider = container(&pod, CONTAINER_NAME);
        let env = provider.env.as_ref().unwrap();
        let value = |n: &str| {
            env.iter()
                .find(|v| v.name == n)
                .and_then(|v| v.value.as_deref())
        };
        assert_eq!(value("HOME"), Some(PROVIDER_HOME_PATH));
        assert_eq!(
            value("GIT_CONFIG_GLOBAL"),
            Some("/home/agent-provider/.gitconfig")
        );
        assert_eq!(value("GIT_CONFIG_NOSYSTEM"), Some("1"));
        assert_eq!(value("CLAUDE_CONFIG_DIR"), Some("/home/agent/.claude"));
        let count: usize = value("GIT_CONFIG_COUNT").unwrap().parse().unwrap();
        let pairs: Vec<(&str, &str)> = (0..count)
            .map(|i| {
                (
                    value(&format!("GIT_CONFIG_KEY_{i}")).unwrap(),
                    value(&format!("GIT_CONFIG_VALUE_{i}")).unwrap(),
                )
            })
            .collect();
        for want in [
            ("core.fsmonitor", "false"),
            ("core.hooksPath", "/dev/null"),
            ("credential.helper", ""),
            ("core.sshCommand", "ssh"),
            ("diff.external", ""),
            ("core.attributesFile", "/dev/null"),
            ("filter.lfs.clean", ""),
            ("filter.lfs.smudge", ""),
            ("filter.lfs.process", ""),
        ] {
            assert!(pairs.contains(&want), "missing git setting {want:?}");
        }
        let mounted = |c: &Container| {
            c.volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == PROVIDER_HOME_VOLUME && m.mount_path == PROVIDER_HOME_PATH)
        };
        assert!(mounted(provider));
        assert!(!mounted(container(&pod, "tools")));
        assert!(spec(&pod).volumes.as_ref().unwrap().iter().any(|v| v.name
            == PROVIDER_HOME_VOLUME
            && v.empty_dir.as_ref().is_some_and(|d| {
                d.medium.is_none() && d.size_limit == Some(Quantity("2Gi".into()))
            })));
        // Tools keep the shared workspace as HOME.
        let tools = container(&pod, "tools");
        assert!(tools
            .env
            .as_ref()
            .unwrap()
            .iter()
            .any(|v| v.name == "HOME" && v.value.as_deref() == Some(WORKSPACE_PATH)));
        // Default pods are unchanged.
        assert!(spec(&pod_default_env()).containers[0]
            .env
            .as_ref()
            .is_none_or(|e| !e.iter().any(|v| v.name == "HOME")));
    }

    fn pod_default_env() -> Pod {
        pod()
    }

    #[test]
    fn isolation_is_part_of_create_intent_and_supports_all_routed_subscriptions() {
        let base = provider_config();
        let mut on = provider_config();
        on.pod_options.tool_isolation = true;
        assert_ne!(
            intent_template(&base, Vec::<String>::new()).fingerprint(),
            intent_template(&on, Vec::<String>::new()).fingerprint()
        );
        for account_field in [
            "claude_account",
            "codex_account",
            "gemini_account",
            "grok_account",
        ] {
            let parsed = config::parse(&serde_json::json!({
                "namespace": "buzz-agents-test",
                "image": format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64)),
                "pod_options": {"tool_isolation": true},
                account_field: "a".repeat(26),
            }))
            .unwrap_or_else(|err| panic!("{account_field} should work with tool_isolation: {err}"));
            let fp = intent_template(&parsed, Vec::<String>::new()).fingerprint();
            let pod = build_pod(&identity(), &parsed, "g", &fp);
            let tools_mounts: Vec<&str> = container(&pod, TOOLS_CONTAINER_NAME)
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .map(|m| m.mount_path.as_str())
                .collect();
            for (_, path) in PROVIDER_PRIVATE_MOUNTS {
                assert!(
                    !tools_mounts.contains(&path),
                    "{account_field} leaked {path}"
                );
            }
            assert!(!tools_mounts.contains(&CLAUDE_ACCOUNT_PATH));
        }
    }

    #[test]
    fn profile_secret_and_git_mirror_mount_exclusively_on_agent_never_tools() {
        let pod = isolated_pod(serde_json::json!({
            "pod_options": {
                "tool_isolation": true,
                "profile_secret_name": "alice-profile-v1",
                "git_mirror_claim": "buzz-git-mirror",
            },
        }));
        let spec = spec(&pod);

        // Secret volume uses defaultMode 0o400 and is non-optional.
        let profile_vol = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == PROFILE_SECRET_VOLUME)
            .expect("profile secret volume");
        let secret_src = profile_vol.secret.as_ref().expect("secret volume source");
        assert_eq!(secret_src.secret_name.as_deref(), Some("alice-profile-v1"));
        assert_eq!(secret_src.default_mode, Some(0o400));
        assert_eq!(secret_src.optional, Some(false));

        // Git mirror PVC volume is read-only.
        let mirror_vol = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == GIT_MIRROR_VOLUME)
            .expect("git mirror volume");
        let pvc_src = mirror_vol
            .persistent_volume_claim
            .as_ref()
            .expect("pvc volume source");
        assert_eq!(pvc_src.claim_name, "buzz-git-mirror");
        assert_eq!(pvc_src.read_only, Some(true));

        // Agent container mounts both read-only and receives both env vars.
        let agent = container(&pod, CONTAINER_NAME);
        let agent_mounts = agent.volume_mounts.as_ref().unwrap();
        assert!(agent_mounts.iter().any(|m| {
            m.name == PROFILE_SECRET_VOLUME
                && m.mount_path == PROFILE_MOUNT_PATH
                && m.read_only == Some(true)
        }));
        assert!(agent_mounts.iter().any(|m| {
            m.name == GIT_MIRROR_VOLUME
                && m.mount_path == GIT_MIRROR_MOUNT_PATH
                && m.read_only == Some(true)
        }));
        let agent_env = agent.env.as_ref().unwrap();
        assert!(agent_env
            .iter()
            .any(|v| v.name == PROFILE_FILE_ENV && v.value.as_deref() == Some(PROFILE_FILE_PATH)));
        assert!(agent_env.iter().any(|v| {
            v.name == GIT_MIRROR_DIR_ENV && v.value.as_deref() == Some(GIT_MIRROR_MOUNT_PATH)
        }));

        // Tools container NEVER receives either volume mount or env var.
        let tools = container(&pod, TOOLS_CONTAINER_NAME);
        let tools_mounts = tools.volume_mounts.as_ref().unwrap();
        assert!(tools_mounts
            .iter()
            .all(|m| m.name != PROFILE_SECRET_VOLUME && m.name != GIT_MIRROR_VOLUME));
        assert!(tools_mounts
            .iter()
            .all(|m| m.mount_path != PROFILE_MOUNT_PATH && m.mount_path != GIT_MIRROR_MOUNT_PATH));
        let tools_env = tools.env.as_ref().unwrap();
        assert!(tools_env
            .iter()
            .all(|v| v.name != PROFILE_FILE_ENV && v.name != GIT_MIRROR_DIR_ENV));
    }

    #[test]
    fn sandboxed_chromium_options_apply_to_agent_and_tools_while_keeping_pod_runtime_default() {
        // Default Pod preserves existing defaults: hostUsers omitted, Pod seccomp
        // RuntimeDefault, container seccomp/procMount omitted, no /dev/shm volume.
        let baseline_pod = pod();
        let baseline_spec = spec(&baseline_pod);
        assert_eq!(baseline_spec.host_users, None);
        assert_eq!(
            baseline_spec
                .security_context
                .as_ref()
                .and_then(|sc| sc.seccomp_profile.as_ref())
                .map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );
        let baseline_csc = baseline_spec.containers[0]
            .security_context
            .as_ref()
            .unwrap();
        assert_eq!(baseline_csc.seccomp_profile, None);
        assert_eq!(baseline_csc.proc_mount, None);
        assert!(baseline_spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|v| v.name != SHM_VOLUME));

        // Full user-namespace + Localhost seccomp + Unmasked procMount + /dev/shm
        // with tool_isolation enabled applies consistently to both containers.
        let pod = isolated_pod(serde_json::json!({
            "pod_options": {
                "tool_isolation": true,
                "host_users": false,
                "seccomp_localhost_profile": "buzz-worker-bwrap.json",
                "proc_mount": "Unmasked",
                "shm_size_limit": "512Mi",
            },
        }));
        let pod_spec = spec(&pod);
        assert_eq!(pod_spec.host_users, Some(false));
        assert_eq!(
            pod_spec
                .security_context
                .as_ref()
                .and_then(|sc| sc.seccomp_profile.as_ref())
                .map(|p| p.type_.as_str()),
            Some("RuntimeDefault"),
            "Pod-level seccompProfile must remain RuntimeDefault"
        );

        assert_ne!(SHM_VOLUME, TOOLS_SHM_VOLUME);
        for (name, volume) in [
            (CONTAINER_NAME, SHM_VOLUME),
            (TOOLS_CONTAINER_NAME, TOOLS_SHM_VOLUME),
        ] {
            let shm = pod_spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|v| v.name == volume)
                .and_then(|v| v.empty_dir.as_ref())
                .expect("private shm emptyDir");
            assert_eq!(shm.medium.as_deref(), Some("Memory"));
            assert_eq!(shm.size_limit.as_ref().map(|q| q.0.as_str()), Some("512Mi"));

            let c = container(&pod, name);
            let csc = c.security_context.as_ref().expect("container sc");
            let seccomp = csc
                .seccomp_profile
                .as_ref()
                .expect("container Localhost seccomp");
            assert_eq!(seccomp.type_, "Localhost", "{name}");
            assert_eq!(
                seccomp.localhost_profile.as_deref(),
                Some("buzz-worker-bwrap.json"),
                "{name}"
            );
            assert_eq!(csc.proc_mount.as_deref(), Some("Unmasked"), "{name}");
            let mounts = c.volume_mounts.as_ref().unwrap();
            assert!(
                mounts
                    .iter()
                    .any(|m| m.name == volume && m.mount_path == SHM_PATH),
                "{name} missing /dev/shm mount"
            );
        }

        // Chromium user-namespace sandbox without Unmasked proc_mount keeps
        // procMount unset (default /proc masking).
        let default_proc_pod = isolated_pod(serde_json::json!({
            "pod_options": {
                "host_users": false,
                "seccomp_localhost_profile": "buzz-worker-bwrap.json",
                "shm_size_limit": "512Mi",
            },
        }));
        let agent_csc = container(&default_proc_pod, CONTAINER_NAME)
            .security_context
            .as_ref()
            .unwrap();
        assert_eq!(agent_csc.proc_mount, None);
        assert_eq!(
            agent_csc
                .seccomp_profile
                .as_ref()
                .and_then(|p| p.localhost_profile.as_deref()),
            Some("buzz-worker-bwrap.json")
        );

        // Each new field changes the create-intent fingerprint.
        for (label, opts) in [
            ("host_users", serde_json::json!({"host_users": false})),
            (
                "seccomp_localhost_profile",
                serde_json::json!({
                    "host_users": false,
                    "seccomp_localhost_profile": "buzz-worker-bwrap.json",
                }),
            ),
            (
                "proc_mount",
                serde_json::json!({
                    "host_users": false,
                    "proc_mount": "Unmasked",
                }),
            ),
            (
                "shm_size_limit",
                serde_json::json!({"shm_size_limit": "512Mi"}),
            ),
        ] {
            let fingerprint = |opts: &serde_json::Value| {
                let cfg = config::parse(&serde_json::json!({
                    "namespace": "buzz-agents-test",
                    "image": format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64)),
                    "pod_options": opts,
                }))
                .unwrap();
                intent_template(&cfg, ["BUZZ_RELAY_URL".to_string()]).fingerprint()
            };
            let fp = fingerprint(&opts);
            let mut baseline = opts;
            baseline.as_object_mut().unwrap().remove(label);
            let baseline_fp = fingerprint(&baseline);
            assert_ne!(fp, baseline_fp, "{label} did not change fingerprint");
        }
    }
}
