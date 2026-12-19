//! The hosted Claude subscription route (`docs/work-account-routing.md`
//! §Claude Code subscription). A Claude account serves only its owner's own
//! requests, runs as its account's runner, and never moves its credential.
use super::*;
use crate::routing::{ClaudeRunner, Policy};
use crate::work_accounts::{Request as Accounts, Store, Stored};
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::{Pool, Status};

const RELAY: &str = "wss://relay.example.invalid";
const CHANNEL: &str = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
const CLAUDE_KEY: &str = "cccccccccccccccccccccccccc";
const CODEX_KEY: &str = "dddddddddddddddddddddddddd";
const ROUTED_PROFILE: &str =
    "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/routed-profile-AbCdEf";

fn claude_id() -> String {
    format!("wa_{CLAUDE_KEY}")
}
fn codex_id() -> String {
    format!("wa_{CODEX_KEY}")
}
const CLAUDE2_KEY: &str = "eeeeeeeeeeeeeeeeeeeeeeeeee";
fn claude2_id() -> String {
    format!("wa_{CLAUDE2_KEY}")
}

const LEGACY_PROFILE: &str =
    "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf";

/// Secrets by ARN, with the developer profile enrolled.
#[derive(Default)]
struct Secrets {
    values: Mutex<BTreeMap<String, String>>,
    fail: std::sync::atomic::AtomicBool,
}

impl crate::enroll::ProfileStore for Secrets {
    fn get<'a>(
        &'a self,
        arn: &'a str,
        _region: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Option<crate::enroll::Stored>, crate::enroll::StoreFailed>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(crate::enroll::StoreFailed("fixture"));
            }
            Ok(self
                .values
                .lock()
                .unwrap()
                .get(arn)
                .map(|text| crate::enroll::Stored {
                    text: zeroize::Zeroizing::new(text.clone()),
                    version_id: "v".into(),
                    created: None,
                }))
        })
    }

    fn put<'a>(
        &'a self,
        arn: &'a str,
        _region: &'a str,
        profile: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<String, crate::enroll::StoreFailed>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.values
                .lock()
                .unwrap()
                .insert(arn.into(), profile.into());
            Ok("v".into())
        })
    }
}

fn enrolled() -> std::sync::Arc<Secrets> {
    let secrets = Secrets::default();
    secrets.values.lock().unwrap().insert(
        LEGACY_PROFILE.into(),
        json!({"version": 1, "developer": "dev", "owner_pubkey": owner().public_key(),
            "models": {"anthropic_api_key": "sk-ant-legacy", "claude_oauth_token": "legacy-oauth"},
            "codex_login": {"broker": "x"}, "github": {"login": "dev", "token": "gh"}})
        .to_string(),
    );
    std::sync::Arc::new(secrets)
}

fn runner_with(secrets: std::sync::Arc<Secrets>) -> ClaudeRunner {
    ClaudeRunner {
        service_account: "claude-runner".into(),
        signin_service_account: "claude-signin".into(),
        storage_class: "claude-account".into(),
        storage_size: "1Gi".into(),
        profiles: [(
            owner().public_key(),
            crate::routing::RoutedProfile {
                legacy: LEGACY_PROFILE.into(),
                routed: ROUTED_PROFILE.into(),
                region: "us-west-2".into(),
            },
        )]
        .into(),
        store: crate::routing::ProfileStore(Some(secrets)),
    }
}

pub(super) fn runner() -> ClaudeRunner {
    runner_with(enrolled())
}

struct Fixture {
    manager: Manager,
    state: sandbox_fake::Shared,
}

/// A manager with routing and the Claude route on. The owner has a ready
/// Claude account and a ready Codex account; the agent runs Claude Code and
/// its list is `routes`.
async fn fixture(routes: Value) -> Fixture {
    let state = sandbox_fake::Shared::default();
    let mut manager = super::manager();
    manager.client = sandbox_fake::client(&state);
    manager.config.routing = Policy {
        enabled: true,
        claude: Some(runner()),
        credential_isolation: false,
        private: Default::default(),
    };
    manager.config.shared_tasks = true;
    manager.defaults = json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "pod_options": {"active_deadline_seconds": 3600, "enable_subagents": true},
        "service_account": "agent-workspace"})
    .as_object()
    .unwrap()
    .clone();
    let client = manager.client.clone();
    Registration::new(owner().public_key(), agent().public_key(), launch_payload())
        .unwrap()
        .save(client.clone(), NAMESPACE)
        .await
        .unwrap();
    let account = |id: String, provider: &str| Stored {
        id,
        provider: provider.into(),
        alias: provider.into(),
        org: None,
        status: Status::Ready,
        created_at: 1,
        gemini_login: None,
        codex_worker: (provider == "codex").then(|| {
            crate::work_accounts::CodexWorker::Active(
                serde_json::from_value(json!("at-synthetic-worker")).unwrap(),
            )
        }),
        claude_worker: None,
        token: None,
    };
    Store::write(
        client.clone(),
        NAMESPACE,
        owner().public_key(),
        "",
        vec![
            account(claude_id(), "claude"),
            account(codex_id(), "codex"),
            Stored {
                alias: "Claude B".into(),
                ..account(claude2_id(), "claude")
            },
        ],
        Pool::default(),
    )
    .await
    .unwrap();
    let fixture = Fixture { manager, state };
    fixture.assign(routes).await;
    fixture
}

fn launch_payload() -> Value {
    json!({"relay_url": RELAY,
        "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "auth_tag": tag(&owner(), &agent(), ""),
        "launch": {"command": "claude-agent-acp", "args": [],
            "env": {"ANTHROPIC_API_KEY": "sk-ant-should-not-survive",
                "BUZZ_ACP_SHARING_MANAGER": stranger().public_key().to_hex()},
            "owner_pubkey": owner().public_key()}})
}

impl Fixture {
    async fn assign(&self, routes: Value) {
        let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
        let revision = self.state.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .to_owned();
        let assign: Accounts = serde_json::from_value(json!({"action": "assign",
            "agent": agent().public_key(), "relay": RELAY, "revision": revision,
            "routes": routes}))
        .unwrap();
        let reply = assign
            .run(
                self.manager.client.clone(),
                NAMESPACE,
                owner().public_key(),
                true,
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }

    async fn revoke(&self, account: &str) {
        let store = Store::load(self.manager.client.clone(), NAMESPACE, owner().public_key())
            .await
            .unwrap();
        let revoke: Accounts = serde_json::from_value(
            json!({"action": "revoke", "revision": store.revision, "account": account}),
        )
        .unwrap();
        let reply = revoke
            .run(
                self.manager.client.clone(),
                NAMESPACE,
                owner().public_key(),
                true,
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }

    async fn mention(&self, event: &Event, delegation: Option<&GatewayRequest>) -> Value {
        self.manager
            .start_mention(
                owner().public_key(),
                agent().public_key(),
                RELAY,
                event,
                delegation,
            )
            .await
    }

    /// The only Sandbox, after asserting there is exactly one.
    fn sandbox(&self) -> Value {
        let state = self.state.lock().unwrap();
        assert_eq!(state.sandboxes.len(), 1, "expected one Sandbox");
        state.sandboxes.values().next().unwrap().clone()
    }

    fn no_sandbox(&self) {
        assert!(
            self.state.lock().unwrap().sandboxes.is_empty(),
            "a refused launch created a Sandbox"
        );
    }

    /// The launch Secret of `sandbox`, decoded.
    fn launch_env(&self, sandbox: &Value) -> BTreeMap<String, String> {
        let name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .unwrap();
        let secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(self.state.lock().unwrap().secrets[name].clone()).unwrap();
        secret
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, String::from_utf8(v.0).unwrap()))
            .collect()
    }

    fn clear_sandboxes(&self) {
        let mut state = self.state.lock().unwrap();
        state.sandboxes.clear();
        state.pods.clear();
    }
}

use crate::mobile_launch::GatewayRequest;
use std::collections::BTreeMap;

fn mention(signer: &Keys) -> Event {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    EventBuilder::new(Kind::Custom(9), format!("@agent task {n}"))
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(signer)
        .unwrap()
}

fn gateway() -> Keys {
    keys("66")
}

fn delegation(workflow_relay: Option<PublicKey>) -> GatewayRequest {
    let at = Timestamp::now().as_secs();
    let head = buzz_sdk::gateway::Delegation::grant(gateway().public_key(), at + 3600, at)
        .unwrap()
        .sign_with_keys(&owner())
        .unwrap();
    GatewayRequest {
        delegation: buzz_sdk::gateway::live(
            &head,
            owner().public_key(),
            gateway().public_key(),
            at,
        )
        .unwrap(),
        workflow_relay,
    }
}

fn scheduled() -> Event {
    EventBuilder::new(Kind::Custom(9), "@agent scheduled task")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
            Tag::parse(["buzz:workflow", "true"]).unwrap(),
            Tag::parse([buzz_sdk::workflow::SCHEDULED_LITERAL_TAG, "literal-v1"]).unwrap(),
            Tag::parse(["buzz:workflow-owner", &gateway().public_key().to_hex()]).unwrap(),
            Tag::parse(["buzz:workflow-mention", &agent().public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&manager_keys())
        .unwrap()
}

/// Assert that `sandbox` runs as the Claude account's runner: its volume,
/// ServiceAccount, routed profile, no sub-agents, no sharing manager, and
/// none of the request's model or sharing variables.
fn assert_runner(fixture: &Fixture, sandbox: &Value) {
    let template = &sandbox["spec"]["podTemplate"];
    assert_eq!(template["spec"]["serviceAccountName"], "claude-runner");
    assert_eq!(
        template["metadata"]["labels"]["buzz.voltage.cloud/claude-account"],
        CLAUDE_KEY
    );
    let claims: Vec<&Value> = template["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|volume| volume.get("persistentVolumeClaim"))
        .collect();
    assert_eq!(claims.len(), 1);
    assert_eq!(
        claims[0]["claimName"],
        format!("claude-account-{CLAUDE_KEY}")
    );
    // No sub-agent token: workers would not run on the account.
    assert!(template["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|volume| volume["name"] != "subagent-token"));
    let env = fixture.launch_env(sandbox);
    assert_eq!(env["BUZZ_DEVELOPER_PROFILE_ARN"], ROUTED_PROFILE);
    assert_eq!(env["BUZZ_CLAUDE_SUBSCRIPTION_RUNNER"], "1");
    for stripped in [
        "BUZZ_ACP_SHARING_MANAGER",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        assert!(!env.contains_key(stripped), "{stripped} reached the runner");
    }
    assert!(env.values().all(|value| !value.contains("sk-ant")));
}

/// The owner's mention, the owner's delegated gateway, and the owner's own
/// scheduled workflow each run on the Claude account's runner. Mutation:
/// drop `Launch::bind` from `start_mention` → no volume, and the test fails.
#[tokio::test]
async fn the_owners_own_requests_run_on_the_claude_runner() {
    let cases = [
        ("owner", mention(&owner()), None),
        (
            "delegated gateway",
            mention(&gateway()),
            Some(delegation(None)),
        ),
        (
            "scheduled workflow",
            scheduled(),
            Some(delegation(Some(manager_keys().public_key()))),
        ),
    ];
    for (label, event, delegation) in cases {
        let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
        let response = f.mention(&event, delegation.as_ref()).await;
        assert_eq!(response["ok"], true, "{label}: {response}");
        assert_runner(&f, &f.sandbox());
    }
}

/// The owner's agents act for the owner: an agent-signed thread deploy of
/// a Claude-routed worker runs on the runner too. The request's own
/// `claude_account` never selects a volume.
#[tokio::test]
async fn the_owners_agent_signed_deploy_runs_on_the_claude_runner() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let mut sent = Sent::deploy();
    sent.payload["agent"] = launch_payload();
    sent.payload["provider_config"]["claude_account"] = json!(CODEX_KEY);
    let Admission::Start { job, .. } = f.manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted: {}", admit(&f.manager, &sent))
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
}

/// An unrouted worker's deploy cannot name a Claude account volume itself.
#[tokio::test]
async fn an_unrouted_deploy_cannot_mount_an_account_volume() {
    let f = fixture(json!([])).await;
    let mut sent = Sent::deploy();
    sent.payload["provider_config"]["claude_account"] = json!(CLAUDE_KEY);
    let Admission::Start { job, .. } = f.manager.admit(&sent.event(), now()) else {
        panic!("deploy not admitted")
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    let sandbox = f.sandbox();
    let template = &sandbox["spec"]["podTemplate"];
    assert!(template["metadata"]["labels"]
        .get("buzz.voltage.cloud/claude-account")
        .is_none());
    assert!(template["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|volume| volume.get("persistentVolumeClaim").is_none()));
}

/// A shared requester's task, as the sharing policy would verify it.
fn shared_task(human: PublicKey, event: &Event) -> buzz_sdk::sharing::policy::Task {
    let root = event.id;
    buzz_sdk::sharing::policy::Task {
        scope: buzz_sdk::sharing::task::Scope {
            channel: CHANNEL.parse().unwrap(),
            root,
        },
        requester: event.pubkey,
        origin_requester: event.pubkey,
        agent: agent().public_key(),
        owner: owner().public_key(),
        origin: buzz_sdk::sharing::task::Origin {
            request: event.id,
            agent: agent().public_key(),
            parent: event.id,
        },
        human,
        gateway: None,
        origin_owner: owner().public_key(),
        trigger: event.id,
        handoff: false,
        requester_owner: None,
        requested_at: event.created_at.as_secs(),
    }
}

async fn shared_start(f: &Fixture, human: PublicKey) -> Value {
    let event = mention(&stranger());
    let start =
        crate::mobile_launch::Start::shared(shared_task(human, &event), RELAY, &event).unwrap();
    match start
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing,
        )
        .await
    {
        Ok(launch) => json!({"ok": true, "delivery": launch.delivery.is_some()}),
        Err(error) => error,
    }
}

/// Without credential isolation a shared requester skips Claude and Codex entries. With only Claude entries the
/// launch is refused with the sanitized owner-only reason and nothing is
/// pinned. With a later non-Claude entry, that entry is used. Mutation:
/// remove the `Requester::Shared` skip in `routing::select` → the shared
/// task pins the Claude account.
#[tokio::test]
async fn a_shared_requester_skips_claude_entries() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let response = shared_start(&f, stranger().public_key()).await;
    assert_eq!(response["code"], "work_account_owner_only", "{response}");
    assert_eq!(response["retryable"], false);
    assert!(!response.to_string().contains(&claude_id()));
    assert!(crate::routing::list_pins(
        &f.manager.client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY
    )
    .await
    .unwrap()
    .is_empty());

    let f = fixture(json!([
        {"provider": "claude", "account": claude_id()},
        {"provider": "codex", "account": codex_id()}
    ]))
    .await;
    let response = shared_start(&f, stranger().public_key()).await;
    // Without credential isolation the Codex entry is owner-only too: its
    // login is as readable to tools as Claude's.
    assert_eq!(response["code"], "work_account_owner_only", "{response}");
    let pins = crate::routing::list_pins(
        &f.manager.client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert!(pins.is_empty(), "a refused shared turn pinned an account");
}

/// A task whose verified human is the owner (the owner's gateway or a
/// handoff of the owner's own request) is the owner's request.
#[tokio::test]
async fn a_shared_task_for_the_owner_is_the_owners_request() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let response = shared_start(&f, owner().public_key()).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["delivery"], true);
}

/// A thread pinned to a Claude account refuses another user's launch, even
/// one that reaches it later.
#[tokio::test]
async fn a_claude_pinned_thread_refuses_another_users_launch() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let event = mention(&stranger());
    // The owner's own request pins the thread first.
    let owners = crate::mobile_launch::Start::shared(
        shared_task(owner().public_key(), &event),
        RELAY,
        &event,
    )
    .unwrap();
    assert!(owners
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing
        )
        .await
        .is_ok());
    let others = crate::mobile_launch::Start::shared(
        shared_task(stranger().public_key(), &event),
        RELAY,
        &event,
    )
    .unwrap();
    let error = others
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing,
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_owner_only", "{error}");
    assert!(crate::routing::thread_on_owner_subscription(
        &f.manager.client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY,
        (CHANNEL, &event.id.to_hex()),
        &Policy {
            credential_isolation: false,
            ..f.manager.config.routing.clone()
        },
    )
    .await
    .unwrap());
}

/// One Pod at a time holds an account's volume. Another thread is refused
/// with a retryable reason and no Sandbox; the thread's own session is not
/// busy with itself.
#[tokio::test]
async fn a_busy_account_refuses_another_thread_but_not_its_own() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let first = mention(&owner());
    assert_eq!(f.mention(&first, None).await["ok"], true);
    let second = mention(&owner());
    let response = f.mention(&second, None).await;
    assert_eq!(response["code"], "work_account_busy", "{response}");
    assert_eq!(response["retryable"], true);
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
    // A reply in the first thread reaches its own live runner.
    let reply = EventBuilder::new(Kind::Custom(9), "@agent more")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
            Tag::parse(["e", &first.id.to_hex(), "", "root"]).unwrap(),
        ])
        .sign_with_keys(&owner())
        .unwrap();
    let response = f.mention(&reply, None).await;
    assert_eq!(response["ok"], true, "{response}");
    // Once the first session ends, the second thread runs.
    f.clear_sandboxes();
    assert_eq!(f.mention(&second, None).await["ok"], true);
}

/// A revoked Claude account makes no model request: the launch is refused
/// before any Sandbox, and the thread does not fall through.
#[tokio::test]
async fn a_revoked_claude_account_launches_nothing() {
    let f = fixture(json!([
        {"provider": "claude", "account": claude_id()},
        {"provider": "codex", "account": codex_id()}
    ]))
    .await;
    let event = mention(&owner());
    assert_eq!(f.mention(&event, None).await["ok"], true);
    f.clear_sandboxes();
    f.revoke(&claude_id()).await;
    let response = f.mention(&event, None).await;
    assert_eq!(response["code"], "work_account_revoked", "{response}");
    f.no_sandbox();
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["code"], "work_account_revoked", "{response}");
    f.no_sandbox();
}

/// The Claude route has its own switch, and needs a routed profile.
#[tokio::test]
async fn the_claude_route_is_off_without_its_flag_or_a_routed_profile() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let mut manager = f.manager;
    manager.config.routing.claude = None;
    let response = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            RELAY,
            &mention(&owner()),
            None,
        )
        .await;
    assert_eq!(
        response["code"], "work_account_claude_disabled",
        "{response}"
    );
    let mut without_profile = runner();
    without_profile.profiles.clear();
    manager.config.routing.claude = Some(without_profile);
    let response = manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            RELAY,
            &mention(&owner()),
            None,
        )
        .await;
    assert_eq!(
        response["code"], "work_account_claude_disabled",
        "{response}"
    );
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
}

/// A Claude route runs only the Claude Code harness.
#[tokio::test]
async fn a_claude_route_refuses_another_harness() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let mut payload = launch_payload();
    payload["launch"]["command"] = json!("codex-acp");
    Registration::new(owner().public_key(), agent().public_key(), payload)
        .unwrap()
        .save(f.manager.client.clone(), NAMESPACE)
        .await
        .unwrap();
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(
        response["code"], "work_account_provider_mismatch",
        "{response}"
    );
    f.no_sandbox();
}

#[test]
fn claude_subscription_routing_is_on_with_its_runner_and_can_be_switched_off() {
    let base = || {
        let mut config = config_json(&[("dev", &owner())]);
        config["work_account_routing"] = json!(true);
        config["developers"]["dev"]["routed_profile_secret_arn"] = json!(ROUTED_PROFILE);
        config
    };
    let without = ManagerConfig::parse(&base().to_string()).unwrap();
    assert!(without.routing.enabled);
    assert!(
        without.routing.claude.is_none(),
        "no runner, no Claude route"
    );

    // A configured runner turns the route on with no flag; `false` is the kill switch.
    let mut by_default = base();
    by_default["claude_runner"] = json!({"service_account": "claude-runner",
        "signin_service_account": "claude-signin", "storage_class": "claude-account",
        "storage_size": "1Gi"});
    assert!(ManagerConfig::parse(&by_default.to_string())
        .unwrap()
        .routing
        .claude
        .is_some());
    let mut killed = by_default.clone();
    killed["claude_subscription_routing"] = json!(false);
    assert!(ManagerConfig::parse(&killed.to_string())
        .unwrap()
        .routing
        .claude
        .is_none());
    let mut routing_off = by_default.clone();
    routing_off["work_account_routing"] = json!(false);
    let parsed = ManagerConfig::parse(&routing_off.to_string()).unwrap();
    assert!(!parsed.routing.enabled && parsed.routing.claude.is_none());

    let mut on = by_default.clone();
    on["claude_subscription_routing"] = json!(true);
    let parsed = ManagerConfig::parse(&on.to_string()).unwrap();
    let runner = parsed.routing.claude.unwrap();
    assert_eq!(
        runner.profiles[&owner().public_key()].routed,
        ROUTED_PROFILE
    );
    assert_eq!(
        runner.profiles[&owner().public_key()].legacy,
        LEGACY_PROFILE
    );

    // The Claude route needs work account routing and its runner settings.
    let mut without_routing = on.clone();
    without_routing["work_account_routing"] = json!(false);
    assert!(ManagerConfig::parse(&without_routing.to_string()).is_err());
    let mut without_runner = on.clone();
    without_runner
        .as_object_mut()
        .unwrap()
        .remove("claude_runner");
    assert!(ManagerConfig::parse(&without_runner.to_string()).is_err());
    for (field, bad) in [
        ("service_account", "silverbullet-abc"),
        ("signin_service_account", "claude-runner"),
        ("storage_class", "Bad_Class"),
        ("storage_size", "1Ti"),
    ] {
        let mut config = on.clone();
        config["claude_runner"][field] = json!(bad);
        assert!(
            ManagerConfig::parse(&config.to_string()).is_err(),
            "{field}={bad}"
        );
    }
    // Another developer's routed profile is refused.
    let mut foreign = on.clone();
    foreign["developers"]["dev"]["routed_profile_secret_arn"] =
        json!(ROUTED_PROFILE.replace("/agents/dev/", "/agents/another-dev/"));
    assert!(ManagerConfig::parse(&foreign.to_string()).is_err());
}

async fn accounts(f: &Fixture, request: Value) -> Value {
    let developer = f
        .manager
        .config
        .developer(&owner().public_key())
        .unwrap()
        .clone();
    Work::Accounts {
        owner: owner().public_key(),
        developer,
        request: serde_json::from_value(request).unwrap(),
    }
    .run(&f.manager)
    .await
}

/// The owner's `signin` action opens the sign-in runner, and revoking the
/// account through the owner operation deletes its volume and runners.
/// Mutation: drop the revoke cleanup in `Work::Accounts` → the claim stays.
#[tokio::test]
async fn owner_signin_and_revoke_run_through_the_workaccounts_operation() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let reply = accounts(&f, json!({"action": "signin", "account": claude_id()})).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(f
        .state
        .lock()
        .unwrap()
        .claims
        .contains_key(&format!("claude-account-{CLAUDE_KEY}")));
    let reply = accounts(
        &f,
        json!({"action": "signin_status", "account": claude_id()}),
    )
    .await;
    assert_eq!(reply["state"], "starting", "{reply}");

    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let reply = accounts(
        &f,
        json!({"action": "revoke", "revision": store.revision, "account": claude_id()}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let state = f.state.lock().unwrap();
    assert!(
        state.claims.is_empty(),
        "the account volume survived revoke"
    );
    assert!(
        state.bare_pods.is_empty(),
        "the sign-in runner survived revoke"
    );
}

/// The browser flow and its code run through the owner's `workaccounts`
/// operation; the manager derives the runner's control token from its own
/// key. An unknown flow, or an unknown field, is an invalid request.
/// Mutation: route `signin_code` to `status` in `Work::Accounts` → the
/// closed-runner refusal is not returned.
#[tokio::test]
async fn the_browser_flow_and_its_code_run_through_the_workaccounts_operation() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let reply = accounts(
        &f,
        json!({"action": "signin_code", "account": claude_id(), "attempt": "pod-uid-1",
            "code": "fixture-code"}),
    )
    .await;
    assert_eq!(reply["code"], "work_account_signin_closed", "{reply}");
    let reply = accounts(
        &f,
        json!({"action": "signin", "account": claude_id(), "flow": "browser"}),
    )
    .await;
    assert_eq!(reply["state"], "starting", "{reply}");
    assert_eq!(reply["needs_code"], false, "{reply}");
    let attempt = reply["attempt"].as_str().unwrap().to_owned();
    // A cancel that names another attempt leaves this runner open.
    let reply = accounts(
        &f,
        json!({"action": "signin_cancel", "account": claude_id(), "attempt": "pod-uid-999"}),
    )
    .await;
    // It reports the stored account, which is ready in this fixture.
    assert_eq!(reply["state"], "ready", "{reply}");
    assert_eq!(f.state.lock().unwrap().bare_pods.len(), 1);
    assert!(!attempt.is_empty());
    let pod = f
        .state
        .lock()
        .unwrap()
        .bare_pods
        .values()
        .next()
        .unwrap()
        .clone();
    let env = &pod["spec"]["containers"][0]["env"];
    let digest = env
        .as_array()
        .unwrap()
        .iter()
        .find(|var| var["name"] == "BUZZ_CLAUDE_SIGNIN_CONTROL_SHA256")
        .unwrap()["value"]
        .clone();
    assert_eq!(digest.as_str().unwrap().len(), 64);
    let reply = accounts(
        &f,
        json!({"action": "signin_status", "account": claude_id()}),
    )
    .await;
    assert_eq!(reply["state"], "starting", "{reply}");
    for invalid in [
        json!({"action": "signin", "account": claude_id(), "flow": "device"}),
        json!({"action": "signin_code", "account": claude_id()}),
        json!({"action": "signin_code", "account": claude_id(), "code": "fixture-code"}),
        json!({"action": "signin_code", "account": claude_id(), "attempt": "a", "code": "c", "extra": 1}),
    ] {
        assert!(
            serde_json::from_value::<crate::work_accounts::Request>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

/// An account connected without a name shows its provider's name.
#[tokio::test]
async fn an_account_connected_without_a_name_shows_its_provider() {
    let f = fixture(json!([])).await;
    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let reply = accounts(
        &f,
        json!({"action": "connect", "revision": store.revision, "provider": "claude"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let added = reply["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["status"] == "pending")
        .unwrap()
        .clone();
    assert_eq!(added["alias"], "Claude Code", "{reply}");
}

/// With the Claude route off, sign-in is refused and nothing is created.
#[tokio::test]
async fn signin_is_refused_while_the_claude_route_is_off() {
    let mut f = fixture(json!([])).await;
    f.manager.config.routing.claude = None;
    let reply = accounts(&f, json!({"action": "signin", "account": claude_id()})).await;
    assert_eq!(reply["code"], "work_account_claude_disabled", "{reply}");
    assert!(f.state.lock().unwrap().claims.is_empty());
}

/// The runner reads a routed profile the manager writes from the developer
/// profile with no model credentials and no Codex login. The developer
/// profile is unchanged. Without a readable developer profile nothing
/// launches. Mutation: drop `sync_routed_profile` from `deliver` → the
/// routed profile is never written.
#[tokio::test]
async fn the_runner_profile_has_no_model_credentials() {
    let secrets = enrolled();
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let mut manager = f.manager;
    manager.config.routing.claude = Some(runner_with(secrets.clone()));
    let f = Fixture {
        manager,
        state: f.state,
    };
    assert_eq!(f.mention(&mention(&owner()), None).await["ok"], true);
    let values = secrets.values.lock().unwrap().clone();
    let routed: Value = serde_json::from_str(&values[ROUTED_PROFILE]).unwrap();
    assert_eq!(routed["models"], json!({}));
    assert!(routed.get("codex_login").is_none());
    assert_eq!(routed["github"]["token"], "gh");
    assert!(!values[ROUTED_PROFILE].contains("sk-ant"));
    let legacy: Value = serde_json::from_str(&values[LEGACY_PROFILE]).unwrap();
    assert_eq!(legacy["models"]["anthropic_api_key"], "sk-ant-legacy");

    // An unreadable store launches nothing and can be retried.
    f.clear_sandboxes();
    secrets
        .fail
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["code"], "work_account_store_failed", "{response}");
    assert_eq!(response["retryable"], true);
    f.no_sandbox();

    // No enrolled developer profile: nothing launches.
    let empty = std::sync::Arc::new(Secrets::default());
    let mut manager = f.manager;
    manager.config.routing.claude = Some(runner_with(empty));
    let f = Fixture {
        manager,
        state: f.state,
    };
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["code"], "work_account_not_enrolled", "{response}");
    f.no_sandbox();
}

async fn turn_check(
    manager: &Manager,
    task: buzz_sdk::sharing::policy::Task,
) -> Result<(), (&'static str, Value)> {
    manager
        .claude_turn_check(
            owner().public_key(),
            agent().public_key(),
            NAMESPACE,
            RELAY,
            &task,
        )
        .await
}

/// Shared-turn admission skips pin reads when all work account routing is off.
#[tokio::test]
async fn the_shared_turn_check_is_gated_and_retryable() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let event = mention(&stranger());
    let task = shared_task(stranger().public_key(), &event);
    // No pin yet: allowed.
    assert!(turn_check(&f.manager, task).await.is_ok());
    // The owner pins the thread to the Claude account.
    let owners = crate::mobile_launch::Start::shared(
        shared_task(owner().public_key(), &event),
        RELAY,
        &event,
    )
    .unwrap();
    owners
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing,
        )
        .await
        .unwrap();
    let (stage, refused) = turn_check(&f.manager, task).await.unwrap_err();
    assert_eq!(stage, "claude_owner_only");
    assert_eq!(refused["code"], "work_account_owner_only");
    // The owner's own shared task is not refused.
    let own = shared_task(owner().public_key(), &event);
    assert!(f
        .manager
        .claude_turn_check(
            owner().public_key(),
            agent().public_key(),
            NAMESPACE,
            RELAY,
            &own
        )
        .await
        .is_ok());

    // A failed read is retryable.
    f.state.lock().unwrap().fail_secret_reads = 1;
    let (_, retry) = turn_check(&f.manager, task).await.unwrap_err();
    assert_eq!(retry["code"], "shared_task_retry", "{retry}");

    let mut manager = f.manager;
    manager.config.routing.claude = None;
    // With Claude routing disabled, an existing Claude pin does not block.
    assert!(turn_check(&manager, task).await.is_ok());

    // Gemini routing still needs to determine which provider owns the pin.
    f.state.lock().unwrap().fail_secret_reads = 1;
    let (_, retry) = turn_check(&manager, task).await.unwrap_err();
    assert_eq!(retry["code"], "shared_task_retry");

    // When all work account routing is off, nothing is read or refused.
    manager.config.routing.enabled = false;
    f.state.lock().unwrap().fail_secret_reads = 1;
    assert!(turn_check(&manager, task).await.is_ok());
}

/// A teammate's turn in a thread pinned to the owner's Claude account is
/// refused without credential isolation and admitted by the pin check with it
/// (test-only flag; nothing sets it in production). A Gemini pin refuses
/// either way. Mutation: ignore `credential_isolation` in
/// `thread_on_owner_subscription` → the second assertion fails.
#[tokio::test]
async fn a_pinned_shared_correction_needs_credential_isolation() {
    let mut f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let event = mention(&stranger());
    let task = shared_task(stranger().public_key(), &event);
    let owners = crate::mobile_launch::Start::shared(
        shared_task(owner().public_key(), &event),
        RELAY,
        &event,
    )
    .unwrap();
    owners
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing,
        )
        .await
        .unwrap();
    let (stage, refused) = turn_check(&f.manager, task).await.unwrap_err();
    assert_eq!(stage, "claude_owner_only");
    assert_eq!(refused["code"], "work_account_owner_only");

    f.manager.config.routing.credential_isolation = true;
    assert!(turn_check(&f.manager, task).await.is_ok());
    // The start joins the pin and the runner keeps its sharing manager.
    let shared = crate::mobile_launch::Start::shared(task, RELAY, &event).unwrap();
    let launch = shared
        .request(
            f.manager.client.clone(),
            NAMESPACE,
            &f.manager.config.routing,
        )
        .await
        .unwrap();
    assert!(matches!(
        launch.delivery,
        Some(crate::routing::Delivery::Claude { isolated: true, .. })
    ));
}

/// Revoking a Claude account deletes the work runner's Sandbox, so its
/// controller cannot recreate a Pod that waits forever on the deleted claim.
/// Mutation: delete only the Pod → the Sandbox survives.
#[tokio::test]
async fn revoke_deletes_the_work_runners_sandbox() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    assert_eq!(f.mention(&mention(&owner()), None).await["ok"], true);
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let reply = accounts(
        &f,
        json!({"action": "revoke", "revision": store.revision, "account": claude_id()}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let state = f.state.lock().unwrap();
    assert!(
        state.sandboxes.is_empty(),
        "the runner's Sandbox survived revoke"
    );
    assert!(state.pods.is_empty());
}

/// Review S2: a revoked Claude account whose volume survived is listed with
/// `cleanup_pending`, so Setup keeps a retry; revoking again deletes the
/// volume and clears it. Mutation: skip `mark_cleanup` → no retry is shown.
#[tokio::test]
async fn a_revoked_account_with_a_volume_is_listed_for_cleanup() {
    let f = fixture(json!([])).await;
    assert_eq!(
        accounts(&f, json!({"action": "signin", "account": claude_id()})).await["ok"],
        true
    );
    // The store says revoked, but the cleanup did not run (as after a
    // failed claim delete).
    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let mut revoked = store.accounts.clone();
    revoked
        .iter_mut()
        .find(|a| a.id == claude_id())
        .unwrap()
        .status = Status::Revoked;
    Store::write(
        f.manager.client.clone(),
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        revoked,
        Pool::default(),
    )
    .await
    .unwrap();
    let listed = accounts(&f, json!({"action": "list"})).await;
    let claude = |listed: &Value| {
        listed["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == claude_id())
            .unwrap()
            .clone()
    };
    assert_eq!(claude(&listed)["cleanup_pending"], true, "{listed}");
    let revision = listed["revision"].as_str().unwrap().to_owned();
    let reply = accounts(
        &f,
        json!({"action": "revoke", "revision": revision, "account": claude_id()}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(claude(&reply).get("cleanup_pending").is_none(), "{reply}");
    assert!(f.state.lock().unwrap().claims.is_empty());
}

/// Token-backed Claude accounts (`enable_claude`) mount no account PVC and
/// allow unlimited concurrent threads on the same subscription without
/// `work_account_busy`, while preserving account labeling and revocation.
#[tokio::test]
async fn token_backed_claude_allows_concurrent_threads_and_revokes_all_sessions() {
    use buzz_backend_kubernetes::{CLAUDE_ACCOUNT_LABEL, CLAUDE_LAUNCH_TOKEN, CLAUDE_RUNNER};

    let f = fixture(json!([])).await;
    let listed = accounts(&f, json!({"action": "list"})).await;
    // Upgrade the existing Ready Claude account in place via set_token + enable_claude.
    let with_token = accounts(
        &f,
        json!({
            "action": "set_token",
            "revision": listed["revision"],
            "account": claude_id(),
            "token": "sk-ant-oat01-concurrent-worker-token",
        }),
    )
    .await;
    assert_eq!(with_token["ok"], true, "{with_token}");
    let enable = json!({
        "action": "enable_claude",
        "revision": with_token["revision"],
        "account": claude_id(),
    });
    assert!(!serde_json::from_value::<Accounts>(enable.clone())
        .unwrap()
        .gateway_may());
    let enabled = accounts(&f, enable).await;
    assert_eq!(enabled["ok"], true, "{enabled}");
    assert!(!enabled.to_string().contains("sk-ant-oat01-concurrent"));
    let row = enabled["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == claude_id())
        .unwrap();
    assert_eq!(row["status"], "ready");
    assert_eq!(row["worker_token"], true);

    // Changing the Paseo assistant token later does not redirect workers.
    let changed = accounts(
        &f,
        json!({
            "action": "set_token",
            "revision": enabled["revision"],
            "account": claude_id(),
            "token": "sk-ant-oat01-paseo-only-token",
        }),
    )
    .await;
    assert_eq!(changed["ok"], true, "{changed}");

    // Route the worker to this single Claude subscription and launch 3 concurrent threads.
    f.assign(json!([{"provider": "claude", "account": claude_id()}]))
        .await;
    let t1 = mention(&owner());
    let t2 = mention(&owner());
    let t3 = mention(&owner());
    for (idx, event) in [t1, t2, t3].iter().enumerate() {
        let reply = f.mention(event, None).await;
        assert_eq!(reply["ok"], true, "thread {idx}: {reply}");
    }
    let sandboxes: Vec<Value> = f
        .state
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .cloned()
        .collect();
    assert_eq!(sandboxes.len(), 3);
    for sandbox in &sandboxes {
        let env = f.launch_env(sandbox);
        assert_eq!(
            env[CLAUDE_LAUNCH_TOKEN],
            "sk-ant-oat01-concurrent-worker-token"
        );
        assert_eq!(env[CLAUDE_RUNNER], "1");
        assert_eq!(env["BUZZ_DEVELOPER_PROFILE_ARN"], ROUTED_PROFILE);
        assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!sandbox.to_string().contains("sk-ant-oat01-concurrent"));
        let pod = &sandbox["spec"]["podTemplate"];
        assert_eq!(pod["metadata"]["labels"][CLAUDE_ACCOUNT_LABEL], CLAUDE_KEY);
        assert_eq!(pod["spec"]["serviceAccountName"], "claude-runner");
        assert!(!pod["spec"]["volumes"]
            .to_string()
            .contains("claude-account"));
    }

    // Revoking ends all 3 concurrent sessions and refuses subsequent launches.
    let revoke = accounts(
        &f,
        json!({"action": "revoke", "revision": changed["revision"], "account": claude_id()}),
    )
    .await;
    assert_eq!(revoke["ok"], true, "{revoke}");
    f.no_sandbox();
    let after = f.mention(&mention(&owner()), None).await;
    assert_eq!(after["code"], "work_account_revoked", "{after}");
    f.no_sandbox();
}

#[path = "codex.rs"]
mod codex;

#[path = "claude_multi.rs"]
mod multi;

#[path = "auto_routing.rs"]
mod auto;
