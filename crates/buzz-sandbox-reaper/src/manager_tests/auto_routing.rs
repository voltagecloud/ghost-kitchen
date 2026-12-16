//! Automatic routing through the manager (`docs/work-account-routing.md`
//! §Automatic routing): a fresh worker's first launch, with no list and no
//! enable step, runs on its owner's ready Claude account.
use super::*;

/// A manager with the Claude route on, a newly registered Claude Code
/// worker with no list and no setting, and an owner with two ready Claude
/// accounts and a ready Codex account.
async fn fresh() -> Fixture {
    let f = fixture(json!([])).await;
    // `fixture` clears the list as an owner would, which stores `off`. A
    // new agent has no setting: register it again from scratch.
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    f.state.lock().unwrap().secrets.remove(&name);
    Registration::new(owner().public_key(), agent().public_key(), launch_payload())
        .unwrap()
        .save(f.manager.client.clone(), NAMESPACE)
        .await
        .unwrap();
    f
}

fn revision(f: &Fixture) -> String {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    f.state.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The effective route at launch, not only the saved setting: an owner's
/// mention of a fresh worker runs as the first ready Claude account's
/// runner, and its agent-signed deploy in a new thread does too. Setting
/// the worker to `off` through the owner operation launches the next
/// thread with the developer profile and no account volume.
/// Mutation: make `auto_routing::effective` return `Ok(None)` → the first
/// launch has no account volume and `assert_runner` fails.
#[tokio::test]
async fn a_fresh_worker_launches_on_the_owners_subscription() {
    let f = fresh().await;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
    let preview = accounts(&f, json!({"action": "routing", "relay": RELAY})).await;
    let row = &preview["workers"][0];
    assert_eq!(row["uses"], "auto", "{preview}");
    assert_eq!(row["accounts"], json!([claude_id(), claude2_id()]));
    f.clear_sandboxes();

    let mut sent = Sent::deploy();
    sent.payload["agent"] = launch_payload();
    let Admission::Start { job, .. } = f.manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted")
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
    f.clear_sandboxes();

    let reply = accounts(
        &f,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&f), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["worker"]["uses"], "developer", "{reply}");
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    let sandbox = f.sandbox();
    let template = &sandbox["spec"]["podTemplate"];
    assert_ne!(template["spec"]["serviceAccountName"], "claude-runner");
    assert!(template["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|volume| volume.get("persistentVolumeClaim").is_none()));
}

/// A shared requester of an automatic worker launches as before, never on
/// the owner's subscription.
#[tokio::test]
async fn a_shared_requester_of_an_automatic_worker_keeps_the_developer_profile() {
    let f = fresh().await;
    let response = shared_start(&f, stranger().public_key()).await;
    assert_eq!(response, json!({"ok": true, "delivery": false}));
    assert!(f.state.lock().unwrap().claims.is_empty());
}

/// With the Claude route off, an automatic worker fails clearly instead of
/// starting with the developer profile.
#[tokio::test]
async fn an_automatic_worker_never_falls_back_when_its_route_is_off() {
    let mut f = fresh().await;
    f.manager.config.routing.claude = None;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(
        response["code"], "work_account_claude_disabled",
        "{response}"
    );
    f.no_sandbox();
}

/// A worker's first agent-signed deploy has no registration to bind. The
/// manager binds a new one from the deploy before its Sandbox starts on the
/// owner's subscription, so an older manager refuses the worker after a
/// rollback. Mutation: skip `bind_new` → the saved body is `v1`.
#[tokio::test]
async fn a_first_automatic_deploy_binds_the_registration_it_saves() {
    let f = fresh().await;
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    f.state.lock().unwrap().secrets.remove(&name);
    let mut sent = Sent::deploy();
    sent.payload["agent"] = launch_payload();
    let Admission::Start { job, .. } = f.manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted")
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
    let secret = f.state.lock().unwrap().secrets[&name].clone();
    assert_eq!(
        secret["metadata"]["labels"][crate::mobile_launch::LABEL],
        "v2"
    );
    let secret: k8s_openapi::api::core::v1::Secret = serde_json::from_value(secret).unwrap();
    let body: Value =
        serde_json::from_slice(&secret.data.unwrap()[crate::mobile_launch::DATA_KEY].0).unwrap();
    assert_eq!(body["automatic"], "default");
}

/// A first deploy of `fresh`'s worker, with its registration removed and
/// `during` run on the first Secret create of the deploy: after the deploy
/// was planned, before its Sandbox starts.
async fn first_deploy_with(
    during: impl FnOnce(&mut buzz_backend_kubernetes::sandbox_fake::State) + Send + 'static,
) -> (Fixture, Value) {
    let f = fresh().await;
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    f.state.lock().unwrap().secrets.remove(&name);
    f.state.lock().unwrap().before_secret_create = Some(Box::new(during));
    let mut sent = Sent::deploy();
    sent.payload["agent"] = launch_payload();
    let Admission::Start { job, .. } = f.manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted")
    };
    let response = job.work.run(&f.manager).await;
    (f, response)
}

/// An unbound registration of the worker as a concurrent first save
/// writes it, annotated `off` when `off`.
fn concurrent_registration(off: bool) -> Value {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let worker =
        Registration::new(owner().public_key(), agent().public_key(), launch_payload()).unwrap();
    let annotations = if off {
        json!({crate::auto_routing::MODE_ANNOTATION: "off"})
    } else {
        json!({})
    };
    json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": NAMESPACE, "resourceVersion": "1",
            "labels": {crate::mobile_launch::LABEL: "v1"}, "annotations": annotations},
        "data": {crate::mobile_launch::DATA_KEY:
            k8s_openapi::ByteString(serde_json::to_vec(&worker).unwrap())}})
}

fn registration_body(f: &Fixture) -> (Value, Value) {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let secret = f.state.lock().unwrap().secrets[&name].clone();
    let label = secret["metadata"]["labels"][crate::mobile_launch::LABEL].clone();
    let secret: k8s_openapi::api::core::v1::Secret = serde_json::from_value(secret).unwrap();
    let body: Value =
        serde_json::from_slice(&secret.data.unwrap()[crate::mobile_launch::DATA_KEY].0).unwrap();
    (label, body)
}

/// A first automatic deploy whose binding cannot be written starts no
/// Sandbox, so no unbound worker ever runs on the subscription.
/// Mutation: skip `bind_new` → the deploy starts a Sandbox.
#[tokio::test]
async fn a_first_automatic_deploy_whose_binding_fails_starts_nothing() {
    let (f, response) = first_deploy_with(|state| {
        // The first create is the thread's pin; fail the next, the binding.
        state.before_secret_create = Some(Box::new(|state| state.fail_secret_creates = 1));
    })
    .await;
    assert_eq!(response["code"], "launch_store_failed", "{response}");
    f.no_sandbox();
}

/// A registration that a concurrent unbound first save creates after the
/// deploy was planned is bound before the Sandbox starts.
/// Mutation: return early in `bind_new` when the registration exists → the
/// registration stays `v1`.
#[tokio::test]
async fn a_first_automatic_deploy_binds_a_concurrently_created_registration() {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let unbound = concurrent_registration(false);
    let (f, response) = first_deploy_with(move |state| {
        state.secrets.insert(name, unbound);
    })
    .await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
    let (label, body) = registration_body(&f);
    assert_eq!(label, "v2");
    assert_eq!(body["automatic"], "default");
}

/// An owner who sets a new worker to the developer profile while its first
/// deploy is planned on an account refuses that deploy, retryably.
/// Mutation: return early in `bind_new` when the registration exists → the
/// deploy starts on the account.
#[tokio::test]
async fn a_first_automatic_deploy_refuses_a_concurrent_off() {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let off = concurrent_registration(true);
    let (f, response) = first_deploy_with(move |state| {
        state.secrets.insert(name, off);
    })
    .await;
    assert_eq!(response["code"], "work_account_store_failed", "{response}");
    f.no_sandbox();
}
