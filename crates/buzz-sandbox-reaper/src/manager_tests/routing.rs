//! Every launch path of a routed worker goes through work account routing
//! before it reaches the provider (`docs/work-account-routing.md`, row 2).
//! This fixture has no routed profile, so a routed launch never creates a
//! Sandbox. Mutation: skip `route_provider_deploy` in `Work::Provider`, or the
//! routing call in `Start::request` → a Sandbox appears and these tests fail.
use super::*;
use crate::work_accounts::{Request as Accounts, Store, Stored};
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::Status;
use k8s_openapi::api::core::v1::Secret;

const RELAY: &str = "wss://relay.example.invalid";
const CHANNEL: &str = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
const ACCOUNT: &str = "wa_aaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A routing-enabled manager whose owner has one ready Codex account
/// assigned to the agent's registration.
async fn routed() -> (Manager, sandbox_fake::Shared) {
    let state = sandbox_fake::Shared::default();
    let mut manager = super::manager();
    manager.client = sandbox_fake::client(&state);
    manager.config.routing = crate::routing::Policy::on();
    manager.defaults = std::sync::Arc::new(
        json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "pod_options": {"active_deadline_seconds": 3600}})
        .as_object()
        .unwrap()
        .clone(),
    );
    let client = manager.client.clone();
    Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url": RELAY,
            "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &agent(), ""),
            "launch": {"command": "codex-acp", "args": [], "env": {},
                "owner_pubkey": owner().public_key()}}),
    )
    .unwrap()
    .save(client.clone(), NAMESPACE)
    .await
    .unwrap();
    let account = Stored {
        id: ACCOUNT.into(),
        provider: "codex".into(),
        alias: "Personal".into(),
        // A personal login with no reported org routes like any other.
        org: None,
        status: Status::Ready,
        created_at: 1,
        gemini_login: None,
        grok_login: None,
        codex_worker: Some(crate::work_accounts::CodexWorker::Active(
            serde_json::from_value(json!("at-test")).unwrap(),
        )),
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    };
    Store::write(
        client.clone(),
        NAMESPACE,
        owner().public_key(),
        "",
        vec![account],
        buzz_session_control::work_accounts::Pool::default(),
    )
    .await
    .unwrap();
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let revision = state.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_owned();
    let assign: Accounts = serde_json::from_value(json!({"action": "assign",
        "agent": agent().public_key(), "relay": RELAY, "revision": revision,
        "routes": [{"provider": "codex", "account": ACCOUNT}]}))
    .unwrap();
    let reply = assign
        .run(client, NAMESPACE, owner().public_key(), true)
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    (manager, state)
}

fn no_sandbox(state: &sandbox_fake::Shared) {
    assert!(
        state.lock().unwrap().sandboxes.is_empty(),
        "a routed launch created a Sandbox"
    );
}

/// Run an admitted agent-signed deploy through `Work::Provider`.
async fn deploy(manager: &Manager, sent: &Sent) -> Value {
    let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted: {}", admit(manager, sent))
    };
    assert!(matches!(job.work, Work::Provider { .. }));
    job.work.run(manager).await
}

#[tokio::test]
async fn a_routed_agent_signed_deploy_through_work_provider_makes_no_sandbox() {
    let (manager, state) = routed().await;
    let response = deploy(&manager, &Sent::deploy()).await;
    assert_eq!(
        response["code"], "work_account_provider_mismatch",
        "{response}"
    );
    assert_eq!(response["retryable"], false);
    no_sandbox(&state);
}

#[tokio::test]
async fn another_relay_spelling_does_not_skip_routing() {
    let (manager, state) = routed().await;
    for relay in [
        "wss://relay.example.invalid/?x=1",
        "ws://relay.example.invalid",
    ] {
        let mut sent = Sent::deploy();
        sent.request_id = format!("r-{relay}");
        sent.payload["agent"]["relay_url"] = json!(relay);
        let response = deploy(&manager, &sent).await;
        assert_eq!(
            response["code"], "work_account_relay_mismatch",
            "{relay}: {response}"
        );
        no_sandbox(&state);
    }
}

#[tokio::test]
async fn routed_owner_delegated_and_scheduled_mentions_make_no_sandbox() {
    let (manager, state) = routed().await;
    let gateway = keys("44");
    let mention = |signer: &Keys| {
        EventBuilder::new(Kind::Custom(9), "@agent task")
            .tags([
                Tag::parse(["h", CHANNEL]).unwrap(),
                Tag::public_key(agent().public_key()),
            ])
            .sign_with_keys(signer)
            .unwrap()
    };
    let at = Timestamp::now().as_secs();
    let head = buzz_sdk::gateway::Delegation::grant(gateway.public_key(), at + 3600, at)
        .unwrap()
        .sign_with_keys(&owner())
        .unwrap();
    let delegation = |workflow_relay| crate::mobile_launch::GatewayRequest {
        delegation: buzz_sdk::gateway::live(&head, owner().public_key(), gateway.public_key(), at)
            .unwrap(),
        workflow_relay,
    };
    let cases = [
        ("owner", mention(&owner()), None),
        ("delegated", mention(&gateway), Some(delegation(None))),
        (
            "scheduled",
            // The relay signs a scheduled workflow prompt for the gateway.
            EventBuilder::new(Kind::Custom(9), "@agent scheduled task")
                .tags([
                    Tag::parse(["h", CHANNEL]).unwrap(),
                    Tag::public_key(agent().public_key()),
                    Tag::parse(["buzz:workflow", "true"]).unwrap(),
                    Tag::parse([buzz_sdk::workflow::SCHEDULED_LITERAL_TAG, "literal-v1"]).unwrap(),
                    Tag::parse(["buzz:workflow-owner", &gateway.public_key().to_hex()]).unwrap(),
                    Tag::parse(["buzz:workflow-mention", &agent().public_key().to_hex()]).unwrap(),
                ])
                .sign_with_keys(&manager_keys())
                .unwrap(),
            Some(delegation(Some(manager_keys().public_key()))),
        ),
    ];
    for (label, event, request) in cases {
        let response = manager
            .start_mention(
                owner().public_key(),
                agent().public_key(),
                RELAY,
                &event,
                request.as_ref(),
            )
            .await;
        assert_eq!(response["ok"], false, "{label}: {response}");
        assert!(
            response["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("work_account")),
            "{label}: {response}"
        );
        no_sandbox(&state);
    }
}

/// The registration label as stored. Asserted as a literal, not through
/// `label_value`, so the test fails if routed registrations go back to `v1`.
fn stored_label(state: &sandbox_fake::Shared) -> Option<String> {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    state.lock().unwrap().secrets[&name]["metadata"]["labels"][crate::mobile_launch::LABEL]
        .as_str()
        .map(str::to_owned)
}

fn stored_version(state: &sandbox_fake::Shared) -> u64 {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let secret: Secret =
        serde_json::from_value(state.lock().unwrap().secrets[&name].clone()).unwrap();
    let data = &secret.data.unwrap()[crate::mobile_launch::DATA_KEY];
    serde_json::from_slice::<Value>(&data.0).unwrap()["version"]
        .as_u64()
        .unwrap()
}

/// Old managers read and write only `mobile-launch: v1`. A routed
/// registration must stay under `v2` through every write, or an old manager
/// launches it with the default profile (B1). Mutation: make `label_value`
/// return `v1` for version 2 → this test fails.
#[tokio::test]
async fn routed_registrations_keep_the_v2_label_until_the_list_is_cleared() {
    let (manager, state) = routed().await;
    assert_eq!(stored_label(&state).as_deref(), Some("v2"), "after assign");
    assert_eq!(stored_version(&state), 2);

    // An agent-signed redeploy saves the registration again and keeps the list.
    Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url": RELAY,
            "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &agent(), ""),
            "launch": {"command": "codex-acp", "args": [], "env": {},
                "owner_pubkey": owner().public_key()}}),
    )
    .unwrap()
    .save(manager.client.clone(), NAMESPACE)
    .await
    .unwrap();
    assert_eq!(
        stored_label(&state).as_deref(),
        Some("v2"),
        "after redeploy"
    );
    assert_eq!(stored_version(&state), 2);

    // Clearing the list returns the registration to v1 for old managers.
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let revision = state.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_owned();
    let clear: Accounts = serde_json::from_value(json!({"action": "assign",
        "agent": agent().public_key(), "relay": RELAY, "revision": revision, "routes": []}))
    .unwrap();
    let reply = clear
        .run(
            manager.client.clone(),
            NAMESPACE,
            owner().public_key(),
            true,
        )
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(stored_label(&state).as_deref(), Some("v1"), "after clear");
    assert_eq!(stored_version(&state), 1);
}

/// A routed (version 2) body under a `v1` label is what an old manager would
/// accept. New readers refuse it: the mention start and the mention registry.
#[tokio::test]
async fn a_routed_body_under_the_v1_label_is_refused() {
    let (manager, state) = routed().await;
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    state.lock().unwrap().secrets.get_mut(&name).unwrap()["metadata"]["labels"]
        [crate::mobile_launch::LABEL] = json!("v1");
    assert_eq!(stored_version(&state), 2);

    let event = EventBuilder::new(Kind::Custom(9), "@agent task")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(&owner())
        .unwrap();
    let response = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            RELAY,
            &event,
            None,
        )
        .await;
    assert_eq!(response["code"], "launch_store_failed", "{response}");
    no_sandbox(&state);

    let secret: Secret =
        serde_json::from_value(state.lock().unwrap().secrets[&name].clone()).unwrap();
    assert!(crate::mentions::Identity::read(
        secret.clone(),
        NAMESPACE,
        owner().public_key(),
        RELAY
    )
    .is_err());
    // The same record under its correct label is read.
    let mut relabelled = secret;
    relabelled
        .metadata
        .labels
        .as_mut()
        .unwrap()
        .insert(crate::mobile_launch::LABEL.into(), "v2".into());
    assert!(
        crate::mentions::Identity::read(relabelled, NAMESPACE, owner().public_key(), RELAY).is_ok()
    );
}
