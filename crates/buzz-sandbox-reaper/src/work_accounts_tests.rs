use super::*;
use buzz_backend_kubernetes::sandbox_fake;
use nostr::{nips::nip19::ToBech32, Keys};
use std::sync::{Arc, Mutex};

const RELAY: &str = "wss://relay.example.invalid";
const NS: &str = "buzz-agent-staging-dev";

fn owner() -> Keys {
    Keys::parse(&"33".repeat(32)).unwrap()
}
fn agent() -> Keys {
    Keys::parse(&"22".repeat(32)).unwrap()
}

async fn call(state: &sandbox_fake::Shared, request: Value, enabled: bool) -> Value {
    let request: Request = serde_json::from_value(request).unwrap();
    request
        .run(
            sandbox_fake::client(state),
            NS,
            owner().public_key(),
            enabled,
        )
        .await
}

fn fresh() -> sandbox_fake::Shared {
    Arc::new(Mutex::new(Default::default()))
}

#[tokio::test]
async fn disabled_routing_lists_nothing_and_refuses_every_write() {
    let state = fresh();
    let listed = call(&state, json!({"action":"list"}), false).await;
    assert_eq!(
        listed,
        json!({"ok":true,"enabled":false,"revision":"","accounts":[]})
    );
    let connect = json!({"action":"connect","revision":"","provider":"codex","alias":"A"});
    assert_eq!(
        call(&state, connect, false).await["code"],
        "work_accounts_disabled"
    );
    assert!(state.lock().unwrap().secrets.is_empty());
}

#[tokio::test]
async fn connect_rename_and_revoke_keep_the_immutable_id() {
    let state = fresh();
    let listed = call(&state, json!({"action":"list"}), true).await;
    assert_eq!(listed["revision"], "");
    let connected = call(
        &state,
        json!({"action":"connect","revision":"","provider":"codex","alias":"Voltage A"}),
        true,
    )
    .await;
    let account = &connected["accounts"][0];
    let id = account["id"].as_str().unwrap().to_owned();
    assert!(buzz_session_control::work_accounts::is_account_id(&id));
    assert_eq!(account["status"], "pending");
    assert_eq!(account["org"], Value::Null);
    // A second account with the same alias is a different account.
    let revision = connected["revision"].as_str().unwrap().to_owned();
    let second = call(
        &state,
        json!({"action":"connect","revision":revision,"provider":"codex","alias":"Voltage A"}),
        true,
    )
    .await;
    let second_id = second["accounts"][1]["id"].as_str().unwrap().to_owned();
    assert_ne!(second_id, id);
    // A stale revision conflicts and writes nothing.
    let stale = call(
        &state,
        json!({"action":"rename","revision":revision,"account":id,"alias":"B"}),
        true,
    )
    .await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    let revision = second["revision"].as_str().unwrap().to_owned();
    let renamed = call(
        &state,
        json!({"action":"rename","revision":revision,"account":id,"alias":"Voltage B"}),
        true,
    )
    .await;
    assert_eq!(renamed["accounts"][0]["id"], id.as_str());
    assert_eq!(renamed["accounts"][0]["alias"], "Voltage B");
    let revision = renamed["revision"].as_str().unwrap().to_owned();
    let revoked = call(
        &state,
        json!({"action":"revoke","revision":revision,"account":id}),
        true,
    )
    .await;
    assert_eq!(revoked["accounts"][0]["status"], "revoked");
    // Unsupported providers and spoofing aliases are refused.
    let revision = revoked["revision"].as_str().unwrap().to_owned();
    for (provider, alias) in [("unknown", "G"), ("codex", "a\u{202e}b"), ("codex", "")] {
        let reply = call(
            &state,
            json!({"action":"connect","revision":revision,
            "provider":provider,"alias":alias}),
            true,
        )
        .await;
        assert_eq!(reply["code"], "invalid_work_accounts");
    }
    // The client never sees a credential or a field it cannot validate.
    let listed = call(&state, json!({"action":"list"}), true).await;
    for account in listed["accounts"].as_array().unwrap() {
        let keys: Vec<&String> = account.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["alias", "id", "org", "provider", "status"]);
    }
}

#[tokio::test]
async fn gemini_enrollment_applies_the_fixed_domain_and_never_returns_the_login() {
    let state = fresh();
    let added = call(
        &state,
        json!({"action":"connect","revision":"","provider":"gemini","alias":"Team"}),
        true,
    )
    .await;
    let account = &added["accounts"][0]["id"];
    let revision = &added["revision"];
    let login = |email: &str, method: &str| {
        STANDARD.encode(
            json!({
                "auth_method": method, "id_token_email": email,
                "token": {"refresh_token": "synthetic-sign-in"}
            })
            .to_string(),
        )
    };
    let enroll = |login: &str| {
        json!({
            "action":"enroll_gemini", "account":account, "revision":revision, "login":login
        })
    };
    for login in [
        login("dev@gmail.com", "consumer"),
        login("dev@voltage.cloud", "adc"),
    ] {
        let refused = call(&state, enroll(&login), true).await;
        assert_eq!(refused["code"], "invalid_work_accounts");
    }
    let login = login("dev@voltage.cloud", "consumer");
    state.lock().unwrap().fail_secret_updates = 1;
    let failed = call(&state, enroll(&login), true).await;
    assert_eq!(failed["ok"], false);
    let unchanged = Store::load(sandbox_fake::client(&state), NS, owner().public_key())
        .await
        .unwrap();
    assert!(unchanged.accounts[0].gemini_login.is_none());
    let accepted = call(&state, enroll(&login), true).await;
    assert_eq!(accepted["accounts"][0]["status"], "ready");
    assert!(!accepted.to_string().contains(&login));
    let stored = Store::load(sandbox_fake::client(&state), NS, owner().public_key())
        .await
        .unwrap();
    assert_eq!(
        stored.accounts[0].gemini_login.as_ref().unwrap().value(),
        login
    );
    assert!(!format!("{stored:?}").contains(&login));
    let revoked = call(
        &state,
        json!({"action":"revoke","account":account,"revision":accepted["revision"]}),
        true,
    )
    .await;
    assert_eq!(revoked["accounts"][0]["status"], "revoked");
    let stored = Store::load(sandbox_fake::client(&state), NS, owner().public_key())
        .await
        .unwrap();
    assert!(stored.accounts[0].gemini_login.is_none());
}

#[tokio::test]
async fn assign_checks_accounts_revision_and_shows_differing_pins() {
    let state = fresh();
    let client = sandbox_fake::client(&state);
    let launch = json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "launch": {"command": "codex-acp", "args": [], "owner_pubkey": owner().public_key()}});
    Registration::new(owner().public_key(), agent().public_key(), launch)
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    let connected = call(
        &state,
        json!({"action":"connect","revision":"","provider":"codex","alias":"A"}),
        true,
    )
    .await;
    let a = connected["accounts"][0]["id"].as_str().unwrap().to_owned();
    let read = call(
        &state,
        json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        true,
    )
    .await;
    assert_eq!(read["routes"], json!([]));
    let revision = read["revision"].as_str().unwrap().to_owned();
    let assign = |routes: Value, revision: &str| {
        json!({"action":"assign",
        "agent":agent().public_key(),"relay":RELAY,"revision":revision,"routes":routes})
    };
    // Unknown account, wrong provider, duplicate entry, and too many entries.
    let unknown = format!("wa_{}", "q".repeat(26));
    for routes in [
        json!([{"provider":"codex","account":unknown}]),
        json!([{"provider":"claude","account":a}]),
        json!([{"provider":"codex","account":a},{"provider":"codex","account":a}]),
    ] {
        let reply = call(&state, assign(routes, &revision), true).await;
        assert_eq!(reply["code"], "invalid_work_accounts", "{reply}");
    }
    let routes = json!([{"provider":"codex","account":a,"model":"gpt-5.5"}]);
    let assigned = call(&state, assign(routes.clone(), &revision), true).await;
    assert_eq!(assigned["routes"], routes);
    // A retried apply whose response was lost succeeds; another stale one conflicts.
    let retried = call(&state, assign(routes.clone(), &revision), true).await;
    assert_eq!(retried["routes"], routes);
    let stale = call(&state, assign(json!([]), &revision), true).await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    // A thread pinned to another account than entry 1 is shown.
    let other = format!("wa_{}", "r".repeat(26));
    let pin = crate::routing::Pin {
        version: 1,
        owner: owner().public_key(),
        agent: agent().public_key(),
        relay: RELAY.into(),
        channel_id: "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10".into(),
        thread_root: "f".repeat(64),
        provider: "codex".into(),
        account: other.clone(),
        model: None,
        reason: "first_launch".into(),
        apps: Default::default(),
        pinned_at: 1,
    };
    let name = crate::routing::pin_name(
        owner().public_key(),
        agent().public_key(),
        RELAY,
        &pin.channel_id,
        &pin.thread_root,
    );
    let worker_label =
        crate::routing::worker_key(owner().public_key(), agent().public_key(), RELAY);
    let mut secret = Secret::default();
    secret.metadata.name = Some(name);
    secret.metadata.namespace = Some(NS.into());
    secret.metadata.labels = Some(BTreeMap::from([
        (crate::routing::PIN_LABEL.into(), "v1".into()),
        (crate::routing::PIN_WORKER_LABEL.into(), worker_label),
    ]));
    secret.string_data = Some(BTreeMap::from([(
        "pin.json".into(),
        serde_json::to_string(&pin).unwrap(),
    )]));
    Api::<Secret>::namespaced(client.clone(), NS)
        .create(&PostParams::default(), &secret)
        .await
        .unwrap();
    let read = call(
        &state,
        json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        true,
    )
    .await;
    assert_eq!(
        read["pins"],
        json!([{"channel_id": pin.channel_id, "thread_root": pin.thread_root,
        "provider":"codex","account":other}])
    );
    // Clearing the list restores an unrouted worker.
    let revision = read["revision"].as_str().unwrap().to_owned();
    let cleared = call(&state, assign(json!([]), &revision), true).await;
    assert_eq!(cleared["routes"], json!([]));
    assert_eq!(cleared["pins"], json!([]));
}

#[tokio::test]
async fn pool_tiers_and_list_policy_are_stored_and_checked() {
    let state = fresh();
    let client = sandbox_fake::client(&state);
    let launch = json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "launch": {"command": "codex-acp", "args": [], "owner_pubkey": owner().public_key()}});
    Registration::new(owner().public_key(), agent().public_key(), launch)
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    let mut revision = String::new();
    let mut ids = Vec::new();
    for (provider, alias) in [("codex", "A"), ("claude", "B"), ("codex", "C")] {
        let reply = call(
            &state,
            json!({"action":"connect","revision":revision,"provider":provider,"alias":alias}),
            true,
        )
        .await;
        revision = reply["revision"].as_str().unwrap().to_owned();
        ids.push(
            reply["accounts"][ids.len()]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let listed = call(&state, json!({"action":"list"}), true).await;
    assert_eq!(listed["pool"], json!({"tiers": []}));
    let pool =
        |tiers: Value, revision: &str| json!({"action":"pool","revision":revision,"tiers":tiers});
    // Unknown, duplicate, and empty-tier pools are refused.
    let unknown = format!("wa_{}", "q".repeat(26));
    for tiers in [json!([[unknown]]), json!([[a], [a]]), json!([[a], []])] {
        let reply = call(&state, pool(tiers, &revision), true).await;
        assert_eq!(reply["code"], "invalid_work_accounts", "{reply}");
    }
    // Providers mix within a tier.
    let tiers = json!([[a, b], [c]]);
    let pooled = call(&state, pool(tiers.clone(), &revision), true).await;
    assert_eq!(pooled["pool"]["tiers"], tiers);
    let stale = call(&state, pool(json!([]), &revision), true).await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    // Revoking keeps the account in the pool; the store stays readable.
    let revision = pooled["revision"].as_str().unwrap().to_owned();
    let revoked = call(
        &state,
        json!({"action":"revoke","revision":revision,"account":c}),
        true,
    )
    .await;
    assert_eq!(revoked["pool"]["tiers"], tiers);
    // A revoked account cannot be pooled again.
    let revision = revoked["revision"].as_str().unwrap().to_owned();
    let reply = call(&state, pool(json!([[c]]), &revision), true).await;
    assert_eq!(reply["code"], "invalid_work_accounts");

    let read = call(
        &state,
        json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        true,
    )
    .await;
    assert_eq!(
        read["policy"],
        json!({"fallback":"none","review_independence":"off"})
    );
    let revision = read["revision"].as_str().unwrap().to_owned();
    let assign = |routes: Value, policy: Value, revision: &str| {
        json!({"action":"assign", "agent":agent().public_key(),"relay":RELAY,
            "revision":revision,"routes":routes,"policy":policy})
    };
    // A policy without a list, and a default-profile or API fallback, are refused.
    for (routes, policy) in [
        (json!([]), json!({"fallback":"pool"})),
        (
            json!([{"provider":"codex","account":a}]),
            json!({"fallback":"default_profile"}),
        ),
        (
            json!([{"provider":"codex","account":a}]),
            json!({"fallback":"api"}),
        ),
    ] {
        let request = assign(routes, policy, &revision);
        let parsed = serde_json::from_value::<Request>(request.clone());
        if parsed.is_ok() {
            let reply = call(&state, request, true).await;
            assert_eq!(reply["code"], "invalid_work_accounts", "{reply}");
        }
    }
    let routes = json!([{"provider":"codex","account":a},{"select":{"provider":"claude"}}]);
    let policy = json!({"fallback":"pool","review_independence":"strict"});
    let assigned = call(
        &state,
        assign(routes.clone(), policy.clone(), &revision),
        true,
    )
    .await;
    assert_eq!(assigned["routes"], routes, "{assigned}");
    assert_eq!(assigned["policy"], policy);
    // The routed registration is version 2 and keeps its policy.
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    let saved = Api::<Secret>::namespaced(client.clone(), NS)
        .get(&name)
        .await
        .unwrap();
    let saved: Value = serde_json::from_slice(&saved.data.unwrap()[DATA_KEY].0).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["policy"], policy);
    // An agent-signed redeploy keeps the list and the policy.
    let launch = json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "launch": {"command": "codex-acp", "args": ["x"], "owner_pubkey": owner().public_key()}});
    Registration::new(owner().public_key(), agent().public_key(), launch)
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    let read = call(
        &state,
        json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        true,
    )
    .await;
    assert_eq!(read["routes"], routes);
    assert_eq!(read["policy"], policy);
    // An editor that sends no policy keeps the stored one.
    let revision = read["revision"].as_str().unwrap().to_owned();
    let request = json!({"action":"assign", "agent":agent().public_key(),"relay":RELAY,
        "revision":revision,"routes":[{"provider":"codex","account":a}]});
    let kept = call(&state, request, true).await;
    assert_eq!(kept["policy"], policy, "{kept}");
    let read = kept;
    // Clearing the list drops the policy with it.
    let revision = read["revision"].as_str().unwrap().to_owned();
    let cleared = call(&state, assign(json!([]), json!({}), &revision), true).await;
    assert_eq!(
        cleared["policy"],
        json!({"fallback":"none","review_independence":"off"})
    );
}

/// A list that names the relay adds each live usage-limit mark and every
/// worker with the accounts its list names; a plain list stays unchanged.
/// Mutation: report an expired mark → the second account shows one.
#[tokio::test]
async fn detailed_list_adds_marks_and_workers_only_when_asked() {
    let state = fresh();
    let client = sandbox_fake::client(&state);
    let launch = json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
        "launch": {"command": "codex-acp", "args": [], "owner_pubkey": owner().public_key()}});
    Registration::new(owner().public_key(), agent().public_key(), launch)
        .unwrap()
        .save(client.clone(), NS)
        .await
        .unwrap();
    let connect = |revision: &str, alias: &str| json!({"action":"connect","revision":revision,"provider":"claude","alias":alias});
    let first = call(&state, connect("", "A"), true).await;
    let revision = first["revision"].as_str().unwrap().to_owned();
    let both = call(&state, connect(&revision, "B"), true).await;
    let id = |i: usize| both["accounts"][i]["id"].as_str().unwrap().to_owned();
    let (a, b) = (id(0), id(1));
    let read = call(
        &state,
        json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        true,
    )
    .await;
    let routes = json!([{"provider":"claude","account":a}]);
    let assigned = call(
        &state,
        json!({"action":"assign","agent":agent().public_key(),"relay":RELAY,
        "revision":read["revision"],"routes":routes}),
        true,
    )
    .await;
    assert_eq!(assigned["ok"], true, "{assigned}");
    let now = nostr::Timestamp::now().as_secs();
    let mark = |until| crate::marks::Mark {
        limit: crate::marks::LimitKind::UsageLimit,
        until,
    };
    let owner = owner().public_key();
    assert!(
        crate::marks::claim(&client, NS, owner, &a, mark(now + 600), None, "pod-a", now)
            .await
            .unwrap()
    );
    assert!(
        crate::marks::claim(&client, NS, owner, &b, mark(now - 1), None, "pod-b", now)
            .await
            .unwrap()
    );

    let plain = call(&state, json!({"action":"list"}), true).await;
    assert!(plain.get("workers").is_none(), "{plain}");
    assert!(plain["accounts"][0].get("exhausted_until").is_none());

    let listed = call(&state, json!({"action":"list","relay":RELAY}), true).await;
    assert_eq!(
        listed["accounts"][0]["exhausted_until"],
        now + 600,
        "{listed}"
    );
    assert!(
        listed["accounts"][1].get("exhausted_until").is_none(),
        "{listed}"
    );
    assert_eq!(
        listed["workers"],
        json!([{"agent": agent().public_key(), "name": listed["workers"][0]["name"], "accounts": [a]}])
    );
    assert_eq!(listed["workers_truncated"], false);
    assert!(listed.get("marks_unavailable").is_none());
    let bad = call(&state, json!({"action":"list","relay":"not a relay"}), true).await;
    assert_eq!(bad["code"], "invalid_work_accounts");
}

const CLAUDE_TOKEN: &str = "sk-ant-oat01-fixtureSubscription_Token-1";
const CODEX_TOKEN: &str = "at-fixture.Workspace_token-1";

fn token(value: &str) -> AccountToken {
    serde_json::from_value(json!(value)).unwrap()
}

async fn load(state: &sandbox_fake::Shared) -> Store {
    Store::load(sandbox_fake::client(state), NS, owner().public_key())
        .await
        .unwrap()
}

/// `set_token` stores a Claude or Codex subscription token, reports only
/// that one is stored, and clears it with `null`. Another provider's token,
/// a malformed token, a Gemini or revoked account, and a missing `token`
/// are refused. A stale revision whose stored value already equals the
/// request succeeds, so a failed delivery is safe to retry. Revoking clears
/// the token in the same write.
/// Mutation: drop the provider check, the revoked check, or the revoke's
/// `token = None` → a case here stores or keeps a token.
#[tokio::test]
async fn set_token_stores_clears_and_refuses_what_it_cannot_deliver() {
    let state = fresh();
    let mut revision = String::new();
    let mut ids = Vec::new();
    for provider in ["claude", "codex", "gemini"] {
        let reply = call(
            &state,
            json!({"action":"connect","revision":revision,"provider":provider}),
            true,
        )
        .await;
        revision = reply["revision"].as_str().unwrap().to_owned();
        ids.push(
            reply["accounts"][ids.len()]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let (claude, codex, gemini) = (&ids[0], &ids[1], &ids[2]);
    let set = |revision: &str, account: &str, token: Value| json!({"action":"set_token","revision":revision,"account":account,"token":token});
    for (account, value) in [
        (claude, CODEX_TOKEN),
        (codex, CLAUDE_TOKEN),
        (claude, "sk-ant-oat01-has space"),
        (claude, "sk-ant-api03-apiKeyNotSubscription"),
        (gemini, CODEX_TOKEN),
    ] {
        let reply = call(&state, set(&revision, account, json!(value)), true).await;
        assert_eq!(reply["code"], "invalid_work_accounts", "{account} {value}");
    }
    let missing = json!({"action":"set_token","revision":revision,"account":claude});
    assert!(serde_json::from_value::<Request>(missing).is_err());
    assert_eq!(load(&state).await.revision, revision, "a refusal wrote");

    let stored = call(&state, set(&revision, claude, json!(CLAUDE_TOKEN)), true).await;
    assert_eq!(stored["accounts"][0]["token"], true, "{stored}");
    assert_eq!(stored["accounts"][0]["status"], "ready", "{stored}");
    assert!(stored["accounts"][1].get("token").is_none(), "{stored}");
    assert!(!stored.to_string().contains(CLAUDE_TOKEN));
    let next = stored["revision"].as_str().unwrap().to_owned();
    let store = load(&state).await;
    assert_eq!(
        store.get(claude).unwrap().token.as_ref().unwrap().value(),
        CLAUDE_TOKEN
    );
    assert!(!format!("{store:?}").contains(CLAUDE_TOKEN));
    // A repeat at the revision it read finds the change done.
    let repeat = call(&state, set(&revision, claude, json!(CLAUDE_TOKEN)), true).await;
    assert_eq!(repeat, stored);
    // A different value at a stale revision conflicts.
    let stale = call(&state, set(&revision, codex, json!(CODEX_TOKEN)), true).await;
    assert_eq!(stale["code"], "work_accounts_conflict");

    let codex_set = call(&state, set(&next, codex, json!(CODEX_TOKEN)), true).await;
    assert_eq!(codex_set["accounts"][1]["token"], true, "{codex_set}");
    let next = codex_set["revision"].as_str().unwrap().to_owned();
    let cleared = call(&state, set(&next, codex, Value::Null), true).await;
    assert!(cleared["accounts"][1].get("token").is_none(), "{cleared}");
    assert!(load(&state).await.get(codex).unwrap().token.is_none());

    let next = cleared["revision"].as_str().unwrap().to_owned();
    let revoked = call(
        &state,
        json!({"action":"revoke","revision":next,"account":claude}),
        true,
    )
    .await;
    assert_eq!(revoked["accounts"][0]["status"], "revoked");
    assert!(revoked["accounts"][0].get("token").is_none(), "{revoked}");
    assert!(load(&state).await.get(claude).unwrap().token.is_none());
    let next = revoked["revision"].as_str().unwrap().to_owned();
    let reply = call(&state, set(&next, claude, json!(CLAUDE_TOKEN)), true).await;
    assert_eq!(reply["code"], "invalid_work_accounts");
}

/// A stored token must be valid for its account: a store with another
/// provider's token, or a token on a revoked account, is unreadable.
#[tokio::test]
async fn a_stored_token_must_fit_its_account() {
    for (provider, status, value) in [
        ("codex", Status::Ready, CLAUDE_TOKEN),
        ("gemini", Status::Pending, CODEX_TOKEN),
        ("claude", Status::Revoked, CLAUDE_TOKEN),
    ] {
        let state = fresh();
        let mut account = stored_account('a', provider, status, 1);
        account.token = Some(token(value));
        Store::write(
            sandbox_fake::client(&state),
            NS,
            owner().public_key(),
            "",
            vec![account],
            Pool::default(),
        )
        .await
        .unwrap();
        let loaded = Store::load(sandbox_fake::client(&state), NS, owner().public_key()).await;
        assert_eq!(
            loaded.unwrap_err()["code"],
            "work_accounts_unavailable",
            "{provider}"
        );
    }
}

fn stored_account(c: char, provider: &str, status: Status, created_at: u64) -> Stored {
    Stored {
        id: format!("wa_{}", c.to_string().repeat(26)),
        provider: provider.into(),
        alias: format!("Account {c}"),
        org: None,
        status,
        created_at,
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

/// The daemon's value lists, in connection order, every account with a
/// token that is neither revoked nor on hold, and is absent without one.
/// Mutation: drop the status filter or the sort → the value differs.
#[test]
fn hosted_accounts_list_deliverable_tokens_in_connection_order() {
    let with = |mut account: Stored, value: &str| {
        account.token = Some(token(value));
        account
    };
    let accounts = vec![
        with(
            stored_account('d', "claude", Status::Ready, 5),
            CLAUDE_TOKEN,
        ),
        with(
            stored_account('c', "codex", Status::Pending, 2),
            CODEX_TOKEN,
        ),
        with(stored_account('b', "codex", Status::Ready, 2), "at-second"),
        with(
            stored_account('e', "claude", Status::OnHold, 1),
            CLAUDE_TOKEN,
        ),
        stored_account('f', "claude", Status::Ready, 1),
        stored_account('g', "claude", Status::Revoked, 1),
    ];
    let store = Store {
        accounts,
        ..Store::default()
    };
    let value = hosted_accounts(&store).unwrap().unwrap();
    let id = |c: char| format!("wa_{}", c.to_string().repeat(26));
    // Compact, in the contract's field order.
    let entry = |c: char, provider: &str, token: &str| {
        format!(
            r#"{{"id":"{}","provider":"{provider}","alias":"Account {c}","token":"{token}"}}"#,
            id(c)
        )
    };
    assert_eq!(
        *value,
        format!(
            r#"{{"version":1,"accounts":[{},{},{}]}}"#,
            entry('b', "codex", "at-second"),
            entry('c', "codex", CODEX_TOKEN),
            entry('d', "claude", CLAUDE_TOKEN),
        )
    );
    let none = Store {
        accounts: vec![stored_account('f', "claude", Status::Ready, 1)],
        ..Store::default()
    };
    assert!(hosted_accounts(&none).unwrap().is_none());
    assert!(hosted_accounts(&Store::default()).unwrap().is_none());
}

#[tokio::test]
async fn codex_worker_grants_require_a_saved_token_and_matching_provider_and_status() {
    let state = fresh();
    let store = call(
        &state,
        json!({"action":"connect","revision":"","provider":"codex"}),
        true,
    )
    .await;
    let enable = json!({"action":"enable_codex","revision":store["revision"],"account":store["accounts"][0]["id"]});
    assert_eq!(
        call(&state, enable.clone(), true).await["code"],
        "invalid_work_accounts"
    );
    let mut extra = enable;
    extra["token"] = json!(CODEX_TOKEN);
    assert!(serde_json::from_value::<Request>(extra).is_err());
    for (provider, status, grant) in [
        ("codex", Status::Ready, None),
        (
            "codex",
            Status::Ready,
            Some(CodexWorker::Active(token(CLAUDE_TOKEN))),
        ),
        (
            "claude",
            Status::Ready,
            Some(CodexWorker::Active(token(CODEX_TOKEN))),
        ),
        (
            "codex",
            Status::Revoked,
            Some(CodexWorker::Active(token(CODEX_TOKEN))),
        ),
        ("codex", Status::Pending, Some(CodexWorker::Revoked)),
    ] {
        let state = fresh();
        let client = sandbox_fake::client(&state);
        let mut row = stored_account('a', provider, status, 1);
        row.codex_worker = grant;
        Store::write(
            client.clone(),
            NS,
            owner().public_key(),
            "",
            vec![row],
            Pool::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            Store::load(client, NS, owner().public_key())
                .await
                .unwrap_err()["code"],
            "work_accounts_unavailable"
        );
    }
}

#[tokio::test]
async fn renew_and_discard_are_gateway_allowed_and_discard_only_removes_never_ready_pending() {
    let renew: Request = serde_json::from_value(
        json!({"action": "renew", "account": format!("wa_{}", "a".repeat(26))}),
    )
    .unwrap();
    assert!(renew.gateway_may());
    assert!(matches!(
        renew.signin(),
        Some(SignIn::Start(_, crate::claude_signin::Flow::Browser))
    ));

    let state = fresh();
    let added = call(
        &state,
        json!({"action": "connect", "revision": "", "provider": "gemini"}),
        true,
    )
    .await;
    assert_eq!(added["ok"], true);
    let rev = added["revision"].as_str().unwrap().to_owned();
    let id = added["accounts"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(added["accounts"][0]["alias"], "Gemini");

    let discard_req: Request =
        serde_json::from_value(json!({"action": "discard", "revision": &rev, "account": &id}))
            .unwrap();
    assert!(discard_req.gateway_may());

    let pool_req: Request =
        serde_json::from_value(json!({"action": "pool", "revision": &rev, "tiers": [[&id]]}))
            .unwrap();
    assert!(pool_req.gateway_may());

    let policy_req: Request = serde_json::from_value(json!({
        "action": "set_model_policy",
        "revision": &rev,
        "policy": crate::model_policy::ModelPolicy::defaults()
    }))
    .unwrap();
    assert!(policy_req.gateway_may());

    let creds_req: Request = serde_json::from_value(json!({
        "action": "set_credentials",
        "credentials": {"github_read_token": null}
    }))
    .unwrap();
    assert!(creds_req.gateway_may());

    let revoke_req: Request =
        serde_json::from_value(json!({"action": "revoke", "revision": &rev, "account": &id}))
            .unwrap();
    assert!(!revoke_req.gateway_may());

    let after = call(
        &state,
        json!({"action": "discard", "revision": rev, "account": id}),
        true,
    )
    .await;
    assert_eq!(after["ok"], true);
    assert!(after["accounts"].as_array().unwrap().is_empty());

    // Ready account cannot be discarded.
    let added = call(
        &state,
        json!({"action": "connect", "revision": after["revision"], "provider": "claude"}),
        true,
    )
    .await;
    let rev = added["revision"].as_str().unwrap().to_owned();
    let claude_id = added["accounts"][0]["id"].as_str().unwrap().to_owned();
    let tokenized = call(
        &state,
        json!({"action": "set_token", "revision": rev, "account": claude_id, "token": CLAUDE_TOKEN}),
        true,
    )
    .await;
    let refused = call(
        &state,
        json!({"action": "discard", "revision": tokenized["revision"], "account": claude_id}),
        true,
    )
    .await;
    assert_eq!(refused["code"], "invalid_work_accounts");
}

#[test]
fn hosted_accounts_emits_v1_for_tokens_and_v2_for_codex_grant_and_gemini_and_skips_expired() {
    let mut claude = stored_account('a', "claude", Status::Ready, 1);
    claude.token = Some(token(CLAUDE_TOKEN));
    claude.token_expires_at = Some(2_000);

    let mut expired_claude = stored_account('b', "claude", Status::Ready, 2);
    expired_claude.token = Some(token(CLAUDE_TOKEN));
    expired_claude.token_expires_at = Some(1_000);

    // Claude-only store stays version 1 (rolling-upgrade safe) and skips expired token.
    let v1_store = Store {
        accounts: vec![claude.clone(), expired_claude],
        ..Default::default()
    };
    let v1_text = hosted_accounts_at(&v1_store, 1_500).unwrap().unwrap();
    let v1: Value = serde_json::from_str(&v1_text).unwrap();
    assert_eq!(v1["version"], 1);
    assert_eq!(v1["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(v1["accounts"][0]["id"], claude.id);

    // Adding a Codex broker grant and Ready Gemini login upgrades output to version 2.
    let mut codex = stored_account('c', "codex", Status::Ready, 3);
    codex.codex_worker = None;
    codex.codex_grant = Some(CodexBrokerGrant {
        url: "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
        ca_certificate: "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n".into(),
        refresh_token: format!("{}.{}.seed", codex.id, "a".repeat(32)),
    });
    let mut gemini = stored_account('d', "gemini", Status::Ready, 4);
    let login_b64 = STANDARD.encode(
        json!({"auth_method": "consumer", "id_token_email": "dev@voltage.cloud",
            "token": {"access_token": "ya29.fixture"}})
        .to_string(),
    );
    gemini.gemini_login = Some(GeminiLogin::new(login_b64.clone()));

    let v2_store = Store {
        accounts: vec![gemini.clone(), codex.clone(), claude.clone()],
        ..Default::default()
    };
    let v2_text = hosted_accounts_at(&v2_store, 1_500).unwrap().unwrap();
    let v2: Value = serde_json::from_str(&v2_text).unwrap();
    assert_eq!(v2["version"], 2);
    let rows = v2["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["provider"], "claude");
    assert_eq!(rows[0]["token"], CLAUDE_TOKEN);
    assert_eq!(rows[1]["provider"], "codex");
    assert_eq!(
        rows[1]["grant"]["refresh_token"],
        codex.codex_grant.as_ref().unwrap().refresh_token
    );
    assert_eq!(rows[2]["provider"], "gemini");
    assert_eq!(rows[2]["login"], login_b64);
}

#[tokio::test]
async fn revoking_a_broker_backed_codex_account_preserves_revoked_worker_tombstone() {
    let state = fresh();
    let client = sandbox_fake::client(&state);
    let mut codex = stored_account('k', "codex", Status::Ready, 1);
    codex.codex_worker = None;
    codex.codex_grant = Some(CodexBrokerGrant {
        url: "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
        ca_certificate: "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n".into(),
        refresh_token: format!("{}.{}.seed", codex.id, "b".repeat(32)),
    });
    let written = Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![codex.clone()],
        Pool::default(),
    )
    .await
    .unwrap();
    let reply = call(
        &state,
        json!({"action": "revoke", "revision": written.revision, "account": codex.id}),
        true,
    )
    .await;
    assert_eq!(reply["ok"], true);
    let reloaded = load(&state).await;
    let entry = reloaded.get(&codex.id).unwrap();
    assert_eq!(entry.status, Status::Revoked);
    assert!(entry.codex_grant.is_none());
    assert_eq!(entry.codex_worker, Some(CodexWorker::Revoked));
}

#[tokio::test]
async fn grok_login_validation_redaction_hosted_projection_and_revoke_clearing() {
    let valid_b64 = STANDARD.encode(
        json!({"https://auth.x.ai::user-1": {"key": "xai-synthetic-token", "email": "dev@voltage.cloud"}})
            .to_string(),
    );
    let login = GrokLogin::new(valid_b64.clone());
    assert!(login.allowed());
    assert_eq!(format!("{login:?}"), "GrokLogin(redacted)");
    assert!(!format!("{login:?}").contains("xai-synthetic-token"));

    // Reject empty, whitespace-only token, non-canonical base64, and >8192 base64 (>6144 raw).
    assert!(!GrokLogin::new(String::new()).allowed());
    assert!(!GrokLogin::new(STANDARD.encode(r#"{"access_token":"   "}"#)).allowed());
    assert!(!GrokLogin::new(STANDARD.encode(r#"{"a":{"key":"\t\n"}}"#)).allowed());
    assert!(!GrokLogin::new(format!("{valid_b64}\n")).allowed());
    let oversized_raw = json!({"access_token": "x".repeat(6200)}).to_string();
    assert!(!GrokLogin::new(STANDARD.encode(oversized_raw)).allowed());

    let state = fresh();
    let client = sandbox_fake::client(&state);
    let mut grok = stored_account('g', "grok", Status::Ready, 1);
    grok.grok_login = Some(GrokLogin::new(valid_b64.clone()));
    let store = Store {
        accounts: vec![grok.clone()],
        ..Default::default()
    };
    let hosted_text = hosted_accounts_at(&store, 1_500).unwrap().unwrap();
    let hosted: Value = serde_json::from_str(&hosted_text).unwrap();
    assert_eq!(hosted["version"], 2);
    assert_eq!(hosted["accounts"][0]["provider"], "grok");
    assert_eq!(hosted["accounts"][0]["login"], valid_b64);

    let written = Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![grok.clone()],
        Pool::default(),
    )
    .await
    .unwrap();
    let reply = call(
        &state,
        json!({"action": "revoke", "revision": written.revision, "account": grok.id}),
        true,
    )
    .await;
    assert_eq!(reply["ok"], true);
    let reloaded = load(&state).await;
    let entry = reloaded.get(&grok.id).unwrap();
    assert_eq!(entry.status, Status::Revoked);
    assert!(entry.grok_login.is_none());
}

#[tokio::test]
async fn set_account_tier_and_set_data_tier_roundtrip_and_persist_across_redeploy() {
    use buzz_session_control::work_accounts::DataTier;

    let state = fresh();
    let client = sandbox_fake::client(&state);

    // Connect a Grok account (defaults to Public when max_data_tier is unset).
    let connected = call(
        &state,
        json!({"action": "connect", "revision": "", "provider": "grok", "alias": "Personal Grok"}),
        true,
    )
    .await;
    assert_eq!(connected["ok"], true);
    let rev = connected["revision"].as_str().unwrap().to_owned();
    let acct_id = connected["accounts"][0]["id"].as_str().unwrap().to_owned();
    assert!(connected["accounts"][0].get("max_data_tier").is_none());

    // Raise account max_data_tier to private, then clear back to provider default.
    let raised = call(
        &state,
        json!({"action": "set_account_tier", "revision": rev, "account": acct_id, "max_data_tier": "private"}),
        true,
    )
    .await;
    assert_eq!(raised["ok"], true);
    assert_eq!(raised["accounts"][0]["max_data_tier"], "private");
    let rev2 = raised["revision"].as_str().unwrap().to_owned();
    let cleared = call(
        &state,
        json!({"action": "set_account_tier", "revision": rev2, "account": acct_id, "max_data_tier": null}),
        true,
    )
    .await;
    assert_eq!(cleared["ok"], true);
    assert!(cleared["accounts"][0].get("max_data_tier").is_none());

    // Set worker data_tier to public and verify it persists across Registration::save (redeploy).
    let agent_keys = nostr::Keys::generate();
    let payload = json!({
        "relay_url": RELAY,
        "launch": {"command": "codex-acp", "owner_pubkey": owner().public_key().to_hex()}
    });
    Registration::new(
        owner().public_key(),
        agent_keys.public_key(),
        payload.clone(),
    )
    .unwrap()
    .save(client.clone(), NS)
    .await
    .unwrap();
    let read = call(
        &state,
        json!({"action": "read", "agent": agent_keys.public_key(), "relay": RELAY}),
        true,
    )
    .await;
    let w_rev = read["revision"].as_str().unwrap().to_owned();
    let updated = call(
        &state,
        json!({"action": "set_data_tier", "agent": agent_keys.public_key(), "relay": RELAY, "revision": w_rev, "data_tier": "public"}),
        true,
    )
    .await;
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["data_tier"], "public");

    // Agent-signed redeploy via Registration::save must preserve data_tier = Public.
    Registration::new(
        owner().public_key(),
        agent_keys.public_key(),
        payload.clone(),
    )
    .unwrap()
    .save(client.clone(), NS)
    .await
    .unwrap();
    let (reloaded_secret, reloaded) = registration(
        &client,
        NS,
        owner().public_key(),
        agent_keys.public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert_eq!(reloaded.data_tier, Some(DataTier::Public));

    // Owner clears data_tier back to None (default Private); an in-flight
    // Registration snapshot carrying stale data_tier = Some(Public) must NOT
    // resurrect Public over the owner's cleared Secret.
    let reloaded_rev = reloaded_secret
        .metadata
        .resource_version
        .as_deref()
        .unwrap();
    let cleared = call(
        &state,
        json!({
            "action": "set_data_tier",
            "agent": agent_keys.public_key(),
            "relay": RELAY,
            "revision": reloaded_rev,
            "data_tier": null
        }),
        true,
    )
    .await;
    assert_eq!(cleared["ok"], true);
    assert!(cleared["data_tier"].is_null());

    let mut stale =
        Registration::new(owner().public_key(), agent_keys.public_key(), payload).unwrap();
    stale.data_tier = Some(DataTier::Public);
    stale.save(client.clone(), NS).await.unwrap();
    let (_, after_stale) = registration(
        &client,
        NS,
        owner().public_key(),
        agent_keys.public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert_eq!(after_stale.data_tier, None);

    // Changing an account's max_data_tier changes hosted_accounts delivered to
    // the hosted Paseo daemon, so changes_delivery() must return true.
    let tier_req: Request = serde_json::from_value(json!({
        "action": "set_account_tier",
        "account": "wa_aaaaaaaaaaaaaaaaaaaaaaaaaa",
        "revision": "1",
        "max_data_tier": "private",
    }))
    .unwrap();
    assert!(tier_req.changes_delivery());
}
