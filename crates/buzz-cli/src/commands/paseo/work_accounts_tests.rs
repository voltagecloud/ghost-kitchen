use super::*;

fn id(c: char) -> String {
    format!("wa_{}", c.to_string().repeat(26))
}
fn agent() -> PublicKey {
    Keys::parse(&"22".repeat(32)).unwrap().public_key()
}

#[test]
fn store_edits_accept_only_their_exact_fields() {
    let connect = account_request(
        "connect",
        r#"{"revision":"","provider":"codex","alias":"A"}"#,
    )
    .unwrap();
    assert_eq!(connect["action"], "connect");
    let enable = json!({"revision":"7","account":id('b')});
    assert_eq!(
        account_request("enable-codex", &enable.to_string()).unwrap(),
        json!({"action":"enable_codex","revision":"7","account":id('b')})
    );
    assert!(account_request(
        "enable-codex",
        &json!({"revision":"7","account":id('b'),"token":"at-extra"}).to_string()
    )
    .is_err());
    let rename = format!(r#"{{"revision":"7","account":"{}","alias":"B"}}"#, id('a'));
    assert_eq!(account_request("rename", &rename).unwrap()["alias"], "B");
    let revoke = format!(r#"{{"revision":"7","account":"{}"}}"#, id('a'));
    assert_eq!(
        account_request("revoke", &revoke).unwrap()["account"],
        id('a')
    );
    for (action, input) in [
        // A credential or any unknown field is never forwarded.
        (
            "connect",
            r#"{"revision":"","provider":"codex","alias":"A","token":"x"}"#.to_string(),
        ),
        (
            "connect",
            r#"{"revision":"","provider":"unknown","alias":"A"}"#.into(),
        ),
        (
            "connect",
            r#"{"revision":"","provider":"codex","alias":" A"}"#.into(),
        ),
        (
            "rename",
            format!(r#"{{"revision":"","account":"{}","alias":"B"}}"#, id('a')),
        ),
        ("revoke", r#"{"revision":"7","account":"voltage"}"#.into()),
        ("revoke", r#"{"revision":"7"}"#.into()),
    ] {
        assert!(account_request(action, &input).is_err(), "{action} {input}");
    }
}

#[test]
fn assign_needs_a_revision_and_a_valid_list() {
    let input = format!(
        r#"{{"revision":"9","routes":[{{"provider":"codex","account":"{}","model":"m"}}]}}"#,
        id('a')
    );
    let payload = assign_request(&input, agent(), "wss://relay.example.invalid").unwrap();
    assert_eq!(payload["routes"][0]["model"], "m");
    assert_eq!(payload["relay"], "wss://relay.example.invalid");
    for bad in [
        r#"{"revision":"","routes":[]}"#.to_string(),
        format!(
            r#"{{"revision":"9","routes":[{{"provider":"codex","account":"{0}"}},{{"provider":"codex","account":"{0}"}}]}}"#,
            id('a')
        ),
        r#"{"revision":"9","routes":[{"provider":"codex","alias":"A"}]}"#.to_string(),
        r#"{"revision":"9","routes":[],"agent":"x"}"#.to_string(),
    ] {
        assert!(
            assign_request(&bad, agent(), "wss://r.invalid").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn responses_are_projected_and_checked() {
    let listed = accounts(&json!({"ok": true, "enabled": true, "revision": "3", "extra": 1,
        "accounts": [{"id": id('a'), "provider": "codex", "alias": "A", "org": null, "status": "pending"}]}))
    .unwrap();
    assert_eq!(
        listed,
        json!({"enabled": true, "revision": "3", "pool": {"tiers": []},
        "accounts": [{"id": id('a'), "provider": "codex", "alias": "A", "org": null, "status": "pending"}]})
    );
    // An account field the client cannot validate fails the whole read.
    assert!(
        accounts(&json!({"ok": true, "enabled": true, "revision": "3",
        "accounts": [{"id": id('a'), "provider": "codex", "alias": "A", "org": null,
            "status": "pending", "token": "x"}]}))
        .is_err()
    );
    let shown = worker(&json!({"ok": true, "agent": agent(), "revision": "5",
        "routes": [{"provider": "codex", "account": id('a')}],
        "pins": [{"channel_id": "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10", "thread_root": "f".repeat(64),
            "provider": "claude", "account": id('b'), "secret": "dropped"}],
        "pins_truncated": false}), agent())
    .unwrap();
    assert_eq!(
        shown["pins"][0],
        json!({"channel_id": "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
        "thread_root": "f".repeat(64), "provider": "claude", "account": id('b')})
    );
    assert!(shown.get("compatible_providers").is_none());
    let mut compatible = shown.clone();
    compatible["compatible_providers"] = json!(["codex", "gemini"]);
    assert_eq!(worker(&compatible, agent()).unwrap(), compatible);
    compatible["compatible_providers"] = json!(["unknown"]);
    assert!(worker(&compatible, agent()).is_err());
    // Another agent's list is never shown as this one's.
    assert!(worker(
        &json!({"ok": true, "agent": Keys::generate().public_key(), "revision": "5",
        "routes": [], "pins": [], "pins_truncated": false}),
        agent()
    )
    .is_err());
}

#[test]
fn pool_and_policy_inputs_are_checked() {
    let input = format!(
        r#"{{"revision":"4","tiers":[["{}"],["{}"]]}}"#,
        id('a'),
        id('b')
    );
    let payload = pool_request(&input).unwrap();
    assert_eq!(payload["action"], "pool");
    assert_eq!(payload["tiers"][1][0], id('b'));
    assert!(pool_request(r#"{"revision":"4","tiers":[]}"#).is_ok());
    for bad in [
        format!(r#"{{"revision":"","tiers":[["{}"]]}}"#, id('a')),
        format!(r#"{{"revision":"4","tiers":[["{0}"],["{0}"]]}}"#, id('a')),
        format!(r#"{{"revision":"4","tiers":[["{}"],[]]}}"#, id('a')),
        r#"{"revision":"4","tiers":[["Voltage A"]]}"#.to_string(),
    ] {
        assert!(pool_request(&bad).is_err(), "{bad}");
    }
    let input = format!(
        r#"{{"revision":"9","routes":[{{"provider":"codex","account":"{}"}},{{"select":{{"provider":"claude"}}}}],
        "policy":{{"fallback":"pool","review_independence":"soft"}}}}"#,
        id('a')
    );
    let payload = assign_request(&input, agent(), "wss://r.invalid").unwrap();
    assert_eq!(
        payload["routes"][1],
        json!({"select": {"provider": "claude"}})
    );
    assert_eq!(payload["policy"]["review_independence"], "soft");
    // Without a policy the payload has none, so the manager keeps its own.
    let input = format!(
        r#"{{"revision":"9","routes":[{{"provider":"codex","account":"{}"}}]}}"#,
        id('a')
    );
    assert!(assign_request(&input, agent(), "wss://r.invalid")
        .unwrap()
        .get("policy")
        .is_none());
    for bad in [
        r#"{"revision":"9","routes":[],"policy":{"fallback":"pool"}}"#,
        r#"{"revision":"9","routes":[{"select":{}}],"policy":{"fallback":"default_profile"}}"#,
        r#"{"revision":"9","routes":[{"select":{"model":"m"}}]}"#,
    ] {
        assert!(
            assign_request(bad, agent(), "wss://r.invalid").is_err(),
            "{bad}"
        );
    }
    // A pooled ID that is not a listed account fails the read.
    assert!(
        accounts(&json!({"ok": true, "enabled": true, "revision": "3",
        "accounts": [], "pool": {"tiers": [[id('a')]]}}))
        .is_err()
    );
    let shown = worker(
        &json!({"ok": true, "agent": agent(), "revision": "5",
        "routes": [{"select": {}}], "policy": {"fallback": "none", "review_independence": "strict"},
        "pins": [], "pins_truncated": false}),
        agent(),
    )
    .unwrap();
    assert_eq!(shown["routes"], json!([{"select": {}}]));
    assert_eq!(shown["policy"]["review_independence"], "strict");
}

#[test]
fn signin_requests_name_only_an_account() {
    let input = format!(r#"{{"account":"{}"}}"#, id('c'));
    assert_eq!(
        signin_request("signin", &input).unwrap(),
        json!({"action": "signin", "account": id('c')})
    );
    assert_eq!(
        signin_request("signin-status", &input).unwrap()["action"],
        "signin_status"
    );
    assert_eq!(
        signin_request("signin-cancel", &input).unwrap()["action"],
        "signin_cancel"
    );
    for bad in [
        r#"{"account":"voltage"}"#.to_string(),
        format!(r#"{{"account":"{}","code":"x"}}"#, id('c')),
        "{}".into(),
    ] {
        assert!(signin_request("signin", &bad).is_err(), "{bad}");
    }
}

#[test]
fn signin_replies_are_projected() {
    let token = "a".repeat(64);
    let started = signin(
        &json!({"ok": true, "account": id('c'), "state": "starting", "token": token,
            "port": 7681, "extra": "dropped"}),
        "signin",
    )
    .unwrap();
    assert_eq!(
        started,
        json!({"account": id('c'), "state": "starting", "token": token, "port": 7681})
    );
    let waiting = signin(
        &json!({"account": id('c'), "state": "waiting", "address": "10.0.0.7", "port": 7681}),
        "signin-status",
    )
    .unwrap();
    assert_eq!(waiting["address"], "10.0.0.7");
    let ready = signin(
        &json!({"account": id('c'), "state": "ready", "subscription_type": "max"}),
        "signin-status",
    )
    .unwrap();
    assert_eq!(ready["subscription_type"], "max");
    for (bad, action) in [
        (
            json!({"account": id('c'), "state": "starting", "token": "short", "port": 7681}),
            "signin",
        ),
        (
            json!({"account": id('c'), "state": "waiting", "address": "evil.example", "port": 7681}),
            "signin-status",
        ),
        (json!({"account": id('c'), "state": "ready"}), "signin"),
        (
            json!({"account": "voltage", "state": "ready"}),
            "signin-status",
        ),
    ] {
        assert!(signin(&bad, action).is_err(), "{bad}");
    }
}

#[test]
fn a_pending_revoke_cleanup_reaches_setup() {
    let listed = accounts(&json!({"enabled": true, "revision": "6", "pool": null,
        "accounts": [{"id": id('c'), "provider": "claude", "alias": "C", "org": null,
            "status": "revoked", "cleanup_pending": true},
            {"id": id('d'), "provider": "codex", "alias": "D", "org": null, "status": "ready"}]}))
    .unwrap();
    assert_eq!(listed["accounts"][0]["cleanup_pending"], true);
    assert!(listed["accounts"][1].get("cleanup_pending").is_none());
}

#[test]
fn a_stored_token_is_reported_without_its_value() {
    let listed = accounts(&json!({"enabled": true, "revision": "6", "pool": null,
        "accounts": [{"id": id('c'), "provider": "claude", "alias": "C", "org": null,
            "status": "ready", "token": true},
            {"id": id('d'), "provider": "codex", "alias": "D", "org": null, "status": "ready"}]}))
    .unwrap();
    assert_eq!(listed["accounts"][0]["token"], true);
    assert!(listed["accounts"][1].get("token").is_none());
    // A manager that sent a value instead of a flag is refused.
    assert!(
        accounts(&json!({"enabled": true, "revision": "6", "pool": null,
        "accounts": [{"id": id('c'), "provider": "claude", "alias": "C", "org": null,
            "status": "ready", "token": "sk-ant-oat01-leak"}]}))
        .is_err()
    );
}

#[test]
fn set_token_requests_carry_one_subscription_token_or_null() {
    let account = id('c');
    for token in [
        "sk-ant-oat01-Fixture_Token-1",
        "at-fixture.Workspace_token-1",
    ] {
        let input = json!({"revision": "7", "account": account, "token": token}).to_string();
        assert_eq!(
            token_request(&input).unwrap(),
            json!({"action": "set_token", "revision": "7", "account": account, "token": token})
        );
    }
    let clear = json!({"revision": "7", "account": account, "token": null}).to_string();
    assert_eq!(
        token_request(&clear).unwrap(),
        json!({"action": "set_token", "revision": "7", "account": account, "token": null})
    );
    for bad in [
        // `token` must be present; `null` clears.
        json!({"revision": "7", "account": account}),
        json!({"revision": "", "account": account, "token": null}),
        json!({"revision": "7", "account": "voltage", "token": null}),
        json!({"revision": "7", "account": account, "token": "sk-ant-api03-apiKey"}),
        json!({"revision": "7", "account": account, "token": "at-has space"}),
        json!({"revision": "7", "account": account, "token": "sk-ant-oat01-"}),
        json!({"revision": "7", "account": account, "token": ""}),
        json!({"revision": "7", "account": account, "token": 7}),
        json!({"revision": "7", "account": account, "token": null, "provider": "claude"}),
    ] {
        assert!(token_request(&bad.to_string()).is_err(), "{bad}");
    }
}

#[test]
fn browser_signin_requests_carry_a_flow_or_one_code() {
    let account = id('c');
    assert_eq!(
        signin_request(
            "signin",
            &format!(r#"{{"account":"{account}","flow":"browser"}}"#)
        )
        .unwrap(),
        json!({"action": "signin", "account": account, "flow": "browser"})
    );
    assert_eq!(
        signin_request(
            "signin-code",
            &format!(r#"{{"account":"{account}","attempt":"u-1","code":"fixture-code#state"}}"#)
        )
        .unwrap(),
        json!({"action": "signin_code", "account": account, "attempt": "u-1",
            "code": "fixture-code#state"})
    );
    assert_eq!(
        signin_request(
            "signin-cancel",
            &format!(r#"{{"account":"{account}","attempt":"u-1"}}"#)
        )
        .unwrap(),
        json!({"action": "signin_cancel", "account": account, "attempt": "u-1"})
    );
    for (action, bad) in [
        (
            "signin",
            format!(r#"{{"account":"{account}","flow":"device"}}"#),
        ),
        (
            "signin-status",
            format!(r#"{{"account":"{account}","flow":"browser"}}"#),
        ),
        ("signin-code", format!(r#"{{"account":"{account}"}}"#)),
        (
            "signin-code",
            format!(r#"{{"account":"{account}","code":"fixture-code"}}"#),
        ),
        (
            "signin-code",
            format!(r#"{{"account":"{account}","attempt":"a b","code":"fixture-code"}}"#),
        ),
        (
            "signin-status",
            format!(r#"{{"account":"{account}","attempt":"u-1"}}"#),
        ),
        (
            "signin-code",
            format!(r#"{{"account":"{account}","attempt":"u","code":"has space"}}"#),
        ),
        (
            "signin-code",
            format!(r#"{{"account":"{account}","attempt":"u","code":"short"}}"#),
        ),
        (
            "signin",
            format!(r#"{{"account":"{account}","code":"fixture-code"}}"#),
        ),
    ] {
        assert!(signin_request(action, &bad).is_err(), "{action} {bad}");
    }
}

#[test]
fn browser_signin_replies_are_projected() {
    let url = "https://claude.com/cai/oauth/authorize?code=true&state=s";
    let waiting = signin(
        &json!({"ok": true, "account": id('c'), "attempt": "u-1", "state": "waiting_for_code",
            "url": url, "needs_code": true, "extra": "dropped"}),
        "signin-status",
    )
    .unwrap();
    assert_eq!(
        waiting,
        json!({"account": id('c'), "attempt": "u-1", "state": "waiting_for_code", "url": url,
            "needs_code": true})
    );
    let verifying = signin(
        &json!({"account": id('c'), "attempt": "u-1", "state": "verifying", "needs_code": false}),
        "signin-code",
    )
    .unwrap();
    assert_eq!(
        verifying,
        json!({"account": id('c'), "attempt": "u-1", "state": "verifying", "needs_code": false})
    );
    // A cancel of a runner that already saved its login reports its state.
    let finished = signin(
        &json!({"account": id('c'), "attempt": "u-1", "state": "ready", "needs_code": false}),
        "signin-cancel",
    )
    .unwrap();
    assert_eq!(finished["state"], "ready");
    for state in ["expired", "failed", "ready", "needs_signin"] {
        let reply = signin(
            &json!({"account": id('c'), "attempt": "u-1", "state": state, "needs_code": false}),
            "signin-status",
        )
        .unwrap();
        assert_eq!(reply["state"], state);
    }
    for (bad, action) in [
        (
            json!({"account": id('c'), "attempt": "u-1", "state": "waiting_for_code", "needs_code": true}),
            "signin-status",
        ),
        (
            json!({"account": id('c'), "state": "verifying", "needs_code": false}),
            "signin-code",
        ),
        (
            json!({"account": id('c'), "state": "waiting_for_code",
                "url": "https://evil.example/oauth/authorize?x", "needs_code": true}),
            "signin-status",
        ),
        (
            json!({"account": id('c'), "state": "waiting", "needs_code": false}),
            "signin-status",
        ),
        (
            json!({"account": id('c'), "state": "ready", "needs_code": false}),
            "signin",
        ),
    ] {
        assert!(signin(&bad, action).is_err(), "{bad}");
    }
}

#[test]
fn connect_may_leave_out_the_name() {
    assert_eq!(
        account_request("connect", r#"{"revision":"","provider":"claude"}"#).unwrap(),
        json!({"action": "connect", "revision": "", "provider": "claude"})
    );
    assert!(account_request(
        "rename",
        &format!(r#"{{"revision":"4","account":"{}"}}"#, id('c'))
    )
    .is_err());
    assert!(account_request(
        "connect",
        r#"{"revision":"","provider":"claude","alias":""}"#
    )
    .is_err());
}

#[test]
fn the_roster_read_projects_resets_and_workers_and_nothing_else() {
    let agent = "d1".repeat(32);
    let response = json!({"ok": true, "enabled": true, "revision": "4",
        "accounts": [
            {"id": id('a'), "provider": "claude", "alias": "a@example.invalid", "org": null,
                "status": "ready", "exhausted_until": 1_800_000_000u64},
            {"id": id('b'), "provider": "claude", "alias": "B", "org": null, "status": "pending"}],
        "pool": {"tiers": []},
        "workers": [{"agent": agent, "name": "Scout", "accounts": [id('b'), id('a')]}],
        "workers_truncated": false});
    let projected = roster(&response).unwrap();
    assert_eq!(
        projected["accounts"][0]["exhausted_until"],
        1_800_000_000u64
    );
    assert!(projected["accounts"][1].get("exhausted_until").is_none());
    assert_eq!(
        projected["workers"],
        json!([{"agent": agent, "name": "Scout", "accounts": [id('b'), id('a')]}])
    );
    assert_eq!(projected["marks_unavailable"], false);
    // Routing off: no workers, still a roster.
    let off = roster(&json!({"ok": true, "enabled": false, "revision": "", "accounts": []}));
    assert_eq!(off.unwrap()["workers"], json!([]));
    for bad in [
        // An agent setting beyond the display name never passes.
        json!([{"agent": agent, "name": "Scout", "accounts": [], "instructions": "secret"}]),
        json!([{"agent": agent, "name": "", "accounts": []}]),
        json!([{"agent": agent, "name": "Scout", "accounts": ["not-an-id"]}]),
    ] {
        let mut response = response.clone();
        response["workers"] = bad.clone();
        assert!(roster(&response).is_err(), "{bad}");
    }
    let mut missing = response.clone();
    missing.as_object_mut().unwrap().remove("workers");
    assert!(
        roster(&missing).is_err(),
        "an enabled roster without workers"
    );
    let mut reset = response;
    reset["accounts"][0]["exhausted_until"] = json!("soon");
    assert!(roster(&reset).is_err());
}

#[test]
fn routing_inputs_are_checked() {
    let relay = "wss://relay.example.invalid";
    assert_eq!(
        default_request(r#"{"revision":"","default":"off"}"#).unwrap(),
        json!({"action": "set_default", "revision": "", "default": "off"})
    );
    for bad in [
        r#"{"revision":"","default":"on"}"#,
        r#"{"revision":"1"}"#,
        r#"{"revision":"1","default":"auto","extra":1}"#,
    ] {
        assert!(default_request(bad).is_err(), "{bad}");
    }
    assert_eq!(
        mode_request(r#"{"revision":"7","mode":"default"}"#, agent(), relay).unwrap(),
        json!({"action": "set_mode", "agent": agent(), "relay": relay, "revision": "7",
            "mode": "default"})
    );
    for bad in [
        r#"{"revision":"","mode":"auto"}"#,
        r#"{"revision":"7","mode":"custom"}"#,
        r#"{"revision":"7","mode":"auto","routes":[]}"#,
    ] {
        assert!(mode_request(bad, agent(), relay).is_err(), "{bad}");
    }
}

#[test]
fn the_routing_preview_is_projected_and_checked() {
    let row = json!({"agent": agent(), "name": "Scout", "revision": "9", "setting": "default",
        "uses": "auto", "provider": "claude", "accounts": [id('a'), id('b')]});
    let response = json!({"ok": true, "default": "auto", "default_revision": "",
        "workers": [row.clone(), {"agent": agent(), "name": "Helper", "revision": "3",
            "setting": "default", "uses": "developer", "reason": "cleared_list", "review": true}],
        "workers_truncated": false});
    let projected = routing(&response).unwrap();
    assert_eq!(projected["default"], "auto");
    assert_eq!(
        projected["workers"][0]["accounts"],
        json!([id('a'), id('b')])
    );
    assert_eq!(projected["workers"][0]["review"], false);
    assert_eq!(projected["workers"][1]["reason"], "cleared_list");
    assert_eq!(projected["workers"][1]["review"], true);
    // A saved setting whose preview could not be read.
    let mut saved = response.clone();
    saved["workers"][0]["uses"] = "unknown".into();
    saved["workers"][0]["reason"] = "preview_unavailable".into();
    assert_eq!(routing(&saved).unwrap()["workers"][0]["uses"], "unknown");
    for (key, bad) in [
        ("instructions", json!("secret")),
        ("uses", json!("api")),
        ("accounts", json!(["not-an-id"])),
        ("reason", json!("Spaces Not Allowed")),
        ("provider", json!("openai")),
    ] {
        let mut response = response.clone();
        response["workers"][0][key] = bad.clone();
        assert!(routing(&response).is_err(), "{key}: {bad}");
    }
    let mut missing = response.clone();
    missing.as_object_mut().unwrap().remove("default");
    assert!(routing(&missing).is_err());
}

#[test]
fn wave3_actions_validate_and_project_all_three_providers_policy_level_and_credentials() {
    // Discard
    assert_eq!(
        account_request(
            "discard",
            &json!({"revision":"7","account":id('a')}).to_string()
        )
        .unwrap(),
        json!({"action":"discard","revision":"7","account":id('a')})
    );
    // Renew
    assert_eq!(
        signin_request("renew", &json!({"account":id('a')}).to_string()).unwrap(),
        json!({"action":"renew","account":id('a')})
    );
    let renew_reply = signin(
        &json!({"account": id('a'), "state": "starting", "attempt": "pod-1", "needs_code": false}),
        "renew",
    )
    .unwrap();
    assert_eq!(renew_reply["state"], "starting");

    // Codex device auth URL + user_code
    let codex_reply = signin(
        &json!({
            "account": id('a'),
            "state": "waiting_for_browser",
            "attempt": "pod-2",
            "needs_code": false,
            "url": "https://auth.openai.com/codex/device",
            "user_code": "ABCD-12345"
        }),
        "signin-status",
    )
    .unwrap();
    assert_eq!(codex_reply["user_code"], "ABCD-12345");
    assert_eq!(codex_reply["url"], "https://auth.openai.com/codex/device");

    // Gemini Google OAuth URL + slash authorization code
    let gemini_reply = signin(
        &json!({
            "account": id('b'),
            "state": "waiting_for_code",
            "attempt": "pod-3",
            "needs_code": true,
            "url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc"
        }),
        "signin-status",
    )
    .unwrap();
    assert_eq!(gemini_reply["needs_code"], true);
    let gemini_code = signin_request(
        "signin-code",
        &json!({"account": id('b'), "attempt": "pod-3", "code": "4/0AexampleCodeValue"})
            .to_string(),
    )
    .unwrap();
    assert_eq!(gemini_code["action"], "signin_code");

    // Model policy & level
    let policy = json!({
        "version": 1,
        "default_level": "standard",
        "levels": {
            "standard": {"claude": {"model": "claude-sonnet-4-6", "effort": "medium"}},
            "deep": {"claude": {"model": "claude-opus-4-6", "effort": "high"}}
        }
    });
    let policy_req =
        model_policy_request(&json!({"revision": "4", "policy": policy}).to_string()).unwrap();
    assert_eq!(policy_req["action"], "set_model_policy");
    let listed = accounts(&json!({
        "ok": true,
        "enabled": true,
        "revision": "5",
        "accounts": [],
        "pool": {"tiers": []},
        "model_policy": policy,
    }))
    .unwrap();
    assert_eq!(listed["model_policy"]["default_level"], "standard");

    let level_req = level_request(
        &json!({"revision": "9", "level": "deep"}).to_string(),
        agent(),
        "wss://relay.example.invalid",
    )
    .unwrap();
    assert_eq!(level_req["action"], "set_level");
    assert_eq!(level_req["level"], "deep");

    let acct_id = format!("wa_{}", "g".repeat(26));
    let acct_tier_req = account_request(
        "set-account-tier",
        &json!({"revision": "5", "account": acct_id, "max_data_tier": "private"}).to_string(),
    )
    .unwrap();
    assert_eq!(acct_tier_req["action"], "set_account_tier");
    assert_eq!(acct_tier_req["max_data_tier"], "private");

    let worker_tier_req = data_tier_request(
        &json!({"revision": "9", "data_tier": "public"}).to_string(),
        agent(),
        "wss://relay.example.invalid",
    )
    .unwrap();
    assert_eq!(worker_tier_req["action"], "set_data_tier");
    assert_eq!(worker_tier_req["data_tier"], "public");

    let row_projected = routing_row(&json!({
        "agent": agent(),
        "name": "OSS Worker",
        "revision": "10",
        "setting": "auto",
        "uses": "auto",
        "accounts": [],
        "reason": "data_tier_denied",
        "review": false,
        "data_tier": "confidential"
    }))
    .unwrap();
    assert_eq!(row_projected["data_tier"], "confidential");
    assert_eq!(row_projected["reason"], "data_tier_denied");

    // Clap CLI parsing must accept set-account-tier (no --agent) and
    // set-data-tier (requiring --agent).
    use clap::Parser;
    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: super::super::PaseoCmd,
    }
    let mgr = "33".repeat(32);
    let parsed_acct = TestCli::try_parse_from([
        "paseo",
        "work-accounts",
        "--manager",
        &mgr,
        "set-account-tier",
    ])
    .expect("set-account-tier must parse through clap");
    assert!(matches!(
        parsed_acct.cmd,
        super::super::PaseoCmd::WorkAccounts { ref action, agent: None, .. } if action == "set-account-tier"
    ));

    let agent_hex = agent().to_hex();
    let parsed_worker = TestCli::try_parse_from([
        "paseo",
        "work-accounts",
        "--manager",
        &mgr,
        "--agent",
        &agent_hex,
        "set-data-tier",
    ])
    .expect("set-data-tier with --agent must parse through clap");
    assert!(matches!(
        parsed_worker.cmd,
        super::super::PaseoCmd::WorkAccounts { ref action, agent: Some(_), .. } if action == "set-data-tier"
    ));

    // Missing --agent on set-data-tier must fail clap parsing.
    assert!(TestCli::try_parse_from([
        "paseo",
        "work-accounts",
        "--manager",
        &mgr,
        "set-data-tier",
    ])
    .is_err());

    // Daemon-only credentials
    let creds_req = credentials_request(
        &json!({"github_read_token": "github_pat_fixtureToken123"}).to_string(),
    )
    .unwrap();
    assert_eq!(creds_req["action"], "set_credentials");
    assert!(credentials_request(&json!({"github_read_token": "ghp_bad"}).to_string()).is_err());
    assert!(credentials_request(&json!({"via_profile": "[a]\n"}).to_string()).is_err());
    assert!(credentials_request(&json!({"extra": "nope"}).to_string()).is_err());
    let projected = credentials_presence(&json!({
        "ok": true,
        "credential_presence": {"github_read_token": true, "via_profile": false, "op_token": false},
        "secret": "dropped"
    }))
    .unwrap();
    assert_eq!(
        projected,
        json!({"credential_presence": {"github_read_token": true, "via_profile": false, "op_token": false}})
    );
}
