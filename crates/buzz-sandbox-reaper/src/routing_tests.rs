use super::*;
use crate::mobile_launch::Start;
use crate::work_accounts::{Request as Op, Stored};
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::{Pool, PoolEntry, Selector};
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
fn agent() -> Keys {
    Keys::parse(&"22".repeat(32)).unwrap()
}
fn id(c: char) -> String {
    format!("wa_{}", c.to_string().repeat(26))
}
fn account(c: char, provider: &str, status: Status, org: Option<&str>) -> Stored {
    Stored {
        id: id(c),
        provider: provider.into(),
        alias: format!("Account {c}"),
        org: org.map(str::to_owned),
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
fn route(c: char, provider: &str) -> Route {
    Route {
        provider: provider.into(),
        account: id(c),
        model: None,
    }
}
fn entry(c: char, provider: &str) -> Entry {
    route(c, provider).into()
}
fn policy() -> Policy {
    Policy::on()
}
/// No pool, no fallback, and every provider compatible: a plain list.
fn no_pool() -> Pooling<'static> {
    static EMPTY: Pool = Pool { tiers: Vec::new() };
    Pooling {
        pool: &EMPTY,
        fallback: Fallback::None,
        compatible: &Provider::ALL,
        spread: 0,
        data_tier: DataTier::Private,
    }
}
fn store(accounts: Vec<Stored>) -> Store {
    Store {
        accounts,
        pool: Pool::default(),
        model_policy: None,
        revision: "1".into(),
    }
}
fn launch() -> Value {
    json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "auth_tag": buzz_sdk::nip_oa::compute_auth_tag(&owner(), &agent().public_key(), "").unwrap(),
        "launch": {"command": "codex-acp", "args": [], "env": {},
            "policy_env": {"BUZZ_ACP_SESSION_POLICY":"thread"}, "owner_pubkey": owner().public_key()}})
}
fn mention(tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(9), "@agent go")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .tags(tags)
        .custom_created_at(Timestamp::from(1_800_000_000))
        .sign_with_keys(&owner())
        .unwrap()
}
fn start(event: &Event) -> Start {
    Start::admit(
        json!({"agent_pubkey":agent().public_key(),"relay_url":RELAY,"trigger":event}),
        owner().public_key(),
        event.created_at.as_secs(),
    )
    .unwrap()
}

/// A registered worker whose owner store holds `accounts` and whose list,
/// assigned through the owner operation, is `routes`.
async fn routed(accounts: Vec<Stored>, routes: Vec<Route>) -> sandbox_fake::Shared {
    let state: sandbox_fake::Shared = Arc::new(Mutex::new(Default::default()));
    let client = sandbox_fake::client(&state);
    Registration::new(owner().public_key(), agent().public_key(), launch())
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        accounts,
        Pool::default(),
    )
    .await
    .unwrap();
    assign(&state, routes).await;
    state
}

async fn assign(state: &sandbox_fake::Shared, routes: Vec<Route>) {
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let revision = state.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_owned();
    let request: Op = serde_json::from_value(json!({"action":"assign",
        "agent": agent().public_key(), "relay": RELAY, "revision": revision, "routes": routes}))
    .unwrap();
    let reply = request
        .run(sandbox_fake::client(state), NS, owner().public_key(), true)
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
}

fn gemini_fixture_login() -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD.encode(
        json!({
            "auth_method": "consumer", "id_token_email": "dev@voltage.cloud",
            "token": {"refresh_token": "synthetic-sign-in"}
        })
        .to_string(),
    )
}

/// A Claude delivery to a Codex harness drops the Codex and OpenAI settings
/// from the launch, policy, deploy, and manager environments, the same four
/// the Codex delivery scrubs, and keeps every other variable.
/// Mutation: scrub only the launch and policy environments → the deploy and
/// manager assertions fail.
#[tokio::test]
async fn a_claude_delivery_scrubs_codex_settings_from_every_environment() {
    let mut agent_launch = launch();
    agent_launch["launch"]["env"] = json!({"CODEX_HOME": "/codex", "KEEP_LAUNCH": "1"});
    agent_launch["launch"]["policy_env"]["OPENAI_BASE_URL"] = json!("https://example.invalid");
    let mut request = buzz_backend_kubernetes::provider::parse(json!({"op": "deploy",
        "agent": agent_launch,
        "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "1".repeat(64)}}}))
    .unwrap();
    let wire::Request::Deploy(deploy) = &mut request else {
        unreachable!()
    };
    deploy.agent.env_vars.extend([
        ("codex_profile".to_owned(), "work".to_owned()),
        ("OPENAI_ORGANIZATION".to_owned(), "org-synthetic".to_owned()),
        ("KEEP_DEPLOY".to_owned(), "1".to_owned()),
    ]);
    let state: sandbox_fake::Shared = Arc::new(Mutex::new(Default::default()));
    let mut target = Target::Managed {
        client: sandbox_fake::client(&state),
        namespace: NS.into(),
        agent: agent().public_key(),
        owner: owner().public_key(),
        defaults: serde_json::Map::new(),
        env: BTreeMap::from([
            ("CODEX_CONFIG".to_owned(), "synthetic".to_owned()),
            ("OpenAI_Project".to_owned(), "synthetic".to_owned()),
            ("KEEP_MANAGER".to_owned(), "1".to_owned()),
        ]),
        gate: None,
    };
    let delivery = Delivery::Claude {
        key: "a".repeat(26),
        service_account: "claude-runner".into(),
        profile: "arn:aws:iam::000000000000:role/synthetic".into(),
        isolated: false,
        token: None,
        model: None,
        effort: None,
        policy_active: false,
        admission: Admission {
            owner: owner().public_key(),
            route: route('a', CLAUDE),
            worker: None,
            required_tier: DataTier::Private,
            login: None,
            grok_login: None,
            codex: None,
            codex_grant: None,
            claude_token: None,
        },
    };
    delivery.apply(&mut request, &mut target).unwrap();
    let Target::Managed { env, .. } = target else {
        unreachable!()
    };
    let wire::Request::Deploy(deploy) = request else {
        unreachable!()
    };
    let launch = deploy.agent.launch.unwrap();
    assert_eq!(launch.command.as_deref(), Some("claude-agent-acp"));
    for (map, kept) in [
        (&launch.env, "KEEP_LAUNCH"),
        (&launch.policy_env, "BUZZ_ACP_SESSION_POLICY"),
        (&deploy.agent.env_vars, "KEEP_DEPLOY"),
        (&env, "KEEP_MANAGER"),
    ] {
        assert!(map.contains_key(kept), "{kept}: {map:?}");
        assert!(
            !map.keys().any(|name| {
                let name = name.to_ascii_uppercase();
                name.starts_with("CODEX_") || name.starts_with("OPENAI_")
            }),
            "a Codex setting reached Claude: {map:?}"
        );
    }
}

#[tokio::test]
async fn gemini_selection_binds_the_named_login_and_skips_exhausted_accounts() {
    let login = gemini_fixture_login();
    let mut gemini = account('a', GEMINI, Status::Ready, Some("voltage.cloud"));
    gemini.gemini_login = Some(serde_json::from_value(json!(login)).unwrap());
    let claude = account('b', CLAUDE, Status::Ready, None);
    let accounts = vec![gemini, claude];
    let routes = vec![route('a', GEMINI), route('b', CLAUDE)];
    let entries = [entry('a', GEMINI), entry('b', CLAUDE)];
    let state = routed(accounts.clone(), routes).await;
    let client = sandbox_fake::client(&state);
    let event = mention(vec![]);
    let mut launch = start(&event)
        .request(client.clone(), NS, &policy())
        .await
        .unwrap();
    assert!(
        thread_on_owner_subscription(
            &client,
            NS,
            owner().public_key(),
            agent().public_key(),
            RELAY,
            (CHANNEL, &event.id.to_hex()),
            &policy(),
        )
        .await
        .unwrap(),
        "a Gemini pin still protects the subscription with Claude routing disabled"
    );
    let mut target = Target::Managed {
        client,
        namespace: NS.into(),
        agent: agent().public_key(),
        owner: owner().public_key(),
        defaults: serde_json::Map::new(),
        env: BTreeMap::new(),
        gate: None,
    };
    launch.bind(&mut target).unwrap();
    let Target::Managed { env, defaults, .. } = target else {
        unreachable!()
    };
    assert_eq!(env[buzz_backend_kubernetes::GEMINI_LAUNCH_LOGIN], login);
    assert_eq!(defaults["gemini_account"], "a".repeat(26));
    let wire::Request::Deploy(deploy) = launch.request else {
        unreachable!()
    };
    assert_eq!(
        deploy.agent.launch.unwrap().command.as_deref(),
        Some("/usr/local/bin/agy")
    );
    assert_eq!(deploy.agent.respond_to.as_deref(), Some("owner-only"));
    assert_eq!(
        select(
            &entries,
            &store(accounts.clone()),
            &no_pool(),
            Requester::Owner,
            false,
            |account| (account == id('a')).then_some(None),
            |_| false
        )
        .unwrap()
        .provider,
        CLAUDE
    );
    assert_eq!(
        select(
            &entries,
            &store(accounts),
            &no_pool(),
            Requester::Shared,
            false,
            |_| None,
            |_| false
        ),
        Err((Refusal::OwnerOnly, None))
    );
}

fn pins(state: &sandbox_fake::Shared) -> Vec<Pin> {
    state
        .lock()
        .unwrap()
        .secrets
        .values()
        .filter(|s| s["metadata"]["labels"][PIN_LABEL] == "v1")
        .map(|s| {
            let data = s["data"][PIN_KEY].as_str().unwrap();
            let bytes: ByteString = serde_json::from_value(json!(data)).unwrap();
            serde_json::from_slice(&bytes.0).unwrap()
        })
        .collect()
}

#[test]
fn only_quota_moves_selection_to_the_next_entry() {
    let ready_a = account('a', "codex", Status::Ready, Some("org-a"));
    let ready_b = account('b', "codex", Status::Ready, Some("org-a"));
    let routes = [entry('a', "codex"), entry('b', "codex")];
    let none = |_: &str| None;
    // Entry 1 has quota.
    assert_eq!(
        select(
            &routes,
            &store(vec![ready_a.clone(), ready_b.clone()]),
            &no_pool(),
            Requester::Owner,
            false,
            none,
            |_| false
        )
        .unwrap(),
        route('a', "codex")
    );
    // Entry 1 exhausted: entry 2.
    let first_out = |id: &str| (id == self::id('a')).then_some(Some(100));
    assert_eq!(
        select(
            &routes,
            &store(vec![ready_a.clone(), ready_b.clone()]),
            &no_pool(),
            Requester::Owner,
            false,
            first_out,
            |_| false
        )
        .unwrap(),
        route('b', "codex")
    );
    // Every entry exhausted: the earliest known reset.
    let all_out = |id: &str| Some((id == self::id('b')).then_some(50));
    assert_eq!(
        select(
            &routes,
            &store(vec![ready_a.clone(), ready_b.clone()]),
            &no_pool(),
            Requester::Owner,
            false,
            all_out,
            |_| false
        ),
        Err((Refusal::Exhausted(Some(50)), None))
    );
    // Any other failure of entry 1 fails the launch, never entry 2.
    for (first, refusal) in [
        (
            account('a', "codex", Status::Revoked, Some("org-a")),
            Refusal::Revoked,
        ),
        (
            account('a', "codex", Status::OnHold, Some("org-a")),
            Refusal::OnHold,
        ),
        (
            account('a', "codex", Status::Pending, None),
            Refusal::NotEnrolled,
        ),
        (
            account('a', "claude", Status::Ready, Some("org-c")),
            Refusal::ProviderMismatch,
        ),
        // Another owner's account is not in this owner's store.
        (
            account('z', "codex", Status::Ready, Some("org-a")),
            Refusal::Unknown,
        ),
    ] {
        assert_eq!(
            select(
                &routes,
                &store(vec![first, ready_b.clone()]),
                &no_pool(),
                Requester::Owner,
                false,
                none,
                |_| false
            ),
            Err((refusal, Some(1)))
        );
    }
    // The org never gates a launch: a personal login, an unknown org, or
    // no reported org routes like any other ready account.
    for org in [Some("personal"), Some("org-c"), None] {
        let ready = account('a', "codex", Status::Ready, org);
        assert_eq!(
            select(
                &routes,
                &store(vec![ready, ready_b.clone()]),
                &no_pool(),
                Requester::Owner,
                false,
                none,
                |_| false
            )
            .unwrap(),
            route('a', "codex")
        );
    }
}

/// A busy Claude runner moves a new thread to the next ready account; a
/// busy runner never hides a revoked entry; every account busy is the
/// retryable `Busy`, and busy with the rest exhausted is still `Busy`.
#[test]
fn a_busy_runner_moves_selection_but_never_past_a_failing_entry() {
    let ready = |c| account(c, "claude", Status::Ready, None);
    let routes = [entry('a', "claude"), entry('b', "claude")];
    let accounts = store(vec![ready('a'), ready('b')]);
    let none = |_: &str| None;
    let a_busy = |route: &Route| route.account == id('a');
    assert_eq!(
        select(
            &routes,
            &accounts,
            &no_pool(),
            Requester::Owner,
            false,
            none,
            a_busy
        )
        .unwrap(),
        route('b', "claude")
    );
    assert_eq!(
        select(
            &routes,
            &accounts,
            &no_pool(),
            Requester::Owner,
            false,
            none,
            |_| true
        ),
        Err((Refusal::Busy, None))
    );
    let b_out = |account: &str| (account == id('b')).then_some(Some(70));
    assert_eq!(
        select(
            &routes,
            &accounts,
            &no_pool(),
            Requester::Owner,
            false,
            b_out,
            a_busy
        ),
        Err((Refusal::Busy, None))
    );
    // A exhausted, B revoked: the walk stops at B.
    let a_out = |account: &str| (account == id('a')).then_some(Some(70));
    let revoked = store(vec![
        ready('a'),
        account('b', "claude", Status::Revoked, None),
    ]);
    assert_eq!(
        select(
            &routes,
            &revoked,
            &no_pool(),
            Requester::Owner,
            false,
            a_out,
            |_| false
        ),
        Err((Refusal::Revoked, Some(2)))
    );
    // A busy, B on hold: the walk stops at B.
    let on_hold = store(vec![
        ready('a'),
        account('b', "claude", Status::OnHold, None),
    ]);
    assert_eq!(
        select(
            &routes,
            &on_hold,
            &no_pool(),
            Requester::Owner,
            false,
            none,
            a_busy
        ),
        Err((Refusal::OnHold, Some(2)))
    );
}

/// A pool of two tiers: `a` (Claude) and `b` (Codex) are tier 1 with a
/// revoked `d`; tier 2 has `c` (Claude) and an on-hold `e`.
fn tiered() -> (Store, Pool) {
    let mut accounts = store(vec![
        account('a', CLAUDE, Status::Ready, None),
        account('b', CODEX, Status::Ready, None),
        account('c', CLAUDE, Status::Ready, None),
        account('d', CLAUDE, Status::Revoked, None),
        account('e', CODEX, Status::OnHold, None),
    ]);
    let pool = Pool {
        tiers: vec![vec![id('a'), id('b'), id('d')], vec![id('c'), id('e')]],
    };
    accounts.pool = pool.clone();
    (accounts, pool)
}

fn any_account() -> Entry {
    Entry::Select(PoolEntry::default())
}

/// A selector spreads new threads across the free accounts of the first
/// tier, of any provider, skips revoked and on-hold pool accounts, and moves
/// to the next tier only when no account of a tier has capacity.
/// Mutation: drop the tier loop's `free` spread (always index 0) → the
/// spread assertion fails.
#[test]
fn a_selector_spreads_within_a_tier_and_moves_tiers_only_when_exhausted() {
    let (accounts, pool) = tiered();
    let pooling = |spread| Pooling {
        pool: &pool,
        fallback: Fallback::None,
        compatible: &Provider::ALL,
        spread,
        data_tier: DataTier::Private,
    };
    let pick = |selector: Entry,
                spread,
                exhausted: &dyn Fn(&str) -> Option<Option<u64>>,
                busy: &dyn Fn(&Route) -> bool| {
        select(
            &[selector],
            &accounts,
            &pooling(spread),
            Requester::Owner,
            false,
            exhausted,
            busy,
        )
    };
    let none = |_: &str| None;
    let idle = |_: &Route| false;
    assert_eq!(pick(any_account(), 0, &none, &idle), Ok(route('a', CLAUDE)));
    assert_eq!(pick(any_account(), 1, &none, &idle), Ok(route('b', CODEX)));
    // Threads spread over both free accounts of the tier.
    let chosen: std::collections::BTreeSet<String> = (0..32)
        .map(|n| {
            let key = spread(CHANNEL, &format!("{n:064}"));
            pick(any_account(), key, &none, &idle).unwrap().account
        })
        .collect();
    assert_eq!(chosen, [id('a'), id('b')].into_iter().collect());
    // A provider narrows the pool; the selector's model goes with the route.
    let opus = Entry::Select(PoolEntry {
        select: Selector {
            provider: Some(CODEX.into()),
            model: Some("gpt-5.5".into()),
        },
    });
    let mut expected = route('b', CODEX);
    expected.model = Some("gpt-5.5".into());
    assert_eq!(pick(opus, 0, &none, &idle), Ok(expected));
    // `a` exhausted: tier 1 still has `b`.
    let a_out = |id: &str| (id == self::id('a')).then_some(Some(90));
    assert_eq!(pick(any_account(), 0, &a_out, &idle), Ok(route('b', CODEX)));
    // Tier 1 exhausted: tier 2's ready account, never the revoked `d` or
    // the on-hold `e`.
    let tier_out = |id: &str| {
        [self::id('a'), self::id('b')]
            .contains(&id.to_owned())
            .then_some(Some(90))
    };
    for spread in 0..4 {
        assert_eq!(
            pick(any_account(), spread, &tier_out, &idle),
            Ok(route('c', CLAUDE))
        );
    }
    // Everything exhausted: the earliest reset.
    let all_out = |id: &str| Some((id == self::id('c')).then_some(40));
    assert_eq!(
        pick(any_account(), 0, &all_out, &idle),
        Err((Refusal::Exhausted(Some(40)), None))
    );
    // Tier 1 busy or exhausted: tier 2's free account.
    let a_busy = |route: &Route| route.account == id('a');
    let b_out = |id: &str| (id == self::id('b')).then_some(Some(90));
    assert_eq!(
        pick(any_account(), 0, &b_out, &a_busy),
        Ok(route('c', CLAUDE))
    );
}

/// A tier whose only free account is a busy Claude runner falls through to
/// the next tier, as a busy list entry does; `Busy` is the refusal only when
/// no later tier or fallback has a free account, and it outranks an
/// exhausted account so the launch retries.
/// Mutation: end the selector at a busy tier → the Codex assertion fails.
#[test]
fn a_busy_tier_falls_through_to_the_next_tier() {
    let mut accounts = store(vec![
        account('a', CLAUDE, Status::Ready, None),
        account('b', CODEX, Status::Ready, None),
    ]);
    let pool = Pool {
        tiers: vec![vec![id('a')], vec![id('b')]],
    };
    accounts.pool = pool.clone();
    let none = |_: &str| None;
    let a_busy = |route: &Route| route.account == id('a');
    for (routes, fallback) in [
        (vec![any_account()], Fallback::None),
        (vec![entry('a', CLAUDE)], Fallback::Pool),
    ] {
        let pooling = Pooling {
            pool: &pool,
            fallback,
            compatible: &Provider::ALL,
            spread: 0,
            data_tier: DataTier::Private,
        };
        let pick = |exhausted: &dyn Fn(&str) -> Option<Option<u64>>,
                    busy: &dyn Fn(&Route) -> bool| {
            select(
                &routes,
                &accounts,
                &pooling,
                Requester::Owner,
                false,
                exhausted,
                busy,
            )
        };
        assert_eq!(pick(&none, &a_busy), Ok(route('b', CODEX)));
        assert_eq!(pick(&none, &|_| true), Err((Refusal::Busy, None)));
        let b_out = |id: &str| (id == self::id('b')).then_some(Some(90));
        assert_eq!(pick(&b_out, &a_busy), Err((Refusal::Busy, None)));
    }
}

/// A selector that matches no ready pool account refuses with its own
/// reason, as does a pool of providers the launch cannot start; a shared
/// requester never selects the owner's subscriptions.
#[test]
fn a_selector_without_a_usable_pool_account_is_refused() {
    let (accounts, pool) = tiered();
    let gemini = Entry::Select(PoolEntry {
        select: Selector {
            provider: Some(GEMINI.into()),
            model: None,
        },
    });
    let mut pooling = Pooling {
        pool: &pool,
        fallback: Fallback::None,
        compatible: &Provider::ALL,
        spread: 0,
        data_tier: DataTier::Private,
    };
    let refused = |entry: Entry, pooling: &Pooling<'_>, requester| {
        select(
            &[entry],
            &accounts,
            pooling,
            requester,
            false,
            |_| None,
            |_| false,
        )
    };
    assert_eq!(
        refused(gemini, &pooling, Requester::Owner),
        Err((Refusal::PoolUnavailable, None))
    );
    assert_eq!(
        refused(any_account(), &pooling, Requester::Shared),
        Err((Refusal::OwnerOnly, None))
    );
    pooling.compatible = &[Provider::Gemini];
    assert_eq!(
        refused(any_account(), &pooling, Requester::Owner),
        Err((Refusal::PoolUnavailable, None))
    );
    let reply = Refusal::PoolUnavailable.reply(None);
    assert_eq!(reply["code"], "work_accounts_pool_unavailable");
    assert_eq!(reply["retryable"], false);
}

/// `fallback: pool` selects from the whole pool after every list entry is
/// exhausted; `none` refuses with the earliest reset. A revoked entry still
/// fails the launch before any fallback.
/// Mutation: ignore `fallback` in `select` → the pool assertion fails.
#[test]
fn fallback_pool_follows_an_exhausted_list() {
    let (accounts, pool) = tiered();
    let list = [entry('c', CLAUDE)];
    let c_out = |id: &str| (id == self::id('c')).then_some(Some(77));
    let walk = |fallback, accounts: &Store| {
        select(
            &list,
            accounts,
            &Pooling {
                pool: &pool,
                fallback,
                compatible: &Provider::ALL,
                spread: 1,
                data_tier: DataTier::Private,
            },
            Requester::Owner,
            false,
            c_out,
            |_| false,
        )
    };
    assert_eq!(
        walk(Fallback::None, &accounts),
        Err((Refusal::Exhausted(Some(77)), None))
    );
    assert_eq!(walk(Fallback::Pool, &accounts), Ok(route('b', CODEX)));
    let mut revoked = accounts.clone();
    revoked.accounts[2].status = Status::Revoked;
    assert_eq!(
        walk(Fallback::Pool, &revoked),
        Err((Refusal::Revoked, Some(1)))
    );
}

#[tokio::test]
async fn a_routed_worker_never_starts_while_routing_is_disabled() {
    let state = routed(
        vec![account('a', "codex", Status::Ready, Some("org-a"))],
        vec![route('a', "codex")],
    )
    .await;
    let error = start(&mention(vec![]))
        .request(sandbox_fake::client(&state), NS, &Policy::default())
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_routing_disabled");
    assert!(pins(&state).is_empty());
    assert!(state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn first_launch_pins_and_every_later_path_keeps_the_pin() {
    let state = routed(
        vec![
            account('a', "codex", Status::Ready, Some("org-a")),
            account('b', "codex", Status::Ready, Some("org-c")),
        ],
        vec![route('a', "codex"), route('b', "codex")],
    )
    .await;
    let event = mention(vec![]);
    let error = start(&event)
        .request(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    // This manager lacks a routed profile. The launch stops before any
    // provider call, and never with the developer's profile.
    assert_eq!(error["code"], "work_account_unsupported");
    assert!(state.lock().unwrap().sandboxes.is_empty());
    let pinned = pins(&state);
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].account, id('a'));
    assert_eq!(pinned[0].thread_root, event.id.to_hex());
    // The owner reorders the list. Recovery and a reply in the same thread
    // keep the pin; a new thread pins the new first entry.
    assign(&state, vec![route('b', "codex"), route('a', "codex")]).await;
    let reply = mention(vec![
        Tag::parse(["e", &event.id.to_hex(), "", "reply"]).unwrap()
    ]);
    for request in [
        start(&reply)
            .recovery(sandbox_fake::client(&state), NS, &policy())
            .await,
        start(&reply)
            .request(sandbox_fake::client(&state), NS, &policy())
            .await,
    ] {
        assert_eq!(request.unwrap_err()["code"], "work_account_unsupported");
    }
    assert_eq!(pins(&state), pinned, "the thread keeps its pin");
    let other = mention(vec![Tag::parse(["e", &"c".repeat(64), "", "root"]).unwrap()]);
    start(&other)
        .request(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    let accounts: Vec<String> = pins(&state).into_iter().map(|pin| pin.account).collect();
    assert_eq!(accounts.len(), 2);
    assert!(accounts.contains(&id('a')) && accounts.contains(&id('b')));
}

#[tokio::test]
async fn a_revoked_pin_fails_without_falling_through() {
    let state = routed(
        vec![
            account('a', "codex", Status::Ready, Some("org-a")),
            account('b', "codex", Status::Ready, Some("org-a")),
        ],
        vec![route('a', "codex"), route('b', "codex")],
    )
    .await;
    let event = mention(vec![]);
    start(&event)
        .request(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    let revision = {
        let state = state.lock().unwrap();
        let name = crate::work_accounts::store_name(owner().public_key());
        state.secrets[&name]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let revoke: Op =
        serde_json::from_value(json!({"action":"revoke","revision":revision,"account":id('a')}))
            .unwrap();
    let reply = revoke
        .run(sandbox_fake::client(&state), NS, owner().public_key(), true)
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let error = start(&event)
        .recovery(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_revoked");
    assert_eq!(pins(&state)[0].account, id('a'));
    // A new thread fails at entry 1 the same way.
    let other = mention(vec![Tag::parse(["e", &"d".repeat(64), "", "root"]).unwrap()]);
    let error = start(&other)
        .request(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_revoked");
    assert_eq!(error["entry"], 1);
    assert_eq!(pins(&state).len(), 1);
}

#[tokio::test]
async fn a_concurrent_launch_adopts_the_winning_pin() {
    // Entry 2 is on hold, so only adopting the winner's pin reports it.
    let state = routed(
        vec![
            account('a', "codex", Status::Ready, Some("org-a")),
            account('b', "codex", Status::OnHold, Some("org-a")),
        ],
        vec![route('a', "codex"), route('b', "codex")],
    )
    .await;
    let event = mention(vec![]);
    let name = pin_name(
        owner().public_key(),
        agent().public_key(),
        RELAY,
        CHANNEL,
        &event.id.to_hex(),
    );
    // Another launch of this thread pins entry 2 between this launch's read
    // and its create.
    let winner = Pin {
        version: 1,
        owner: owner().public_key(),
        agent: agent().public_key(),
        relay: RELAY.into(),
        channel_id: CHANNEL.into(),
        thread_root: event.id.to_hex(),
        provider: "codex".into(),
        account: id('b'),
        model: None,
        reason: "first_launch".into(),
        apps: Default::default(),
        pinned_at: 1,
    };
    let stored = json!({"metadata": {"name": name, "namespace": NS, "resourceVersion": "900",
        "labels": {PIN_LABEL: "v1"}},
        "data": {PIN_KEY: ByteString(serde_json::to_vec(&winner).unwrap())}});
    state.lock().unwrap().before_secret_create = Some(Box::new(move |state| {
        state.secrets.insert(name, stored);
    }));
    let error = start(&event)
        .request(sandbox_fake::client(&state), NS, &policy())
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_on_hold");
    assert_eq!(pins(&state), vec![winner]);
}

#[tokio::test]
async fn a_routed_agent_signed_deploy_and_unthreaded_deploy_are_refused() {
    let state = routed(
        vec![account('a', "codex", Status::Pending, None)],
        vec![route('a', "codex")],
    )
    .await;
    let deploy = |sandbox: Value| {
        let request = buzz_backend_kubernetes::provider::parse(json!({"op":"deploy",
            "agent": launch(), "provider_config": {"sandbox": sandbox}}))
        .unwrap();
        let buzz_backend_kubernetes::wire::Request::Deploy(deploy) = request else {
            panic!()
        };
        deploy
    };
    let threaded = deploy(json!({"channel_id": CHANNEL, "thread_root": "e".repeat(64)}));
    let error = route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &policy(),
        owner().public_key(),
        &threaded,
    )
    .await
    .unwrap_err();
    assert_eq!(error["code"], "work_account_not_enrolled");
    let unthreaded = deploy(json!({}));
    let error = route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &policy(),
        owner().public_key(),
        &unthreaded,
    )
    .await
    .unwrap_err();
    assert_eq!(error["code"], "work_account_needs_thread");
    // An unrouted worker deploys as before.
    assign(&state, vec![]).await;
    route_provider_deploy(
        &sandbox_fake::client(&state),
        NS,
        &policy(),
        owner().public_key(),
        &threaded,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn legacy_workers_launch_unchanged_and_routed_ones_are_version_two() {
    let state: sandbox_fake::Shared = Arc::new(Mutex::new(Default::default()));
    let client = sandbox_fake::client(&state);
    Registration::new(owner().public_key(), agent().public_key(), launch())
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let stored = |state: &sandbox_fake::Shared| -> Value {
        let data = state.lock().unwrap().secrets[&name]["data"][crate::mobile_launch::DATA_KEY]
            .as_str()
            .unwrap()
            .to_owned();
        let bytes: ByteString = serde_json::from_value(json!(data)).unwrap();
        serde_json::from_slice(&bytes.0).unwrap()
    };
    // Old managers read a version 1 registration: no `routes` key at all.
    assert_eq!(stored(&state)["version"], 1);
    assert!(stored(&state).get("routes").is_none());
    let request = start(&mention(vec![]))
        .request(client.clone(), NS, &Policy::default())
        .await;
    assert!(request.is_ok(), "a legacy worker launches with routing off");
    Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![account('a', "codex", Status::Pending, None)],
        Pool::default(),
    )
    .await
    .unwrap();
    assign(&state, vec![route('a', "codex")]).await;
    // Old managers check `version == 1` and refuse this, failing closed.
    assert_eq!(stored(&state)["version"], 2);
    // An agent-signed redeploy keeps the owner's list.
    Registration::new(owner().public_key(), agent().public_key(), launch())
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    assert_eq!(stored(&state)["version"], 2);
    assert_eq!(stored(&state)["routes"][0]["account"], id('a'));
    // A requester cannot name an account in a start.
    let event = mention(vec![]);
    assert!(Start::admit(
        json!({"agent_pubkey":agent().public_key(),"relay_url":RELAY,"trigger":event,
            "account": id('a')}),
        owner().public_key(),
        event.created_at.as_secs(),
    )
    .is_err());
}

/// Resolve the thread of `event` for `requester`, with the worker's list
/// `routes`.
async fn resolve_as(
    state: &sandbox_fake::Shared,
    routes: Vec<Route>,
    event: &Event,
    requester: Requester,
) -> Result<Option<Pinned>, Value> {
    resolve_with(state, routes, event, requester, &policy()).await
}

async fn resolve_with(
    state: &sandbox_fake::Shared,
    routes: Vec<Route>,
    event: &Event,
    requester: Requester,
    policy: &Policy,
) -> Result<Option<Pinned>, Value> {
    let mut saved =
        Registration::new(owner().public_key(), agent().public_key(), launch()).unwrap();
    if routes.first().is_some_and(|route| route.provider == CLAUDE) {
        saved.payload["launch"]["command"] = json!("claude-agent-acp");
    }
    saved.set_routes(
        routes.into_iter().map(Entry::from).collect(),
        Default::default(),
    );
    let scope = json!({"channel_id": CHANNEL, "thread_root": event.id.to_hex()});
    resolve(
        &sandbox_fake::client(state),
        NS,
        policy,
        &saved,
        &scope,
        requester,
        None,
    )
    .await
}

/// Mark `account` at its usage limit for an hour.
async fn mark(state: &sandbox_fake::Shared, account: &str) {
    let now = Timestamp::now().as_secs();
    let mark = crate::marks::Mark {
        limit: crate::marks::LimitKind::UsageLimit,
        until: now + 3600,
    };
    let claimed = crate::marks::claim(
        &sandbox_fake::client(state),
        NS,
        owner().public_key(),
        account,
        mark,
        None,
        &format!("pod-{account}"),
        now,
    )
    .await
    .unwrap();
    assert!(claimed);
}

fn resolved(result: Result<Option<Pinned>, Value>) -> String {
    result.unwrap().unwrap().route.account
}

/// Only the owner can try to move a pin off an exhausted Claude account.
/// A shared requester in that thread is refused and the pin stays, even
/// when a later entry could serve a shared requester.
/// Mutation: drop `|| requester != Requester::Owner` from the move guard →
/// the shared requester reaches the undeliverable Codex entry.
#[tokio::test]
async fn only_the_owner_moves_a_pin_off_an_exhausted_claude_account() {
    let routes = vec![route('a', "claude"), route('b', "codex")];
    let state = routed(
        vec![
            account('a', "claude", Status::Ready, None),
            account('b', "codex", Status::Ready, Some("org-b")),
        ],
        routes.clone(),
    )
    .await;
    let event = mention(vec![]);
    let first = resolve_as(&state, routes.clone(), &event, Requester::Owner).await;
    assert_eq!(resolved(first), id('a'));
    mark(&state, &id('a')).await;

    let shared = resolve_as(&state, routes.clone(), &event, Requester::Shared).await;
    assert_eq!(shared.unwrap_err()["code"], "work_account_owner_only");
    let pin = &pins(&state)[0];
    assert_eq!(
        (pin.account.as_str(), pin.reason.as_str()),
        (id('a').as_str(), "first_launch")
    );

    // The owner's move reaches the Codex entry, which this manager cannot
    // deliver without a runner: the pin stays.
    let owner = resolve_as(&state, routes, &event, Requester::Owner).await;
    assert_eq!(owner.unwrap_err()["code"], "work_account_unsupported");
    assert_eq!(pins(&state)[0].account, id('a'));
}

/// A pinned account that is both exhausted and revoked fails the thread.
/// It never moves to another entry, even one ahead of it in a reordered
/// list.
/// Mutation: drop the `check` of the marked pin → the thread moves to the
/// reordered first entry.
#[tokio::test]
async fn an_exhausted_revoked_pin_fails_without_moving() {
    let state = routed(
        vec![
            account('a', "claude", Status::Ready, None),
            account('c', "claude", Status::Ready, None),
        ],
        vec![route('a', "claude"), route('c', "claude")],
    )
    .await;
    let event = mention(vec![]);
    let first = resolve_as(
        &state,
        vec![route('a', "claude"), route('c', "claude")],
        &event,
        Requester::Owner,
    )
    .await;
    assert_eq!(resolved(first), id('a'));
    mark(&state, &id('a')).await;
    let revision = {
        let state = state.lock().unwrap();
        let name = crate::work_accounts::store_name(owner().public_key());
        state.secrets[&name]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let revoke: Op =
        serde_json::from_value(json!({"action":"revoke","revision":revision,"account":id('a')}))
            .unwrap();
    let reply = revoke
        .run(sandbox_fake::client(&state), NS, owner().public_key(), true)
        .await;
    assert_eq!(reply["ok"], true, "{reply}");

    let moved = resolve_as(
        &state,
        vec![route('c', "claude"), route('a', "claude")],
        &event,
        Requester::Owner,
    )
    .await;
    assert_eq!(moved.unwrap_err()["code"], "work_account_revoked");
    assert_eq!(pins(&state)[0].account, id('a'));
}

/// A competing write is accepted only if it selected the preflighted route.
#[tokio::test]
async fn two_concurrent_moves_can_only_adopt_the_preflighted_route() {
    let routes = vec![route('a', GEMINI), route('b', GEMINI), route('c', GEMINI)];
    let ready = |id| {
        let mut entry = account(id, GEMINI, Status::Ready, None);
        entry.gemini_login = Some(serde_json::from_value(json!(gemini_fixture_login())).unwrap());
        entry
    };
    let state = routed(vec![ready('a'), ready('b'), ready('c')], routes.clone()).await;
    let event = mention(vec![]);
    let first = resolve_as(&state, routes.clone(), &event, Requester::Owner).await;
    assert_eq!(resolved(first), id('a'));
    mark(&state, &id('a')).await;
    let name = pin_name(
        owner().public_key(),
        agent().public_key(),
        RELAY,
        CHANNEL,
        &event.id.to_hex(),
    );
    // Another write of this pin lands between this move's read and its
    // replace, naming `account`.
    let concurrent = |account: String, version: &'static str| {
        let name = name.clone();
        move |state: &mut sandbox_fake::State| {
            let secret = state.secrets.get_mut(&name).unwrap();
            let data = secret["data"][PIN_KEY].as_str().unwrap();
            let bytes: ByteString = serde_json::from_value(json!(data)).unwrap();
            let mut pin: Pin = serde_json::from_slice(&bytes.0).unwrap();
            pin.account = account;
            pin.reason = "usage_limit".into();
            secret["data"][PIN_KEY] = json!(ByteString(serde_json::to_vec(&pin).unwrap()));
            secret["metadata"]["resourceVersion"] = json!(version);
        }
    };

    for (other, version) in [('a', "900"), ('c', "901")] {
        state.lock().unwrap().before_secret_update = Some(Box::new(concurrent(id(other), version)));
        let refused = resolve_as(&state, routes.clone(), &event, Requester::Owner).await;
        assert_eq!(
            refused.unwrap_err()["code"],
            "work_account_continuation_changed"
        );
        assert_eq!(pins(&state)[0].account, id(other));
        // Restore the exhausted pin so the next case exercises a fresh CAS conflict.
        concurrent(id('a'), "902")(&mut state.lock().unwrap());
    }

    state.lock().unwrap().before_secret_update = Some(Box::new(concurrent(id('b'), "903")));
    let adopted = resolve_as(&state, routes, &event, Requester::Owner).await;
    assert_eq!(resolved(adopted), id('b'));
    assert_eq!(pins(&state)[0].account, id('b'));
}

fn isolated() -> Policy {
    Policy {
        credential_isolation: true,
        ..Policy::on()
    }
}

/// `credential_isolation` is the only thing that opens Claude and Codex to a
/// shared requester; Gemini never opens, and the owner is never gated.
/// Mutation: ignore the flag in `serves` → a shared requester reaches an
/// account whose login its tools can read.
#[test]
fn shared_requesters_use_claude_and_codex_only_with_credential_isolation() {
    assert!(!Policy::on().credential_isolation);
    for provider in [Provider::Claude, Provider::Codex] {
        assert!(serves(Requester::Owner, provider, false));
        assert!(!serves(Requester::Shared, provider, false), "{provider}");
        assert!(serves(Requester::Shared, provider, true), "{provider}");
    }
    assert!(serves(Requester::Owner, Provider::Gemini, false));
    assert!(!serves(Requester::Shared, Provider::Gemini, false));
    assert!(!serves(Requester::Shared, Provider::Gemini, true));

    let accounts = vec![
        account('a', GEMINI, Status::Ready, None),
        account('b', CLAUDE, Status::Ready, None),
        account('c', "codex", Status::Ready, None),
    ];
    let entries = [entry('a', GEMINI), entry('b', CLAUDE), entry('c', "codex")];
    let pick = |isolation, requester| {
        select(
            &entries,
            &store(accounts.clone()),
            &no_pool(),
            requester,
            isolation,
            |_| None,
            |_| false,
        )
        .map(|route| route.provider)
    };
    assert_eq!(
        pick(false, Requester::Shared),
        Err((Refusal::OwnerOnly, None))
    );
    // Gemini is skipped, then the owner's own first eligible entry serves.
    assert_eq!(pick(true, Requester::Shared), Ok(CLAUDE.to_owned()));
    assert_eq!(pick(false, Requester::Owner), Ok(GEMINI.to_owned()));
    // Accounting and failover stay on the owner's list: an exhausted Claude
    // entry moves a shared requester to the owner's next entry, never anywhere else.
    let exhausted = |account: &str| (account == id('b')).then_some(None);
    let next = select(
        &entries,
        &store(accounts),
        &no_pool(),
        Requester::Shared,
        true,
        exhausted,
        |_| false,
    )
    .unwrap();
    assert_eq!((next.provider.as_str(), next.account), ("codex", id('c')));
}

/// A thread pinned to the owner's Claude account refuses a shared turn
/// without isolation and joins the pin with it, for a first start and a later
/// correction alike. A Gemini pin refuses either way.
/// Mutation: drop the `serves` check in `pinned` → the first assertion fails.
#[tokio::test]
async fn a_pinned_shared_turn_needs_credential_isolation() {
    let routes = vec![route('a', CLAUDE)];
    let state = routed(
        vec![account('a', CLAUDE, Status::Ready, None)],
        routes.clone(),
    )
    .await;
    let event = mention(vec![]);
    let first = resolve_as(&state, routes.clone(), &event, Requester::Owner).await;
    assert_eq!(resolved(first), id('a'));
    let closed = resolve_with(&state, routes.clone(), &event, Requester::Shared, &policy()).await;
    assert_eq!(closed.unwrap_err()["code"], "work_account_owner_only");
    let open = resolve_with(
        &state,
        routes.clone(),
        &event,
        Requester::Shared,
        &isolated(),
    )
    .await;
    assert_eq!(resolved(open), id('a'));
    assert_eq!(pins(&state).len(), 1);

    let gemini_routes = vec![route('b', GEMINI)];
    let mut gemini = account('b', GEMINI, Status::Ready, Some("voltage.cloud"));
    gemini.gemini_login = Some(serde_json::from_value(json!(gemini_fixture_login())).unwrap());
    let state = routed(vec![gemini], gemini_routes.clone()).await;
    let event = mention(vec![]);
    let first = resolve_as(&state, gemini_routes.clone(), &event, Requester::Owner).await;
    assert_eq!(resolved(first), id('b'));
    let refused = resolve_with(
        &state,
        gemini_routes,
        &event,
        Requester::Shared,
        &isolated(),
    )
    .await;
    assert_eq!(refused.unwrap_err()["code"], "work_account_owner_only");
}

/// A usage-limit continuation applies to every requester that the pin's
/// provider serves, and only inside the owner's list. Without isolation a
/// shared requester is refused and the pin stays.
/// Mutation: restore `requester != Requester::Owner` in the move guard →
/// the isolated shared requester gets `owner_only`, not the move.
#[tokio::test]
async fn continuation_applies_to_a_shared_requester_on_an_isolated_runner() {
    let routes = vec![route('a', "claude"), route('b', "codex")];
    let state = routed(
        vec![
            account('a', "claude", Status::Ready, None),
            account('b', "codex", Status::Ready, Some("org-b")),
        ],
        routes.clone(),
    )
    .await;
    let event = mention(vec![]);
    let first = resolve_as(&state, routes.clone(), &event, Requester::Owner).await;
    assert_eq!(resolved(first), id('a'));
    mark(&state, &id('a')).await;
    let shared = resolve_with(
        &state,
        routes.clone(),
        &event,
        Requester::Shared,
        &isolated(),
    )
    .await;
    // The move reached the owner's next entry (Codex, undeliverable here).
    assert_eq!(shared.unwrap_err()["code"], "work_account_unsupported");
    let closed = resolve_with(&state, routes, &event, Requester::Shared, &policy()).await;
    assert_eq!(closed.unwrap_err()["code"], "work_account_owner_only");
    assert_eq!(pins(&state)[0].account, id('a'));
}

/// An agent-signed deploy decides from its worker's exact registration,
/// read after the namespace scan, so a list saved since the scan refuses
/// the deploy as retryable instead of launching it as unrouted. Mutation:
/// accept a registration with a list → the deploy follows the stale scan.
#[tokio::test]
async fn a_deploy_rereads_its_registration_after_the_scan() {
    use crate::auto_routing::Setting;
    let (owner, agent) = (owner().public_key(), agent().public_key());
    let state: sandbox_fake::Shared = Arc::new(Mutex::new(Default::default()));
    let client = sandbox_fake::client(&state);
    let api: Api<Secret> = Api::namespaced(client.clone(), NS);
    assert_eq!(
        deploy_setting(&api, owner, agent, RELAY).await.unwrap(),
        None
    );
    let mut saved = Registration::new(owner, agent, launch()).unwrap();
    saved.set_setting(Some(Setting::Default));
    saved.save(client.clone(), NS).await.unwrap();
    assert_eq!(
        deploy_setting(&api, owner, agent, RELAY).await.unwrap(),
        Some((Some(Setting::Default), Some(Setting::Default), None, None))
    );
    let state = routed(
        vec![account('a', "codex", Status::Ready, None)],
        vec![route('a', "codex")],
    )
    .await;
    let api: Api<Secret> = Api::namespaced(sandbox_fake::client(&state), NS);
    let error = deploy_setting(&api, owner, agent, RELAY).await.unwrap_err();
    assert_eq!(error["code"], "work_account_store_failed");
    assert_eq!(error["retryable"], true);
}

#[tokio::test]
async fn codex_admission_rechecks_the_worker_credential_after_sandbox_creation() {
    let state = routed(
        vec![account('a', CODEX, Status::Ready, None)],
        vec![route('a', CODEX)],
    )
    .await;
    let client = sandbox_fake::client(&state);
    let admission = Admission {
        owner: owner().public_key(),
        route: route('a', CODEX),
        worker: None,
        required_tier: DataTier::Private,
        login: None,
        grok_login: None,
        codex: Some(serde_json::from_value(json!("at-fixture")).unwrap()),
        codex_grant: None,
        claude_token: None,
    };
    admission.admit(&client, NS).await.unwrap();
    let mut store = Store::load(client.clone(), NS, admission.owner)
        .await
        .unwrap();
    store.accounts[0].codex_worker = Some(crate::work_accounts::CodexWorker::Active(
        serde_json::from_value(json!("at-replaced")).unwrap(),
    ));
    Store::write(
        client.clone(),
        NS,
        admission.owner,
        &store.revision,
        store.accounts,
        store.pool,
    )
    .await
    .unwrap();
    assert!(admission.admit(&client, NS).await.is_err());
}

#[test]
fn held_key_ignores_token_shared_claude_pods_without_account_pvc() {
    let key = "a".repeat(26);
    // Token-shared Claude Pod carries CLAUDE_ACCOUNT_LABEL but mounts no claude-account PVC.
    let token_pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "tok-pod", "labels": {buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: &key}},
        "spec": {"containers": [{"name": "agent", "image": "x"}], "volumes": [{"name": "workspace", "emptyDir": {}}]},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    assert_eq!(held_key(&token_pod, None), None);

    // Legacy PVC-backed Claude Pod mounts claude-account-<key> and still holds the volume.
    let vol_pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "vol-pod", "labels": {buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: &key}},
        "spec": {"containers": [{"name": "agent", "image": "x"}],
            "volumes": [{"name": "claude-account", "persistentVolumeClaim": {"claimName": format!("claude-account-{key}")}}]},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    assert_eq!(held_key(&vol_pod, None), Some(key.clone()));

    // A sign-in Pod always counts as holding the volume.
    let signin_pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "signin-pod", "labels": {
            buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: &key,
            crate::claude_signin::SIGNIN_LABEL: "v1"
        }},
        "spec": {"containers": [{"name": "signin", "image": "x"}], "volumes": []},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    assert_eq!(held_key(&signin_pod, None), Some(key));
}

/// Ready Gemini accounts `a` and `b`, listed in that order.
async fn two_gemini_accounts() -> (sandbox_fake::Shared, Vec<Route>) {
    let ready = |c| {
        let mut entry = account(c, GEMINI, Status::Ready, None);
        entry.gemini_login = Some(serde_json::from_value(json!(gemini_fixture_login())).unwrap());
        entry
    };
    let routes = vec![route('a', GEMINI), route('b', GEMINI)];
    (
        routed(vec![ready('a'), ready('b')], routes.clone()).await,
        routes,
    )
}

/// A new thread each call.
fn new_thread(n: u32) -> Event {
    mention(vec![Tag::parse(["t", &format!("thread-{n}")]).unwrap()])
}

/// A source with a fixed answer per account; others are unanswered.
struct Fixed(Vec<crate::usage::Report>);

impl crate::usage::Source for Fixed {
    fn report<'a>(
        &'a self,
        _owner: PublicKey,
        target: &'a crate::usage::Target,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::usage::Report>> {
        let found = self.0.iter().find(|r| r.account == target.account).cloned();
        Box::pin(async move { found })
    }
}

/// A source that never answers.
struct Stalled;

impl crate::usage::Source for Stalled {
    fn report<'a>(
        &'a self,
        _owner: PublicKey,
        _target: &'a crate::usage::Target,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::usage::Report>> {
        Box::pin(std::future::pending())
    }
}

fn gemini_report(c: char, status: crate::usage::Reported) -> crate::usage::Report {
    crate::usage::Report {
        account: id(c),
        provider: GEMINI.into(),
        status,
        resets_at: None,
    }
}

async fn refresh_with(state: &sandbox_fake::Shared, source: &dyn crate::usage::Source) {
    let client = sandbox_fake::client(state);
    let store = Store::load(client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    crate::usage::refresh(
        &client,
        NS,
        owner().public_key(),
        source,
        &crate::usage::targets(&store),
        std::time::Duration::from_millis(200),
    )
    .await
    .unwrap();
}

async fn cached(state: &sandbox_fake::Shared) -> crate::marks::Marks {
    crate::marks::load(&sandbox_fake::client(state), NS, owner().public_key())
        .await
        .unwrap()
}

/// A report that shows an account out of credits skips it for every new
/// thread, though no thread failed on it. Mutation: skip `marks.apply` for
/// an exhausted report → the first thread pins `a`.
#[tokio::test]
async fn a_report_skips_an_exhausted_account_before_any_thread_fails() {
    let (state, routes) = two_gemini_accounts().await;
    let out = crate::usage::Reported::Exhausted {
        limit: crate::marks::LimitKind::OutOfCredits,
    };
    let source = Fixed(vec![
        gemini_report('a', out),
        gemini_report('b', crate::usage::Reported::Available),
    ]);
    refresh_with(&state, &source).await;
    let marks = cached(&state).await;
    assert!(marks.handled.is_empty(), "no thread failed");
    let now = Timestamp::now().as_secs();
    assert_eq!(marks.status(&id('a'), now), crate::marks::Status::Exhausted);
    assert_eq!(marks.status(&id('b'), now), crate::marks::Status::Available);
    for n in 0..3 {
        let picked = resolve_as(&state, routes.clone(), &new_thread(n), Requester::Owner).await;
        assert_eq!(resolved(picked), id('b'));
    }
}

/// A source that fails, answers late, or answers for another account leaves
/// every account unknown and selectable. Mutation: map a missing report to
/// `out_of_credits` → the thread pins `b`.
#[tokio::test]
async fn a_failed_report_is_unknown_and_keeps_the_account_selectable() {
    let (state, routes) = two_gemini_accounts().await;
    let mut stray = gemini_report(
        'b',
        crate::usage::Reported::Exhausted {
            limit: crate::marks::LimitKind::UsageLimit,
        },
    );
    stray.provider = CLAUDE.into();
    refresh_with(&state, &Fixed(vec![stray])).await;
    refresh_with(&state, &Stalled).await;
    let marks = cached(&state).await;
    let now = Timestamp::now().as_secs();
    assert_eq!(marks.status(&id('a'), now), crate::marks::Status::Unknown);
    assert_eq!(marks.status(&id('b'), now), crate::marks::Status::Unknown);
    assert!(marks.marks.is_empty());
    let picked = resolve_as(&state, routes, &new_thread(0), Requester::Owner).await;
    assert_eq!(resolved(picked), id('a'));
}

/// A failed thread's mark reaches the shared cache in the same write, and
/// a later unknown report keeps it: every worker of the owner skips the
/// account. Mutation: drop `observe` from `Marks::claim` → no cache entry.
#[tokio::test]
async fn a_failure_mark_updates_the_shared_cache() {
    let (state, routes) = two_gemini_accounts().await;
    mark(&state, &id('a')).await;
    let marks = cached(&state).await;
    let entry = &marks.availability[&id('a')];
    assert_eq!(entry.status, crate::marks::Status::Exhausted);
    assert_eq!(
        entry.limit.as_ref(),
        Some(&crate::marks::LimitKind::UsageLimit)
    );
    refresh_with(&state, &Stalled).await;
    let now = Timestamp::now().as_secs();
    assert_eq!(
        cached(&state).await.status(&id('a'), now),
        crate::marks::Status::Exhausted
    );
    let picked = resolve_as(&state, routes, &new_thread(0), Requester::Owner).await;
    assert_eq!(resolved(picked), id('b'));
}

/// Selection reads only the cache: a launch completes while a refresh still
/// waits on a source. Mutation: make `resolve` await a report → this test
/// times out.
#[tokio::test]
async fn selection_does_not_wait_for_a_slow_report() {
    let (state, routes) = two_gemini_accounts().await;
    let refreshing = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let client = sandbox_fake::client(&state);
            let targets = [crate::usage::Target {
                account: id('a'),
                provider: GEMINI.into(),
            }];
            crate::usage::refresh(
                &client,
                NS,
                owner().public_key(),
                &Stalled,
                &targets,
                std::time::Duration::from_secs(3600),
            )
            .await
        })
    };
    let picked = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        resolve_as(&state, routes, &new_thread(0), Requester::Owner),
    )
    .await
    .expect("selection never waits for a report");
    assert_eq!(resolved(picked), id('a'));
    assert!(!refreshing.is_finished());
    refreshing.abort();
}

#[test]
fn expired_claude_tokens_are_skipped_in_explicit_and_pool_selection() {
    let mut expired = account('a', CLAUDE, Status::Ready, None);
    expired.token = Some(AccountToken::new("sk-ant-oat01-expired".into()));
    expired.token_expires_at = Some(1_000);
    let mut fresh = account('b', CLAUDE, Status::Ready, None);
    fresh.token = Some(AccountToken::new("sk-ant-oat01-fresh".into()));
    fresh.token_expires_at = Some(2_000);
    let s = store(vec![expired.clone(), fresh.clone()]);

    // At t=1000 (now >= token_expires_at), explicit list skips 'a' and selects 'b'.
    let picked = select_at(
        &[entry('a', CLAUDE), entry('b', CLAUDE)],
        &s,
        &no_pool(),
        Requester::Owner,
        false,
        |_| None,
        |_| false,
        1_000,
    )
    .expect("selects fresh account");
    assert_eq!(picked.account, id('b'));

    // Before expiry (t=999), 'a' is still selected.
    let before = select_at(
        &[entry('a', CLAUDE), entry('b', CLAUDE)],
        &s,
        &no_pool(),
        Requester::Owner,
        false,
        |_| None,
        |_| false,
        999,
    )
    .expect("selects before expiry");
    assert_eq!(before.account, id('a'));

    // Pool selection skips expired account 'a' in tier 1 and picks 'b' in tier 2.
    let pool = Pool {
        tiers: vec![vec![id('a')], vec![id('b')]],
    };
    let pooling = Pooling {
        pool: &pool,
        fallback: Fallback::None,
        compatible: &Provider::ALL,
        spread: 0,
        data_tier: DataTier::Private,
    };
    let from_pool_picked = select_at(
        &[Entry::Select(Default::default())],
        &s,
        &pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
        1_000,
    )
    .expect("pool skips expired Claude");
    assert_eq!(from_pool_picked.account, id('b'));

    // If only an expired Claude account exists in explicit list, refuse with OnHold.
    let err = select_at(
        &[entry('a', CLAUDE)],
        &store(vec![expired]),
        &no_pool(),
        Requester::Owner,
        false,
        |_| None,
        |_| false,
        1_000,
    )
    .unwrap_err();
    assert_eq!(err.0, Refusal::OnHold);
}

#[tokio::test]
async fn codex_broker_grant_and_model_policy_apply_model_and_effort() {
    let state = Arc::new(Mutex::new(sandbox_fake::State::default()));
    let client = sandbox_fake::client(&state);
    let grant = CodexBrokerGrant {
        url: "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
        ca_certificate: "-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n"
            .into(),
        refresh_token: format!("{}.{}.seed", id('b'), "a".repeat(32)),
    };
    assert!(grant.allowed(&id('b')));
    assert!(!grant.allowed(&id('c')));
    assert!(!format!("{grant:?}").contains(&grant.refresh_token));

    let make_deploy = |cmd: &str| {
        let mut agent_launch = launch();
        agent_launch["launch"]["command"] = json!(cmd);
        let mut req = buzz_backend_kubernetes::provider::parse(json!({
            "op": "deploy",
            "agent": agent_launch,
            "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "1".repeat(64)}},
        }))
        .unwrap();
        let wire::Request::Deploy(deploy) = &mut req else {
            unreachable!()
        };
        deploy.agent.env_vars.extend([
            ("BUZZ_ACP_MODEL".to_owned(), "stale-model".to_owned()),
            ("BUZZ_ACP_EFFORT_LEVEL".to_owned(), "low".to_owned()),
        ]);
        let target = Target::Managed {
            client: client.clone(),
            namespace: NS.into(),
            agent: agent().public_key(),
            owner: owner().public_key(),
            defaults: serde_json::Map::new(),
            env: BTreeMap::new(),
            gate: None,
        };
        (req, target)
    };

    // Codex broker grant with deep ModelPolicy injects BUZZ_ROUTED_CODEX_GRANT + model + effort.
    let policy = crate::model_policy::ModelPolicy::defaults();
    let resolved =
        crate::model_policy::resolve_target(None, Some(&policy), Some("deep"), Provider::Codex);
    let delivery = Delivery::Codex {
        key: "b".repeat(26),
        service_account: "claude-runner".into(),
        profile: "arn:aws:iam::000000000000:role/routed".into(),
        credential: CodexCredential::Grant(grant.clone()),
        model: resolved.model,
        effort: resolved.effort,
        policy_active: true,
        admission: Admission {
            owner: owner().public_key(),
            route: route('b', CODEX),
            worker: None,
            required_tier: DataTier::Private,
            login: None,
            grok_login: None,
            codex: None,
            codex_grant: Some(grant.clone()),
            claude_token: None,
        },
    };
    let (mut req, mut target) = make_deploy("claude-agent-acp");
    delivery.apply(&mut req, &mut target).unwrap();
    let Target::Managed { env, .. } = target else {
        unreachable!()
    };
    assert_eq!(env["BUZZ_ACP_MODEL"], "gpt-5.4");
    assert_eq!(env["BUZZ_ACP_EFFORT_LEVEL"], "high");
    assert_eq!(env[buzz_backend_kubernetes::CODEX_RUNNER], "1");
    assert!(!env.contains_key(buzz_backend_kubernetes::CODEX_LAUNCH_TOKEN));
    let decoded: CodexBrokerGrant =
        serde_json::from_str(&env[buzz_backend_kubernetes::CODEX_LAUNCH_GRANT]).unwrap();
    assert_eq!(decoded, grant);

    // Explicit route override wins over policy model while policy effort still applies.
    let explicit = crate::model_policy::resolve_target(
        Some("claude-opus-4-7"),
        Some(&policy),
        Some("standard"),
        Provider::Claude,
    );
    let claude_delivery = Delivery::Claude {
        key: "a".repeat(26),
        service_account: "claude-runner".into(),
        profile: "arn:aws:iam::000000000000:role/routed".into(),
        isolated: false,
        token: Some(AccountToken::new("sk-ant-oat01-synthetic".into())),
        model: explicit.model,
        effort: explicit.effort,
        policy_active: true,
        admission: Admission {
            owner: owner().public_key(),
            route: route('a', CLAUDE),
            worker: None,
            required_tier: DataTier::Private,
            login: None,
            grok_login: None,
            codex: None,
            codex_grant: None,
            claude_token: Some(AccountToken::new("sk-ant-oat01-synthetic".into())),
        },
    };
    let (mut req, mut target) = make_deploy("codex-acp");
    claude_delivery.apply(&mut req, &mut target).unwrap();
    let Target::Managed { env, .. } = target else {
        unreachable!()
    };
    assert_eq!(env["BUZZ_ACP_MODEL"], "claude-opus-4-7");
    assert_eq!(env["BUZZ_ACP_EFFORT_LEVEL"], "medium");
}

#[test]
fn provider_parse_display_serde_and_policy_invariants() {
    for (wire, expected, display, tool_readable, owner_only) in [
        ("claude", Provider::Claude, "Claude", true, false),
        ("codex", Provider::Codex, "Codex", true, false),
        ("gemini", Provider::Gemini, "Gemini", false, true),
        ("grok", Provider::Grok, "Grok", false, true),
    ] {
        assert_eq!(Provider::parse(wire), Some(expected));
        assert_eq!(expected.as_str(), wire);
        assert_eq!(expected.to_string(), wire);
        assert_eq!(expected.display_name(), display);
        assert_eq!(expected.tool_readable(), tool_readable);
        assert_eq!(expected.owner_only(), owner_only);
        assert!(expected.continues());
        assert_eq!(serde_json::to_value(expected).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<Provider>(json!(wire)).unwrap(),
            expected
        );
    }
    assert_eq!(Provider::parse(""), None);
    assert_eq!(Provider::parse("CLAUDE"), None);
    assert_eq!(Provider::parse("openai"), None);

    assert_eq!(
        harness_provider(Some("/usr/local/bin/claude-agent-acp")),
        Some(Provider::Claude)
    );
    assert_eq!(harness_provider(Some("codex-acp")), Some(Provider::Codex));
    assert_eq!(
        harness_provider(Some("/usr/local/bin/codex")),
        Some(Provider::Codex)
    );
    assert_eq!(
        harness_provider(Some("/usr/local/bin/agy")),
        Some(Provider::Gemini)
    );
    assert_eq!(
        harness_provider(Some("/usr/local/bin/grok")),
        Some(Provider::Grok)
    );
    assert_eq!(harness_provider(Some("unknown-bin")), None);
    assert_eq!(harness_provider(None), None);
}

#[tokio::test]
async fn grok_delivery_admission_live_route_and_cross_provider_scrubbing() {
    use crate::work_accounts::GrokLogin;
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let valid_b64 = STANDARD
        .encode(json!({"https://auth.x.ai::user-1": {"key": "xai-synthetic-1"}}).to_string());
    let rotated_b64 = STANDARD
        .encode(json!({"https://auth.x.ai::user-1": {"key": "xai-synthetic-2"}}).to_string());
    let login = GrokLogin::new(valid_b64.clone());
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let make_deploy = |cmd: &str| {
        let mut agent_launch = launch();
        agent_launch["launch"]["command"] = json!(cmd);
        let req = buzz_backend_kubernetes::provider::parse(json!({
            "op": "deploy",
            "agent": agent_launch,
            "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "1".repeat(64)}},
        }))
        .unwrap();
        let target = Target::Managed {
            client: client.clone(),
            namespace: NS.into(),
            agent: agent().public_key(),
            owner: owner().public_key(),
            defaults: serde_json::Map::new(),
            env: BTreeMap::new(),
            gate: None,
        };
        (req, target)
    };

    // Shared requesters are refused for Grok even when isolated.
    assert!(!serves(Requester::Shared, Provider::Grok, true));
    assert!(serves(Requester::Owner, Provider::Grok, false));

    // Delivery::Grok sets grok command, GROK_LAUNCH_LOGIN, grok_account, and scrubs xAI/Grok/profile vars.
    let grok_delivery = Delivery::Grok {
        key: "g".repeat(26),
        login: login.clone(),
        model: Some("grok-4.6".into()),
        effort: Some("high".into()),
        policy_active: true,
        admission: Admission {
            owner: owner().public_key(),
            route: route('g', "grok"),
            worker: None,
            required_tier: DataTier::Public,
            login: None,
            grok_login: Some(login.clone()),
            codex: None,
            codex_grant: None,
            claude_token: None,
        },
    };
    let (mut req, mut target) = make_deploy("claude-agent-acp");
    if let wire::Request::Deploy(ref mut deploy) = req {
        deploy
            .agent
            .env_vars
            .insert("XAI_API_KEY".into(), "xai-leaked".into());
        deploy
            .agent
            .env_vars
            .insert("GROK_HOME".into(), "/tmp/evil".into());
    }
    grok_delivery.apply(&mut req, &mut target).unwrap();
    let Target::Managed { env, defaults, .. } = target else {
        unreachable!()
    };
    assert_eq!(env[buzz_backend_kubernetes::GROK_LAUNCH_LOGIN], valid_b64);
    assert_eq!(env["BUZZ_ACP_MODEL"], "grok-4.6");
    assert_eq!(env["BUZZ_ACP_EFFORT_LEVEL"], "high");
    assert_eq!(defaults["grok_account"], "g".repeat(26));
    assert!(!env.contains_key("XAI_API_KEY"));
    assert!(!env.contains_key("GROK_HOME"));
    if let wire::Request::Deploy(ref deploy) = req {
        assert!(!deploy.agent.env_vars.contains_key("XAI_API_KEY"));
        assert!(!deploy.agent.env_vars.contains_key("GROK_HOME"));
        assert_eq!(
            deploy.agent.launch.as_ref().unwrap().command.as_deref(),
            Some("/usr/local/bin/grok")
        );
    }

    // Cross-provider Delivery::Claude from a Grok harness strips XAI_*/GROK_*/GROK_LAUNCH_LOGIN.
    let claude_delivery = Delivery::Claude {
        key: "a".repeat(26),
        service_account: "claude-runner".into(),
        profile: "arn:aws:iam::000000000000:role/routed".into(),
        isolated: false,
        token: None,
        model: None,
        effort: None,
        policy_active: false,
        admission: Admission {
            owner: owner().public_key(),
            route: route('a', CLAUDE),
            worker: None,
            required_tier: DataTier::Private,
            login: None,
            grok_login: None,
            codex: None,
            codex_grant: None,
            claude_token: None,
        },
    };
    let (mut req, mut target) = make_deploy("grok");
    if let wire::Request::Deploy(ref mut deploy) = req {
        deploy
            .agent
            .env_vars
            .insert("XAI_API_KEY".into(), "xai-leak".into());
        deploy
            .agent
            .env_vars
            .insert("GROK_HOME".into(), "/tmp/grok".into());
        deploy.agent.env_vars.insert(
            buzz_backend_kubernetes::GROK_LAUNCH_LOGIN.into(),
            valid_b64.clone(),
        );
    }
    claude_delivery.apply(&mut req, &mut target).unwrap();
    if let wire::Request::Deploy(ref deploy) = req {
        assert!(!deploy.agent.env_vars.contains_key("XAI_API_KEY"));
        assert!(!deploy.agent.env_vars.contains_key("GROK_HOME"));
        assert!(!deploy
            .agent
            .env_vars
            .contains_key(buzz_backend_kubernetes::GROK_LAUNCH_LOGIN));
    }

    // Admission re-check fails when grok_login rotates out from under the launch.
    let mut grok_acct = account('g', "grok", Status::Ready, None);
    grok_acct.grok_login = Some(login.clone());
    Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![grok_acct],
        Pool::default(),
    )
    .await
    .unwrap();
    let admission = Admission {
        owner: owner().public_key(),
        route: route('g', "grok"),
        worker: None,
        required_tier: DataTier::Public,
        login: None,
        grok_login: Some(login),
        codex: None,
        codex_grant: None,
        claude_token: None,
    };
    admission.admit(&client, NS).await.unwrap();
    let mut store = Store::load(client.clone(), NS, admission.owner)
        .await
        .unwrap();
    store.accounts[0].grok_login = Some(GrokLogin::new(rotated_b64));
    Store::write(
        client.clone(),
        NS,
        admission.owner,
        &store.revision,
        store.accounts,
        store.pool,
    )
    .await
    .unwrap();
    assert!(admission.admit(&client, NS).await.is_err());

    // live_route recognizes GROK_ACCOUNT_LABEL on a live Sandbox.
    let channel = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
    let root = "ab".repeat(32);
    let agent_hex = agent().public_key().to_hex();
    let sb = serde_json::from_value::<kube::core::DynamicObject>(json!({
        "apiVersion": "agents.x-k8s.io/v1alpha1",
        "kind": "Sandbox",
        "metadata": {
            "name": "s-grok",
            "namespace": NS,
            "labels": {
                "sandbox.voltage.cloud/agent-pubkey": &agent_hex[..32],
            },
            "annotations": {
                buzz_backend_kubernetes::lifecycle::ANNOTATION_PUBKEY_FULL: agent_hex,
                buzz_backend_kubernetes::lifecycle::CHANNEL: channel,
                buzz_backend_kubernetes::lifecycle::THREAD: root,
            }
        },
        "spec": {
            "podTemplate": {
                "metadata": {
                    "labels": {
                        buzz_backend_kubernetes::GROK_ACCOUNT_LABEL: "g".repeat(26),
                    }
                }
            }
        }
    }))
    .unwrap();
    let sandboxes: kube::Api<kube::core::DynamicObject> = kube::Api::namespaced_with(
        client.clone(),
        NS,
        &buzz_backend_kubernetes::lifecycle::sandbox_resource(),
    );
    sandboxes
        .create(&kube::api::PostParams::default(), &sb)
        .await
        .unwrap();
    assert_eq!(
        live_route(&client, NS, (agent().public_key(), channel, &root))
            .await
            .unwrap(),
        Some(Some("g".repeat(26)))
    );
}

#[tokio::test]
async fn data_tier_blocks_public_only_grok_on_private_workers_across_selection_pins_and_admission()
{
    use crate::work_accounts::GrokLogin;
    use base64::{engine::general_purpose::STANDARD, Engine};

    let valid_b64 = STANDARD.encode(r#"{"access_token":"grok-dt-token"}"#);
    let login = GrokLogin::new(valid_b64);

    let mut grok_public = account('g', "grok", Status::Ready, None);
    grok_public.grok_login = Some(login.clone());
    assert_eq!(grok_public.effective_max_data_tier(), DataTier::Public);

    let codex_private = account('c', "codex", Status::Ready, None);
    assert_eq!(codex_private.effective_max_data_tier(), DataTier::Private);

    let mut store = Store {
        accounts: vec![grok_public.clone(), codex_private.clone()],
        pool: Pool {
            tiers: vec![vec![grok_public.id.clone(), codex_private.id.clone()]],
        },
        ..Default::default()
    };

    // 1. Private worker with explicit [grok] list refuses with DataTierDenied.
    let private_pooling = Pooling {
        pool: &store.pool,
        fallback: Fallback::None,
        compatible: &Provider::ALL,
        spread: 0,
        data_tier: DataTier::Private,
    };
    let err = select(
        &[Entry::from(route('g', "grok"))],
        &store,
        &private_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap_err();
    assert_eq!(err.0, Refusal::DataTierDenied);

    // 2. Private worker with [grok, codex] skips public-only Grok and picks Codex.
    let picked = select(
        &[
            Entry::from(route('g', "grok")),
            Entry::from(route('c', "codex")),
        ],
        &store,
        &private_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap();
    assert_eq!(picked.account, codex_private.id);

    // 3. Private worker selecting Grok from pool refuses with DataTierDenied.
    let err = select(
        &[Entry::Select(
            buzz_session_control::work_accounts::PoolEntry {
                select: Selector {
                    provider: Some("grok".into()),
                    model: None,
                },
            },
        )],
        &store,
        &private_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap_err();
    assert_eq!(err.0, Refusal::DataTierDenied);

    // 4. Public worker selecting Grok succeeds.
    let public_pooling = Pooling {
        data_tier: DataTier::Public,
        ..private_pooling
    };
    let picked_public = select(
        &[Entry::from(route('g', "grok"))],
        &store,
        &public_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap();
    assert_eq!(picked_public.account, grok_public.id);

    // 5. Confidential worker refuses default Private Codex until explicitly elevated.
    let confidential_pooling = Pooling {
        data_tier: DataTier::Confidential,
        ..private_pooling
    };
    let err = select(
        &[Entry::from(route('c', "codex"))],
        &store,
        &confidential_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap_err();
    assert_eq!(err.0, Refusal::DataTierDenied);

    store.accounts[1].max_data_tier = Some(DataTier::Confidential);
    let picked_conf = select(
        &[Entry::from(route('c', "codex"))],
        &store,
        &confidential_pooling,
        Requester::Owner,
        false,
        |_| None,
        |_| false,
    )
    .unwrap();
    assert_eq!(picked_conf.account, codex_private.id);

    // 6. Existing Grok pin fails closed when worker tier is raised to Private, and
    // Admission::admit fails closed when account max_data_tier is lowered mid-launch.
    let state = Arc::new(Mutex::new(sandbox_fake::State::default()));
    let client = sandbox_fake::client(&state);
    let mut grok_elevated = grok_public.clone();
    grok_elevated.max_data_tier = Some(DataTier::Private);
    Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![grok_elevated],
        Pool::default(),
    )
    .await
    .unwrap();
    let admission = Admission {
        owner: owner().public_key(),
        route: route('g', "grok"),
        worker: None,
        required_tier: DataTier::Private,
        login: None,
        grok_login: Some(login),
        codex: None,
        codex_grant: None,
        claude_token: None,
    };
    admission.admit(&client, NS).await.unwrap();

    // Lower Grok account back to provider default (Public) -> Admission refuses.
    let mut live_store = Store::load(client.clone(), NS, admission.owner)
        .await
        .unwrap();
    live_store.accounts[0].max_data_tier = None;
    Store::write(
        client.clone(),
        NS,
        admission.owner,
        &live_store.revision,
        live_store.accounts,
        live_store.pool,
    )
    .await
    .unwrap();
    let err = admission.admit(&client, NS).await.unwrap_err().to_string();
    assert!(
        err.contains("work_account_data_tier_denied"),
        "expected work_account_data_tier_denied, got: {err}"
    );
}

#[tokio::test]
async fn data_tier_enforced_across_pinned_resolve_deliver_admission_worker_tier_and_deploy() {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let mut grok = account('g', "grok", Status::Ready, None);
    let login = crate::work_accounts::GrokLogin::new(
        STANDARD.encode(r#"{"access_token":"grok-tier-seam-tok","refresh_token":"grok-rt"}"#),
    );
    grok.grok_login = Some(login.clone());
    let codex = account('c', "codex", Status::Ready, Some("org-c"));

    let state = routed(vec![grok.clone(), codex.clone()], vec![route('g', "grok")]).await;
    let client = sandbox_fake::client(&state);
    let reg_name = Registration::name(owner().public_key(), agent().public_key(), RELAY);

    // Helper to update worker data_tier via owner work_accounts op.
    let set_worker_tier = |tier: Option<&'static str>| {
        let state = state.clone();
        let reg_name = reg_name.clone();
        async move {
            let rev = state.lock().unwrap().secrets[&reg_name]["metadata"]["resourceVersion"]
                .as_str()
                .unwrap()
                .to_owned();
            let req: Op = serde_json::from_value(json!({
                "action": "set_data_tier",
                "agent": agent().public_key(),
                "relay": RELAY,
                "revision": rev,
                "data_tier": tier,
            }))
            .unwrap();
            let reply = req
                .run(sandbox_fake::client(&state), NS, owner().public_key(), true)
                .await;
            assert_eq!(reply["ok"], true, "set_data_tier failed: {reply}");
        }
    };

    // 1. Lower worker to Public: resolve pins Grok, deliver succeeds, and
    //    agent-signed deploy (plan_provider_deploy) succeeds.
    set_worker_tier(Some("public")).await;

    let mut saved =
        Registration::new(owner().public_key(), agent().public_key(), launch()).unwrap();
    saved.set_routes(vec![entry('g', "grok")], Default::default());
    saved.data_tier = Some(DataTier::Public);

    let event = mention(vec![]);
    let scope = json!({"channel_id": CHANNEL, "thread_root": event.id.to_hex()});
    let mut bound = None;
    let pinned_grok = resolve_binding_with_apps(
        &client,
        NS,
        &policy(),
        None,
        &saved,
        &scope,
        Requester::Owner,
        None,
        &mut bound,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pinned_grok.route.account, grok.id);

    let delivered = deliver(&client, NS, &policy(), &saved, &scope, &pinned_grok)
        .await
        .unwrap();
    let Delivery::Grok { admission, .. } = delivered else {
        panic!("expected Grok delivery");
    };
    admission.admit(&client, NS).await.unwrap();

    // Agent-signed deploy on Public worker succeeds.
    let deploy_req = {
        let req = buzz_backend_kubernetes::provider::parse(json!({
            "op": "deploy",
            "agent": launch(),
            "provider_config": {"sandbox": {"channel_id": CHANNEL, "thread_root": "d".repeat(64)}}
        }))
        .unwrap();
        let buzz_backend_kubernetes::wire::Request::Deploy(d) = req else {
            panic!()
        };
        d
    };
    let deploy_plan =
        plan_provider_deploy(&client, NS, &policy(), owner().public_key(), &deploy_req)
            .await
            .unwrap();
    assert!(matches!(deploy_plan.delivery, Some(Delivery::Grok { .. })));

    // 2. Raise worker tier back to Private (None):
    //    - In-flight Admission captured under Public MUST now refuse via live Registration re-read!
    set_worker_tier(None).await;
    let admit_err = admission.admit(&client, NS).await.unwrap_err().to_string();
    assert!(
        admit_err.contains("work_account_data_tier_denied"),
        "expected live worker tier raise to block in-flight admission, got: {admit_err}"
    );

    //    - Existing Grok pin refuses in resolve_binding_with_apps -> pinned().
    saved.data_tier = None;
    let mut bound = None;
    let pin_err = resolve_binding_with_apps(
        &client,
        NS,
        &policy(),
        None,
        &saved,
        &scope,
        Requester::Owner,
        None,
        &mut bound,
    )
    .await
    .unwrap_err();
    assert_eq!(pin_err["code"], "work_account_data_tier_denied");

    //    - deliver() itself refuses public-only Grok for a Private worker.
    let deliver_err = deliver(&client, NS, &policy(), &saved, &scope, &pinned_grok)
        .await
        .unwrap_err();
    assert_eq!(deliver_err["code"], "work_account_data_tier_denied");

    //    - Agent-signed deploy on the now-Private worker refuses Grok with DataTierDenied.
    let deploy_err =
        plan_provider_deploy(&client, NS, &policy(), owner().public_key(), &deploy_req)
            .await
            .err()
            .expect("Private worker must refuse public-only Grok deploy");
    assert_eq!(deploy_err["code"], "work_account_data_tier_denied");

    // 3. Automatic worker: deploy_setting surfaces data_tier, and exhausted-pin
    //    repin when the automatic pool is emptied by tier_blocked returns
    //    work_account_data_tier_denied (not AutoUnavailable).
    let auto_state: sandbox_fake::Shared = Arc::new(Mutex::new(Default::default()));
    let auto_client = sandbox_fake::client(&auto_state);
    Registration::new(owner().public_key(), agent().public_key(), launch())
        .unwrap()
        .save(auto_client.clone(), NS)
        .await
        .unwrap();
    let mut codex_priv = codex.clone();
    codex_priv.max_data_tier = Some(DataTier::Private);
    Store::write(
        auto_client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![codex_priv.clone(), grok.clone()],
        Pool {
            tiers: vec![vec![codex_priv.id.clone(), grok.id.clone()]],
        },
    )
    .await
    .unwrap();
    let auto_rev = || {
        auto_state.lock().unwrap().secrets[&reg_name]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let set_auto: Op = serde_json::from_value(json!({
        "action": "set_mode",
        "agent": agent().public_key(),
        "relay": RELAY,
        "revision": auto_rev(),
        "mode": "auto",
    }))
    .unwrap();
    assert_eq!(
        crate::auto_routing::run(
            set_auto,
            auto_client.clone(),
            NS,
            owner().public_key(),
            &policy()
        )
        .await["ok"],
        true
    );
    let set_priv: Op = serde_json::from_value(json!({
        "action": "set_data_tier",
        "agent": agent().public_key(),
        "relay": RELAY,
        "revision": auto_rev(),
        "data_tier": "private",
    }))
    .unwrap();
    assert_eq!(
        set_priv
            .run(auto_client.clone(), NS, owner().public_key(), true)
            .await["ok"],
        true
    );
    let auto_api: Api<Secret> = Api::namespaced(auto_client.clone(), NS);
    let ds = deploy_setting(&auto_api, owner().public_key(), agent().public_key(), RELAY)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ds.3, Some(DataTier::Private));

    let load_auto_reg = || {
        let auto_api = auto_api.clone();
        let reg_name = reg_name.clone();
        async move {
            let secret = auto_api.get(&reg_name).await.unwrap();
            let mut reg = serde_json::from_slice::<Registration>(
                &secret.data.as_ref().unwrap()[crate::mobile_launch::DATA_KEY].0,
            )
            .unwrap();
            reg.mode = crate::auto_routing::setting_of(&secret, &reg).unwrap();
            reg
        }
    };
    let auto_reg_priv = load_auto_reg().await;
    let repin_event = mention(vec![]);
    let repin_scope = json!({"channel_id": CHANNEL, "thread_root": repin_event.id.to_hex()});
    let mut bound = None;
    let first_pin = resolve_binding_with_apps(
        &auto_client,
        NS,
        &policy(),
        None,
        &auto_reg_priv,
        &repin_scope,
        Requester::Owner,
        None,
        &mut bound,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first_pin.route.account, codex_priv.id);

    // Exhaust the pinned Codex account AND raise worker tier to Confidential
    // so the automatic pool becomes empty solely due to tier_blocked.
    mark(&auto_state, &codex_priv.id).await;
    let set_conf: Op = serde_json::from_value(json!({
        "action": "set_data_tier",
        "agent": agent().public_key(),
        "relay": RELAY,
        "revision": auto_rev(),
        "data_tier": "confidential",
    }))
    .unwrap();
    assert_eq!(
        set_conf
            .run(auto_client.clone(), NS, owner().public_key(), true)
            .await["ok"],
        true
    );
    let auto_reg_conf = load_auto_reg().await;
    let mut bound = None;
    let repin_err = resolve_binding_with_apps(
        &auto_client,
        NS,
        &policy(),
        None,
        &auto_reg_conf,
        &repin_scope,
        Requester::Owner,
        None,
        &mut bound,
    )
    .await
    .unwrap_err();
    assert_eq!(repin_err["code"], "work_account_data_tier_denied");
}
