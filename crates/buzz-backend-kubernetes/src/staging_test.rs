//! Opt-in Staging Tester sandbox profile (`LDEV-169`).
//!
//! Renders the immutable Pod contract for an explicitly owner-authorized,
//! isolated, fresh interactive staging recording session. Every security-sensitive
//! field (label, ServiceAccount, PriorityClass, CA ConfigMap/key/mount, and the
//! exact three internal staging hostnames) is pinned by the enum variant so
//! neither callers nor configuration typos can widen private access or weaken
//! TLS or Pod security.

use k8s_openapi::api::core::v1::{
    ConfigMapVolumeSource, EnvVar, HostAlias, KeyToPath, Volume, VolumeMount,
};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Immutable label key marking a staging-test recording Sandbox and Pod.
pub const STAGING_TEST_PROFILE_LABEL: &str = "buzz.voltage.cloud/staging-test-profile";

/// Profile identifier for the staging checkout/admin walkthrough.
pub const PROFILE_CHECKOUT_ADMIN_WALKTHROUGH: &str = "checkout-admin-walkthrough";

/// Required ServiceAccount for the staging-test recording profile.
pub const SERVICE_ACCOUNT: &str = "agent-staging-test";

/// Required PriorityClass for the staging-test recording profile.
pub const PRIORITY_CLASS_NAME: &str = "buzz-agent-session";

/// Same-namespace ConfigMap holding the public staging API gateway CA.
pub const CA_CONFIGMAP_NAME: &str = "staging-api-gateway-ca";

/// ConfigMap key holding the PEM-encoded public CA certificate.
pub const CA_CONFIGMAP_KEY: &str = "ca.crt";

/// Pod volume name for the read-only gateway CA mount.
pub const CA_VOLUME_NAME: &str = "staging-gateway-ca";

/// Read-only directory mount containing [`CA_CONFIGMAP_KEY`].
pub const CA_MOUNT_DIR: &str = "/etc/gateway-ca";

/// Full container path to the read-only public gateway CA certificate.
pub const CA_MOUNT_PATH: &str = "/etc/gateway-ca/ca.crt";

/// Node.js environment variable adding the mounted public CA without disabling
/// TLS certificate validation.
pub const NODE_EXTRA_CA_CERTS_ENV: &str = "NODE_EXTRA_CA_CERTS";

/// The only internal staging hostnames mapped to the walkthrough gateway
/// Service ClusterIP. No broad private DNS or wildcard mapping is permitted.
pub const GATEWAY_HOSTNAMES: &[&str] = &[
    "admin-backend.staging.int.voltageapp.io",
    "auth.staging.int.voltageapp.io",
    "backend.staging.int.voltageapp.io",
];

/// Operator-configured parameters for the `checkout-admin-walkthrough` profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutAdminWalkthroughConfig {
    /// Operator-configured staging walkthrough gateway Service ClusterIP.
    pub gateway_cluster_ip: String,
}

/// Supported opt-in staging test sandbox profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "profile", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StagingTestProfile {
    /// Dedicated staging checkout/admin walkthrough recording sandbox.
    CheckoutAdminWalkthrough(CheckoutAdminWalkthroughConfig),
}

impl StagingTestProfile {
    /// Construct the checkout/admin walkthrough profile for a ClusterIP.
    pub fn checkout_admin_walkthrough(gateway_cluster_ip: impl Into<String>) -> Self {
        Self::CheckoutAdminWalkthrough(CheckoutAdminWalkthroughConfig {
            gateway_cluster_ip: gateway_cluster_ip.into(),
        })
    }

    /// Immutable value written to [`STAGING_TEST_PROFILE_LABEL`].
    pub const fn label_value(&self) -> &'static str {
        match self {
            Self::CheckoutAdminWalkthrough(_) => PROFILE_CHECKOUT_ADMIN_WALKTHROUGH,
        }
    }

    /// Required Kubernetes `serviceAccountName`.
    pub const fn service_account(&self) -> &'static str {
        match self {
            Self::CheckoutAdminWalkthrough(_) => SERVICE_ACCOUNT,
        }
    }

    /// Required Kubernetes `priorityClassName`.
    pub const fn priority_class_name(&self) -> &'static str {
        match self {
            Self::CheckoutAdminWalkthrough(_) => PRIORITY_CLASS_NAME,
        }
    }

    /// Configured staging walkthrough gateway Service ClusterIP.
    pub fn gateway_cluster_ip(&self) -> &str {
        match self {
            Self::CheckoutAdminWalkthrough(cfg) => cfg.gateway_cluster_ip.as_str(),
        }
    }

    /// Exact internal hostnames mapped to [`Self::gateway_cluster_ip`].
    pub const fn gateway_hostnames(&self) -> &'static [&'static str] {
        match self {
            Self::CheckoutAdminWalkthrough(_) => GATEWAY_HOSTNAMES,
        }
    }

    /// Validate all operator-supplied fields of this profile.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::CheckoutAdminWalkthrough(cfg) => {
                validate_gateway_cluster_ip(&cfg.gateway_cluster_ip)?;
                Ok(())
            }
        }
    }

    /// Read-only ConfigMap volume projecting only `ca.crt` from
    /// `staging-api-gateway-ca`.
    pub fn ca_volume(&self) -> Volume {
        Volume {
            name: CA_VOLUME_NAME.to_string(),
            config_map: Some(ConfigMapVolumeSource {
                name: CA_CONFIGMAP_NAME.to_string(),
                items: Some(vec![KeyToPath {
                    key: CA_CONFIGMAP_KEY.to_string(),
                    path: CA_CONFIGMAP_KEY.to_string(),
                    ..Default::default()
                }]),
                default_mode: Some(0o444),
                optional: Some(false),
            }),
            ..Default::default()
        }
    }

    /// Read-only mount exposing `/etc/gateway-ca/ca.crt`.
    pub fn ca_volume_mount(&self) -> VolumeMount {
        VolumeMount {
            name: CA_VOLUME_NAME.to_string(),
            mount_path: CA_MOUNT_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        }
    }

    /// Provider-controlled `NODE_EXTRA_CA_CERTS` container environment variable.
    pub fn node_ca_env(&self) -> EnvVar {
        EnvVar {
            name: NODE_EXTRA_CA_CERTS_ENV.to_string(),
            value: Some(CA_MOUNT_PATH.to_string()),
            ..Default::default()
        }
    }

    /// Kubernetes `hostAliases` mapping only the three contract hostnames to
    /// the configured gateway Service ClusterIP.
    pub fn host_aliases(&self) -> Vec<HostAlias> {
        vec![HostAlias {
            ip: self.gateway_cluster_ip().to_string(),
            hostnames: Some(
                self.gateway_hostnames()
                    .iter()
                    .map(|host| (*host).to_string())
                    .collect(),
            ),
        }]
    }
}

/// Validate that `raw` is a canonical Kubernetes Service ClusterIP and not a
/// loopback, unspecified, multicast, broadcast, or link-local/IMDS address.
pub fn validate_gateway_cluster_ip(raw: &str) -> Result<IpAddr, String> {
    if raw.trim() != raw || raw.is_empty() {
        return Err("gateway_cluster_ip must be a canonical IP address without whitespace".into());
    }
    let ip: IpAddr = raw
        .parse()
        .map_err(|_| format!("gateway_cluster_ip {raw:?} is not a valid IP address"))?;
    let forbidden = match ip {
        IpAddr::V4(v4) => {
            v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_link_local()
        }
        IpAddr::V6(v6) => {
            let mapped_forbidden = v6.to_ipv4_mapped().is_some_and(|v4| {
                v4.is_unspecified()
                    || v4.is_loopback()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || v4.is_link_local()
            });
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || mapped_forbidden
        }
    };
    if forbidden {
        return Err(format!(
            "gateway_cluster_ip {raw:?} must not be unspecified, loopback, multicast, broadcast, or link-local"
        ));
    }
    Ok(ip)
}

/// Environment variable names that must never be provisioned into a
/// staging-test recording sandbox (AWS/staff credentials, developer profiles,
/// shared checkpoints, sharing/continuation markers, or TLS validation bypass).
pub fn is_forbidden_staging_test_env_key(key: &str) -> bool {
    const EXACT: &[&str] = &[
        "BUZZ_DEVELOPER_PROFILE_ARN",
        "BUZZ_DEVELOPER_PROFILE_FILE",
        "BUZZ_DEVELOPER_ID",
        "BUZZ_CHECKPOINT_BUCKET",
        "BUZZ_CHECKPOINT_PREFIX",
        "BUZZ_ACP_SHARING_MANAGER",
        "BUZZ_ACP_ACCOUNT_CONTINUATION",
        "OP_SERVICE_ACCOUNT_TOKEN",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "NODE_TLS_REJECT_UNAUTHORIZED",
    ];
    key.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("AWS_"))
        || EXACT
            .iter()
            .any(|forbidden| key.eq_ignore_ascii_case(forbidden))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_cluster_ips_and_rejects_unsafe_addresses() {
        for good in ["10.100.42.19", "172.20.0.10", "fd00::1234"] {
            assert!(validate_gateway_cluster_ip(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            " 10.100.42.19",
            "10.100.42.19 ",
            "10.100.42.19/32",
            "10.100.42.19:443",
            "gateway.staging.svc.cluster.local",
            "0.0.0.0",
            "127.0.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "ff02::1",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
        ] {
            assert!(validate_gateway_cluster_ip(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn identifies_forbidden_staging_test_env_keys() {
        for key in [
            "BUZZ_DEVELOPER_PROFILE_ARN",
            "buzz_developer_profile_file",
            "BUZZ_DEVELOPER_ID",
            "BUZZ_CHECKPOINT_BUCKET",
            "BUZZ_CHECKPOINT_PREFIX",
            "AWS_ACCESS_KEY_ID",
            "aws_role_arn",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "OP_SERVICE_ACCOUNT_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "NODE_TLS_REJECT_UNAUTHORIZED",
        ] {
            assert!(is_forbidden_staging_test_env_key(key), "{key}");
        }
        assert!(!is_forbidden_staging_test_env_key("BUZZ_RELAY_URL"));
        assert!(!is_forbidden_staging_test_env_key(
            "BUZZ_SANDBOX_CHECKPOINT"
        ));
    }

    fn test_image() -> String {
        format!("ghcr.io/example/buzz-agent@sha256:{}", "a".repeat(64))
    }

    fn test_identity() -> crate::naming::AgentIdentity {
        use nostr::nips::nip19::ToBech32;
        let keys = nostr::Keys::generate();
        crate::naming::AgentIdentity::from_nsec(&keys.secret_key().to_bech32().unwrap()).unwrap()
    }

    fn valid_provider_json(tool_isolation: bool) -> serde_json::Value {
        serde_json::json!({
            "namespace": "buzz-agent-staging-tee8z",
            "image": test_image(),
            "service_account": SERVICE_ACCOUNT,
            "pod_options": {
                "active_deadline_seconds": 3600,
                "priority_class_name": PRIORITY_CLASS_NAME,
                "tool_isolation": tool_isolation,
                "staging_test_profile": {
                    "profile": PROFILE_CHECKOUT_ADMIN_WALKTHROUGH,
                    "gateway_cluster_ip": "10.100.42.19",
                }
            }
        })
    }

    #[test]
    fn pod_renders_exact_staging_test_contract_and_preserves_security() {
        for tool_isolation in [false, true] {
            let cfg = crate::config::parse(&valid_provider_json(tool_isolation)).unwrap();
            let id = test_identity();
            let fp =
                crate::pod::intent_template(&cfg, ["BUZZ_RELAY_URL".to_string()]).fingerprint();
            let pod = crate::pod::build_pod(&id, &cfg, "gen00001", &fp);

            assert_eq!(
                pod.metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(STAGING_TEST_PROFILE_LABEL))
                    .map(String::as_str),
                Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH)
            );
            let spec = pod.spec.as_ref().unwrap();
            assert_eq!(spec.service_account_name.as_deref(), Some(SERVICE_ACCOUNT));
            assert_eq!(
                spec.priority_class_name.as_deref(),
                Some(PRIORITY_CLASS_NAME)
            );
            assert_eq!(spec.automount_service_account_token, Some(false));
            assert_eq!(spec.enable_service_links, Some(false));
            assert_eq!(spec.share_process_namespace, Some(false));
            assert!(spec.host_network.is_none() || spec.host_network == Some(false));
            assert!(spec.host_pid.is_none() || spec.host_pid == Some(false));
            assert!(spec.host_ipc.is_none() || spec.host_ipc == Some(false));

            // Exact 3 internal staging hostnames mapped to the configured ClusterIP.
            let aliases = spec.host_aliases.as_ref().expect("hostAliases");
            assert_eq!(aliases.len(), 1);
            assert_eq!(aliases[0].ip, "10.100.42.19");
            assert_eq!(
                aliases[0].hostnames.as_deref(),
                Some(
                    [
                        "admin-backend.staging.int.voltageapp.io".to_string(),
                        "auth.staging.int.voltageapp.io".to_string(),
                        "backend.staging.int.voltageapp.io".to_string(),
                    ]
                    .as_slice()
                )
            );

            // Read-only ConfigMap volume projecting only ca.crt from staging-api-gateway-ca.
            let ca_vol = spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|v| v.name == CA_VOLUME_NAME)
                .expect("staging-gateway-ca volume");
            let cm = ca_vol.config_map.as_ref().expect("configMap volume source");
            assert_eq!(cm.name, CA_CONFIGMAP_NAME);
            assert_eq!(cm.optional, Some(false));
            assert_eq!(cm.default_mode, Some(0o444));
            let items = cm.items.as_ref().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].key, CA_CONFIGMAP_KEY);
            assert_eq!(items[0].path, CA_CONFIGMAP_KEY);

            // Both agent (and tools when isolated) mount CA read-only and set NODE_EXTRA_CA_CERTS.
            assert_eq!(spec.containers.len(), if tool_isolation { 2 } else { 1 });
            for container in &spec.containers {
                let mount = container
                    .volume_mounts
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|m| m.name == CA_VOLUME_NAME)
                    .expect("ca volume mount");
                assert_eq!(mount.mount_path, CA_MOUNT_DIR);
                assert_eq!(mount.read_only, Some(true));
                let node_ca = container
                    .env
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|e| e.name == NODE_EXTRA_CA_CERTS_ENV)
                    .expect("NODE_EXTRA_CA_CERTS");
                assert_eq!(node_ca.value.as_deref(), Some(CA_MOUNT_PATH));
                let sc = container.security_context.as_ref().unwrap();
                assert_eq!(sc.allow_privilege_escalation, Some(false));
                assert_eq!(
                    sc.capabilities.as_ref().and_then(|c| c.drop.as_ref()),
                    Some(&vec!["ALL".to_string()])
                );
            }
        }

        // Standard pods remain completely unchanged.
        let plain = crate::config::parse(&serde_json::json!({
            "namespace": "buzz-agent-staging-tee8z",
            "image": test_image(),
        }))
        .unwrap();
        let fp = crate::pod::intent_template(&plain, ["BUZZ_RELAY_URL".to_string()]).fingerprint();
        let pod = crate::pod::build_pod(&test_identity(), &plain, "gen00001", &fp);
        assert!(!pod
            .metadata
            .labels
            .as_ref()
            .unwrap()
            .contains_key(STAGING_TEST_PROFILE_LABEL));
        let spec = pod.spec.as_ref().unwrap();
        assert!(spec.host_aliases.is_none());
        assert!(spec.enable_service_links.is_none());
        assert!(!spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .any(|v| v.name == CA_VOLUME_NAME));
    }

    #[test]
    fn config_rejects_wrong_sa_priority_class_or_credentialed_combinations() {
        let base = valid_provider_json(false);

        let mut wrong_sa = base.clone();
        wrong_sa["service_account"] = "agent-workspace".into();
        assert!(crate::config::parse(&wrong_sa).is_err());

        let mut missing_sa = base.clone();
        missing_sa
            .as_object_mut()
            .unwrap()
            .remove("service_account");
        assert!(crate::config::parse(&missing_sa).is_err());

        let mut wrong_pc = base.clone();
        wrong_pc["pod_options"]["priority_class_name"] = "other-class".into();
        assert!(crate::config::parse(&wrong_pc).is_err());

        let mut with_irsa = base.clone();
        with_irsa["pod_options"]["eks_irsa"] = serde_json::json!({
            "region": "us-west-2",
            "roles": {"buzz-agent-staging-tee8z/agent-staging-test": "arn:aws:iam::123:role/r"}
        });
        assert!(crate::config::parse(&with_irsa).is_err());

        let mut with_subagents = base.clone();
        with_subagents["pod_options"]["enable_subagents"] = true.into();
        assert!(crate::config::parse(&with_subagents).is_err());

        let mut with_profile_secret = base.clone();
        with_profile_secret["pod_options"]["profile_secret_name"] = "tee8z-profile".into();
        assert!(crate::config::parse(&with_profile_secret).is_err());

        let mut with_git_mirror = base.clone();
        with_git_mirror["pod_options"]["git_mirror_claim"] = "git-mirror".into();
        assert!(crate::config::parse(&with_git_mirror).is_err());

        let mut with_brain = base.clone();
        with_brain["pod_options"]["brain_reader_accounts"] =
            serde_json::json!(["buzz-agent-staging-tee8z/agent-staging-test"]);
        assert!(crate::config::parse(&with_brain).is_err());

        for account_field in ["claude_account", "gemini_account", "codex_account"] {
            let mut with_account = base.clone();
            with_account[account_field] = "a".repeat(26).into();
            assert!(
                crate::config::parse(&with_account).is_err(),
                "{account_field}"
            );
        }

        let mut unknown_profile = base.clone();
        unknown_profile["pod_options"]["staging_test_profile"]["profile"] = "other".into();
        assert!(crate::config::parse(&unknown_profile).is_err());

        let mut extra_field = base.clone();
        extra_field["pod_options"]["staging_test_profile"]["extra_host"] =
            "evil.example.com".into();
        assert!(crate::config::parse(&extra_field).is_err());
    }

    #[test]
    fn global_managed_defaults_reject_staging_test_profile() {
        let serde_json::Value::Object(mut defaults) = valid_provider_json(false) else {
            unreachable!()
        };
        defaults.remove("namespace");
        let err = crate::provider::check_managed_defaults(&defaults).unwrap_err();
        assert!(err.contains("staging_test_profile"), "{err}");
    }

    #[tokio::test]
    async fn sandbox_deploy_enforces_fresh_isolation_no_reuse_and_no_checkpoints() {
        use crate::lifecycle::{
            sandbox_resource, CHECKPOINT, CHECKPOINT_UNCONFIGURED, ENDED_AT, ENDED_REASON,
            LIFECYCLE, LIFECYCLE_ENDED,
        };
        use crate::sandbox::{Options, Recovery, RecoveryMode, SwarmMeta};
        use crate::sandbox_fake as fake;
        use crate::wire::ErrorCode;
        use std::collections::BTreeMap;

        let state = fake::Shared::default();
        let client = fake::client(&state);
        let id = test_identity();
        let owner = "3".repeat(64);
        let channel = uuid::Uuid::new_v4().to_string();
        let thread_root = "c".repeat(64);
        let scope = Options::Thread {
            channel_id: channel.clone(),
            thread_root: thread_root.clone(),
            recovery: None,
            swarm: None,
        };
        let cfg = crate::config::parse(&valid_provider_json(true)).unwrap();
        let staging_env = || {
            BTreeMap::from([
                (
                    "BUZZ_RELAY_URL".into(),
                    "wss://relay.example.invalid".into(),
                ),
                ("BUZZ_SANDBOX_CHECKPOINT".into(), "disabled".into()),
            ])
        };

        // Forbidden env vars and checkpointing are refused at the provider boundary.
        for (bad_key, bad_val) in [
            (
                "BUZZ_DEVELOPER_PROFILE_ARN",
                "arn:aws:secretsmanager:us-west-2:0:secret:p",
            ),
            ("AWS_ROLE_ARN", "arn:aws:iam::123:role/r"),
            ("NODE_TLS_REJECT_UNAUTHORIZED", "0"),
            ("BUZZ_CHECKPOINT_BUCKET", "checkpoints"),
        ] {
            let mut env = staging_env();
            env.insert(bad_key.into(), bad_val.into());
            let err = crate::sandbox::deploy(client.clone(), &id, &cfg, &scope, &owner, env)
                .await
                .unwrap_err();
            assert!(err.message.contains(bad_key), "{bad_key}: {err}");
        }

        // Swarm scope is refused for staging_test_profile.
        let swarm_scope = Options::Thread {
            channel_id: channel.clone(),
            thread_root: thread_root.clone(),
            recovery: None,
            swarm: Some(SwarmMeta {
                swarm_id: uuid::Uuid::new_v4().to_string(),
                worker: "loki-1".into(),
                parent_thread_root: None,
                role: Some("builder".into()),
                owned_paths: vec![],
            }),
        };
        assert!(crate::sandbox::deploy(
            client.clone(),
            &id,
            &cfg,
            &swarm_scope,
            &owner,
            staging_env(),
        )
        .await
        .is_err());

        // Positive: fresh staging-test Sandbox deploys cleanly.
        let name = crate::sandbox::deploy(client.clone(), &id, &cfg, &scope, &owner, staging_env())
            .await
            .unwrap();

        let api: kube::Api<kube::core::DynamicObject> =
            kube::Api::namespaced_with(client.clone(), &cfg.namespace, &sandbox_resource());
        let sb = api.get(&name).await.unwrap();
        assert_eq!(
            sb.metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(STAGING_TEST_PROFILE_LABEL))
                .map(String::as_str),
            Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH)
        );
        let pod_spec = &sb.data["spec"]["podTemplate"]["spec"];
        assert_eq!(pod_spec["serviceAccountName"], SERVICE_ACCOUNT);
        assert_eq!(pod_spec["priorityClassName"], PRIORITY_CLASS_NAME);
        assert_eq!(pod_spec["automountServiceAccountToken"], false);
        assert_eq!(pod_spec["enableServiceLinks"], false);
        assert_eq!(pod_spec["hostAliases"][0]["ip"], "10.100.42.19");

        // Second staging-test deploy on the same thread is refused (must be fresh).
        let reuse_err =
            crate::sandbox::deploy(client.clone(), &id, &cfg, &scope, &owner, staging_env())
                .await
                .unwrap_err();
        assert_eq!(reuse_err.code, Some(ErrorCode::ConfigDiffers));

        // Standard session cannot reuse the live staging-test Sandbox.
        let standard_cfg = crate::config::parse(&serde_json::json!({
            "namespace": "buzz-agent-staging-tee8z",
            "image": test_image(),
            "pod_options": {"active_deadline_seconds": 3600}
        }))
        .unwrap();
        let standard_env = || {
            BTreeMap::from([
                (
                    "BUZZ_RELAY_URL".into(),
                    "wss://relay.example.invalid".into(),
                ),
                ("BUZZ_CHECKPOINT_BUCKET".into(), "checkpoints".into()),
                ("BUZZ_CHECKPOINT_PREFIX".into(), "tee8z/".into()),
            ])
        };
        let std_reuse_err = crate::sandbox::deploy(
            client.clone(),
            &id,
            &standard_cfg,
            &scope,
            &owner,
            standard_env(),
        )
        .await
        .unwrap_err();
        assert_eq!(std_reuse_err.code, Some(ErrorCode::ConfigDiffers));

        // Mark the staging-test Sandbox as an ended tombstone; standard checkpoint recovery
        // must be refused (no checkpoint sharing across profiles).
        let mut tomb = sb.clone();
        tomb.data["spec"]["operatingMode"] = serde_json::json!("Suspended");
        let annotations = tomb.metadata.annotations.get_or_insert_with(BTreeMap::new);
        annotations.insert(LIFECYCLE.into(), LIFECYCLE_ENDED.into());
        annotations.insert(ENDED_REASON.into(), "stopped".into());
        annotations.insert(ENDED_AT.into(), "2026-12-30T18:00:00Z".into());
        annotations.insert(CHECKPOINT.into(), CHECKPOINT_UNCONFIGURED.into());
        api.replace(&name, &kube::api::PostParams::default(), &tomb)
            .await
            .unwrap();

        let ckpt_scope = Options::Thread {
            channel_id: channel.clone(),
            thread_root: thread_root.clone(),
            recovery: Some(Recovery {
                mode: RecoveryMode::Checkpoint,
                ended_before: None,
                unless_stopped: false,
            }),
            swarm: None,
        };
        let ckpt_err = crate::sandbox::deploy(
            client.clone(),
            &id,
            &standard_cfg,
            &ckpt_scope,
            &owner,
            standard_env(),
        )
        .await
        .unwrap_err();
        assert_eq!(ckpt_err.code, Some(ErrorCode::NoCheckpoint));

        // Staging-test recovery (Checkpoint or Fresh) is also refused.
        for mode in [RecoveryMode::Checkpoint, RecoveryMode::Fresh] {
            let rec_scope = Options::Thread {
                channel_id: channel.clone(),
                thread_root: thread_root.clone(),
                recovery: Some(Recovery {
                    mode,
                    ended_before: None,
                    unless_stopped: false,
                }),
                swarm: None,
            };
            let err = crate::sandbox::deploy(
                client.clone(),
                &id,
                &cfg,
                &rec_scope,
                &owner,
                staging_env(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, Some(ErrorCode::ConfigDiffers));
        }
    }
}
