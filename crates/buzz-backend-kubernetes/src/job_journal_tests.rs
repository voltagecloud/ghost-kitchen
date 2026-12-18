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
