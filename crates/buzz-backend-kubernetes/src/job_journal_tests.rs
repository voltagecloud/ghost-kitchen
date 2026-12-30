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

#[tokio::test]
async fn workflow_draft_env_is_stripped_on_unmanaged_and_pinned_on_isolated_jobs() {
    use buzz_sdk::isolation::JOB_WORKFLOW_DRAFT_ENV;
    use buzz_sdk::workflow_draft::{expected_branch_for_run, NormalizedWorkflowDraft, MERGE_MODE};

    // 1. Even on Target::Kubeconfig (unmanaged), BUZZ_JOB_EVENT_WORKFLOW_DRAFT is stripped.
    let mut deploy: crate::wire::DeployRequest = serde_json::from_value(json!({
        "agent": {
            "relay_url": "wss://relay.example.invalid",
            "private_key_nsec": Keys::generate().secret_key().to_bech32().unwrap(),
            "env_vars": {
                JOB_WORKFLOW_DRAFT_ENV: "smuggled-1"
            },
            "launch": {
                "owner_pubkey": Keys::generate().public_key().to_hex(),
                "env": { JOB_WORKFLOW_DRAFT_ENV: "smuggled-2" },
                "policy_env": { JOB_WORKFLOW_DRAFT_ENV: "smuggled-3" }
            }
        },
        "provider_config": {}
    }))
    .unwrap();
    Target::strip_enrolled_logins(&mut deploy);
    assert!(!deploy.agent.env_vars.contains_key(JOB_WORKFLOW_DRAFT_ENV));
    let launch = deploy.agent.launch.as_ref().unwrap();
    assert!(!launch.env.contains_key(JOB_WORKFLOW_DRAFT_ENV));
    assert!(!launch.policy_env.contains_key(JOB_WORKFLOW_DRAFT_ENV));

    // 2. On a managed job, unpinned / non-isolated / mixed-revision workflow_draft is refused.
    let mut base = Launch::new();
    let now = Timestamp::now().as_secs();
    let run = "6dc176ae-7aa3-43b0-bcbf-bcd382b55819";
    let wf = NormalizedWorkflowDraft {
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "0".repeat(40),
        path: ".github/workflows/check.yml".into(),
        content_sha256: "a".repeat(64),
        template_path: None,
        run: run.into(),
        branch: expected_branch_for_run(run),
        owner: base.target.as_managed().unwrap().owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let wf_json = serde_json::to_string(&wf).unwrap();
    base.env().insert(ISOLATED.into(), "1".into());
    base.env()
        .insert("BUZZ_JOB_EVENT_REPOSITORY".into(), wf.repository.clone());
    base.env()
        .insert(JOB_WORKFLOW_DRAFT_ENV.into(), wf_json.clone());
    // Pin does not include workflow_draft -> refused!
    assert!(matches!(base.deploy().await, Response::Error(_)));
}

#[tokio::test]
async fn journal_resolve_accepts_pinned_workflow_draft_modes_and_refuses_violations() {
    use buzz_sdk::isolation::JOB_WORKFLOW_DRAFT_ENV;
    use buzz_sdk::workflow_draft::{expected_branch_for_run, NormalizedWorkflowDraft, MERGE_MODE};

    let producer = Keys::new(nostr::SecretKey::from_slice(&[0x11; 32]).unwrap());
    let chat = Keys::new(nostr::SecretKey::from_slice(&[0x22; 32]).unwrap());
    let controller = Keys::new(nostr::SecretKey::from_slice(&[0x33; 32]).unwrap());
    let agent = producer.public_key();
    let owner = chat.public_key();
    let namespace = "agents";
    let relay = "wss://example.invalid";
    let channel = "11111111-2222-4333-8444-555555555555";
    let root = "c".repeat(64);
    let run = "6dc176ae-7aa3-43b0-bcbf-bcd382b55819";
    let now = Timestamp::now().as_secs();
    let ingest_url = "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events";
    let ingest_token = "scoped-wf-ingest-token";

    let grant = ScopeGrant::sign(
        &controller,
        &agent,
        ("kitchen-1", run, "session-1", "attempt-1"),
        &["ghost-kitchen"],
        now + 3600,
    )
    .unwrap();
    let ids = grant.ids_for("ghost-kitchen").unwrap();
    let image = format!("example.invalid/agent@sha256:{}", "a".repeat(64));
    let defaults = json!({
        "image": image,
        "pod_options": {"active_deadline_seconds": 3600, "tool_isolation": true}
    });
    let cfg = crate::config::parse(&json!({
        "namespace": namespace,
        "image": image,
        "pod_options": {"active_deadline_seconds": 3600, "tool_isolation": true}
    }))
    .unwrap();
    let scope = Options::Thread {
        channel_id: channel.into(),
        thread_root: root.clone(),
        recovery: None,
        swarm: None,
    };
    let state = sandbox_fake::Shared::default();
    let target = Target::Managed {
        client: sandbox_fake::client(&state),
        agent,
        owner,
        namespace: namespace.into(),
        defaults: defaults.as_object().unwrap().clone(),
        gate: None,
        env: BTreeMap::new(),
    };

    let wf = NormalizedWorkflowDraft {
        repository: "voltagecloud/ghost-kitchen".into(),
        base_ref: "main".into(),
        base: "0".repeat(40),
        path: ".github/workflows/check.yml".into(),
        content_sha256: "a".repeat(64),
        template_path: None,
        run: run.into(),
        branch: expected_branch_for_run(run),
        owner: owner.to_hex(),
        expires: now + 1800,
        merge_mode: MERGE_MODE.into(),
    };
    let canonical_wf = serde_json::to_string(&wf).unwrap();
    let noncanonical_wf = serde_json::to_string_pretty(&wf).unwrap();
    assert_ne!(canonical_wf, noncanonical_wf);

    let pin_for = |key: &[u8]| {
        let file = hex::encode(Sha256::digest(key));
        let binding =
            serde_json::to_vec(&(namespace, owner, relay, channel, &root, &file)).unwrap();
        format!("job-{}", &hex::encode(Sha256::digest(binding))[..48])
    };

    let make_env = |use_grant: bool, raw_wf: &str, isolated: bool| {
        let key = if use_grant {
            serde_json::to_vec(&("grant-wf-v1", controller.public_key(), agent, &ids, raw_wf))
                .unwrap()
        } else {
            serde_json::to_vec(&("http-ingest-wf-v1", agent, &ids, ingest_url, raw_wf)).unwrap()
        };
        let pin = pin_for(&key);
        let mut env = BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".into(), "dev".into()),
            ("BUZZ_RELAY_URL".into(), relay.into()),
            (
                "BUZZ_JOB_EVENT_SCOPE".into(),
                serde_json::to_string(&ids).unwrap(),
            ),
            ("BUZZ_JOB_EVENT_SOCKET".into(), SOCKET.into()),
            ("BUZZ_JOB_EVENT_REPOSITORY".into(), wf.repository.clone()),
            (JOB_WORKFLOW_DRAFT_ENV.into(), raw_wf.to_owned()),
            (PIN.into(), pin.clone()),
        ]);
        if isolated {
            env.insert(ISOLATED.into(), "1".into());
        }
        if use_grant {
            env.insert(
                "BUZZ_JOB_EVENT_OWNER".into(),
                controller.public_key().to_hex(),
            );
            env.insert(
                "BUZZ_JOB_EVENT_GRANT".into(),
                serde_json::to_string(&grant.to_tag().unwrap()).unwrap(),
            );
        } else {
            env.insert(INGEST_URL.into(), ingest_url.into());
            env.insert(
                INGEST_TOKEN_FILE.into(),
                buzz_sdk::isolation::JOB_INGEST_TOKEN_PATH.into(),
            );
            env.insert(INGEST_TOKEN_DATA.into(), ingest_token.into());
        }
        (env, pin)
    };

    for use_grant in [false, true] {
        // 1. Valid pinned isolated launch is accepted.
        let (mut env, pin) = make_env(use_grant, &canonical_wf, true);
        let trusted = TrustedJournalEnv::extract_from_env(&mut env);
        let resolved = Journal::resolve(&target, Some(&trusted), &cfg, &scope, &env)
            .unwrap_or_else(|e| panic!("use_grant={use_grant} refused valid launch: {e}"))
            .expect("expected resolved journal");
        assert_eq!(resolved.pin, pin);
        assert!(resolved.isolated);
        if use_grant {
            assert_eq!(resolved.ingest_token(), None);
            assert_eq!(
                resolved.intent(),
                format!("{INTENT_V2_PREFIX}{pin}{ISOLATED_SUFFIX}")
            );
        } else {
            assert_eq!(resolved.ingest_token(), Some(ingest_token));
            assert_eq!(
                resolved.intent(),
                format!("{INTENT_V2_PREFIX}{pin}{ISOLATED_SUFFIX}{HTTP_INGEST_SUFFIX}")
            );
        }

        // 2. Matching pin with noncanonical JSON is refused.
        let (mut noncanon_env, _) = make_env(use_grant, &noncanonical_wf, true);
        let noncanon_trusted = TrustedJournalEnv::extract_from_env(&mut noncanon_env);
        assert_eq!(
            Journal::resolve(
                &target,
                Some(&noncanon_trusted),
                &cfg,
                &scope,
                &noncanon_env
            )
            .err(),
            Some(REFUSED),
            "use_grant={use_grant} must refuse noncanonical workflow_draft JSON"
        );

        // 3. Matching pin with mixed BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION is refused.
        let (mut open_rev_env, _) = make_env(use_grant, &canonical_wf, true);
        open_rev_env.insert("BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION".into(), "1".into());
        let open_rev_trusted = TrustedJournalEnv::extract_from_env(&mut open_rev_env);
        assert_eq!(
            Journal::resolve(
                &target,
                Some(&open_rev_trusted),
                &cfg,
                &scope,
                &open_rev_env
            )
            .err(),
            Some(REFUSED),
            "use_grant={use_grant} must refuse mixed BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION"
        );

        // 4. Matching pin with isolated=false is refused.
        let (mut non_iso_env, _) = make_env(use_grant, &canonical_wf, false);
        let non_iso_trusted = TrustedJournalEnv::extract_from_env(&mut non_iso_env);
        assert_eq!(
            Journal::resolve(&target, Some(&non_iso_trusted), &cfg, &scope, &non_iso_env).err(),
            Some(REFUSED),
            "use_grant={use_grant} must refuse isolated=false"
        );
    }
}
