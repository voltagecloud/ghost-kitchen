use super::*;
use crate::mobile_launch::Start;
use crate::routing::{resolve, route_provider_deploy, Pin, Pinned, Requester};
use crate::work_accounts::{Request as Op, Stored};
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::Pool;
use k8s_openapi::ByteString;
use nostr::{nips::nip19::ToBech32, Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use std::sync::{Arc, Mutex};

const RELAY: &str = "wss://relay.example.invalid";
const CHANNEL: &str = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
const NS: &str = "buzz-agent-staging-dev";
const CLAUDE: &str = Provider::Claude.as_str();
const CODEX: &str = Provider::Codex.as_str();
const GEMINI: &str = Provider::Gemini.as_str();

fn owner() -> Keys {
    Keys::parse(&"33".repeat(32)).unwrap()
}
fn other_owner() -> Keys {
    Keys::parse(&"44".repeat(32)).unwrap()
}
fn agent() -> Keys {
    Keys::parse(&"22".repeat(32)).unwrap()
}
fn id(c: char) -> String {
    format!("wa_{}", c.to_string().repeat(26))
}
fn account(c: char, provider: &str, status: Status) -> Stored {
    Stored {
        id: id(c),
        provider: provider.into(),
        alias: format!("Account {c}"),
        org: None,
        status,
        created_at: 1,
        gemini_login: None,
        grok_login: None,
        codex_worker: (provider == "codex" && status == Status::Ready).then(|| {
            crate::work_accounts::CodexWorker::Active(
                serde_json::from_value(json!("at-fixture")).unwrap(),
            )
        }),
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    }
}

/// A worker's desktop launch snapshot with harness `command` for `owner`.
fn launch_for(owner: &Keys, command: &str, env: Value) -> Value {
    json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(owner, &agent().public_key(), "").unwrap(),
        "launch": {"command": command, "args": [], "env": env,
            "policy_env": {"BUZZ_ACP_SESSION_POLICY":"thread"}, "owner_pubkey": owner.public_key()}})
}
fn launch(command: &str) -> Value {
    launch_for(&owner(), command, json!({}))
}
fn saved(command: &str) -> Registration {
    Registration::new(owner().public_key(), agent().public_key(), launch(command)).unwrap()
}
/// A ready Gemini account carries its sign-in.
fn gemini(c: char) -> Stored {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let login = STANDARD.encode(
        json!({"auth_method": "consumer", "id_token_email": "dev@voltage.cloud",
            "token": {"refresh_token": "synthetic-sign-in"}})
        .to_string(),
    );
    Stored {
        gemini_login: Some(serde_json::from_value(json!(login)).unwrap()),
        ..account(c, GEMINI, Status::Ready)
    }
}

fn fake() -> sandbox_fake::Shared {
    Arc::new(Mutex::new(Default::default()))
}

/// A fresh registration of a new agent: no list and no setting.
async fn register(state: &sandbox_fake::Shared, payload: Value) {
    let owner = PublicKey::from_hex(payload["launch"]["owner_pubkey"].as_str().unwrap()).unwrap();
    Registration::new(owner, agent().public_key(), payload)
        .unwrap()
        .save(sandbox_fake::client(state), NS)
        .await
        .unwrap();
}

async fn write_store(state: &sandbox_fake::Shared, owner: &Keys, accounts: Vec<Stored>) {
    let client = sandbox_fake::client(state);
    let current = Store::load(client.clone(), NS, owner.public_key())
        .await
        .unwrap();
    Store::write(
        client,
        NS,
        owner.public_key(),
        &current.revision,
        accounts,
        Pool::default(),
    )
    .await
    .unwrap();
}

fn mention() -> Event {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    EventBuilder::new(Kind::Custom(9), format!("@agent go {n}"))
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .custom_created_at(Timestamp::from(1_800_000_000 + n))
        .sign_with_keys(&owner())
        .unwrap()
}

/// Resolve the thread `root` of the stored registration, as every launch
/// path does after reading it.
async fn launch_in(
    state: &sandbox_fake::Shared,
    policy: &Policy,
    root: &str,
    requester: Requester,
) -> Result<Option<Pinned>, Value> {
    let client = sandbox_fake::client(state);
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let secret: Secret =
        serde_json::from_value(state.lock().unwrap().secrets[&name].clone()).unwrap();
    let mut saved: Registration =
        serde_json::from_slice(&secret.data.as_ref().unwrap()[crate::mobile_launch::DATA_KEY].0)
            .unwrap();
    saved.mode = setting_of(&secret, &saved).unwrap();
    let scope = json!({"channel_id": CHANNEL, "thread_root": root});
    resolve(&client, NS, policy, &saved, &scope, requester, None).await
}

/// The account of one tier of `ids` that a new thread `root` selects: the
/// production spread key ([`crate::routing::spread`]) picks among them.
fn spread_pick(root: &str, ids: &[char]) -> char {
    let len = u64::try_from(ids.len()).unwrap();
    ids[usize::try_from(crate::routing::spread(CHANNEL, root) % len).unwrap()]
}

fn account_of(result: Result<Option<Pinned>, Value>) -> String {
    result.unwrap().expect("a routed launch").route.account
}

fn pins(state: &sandbox_fake::Shared) -> Vec<(Pin, Option<String>)> {
    state
        .lock()
        .unwrap()
        .secrets
        .values()
        .filter(|secret| secret["metadata"]["labels"][PIN_LABEL] == "v1")
        .map(|secret| {
            let secret: Secret = serde_json::from_value(secret.clone()).unwrap();
            let pin = serde_json::from_slice(&secret.data.as_ref().unwrap()["pin.json"].0).unwrap();
            let source = secret
                .metadata
                .labels
                .unwrap_or_default()
                .get(PIN_SOURCE_LABEL)
                .cloned();
            (pin, source)
        })
        .collect()
}

fn registration_secret(state: &sandbox_fake::Shared) -> Secret {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    serde_json::from_value(state.lock().unwrap().secrets[&name].clone()).unwrap()
}

/// The stored worker's setting, from its body and annotation.
fn setting(state: &sandbox_fake::Shared) -> Option<Setting> {
    let secret = registration_secret(state);
    let saved: Registration =
        serde_json::from_slice(&secret.data.as_ref().unwrap()[crate::mobile_launch::DATA_KEY].0)
            .unwrap();
    setting_of(&secret, &saved).unwrap()
}

fn revision(state: &sandbox_fake::Shared) -> String {
    registration_secret(state)
        .metadata
        .resource_version
        .unwrap()
}

fn body(state: &sandbox_fake::Shared) -> Value {
    let secret = registration_secret(state);
    let bytes: &ByteString = &secret.data.as_ref().unwrap()[crate::mobile_launch::DATA_KEY];
    serde_json::from_slice(&bytes.0).unwrap()
}

async fn op(state: &sandbox_fake::Shared, policy: &Policy, request: Value) -> Value {
    let request: Op = serde_json::from_value(request).unwrap();
    if request.automatic() {
        run(
            request,
            sandbox_fake::client(state),
            NS,
            owner().public_key(),
            policy,
        )
        .await
    } else {
        request
            .run(
                sandbox_fake::client(state),
                NS,
                owner().public_key(),
                policy.enabled,
            )
            .await
    }
}

async fn plan_of(state: &sandbox_fake::Shared, policy: &Policy, saved: &Registration) -> Plan {
    let client = sandbox_fake::client(state);
    let store = Store::load(client.clone(), NS, saved.owner).await.unwrap();
    plan(
        &client,
        NS,
        policy,
        saved,
        &store,
        &mut Defaults::new(saved.owner),
    )
    .await
    .unwrap()
}

/// An automatic plan over one tier of `ids`, or none.
fn auto(ids: &[char]) -> Plan {
    Plan::Auto {
        tier_blocked: false,
        pool: Pool {
            tiers: (!ids.is_empty())
                .then(|| ids.iter().map(|c| id(*c)).collect())
                .into_iter()
                .collect(),
        },
    }
}

/// Each worker shape and account set routes as the contract says: every
/// ready account of any provider, in connection order, whatever the
/// worker's own harness, and the developer profile with a reason for every
/// worker that cannot route.
/// Mutation: drop any one guard of `candidate` → its row routes instead;
/// filter the pool by the harness provider → the codex and gemini rows fail.
#[tokio::test]
async fn each_worker_routes_across_ready_providers_or_explains_why_not() {
    let state = fake();
    let mixed = vec![
        account('a', "codex", Status::Ready),
        account('b', CLAUDE, Status::OnHold),
        account('c', CLAUDE, Status::Ready),
        gemini('d'),
        account('e', CLAUDE, Status::Pending),
        account('f', CLAUDE, Status::Revoked),
        account('g', CLAUDE, Status::Ready),
    ];
    write_store(&state, &owner(), mixed).await;
    let on = Policy::on();
    let with = |command: &str, env: Value| {
        Registration::new(
            owner().public_key(),
            agent().public_key(),
            launch_for(&owner(), command, env),
        )
        .unwrap()
    };
    let mut responds = saved("claude-agent-acp");
    responds.payload["respond_to"] = "anyone".into();
    let mut allowlist = saved("claude-agent-acp");
    allowlist.payload["respond_to_allowlist"] = json!(["ab"]);
    let mut custom = saved("claude-agent-acp");
    custom.set_routes(
        vec![Entry::from(buzz_session_control::work_accounts::Route {
            provider: CLAUDE.into(),
            account: id('g'),
            model: None,
        })],
        Default::default(),
    );
    let mut off = saved("claude-agent-acp");
    off.mode = Some(Setting::Off);
    let mut private = Policy::on();
    private.private.insert(agent().public_key());
    let disabled = Policy::default();
    let cases: Vec<(&str, Registration, &Policy, Plan)> = vec![
        (
            "claude worker",
            saved("claude-agent-acp"),
            &on,
            auto(&['a', 'c', 'd', 'g']),
        ),
        (
            "gemini worker",
            with(
                "/usr/local/bin/agy",
                json!({"BUZZ_ACP_MODEL": "gemini-3-pro"}),
            ),
            &on,
            auto(&['a', 'c', 'd', 'g']),
        ),
        ("custom list", custom, &on, Plan::Custom),
        ("worker off", off, &on, Plan::Developer(Why::WorkerOff)),
        (
            "routing off",
            saved("claude-agent-acp"),
            &disabled,
            Plan::Developer(Why::RoutingOff),
        ),
        (
            "pilot worker",
            saved("claude-agent-acp"),
            &private,
            Plan::Developer(Why::Private),
        ),
        (
            "codex",
            saved("codex-acp"),
            &on,
            auto(&['a', 'c', 'd', 'g']),
        ),
        (
            "buzz agent",
            saved("buzz-agent"),
            &on,
            Plan::Developer(Why::NoHarness),
        ),
        (
            "claude binary without ACP",
            saved("claude"),
            &on,
            Plan::Developer(Why::NoHarness),
        ),
        ("anyone", responds, &on, Plan::Developer(Why::Shared)),
        ("allowlist", allowlist, &on, Plan::Developer(Why::Shared)),
        (
            "anyone by variable",
            with(
                "claude-agent-acp",
                json!({"BUZZ_ACP_RESPOND_TO": "allowlist"}),
            ),
            &on,
            Plan::Developer(Why::Shared),
        ),
        (
            "owner-only by variable",
            with(
                "claude-agent-acp",
                json!({"BUZZ_ACP_RESPOND_TO": "owner-only"}),
            ),
            &on,
            auto(&['a', 'c', 'd', 'g']),
        ),
    ];
    for (label, saved, policy, expected) in cases {
        assert_eq!(plan_of(&state, policy, &saved).await, expected, "{label}");
    }
}

/// An owner who never connected an account (none, or only pending ones
/// that never signed in) keeps the developer profile. An owner who revoked
/// every account configured routing once, and accounts that are all on
/// hold, give an empty list, which a launch refuses rather than switching
/// its billing. For an unbound worker, only a revoked account of the
/// worker's own harness provider counts: a Codex worker that never routed
/// keeps the developer profile when the owner's only account is a revoked
/// Claude account. Once bound for cross-provider routing (`cross_provider`),
/// revoking that last Claude account refuses the Codex worker rather than
/// falling back to the developer profile.
/// Mutation: treat revoked accounts as never connected → the revoked rows
/// plan the developer profile; count a revoked account of any provider for
/// unbound workers → the unbound Codex row plans an empty list; ignore
/// `cross_provider` → the bound Codex row plans the developer profile.
#[tokio::test]
async fn connection_decides_between_the_developer_profile_and_a_clear_refusal() {
    let worker = saved("claude-agent-acp");
    for (statuses, expected) in [
        (vec![], Plan::Developer(Why::NoAccounts)),
        (vec![Status::Pending], Plan::Developer(Why::NoAccounts)),
        (vec![Status::Revoked], auto(&[])),
        (vec![Status::Pending, Status::Revoked], auto(&[])),
        (vec![Status::OnHold], auto(&[])),
    ] {
        let state = fake();
        let accounts = statuses
            .iter()
            .zip(['a', 'b'])
            .map(|(status, c)| account(c, CLAUDE, *status))
            .collect();
        write_store(&state, &owner(), accounts).await;
        assert_eq!(
            plan_of(&state, &Policy::on(), &worker).await,
            expected,
            "{statuses:?}"
        );
    }
    let state = fake();
    write_store(
        &state,
        &owner(),
        vec![account('a', CLAUDE, Status::Revoked)],
    )
    .await;
    assert_eq!(
        plan_of(&state, &Policy::on(), &saved("codex-acp")).await,
        Plan::Developer(Why::NoAccounts)
    );
    let mut bound_codex = saved("codex-acp");
    bound_codex.set_setting(Some(Setting::Default));
    assert!(bound_codex.cross_provider);
    assert_eq!(
        plan_of(&state, &Policy::on(), &bound_codex).await,
        auto(&[])
    );
}

/// A new agent of an owner with a ready account routes on its first launch
/// with no enable step, pins its account with the automatic label, and
/// keeps that pin. Accounts that later become ready, are added, put on hold
/// or revoked change what new threads use without any owner action.
#[tokio::test]
async fn automatic_lists_follow_account_changes_without_any_owner_action() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![account('a', CLAUDE, Status::Pending)],
    )
    .await;
    let policy = Policy::on();
    // Pending only: not connected, so the developer profile, as before.
    assert!(
        launch_in(&state, &policy, &"1".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pins(&state).is_empty());
    // The account becomes ready: the next thread routes, with no enable step.
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let first = "2".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &first, Requester::Owner).await),
        id('a')
    );
    assert_eq!(pins(&state).len(), 1);
    assert_eq!(pins(&state)[0].1.as_deref(), Some(PIN_SOURCE_AUTO));
    // A second account is added ahead in no particular way; A goes on hold.
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::OnHold),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    assert_eq!(
        account_of(launch_in(&state, &policy, &"3".repeat(64), Requester::Owner).await),
        id('b')
    );
    // The first thread keeps its pin and fails with the pinned account's
    // reason; it never falls through to another account.
    let error = launch_in(&state, &policy, &first, Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_on_hold");
    // Every connected account on hold: a clear refusal, never the developer profile.
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::OnHold),
            account('b', CLAUDE, Status::OnHold),
        ],
    )
    .await;
    let error = launch_in(&state, &policy, &"4".repeat(64), Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_accounts_auto_unavailable");
    assert_eq!(error["retryable"], false);
    // Revoking every account never switches billing: a new thread fails
    // clearly too.
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Revoked),
            account('b', CLAUDE, Status::Revoked),
        ],
    )
    .await;
    let error = launch_in(&state, &policy, &"5".repeat(64), Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_accounts_auto_unavailable");
    // A thread pinned before the revoke keeps its pin and fails: its billing
    // never switches mid-thread. Mutation: return the developer profile for
    // every disconnected launch → this thread launches.
    let error = launch_in(&state, &policy, &first, Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_revoked");
}

/// Every account at its usage limit refuses the launch with the earliest
/// reset, as a custom list does.
#[tokio::test]
async fn an_exhausted_automatic_list_refuses_with_the_reset() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let now = Timestamp::now().as_secs();
    crate::marks::claim(
        &sandbox_fake::client(&state),
        NS,
        owner().public_key(),
        &id('a'),
        crate::marks::Mark {
            limit: crate::marks::LimitKind::UsageLimit,
            until: now + 3600,
        },
        None,
        "pod-a",
        now,
    )
    .await
    .unwrap();
    let error = launch_in(&state, &Policy::on(), &"6".repeat(64), Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_accounts_exhausted");
    assert_eq!(error["resets_at"], now + 3600);
}

/// One owner's accounts, default, and settings never route another owner's
/// worker. Mutation: load the store or default for any key but the
/// registration's owner → the first owner's worker routes.
#[tokio::test]
async fn owners_are_isolated() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    // Another owner in the same namespace has a ready account and the
    // developer profile as their default.
    write_store(
        &state,
        &other_owner(),
        vec![account('z', CLAUDE, Status::Ready)],
    )
    .await;
    OwnerDefault::write(
        &sandbox_fake::client(&state),
        NS,
        other_owner().public_key(),
        "",
        Mode::Off,
    )
    .await
    .unwrap();
    let policy = Policy::on();
    assert!(
        launch_in(&state, &policy, &"7".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    // This owner connects an account: their worker routes to it alone,
    // whatever the other owner's default.
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    assert_eq!(
        account_of(launch_in(&state, &policy, &"8".repeat(64), Requester::Owner).await),
        id('a')
    );
}

/// A shared requester keeps the developer profile in a new thread, and is
/// refused in a thread pinned to the owner's subscription.
#[tokio::test]
async fn shared_requesters_never_use_an_automatic_subscription() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    assert!(
        launch_in(&state, &policy, &"9".repeat(64), Requester::Shared)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pins(&state).is_empty(), "a shared launch pinned an account");
    let root = "a".repeat(64);
    launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    let error = launch_in(&state, &policy, &root, Requester::Shared)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_owner_only");
}

/// The owner's default and each worker's setting. `off` keeps the developer
/// profile; a worker's `auto` wins over the owner's `off`; `default` follows
/// the owner again. Each write names its revision, and a retried write that
/// already holds succeeds.
#[tokio::test]
async fn owner_default_and_worker_overrides() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let root = || {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!(
            "{:064x}",
            0xb000 + N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    };
    let routes = |state| {
        let state: &sandbox_fake::Shared = state;
        let state = state.clone();
        let root = root();
        async move { launch_in(&state, &Policy::on(), &root, Requester::Owner).await }
    };
    // The owner turns their default off.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_default", "revision": "", "default": "off"}),
    )
    .await;
    assert_eq!(reply["default"], "off", "{reply}");
    let default_revision = reply["default_revision"].as_str().unwrap().to_owned();
    assert!(routes(&state).await.unwrap().is_none());
    // A retry of the same write with its old revision succeeds; a different
    // value at a stale revision conflicts.
    let retried = op(
        &state,
        &policy,
        json!({"action": "set_default", "revision": "", "default": "off"}),
    )
    .await;
    assert_eq!(retried["ok"], true, "{retried}");
    let stale = op(
        &state,
        &policy,
        json!({"action": "set_default", "revision": "", "default": "auto"}),
    )
    .await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    // This worker opts in itself.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "auto"}),
    )
    .await;
    assert_eq!(reply["worker"]["setting"], "auto", "{reply}");
    assert_eq!(reply["worker"]["uses"], "auto");
    assert!(routes(&state).await.unwrap().is_some());
    // And follows the owner's default again.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "default"}),
    )
    .await;
    assert_eq!(reply["worker"]["uses"], "developer", "{reply}");
    assert_eq!(reply["worker"]["reason"], "owner_off");
    assert_eq!(setting(&state), Some(Setting::Default));
    // The owner's default back on routes the worker.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_default", "revision": default_revision, "default": "auto"}),
    )
    .await;
    assert_eq!(reply["default"], "auto", "{reply}");
    assert!(routes(&state).await.unwrap().is_some());
    // The worker opts out.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["worker"]["reason"], "worker_off", "{reply}");
    assert!(routes(&state).await.unwrap().is_none());
}

/// A custom list wins over every setting and is kept by redeploys. Clearing
/// it, from any Setup, chooses the developer profile; `set_mode` replaces it
/// in one write. `off` travels in an annotation that an older manager keeps;
/// `auto` is a `v2` body field that an older manager refuses.
#[tokio::test]
async fn custom_lists_and_clears_keep_their_meaning() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    let policy = Policy::on();
    let assign = |routes: Value| {
        let state = state.clone();
        async move {
            let request = json!({"action": "assign", "agent": agent().public_key(),
                "relay": RELAY, "revision": revision(&state), "routes": routes});
            op(&state, &Policy::on(), request).await
        }
    };
    // The custom list names only B: it wins over the automatic A-first list.
    let reply = assign(json!([{"provider": CLAUDE, "account": id('b')}])).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(
        account_of(launch_in(&state, &policy, &"c".repeat(64), Requester::Owner).await),
        id('b')
    );
    // Clearing it, as an older Setup does, stores `off`.
    let reply = assign(json!([])).await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(body(&state)["version"], 1);
    assert!(
        body(&state).get("mode").is_none(),
        "a body field broke older managers"
    );
    assert_eq!(setting(&state), Some(Setting::Off));
    assert!(
        launch_in(&state, &policy, &"d".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    // An agent-signed redeploy keeps the setting.
    register(&state, launch("claude-agent-acp")).await;
    assert_eq!(setting(&state), Some(Setting::Off));
    // A custom list again, then `auto` replaces it in one write.
    assign(json!([{"provider": CLAUDE, "account": id('b')}])).await;
    assert_eq!(body(&state)["version"], 2);
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "auto"}),
    )
    .await;
    assert_eq!(reply["worker"]["setting"], "auto", "{reply}");
    assert_eq!(body(&state)["version"], 2);
    assert_eq!(body(&state)["automatic"], "auto");
    assert!(body(&state).get("routes").is_none());
    assert_eq!(
        registration_secret(&state).metadata.labels.unwrap()[crate::mobile_launch::LABEL],
        "v2"
    );
    assert!(!registration_secret(&state)
        .metadata
        .annotations
        .unwrap_or_default()
        .contains_key(MODE_ANNOTATION));
    let root = "e".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id(spread_pick(&root, &['a', 'b']))
    );
    // A stale revision conflicts unless the stored state already matches.
    let stale = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": "1", "mode": "off"}),
    )
    .await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    let retried = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": "1", "mode": "auto"}),
    )
    .await;
    assert_eq!(retried["ok"], true, "{retried}");
}

/// A worker whose custom list an older manager cleared has custom-list pins
/// and no setting. It keeps the developer profile and is flagged for review.
#[tokio::test]
async fn an_older_clear_is_flagged_and_keeps_the_developer_profile() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    // A custom list pins a thread without the automatic label.
    let reply = op(
        &state,
        &policy,
        json!({"action": "assign", "agent": agent().public_key(), "relay": RELAY,
            "revision": revision(&state), "routes": [{"provider": CLAUDE, "account": id('a')}]}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    launch_in(&state, &policy, &"f".repeat(64), Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&state)[0].1, None);
    // An older manager clears the list: version 1, no setting.
    older_clear(&state);
    assert!(
        launch_in(&state, &policy, &"0".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    let preview = op(
        &state,
        &policy,
        json!({"action": "routing", "relay": RELAY}),
    )
    .await;
    let row = &preview["workers"][0];
    assert_eq!(row["uses"], "developer", "{preview}");
    assert_eq!(row["reason"], "cleared_list");
    assert_eq!(row["review"], true);
    assert_eq!(row["setting"], "default");
    // The owner decides: `auto` routes it.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": row["revision"], "mode": "auto"}),
    )
    .await;
    assert_eq!(reply["worker"]["uses"], "auto", "{reply}");
}

/// The preview lists each worker with its accounts. While routing is off it
/// still reads, so an owner can recover a refused worker; other owner
/// writes are refused. Older managers refuse the action, and older clients
/// never see new fields in the replies they read.
#[tokio::test]
async fn the_preview_shows_every_worker() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    let preview = op(
        &state,
        &Policy::on(),
        json!({"action": "routing", "relay": RELAY}),
    )
    .await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["default"], "auto");
    assert_eq!(preview["default_revision"], "");
    let row = &preview["workers"][0];
    assert_eq!(row["agent"], agent().public_key().to_hex());
    assert_eq!(row["setting"], "default");
    assert_eq!(row["uses"], "auto");
    // Automatic launches select across providers, so the row names none.
    assert!(row.get("provider").is_none(), "{row}");
    assert_eq!(row["accounts"], json!([id('a'), id('b')]));
    assert_eq!(row["revision"], revision(&state));
    let off = op(
        &state,
        &Policy::default(),
        json!({"action": "routing", "relay": RELAY}),
    )
    .await;
    assert_eq!(off["ok"], true, "{off}");
    assert_eq!(off["workers"][0]["uses"], "developer");
    assert_eq!(off["workers"][0]["reason"], "routing_off");
    let refused = op(
        &state,
        &Policy::default(),
        json!({"action": "set_default", "revision": "", "default": "off"}),
    )
    .await;
    assert_eq!(refused["code"], "work_accounts_disabled");
    // The roster an older Setup reads keeps its shape.
    let roster = op(
        &state,
        &Policy::on(),
        json!({"action": "list", "relay": RELAY}),
    )
    .await;
    assert_eq!(
        roster["workers"][0]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["accounts", "agent", "name"]
    );
}

/// An agent-signed deploy of a worker without a custom list routes
/// automatically, even before its first registration exists, and keeps the
/// developer profile when the worker is set to `off`. Mutation: return
/// `Ok(None)` for every unrouted deploy → the first assertion fails.
#[tokio::test]
async fn agent_signed_deploys_route_automatically() {
    let state = fake();
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": launch("claude-agent-acp"),
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "1".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
        panic!()
    };
    let mut policy = Policy::on();
    let client = sandbox_fake::client(&state);
    // The Claude route is off on this manager: the automatic route fails
    // clearly instead of starting with the developer profile.
    let error = route_provider_deploy(&client, NS, &policy, owner().public_key(), &deploy)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_claude_disabled");
    assert_eq!(pins(&state)[0].0.account, id('a'));
    // A worker that responds to anyone keeps the developer profile.
    let mut shared = launch("claude-agent-acp");
    shared["respond_to"] = "anyone".into();
    let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": shared,
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "2".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(shared) = request else {
        panic!()
    };
    assert!(
        route_provider_deploy(&client, NS, &policy, owner().public_key(), &shared)
            .await
            .unwrap()
            .is_none()
    );
    // Off for this worker: the developer profile.
    register(&state, launch("claude-agent-acp")).await;
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    policy.private.clear();
    let fresh = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": launch("claude-agent-acp"),
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "3".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(fresh) = fresh else {
        panic!()
    };
    assert!(
        route_provider_deploy(&client, NS, &policy, owner().public_key(), &fresh)
            .await
            .unwrap()
            .is_none()
    );
}

/// Every owner start path reads the setting from the registration Secret:
/// a mention of a worker set to `off` launches with the developer profile.
#[tokio::test]
async fn owner_starts_read_the_workers_setting() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let event = mention();
    let start = Start::admit(
        json!({"agent_pubkey": agent().public_key(), "relay_url": RELAY, "trigger": event}),
        owner().public_key(),
        event.created_at.as_secs(),
    )
    .unwrap();
    let client = sandbox_fake::client(&state);
    // Automatic, with the Claude route off here: a clear refusal.
    let error = start
        .request(client.clone(), NS, &Policy::on())
        .await
        .err()
        .unwrap();
    assert_eq!(error["code"], "work_account_claude_disabled");
    let reply = op(
        &state,
        &Policy::on(),
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let launch = start.request(client, NS, &Policy::on()).await.ok().unwrap();
    assert!(launch.delivery.is_none());
}

/// Taylor's default, end to end: an existing agent registered before its
/// owner had any account, and an agent registered after, both route to every
/// ready account once the owner connects one, with no opt-in. An agent the
/// owner set to its developer profile stays there through account changes,
/// and so does every following agent when the owner's default is `off`.
#[tokio::test]
async fn untouched_agents_route_without_opt_in_and_explicit_settings_override() {
    let state = fake();
    let policy = Policy::on();
    // An existing agent, registered and launched before any account.
    register(&state, launch("claude-agent-acp")).await;
    assert!(
        launch_in(&state, &policy, &"1".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    // The owner connects two accounts. No setting is written anywhere.
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    assert_eq!(setting(&state), None);
    let root = "2".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id(spread_pick(&root, &['a', 'b']))
    );
    // A new agent registered after (a redeploy is the same write) routes too.
    register(&state, launch("claude-agent-acp")).await;
    let preview = op(
        &state,
        &policy,
        json!({"action": "routing", "relay": RELAY}),
    )
    .await;
    assert_eq!(preview["workers"][0]["setting"], "default", "{preview}");
    assert_eq!(preview["workers"][0]["uses"], "auto");
    assert_eq!(preview["workers"][0]["accounts"], json!([id('a'), id('b')]));
    // The owner sets this agent to its developer profile: an override that
    // holds while accounts change.
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["worker"]["uses"], "developer", "{reply}");
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
            account('c', CLAUDE, Status::Ready),
        ],
    )
    .await;
    register(&state, launch("claude-agent-acp")).await;
    assert!(
        launch_in(&state, &policy, &"3".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
}

/// Moving a worker from a custom list to "follow my default" is the
/// owner's choice, not an older clear: its custom-list pins do not hold it
/// on the developer profile. Mutation: check `cleared` for an explicit
/// `default` → this worker keeps the developer profile.
#[tokio::test]
async fn following_the_default_after_a_custom_list_is_not_an_older_clear() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    let policy = Policy::on();
    let reply = op(
        &state,
        &policy,
        json!({"action": "assign", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state),
        "routes": [{"provider": CLAUDE, "account": id('b')}]}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    launch_in(&state, &policy, &"4".repeat(64), Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&state)[0].1, None, "a custom-list pin");
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "default"}),
    )
    .await;
    assert_eq!(reply["worker"]["uses"], "auto", "{reply}");
    let root = "5".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id(spread_pick(&root, &['a', 'b']))
    );
}

/// An agent-signed deploy on another relay spelling honours the worker's
/// `off`. Mutation: read only the request's spelling → the deploy routes.
#[tokio::test]
async fn an_off_setting_on_any_relay_spelling_wins() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let mut other = launch("claude-agent-acp");
    other["relay_url"] = "wss://relay.example.invalid/buzz".into();
    let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": other,
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "6".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
        panic!()
    };
    assert!(route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &policy,
        owner().public_key(),
        &deploy
    )
    .await
    .unwrap()
    .is_none());
}

/// Set the stored worker's setting to `mode`.
async fn set_mode_to(state: &sandbox_fake::Shared, policy: &Policy, mode: &str) {
    let reply = op(
        state,
        policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(state), "mode": mode}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
}

/// An explicit `auto` is the owner's billing choice. Without a connected
/// account its launches fail clearly, never on the developer profile, while
/// a worker that follows the default keeps the developer profile until its
/// owner has connected an account once. Mutation: check `connected` before
/// the explicit setting → it launches.
#[tokio::test]
async fn an_explicit_auto_without_accounts_fails_instead_of_falling_back() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    let policy = Policy::on();
    for statuses in [vec![], vec![Status::Pending], vec![Status::Revoked]] {
        let accounts = statuses
            .iter()
            .map(|status| account('a', CLAUDE, *status))
            .collect();
        write_store(&state, &owner(), accounts).await;
        set_mode_to(&state, &policy, "default").await;
        let launched = launch_in(&state, &policy, &"1".repeat(64), Requester::Owner).await;
        if statuses == [Status::Revoked] {
            assert_eq!(
                launched.unwrap_err()["code"],
                "work_accounts_auto_unavailable"
            );
        } else {
            assert!(launched.unwrap().is_none(), "{statuses:?}");
        }
        set_mode_to(&state, &policy, "auto").await;
        let error = launch_in(&state, &policy, &"2".repeat(64), Requester::Owner)
            .await
            .unwrap_err();
        assert_eq!(
            error["code"], "work_accounts_auto_unavailable",
            "{statuses:?}"
        );
        let preview = op(
            &state,
            &policy,
            json!({"action": "routing", "relay": RELAY}),
        )
        .await;
        assert_eq!(preview["workers"][0]["uses"], "auto", "{preview}");
        assert_eq!(preview["workers"][0]["reason"], "no_ready_account");
    }
    assert!(pins(&state).is_empty());
}

/// Automatic routing covers channel threads. A direct-message session of a
/// worker that follows the default launches as before; an explicit `auto`
/// refuses it, as a custom list does. Mutation: refuse every unthreaded
/// automatic launch → the first DM launch fails.
#[tokio::test]
async fn direct_messages_keep_their_route_unless_the_worker_is_explicitly_auto() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let client = sandbox_fake::client(&state);
    let dm = json!({"dm_channel_id": CHANNEL});
    let saved_now = |state: &sandbox_fake::Shared| {
        let secret = registration_secret(state);
        let mut saved: Registration = serde_json::from_slice(
            &secret.data.as_ref().unwrap()[crate::mobile_launch::DATA_KEY].0,
        )
        .unwrap();
        saved.mode = setting_of(&secret, &saved).unwrap();
        saved
    };
    let worker = saved_now(&state);
    assert!(
        resolve(&client, NS, &policy, &worker, &dm, Requester::Owner, None)
            .await
            .unwrap()
            .is_none()
    );
    set_mode_to(&state, &policy, "auto").await;
    let worker = saved_now(&state);
    let error = resolve(&client, NS, &policy, &worker, &dm, Requester::Owner, None)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_needs_thread");
    assert!(pins(&state).is_empty());
}

/// A Sandbox session of `root` for the test agent, ended or live, on the
/// developer profile. It has no Pod: a Sandbox is the session before its
/// Pod appears.
fn session(state: &sandbox_fake::Shared, root: &str, ended: bool) {
    session_on(state, root, ended, None);
}

/// [`session`] on the Claude account `account`, as its Pod template's
/// admission label says.
fn session_on(state: &sandbox_fake::Shared, root: &str, ended: bool, account: Option<char>) {
    use buzz_backend_kubernetes::lifecycle;
    let mut annotations = json!({
        lifecycle::ANNOTATION_PUBKEY_FULL: agent().public_key().to_hex(),
        lifecycle::CHANNEL: CHANNEL,
        lifecycle::THREAD: root});
    if ended {
        annotations[lifecycle::LIFECYCLE] = lifecycle::LIFECYCLE_ENDED.into();
    }
    let name = format!("buzz-agent-{}", &root[..12]);
    let labels = match account {
        Some(c) => json!({buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL:
            crate::routing::claude_key(&id(c)).unwrap()}),
        None => json!({}),
    };
    state.lock().unwrap().sandboxes.insert(
        name.clone(),
        json!({"apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
            "metadata": {"name": name, "namespace": NS,
                "labels": {"sandbox.voltage.cloud/agent-pubkey": &agent().public_key().to_hex()[..32]},
                "annotations": annotations},
            "spec": {"operatingMode": "Running", "podTemplate": {"metadata": {"labels": labels}}}}),
    );
}

/// What an older manager's clear leaves: the body at version 1 without a
/// list or setting, labelled `v1`, with no `off` annotation.
fn older_clear(state: &sandbox_fake::Shared) {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let mut state = state.lock().unwrap();
    let secret = state.secrets.get_mut(&name).unwrap();
    let mut body: Value = serde_json::from_slice(
        &serde_json::from_value::<ByteString>(
            secret["data"][crate::mobile_launch::DATA_KEY].clone(),
        )
        .unwrap()
        .0,
    )
    .unwrap();
    body["version"] = 1.into();
    for field in ["routes", "policy", "automatic"] {
        body.as_object_mut().unwrap().remove(field);
    }
    secret["data"][crate::mobile_launch::DATA_KEY] =
        serde_json::to_value(ByteString(serde_json::to_vec(&body).unwrap())).unwrap();
    secret["metadata"]["labels"][crate::mobile_launch::LABEL] = "v1".into();
    if let Some(annotations) = secret["metadata"]["annotations"].as_object_mut() {
        annotations.remove(MODE_ANNOTATION);
    }
}

/// Turning a worker or the owner's default to the developer profile keeps
/// a live session on its automatic pin, so its redeploy is not refused; the
/// thread's next session uses the developer profile. Mutation: ignore the
/// pin when the owner chose the developer profile → the live launch is
/// unrouted.
#[tokio::test]
async fn an_off_setting_lets_a_live_pinned_session_finish() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let root = "a".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('a')
    );
    for (mode, default) in [("off", "auto"), ("default", "off")] {
        set_mode_to(&state, &policy, mode).await;
        let current = op(
            &state,
            &policy,
            json!({"action": "routing", "relay": RELAY}),
        )
        .await;
        let reply = op(
            &state,
            &policy,
            json!({"action": "set_default", "revision": current["default_revision"],
                "default": default}),
        )
        .await;
        assert_eq!(reply["ok"], true, "{reply}");
        session_on(&state, &root, false, Some('a'));
        assert_eq!(
            account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
            id('a'),
            "{mode}/{default}"
        );
        // A shared requester is still refused on the owner's subscription.
        let error = launch_in(&state, &policy, &root, Requester::Shared)
            .await
            .unwrap_err();
        assert_eq!(error["code"], "work_account_owner_only");
        session_on(&state, &root, true, Some('a'));
        assert!(
            launch_in(&state, &policy, &root, Requester::Owner)
                .await
                .unwrap()
                .is_none(),
            "{mode}/{default}"
        );
    }
}

/// Save a registration of the test worker on another relay spelling whose
/// setting annotation is `value`.
async fn other_spelling(state: &sandbox_fake::Shared, value: &str) {
    let mut other = launch("claude-agent-acp");
    other["relay_url"] = "wss://relay.example.invalid/buzz".into();
    let alternate = Registration::new(owner().public_key(), agent().public_key(), other).unwrap();
    alternate
        .save(sandbox_fake::client(state), NS)
        .await
        .unwrap();
    let name = Registration::name(owner().public_key(), agent().public_key(), &alternate.relay);
    let mut state = state.lock().unwrap();
    let secret = state.secrets.get_mut(&name).unwrap();
    if secret["metadata"]["annotations"].is_null() {
        secret["metadata"]["annotations"] = json!({});
    }
    secret["metadata"]["annotations"][MODE_ANNOTATION] = value.into();
}

/// A direct-message launch of a worker that follows the default reads no
/// routing state, so a failed read cannot refuse it; `set_mode` reports a
/// committed write even when its preview cannot be read. Mutation: read
/// routing state before the scope check → the DM launch fails.
#[tokio::test]
async fn unreadable_routing_state_neither_blocks_dms_nor_hides_a_saved_setting() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    // A setting this manager does not know fails every routing read closed.
    other_spelling(&state, "newer").await;
    let client = sandbox_fake::client(&state);
    let worker = saved("claude-agent-acp");
    assert!(resolve(
        &client,
        NS,
        &policy,
        &worker,
        &json!({"dm_channel_id": CHANNEL}),
        Requester::Owner,
        None
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(
        launch_in(&state, &policy, &"b".repeat(64), Requester::Owner)
            .await
            .unwrap_err()["code"],
        "work_account_store_failed"
    );
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "auto"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["worker"]["setting"], "auto");
    assert_eq!(reply["worker"]["uses"], "unknown");
    assert_eq!(reply["worker"]["reason"], "preview_unavailable");
    assert_eq!(setting(&state), Some(Setting::Auto));
}

/// A thread whose live session started on the developer profile keeps it,
/// so its redeploy reuses the session instead of being refused for a
/// changed launch, and no pin claims a subscription it does not use. Once
/// the session ends, the thread routes. Mutation: drop the live-session
/// check → the first launch pins account A.
#[tokio::test]
async fn a_live_developer_session_keeps_its_route_until_it_ends() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let root = "7".repeat(64);
    session(&state, &root, false);
    assert!(launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .is_none());
    assert!(pins(&state).is_empty());
    // Another thread of the same worker routes.
    assert_eq!(
        account_of(launch_in(&state, &policy, &"8".repeat(64), Requester::Owner).await),
        id('a')
    );
    session(&state, &root, true);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('a')
    );
}

/// An `off` on one relay spelling also keeps a saved launch and the preview
/// of the worker's other spellings on the developer profile. Mutation:
/// read only the launch's own registration → the launch routes.
#[tokio::test]
async fn an_off_on_another_spelling_keeps_saved_launches_off() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    other_spelling(&state, "off").await;
    assert!(
        launch_in(&state, &policy, &"9".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    let preview = op(
        &state,
        &policy,
        json!({"action": "routing", "relay": RELAY}),
    )
    .await;
    assert_eq!(preview["workers"][0]["uses"], "developer", "{preview}");
    assert_eq!(preview["workers"][0]["reason"], "worker_off");
    assert!(pins(&state).is_empty());
}

/// The older-clear check asks the apiserver for one pin without the
/// automatic label, so any number of automatic pins cannot hide a custom
/// one. Mutation: select every pin of the worker → automatic pins count.
#[tokio::test]
async fn the_older_clear_check_selects_only_custom_pins() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    for n in 0..3 {
        launch_in(&state, &policy, &format!("{n:064}"), Requester::Owner)
            .await
            .unwrap()
            .unwrap();
    }
    let worker = saved("claude-agent-acp");
    assert!(!cleared(&sandbox_fake::client(&state), NS, &worker)
        .await
        .unwrap());
    {
        let mut state = state.lock().unwrap();
        let pin = state
            .secrets
            .values_mut()
            .filter(|secret| secret["metadata"]["labels"][PIN_LABEL] == "v1")
            .last()
            .unwrap();
        pin["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove(PIN_SOURCE_LABEL);
    }
    assert!(cleared(&sandbox_fake::client(&state), NS, &worker)
        .await
        .unwrap());
}

/// The registration of the deployed manager 446c61c5, which refuses unknown
/// body fields.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "only parsing matters")]
struct Older {
    version: u32,
    owner: PublicKey,
    agent: PublicKey,
    relay: String,
    payload: Value,
    #[serde(default)]
    routes: Vec<Entry>,
    #[serde(default)]
    policy: Value,
}

/// A worker's first automatic launch binds it: its setting moves into a
/// `v2` body that the deployed manager (446c61c5) cannot read, so after a
/// rollback it refuses the worker instead of launching it on the developer
/// profile. A redeploy keeps the binding; choosing the developer profile
/// releases it into a `v1` body that 446c61c5 reads. Mutation: skip
/// `fence` → the body stays readable by 446c61c5.
#[tokio::test]
async fn the_first_automatic_launch_fences_older_managers_out() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    assert!(serde_json::from_value::<Older>(body(&state)).is_ok());
    launch_in(&state, &policy, &"1".repeat(64), Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(setting(&state), Some(Setting::Default));
    assert_eq!(body(&state)["version"], 2);
    assert_eq!(
        registration_secret(&state).metadata.labels.unwrap()[crate::mobile_launch::LABEL],
        "v2"
    );
    assert!(serde_json::from_value::<Older>(body(&state)).is_err());
    // An agent-signed redeploy keeps the binding.
    register(&state, launch("claude-agent-acp")).await;
    assert_eq!(setting(&state), Some(Setting::Default));
    assert!(serde_json::from_value::<Older>(body(&state)).is_err());
    // Choosing the developer profile releases it.
    set_mode_to(&state, &policy, "off").await;
    assert_eq!(setting(&state), Some(Setting::Off));
    assert!(serde_json::from_value::<Older>(body(&state)).is_ok());
    assert_eq!(
        registration_secret(&state).metadata.labels.unwrap()[crate::mobile_launch::LABEL],
        "v1"
    );
    // A worker never routed is not bound: its owner never connected one.
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    assert!(
        launch_in(&state, &policy, &"2".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(setting(&state), None);
}

/// The operator switch never silently changes the billing of a worker that
/// routed automatically: its launches are refused, a live pinned session
/// of a worker set to `off` is refused rather than delivered, and the owner
/// recovers by choosing the developer profile, which the switch allows. A
/// worker never routed keeps the developer profile. Mutation: let the
/// switch return bound workers to the developer profile → the first
/// refusal launches.
#[tokio::test]
async fn the_kill_switch_refuses_routed_workers_and_allows_recovery() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let root = "3".repeat(64);
    launch_in(&state, &Policy::on(), &root, Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    let off = Policy::default();
    for thread in [root.clone(), "4".repeat(64)] {
        let error = launch_in(&state, &off, &thread, Requester::Owner)
            .await
            .unwrap_err();
        assert_eq!(error["code"], "work_account_routing_disabled");
    }
    let preview = op(&state, &off, json!({"action": "routing", "relay": RELAY})).await;
    assert_eq!(
        preview["workers"][0]["reason"], "routing_disabled",
        "{preview}"
    );
    // The owner sets it to `off` while its pinned session still runs.
    session_on(&state, &root, false, Some('a'));
    set_mode_to(&state, &off, "off").await;
    let error = launch_in(&state, &off, &root, Requester::Owner)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_routing_disabled");
    // Once that session ends, the worker uses the developer profile.
    session_on(&state, &root, true, Some('a'));
    assert!(launch_in(&state, &off, &root, Requester::Owner)
        .await
        .unwrap()
        .is_none());
    let refused = op(
        &state,
        &off,
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "auto"}),
    )
    .await;
    assert_eq!(refused["code"], "work_accounts_disabled");
    // A worker that never routed keeps the developer profile.
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    assert!(launch_in(&state, &off, &"5".repeat(64), Requester::Owner)
        .await
        .unwrap()
        .is_none());
}

/// After the owner chooses the developer profile and the pinned session
/// ends, a new session runs on the developer profile. Its redeploy must not
/// reapply the old pin, which would be refused for a changed launch; only a
/// live session on the pinned account keeps it. Mutation: keep the pin for
/// any live session → the redeploy launches on account A.
#[tokio::test]
async fn a_new_developer_session_never_reapplies_an_old_pin() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    let policy = Policy::on();
    let root = "6".repeat(64);
    let pinned = spread_pick(&root, &['a', 'b']);
    let other = if pinned == 'a' { 'b' } else { 'a' };
    launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .unwrap();
    set_mode_to(&state, &policy, "off").await;
    for live in [None, Some(other)] {
        session_on(&state, &root, false, live);
        assert!(
            launch_in(&state, &policy, &root, Requester::Owner)
                .await
                .unwrap()
                .is_none(),
            "{live:?}"
        );
    }
    // Back on automatic routing, the developer session keeps its route
    // until it ends instead of being refused for a changed launch.
    set_mode_to(&state, &policy, "auto").await;
    session(&state, &root, false);
    assert!(launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .is_none());
    session(&state, &root, true);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id(pinned)
    );
}

/// Registration lists are read page by page, so a namespace with more
/// registrations than one page neither refuses an agent-signed deploy (a
/// DM included) nor hides an `off` on another relay spelling. Mutation:
/// fail on a continue token → the deploy is refused.
#[tokio::test]
async fn registration_lists_read_every_page() {
    let state = fake();
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let client = sandbox_fake::client(&state);
    // Other owners' routed and unrouted registrations fill several pages.
    for n in 0..(2 * crate::routing::MAX_ROUTED_LIST as usize + 3) {
        let other = Keys::parse(&format!("{:064x}", n + 1000)).unwrap();
        let mut payload = launch_for(&other, "claude-agent-acp", json!({}));
        payload["private_key_nsec"] = other.secret_key().to_bech32().unwrap().into();
        let mut saved = Registration::new(other.public_key(), other.public_key(), payload).unwrap();
        if n % 2 == 0 {
            saved.set_setting(Some(Setting::Auto));
        }
        let name = Registration::name(saved.owner, saved.agent, &saved.relay);
        let secret = json!({"apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": name, "namespace": NS, "resourceVersion": "1",
                "labels": {crate::mobile_launch::LABEL:
                    crate::mobile_launch::label_value(saved.version)}},
            "data": {crate::mobile_launch::DATA_KEY:
                ByteString(serde_json::to_vec(&saved).unwrap())}});
        state.lock().unwrap().secrets.insert(name, secret);
    }
    let deploy = |sandbox: Value| {
        let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
            "agent": launch("claude-agent-acp"), "provider_config": {"sandbox": sandbox}}))
        .unwrap();
        let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
            panic!()
        };
        deploy
    };
    let dm = deploy(json!({"dm_channel_id": CHANNEL}));
    assert!(
        route_provider_deploy(&client, NS, &policy, owner().public_key(), &dm)
            .await
            .unwrap()
            .is_none()
    );
    // A thread routes past every page to delivery, which this policy's
    // missing Claude route refuses.
    let thread = deploy(json!({"channel_id": CHANNEL, "thread_root": "7".repeat(64)}));
    assert_eq!(
        route_provider_deploy(&client, NS, &policy, owner().public_key(), &thread)
            .await
            .unwrap_err()["code"],
        "work_account_claude_disabled"
    );
    // An `off` on another spelling, past the first page, still wins.
    other_spelling(&state, "off").await;
    let thread = deploy(json!({"channel_id": CHANNEL, "thread_root": "8".repeat(64)}));
    assert!(
        route_provider_deploy(&client, NS, &policy, owner().public_key(), &thread)
            .await
            .unwrap()
            .is_none()
    );
}

/// `set_mode` writes before it reads anything else, so an unreadable
/// account store neither blocks nor hides the saved setting. Mutation:
/// load the store before the write → the reply is a failure.
#[tokio::test]
async fn set_mode_saves_even_when_the_store_is_unreadable() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let name = crate::work_accounts::store_name(owner().public_key());
    state.lock().unwrap().secrets.get_mut(&name).unwrap()["data"] =
        json!({"accounts.json": ByteString(b"not json".to_vec())});
    let reply = op(
        &state,
        &Policy::on(),
        json!({"action": "set_mode", "agent": agent().public_key(),
        "relay": RELAY, "revision": revision(&state), "mode": "off"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["worker"]["uses"], "unknown");
    assert_eq!(setting(&state), Some(Setting::Off));
}

/// A launch planned before the owner changed the worker never pins from its
/// stale plan: the fence finds the new setting and refuses, retryably.
/// Mutation: let the fence accept any stored setting → the stale plan pins.
#[tokio::test]
async fn a_stale_plan_never_pins_after_the_owner_changes_the_worker() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let planned = saved("claude-agent-acp");
    set_mode_to(&state, &Policy::on(), "off").await;
    let error = fence(&sandbox_fake::client(&state), NS, &planned)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_store_failed");
    assert_eq!(error["retryable"], true);
    assert_eq!(setting(&state), Some(Setting::Off));
    // A plan that matches the stored setting binds or keeps it.
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    fence(&sandbox_fake::client(&state), NS, &planned)
        .await
        .unwrap();
    assert_eq!(setting(&state), Some(Setting::Default));
    fence(&sandbox_fake::client(&state), NS, &planned)
        .await
        .unwrap();
}

/// A live session on a custom list's pin keeps it after the owner switches
/// the worker to automatic routing and then to the developer profile, so
/// its redeploy is not refused. Mutation: honour only automatic pins for a
/// live session → the redeploy is unrouted.
#[tokio::test]
async fn a_live_custom_pin_survives_a_switch_to_the_developer_profile() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(
        &state,
        &owner(),
        vec![
            account('a', CLAUDE, Status::Ready),
            account('b', CLAUDE, Status::Ready),
        ],
    )
    .await;
    let policy = Policy::on();
    let reply = op(
        &state,
        &policy,
        json!({"action": "assign", "agent": agent().public_key(), "relay": RELAY,
            "revision": revision(&state), "routes": [{"provider": CLAUDE, "account": id('b')}]}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let root = "9".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('b')
    );
    set_mode_to(&state, &policy, "auto").await;
    set_mode_to(&state, &policy, "off").await;
    session_on(&state, &root, false, Some('b'));
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('b')
    );
    session_on(&state, &root, true, Some('b'));
    assert!(launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .is_none());
    // Once the session ended, an unreadable account store does not block
    // the developer profile. Mutation: load the store before the live check
    // in `unrouted` → the launch fails with the store refusal.
    let store = crate::work_accounts::store_name(owner().public_key());
    state.lock().unwrap().secrets.get_mut(&store).unwrap()["data"] = json!({});
    assert!(launch_in(&state, &policy, &root, Requester::Owner)
        .await
        .unwrap()
        .is_none());
}

/// A first deploy's binding survives a concurrent unbound first save of the
/// same worker that wins the create. Mutation: return after `save` in
/// `bind_new` → the registration stays unbound.
#[tokio::test]
async fn a_first_deploy_binding_survives_a_concurrent_unbound_save() {
    let state = fake();
    let worker = saved("claude-agent-acp");
    let name = Registration::name(worker.owner, worker.agent, &worker.relay);
    let unbound = json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": NS, "resourceVersion": "1",
            "labels": {crate::mobile_launch::LABEL: "v1"}},
        "data": {crate::mobile_launch::DATA_KEY:
            ByteString(serde_json::to_vec(&worker).unwrap())}});
    state.lock().unwrap().before_secret_create = Some(Box::new(move |state| {
        state.secrets.insert(name, unbound);
    }));
    bind_new(&sandbox_fake::client(&state), NS, &worker)
        .await
        .unwrap();
    assert_eq!(setting(&state), Some(Setting::Default));
    assert_eq!(body(&state)["version"], 2);
}

/// A retry in a thread that already has an automatic pin binds a worker
/// whose registration is unbound: the first launch's binding failed after
/// the pin, or a concurrent unrouted deploy replaced the registration since.
/// Mutation: drop the fence for a pinned thread → the retry launches on the
/// account with an unbound registration.
#[tokio::test]
async fn a_pinned_retry_binds_an_unbound_registration() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let root = "c".repeat(64);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('a')
    );
    let worker = saved("claude-agent-acp");
    let name = Registration::name(worker.owner, worker.agent, &worker.relay);
    state.lock().unwrap().secrets.insert(
        name.clone(),
        json!({"apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": name, "namespace": NS, "resourceVersion": "9",
                "labels": {crate::mobile_launch::LABEL: "v1"}},
            "data": {crate::mobile_launch::DATA_KEY:
                ByteString(serde_json::to_vec(&worker).unwrap())}}),
    );
    assert_eq!(setting(&state), None);
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('a')
    );
    assert_eq!(setting(&state), Some(Setting::Default));
    assert_eq!(body(&state)["version"], 2);
}

/// A worker that follows an owner default of `off` uses the developer
/// profile without reading the account store, so an unreadable store never
/// blocks it. Mutation: load the store before the `off` checks in
/// `effective` → the launch fails with `work_account_store_failed`.
#[tokio::test]
async fn an_owner_default_off_reads_no_account_store() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let reply = op(
        &state,
        &policy,
        json!({"action": "set_default", "revision": "", "default": "off"}),
    )
    .await;
    assert_eq!(reply["default"], "off", "{reply}");
    let store = crate::work_accounts::store_name(owner().public_key());
    state.lock().unwrap().secrets.get_mut(&store).unwrap()["data"] = json!({});
    assert!(
        launch_in(&state, &policy, &"d".repeat(64), Requester::Owner)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pins(&state).is_empty());
}

/// A first deploy's binding only creates: a registration that a concurrent
/// deploy created first keeps its snapshot and the owner's `off` saved since,
/// and the stale deploy is refused as retryable. Mutation: bind with the
/// replacing `save` → the stale snapshot overwrites the winner's.
#[tokio::test]
async fn a_first_deploy_never_overwrites_a_concurrently_created_registration() {
    let state = fake();
    let worker = saved("claude-agent-acp");
    let name = Registration::name(worker.owner, worker.agent, &worker.relay);
    let winner = saved("agy");
    let created = json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": NS, "resourceVersion": "1",
            "labels": {crate::mobile_launch::LABEL: "v1"},
            "annotations": {MODE_ANNOTATION: "off"}},
        "data": {crate::mobile_launch::DATA_KEY:
            ByteString(serde_json::to_vec(&winner).unwrap())}});
    state.lock().unwrap().before_secret_create = Some(Box::new(move |state| {
        state.secrets.insert(name, created);
    }));
    let error = bind_new(&sandbox_fake::client(&state), NS, &worker)
        .await
        .unwrap_err();
    assert_eq!(error["retryable"], true);
    assert_eq!(setting(&state), Some(Setting::Off));
    assert_eq!(body(&state)["payload"]["launch"]["command"], "agy");
}

/// A first deploy whose descriptor names another launch owner writes
/// nothing: its owner could neither start nor manage that registration.
/// Mutation: drop the owner check → a `v2` registration is saved.
#[tokio::test]
async fn a_first_deploy_for_another_launch_owner_writes_nothing() {
    let state = fake();
    let worker = Registration::new(
        owner().public_key(),
        agent().public_key(),
        launch_for(&other_owner(), "claude-agent-acp", json!({})),
    )
    .unwrap();
    let error = bind_new(&sandbox_fake::client(&state), NS, &worker)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "launch_owner_mismatch");
    assert_eq!(error["retryable"], false);
    assert!(state.lock().unwrap().secrets.is_empty());
}

/// A usage-limit continuation in a pinned thread of an unbound worker
/// carries the revision of the binding that resolving it writes, so its
/// recovery is not refused as an owner edit. A write by anyone else is
/// never adopted. Mutations: keep the revision read before resolving → it
/// is older than the stored one; adopt the stored revision when the body
/// matches → the other write is adopted.
#[tokio::test]
async fn a_continuation_carries_its_own_binding_revision() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let event = mention();
    let root = event.id.to_hex();
    assert_eq!(
        account_of(launch_in(&state, &policy, &root, Requester::Owner).await),
        id('a')
    );
    let worker = saved("claude-agent-acp");
    let name = Registration::name(worker.owner, worker.agent, &worker.relay);
    let unbound = json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": NS, "resourceVersion": "9",
            "labels": {crate::mobile_launch::LABEL: "v1"}},
        "data": {crate::mobile_launch::DATA_KEY:
            ByteString(serde_json::to_vec(&worker).unwrap())}});
    state
        .lock()
        .unwrap()
        .secrets
        .insert(name.clone(), unbound.clone());
    let start = crate::mobile_launch::Start::admit(
        json!({"agent_pubkey": agent().public_key(), "relay_url": RELAY, "trigger": event}),
        owner().public_key(),
        event.created_at.as_secs(),
    )
    .unwrap();
    let continuation = start
        .pin(sandbox_fake::client(&state), NS, &policy)
        .await
        .unwrap()
        .expect("a pinned thread");
    assert_eq!(setting(&state), Some(Setting::Default));
    assert_ne!(revision(&state), "9");
    assert_eq!(continuation.revision(), revision(&state));
    // A write by anyone else before the binding is not adopted: the
    // continuation keeps the revision it read, so recovery refuses.
    state
        .lock()
        .unwrap()
        .secrets
        .insert(name.clone(), unbound.clone());
    let touched = name.clone();
    state.lock().unwrap().before_secret_update = Some(Box::new(move |state| {
        state.secrets.get_mut(&touched).unwrap()["metadata"]["resourceVersion"] = "10".into();
    }));
    let continuation = start
        .pin(sandbox_fake::client(&state), NS, &policy)
        .await
        .unwrap()
        .expect("a pinned thread");
    assert_eq!(setting(&state), Some(Setting::Default));
    assert_eq!(continuation.revision(), "9");
}

/// A deploy routed by a custom list re-reads its registration after the
/// namespace scan, so a list cleared since the scan never pins. Mutation:
/// drop the re-read → the stale list pins account A.
#[tokio::test]
async fn a_deploy_never_routes_from_a_list_changed_since_the_scan() {
    let state = fake();
    register(&state, launch("claude-agent-acp")).await;
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let policy = Policy::on();
    let reply = op(
        &state,
        &policy,
        json!({"action": "assign", "agent": agent().public_key(), "relay": RELAY,
            "revision": revision(&state), "routes": [{"provider": CLAUDE, "account": id('a')}]}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    state.lock().unwrap().after_secret_list = Some(Box::new(move |state| {
        state.secrets.get_mut(&name).unwrap()["metadata"]["resourceVersion"] = "999".into();
    }));
    let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": launch("claude-agent-acp"),
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "4".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
        panic!()
    };
    let error = route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &policy,
        owner().public_key(),
        &deploy,
    )
    .await
    .unwrap_err();
    assert_eq!(error["code"], "work_account_store_failed");
    assert_eq!(error["retryable"], true);
    assert!(pins(&state).is_empty());
}

/// An agent-signed deploy whose descriptor names another launch owner is
/// refused before routing, so it pins no account that a later valid deploy
/// of the thread would inherit. Mutation: check the owner only in
/// `bind_new` → the refused deploy pins account A.
#[tokio::test]
async fn a_deploy_for_another_launch_owner_pins_nothing() {
    let state = fake();
    write_store(&state, &owner(), vec![account('a', CLAUDE, Status::Ready)]).await;
    let request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": launch_for(&other_owner(), "claude-agent-acp", json!({})),
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "5".repeat(64)}}}))
    .unwrap();
    let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
        panic!()
    };
    let error = route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &Policy::on(),
        owner().public_key(),
        &deploy,
    )
    .await
    .unwrap_err();
    assert_eq!(error["code"], "launch_owner_mismatch");
    assert!(pins(&state).is_empty());
}

#[tokio::test]
async fn legacy_codex_rows_do_not_change_billing_but_revoked_worker_enrollment_stops_it() {
    let state = fake();
    let worker = saved("codex-acp");
    let mut pending = account('a', CODEX, Status::Pending);
    pending.token = Some(serde_json::from_value(json!("at-assistant")).unwrap());
    let mut revoked = account('b', CODEX, Status::Revoked);
    write_store(&state, &owner(), vec![pending.clone(), revoked.clone()]).await;
    assert_eq!(
        plan_of(&state, &Policy::on(), &worker).await,
        Plan::Developer(Why::NoAccounts)
    );
    revoked.codex_worker = Some(crate::work_accounts::CodexWorker::Revoked);
    write_store(&state, &owner(), vec![pending, revoked]).await;
    assert_eq!(plan_of(&state, &Policy::on(), &worker).await, auto(&[]));
}

#[tokio::test]
async fn auto_routing_filters_public_only_grok_from_private_workers_and_reports_tier_denial() {
    use crate::work_accounts::GrokLogin;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use buzz_session_control::work_accounts::DataTier;

    let state = fake();
    let mut grok = account('g', "grok", Status::Ready);
    grok.grok_login = Some(GrokLogin::new(
        STANDARD.encode(r#"{"access_token":"grok-auto-token"}"#),
    ));
    let codex = account('c', CODEX, Status::Ready);
    write_store(&state, &owner(), vec![grok.clone(), codex.clone()]).await;

    // Default (private) worker excludes default-public Grok and keeps Codex.
    let private_worker = saved("codex-acp");
    assert_eq!(
        plan_of(&state, &Policy::on(), &private_worker).await,
        auto(&['c'])
    );

    // Public worker includes both Grok and Codex.
    let mut public_worker = saved("codex-acp");
    public_worker.data_tier = Some(DataTier::Public);
    assert_eq!(
        plan_of(&state, &Policy::on(), &public_worker).await,
        auto(&['g', 'c'])
    );

    // Explicit `auto` on a confidential worker with only private/public accounts
    // returns empty pool with tier_blocked = true and preview reason `data_tier_denied`.
    let mut conf_worker = saved("codex-acp");
    conf_worker.set_setting(Some(Setting::Auto));
    conf_worker.data_tier = Some(DataTier::Confidential);
    let conf_plan = plan_of(&state, &Policy::on(), &conf_worker).await;
    assert_eq!(
        conf_plan,
        Plan::Auto {
            pool: Pool::default(),
            tier_blocked: true,
        }
    );
    let preview = row(&conf_worker, Some("5"), &conf_plan);
    assert_eq!(preview["reason"], "data_tier_denied");
    assert_eq!(preview["data_tier"], "confidential");

    // Unbound `default` worker (mode: None, cross_provider: false) with data_tier = Confidential
    // and Private Codex connected MUST fail closed (Plan::Auto { empty, tier_blocked: true }),
    // never failing open to Developer(Why::NoAccounts).
    let mut unbound_conf = saved("codex-acp");
    unbound_conf.data_tier = Some(DataTier::Confidential);
    let unbound_conf_plan = plan_of(&state, &Policy::on(), &unbound_conf).await;
    assert_eq!(
        unbound_conf_plan,
        Plan::Auto {
            pool: Pool::default(),
            tier_blocked: true,
        }
    );
    assert_eq!(
        row(&unbound_conf, Some("6"), &unbound_conf_plan)["reason"],
        "data_tier_denied"
    );

    // Owner with ONLY a Public Grok account and an unbound Private worker also fails closed
    // (Plan::Auto { empty, tier_blocked: true }) rather than failing open to developer profile.
    write_store(&state, &owner(), vec![grok.clone()]).await;
    let only_grok_plan = plan_of(&state, &Policy::on(), &private_worker).await;
    assert_eq!(
        only_grok_plan,
        Plan::Auto {
            pool: Pool::default(),
            tier_blocked: true,
        }
    );

    // fence() fails closed if the live registration's effective_data_tier changed after planning.
    let client = sandbox_fake::client(&state);
    let mut reg_public = saved("codex-acp");
    reg_public.data_tier = Some(DataTier::Public);
    reg_public.save(client.clone(), NS).await.unwrap();
    // Owner raises the live registration to Private while a launch planned against Public is in flight.
    let read_reply = crate::work_accounts::Request::Read {
        agent: agent().public_key(),
        relay: RELAY.into(),
    }
    .run(client.clone(), NS, owner().public_key(), true)
    .await;
    let rev = read_reply["revision"].as_str().unwrap().to_owned();
    let raise_reply = crate::work_accounts::Request::SetDataTier {
        agent: agent().public_key(),
        relay: RELAY.into(),
        revision: rev,
        data_tier: Some(DataTier::Private),
    }
    .run(client.clone(), NS, owner().public_key(), true)
    .await;
    assert_eq!(raise_reply["ok"], true, "{raise_reply}");
    let fence_err = fence(&client, NS, &reg_public).await.unwrap_err();
    assert_eq!(fence_err["code"], "work_account_store_failed");
}
