use super::*;
use crate::lifecycle;
use crate::lifecycle::LIFECYCLE_ENDED;
use nostr::nips::nip19::ToBech32;

use crate::sandbox_fake as fake;

#[path = "sandbox_recovery_retry_tests.rs"]
mod recovery_retry;

#[test]
fn custom_image_is_inside_a_real_sandbox_with_a_downward_uid() {
    let identity = naming::AgentIdentity::from_nsec(
        &nostr::Keys::generate().secret_key().to_bech32().unwrap(),
    )
    .unwrap();
    let cfg = crate::config::parse(&json!({"namespace":"agents", "image":format!("example.com/agent@sha256:{}", "a".repeat(64)),
        "pod_options":{"active_deadline_seconds":3600,"workspace_size_limit":"50Gi"}})).unwrap();
    let scope = Options::Thread {
        channel_id: uuid::Uuid::new_v4().to_string(),
        thread_root: "c".repeat(64),
        recovery: None,
        swarm: None,
    };
    let fps = Fingerprints::new(&cfg, &BTreeMap::new());
    let new = NewSession {
        generation: "generation",
        checkpointing: false,
        restore: None,
        restore_source: None,
        recovered_from: None,
    };
    let mut sandbox = build(&identity, &cfg, &scope, "owner", &new, &fps).unwrap();
    assert_eq!(
        sandbox.types.as_ref().unwrap().api_version,
        "agents.x-k8s.io/v1beta1"
    );
    let spec = &sandbox.data["spec"]["podTemplate"]["spec"];
    assert_eq!(spec["containers"][0]["image"], cfg.image.as_str());
    assert_eq!(
        spec["containers"][0]["env"][0]["valueFrom"]["fieldRef"]["fieldPath"],
        "metadata.uid"
    );
    assert_eq!(spec["automountServiceAccountToken"], false);
    assert_eq!(spec["restartPolicy"], "Never");
    // One grace for both paths: it covers the checkpoint, and intent
    // fingerprints assume it.
    assert_eq!(
        spec["terminationGracePeriodSeconds"],
        crate::config::TERMINATION_GRACE_SECONDS
    );
    assert_eq!(spec["volumes"][0]["emptyDir"]["sizeLimit"], "50Gi");
    assert_eq!(spec["containers"][0]["terminationMessagePolicy"], "File");
    assert_eq!(annotation(&sandbox, CHECKPOINTING), Some("disabled"));
    assert_eq!(annotation(&sandbox, RESTORE_CHECKPOINT), None);
    verify_identity(&sandbox, &identity, &scope, "owner").unwrap();
    verify_live(&sandbox, &fps).unwrap();
    sandbox
        .annotations_mut()
        .insert(OWNER.into(), "different-owner".into());
    assert!(verify_identity(&sandbox, &identity, &scope, "owner").is_err());
}

#[test]
fn options_parse_accepts_only_a_canonical_thread_scope() {
    let channel = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let root = "a".repeat(64);
    let parse = |sandbox: serde_json::Value| Options::parse(&json!({ "sandbox": sandbox }));
    assert!(Options::parse(&json!({})).unwrap().is_none());
    assert!(parse(json!(false)).unwrap().is_none());
    let scope = parse(json!({"channel_id": channel, "thread_root": root}))
        .unwrap()
        .unwrap();
    assert_eq!(
        (scope.channel_id(), scope.scope_key().as_ref()),
        (channel, root.as_str())
    );
    for (sandbox, error) in [
        (json!(true), "requires channel_id"),
        (json!({"channel_id": channel}), "requires channel_id"),
        (
            json!({"channel_id": channel, "thread_root": root, "extra": 1}),
            "requires channel_id",
        ),
        (
            json!({"channel_id": channel.to_uppercase(), "thread_root": root}),
            "canonical UUID",
        ),
        (
            json!({"channel_id": channel.replace('-', ""), "thread_root": root}),
            "canonical UUID",
        ),
        (
            json!({"channel_id": channel, "thread_root": "A".repeat(64)}),
            "lowercase 64-character",
        ),
        (
            json!({"channel_id": channel, "thread_root": "a".repeat(63)}),
            "lowercase 64-character",
        ),
        (
            json!({"channel_id": channel, "thread_root": "g".repeat(64)}),
            "lowercase 64-character",
        ),
    ] {
        let refused = parse(sandbox.clone()).unwrap_err();
        assert!(refused.contains(error), "{sandbox}: {refused}");
    }
}

#[test]
fn session_env_requires_checkpoint_storage_unless_disabled() {
    let scope = Options::Thread {
        channel_id: uuid::Uuid::new_v4().to_string(),
        thread_root: "c".repeat(64),
        recovery: None,
        swarm: None,
    };
    let mut env = fixture_env();
    apply_session_env(&scope, &mut env).unwrap();
    assert_eq!(env["BUZZ_ACP_CHECKPOINT_ON_STOP"], "true");
    assert_eq!(env["BUZZ_ACP_RESPOND_TO"], "owner");

    for missing in ["BUZZ_CHECKPOINT_BUCKET", "BUZZ_CHECKPOINT_PREFIX"] {
        let mut env = fixture_env();
        env.remove(missing);
        let refused = apply_session_env(&scope, &mut env).unwrap_err();
        assert!(
            refused.contains("BUZZ_SANDBOX_CHECKPOINT=disabled"),
            "{refused}"
        );
        // A blank value would let the launch through and fail the stop save.
        for blank in ["", "  "] {
            let mut env = fixture_env();
            env.insert(missing.into(), blank.into());
            assert!(
                apply_session_env(&scope, &mut env).is_err(),
                "{missing}={blank:?} must be refused"
            );
            assert!(!env.contains_key("BUZZ_ACP_CHECKPOINT_ON_STOP"));
        }
    }

    let mut env = fixture_env();
    env.remove("BUZZ_CHECKPOINT_BUCKET");
    env.insert(CHECKPOINT_OPT_OUT.into(), "disabled".into());
    apply_session_env(&scope, &mut env).unwrap();
    assert!(!env.contains_key("BUZZ_ACP_CHECKPOINT_ON_STOP"));
    // The opt-out also wins over configured storage.
    let mut env = fixture_env();
    env.insert(CHECKPOINT_OPT_OUT.into(), "disabled".into());
    apply_session_env(&scope, &mut env).unwrap();
    assert!(!env.contains_key("BUZZ_ACP_CHECKPOINT_ON_STOP"));
}

fn fixture_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("BUZZ_RELAY_URL".into(), "wss://fixture.invalid".into()),
        ("BUZZ_CHECKPOINT_BUCKET".into(), "fixture-bucket".into()),
        ("BUZZ_CHECKPOINT_PREFIX".into(), "fixture/".into()),
        ("BUZZ_ACP_AGENT_COMMAND".into(), "codex-acp".into()),
        (
            "BUZZ_ACP_PERMISSION_MODE".into(),
            "agent-full-access".into(),
        ),
    ])
}

#[tokio::test]
#[ignore = "requires the isolated kind-remote-agent-check cluster and fixture image"]
async fn live_controller_reuses_scopes_and_refuses_lost_workspaces() {
    use k8s_openapi::api::core::v1::Namespace;
    use kube::api::DeleteParams;
    use kube::config::{KubeConfigOptions, Kubeconfig};

    let config =
        Kubeconfig::read_from(std::env::var("BUZZ_SANDBOX_TEST_KUBECONFIG").unwrap()).unwrap();
    let config = kube::Config::from_custom_kubeconfig(
        config,
        &KubeConfigOptions {
            context: Some("kind-remote-agent-check".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        config.cluster_url.host(),
        Some("127.0.0.1"),
        "never use a shared cluster for this test"
    );
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = Client::try_from(config).unwrap();
    let namespace = format!(
        "buzz-agent-staging-test-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let namespaces: Api<Namespace> = Api::all(client.clone());
    namespaces.create(&PostParams::default(), &serde_json::from_value(json!({
        "metadata":{"name":namespace,"labels":{"pod-security.kubernetes.io/enforce":"restricted"}}
    })).unwrap()).await.unwrap();
    let cfg = crate::config::parse(&json!({
        "namespace":namespace, "image":std::env::var("BUZZ_SANDBOX_TEST_IMAGE").unwrap(),
        "cpu_request":"10m", "memory_request":"16Mi", "cpu_limit":"100m", "memory_limit":"32Mi",
        "pod_options":{"active_deadline_seconds":600}
    }))
    .unwrap();
    let identity = naming::AgentIdentity::from_nsec(
        &nostr::Keys::generate().secret_key().to_bech32().unwrap(),
    )
    .unwrap();
    let scope = Options::Thread {
        channel_id: uuid::Uuid::new_v4().to_string(),
        thread_root: "a".repeat(64),
        recovery: None,
        swarm: None,
    };
    let launch_env = || {
        let mut env = fixture_env();
        env.insert("BUZZ_JOB_EVENT_GRANT".into(), "first-grant".into());
        env
    };
    let (first, concurrent) = tokio::join!(
        deploy(
            client.clone(),
            &identity,
            &cfg,
            &scope,
            "owner",
            launch_env()
        ),
        deploy(
            client.clone(),
            &identity,
            &cfg,
            &scope,
            "owner",
            launch_env()
        ),
    );
    let first = first.unwrap();
    assert_eq!(
        concurrent.unwrap(),
        first,
        "concurrent mentions reuse one Sandbox"
    );
    let secrets: Api<Secret> = Api::namespaced(client.clone(), &namespace);
    let before = secrets.list(&ListParams::default()).await.unwrap();
    assert_eq!(before.items.len(), 1);
    let data = before.items[0].data.as_ref().unwrap();
    assert_eq!(data["BUZZ_MANAGED_AGENT_START_NONCE"].0.len(), 32);
    assert_eq!(
        deploy(
            client.clone(),
            &identity,
            &cfg,
            &scope,
            "owner",
            launch_env()
        )
        .await
        .unwrap(),
        first
    );
    let mut changed = launch_env();
    changed.insert("BUZZ_JOB_EVENT_GRANT".into(), "next-grant".into());
    let refused = deploy(client.clone(), &identity, &cfg, &scope, "owner", changed)
        .await
        .unwrap_err();
    assert_eq!(refused.code, Some(ErrorCode::ConfigDiffers));
    let after = secrets.list(&ListParams::default()).await.unwrap();
    assert_eq!(after.items.len(), 1);
    assert_eq!(
        after.items[0].data, before.items[0].data,
        "a retry must reuse the launch Secret"
    );
    assert!(deploy(
        client.clone(),
        &identity,
        &cfg,
        &scope,
        "other-owner",
        launch_env()
    )
    .await
    .is_err());
    let mut other_relay = launch_env();
    other_relay.insert("BUZZ_RELAY_URL".into(), "wss://other.invalid".into());
    assert_eq!(
        deploy(
            client.clone(),
            &identity,
            &cfg,
            &scope,
            "owner",
            other_relay
        )
        .await
        .unwrap_err()
        .code,
        Some(ErrorCode::RelayDiffers)
    );
    let second_scope = Options::Thread {
        channel_id: scope.channel_id().to_owned(),
        thread_root: "b".repeat(64),
        recovery: None,
        swarm: None,
    };
    let second = deploy(
        client.clone(),
        &identity,
        &cfg,
        &second_scope,
        "owner",
        fixture_env(),
    )
    .await
    .unwrap();
    assert_ne!(first, second);
    let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
    let original = pods.get(&first).await.unwrap();
    let pod_uid = original.metadata.uid.unwrap();
    pods.delete(
        &first,
        &DeleteParams {
            grace_period_seconds: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut replacement = None;
    for _ in 0..30 {
        if let Some(pod) = pods.get_opt(&first).await.unwrap() {
            if pod.metadata.uid.as_deref() != Some(&pod_uid) {
                replacement = Some(pod);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        replacement.is_some(),
        "upstream controller recreates the Pod"
    );
    let error = deploy(
        client.clone(),
        &identity,
        &cfg,
        &scope,
        "owner",
        launch_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::PodReplaced), "{error}");
    let sandboxes = api(client.clone(), &namespace)
        .list(&ListParams::default())
        .await
        .unwrap();
    assert_eq!(sandboxes.items.len(), 2, "one Sandbox per canonical thread");

    // Lifecycle: recovery is refused on a live session; stop suspends it; once
    // tombstoned (the reaper's job, simulated here) only explicit recovery
    // resumes it, under a new generation.
    let fresh = Options::Thread {
        recovery: Some(Recovery {
            mode: RecoveryMode::Fresh,
            ended_before: None,
            unless_stopped: false,
        }),
        channel_id: second_scope.channel_id().to_owned(),
        thread_root: second_scope.scope_key().into_owned(),
        swarm: None,
    };
    let refused = deploy(
        client.clone(),
        &identity,
        &cfg,
        &fresh,
        "owner",
        fixture_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, Some(ErrorCode::SessionActive), "{refused}");
    let (_, state) = stop(
        client.clone(),
        &identity,
        &namespace,
        &second_scope,
        "owner",
    )
    .await
    .unwrap();
    assert_eq!(state, StopState::Ending);
    let sandboxes = api(client.clone(), &namespace);
    // Suspension is asynchronous. Let the controller drain the Pod before
    // simulating the reaper so its status update cannot race recovery's
    // resourceVersion precondition.
    tokio::time::timeout(Duration::from_secs(60), async {
        while pods.get_opt(&second).await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("suspending the second Sandbox should remove its Pod");
    let old = sandboxes.get(&second).await.unwrap();
    assert_eq!(old.data["spec"]["operatingMode"], "Suspended");
    let tombstone = json!({"metadata": {"annotations": {
        (LIFECYCLE): LIFECYCLE_ENDED, (CHECKPOINT): lifecycle::CHECKPOINT_MISSING,
        (lifecycle::ENDED_AT): "2026-01-01T00:00:00Z"}}});
    sandboxes
        .patch(&second, &PatchParams::default(), &Patch::Merge(&tombstone))
        .await
        .unwrap();
    let ended = deploy(
        client.clone(),
        &identity,
        &cfg,
        &second_scope,
        "owner",
        fixture_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(ended.code, Some(ErrorCode::SessionEnded), "{ended}");
    let from_checkpoint = Options::Thread {
        recovery: Some(Recovery {
            mode: RecoveryMode::Checkpoint,
            ended_before: None,
            unless_stopped: false,
        }),
        channel_id: second_scope.channel_id().to_owned(),
        thread_root: second_scope.scope_key().into_owned(),
        swarm: None,
    };
    let no_checkpoint = deploy(
        client.clone(),
        &identity,
        &cfg,
        &from_checkpoint,
        "owner",
        fixture_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        no_checkpoint.code,
        Some(ErrorCode::NoCheckpoint),
        "{no_checkpoint}"
    );
    assert_eq!(
        deploy(
            client.clone(),
            &identity,
            &cfg,
            &fresh,
            "owner",
            fixture_env()
        )
        .await
        .unwrap(),
        second
    );
    let recovered = sandboxes.get(&second).await.unwrap();
    assert_eq!(
        annotation(&recovered, RECOVERED_FROM),
        annotation(&old, GENERATION)
    );
    assert_ne!(
        annotation(&recovered, GENERATION),
        annotation(&old, GENERATION)
    );
    namespaces
        .delete(&namespace, &DeleteParams::default())
        .await
        .unwrap();
}

// ── Fake-apiserver tests: the real deploy/stop paths over kube::Client ──────

fn fake_identity() -> naming::AgentIdentity {
    naming::AgentIdentity::from_nsec(&nostr::Keys::generate().secret_key().to_bech32().unwrap())
        .unwrap()
}

fn fake_cfg() -> ProviderConfig {
    crate::config::parse(&json!({"namespace":"agents",
        "image":format!("example.com/agent@sha256:{}", "a".repeat(64)),
        "pod_options":{"active_deadline_seconds":3600}}))
    .unwrap()
}

fn fake_scope() -> Options {
    fake_scope_with(None)
}

fn fake_scope_with(recovery: Option<RecoveryMode>) -> Options {
    Options::Thread {
        channel_id: "0b6c1f3e-5a7d-4c2b-9e8f-1a2b3c4d5e6f".into(),
        thread_root: "d".repeat(64),
        recovery: recovery.map(|mode| Recovery {
            mode,
            ended_before: None,
            unless_stopped: false,
        }),
        swarm: None,
    }
}

fn plain_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("BUZZ_RELAY_URL".into(), "wss://fixture.invalid".into()),
        ("BUZZ_CHECKPOINT_BUCKET".into(), "bucket".into()),
        ("BUZZ_CHECKPOINT_PREFIX".into(), "dev/".into()),
    ])
}

fn secret_env(state: &fake::Shared, key: &str) -> Vec<String> {
    state
        .lock()
        .unwrap()
        .secrets
        .values()
        .map(|secret| {
            let secret: Secret = serde_json::from_value(secret.clone()).unwrap();
            String::from_utf8(secret.data.unwrap()[key].0.clone()).unwrap()
        })
        .collect()
}

fn sandbox_json(state: &fake::Shared, name: &str) -> serde_json::Value {
    state.lock().unwrap().sandboxes[name].clone()
}

/// Turn the live session into an Ended tombstone, as the reaper would.
fn tombstone(state: &fake::Shared, name: &str, checkpoint: &str) {
    let mut guard = state.lock().unwrap();
    let sandbox = guard.sandboxes.get_mut(name).unwrap();
    sandbox["spec"]["operatingMode"] = "Suspended".into();
    let annotations = &mut sandbox["metadata"]["annotations"];
    annotations[LIFECYCLE] = LIFECYCLE_ENDED.into();
    annotations[ENDED_REASON] = "completed".into();
    annotations[CHECKPOINT] = checkpoint.into();
    guard.pods.remove(name);
}

#[tokio::test(start_paused = true)]
async fn fresh_deploy_binds_and_always_carries_an_empty_restore_key() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let name = deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    let sandbox = sandbox_json(&state, &name);
    let annotations = &sandbox["metadata"]["annotations"];
    assert_eq!(annotations[CHECKPOINTING], "enabled");
    let initial_pod_uid = annotations[INITIAL_POD].as_str().unwrap();
    assert_eq!(
        secret_env(&state, "BUZZ_SANDBOX_INITIAL_POD_UID"),
        [initial_pod_uid]
    );
    let secret_owner_uids: Vec<_> = state
        .lock()
        .unwrap()
        .secrets
        .values()
        .map(|secret| {
            secret["metadata"]["ownerReferences"][0]["uid"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(secret_owner_uids, [initial_pod_uid]);
    assert!(annotations.get(RESTORE_CHECKPOINT).is_none());
    assert_eq!(secret_env(&state, RESTORE_KEY_ENV), [""]);
    assert_eq!(
        secret_env(&state, "BUZZ_MANAGED_AGENT_START_NONCE"),
        [annotations[GENERATION].as_str().unwrap()]
    );
    // A repeat deploy reuses the session.
    assert_eq!(
        deploy(
            fake::client(&state),
            &identity,
            &cfg,
            &scope,
            "owner",
            plain_env()
        )
        .await
        .unwrap(),
        name
    );
    assert_eq!(state.lock().unwrap().secrets.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn sandbox_reuse_requires_the_same_job_event_settings() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let launch = |env| deploy(fake::client(&state), &identity, &cfg, &scope, "owner", env);
    let mut env = plain_env();
    let settings = [
        ("BUZZ_JOB_EVENT_SOCKET", "/run/first.sock"),
        ("BUZZ_JOB_EVENT_GRANT", "first-grant"),
        ("BUZZ_JOB_EVENT_SCOPE", "first-scope"),
        ("BUZZ_JOB_EVENT_OWNER", "first-owner"),
    ];
    for (key, value) in settings {
        env.insert(key.into(), value.into());
    }
    env.insert("BUZZ_JOB_WAKE_INBOX".into(), "first-inbox".into());
    let name = launch(env.clone()).await.unwrap();
    let original = state.lock().unwrap().secrets.clone();
    assert_eq!(original.len(), 1);
    assert_eq!(launch(env.clone()).await.unwrap(), name);

    for (key, value) in settings {
        assert_eq!(secret_env(&state, key), [value]);
        let mut changed = env.clone();
        changed.insert(key.into(), "other-attempt".into());
        let error = launch(changed).await.unwrap_err();
        assert_eq!(error.code, Some(ErrorCode::ConfigDiffers), "{key}");
        assert!(!error.message.contains(value));
        assert!(!error.message.contains("other-attempt"));
        assert!(!error.message.contains(key));
    }
    env.insert("BUZZ_JOB_WAKE_INBOX".into(), "other-inbox".into());
    assert_eq!(launch(env.clone()).await.unwrap(), name);
    assert_eq!(state.lock().unwrap().secrets, original);

    // A stored Secret can disagree with its Sandbox's fingerprint. Check
    // missing and extra settings independently of the name-only preflight.
    let secret: Secret = serde_json::from_value(original.into_values().next().unwrap()).unwrap();
    let sandbox = sandbox_json(&state, &name);
    let uid = sandbox["metadata"]["annotations"][INITIAL_POD]
        .as_str()
        .unwrap();
    let mut missing = env.clone();
    missing.remove("BUZZ_JOB_EVENT_GRANT");
    let mut extra = env;
    extra.insert("BUZZ_JOB_EVENT_EXTRA".into(), "extra".into());
    for changed in [missing, extra] {
        let error = check_secret(&secret, &identity, uid, &changed).unwrap_err();
        assert_eq!(error.code, Some(ErrorCode::ConfigDiffers));
    }
}

/// Every identity and liveness refusal for an existing Sandbox, through the
/// real deploy path. A refused deploy writes nothing: no Secret, and the
/// Sandbox (including its resourceVersion) is unchanged.
#[tokio::test(start_paused = true)]
async fn deploy_refuses_a_sandbox_that_is_not_a_reusable_live_session() {
    type Mutate = fn(&mut serde_json::Value);
    fn set(sandbox: &mut serde_json::Value, key: &str, value: &str) {
        sandbox["metadata"]["annotations"][key] = value.into();
    }
    let cases: [(&str, Mutate, ErrorCode, &str); 10] = [
        (
            "ended",
            |s| {
                set(s, lifecycle::LIFECYCLE, lifecycle::LIFECYCLE_ENDED);
                set(s, ENDED_REASON, "lost");
            },
            ErrorCode::SessionEnded,
            "Sandbox session ended (lost); explicit recovery is required",
        ),
        (
            "ended with an unknown reason",
            |s| {
                set(s, lifecycle::LIFECYCLE, lifecycle::LIFECYCLE_ENDED);
                set(s, ENDED_REASON, "see https://evil.invalid");
            },
            ErrorCode::SessionEnded,
            "Sandbox session ended; explicit recovery is required",
        ),
        (
            "ending",
            |s| set(s, lifecycle::LIFECYCLE, lifecycle::LIFECYCLE_ENDING),
            ErrorCode::SessionEnding,
            "Sandbox session is ending; recover it explicitly once it has ended",
        ),
        (
            "unknown lifecycle",
            |s| set(s, lifecycle::LIFECYCLE, "paused"),
            ErrorCode::LifecycleUnknown,
            "Sandbox has a lifecycle this provider does not know; update Buzz",
        ),
        (
            "deletionTimestamp",
            |s| s["metadata"]["deletionTimestamp"] = "2026-01-01T00:00:00Z".into(),
            ErrorCode::SessionDeleting,
            "Sandbox is being deleted; retry once it is gone",
        ),
        (
            "Suspended without lifecycle",
            |s| s["spec"]["operatingMode"] = "Suspended".into(),
            ErrorCode::SessionNotRunning,
            "Sandbox is not an active managed session; explicit recovery is required",
        ),
        (
            "not Running",
            |s| s["spec"]["operatingMode"] = "Hibernated".into(),
            ErrorCode::SessionNotRunning,
            "Sandbox is not an active managed session; explicit recovery is required",
        ),
        (
            "binding-version mismatch",
            |s| s["metadata"]["labels"][naming::LABEL_BINDING_VERSION] = "1".into(),
            ErrorCode::IdentityMismatch,
            "Sandbox belongs to a different agent, owner, or thread",
        ),
        (
            "fingerprint mismatch",
            |s| set(s, naming::ANNOTATION_CREATE_INTENT, &"0".repeat(64)),
            ErrorCode::ConfigDiffers,
            "Sandbox launch configuration differs; end the session, then explicit recovery is required",
        ),
        (
            "owner mismatch",
            |s| set(s, OWNER, "other-owner"),
            ErrorCode::IdentityMismatch,
            "Sandbox belongs to a different agent, owner, or thread",
        ),
    ];
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let name = scope.name(&identity);
    for (case, mutate, code, message) in cases {
        let state = fake::Shared::default();
        let redeploy = || {
            deploy(
                fake::client(&state),
                &identity,
                &cfg,
                &scope,
                "owner",
                plain_env(),
            )
        };
        redeploy().await.unwrap();
        let before = {
            let mut guard = state.lock().unwrap();
            // Without its Secret, an accepted Sandbox would be written to.
            guard.secrets.clear();
            let sandbox = guard.sandboxes.get_mut(&name).unwrap();
            mutate(sandbox);
            sandbox.clone()
        };
        let error = redeploy().await.unwrap_err();
        assert_eq!(
            (error.code, error.message.as_str()),
            (Some(code), message),
            "{case}"
        );
        let guard = state.lock().unwrap();
        assert!(guard.secrets.is_empty(), "{case}: wrote a Secret");
        assert_eq!(guard.sandboxes[&name], before, "{case}: wrote the Sandbox");
    }
}

/// The medium bug: bound to the first Pod, Secret never written, container
/// never started. A later deploy must finish the binding, not strand it.
#[tokio::test(start_paused = true)]
async fn a_bound_session_without_its_secret_is_resumed() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    let name = scope.name(&identity);
    let (generation, pod_uid) = {
        let mut guard = state.lock().unwrap();
        guard.secrets.clear();
        let sandbox = &guard.sandboxes[&name];
        (
            sandbox["metadata"]["annotations"][GENERATION].clone(),
            guard.pods[&name].clone(),
        )
    };
    deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    let guard = state.lock().unwrap();
    let (secret_name, secret) = guard.secrets.iter().next().unwrap();
    assert!(secret_name.ends_with(generation.as_str().unwrap()));
    assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], pod_uid);
    assert_eq!(
        sandbox_json_locked(&guard, &name)["metadata"]["annotations"][GENERATION],
        generation
    );
}

fn sandbox_json_locked(state: &fake::State, name: &str) -> serde_json::Value {
    state.sandboxes[name].clone()
}

#[tokio::test(start_paused = true)]
async fn a_secret_create_failure_preserves_the_binding_and_the_retry_succeeds() {
    assert_secret_create_retry(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_secret_create_response_preserves_the_live_session() {
    assert_secret_create_retry(true).await;
}

async fn assert_secret_create_retry(stored_before_error: bool) {
    let state = fake::Shared::default();
    if stored_before_error {
        state.lock().unwrap().fail_secret_create_responses = 1;
    } else {
        state.lock().unwrap().fail_secret_creates = 1;
    }
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let error = deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, None, "{error}");
    assert!(error.message.ends_with("retry deploy"), "{error}");
    let name = scope.name(&identity);
    let sandbox = sandbox_json(&state, &name);
    let pod_uid = state.lock().unwrap().pods[&name].clone();
    assert_eq!(
        sandbox["metadata"]["annotations"][INITIAL_POD], pod_uid,
        "an uncertain Secret write must not discard the original Pod binding"
    );
    assert_eq!(
        state.lock().unwrap().secrets.len(),
        usize::from(stored_before_error)
    );
    deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    assert_eq!(sandbox_json(&state, &name), sandbox);
    let guard = state.lock().unwrap();
    assert_eq!(guard.pods[&name], pod_uid);
    assert_eq!(guard.secrets.len(), 1);
    let secret = guard.secrets.values().next().unwrap();
    assert_eq!(secret["metadata"]["ownerReferences"][0]["uid"], pod_uid);
}

/// Deploy `scope` for `owner` against the fake apiserver.
async fn deploy_to(
    state: &fake::Shared,
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    scope: &Options,
) -> Result<String, ProviderError> {
    deploy(
        fake::client(state),
        identity,
        cfg,
        scope,
        "owner",
        plain_env(),
    )
    .await
}

/// A session the reaper ended with a verified checkpoint, ready to recover.
struct Ended {
    state: fake::Shared,
    identity: naming::AgentIdentity,
    cfg: ProviderConfig,
    name: String,
    previous: String,
    key: String,
}

impl Ended {
    async fn new() -> Self {
        let state = fake::Shared::default();
        let (identity, cfg) = (fake_identity(), fake_cfg());
        let name = deploy_to(&state, &identity, &cfg, &fake_scope())
            .await
            .unwrap();
        let previous = sandbox_json(&state, &name)["metadata"]["annotations"][GENERATION]
            .as_str()
            .unwrap()
            .to_string();
        let key = format!("dev/{previous}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
        tombstone(&state, &name, &key);
        state.lock().unwrap().secrets.clear();
        Self {
            state,
            identity,
            cfg,
            name,
            previous,
            key,
        }
    }

    async fn deploy(&self, recovery: Option<RecoveryMode>) -> Result<String, ProviderError> {
        deploy_to(
            &self.state,
            &self.identity,
            &self.cfg,
            &fake_scope_with(recovery),
        )
        .await
    }

    fn journal(&self) -> Option<serde_json::Value> {
        let name = format!("{}-recovery", self.name);
        self.state.lock().unwrap().secrets.get(&name).cloned()
    }

    fn sandbox(&self) -> serde_json::Value {
        sandbox_json(&self.state, &self.name)
    }
}

#[tokio::test(start_paused = true)]
async fn recovery_is_refused_on_a_live_session_and_without_a_tombstone_checkpoint() {
    let state = fake::Shared::default();
    let (identity, cfg, live) = (fake_identity(), fake_cfg(), fake_scope());
    for mode in [RecoveryMode::Fresh, RecoveryMode::Checkpoint] {
        let recovery = fake_scope_with(Some(mode));
        let recover = || deploy_to(&state, &identity, &cfg, &recovery);
        // No session at all: checkpoint recovery has nothing to restore.
        let absent = deploy_to(
            &state,
            &identity,
            &cfg,
            &fake_scope_with(Some(RecoveryMode::Checkpoint)),
        )
        .await;
        assert_eq!(absent.unwrap_err().code, Some(ErrorCode::NoEndedSession));
        deploy_to(&state, &identity, &cfg, &live).await.unwrap();
        let active = recover().await.unwrap_err();
        assert_eq!(active.code, Some(ErrorCode::SessionActive), "{mode:?}");
        stop(fake::client(&state), &identity, "agents", &live, "owner")
            .await
            .unwrap();
        let ending = recover().await.unwrap_err();
        assert_eq!(ending.code, Some(ErrorCode::SessionEnding), "{mode:?}");
        let mut guard = state.lock().unwrap();
        guard.sandboxes.clear();
        guard.pods.clear();
        guard.secrets.clear();
    }
    let ended = Ended::new().await;
    tombstone(&ended.state, &ended.name, lifecycle::CHECKPOINT_MISSING);
    let error = ended.deploy(None).await.unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::SessionEnded));
    assert!(error.message.contains("ended (completed)"), "{error}");
    let missing = ended.deploy(Some(RecoveryMode::Checkpoint)).await;
    assert_eq!(missing.unwrap_err().code, Some(ErrorCode::NoCheckpoint));
    assert_eq!(
        ended.sandbox()["metadata"]["annotations"][LIFECYCLE],
        LIFECYCLE_ENDED,
        "a refused recovery must leave the tombstone in place"
    );
}

/// An agent's recovery (`unless_stopped`) leaves a session alone when someone
/// stopped it or its end has no known reason.
#[tokio::test(start_paused = true)]
async fn an_agent_never_recovers_a_session_someone_stopped() {
    for (reason, recovers) in [
        (Some("completed"), true),
        (Some("lost"), true),
        (Some("stopped"), false),
        (Some("unheard-of"), false),
        (None, false),
    ] {
        let ended = Ended::new().await;
        {
            let mut state = ended.state.lock().unwrap();
            let annotations = state.sandboxes.get_mut(&ended.name).unwrap()["metadata"]
                ["annotations"]
                .as_object_mut()
                .unwrap();
            annotations.remove(ENDED_REASON);
            if let Some(reason) = reason {
                annotations.insert(ENDED_REASON.into(), json!(reason));
            }
        }
        let mut scope = fake_scope_with(Some(RecoveryMode::Checkpoint));
        if let Options::Thread {
            recovery: Some(recovery),
            ..
        } = &mut scope
        {
            recovery.unless_stopped = true;
        }
        let tombstone = ended.sandbox();
        let result = deploy_to(&ended.state, &ended.identity, &ended.cfg, &scope).await;
        if recovers {
            result.unwrap_or_else(|error| panic!("{reason:?}: {error}"));
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, Some(ErrorCode::SessionEnded), "{reason:?}");
            assert_eq!(ended.sandbox(), tombstone, "{reason:?}");
        }
    }
}

/// A mention's recovery (`ended_before`) restores only a tombstone that ended
/// strictly earlier, also from the journaled copy an interrupted recovery
/// keeps. A desktop recovery sets no bound. Mutation: drop the `ended_before`
/// check in `recover`, and the refused rows recover.
#[tokio::test(start_paused = true)]
async fn a_mention_recovers_only_a_session_that_ended_before_it() {
    let mention: i64 = 1_800_000_000;
    let end = |ended: &Ended, secs: i64| {
        let at = DateTime::from_timestamp(secs, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut state = ended.state.lock().unwrap();
        let sandbox = state.sandboxes.get_mut(&ended.name).unwrap();
        sandbox["metadata"]["annotations"][ENDED_AT] = at.into();
    };
    let recover = |ended: &Ended, ended_before: Option<i64>| {
        let mut scope = fake_scope_with(Some(RecoveryMode::Checkpoint));
        if let Options::Thread {
            recovery: Some(recovery),
            ..
        } = &mut scope
        {
            recovery.ended_before = ended_before;
        }
        let state = ended.state.clone();
        let (identity, cfg) = (ended.identity.clone(), ended.cfg.clone());
        async move { deploy_to(&state, &identity, &cfg, &scope).await }
    };
    for (ended_at, ended_before, recovers) in [
        (None, Some(mention), false),
        (Some(mention), Some(mention), false),
        (Some(mention + 10), Some(mention), false),
        (Some(mention - 1), Some(mention), true),
        (Some(mention + 10), None, true),
    ] {
        let ended = Ended::new().await;
        if let Some(secs) = ended_at {
            end(&ended, secs);
        }
        let tombstone = ended.sandbox();
        let result = recover(&ended, ended_before).await;
        let row = format!("{ended_at:?} before {ended_before:?}");
        if recovers {
            result.expect(&row);
            let annotations = &ended.sandbox()["metadata"]["annotations"];
            assert_eq!(
                annotations[RECOVERED_FROM],
                ended.previous.as_str(),
                "{row}"
            );
            assert_eq!(annotations[RESTORE_CHECKPOINT], ended.key.as_str(), "{row}");
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, Some(ErrorCode::SessionEnded), "{row}: {error}");
            assert_eq!(ended.sandbox(), tombstone, "{row}");
            assert!(
                ended.journal().is_none(),
                "{row}: a refused recovery must not start"
            );
        }
    }

    // A desktop recovery deleted the tombstone and stopped. A mention that
    // predates the end does not finish it; a later one does.
    let ended = Ended::new().await;
    end(&ended, mention + 10);
    ended.state.lock().unwrap().fail_sandbox_creates = 1;
    recover(&ended, None).await.unwrap_err();
    assert!(ended.journal().is_some());
    let refused = recover(&ended, Some(mention)).await.unwrap_err();
    assert_eq!(refused.code, Some(ErrorCode::SessionEnded), "{refused}");
    assert!(
        ended.journal().is_some(),
        "the journal stays for a later recovery"
    );
    recover(&ended, Some(mention + 11)).await.unwrap();
    let annotations = &ended.sandbox()["metadata"]["annotations"];
    assert_eq!(annotations[RESTORE_CHECKPOINT], ended.key.as_str());
}

#[tokio::test(start_paused = true)]
async fn interrupted_recovery_keeps_its_checkpoint_and_retries_without_starting_fresh() {
    let checkpoint = Some(RecoveryMode::Checkpoint);
    for after_delete in [false, true] {
        let ended = Ended::new().await;
        if after_delete {
            ended.state.lock().unwrap().fail_sandbox_creates = 1;
        } else {
            ended.state.lock().unwrap().fail_secret_creates = 1;
        }
        ended.deploy(checkpoint).await.unwrap_err();
        let journal_name = format!("{}-recovery", ended.name);
        if after_delete {
            assert!(!ended
                .state
                .lock()
                .unwrap()
                .sandboxes
                .contains_key(&ended.name));
            let original = ended.journal().unwrap();
            assert_eq!(original["immutable"], true);
            assert!(original["metadata"]["ownerReferences"].is_null());
            for (pointer, value) in [
                ("/metadata/uid", json!(null)),
                (
                    "/metadata/annotations/sandbox.voltage.cloud~1owner-pubkey",
                    json!("another-owner"),
                ),
            ] {
                let mut secret: Secret = serde_json::from_value(original.clone()).unwrap();
                let bytes = &mut secret
                    .data
                    .as_mut()
                    .unwrap()
                    .get_mut("tombstone.json")
                    .unwrap()
                    .0;
                let mut recorded: serde_json::Value = serde_json::from_slice(bytes).unwrap();
                *recorded.pointer_mut(pointer).unwrap() = value;
                *bytes = serde_json::to_vec(&recorded).unwrap();
                let corrupted = serde_json::to_value(secret).unwrap();
                ended
                    .state
                    .lock()
                    .unwrap()
                    .secrets
                    .insert(journal_name.clone(), corrupted);
                assert!(ended.deploy(checkpoint).await.is_err());
                assert!(
                    ended.state.lock().unwrap().sandboxes.is_empty(),
                    "invalid journals must not launch a session"
                );
            }
            ended
                .state
                .lock()
                .unwrap()
                .secrets
                .insert(journal_name.clone(), original);
        } else {
            assert_eq!(
                ended.sandbox()["metadata"]["annotations"][CHECKPOINT],
                ended.key
            );
        }
        let expected = if after_delete {
            ErrorCode::RecoveryInterrupted
        } else {
            ErrorCode::SessionEnded
        };
        assert_eq!(ended.deploy(None).await.unwrap_err().code, Some(expected));
        ended.deploy(checkpoint).await.unwrap();
        assert_eq!(
            secret_env(&ended.state, RESTORE_KEY_ENV),
            std::slice::from_ref(&ended.key)
        );
        assert_eq!(
            ended.sandbox()["metadata"]["annotations"][RECOVERED_FROM],
            ended.previous
        );
        assert!(ended.journal().is_none());
    }
}

/// Restore key only in checkpoint recovery; fingerprint stable across a
/// recovery, so the next ordinary deploy reuses the recovered session.
#[tokio::test(start_paused = true)]
async fn checkpoint_recovery_restores_once_under_a_new_generation() {
    let ended = Ended::new().await;
    let (old, name, key) = (ended.sandbox(), &ended.name, &ended.key);
    ended.state.lock().unwrap().lingering_pods.insert(
        name.clone(),
        json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": {
                "name": name, "uid": "old-pod",
                "ownerReferences": [{"apiVersion": "agents.x-k8s.io/v1beta1",
                    "kind": "Sandbox", "name": name, "uid": old["metadata"]["uid"],
                    "controller": true}]
            }
        }),
    );
    ended.deploy(Some(RecoveryMode::Checkpoint)).await.unwrap();
    let recovered = ended.sandbox();
    let annotations = &recovered["metadata"]["annotations"];
    assert_eq!(annotations[RECOVERED_FROM], ended.previous);
    assert_ne!(annotations[GENERATION], ended.previous);
    assert_eq!(annotations[RESTORE_CHECKPOINT], key.as_str());
    assert!(annotations.get(LIFECYCLE).is_none());
    assert_ne!(recovered["metadata"]["uid"], old["metadata"]["uid"]);
    assert_eq!(
        annotations[naming::ANNOTATION_CREATE_INTENT],
        old["metadata"]["annotations"][naming::ANNOTATION_CREATE_INTENT],
        "fingerprint must survive recovery"
    );
    assert_eq!(
        secret_env(&ended.state, RESTORE_KEY_ENV),
        std::slice::from_ref(key)
    );
    // The next ordinary deploy reuses it and does not re-restore.
    assert_eq!(ended.deploy(None).await.unwrap(), *name);
    assert_eq!(
        secret_env(&ended.state, RESTORE_KEY_ENV),
        std::slice::from_ref(key)
    );

    // Fresh recovery of a new tombstone carries no restore key.
    tombstone(&ended.state, name, "missing");
    ended.state.lock().unwrap().secrets.clear();
    ended.deploy(Some(RecoveryMode::Fresh)).await.unwrap();
    assert!(ended.sandbox()["metadata"]["annotations"]
        .get(RESTORE_CHECKPOINT)
        .is_none());
    assert_eq!(secret_env(&ended.state, RESTORE_KEY_ENV), [""]);
}

/// A checkpoint recovery passes the tombstone's checkpoint source to the
/// harness with the key, so the harness can trust a final save's claims and
/// treat any other source as possibly stale. A tombstone without a source,
/// or a fresh recovery, passes an empty source. The source is not part of the
/// launch fingerprint.
#[tokio::test(start_paused = true)]
async fn checkpoint_recovery_carries_the_tombstones_checkpoint_source() {
    for source in [
        Some(lifecycle::CHECKPOINT_SOURCE_RECEIPT),
        Some(lifecycle::CHECKPOINT_SOURCE_LISTED),
        Some(lifecycle::CHECKPOINT_SOURCE_INHERITED),
        None,
    ] {
        let ended = Ended::new().await;
        if let Some(source) = source {
            ended
                .state
                .lock()
                .unwrap()
                .sandboxes
                .get_mut(&ended.name)
                .unwrap()["metadata"]["annotations"][CHECKPOINT_SOURCE] = source.into();
        }
        let intent =
            ended.sandbox()["metadata"]["annotations"][naming::ANNOTATION_CREATE_INTENT].clone();
        ended.deploy(Some(RecoveryMode::Checkpoint)).await.unwrap();
        let annotations = ended.sandbox()["metadata"]["annotations"].clone();
        assert_eq!(
            annotations
                .get(RESTORE_CHECKPOINT_SOURCE)
                .and_then(|v| v.as_str()),
            source,
        );
        assert_eq!(
            secret_env(&ended.state, RESTORE_SOURCE_ENV),
            [source.unwrap_or_default()]
        );
        assert_eq!(
            secret_env(&ended.state, RESTORE_KEY_ENV),
            std::slice::from_ref(&ended.key)
        );
        assert_eq!(annotations[naming::ANNOTATION_CREATE_INTENT], intent);
    }
    // A fresh recovery restores nothing, so it has no source either.
    let ended = Ended::new().await;
    ended
        .state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(&ended.name)
        .unwrap()["metadata"]["annotations"][CHECKPOINT_SOURCE] =
        lifecycle::CHECKPOINT_SOURCE_RECEIPT.into();
    ended.deploy(Some(RecoveryMode::Fresh)).await.unwrap();
    assert!(ended.sandbox()["metadata"]["annotations"]
        .get(RESTORE_CHECKPOINT_SOURCE)
        .is_none());
    assert_eq!(secret_env(&ended.state, RESTORE_SOURCE_ENV), [""]);
}

#[test]
fn the_restore_key_is_fingerprinted_by_name_not_value() {
    let cfg = fake_cfg();
    let scope = fake_scope();
    let mut plain = plain_env();
    apply_session_env(&scope, &mut plain).unwrap();
    assert_eq!(plain[RESTORE_KEY_ENV], "");
    let mut restored = plain.clone();
    restored.insert(RESTORE_KEY_ENV.into(), "dev/g/x.tar.gz".into());
    assert_eq!(
        pod::intent_template(&cfg, plain.keys().cloned()).fingerprint(),
        pod::intent_template(&cfg, restored.keys().cloned()).fingerprint()
    );
    let mut without = plain.clone();
    without.remove(RESTORE_KEY_ENV);
    assert_ne!(
        pod::intent_template(&cfg, plain.keys().cloned()).fingerprint(),
        pod::intent_template(&cfg, without.keys().cloned()).fingerprint()
    );
}

/// Sandboxes created before the restore key existed carry a fingerprint
/// without it. Mixed desktop versions must keep reusing them; any other
/// fingerprint is still a configuration change.
#[tokio::test(start_paused = true)]
async fn a_sandbox_from_before_the_restore_key_is_still_reused() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let name = deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    let mut env = plain_env();
    apply_session_env(&scope, &mut env).unwrap();
    let fingerprints = Fingerprints::new(&cfg, &env);
    assert_ne!(fingerprints.legacy, fingerprints.current);
    let set_intent = |value: &str| {
        state.lock().unwrap().sandboxes.get_mut(&name).unwrap()["metadata"]["annotations"]
            [naming::ANNOTATION_CREATE_INTENT] = value.into();
    };
    set_intent(fingerprints.legacy.as_str());
    let redeploy = || {
        deploy(
            fake::client(&state),
            &identity,
            &cfg,
            &scope,
            "owner",
            plain_env(),
        )
    };
    assert_eq!(redeploy().await.unwrap(), name);
    set_intent(&"0".repeat(64));
    assert_eq!(
        redeploy().await.unwrap_err().code,
        Some(ErrorCode::ConfigDiffers)
    );
}

/// Deploy once, then drop the launch Secret: a bound session whose
/// credentials were never written.
async fn unbound_credentials(
    identity: &naming::AgentIdentity,
    cfg: &ProviderConfig,
    scope: &Options,
) -> (fake::Shared, String) {
    let state = fake::Shared::default();
    let name = deploy(
        fake::client(&state),
        identity,
        cfg,
        scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    state.lock().unwrap().secrets.clear();
    (state, name)
}

/// A container that ever ran without its Secret is not resumed: writing
/// credentials now would hand them to a process that already started.
#[tokio::test(start_paused = true)]
async fn a_started_session_without_credentials_is_not_resumed() {
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    for started in [
        json!({"restartCount": 1}),
        json!({"lastState": {"terminated": {"exitCode": 1}}}),
        json!({"state": {"running": {}}}),
    ] {
        let (state, _) = unbound_credentials(&identity, &cfg, &scope).await;
        state.lock().unwrap().container_status = Some(started.clone());
        let error = deploy(
            fake::client(&state),
            &identity,
            &cfg,
            &scope,
            "owner",
            plain_env(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, Some(ErrorCode::CredentialsMissing), "{started}");
        assert!(state.lock().unwrap().secrets.is_empty(), "{started}");
    }
}

/// The restore key in the Secret is the Sandbox's, whatever the request
/// carries, so a resumed binding keeps the recovery it was created with.
#[tokio::test(start_paused = true)]
async fn the_restore_key_comes_from_the_sandbox_not_the_request() {
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    for recorded in [Some("dev/generation/checkpoint.tar.gz"), None] {
        let (state, name) = unbound_credentials(&identity, &cfg, &scope).await;
        if let Some(key) = recorded {
            state.lock().unwrap().sandboxes.get_mut(&name).unwrap()["metadata"]["annotations"]
                [RESTORE_CHECKPOINT] = key.into();
        }
        let mut env = plain_env();
        env.insert(RESTORE_KEY_ENV.into(), "dev/other/forged.tar.gz".into());
        deploy(fake::client(&state), &identity, &cfg, &scope, "owner", env)
            .await
            .unwrap();
        assert_eq!(
            secret_env(&state, RESTORE_KEY_ENV),
            [recorded.unwrap_or_default()]
        );
    }
}

/// Resuming stops before the reaper's bind timeout can end the session
/// under a deploy that is still writing credentials or waiting for startup.
#[tokio::test(start_paused = true)]
async fn a_binding_too_close_to_the_reaper_timeout_is_not_resumed() {
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let window = BIND_TIMEOUT_SECS - DEPLOY_DEADLINE_SECS as i64 - CLOCK_SKEW_SECS;
    for (age, resumed) in [(window - 60, true), (window, false)] {
        let (state, name) = unbound_credentials(&identity, &cfg, &scope).await;
        let created = Utc::now() - chrono::Duration::seconds(age);
        state
            .lock()
            .unwrap()
            .pod_created
            .insert(name, created.to_rfc3339());
        let result = deploy(
            fake::client(&state),
            &identity,
            &cfg,
            &scope,
            "owner",
            plain_env(),
        )
        .await;
        if resumed {
            result.unwrap();
            assert_eq!(state.lock().unwrap().secrets.len(), 1);
        } else {
            assert_eq!(
                result.unwrap_err().code,
                Some(ErrorCode::BindingExpired),
                "{age}"
            );
            assert!(state.lock().unwrap().secrets.is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stop_suspends_with_a_cas_patch_and_retries_conflicts() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    assert_eq!(
        stop(fake::client(&state), &identity, "agents", &scope, "owner")
            .await
            .unwrap()
            .1,
        StopState::Absent
    );
    let name = deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    assert!(stop(
        fake::client(&state),
        &identity,
        "agents",
        &scope,
        "other-owner"
    )
    .await
    .is_err());
    state.lock().unwrap().conflict_patches = 1;
    let (agent_id, stopped) = stop(fake::client(&state), &identity, "agents", &scope, "owner")
        .await
        .unwrap();
    assert_eq!(
        (agent_id.as_str(), stopped),
        (name.as_str(), StopState::Ending)
    );
    {
        let guard = state.lock().unwrap();
        let patch = guard.patches.last().unwrap();
        assert!(patch["metadata"]["resourceVersion"].is_string(), "{patch}");
        assert_eq!(patch["spec"]["operatingMode"], "Suspended");
        assert_eq!(
            patch["metadata"]["annotations"][LIFECYCLE],
            LIFECYCLE_ENDING
        );
        assert_eq!(patch["metadata"]["annotations"][ENDED_REASON], "stopped");
        assert_eq!(guard.patches.len(), 2, "one conflict, one retry");
        assert!(!guard.pods.contains_key(&name), "Suspended removes the Pod");
    }
    assert_eq!(
        stop(fake::client(&state), &identity, "agents", &scope, "owner")
            .await
            .unwrap()
            .1,
        StopState::Ending
    );
    let ending = deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap_err();
    assert_eq!(ending.code, Some(ErrorCode::SessionEnding), "{ending}");
    let recovery = fake_scope_with(Some(RecoveryMode::Fresh));
    assert!(stop(
        fake::client(&state),
        &identity,
        "agents",
        &recovery,
        "owner"
    )
    .await
    .unwrap_err()
    .message
    .contains("recovery"));
}

/// `stop` never rewrites a tombstone, nor a lifecycle this version does not
/// know: either would erase the record the reaper and recovery rely on.
#[tokio::test(start_paused = true)]
async fn stop_leaves_ended_and_unknown_lifecycles_untouched() {
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    let cases: [(&str, Result<StopState, ErrorCode>); 2] = [
        (LIFECYCLE_ENDED, Ok(StopState::Ended)),
        ("paused", Err(ErrorCode::LifecycleUnknown)),
    ];
    for (lifecycle, expected) in cases {
        let state = fake::Shared::default();
        let name = deploy(
            fake::client(&state),
            &identity,
            &cfg,
            &scope,
            "owner",
            plain_env(),
        )
        .await
        .unwrap();
        let before = {
            let mut guard = state.lock().unwrap();
            let sandbox = guard.sandboxes.get_mut(&name).unwrap();
            sandbox["metadata"]["annotations"][LIFECYCLE] = lifecycle.into();
            sandbox.clone()
        };
        let result = stop(fake::client(&state), &identity, "agents", &scope, "owner").await;
        assert_eq!(
            result
                .map(|(_, stopped)| stopped)
                .map_err(|e| e.code.unwrap()),
            expected,
            "{lifecycle}"
        );
        let guard = state.lock().unwrap();
        assert!(guard.patches.is_empty(), "{lifecycle}: patched");
        assert_eq!(guard.sandboxes[&name], before, "{lifecycle}");
    }
}

/// A Sandbox that keeps changing makes `stop` back off between bounded
/// attempts, then give up.
#[tokio::test(start_paused = true)]
async fn stop_backs_off_between_conflicts_and_gives_up() {
    let state = fake::Shared::default();
    let (identity, cfg, scope) = (fake_identity(), fake_cfg(), fake_scope());
    deploy(
        fake::client(&state),
        &identity,
        &cfg,
        &scope,
        "owner",
        plain_env(),
    )
    .await
    .unwrap();
    state.lock().unwrap().conflict_patches = usize::MAX;
    let started = tokio::time::Instant::now();
    let error = stop(fake::client(&state), &identity, "agents", &scope, "owner")
        .await
        .unwrap_err();
    assert_eq!(error.code, None, "{error}");
    assert_eq!(state.lock().unwrap().patches.len(), STOP_ATTEMPTS as usize);
    let minimum: u64 = (1..u64::from(STOP_ATTEMPTS)).sum::<u64>() * STOP_BACKOFF_MS;
    assert!(started.elapsed() >= Duration::from_millis(minimum));
}

#[test]
fn direct_messages_have_one_isolated_workspace_and_owner_gated_conversation_env() {
    let channel = uuid::Uuid::new_v4().to_string();
    let parse = |value| Options::parse(&json!({"sandbox": value}));
    let dm = parse(json!({"dm_channel_id":channel})).unwrap().unwrap();
    let identity = naming::AgentIdentity::from_nsec(
        &nostr::Keys::generate().secret_key().to_bech32().unwrap(),
    )
    .unwrap();
    let again = parse(json!({"dm_channel_id":channel,"recovery":{"mode":"fresh"}}))
        .unwrap()
        .unwrap();
    assert_eq!(dm.name(&identity), again.name(&identity));
    assert_eq!(dm.scope_key(), again.scope_key());
    let thread = Options::Thread {
        channel_id: channel.clone(),
        thread_root: dm.scope_key().into_owned(),
        recovery: None,
        swarm: None,
    };
    assert_ne!(dm.name(&identity), thread.name(&identity));
    let other = Options::DirectMessage {
        dm_channel_id: uuid::Uuid::new_v4().to_string(),
        recovery: None,
    };
    assert_ne!(dm.name(&identity), other.name(&identity));
    let mut env = fixture_env();
    apply_session_env(&dm, &mut env).unwrap();
    assert_eq!(env["BUZZ_ACP_SUBSCRIBE"], "all");
    assert_eq!(env["BUZZ_ACP_RESPOND_TO"], "owner");
    assert_eq!(env["BUZZ_ACP_CHANNELS"], channel);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&env["BUZZ_ACP_BOUND_SESSION"]).unwrap(),
        json!({"dm_channel_id":channel})
    );
    let cfg = fake_cfg();
    let fps = Fingerprints::new(&cfg, &env);
    let new = NewSession {
        generation: "dm",
        checkpointing: true,
        restore: None,
        restore_source: None,
        recovered_from: None,
    };
    let sandbox = build(&identity, &cfg, &dm, "owner", &new, &fps).unwrap();
    verify_identity(&sandbox, &identity, &dm, "owner").unwrap();
    assert!(verify_identity(&sandbox, &identity, &other, "owner").is_err());
    assert_eq!(annotation(&sandbox, CHANNEL), Some(channel.as_str()));
    assert_eq!(annotation(&sandbox, THREAD), Some(dm.scope_key().as_ref()));
    for invalid in [
        json!({"dm_channel_id":channel,"thread_root":"a".repeat(64)}),
        json!({"dm_channel_id":channel,"channel_id":channel}),
        json!({"dm_channel_id":channel.to_uppercase()}),
    ] {
        assert!(parse(invalid).is_err());
    }
}

#[test]
fn a_pod_the_quota_refused_names_the_full_limit() {
    let sandbox = |ready: serde_json::Value| -> DynamicObject {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "agents.x-k8s.io/v1alpha1", "kind": "Sandbox",
            "metadata": {"name": "buzz-agent-a"},
            "status": {"conditions": [
                {"type": "Suspended", "status": "False", "message": "Sandbox is not suspended"},
                ready,
            ]},
        }))
        .unwrap()
    };
    // The controller's message from staging.
    let sessions = sandbox(serde_json::json!({"type": "Ready", "status": "False",
        "reason": "ReconcilerError",
        "message": "Error seen: pods \"buzz-agent-a\" is forbidden: exceeded quota: primary-sessions, requested: pods=1, used: pods=5, limited: pods=5"}));
    assert!(pod_not_created(&sessions).starts_with("All of your agent sessions are in use"));
    let capacity = sandbox(serde_json::json!({"type": "Ready", "status": "False",
        "message": "pods \"x\" is forbidden: exceeded quota: agent-capacity, requested: requests.cpu=2"}));
    assert!(pod_not_created(&capacity).contains("quota `agent-capacity` is full"));
    for unknown in [
        sandbox(
            serde_json::json!({"type": "Ready", "status": "False", "message": "image pull backoff"}),
        ),
        sandbox(
            serde_json::json!({"type": "Ready", "status": "True", "message": "exceeded quota: primary-sessions"}),
        ),
    ] {
        assert!(pod_not_created(&unknown).starts_with("Sandbox controller has not created its Pod"));
    }
}

#[tokio::test(start_paused = true)]
async fn swarm_worker_recovery_preserves_its_role_without_new_launch_metadata() {
    let ended = Ended::new().await;
    let id = uuid::Uuid::new_v4().to_string();
    {
        let mut state = ended.state.lock().unwrap();
        let annotations =
            &mut state.sandboxes.get_mut(&ended.name).unwrap()["metadata"]["annotations"];
        annotations[SWARM_ID] = json!(id);
        annotations[SWARM_WORKER] = json!("review-1");
    }
    ended.deploy(Some(RecoveryMode::Checkpoint)).await.unwrap();
    assert_eq!(secret_env(&ended.state, SWARM_ID_ENV), [id]);
    assert_eq!(secret_env(&ended.state, SWARM_WORKER_ENV), ["review-1"]);
}

#[test]
fn swarm_metadata_preserves_fingerprint_and_propagates_to_bound_secret() {
    let identity = fake_identity();
    let cfg = fake_cfg();
    let channel = uuid::Uuid::new_v4().to_string();
    let swarm_id = uuid::Uuid::new_v4().to_string();
    let parent = "f".repeat(64);
    let root_a = "1".repeat(64);
    let root_b = "2".repeat(64);
    let swarm_a = Options::parse(&json!({"sandbox": {
        "channel_id": channel,
        "thread_root": root_a,
        "swarm": {
            "swarm_id": swarm_id,
            "worker": "brokkr-1",
            "parent_thread_root": parent,
            "role": "builder",
            "owned_paths": ["crates/buzz-acp", "crates/buzz-cli"],
        }
    }}))
    .unwrap()
    .unwrap();
    let swarm_b = Options::parse(&json!({"sandbox": {
        "channel_id": channel,
        "thread_root": root_b,
        "swarm": {
            "swarm_id": swarm_id,
            "worker": "brokkr-2",
            "parent_thread_root": parent,
        }
    }}))
    .unwrap()
    .unwrap();
    let plain_a = Options::parse(&json!({"sandbox": {
        "channel_id": channel,
        "thread_root": root_a,
    }}))
    .unwrap()
    .unwrap();

    // Duplicate persona Sandboxes get distinct deterministic names; non-swarm
    // follow-up on worker A's thread targets the exact same Sandbox name.
    assert_ne!(swarm_a.name(&identity), swarm_b.name(&identity));
    assert_eq!(swarm_a.name(&identity), plain_a.name(&identity));

    let mut env = fixture_env();
    apply_session_env(&swarm_a, &mut env).unwrap();
    env.insert("BUZZ_CODER_PARENT".into(), "parent".into());
    env.insert("BUZZ_CODER_VERIFY".into(), "verifier".into());
    let fps = Fingerprints::new(&cfg, &env);
    let new = NewSession {
        generation: "gen-swarm-1",
        checkpointing: true,
        restore: None,
        restore_source: None,
        recovered_from: None,
    };
    let sandbox = build(&identity, &cfg, &swarm_a, "owner", &new, &fps).unwrap();
    assert_eq!(
        sandbox.labels().get(LABEL_SWARM_ID).map(String::as_str),
        Some(swarm_id.as_str())
    );
    assert_eq!(annotation(&sandbox, SWARM_ID), Some(swarm_id.as_str()));
    assert_eq!(annotation(&sandbox, SWARM_WORKER), Some("brokkr-1"));
    assert_eq!(
        annotation(&sandbox, SWARM_PARENT_THREAD),
        Some(parent.as_str())
    );
    assert_eq!(annotation(&sandbox, SWARM_ROLE), Some("builder"));
    assert_eq!(
        annotation(&sandbox, SWARM_OWNED_PATHS),
        Some(r#"["crates/buzz-acp","crates/buzz-cli"]"#)
    );

    // Non-swarm deploy on the same thread produces an identical fingerprint.
    let mut plain_env = fixture_env();
    apply_session_env(&plain_a, &mut plain_env).unwrap();
    let plain_fps = Fingerprints::new(&cfg, &plain_env);
    verify_live(&sandbox, &plain_fps).unwrap();
    plain_env.insert("BUZZ_CODER_MANAGER".into(), "manager".into());
    plain_env.insert("BUZZ_CODER_SECRET".into(), "fresh".into());
    plain_env.insert("BUZZ_CODER_CONNECTOR_HELP".into(), "owner hint".into());
    plain_env.insert("BUZZ_CODER_CONNECTOR_ACCESS".into(), "1".into());
    verify_live(&sandbox, &Fingerprints::new(&cfg, &plain_env)).unwrap();

    // A retry cannot replace the worker role with a parent grant.
    env.insert("BUZZ_CODER_SECRET".into(), "fresh".into());
    env.insert("BUZZ_CODER_MANAGER".into(), "manager".into());
    env.insert("BUZZ_CODER_CONNECTOR_HELP".into(), "owner hint".into());
    env.insert("BUZZ_CODER_CONNECTOR_ACCESS".into(), "1".into());
    let secret = bound_secret(
        &identity,
        &cfg,
        &sandbox,
        "gen-swarm-1",
        &swarm_a.name(&identity),
        "pod-uid-1",
        env,
    );
    let data = secret.string_data.unwrap();
    assert_eq!(data["BUZZ_CODER_VERIFY"], "verifier");
    assert!(!data.contains_key("BUZZ_CODER_CONNECTOR_HELP"));
    assert!(!data.contains_key("BUZZ_CODER_CONNECTOR_ACCESS"));
    assert!(!data.contains_key("BUZZ_ACP_TEAM_INSTRUCTIONS"));
    assert!(!data.contains_key("BUZZ_CODER_SECRET"));
    assert_eq!(
        data.get(SWARM_ID_ENV).map(String::as_str),
        Some(swarm_id.as_str())
    );
    assert_eq!(
        data.get(SWARM_WORKER_ENV).map(String::as_str),
        Some("brokkr-1")
    );
    assert_eq!(
        data.get(SWARM_PARENT_THREAD_ENV).map(String::as_str),
        Some(parent.as_str())
    );
    assert_eq!(
        data.get(SWARM_ROLE_ENV).map(String::as_str),
        Some("builder")
    );
    assert_eq!(
        data.get(SWARM_OWNED_PATHS_ENV).map(String::as_str),
        Some(r#"["crates/buzz-acp","crates/buzz-cli"]"#)
    );

    // Invalid swarm metadata is rejected at parse time.
    for bad in [
        json!({"sandbox":{"channel_id":channel,"thread_root":root_a,"swarm":{"swarm_id":"not-a-uuid","worker":"brokkr-1"}}}),
        json!({"sandbox":{"channel_id":channel,"thread_root":root_a,"swarm":{"swarm_id":swarm_id,"worker":"BadUpper"}}}),
        json!({"sandbox":{"channel_id":channel,"thread_root":root_a,"swarm":{"swarm_id":swarm_id,"worker":"brokkr-1","parent_thread_root":"short"}}}),
        json!({"sandbox":{"channel_id":channel,"thread_root":root_a,"swarm":{"swarm_id":swarm_id,"worker":"brokkr-1","role":"admin"}}}),
        json!({"sandbox":{"channel_id":channel,"thread_root":root_a,"swarm":{"swarm_id":swarm_id,"worker":"brokkr-1","owned_paths":["../escape"]}}}),
    ] {
        assert!(Options::parse(&bad).is_err(), "accepted invalid {bad}");
    }
}

#[test]
fn binding_retry_reuses_the_first_secret_without_rebuilding() {
    let env = BTreeMap::from([("key".to_owned(), "value".to_owned())]);
    let secret = LaunchCredentials::Pending(env).into_secret(|env| Secret {
        string_data: Some(env),
        ..Default::default()
    });
    let retry = LaunchCredentials::Bound(secret).into_secret(|_| panic!("rebuilt the binding"));
    assert_eq!(retry.string_data.unwrap()["key"], "value");
}
