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
        codex_worker: (provider == "codex" && status == Status::Ready).then(|| {
            crate::work_accounts::CodexWorker::Active(
                serde_json::from_value(json!("at-fixture")).unwrap(),
            )
        }),
        claude_worker: None,
        token: None,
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
fn store(accounts: Vec<Stored>) -> Store {
    Store {
        accounts,
        pool: Pool::default(),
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
        select(&routes, &accounts, Requester::Owner, false, none, a_busy).unwrap(),
        route('b', "claude")
    );
    assert_eq!(
        select(&routes, &accounts, Requester::Owner, false, none, |_| true),
        Err((Refusal::Busy, None))
    );
    let b_out = |account: &str| (account == id('b')).then_some(Some(70));
    assert_eq!(
        select(&routes, &accounts, Requester::Owner, false, b_out, a_busy),
        Err((Refusal::Busy, None))
    );
    // A exhausted, B revoked: the walk stops at B.
    let a_out = |account: &str| (account == id('a')).then_some(Some(70));
    let revoked = store(vec![
        ready('a'),
        account('b', "claude", Status::Revoked, None),
    ]);
    assert_eq!(
        select(&routes, &revoked, Requester::Owner, false, a_out, |_| false),
        Err((Refusal::Revoked, Some(2)))
    );
    // A busy, B on hold: the walk stops at B.
    let on_hold = store(vec![
        ready('a'),
        account('b', "claude", Status::OnHold, None),
    ]);
    assert_eq!(
        select(&routes, &on_hold, Requester::Owner, false, none, a_busy),
        Err((Refusal::OnHold, Some(2)))
    );
}

#[test]
fn a_pool_selector_is_refused_until_phase_three() {
    let ready_a = account('a', "codex", Status::Ready, None);
    let none = |_: &str| None;
    let selector = Entry::Select(PoolEntry {
        select: Selector {
            provider: Some("claude".into()),
            model: None,
        },
    });
    // A selector the walk reaches refuses the launch with a fixed reason.
    assert_eq!(
        select(
            std::slice::from_ref(&selector),
            &store(vec![ready_a.clone()]),
            Requester::Owner,
            false,
            none,
            |_| false
        ),
        Err((Refusal::SelectorPending, Some(1)))
    );
    let exhausted = |_: &str| Some(None);
    assert_eq!(
        select(
            &[entry('a', "codex"), selector.clone()],
            &store(vec![ready_a.clone()]),
            Requester::Owner,
            false,
            exhausted,
            |_| false
        ),
        Err((Refusal::SelectorPending, Some(2)))
    );
    // An account entry before it still routes.
    assert_eq!(
        select(
            &[entry('a', "codex"), selector],
            &store(vec![ready_a]),
            Requester::Owner,
            false,
            none,
            |_| false
        )
        .unwrap(),
        route('a', "codex")
    );
    let reply = Refusal::SelectorPending.reply(Some(1));
    assert_eq!(reply["code"], "work_account_selector_unsupported");
    assert_eq!(reply["retryable"], false);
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
        limit: "usage_limit".into(),
        until: now + 3600,
    };
    let claimed = crate::marks::claim(
        &sandbox_fake::client(state),
        NS,
        owner().public_key(),
        account,
        mark,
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

    let owner = resolve_as(&state, routes, &event, Requester::Owner).await;
    assert_eq!(owner.unwrap_err()["code"], "work_account_provider_mismatch");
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
    for provider in [CLAUDE, "codex"] {
        assert!(serves(Requester::Owner, provider, false));
        assert!(!serves(Requester::Shared, provider, false), "{provider}");
        assert!(serves(Requester::Shared, provider, true), "{provider}");
    }
    assert!(serves(Requester::Owner, GEMINI, false));
    assert!(!serves(Requester::Shared, GEMINI, false));
    assert!(!serves(Requester::Shared, GEMINI, true));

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
    assert_eq!(
        shared.unwrap_err()["code"],
        "work_account_provider_mismatch"
    );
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
        Some((Some(Setting::Default), Some(Setting::Default)))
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
        login: None,
        codex: Some(serde_json::from_value(json!("at-fixture")).unwrap()),
        claude: None,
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

#[tokio::test]
async fn claude_token_admission_rechecks_the_worker_credential_and_does_not_hold_volume() {
    let mut claude = account('a', CLAUDE, Status::Ready, None);
    claude.claude_worker = Some(crate::work_accounts::ClaudeWorker::Active(
        serde_json::from_value(json!("sk-ant-oat01-fixture")).unwrap(),
    ));
    let state = routed(vec![claude], vec![route('a', CLAUDE)]).await;
    let client = sandbox_fake::client(&state);
    let admission = Admission {
        owner: owner().public_key(),
        route: route('a', CLAUDE),
        login: None,
        codex: None,
        claude: Some(serde_json::from_value(json!("sk-ant-oat01-fixture")).unwrap()),
    };
    admission.admit(&client, NS).await.unwrap();

    // A token-backed Claude Pod with a populated spec and no claude-account PVC does not hold the volume.
    let token_pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "tok-pod", "labels": {buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: "a".repeat(26)}},
        "spec": {"containers": [{"name": "agent", "image": "x"}], "volumes": [{"name": "workspace", "emptyDir": {}}]},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    assert_eq!(held_key(&token_pod, None), None);

    // A legacy PVC-backed Claude Pod mounting claude-account-<key> still holds the volume.
    let vol_pod: Pod = serde_json::from_value(json!({
        "metadata": {"name": "vol-pod", "labels": {buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL: "a".repeat(26)}},
        "spec": {"containers": [{"name": "agent", "image": "x"}],
            "volumes": [{"name": "claude-account", "persistentVolumeClaim": {"claimName": format!("claude-account-{}", "a".repeat(26))}}]},
        "status": {"phase": "Running"}
    }))
    .unwrap();
    assert_eq!(held_key(&vol_pod, None), Some("a".repeat(26)));

    // Changing or revoking the stored Claude worker token fails admission.
    let mut store = Store::load(client.clone(), NS, admission.owner)
        .await
        .unwrap();
    store.accounts[0].claude_worker = Some(crate::work_accounts::ClaudeWorker::Active(
        serde_json::from_value(json!("sk-ant-oat01-replaced")).unwrap(),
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
