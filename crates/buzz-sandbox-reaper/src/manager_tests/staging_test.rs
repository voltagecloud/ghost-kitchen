//! Offline positive and rejection tests for the opt-in Staging Tester launcher (`LDEV-169`).

use super::*;
use buzz_backend_kubernetes::lifecycle::sandbox_resource;
use buzz_backend_kubernetes::staging_test::{
    CA_CONFIGMAP_NAME, CA_MOUNT_DIR, CA_MOUNT_PATH, CA_VOLUME_NAME, NODE_EXTRA_CA_CERTS_ENV,
    PRIORITY_CLASS_NAME, PROFILE_CHECKOUT_ADMIN_WALKTHROUGH, SERVICE_ACCOUNT,
    STAGING_TEST_PROFILE_LABEL,
};
use k8s_openapi::api::core::v1::Secret;
use kube::api::Api;

const TEE8Z_NS: &str = "buzz-agent-staging-tee8z";
const CHANNEL_ID: &str = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
const GATEWAY_IP: &str = "10.100.42.19";

fn staging_config_json(enabled: bool, allowed_agents: Vec<String>) -> Value {
    let mut value = config_json(&[("tee8z", &owner()), ("another-dev", &stranger())]);
    value["developers"]["tee8z"]["staging_test"] = json!({
        "enabled": enabled,
        "profiles": {
            PROFILE_CHECKOUT_ADMIN_WALKTHROUGH: {
                "service_account": SERVICE_ACCOUNT,
                "priority_class_name": PRIORITY_CLASS_NAME,
                "gateway_cluster_ip": GATEWAY_IP,
                "allowed_agents": allowed_agents,
            }
        }
    });
    value
}

fn staging_manager(
    state: &buzz_backend_kubernetes::sandbox_fake::Shared,
    config: ManagerConfig,
    deny_relay: std::sync::Arc<deny_only::FakeRelay>,
) -> Manager {
    let mut defaults = serde_json::Map::new();
    defaults.insert(
        "image".into(),
        format!("example.invalid/sprig@sha256:{}", "a".repeat(64)).into(),
    );
    defaults.insert("service_account".into(), "agent-workspace".into());
    defaults.insert(
        "pod_options".into(),
        json!({
            "active_deadline_seconds": 3600,
            "enable_subagents": true,
            "tool_isolation": true,
            "profile_secret_name": "tee8z-profile",
            "git_mirror_claim": "git-mirror",
            "eks_irsa": {
                "region": "us-west-2",
                "roles": {
                    "buzz-agent-staging-tee8z/agent-workspace": "arn:aws:iam::123456789012:role/dev"
                }
            }
        }),
    );
    Manager::new(
        manager_keys(),
        config,
        buzz_backend_kubernetes::sandbox_fake::client(state),
        crate::enroll::tests::offline(Default::default()),
    )
    .with_sandbox_defaults(defaults)
    .with_list_relay("wss://relay.example.invalid", None)
    .with_deny_relay(deny_relay)
}

async fn register_worker(
    state: &buzz_backend_kubernetes::sandbox_fake::Shared,
    worker_owner: &Keys,
    worker_agent: &Keys,
    namespace: &str,
) {
    let launch_payload = json!({
        "relay_url": "wss://relay.example.invalid",
        "private_key_nsec": worker_agent.secret_key().to_bech32().unwrap(),
        "auth_tag": tag(worker_owner, worker_agent, ""),
        "launch": {
            "owner_pubkey": worker_owner.public_key().to_hex(),
            "env": {
                "AWS_ACCESS_KEY_ID": "AKIA_SHOULD_BE_STRIPPED",
                "GITHUB_TOKEN": "ghp_should_be_stripped",
                "NODE_TLS_REJECT_UNAUTHORIZED": "0",
                "CUSTOM_RECORDING_FLAG": "1",
            },
            "policy_env": {
                "AWS_REGION": "us-west-2",
            }
        }
    });
    let reg = Registration::new(
        worker_owner.public_key(),
        worker_agent.public_key(),
        launch_payload,
    )
    .unwrap();
    reg.save(
        buzz_backend_kubernetes::sandbox_fake::client(state),
        namespace,
    )
    .await
    .unwrap();
}

fn owner_trigger(signer: &Keys, addressed_agent: PublicKey, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tag(Tag::parse(["h", CHANNEL_ID]).unwrap())
        .tag(Tag::public_key(addressed_agent))
        .custom_created_at(now())
        .sign_with_keys(signer)
        .unwrap()
}

fn start_sent(
    signer: &Keys,
    addressed_agent: PublicKey,
    trigger: Event,
    profile: Option<&str>,
    request_id: &str,
) -> Sent {
    let mut body = json!({
        "agent_pubkey": addressed_agent.to_hex(),
        "relay_url": "wss://relay.example.invalid",
        "trigger": trigger,
    });
    if let Some(profile) = profile {
        body["staging_test_profile"] = profile.into();
    }
    Sent {
        signer: signer.clone(),
        op: Op::Start,
        request_id: request_id.into(),
        payload: body,
        auth: None,
        created_at: now(),
    }
}

#[test]
fn operator_config_is_disabled_by_default_and_validates_strictly() {
    // Omitted staging_test parses cleanly as None.
    let base = ManagerConfig::parse(&config_json(&[("tee8z", &owner())]).to_string()).unwrap();
    assert!(base
        .developer(&owner().public_key())
        .unwrap()
        .staging_test
        .is_none());

    // Disabled by default even when populated.
    let disabled = ManagerConfig::parse(
        &staging_config_json(false, vec![agent().public_key().to_hex()]).to_string(),
    )
    .unwrap();
    assert!(!disabled
        .developer(&owner().public_key())
        .unwrap()
        .staging_test
        .as_ref()
        .unwrap()
        .is_enabled());

    // Enabled with Loki's 64-hex pubkey succeeds.
    let enabled = ManagerConfig::parse(
        &staging_config_json(true, vec![agent().public_key().to_hex()]).to_string(),
    )
    .unwrap();
    assert!(enabled
        .developer(&owner().public_key())
        .unwrap()
        .staging_test
        .as_ref()
        .unwrap()
        .is_enabled());

    // Rejects display name string ("Loki") instead of 64-hex pubkey.
    assert!(
        ManagerConfig::parse(&staging_config_json(true, vec!["Loki".into()]).to_string()).is_err()
    );

    // Rejects empty allowlist when enabled, owner pubkey, or duplicate pubkey.
    assert!(ManagerConfig::parse(&staging_config_json(true, vec![]).to_string()).is_err());
    assert!(ManagerConfig::parse(
        &staging_config_json(true, vec![owner().public_key().to_hex()]).to_string()
    )
    .is_err());
    assert!(ManagerConfig::parse(
        &staging_config_json(
            true,
            vec![agent().public_key().to_hex(), agent().public_key().to_hex()]
        )
        .to_string()
    )
    .is_err());

    // Rejects wrong ServiceAccount, wrong PriorityClass, unsafe ClusterIP, unknown profile.
    for (field, bad) in [
        ("service_account", "agent-workspace"),
        ("priority_class_name", "other-priority"),
        ("gateway_cluster_ip", "169.254.169.254"),
        ("gateway_cluster_ip", "127.0.0.1"),
    ] {
        let mut cfg = staging_config_json(true, vec![agent().public_key().to_hex()]);
        cfg["developers"]["tee8z"]["staging_test"]["profiles"]
            [PROFILE_CHECKOUT_ADMIN_WALKTHROUGH][field] = bad.into();
        assert!(
            ManagerConfig::parse(&cfg.to_string()).is_err(),
            "{field}={bad}"
        );
    }

    let mut unknown = staging_config_json(true, vec![agent().public_key().to_hex()]);
    unknown["developers"]["tee8z"]["staging_test"]["profiles"]["other-profile"] = unknown
        ["developers"]["tee8z"]["staging_test"]["profiles"][PROFILE_CHECKOUT_ADMIN_WALKTHROUGH]
        .clone();
    assert!(ManagerConfig::parse(&unknown.to_string()).is_err());
}

#[tokio::test]
async fn owner_signed_start_launches_staging_test_sandbox_and_keeps_normal_loki_unchanged() {
    let state = buzz_backend_kubernetes::sandbox_fake::Shared::default();
    let cfg = ManagerConfig::parse(
        &staging_config_json(true, vec![agent().public_key().to_hex()]).to_string(),
    )
    .unwrap();
    let manager = staging_manager(&state, cfg, Default::default());
    register_worker(&state, &owner(), &agent(), TEE8Z_NS).await;

    // 1. Direct owner-signed Op::Start with staging_test_profile launches the isolated contract.
    let trigger = owner_trigger(
        &owner(),
        agent().public_key(),
        "record checkout walkthrough",
    );
    let sent = start_sent(
        &owner(),
        agent().public_key(),
        trigger.clone(),
        Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH),
        "staging-start-1",
    );
    let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
        panic!("expected Start admission");
    };
    let reply = job.work.run(&manager).await;
    assert_eq!(reply["ok"], true, "reply: {reply}");
    let sandbox_name = reply["agent_id"].as_str().unwrap().to_owned();

    let client = buzz_backend_kubernetes::sandbox_fake::client(&state);
    let sandboxes: Api<kube::core::DynamicObject> =
        Api::namespaced_with(client.clone(), TEE8Z_NS, &sandbox_resource());
    let sb = sandboxes.get(&sandbox_name).await.unwrap();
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
    assert_eq!(pod_spec["hostAliases"][0]["ip"], GATEWAY_IP);
    assert_eq!(
        pod_spec["hostAliases"][0]["hostnames"],
        json!([
            "admin-backend.staging.int.voltageapp.io",
            "auth.staging.int.voltageapp.io",
            "backend.staging.int.voltageapp.io",
        ])
    );
    let volumes = pod_spec["volumes"].as_array().unwrap();
    assert!(volumes
        .iter()
        .any(|v| v["name"] == CA_VOLUME_NAME && v["configMap"]["name"] == CA_CONFIGMAP_NAME));
    // No IRSA token volume, no subagent token volume, no profile secret, no git mirror.
    for forbidden_vol in [
        "aws-iam-token",
        "subagent-token",
        "buzz-profile",
        "buzz-git-mirror",
    ] {
        assert!(
            !volumes.iter().any(|v| v["name"] == forbidden_vol),
            "unexpected volume {forbidden_vol}"
        );
    }
    for container in pod_spec["containers"].as_array().unwrap() {
        assert!(container["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| {
                m["name"] == CA_VOLUME_NAME
                    && m["mountPath"] == CA_MOUNT_DIR
                    && m["readOnly"] == true
            }));
        assert!(container["env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| { e["name"] == NODE_EXTRA_CA_CERTS_ENV && e["value"] == CA_MOUNT_PATH }));
    }

    // Verify bound launch Secret has zero AWS/staff/profile/checkpoint credentials.
    let secret_name = pod_spec["containers"][0]["envFrom"][0]["secretRef"]["name"]
        .as_str()
        .expect("secretRef name");
    let secrets: Api<Secret> = Api::namespaced(client.clone(), TEE8Z_NS);
    let launch_secret = secrets.get(secret_name).await.expect("bound launch Secret");
    let secret_env: BTreeMap<String, String> = if let Some(data) = &launch_secret.data {
        data.iter()
            .map(|(k, v)| (k.clone(), String::from_utf8(v.0.clone()).unwrap()))
            .collect()
    } else {
        launch_secret.string_data.clone().unwrap_or_default()
    };
    assert_eq!(
        secret_env
            .get("BUZZ_SANDBOX_CHECKPOINT")
            .map(String::as_str),
        Some("disabled")
    );
    assert_eq!(
        secret_env.get("CUSTOM_RECORDING_FLAG").map(String::as_str),
        Some("1")
    );
    for forbidden in [
        "BUZZ_DEVELOPER_PROFILE_ARN",
        "BUZZ_DEVELOPER_ID",
        "BUZZ_CHECKPOINT_BUCKET",
        "BUZZ_CHECKPOINT_PREFIX",
        "AWS_ACCESS_KEY_ID",
        "AWS_REGION",
        "GITHUB_TOKEN",
        "NODE_TLS_REJECT_UNAUTHORIZED",
    ] {
        assert!(
            !secret_env.contains_key(forbidden),
            "Secret must not contain {forbidden}"
        );
    }

    // 2. Normal Loki Op::Start (without staging_test_profile) on a fresh thread is unchanged.
    let normal_trigger = owner_trigger(&owner(), agent().public_key(), "normal Loki work");
    let normal_sent = start_sent(
        &owner(),
        agent().public_key(),
        normal_trigger,
        None,
        "normal-start-1",
    );
    let Admission::Start { job, .. } = manager.admit(&normal_sent.event(), now()) else {
        panic!("expected Start admission for normal Loki");
    };
    let normal_reply = job.work.run(&manager).await;
    assert_eq!(normal_reply["ok"], true, "normal reply: {normal_reply}");
    let normal_sb = sandboxes
        .get(normal_reply["agent_id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!normal_sb
        .metadata
        .labels
        .as_ref()
        .unwrap()
        .contains_key(STAGING_TEST_PROFILE_LABEL));
    assert_eq!(
        normal_sb.data["spec"]["podTemplate"]["spec"]["serviceAccountName"],
        "agent-workspace"
    );
    assert!(normal_sb.data["spec"]["podTemplate"]["spec"]
        .get("hostAliases")
        .is_none());
}

#[tokio::test]
async fn rejects_disabled_unallowlisted_other_owner_agent_deploy_gateway_mention_and_deny_only() {
    let state = buzz_backend_kubernetes::sandbox_fake::Shared::default();
    register_worker(&state, &owner(), &agent(), TEE8Z_NS).await;
    register_worker(&state, &owner(), &other_agent(), TEE8Z_NS).await;
    register_worker(
        &state,
        &stranger(),
        &agent(),
        "buzz-agent-staging-another-dev",
    )
    .await;

    // 1. Disabled-by-default config fails closed.
    let disabled_cfg = ManagerConfig::parse(
        &staging_config_json(false, vec![agent().public_key().to_hex()]).to_string(),
    )
    .unwrap();
    let disabled_mgr = staging_manager(&state, disabled_cfg, Default::default());
    let sent = start_sent(
        &owner(),
        agent().public_key(),
        owner_trigger(&owner(), agent().public_key(), "go"),
        Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH),
        "disabled-1",
    );
    let Admission::Start { job, .. } = disabled_mgr.admit(&sent.event(), now()) else {
        panic!("expected Start admission");
    };
    assert_eq!(
        job.work.run(&disabled_mgr).await["code"],
        "staging_test_denied"
    );

    // Enabled manager for remaining rejection checks.
    let mut enabled_json = staging_config_json(true, vec![agent().public_key().to_hex()]);
    enabled_json["shared_tasks"] = true.into();
    let enabled_cfg = ManagerConfig::parse(&enabled_json.to_string()).unwrap();
    let fake_relay = std::sync::Arc::new(deny_only::FakeRelay::default());
    let manager = staging_manager(&state, enabled_cfg, fake_relay.clone());

    // 2. Unallowlisted worker pubkey is refused.
    let unallowlisted = start_sent(
        &owner(),
        other_agent().public_key(),
        owner_trigger(&owner(), other_agent().public_key(), "go"),
        Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH),
        "unallowlisted-1",
    );
    let Admission::Start { job, .. } = manager.admit(&unallowlisted.event(), now()) else {
        panic!("expected Start admission");
    };
    assert_eq!(job.work.run(&manager).await["code"], "staging_test_denied");

    // 3. Another owner cannot select tee8z's profile.
    let other_owner = start_sent(
        &stranger(),
        agent().public_key(),
        owner_trigger(&stranger(), agent().public_key(), "go"),
        Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH),
        "other-owner-1",
    );
    let Admission::Start { job, .. } = manager.admit(&other_owner.event(), now()) else {
        panic!("expected Start admission");
    };
    assert_eq!(job.work.run(&manager).await["code"], "staging_test_denied");

    // 4. Gateway-delegated Op::Start cannot request staging_test_profile.
    let gateway_keys = keys("77");
    let delegation = buzz_sdk::gateway::Delegation::grant(
        gateway_keys.public_key(),
        now().as_secs() + 3600,
        now().as_secs(),
    )
    .unwrap()
    .sign_with_keys(&owner())
    .unwrap();
    let live = buzz_sdk::gateway::live(
        &delegation,
        owner().public_key(),
        gateway_keys.public_key(),
        now().as_secs(),
    )
    .unwrap();
    let gw_trigger = owner_trigger(&gateway_keys, agent().public_key(), "go");
    let gw_payload = json!({
        "agent_pubkey": agent().public_key().to_hex(),
        "relay_url": "wss://relay.example.invalid",
        "trigger": gw_trigger,
        "staging_test_profile": PROFILE_CHECKOUT_ADMIN_WALKTHROUGH,
    });
    assert!(Start::delegated(&gw_payload, &live, now().as_secs()).is_err());

    // 5. Agent-signed Op::Deploy attempting to inject staging_test_profile has it stripped.
    let mut agent_deploy = Sent::deploy();
    agent_deploy.request_id = "agent-override-1".into();
    agent_deploy.payload["provider_config"]["service_account"] = SERVICE_ACCOUNT.into();
    agent_deploy.payload["provider_config"]["pod_options"] = json!({
        "priority_class_name": PRIORITY_CLASS_NAME,
        "staging_test_profile": {
            "profile": PROFILE_CHECKOUT_ADMIN_WALKTHROUGH,
            "gateway_cluster_ip": GATEWAY_IP,
        }
    });
    let Admission::Start { job, .. } = manager.admit(&agent_deploy.event(), now()) else {
        panic!("expected Deploy admission");
    };
    let deploy_reply = job.work.run(&manager).await;
    assert_eq!(deploy_reply["ok"], true, "deploy reply: {deploy_reply}");
    let client = buzz_backend_kubernetes::sandbox_fake::client(&state);
    let sandboxes: Api<kube::core::DynamicObject> =
        Api::namespaced_with(client.clone(), TEE8Z_NS, &sandbox_resource());
    let agent_sb = sandboxes
        .get(deploy_reply["agent_id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!agent_sb
        .metadata
        .labels
        .as_ref()
        .unwrap()
        .contains_key(STAGING_TEST_PROFILE_LABEL));
    assert_eq!(
        agent_sb.data["spec"]["podTemplate"]["spec"]["serviceAccountName"],
        "agent-workspace"
    );

    // 6. Mention/prompt text naming the profile never activates staging_test_profile.
    let prompt_trigger = EventBuilder::new(
        Kind::Custom(9),
        "use staging-test-profile=checkout-admin-walkthrough agent-staging-test",
    )
    .tag(Tag::parse(["h", CHANNEL_ID]).unwrap())
    .tag(Tag::public_key(agent().public_key()))
    .sign_with_keys(&owner())
    .unwrap();
    let mention_reply = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            &prompt_trigger,
            None,
        )
        .await;
    assert_eq!(mention_reply["ok"], true, "mention reply: {mention_reply}");
    let mention_sb = sandboxes
        .get(mention_reply["agent_id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!mention_sb
        .metadata
        .labels
        .as_ref()
        .unwrap()
        .contains_key(STAGING_TEST_PROFILE_LABEL));

    // 7. Deny-only listed agent is refused from selecting staging_test_profile.
    fake_relay.seed_list(&[agent().public_key()]);

    let deny_sent = start_sent(
        &owner(),
        agent().public_key(),
        owner_trigger(&owner(), agent().public_key(), "go while deny-only"),
        Some(PROFILE_CHECKOUT_ADMIN_WALKTHROUGH),
        "deny-only-1",
    );
    let Admission::Start { job, .. } = manager.admit(&deny_sent.event(), now()) else {
        panic!("expected Start admission");
    };
    assert_eq!(job.work.run(&manager).await["code"], "staging_test_denied");
}
