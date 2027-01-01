use super::*;
use crate::{
    provider, sandbox_fake,
    wire::{Request, Response},
};
use nostr::{nips::nip19::ToBech32, Keys};
use serde_json::{json, Value};
use uuid::Uuid;

struct Launch {
    state: sandbox_fake::Shared,
    target: Target,
    request: Value,
    pin: String,
}

impl Launch {
    fn new() -> Self {
        Self::attempt(
            sandbox_fake::Shared::default(),
            &Keys::generate(),
            &Keys::generate(),
            &Keys::generate(),
            &Uuid::new_v4().to_string(),
            "attempt",
        )
    }

    fn attempt(
        state: sandbox_fake::Shared,
        producer: &Keys,
        chat: &Keys,
        controller: &Keys,
        channel: &str,
        attempt: &str,
    ) -> Self {
        let agent = producer.public_key();
        let owner = chat.public_key();
        let grant = ScopeGrant::sign(
            controller,
            &agent,
            ("k", "run", "session", attempt),
            &["project"],
            Timestamp::now().as_secs() + 3600,
        )
        .unwrap();
        let ids = grant.ids_for("project").unwrap();
        let root = "c".repeat(64);
        let namespace = "agents";
        let relay = "wss://example.invalid";
        let key = serde_json::to_string(&(controller.public_key(), agent, &ids)).unwrap();
        let file = hex::encode(Sha256::digest(key));
        let binding = json!([namespace, owner, relay, channel, root, file]);
        let pin = format!(
            "job-{}",
            &hex::encode(Sha256::digest(binding.to_string()))[..48]
        );
        let request = json!({
            "op":"deploy", "agent": {
                "relay_url":relay, "private_key_nsec":producer.secret_key().to_bech32().unwrap(),
                "auth_tag":buzz_sdk::nip_oa::compute_auth_tag(chat, &agent, "").unwrap(),
                "launch":{"owner_pubkey":owner.to_hex(),"env":{
                    "BUZZ_JOB_EVENT_JOURNAL":"attacker", "BUZZ_JOB_EVENT_SOCKET":"/home/agent/bad.sock"}}
            },
            "provider_config":{"sandbox":{"channel_id":channel,"thread_root":root}}
        });
        let defaults = json!({"image":format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
            "pod_options":{"active_deadline_seconds":3600,"tool_isolation":true}});
        let target = Target::Managed {
            client: sandbox_fake::client(&state),
            agent,
            owner,
            namespace: namespace.into(),
            defaults: defaults.as_object().unwrap().clone(),
            gate: None,
            env: BTreeMap::from([
                ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
                ("BUZZ_SANDBOX_CHECKPOINT".into(), "disabled".into()),
                (
                    "BUZZ_JOB_EVENT_OWNER".into(),
                    controller.public_key().to_hex(),
                ),
                (
                    "BUZZ_JOB_EVENT_GRANT".into(),
                    serde_json::to_string(&grant.to_tag().unwrap()).unwrap(),
                ),
                (
                    "BUZZ_JOB_EVENT_SCOPE".into(),
                    serde_json::to_string(&ids).unwrap(),
                ),
                ("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into()),
                (PIN.into(), pin.clone()),
            ]),
        };
        Self {
            state,
            target,
            request,
            pin,
        }
    }

    async fn deploy(&self) -> Response {
        let request: Request = serde_json::from_value(self.request.clone()).unwrap();
        provider::run(request, &self.target).await
    }

    fn env(&mut self) -> &mut BTreeMap<String, String> {
        let Target::Managed { env, .. } = &mut self.target else {
            unreachable!()
        };
        env
    }

    fn end(&self, checkpoint: &str) {
        use crate::lifecycle::{CHECKPOINT, ENDED_REASON, LIFECYCLE, LIFECYCLE_ENDED};
        let mut state = self.state.lock().unwrap();
        let sandbox = state.sandboxes.values_mut().next().unwrap();
        sandbox["spec"]["operatingMode"] = json!("Suspended");
        let annotations = &mut sandbox["metadata"]["annotations"];
        annotations[LIFECYCLE] = json!(LIFECYCLE_ENDED);
        annotations[ENDED_REASON] = json!("completed");
        annotations[CHECKPOINT] = json!(checkpoint);
        state.pods.clear();
        state.secrets.clear();
    }
}

#[tokio::test]
async fn only_the_bound_provider_mounts_the_memory_emptydir_journal() {
    let launch = Launch::new();
    for _ in 0..2 {
        if let Response::Error(error) = launch.deploy().await {
            panic!("{}", error.error);
        }
    }
    {
        let mut state = launch.state.lock().unwrap();
        assert!(state.claims.is_empty(), "must never depend on a job PVC");
        let secret = state.secrets.values().next().unwrap();
        assert!(secret["data"].get(PIN).is_none());
        let sandbox = state.sandboxes.values_mut().next().unwrap();
        let spec = &mut sandbox["spec"]["podTemplate"]["spec"];
        assert_eq!(
            spec["securityContext"]["fsGroupChangePolicy"],
            "OnRootMismatch"
        );
        // No check-job-journal initContainer; non-isolated has no initContainers at all.
        assert!(spec.get("initContainers").is_none());
        assert!(spec["volumes"].as_array().unwrap().iter().any(|v| {
            v["name"] == VOLUME
                && v["emptyDir"]["medium"] == "Memory"
                && v["emptyDir"]["sizeLimit"] == JOURNAL_SIZE_LIMIT
                && v.get("persistentVolumeClaim").is_none()
        }));
        assert!(spec["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["name"] != REPORTS && v.get("persistentVolumeClaim").is_none()));
        let agent_mounts = spec["containers"][0]["volumeMounts"].as_array().unwrap();
        assert!(agent_mounts.iter().any(|m| {
            m["name"] == VOLUME && m["mountPath"] == buzz_sdk::isolation::JOB_JOURNAL_DIR
        }));
        assert!(agent_mounts.iter().any(|m| {
            m["mountPath"] == buzz_sdk::isolation::TOOLS_SOCKET_DIR && m["readOnly"] == true
        }));
        let tools = &mut spec["containers"][1]["volumeMounts"];
        assert!(tools
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["name"] != VOLUME));
        tools
            .as_array_mut()
            .unwrap()
            .push(json!({"name":VOLUME,"mountPath":"/exposed"}));
    }
    assert!(matches!(launch.deploy().await, Response::Error(_)));
}

#[tokio::test(start_paused = true)]
async fn isolated_recovery_requires_the_original_journal_even_after_interruption() {
    let state = sandbox_fake::Shared::default();
    let (producer, chat, controller) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = Uuid::new_v4().to_string();
    let attempt = |name| {
        let mut launch =
            Launch::attempt(state.clone(), &producer, &chat, &controller, &channel, name);
        launch.env().insert(ISOLATED.into(), "1".into());
        launch
    };
    let mut launch = attempt("first");
    let mut other = attempt("second");
    assert_ne!(launch.pin, other.pin);
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    launch.end("dev/original/checkpoint.tar.gz");
    launch.request["provider_config"]["sandbox"]["recovery"] = json!({"mode":"checkpoint"});
    let original = launch.env().clone();
    let mut missing = original.clone();
    missing.retain(|key, _| !key.starts_with(crate::sandbox::JOB_EVENT_PREFIX));
    let changed_pin = other.env().clone();
    let mut ordinary = original.clone();
    ordinary.remove(ISOLATED);

    // Refusals must leave the sole recovery record intact, whether it is
    // still the ended Sandbox or the saved copy after a failed replacement.
    for interrupted in [false, true] {
        if interrupted {
            state.lock().unwrap().fail_sandbox_creates = 1;
            assert!(matches!(launch.deploy().await, Response::Error(_)));
        }
        let (sandboxes, secrets) = {
            let current = state.lock().unwrap();
            assert_eq!(current.sandboxes.is_empty(), interrupted);
            assert_eq!(current.secrets.is_empty(), !interrupted);
            (current.sandboxes.clone(), current.secrets.clone())
        };
        for settings in [&missing, &ordinary, &changed_pin] {
            launch.env().clone_from(settings);
            let Response::Error(error) = launch.deploy().await else {
                panic!("recovered an isolated workspace with changed job settings")
            };
            assert_eq!(error.error, REFUSED);
            let current = state.lock().unwrap();
            assert_eq!(current.sandboxes, sandboxes);
            assert_eq!(current.secrets, secrets);
            assert!(current.pods.is_empty());
        }
        launch.env().clone_from(&original);
    }
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    let current = state.lock().unwrap();
    assert_eq!(current.pods.len(), 1);
    assert!(!current.secrets.keys().any(|key| key.ends_with("-recovery")));
}

#[tokio::test]
async fn invalid_bindings_refuse_before_creating_any_sandbox() {
    for (key, value) in [
        (PIN, "unrelated"),
        ("BUZZ_JOB_EVENT_GRANT", "[]"),
        ("BUZZ_JOB_EVENT_SCOPE", "{}"),
        ("BUZZ_DEVELOPER_ID", ""),
        ("BUZZ_DENY_ONLY", "1"),
        ("BUZZ_JOB_EVENT_SOCKET", "/home/agent/other.sock"),
    ] {
        let mut launch = Launch::new();
        launch.env().insert(key.into(), value.into());
        assert!(matches!(launch.deploy().await, Response::Error(_)), "{key}");
        assert!(launch.state.lock().unwrap().sandboxes.is_empty());
    }
    let mut launch = Launch::new();
    launch.request["provider_config"]["sandbox"]["thread_root"] = json!("b".repeat(64));
    assert!(matches!(launch.deploy().await, Response::Error(_)));
    assert!(launch.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn request_cannot_opt_in_even_with_a_valid_pin() {
    let mut launch = Launch::new();
    let pin = launch.env().remove(PIN).unwrap();
    launch
        .env()
        .retain(|k, _| !k.starts_with("BUZZ_JOB_EVENT_"));
    launch.request["agent"]["launch"]["env"][PIN] = json!(pin);
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    let state = launch.state.lock().unwrap();
    let spec = &state.sandboxes.values().next().unwrap()["spec"]["podTemplate"]["spec"];
    assert_eq!(
        spec["securityContext"]["fsGroupChangePolicy"],
        "OnRootMismatch"
    );
    assert!(spec.get("initContainers").is_none());
    assert!(spec["volumes"].as_array().unwrap().iter().all(|v| {
        v.get("persistentVolumeClaim").is_none() && v["name"] != VOLUME && v["name"] != REPORTS
    }));
}

#[tokio::test]
async fn pod_round_trip_may_omit_an_empty_value_but_not_the_variable() {
    let launch = Launch::new();
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    let state = launch.state.lock().unwrap();
    let sandbox = state.sandboxes.values().next().unwrap();
    let expected: PodSpec =
        serde_json::from_value(sandbox["spec"]["podTemplate"]["spec"].clone()).unwrap();
    let mut actual = expected.clone();
    let env = actual.containers[0].env.as_mut().unwrap();
    let index = env
        .iter()
        .position(|v| v.value.as_deref() == Some(""))
        .unwrap();
    env[index].value = None;
    assert_eq!(verify(Some(&actual), Some(&expected)), Ok(()));

    let check = |spec: &PodSpec| assert_eq!(verify(Some(spec), Some(&expected)), Err(REFUSED));
    actual.containers[0].env.as_mut().unwrap()[index].value = Some("other".into());
    check(&actual);
    let env = actual.containers[0].env.as_mut().unwrap();
    env[index].value = None;
    env[index].value_from = Some(Default::default());
    check(&actual);
    actual.containers[0].env.as_mut().unwrap().remove(index);
    check(&actual);
}

#[test]
fn journal_requires_the_expected_user_namespace() {
    let mut expected = PodSpec {
        automount_service_account_token: Some(false),
        ..Default::default()
    };
    let mut actual = expected.clone();
    actual.host_users = Some(true);
    assert_eq!(verify(Some(&actual), Some(&expected)), Ok(()));
    expected.host_users = Some(false);
    for host_users in [None, Some(true)] {
        actual.host_users = host_users;
        assert_eq!(verify(Some(&actual), Some(&expected)), Err(REFUSED));
    }
    assert_eq!(verify(Some(&expected), Some(&expected)), Ok(()));
}

#[tokio::test]
async fn pod_mutations_cannot_hide_the_journal_or_weaken_isolation() {
    let mut launch = Launch::new();
    launch.env().insert(ISOLATED.into(), "1".into());
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    let original = launch
        .state
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .next()
        .unwrap()["spec"]["podTemplate"]["spec"]
        .clone();
    for change in [
        "shadow",
        "sidecar_policy",
        "tools_env",
        "Always",
        "OnFailure",
        "deadline",
        "hostPID",
        "hostIPC",
        "hostNetwork",
    ] {
        let mut spec = original.clone();
        let tools = &mut spec["initContainers"][0];
        match change {
            "Always" | "OnFailure" => spec["restartPolicy"] = json!(change),
            "deadline" => spec["activeDeadlineSeconds"] = Value::Null,
            "hostPID" | "hostIPC" | "hostNetwork" => spec[change] = json!(true),
            "sidecar_policy" => tools["restartPolicy"] = Value::Null,
            "tools_env" => tools["env"] = json!([{"name":"PATH","value":"/tmp"}]),
            _ => spec["containers"][0]["volumeMounts"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"workspace","mountPath":"/run/buzz-job/private"})),
        }
        launch
            .state
            .lock()
            .unwrap()
            .sandboxes
            .values_mut()
            .next()
            .unwrap()["spec"]["podTemplate"]["spec"] = spec;
        let Response::Error(error) = launch.deploy().await else {
            panic!("accepted {change}")
        };
        assert_eq!(error.error, REFUSED);
    }
}

#[tokio::test]
async fn isolated_observations_need_a_manager_pin_and_read_only_tools_mount() {
    let mut launch = Launch::new();
    launch.env().insert(ISOLATED.into(), "1".into());
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    {
        let mut state = launch.state.lock().unwrap();
        assert!(state.secrets.values().next().unwrap()["data"]
            .get(ISOLATED)
            .is_none());
        let sandbox = state.sandboxes.values_mut().next().unwrap();
        let spec = &mut sandbox["spec"]["podTemplate"]["spec"];
        assert!(spec["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == REPORTS && v["emptyDir"]["sizeLimit"] == "1Mi"));
        assert!(spec["volumes"].as_array().unwrap().iter().any(|v| {
            v["name"] == VOLUME
                && v["emptyDir"]["medium"] == "Memory"
                && v["emptyDir"]["sizeLimit"] == JOURNAL_SIZE_LIMIT
        }));
        assert_eq!(spec["containers"].as_array().unwrap().len(), 1);
        let init_containers = spec["initContainers"].as_array().unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0]["name"], "tools");
        assert_eq!(init_containers[0]["restartPolicy"], "Always");
        assert!(init_containers[0].get("envFrom").is_none());
        for (index, key) in ["containers", "initContainers"].into_iter().enumerate() {
            let mounts = spec[key][0]["volumeMounts"].as_array_mut().unwrap();
            if index == 1 {
                assert!(mounts.iter().all(|m| m["name"] != VOLUME));
            } else {
                assert!(mounts.iter().any(|m| m["name"] == VOLUME));
            }
            let mount = mounts.iter_mut().find(|m| m["name"] == REPORTS).unwrap();
            assert_eq!(
                mount["mountPath"],
                ["/run/buzz-observations", "/run/buzz-tools-observations"][index]
            );
            assert_eq!(mount["readOnly"].as_bool().unwrap_or_default(), index == 1);
            if index == 1 {
                mount["readOnly"] = json!(false);
            }
        }
    }
    assert!(matches!(launch.deploy().await, Response::Error(_)));

    let mut invalid = Launch::new();
    invalid.env().insert(ISOLATED.into(), "on".into());
    assert!(matches!(invalid.deploy().await, Response::Error(_)));
    invalid.env().remove(PIN);
    invalid.env().remove("BUZZ_JOB_EVENT_SOCKET");
    invalid.env().insert(ISOLATED.into(), "1".into());
    assert!(matches!(invalid.deploy().await, Response::Error(_)));
}

#[tokio::test]
async fn all_routed_subscriptions_work_uniformly_with_job_journal_and_isolated_observations() {
    for account_field in ["claude_account", "codex_account", "gemini_account"] {
        let mut launch = Launch::new();
        launch.env().insert(ISOLATED.into(), "1".into());
        if let Target::Managed { defaults, .. } = &mut launch.target {
            defaults.insert(account_field.into(), json!("a".repeat(26)));
        }
        let resp = launch.deploy().await;
        assert!(
            matches!(resp, Response::Deploy(_)),
            "{account_field} must work uniformly with job_journal + isolated observations: {resp:?}"
        );
        let state = launch.state.lock().unwrap();
        let sandbox = state.sandboxes.values().next().unwrap();
        let spec = &sandbox["spec"]["podTemplate"]["spec"];
        assert_eq!(
            spec["securityContext"]["fsGroupChangePolicy"],
            "OnRootMismatch"
        );
        // Tools native sidecar is initContainers[0] (no check-job-journal initContainer)
        // and never sees the job journal, account PVC, or provider login dirs.
        assert_eq!(spec["initContainers"].as_array().unwrap().len(), 1);
        assert_eq!(spec["initContainers"][0]["name"], "tools");
        let tools_mounts = spec["initContainers"][0]["volumeMounts"]
            .as_array()
            .unwrap();
        assert!(tools_mounts.iter().all(|m| m["name"] != VOLUME));
        assert!(tools_mounts.iter().all(|m| m["name"] != "claude-account"));
        assert!(tools_mounts.iter().all(|m| !m["name"]
            .as_str()
            .unwrap_or_default()
            .starts_with("provider-")));
    }
}

#[tokio::test]
async fn direct_http_ingest_mounts_0400_sandbox_owned_secret_only_on_agent() {
    for with_grant in [true, false] {
        let mut launch = Launch::new();
        let ingest_url =
            "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events";
        let ingest_token = "scoped-observer-bearer-token-secret";
        launch.env().insert(ISOLATED.into(), "1".into());
        launch.env().insert(INGEST_URL.into(), ingest_url.into());
        launch.env().insert(
            INGEST_TOKEN_FILE.into(),
            buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
        );
        launch
            .env()
            .insert(INGEST_TOKEN_DATA.into(), ingest_token.into());

        if !with_grant {
            // Recompute pin for direct HTTP-only mode without Nostr grant.
            let ids: ScopeIds =
                serde_json::from_str(launch.env().get("BUZZ_JOB_EVENT_SCOPE").unwrap()).unwrap();
            let Target::Managed {
                agent,
                owner,
                namespace,
                ..
            } = &launch.target
            else {
                unreachable!()
            };
            let relay = launch.request["agent"]["relay_url"].as_str().unwrap();
            let channel = launch.request["provider_config"]["sandbox"]["channel_id"]
                .as_str()
                .unwrap();
            let root = launch.request["provider_config"]["sandbox"]["thread_root"]
                .as_str()
                .unwrap();
            let key = serde_json::to_vec(&("http-ingest-v1", agent, &ids, ingest_url)).unwrap();
            let file = hex::encode(Sha256::digest(key));
            let binding =
                serde_json::to_vec(&(namespace, owner, relay, channel, root, &file)).unwrap();
            let direct_pin = format!("job-{}", &hex::encode(Sha256::digest(binding))[..48]);
            launch.env().remove("BUZZ_JOB_EVENT_GRANT");
            launch.env().remove("BUZZ_JOB_EVENT_OWNER");
            launch.env().insert(PIN.into(), direct_pin);
        }

        // First deploy + idempotent redeploy both succeed.
        for _ in 0..2 {
            let resp = launch.deploy().await;
            assert!(
                matches!(resp, Response::Deploy(_)),
                "with_grant={with_grant}: {resp:?}"
            );
        }

        {
            let mut state = launch.state.lock().unwrap();
            let sandbox = state.sandboxes.values_mut().next().unwrap();
            let sandbox_uid = sandbox["metadata"]["uid"].as_str().unwrap().to_owned();
            let generation = sandbox["metadata"]["annotations"]["sandbox.voltage.cloud/generation"]
                .as_str()
                .unwrap()
                .to_owned();
            let ingest_secret_name = Journal::ingest_secret_name(&generation);

            let spec = &mut sandbox["spec"]["podTemplate"]["spec"];
            // Volume must reference the per-Sandbox Secret with mode 0400.
            let vol = spec["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == INGEST_VOLUME)
                .expect("missing job-ingest-token volume");
            assert_eq!(vol["secret"]["secretName"], ingest_secret_name);
            assert_eq!(vol["secret"]["defaultMode"], 0o400);
            assert_eq!(vol["secret"]["optional"], false);
            assert_eq!(
                vol["secret"]["items"][0]["key"],
                buzz_sdk::isolation::JOB_INGEST_TOKEN_KEY
            );
            assert_eq!(vol["secret"]["items"][0]["mode"], 0o400);

            // Mounted read-only ONLY on `agent`, NEVER on `tools`!
            let agent_mounts = spec["containers"][0]["volumeMounts"].as_array().unwrap();
            assert!(agent_mounts.iter().any(|m| {
                m["name"] == INGEST_VOLUME
                    && m["mountPath"] == buzz_sdk::isolation::JOB_INGEST_DIR
                    && m["readOnly"] == true
            }));
            let tools_mounts = spec["initContainers"][0]["volumeMounts"]
                .as_array()
                .unwrap();
            assert!(tools_mounts.iter().all(|m| {
                m["name"] != INGEST_VOLUME
                    && m["name"] != VOLUME
                    && m["mountPath"] != buzz_sdk::isolation::JOB_INGEST_DIR
            }));

            // Verify the Secret itself: immutable, Sandbox-owned, contains only `token`.
            let ingest_secret = state
                .secrets
                .get(&ingest_secret_name)
                .expect("missing ingest token Secret");
            assert_eq!(ingest_secret["immutable"], true);
            let owners = ingest_secret["metadata"]["ownerReferences"]
                .as_array()
                .unwrap();
            assert!(owners.iter().any(|r| {
                r["apiVersion"] == "agents.x-k8s.io/v1beta1"
                    && r["kind"] == "Sandbox"
                    && r["uid"] == sandbox_uid
            }));
            let decoded = base64_decode_secret_field(&ingest_secret["data"]["token"]);
            assert_eq!(decoded, ingest_token);

            // Launch envFrom Secret must NEVER carry raw token material!
            let launch_secret = state
                .secrets
                .iter()
                .find(|(k, _)| k.as_str() != ingest_secret_name)
                .map(|(_, v)| v)
                .expect("missing launch envFrom Secret");
            assert!(launch_secret["data"].get(INGEST_TOKEN_DATA).is_none());
            assert!(launch_secret["data"].get(INGEST_TOKEN).is_none());
            assert_eq!(
                base64_decode_secret_field(&launch_secret["data"][INGEST_URL]),
                ingest_url
            );
            assert_eq!(
                base64_decode_secret_field(&launch_secret["data"][INGEST_TOKEN_FILE]),
                buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH
            );

            // Tampering to expose `job-ingest-token` on `tools` must be refused by verify().
            let sandbox = state.sandboxes.values_mut().next().unwrap();
            sandbox["spec"]["podTemplate"]["spec"]["initContainers"][0]["volumeMounts"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": INGEST_VOLUME, "mountPath": "/exposed-ingest", "readOnly": true}));
        }
        assert!(matches!(launch.deploy().await, Response::Error(_)));
    }
}

fn base64_decode_secret_field(value: &Value) -> String {
    let encoded = value.as_str().expect("base64 string");
    let raw: k8s_openapi::ByteString = serde_json::from_value(json!(encoded)).unwrap();
    String::from_utf8(raw.0).unwrap()
}

#[tokio::test]
async fn direct_http_ingest_fails_closed_on_missing_token_or_bad_url() {
    let mut bad_url = Launch::new();
    bad_url
        .env()
        .insert(INGEST_URL.into(), "ftp://bad.invalid".into());
    bad_url.env().insert(
        INGEST_TOKEN_FILE.into(),
        buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
    );
    bad_url.env().insert(INGEST_TOKEN_DATA.into(), "tok".into());
    assert!(matches!(bad_url.deploy().await, Response::Error(_)));
    assert!(bad_url.state.lock().unwrap().sandboxes.is_empty());

    let mut missing_token = Launch::new();
    missing_token.env().insert(
        INGEST_URL.into(),
        "http://order-up.svc.cluster.local:8741/api/v1/job-events".into(),
    );
    missing_token.env().insert(
        INGEST_TOKEN_FILE.into(),
        buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
    );
    assert!(matches!(missing_token.deploy().await, Response::Error(_)));
    assert!(missing_token.state.lock().unwrap().sandboxes.is_empty());

    let mut wrong_path = Launch::new();
    wrong_path.env().insert(
        INGEST_URL.into(),
        "http://order-up.svc.cluster.local:8741/api/v1/job-events".into(),
    );
    wrong_path
        .env()
        .insert(INGEST_TOKEN_FILE.into(), "/home/agent/token".into());
    wrong_path
        .env()
        .insert(INGEST_TOKEN_DATA.into(), "tok".into());
    assert!(matches!(wrong_path.deploy().await, Response::Error(_)));
    assert!(wrong_path.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn eks_job_identity_is_confined_to_the_agent_and_verified_after_admission() {
    let mut launch = Launch::new();
    launch.env().insert(ISOLATED.into(), "1".into());
    if let Target::Managed { defaults, .. } = &mut launch.target {
        defaults.insert("service_account".into(), json!("runner"));
        defaults.insert("claude_account".into(), json!("a".repeat(26)));
        defaults.get_mut("pod_options").unwrap()["eks_irsa"] = json!({
            "region":"us-west-2", "roles":{"agents/runner":"arn:aws:iam::123456789012:role/worker"}
        });
    }
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    if let Target::Managed { defaults, .. } = &mut launch.target {
        defaults.get_mut("pod_options").unwrap()["brain_reader_accounts"] =
            json!(["agents/runner"]);
    }
    assert!(matches!(launch.deploy().await, Response::Deploy(_)));
    let state = launch.state.lock().unwrap();
    let pod = &state.sandboxes.values().next().unwrap()["spec"]["podTemplate"];
    assert!(!pod.to_string().contains("brain-"));
    assert_eq!(
        pod["metadata"]["annotations"]["eks.amazonaws.com/skip-containers"],
        "agent,tools"
    );
    let spec = &pod["spec"];
    let tools = &spec["initContainers"][0];
    assert!(!tools.to_string().contains("aws-iam-token"));
    assert!(!tools.to_string().contains("AWS_"));
    let agent = &spec["containers"][0];
    assert!(agent["env"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["name"] == "AWS_ROLE_ARN"
            && v["value"] == "arn:aws:iam::123456789012:role/worker"));
    let projection = spec["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "aws-iam-token")
        .unwrap();
    assert_eq!(
        projection["projected"]["sources"][0]["serviceAccountToken"]["audience"],
        "sts.amazonaws.com"
    );
    let mount = agent["volumeMounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "aws-iam-token")
        .unwrap();
    assert_eq!(mount["readOnly"], true);
    let expected: PodSpec = serde_json::from_value(spec.clone()).unwrap();
    let mut actual = expected.clone();
    let claim = actual
        .volumes
        .as_mut()
        .unwrap()
        .iter_mut()
        .find_map(|v| v.persistent_volume_claim.as_mut())
        .unwrap();
    claim.read_only = None;
    assert_eq!(verify(Some(&actual), Some(&expected)), Ok(()));
    actual.service_account_name = Some("other".into());
    assert_eq!(verify(Some(&actual), Some(&expected)), Err(REFUSED));
    let mut actual = expected.clone();
    actual.init_containers.as_mut().unwrap()[0]
        .volume_mounts
        .as_mut()
        .unwrap()
        .push(serde_json::from_value(mount.clone()).unwrap());
    assert_eq!(verify(Some(&actual), Some(&expected)), Err(REFUSED));
}

#[test]
fn workflow_draft_v1_and_v2_journal_validation_and_strip() {
    use buzz_sdk::workflow_draft::{
        expected_branch_for_run, NormalizedWorkflowDraft, NormalizedWorkflowDraftV2, MERGE_MODE,
        PURPOSE_V2, VERSION_V2,
    };

    let owner = nostr::Keys::generate().public_key();
    let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
    let ids = ScopeIds {
        kitchen: "k".into(),
        run: run.clone(),
        session: "s".into(),
        attempt: "1".into(),
        project: "ghost-kitchen".into(),
    };
    let now = Timestamp::now().as_secs();
    let mut env = BTreeMap::new();
    env.insert(
        "BUZZ_JOB_EVENT_REPOSITORY".into(),
        "voltagecloud/ghost-kitchen".into(),
    );

    let v1 = NormalizedWorkflowDraft {
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "0".repeat(40),
        path: ".github/workflows/ci.yml".into(),
        content_sha256: "a".repeat(64),
        template_path: None,
        run: run.clone(),
        branch: expected_branch_for_run(&run),
        owner: owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let raw_v1 = serde_json::to_string(&v1).unwrap();
    assert_eq!(
        validate_journal_workflow_draft(&raw_v1, true, &env, &owner, &ids, None, now),
        Ok(())
    );
    // Non-isolated fails closed.
    assert_eq!(
        validate_journal_workflow_draft(&raw_v1, false, &env, &owner, &ids, None, now),
        Err(REFUSED)
    );

    let v2 = NormalizedWorkflowDraftV2 {
        version: VERSION_V2,
        purpose: PURPOSE_V2.into(),
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "da95a2b7c79bd3d4591da31a599fd87e2add8ac0".into(),
        paths: vec![
            ".github/workflows/ci.yml".into(),
            "ci/tests/smoke.py".into(),
        ],
        candidate_tree: "b".repeat(40),
        patch_sha256: "c".repeat(64),
        draft_only: true,
        run: run.clone(),
        branch: expected_branch_for_run(&run),
        owner: owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let raw_v2 = serde_json::to_string(&v2).unwrap();
    assert_eq!(
        validate_journal_workflow_draft(&raw_v2, true, &env, &owner, &ids, None, now),
        Ok(())
    );
    // Combining with read-only or parent_pr fails closed.
    for forbidden in [
        "BUZZ_JOB_EVENT_READ_ONLY",
        "BUZZ_JOB_EVENT_PARENT_PR",
        "BUZZ_JOB_EVENT_REVISION",
    ] {
        let mut bad_env = env.clone();
        bad_env.insert(forbidden.into(), "1".into());
        assert_eq!(
            validate_journal_workflow_draft(&raw_v2, true, &bad_env, &owner, &ids, None, now),
            Err(REFUSED),
            "expected refusal when {forbidden} is set"
        );
    }

    // Unmanaged Target::Kubeconfig strips BUZZ_JOB_EVENT_WORKFLOW_DRAFT.
    let mut request: crate::wire::DeployRequest = serde_json::from_value(serde_json::json!({
        "agent": {
            "relay_url": "wss://r",
            "private_key_nsec": "nsec1x",
            "env_vars": { WORKFLOW_DRAFT: raw_v2 }
        },
        "provider_config": {}
    }))
    .unwrap();
    Target::strip_enrolled_logins(&mut request);
    assert!(!request.agent.env_vars.contains_key(WORKFLOW_DRAFT));
}

#[test]
fn journal_workflow_proposal_validates_bounds_and_denies_reuse_or_mixed_modes() {
    use buzz_sdk::workflow_draft::{
        expected_branch_for_run, validate_workflow_proposal, ExpectedLaunch,
        WorkflowProposalRequest,
    };

    let owner = nostr::Keys::generate().public_key();
    let agent = nostr::Keys::generate().public_key();
    let now = Timestamp::now().as_secs();
    let channel_id = Uuid::new_v4();
    let thread_root = EventId::from_byte_array([0x77; 32]);
    let run = "d37c716d-e5dc-4178-8bb1-1cddaaa3e383".to_owned();
    let ids = ScopeIds {
        kitchen: "kitchen-1".into(),
        run: run.clone(),
        session: "session-1".into(),
        attempt: "attempt-1".into(),
        project: "ghost-kitchen".into(),
    };
    let req = WorkflowProposalRequest {
        base: "47e023a88d035bd9bf4f27ce70b028a05bcb6451".into(),
        paths: vec![
            ".github/workflows/ci.yml".into(),
            "ci/tests/smoke.py".into(),
        ],
        expires_at: now + 1800,
    };
    let expected = ExpectedLaunch {
        developer: "dev",
        owner,
        agent,
        channel_id,
        thread_root,
        scope: &ids,
        repository: "voltagecloud/ghost-kitchen",
        max_expires: None,
        now,
    };
    let validated = validate_workflow_proposal(&req, &expected).unwrap();
    assert_eq!(validated.normalized().branch, expected_branch_for_run(&run));
    let raw_prop = validated.into_env_json().unwrap();

    let mut env = BTreeMap::new();
    env.insert("BUZZ_DEVELOPER_ID".into(), "dev".into());
    env.insert(
        "BUZZ_JOB_EVENT_REPOSITORY".into(),
        "voltagecloud/ghost-kitchen".into(),
    );
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Ok(())
    );
    // Non-isolated or mixed modes fail closed.
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            false,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Err(REFUSED)
    );
    for forbidden in [
        "BUZZ_JOB_EVENT_READ_ONLY",
        "BUZZ_JOB_EVENT_REVIEW_PR",
        "BUZZ_JOB_EVENT_PARENT_PR",
        "BUZZ_JOB_EVENT_REVISION",
        "BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION",
        WORKFLOW_DRAFT,
        "ORDER_UP_PUBLISH_POLICY",
    ] {
        let mut bad_env = env.clone();
        bad_env.insert(forbidden.into(), "1".into());
        assert_eq!(
            validate_journal_workflow_proposal(
                &raw_prop,
                true,
                &bad_env,
                &owner,
                &agent,
                &channel_id.to_string(),
                &thread_root.to_hex(),
                &ids,
                None,
                now,
            ),
            Err(REFUSED),
            "expected refusal when {forbidden} is set"
        );
    }

    // Expired or wrong repo / thread fails closed.
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &env,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now + 1800,
        ),
        Err(REFUSED)
    );
    let mut wrong_repo = env.clone();
    wrong_repo.insert("BUZZ_JOB_EVENT_REPOSITORY".into(), "other/repo".into());
    assert_eq!(
        validate_journal_workflow_proposal(
            &raw_prop,
            true,
            &wrong_repo,
            &owner,
            &agent,
            &channel_id.to_string(),
            &thread_root.to_hex(),
            &ids,
            None,
            now,
        ),
        Err(REFUSED)
    );

    // Journal intent isolates proposal-only Sandboxes from ordinary/isolated reuse.
    let prop_journal = Journal {
        pin: "job-abc123".into(),
        isolated: true,
        ingest_token: Some("tok".into()),
        workflow_proposal_only: true,
    };
    let ordinary_journal = Journal {
        pin: "job-abc123".into(),
        isolated: true,
        ingest_token: Some("tok".into()),
        workflow_proposal_only: false,
    };
    let prop_intent = prop_journal.intent();
    assert!(prop_intent.ends_with(":workflow-proposal-v1"));
    assert_eq!(
        Journal::check_previous(&prop_intent, Some(&prop_journal)),
        Ok(())
    );
    assert_eq!(
        Journal::check_previous(&prop_intent, Some(&ordinary_journal)),
        Err(REFUSED)
    );
    assert_eq!(Journal::check_previous(&prop_intent, None), Err(REFUSED));
    assert_eq!(
        Journal::check_previous(&ordinary_journal.intent(), Some(&prop_journal)),
        Err(REFUSED)
    );

    // Unmanaged Target::Kubeconfig strips BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL.
    let mut request: crate::wire::DeployRequest = serde_json::from_value(serde_json::json!({
        "agent": {
            "relay_url": "wss://r",
            "private_key_nsec": "nsec1x",
            "env_vars": { WORKFLOW_PROPOSAL: raw_prop }
        },
        "provider_config": {}
    }))
    .unwrap();
    Target::strip_enrolled_logins(&mut request);
    assert!(!request.agent.env_vars.contains_key(WORKFLOW_PROPOSAL));
}
