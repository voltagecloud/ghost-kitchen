//! Worker billing requires a separate owner action on an existing Paseo token.
use super::*;
use buzz_backend_kubernetes::{CODEX_ACCOUNT_LABEL, CODEX_LAUNCH_TOKEN, CODEX_RUNNER};

pub(super) async fn worker() -> Fixture {
    let f = fixture(json!([])).await;
    let name = Registration::name(owner().public_key(), agent().public_key(), RELAY);
    f.state.lock().unwrap().secrets.remove(&name);
    let mut payload = launch_payload();
    payload["launch"]["command"] = json!("codex-acp");
    payload["launch"]["env"][CODEX_LAUNCH_TOKEN] = json!("at-wrong");
    payload["launch"]["policy_env"] = json!({"OPENAI_API_KEY":"wrong", "CODEX_ACCESS_TOKEN":"at-wrong", "BUZZ_ACP_MODEL":"gpt-5.5"});
    Registration::new(owner().public_key(), agent().public_key(), payload)
        .unwrap()
        .save(f.manager.client.clone(), NAMESPACE)
        .await
        .unwrap();
    f
}

pub(super) async fn second(f: &Fixture) -> String {
    let list = accounts(f, json!({"action":"list"})).await;
    let added = accounts(
        f,
        json!({"action":"connect","provider":"codex","alias":"B","revision":list["revision"]}),
    )
    .await;
    let account = added["accounts"].as_array().unwrap().last().unwrap()["id"].clone();
    let saved = accounts(f, json!({"action":"set_token","account":account,"token":"at-second","revision":added["revision"]})).await;
    assert_eq!(
        saved["accounts"].as_array().unwrap().last().unwrap()["status"],
        "pending"
    );
    let enable = json!({"action":"enable_codex","account":account,"revision":saved["revision"]});
    assert!(!serde_json::from_value::<Accounts>(enable.clone())
        .unwrap()
        .gateway_may());
    let stale = accounts(
        f,
        json!({"action":"enable_codex","account":account,"revision":added["revision"]}),
    )
    .await;
    assert_eq!(stale["code"], "work_accounts_conflict");
    let ready = accounts(f, enable.clone()).await;
    assert_eq!(
        ready["accounts"].as_array().unwrap().last().unwrap()["status"],
        "ready"
    );
    assert!(!ready.to_string().contains("at-second"));
    assert_eq!(accounts(f, enable).await, ready);
    // A separate change to the personal assistant never redirects worker billing.
    let changed = accounts(f, json!({"action":"set_token","account":account,"token":"at-paseo-only","revision":ready["revision"]})).await;
    assert_eq!(changed["ok"], true);
    account.as_str().unwrap().into()
}

/// A list entry of another provider switches the worker's harness to the
/// account's own: a Codex worker runs Claude Code on a Claude entry, and a
/// Claude worker runs codex-acp on a Codex entry. A harness that no
/// delivery can replace pins nothing, so correcting the list recovers the
/// thread.
#[tokio::test]
async fn a_list_entry_of_another_provider_switches_the_harness() {
    for codex in [true, false] {
        let (f, provider, other, compatible) = if codex {
            (
                worker().await,
                "codex",
                "claude",
                json!(["codex", "claude", "gemini", "grok"]),
            )
        } else {
            let f = fixture(json!([])).await;
            // A Claude worker with its own Claude model settings.
            let mut payload = launch_payload();
            payload["launch"]["env"]["BUZZ_ACP_MODEL"] = json!("claude-opus-4-1");
            payload["launch"]["env"]["ANTHROPIC_MODEL"] = json!("claude-opus-4-1");
            Registration::new(owner().public_key(), agent().public_key(), payload)
                .unwrap()
                .save(f.manager.client.clone(), NAMESPACE)
                .await
                .unwrap();
            (
                f,
                "claude",
                "codex",
                json!(["claude", "codex", "gemini", "grok"]),
            )
        };
        let show = accounts(
            &f,
            json!({"action":"read","agent":agent().public_key(),"relay":RELAY}),
        )
        .await;
        assert_eq!(show["compatible_providers"], compatible, "{provider}");
        let account = if codex { claude_id() } else { codex_id() };
        f.assign(json!([{"provider":other,"account":account}]))
            .await;
        let launched = f.mention(&mention(&owner()), None).await;
        assert_eq!(launched["ok"], true, "{launched}");
        let sandbox = f.sandbox();
        let env = f.launch_env(&sandbox);
        if codex {
            assert_runner(&f, &sandbox);
            assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], "claude-agent-acp");
            assert!(
                !env.contains_key("BUZZ_ACP_MODEL"),
                "a Codex model reached Claude"
            );
        } else {
            assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], "codex-acp");
            assert_eq!(env[CODEX_LAUNCH_TOKEN], "at-synthetic-worker");
            assert_eq!(
                sandbox["spec"]["podTemplate"]["metadata"]["labels"][CODEX_ACCOUNT_LABEL],
                CODEX_KEY
            );
            // Mutation: keep the worker's model on a switched harness →
            // the Claude model reaches codex-acp.
            for key in ["BUZZ_ACP_MODEL", "ANTHROPIC_MODEL"] {
                assert!(
                    !env.contains_key(key),
                    "a Claude model reached Codex: {key}"
                );
            }
        }
    }

    // A worker whose harness runs no subscription can use only Gemini.
    let f = fixture(json!([])).await;
    let mut payload = launch_payload();
    payload["launch"]["command"] = json!("buzz-agent");
    Registration::new(owner().public_key(), agent().public_key(), payload)
        .unwrap()
        .save(f.manager.client.clone(), NAMESPACE)
        .await
        .unwrap();
    f.assign(json!([{"provider":"claude","account":claude_id()}]))
        .await;
    let failed = f.mention(&mention(&owner()), None).await;
    assert_eq!(failed["code"], "work_account_provider_mismatch", "{failed}");
    f.no_sandbox();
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
}

#[tokio::test]
async fn automatic_and_custom_codex_launch_use_only_the_authorized_account() {
    let f = worker().await;
    let b = second(&f).await;
    // The owner prefers the first Codex workspace, then the second.
    super::auto::set_pool(&f, json!([[codex_id()], [b]])).await;
    let preview = accounts(&f, json!({"action":"routing","relay":RELAY})).await;
    assert_eq!(preview["workers"][0]["accounts"], json!([codex_id(), b]));
    let launched = f.mention(&mention(&owner()), None).await;
    assert_eq!(launched["ok"], true, "{launched}");
    let first = f.sandbox();
    let env = f.launch_env(&first);
    assert_eq!(env[CODEX_LAUNCH_TOKEN], "at-synthetic-worker");
    assert_eq!(env["BUZZ_DEVELOPER_PROFILE_ARN"], ROUTED_PROFILE);
    assert_eq!(env["BUZZ_ACP_MODEL"], "gpt-5.5");
    assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], "codex-acp");
    assert_eq!(env[CODEX_RUNNER], "1");
    for key in [
        "OPENAI_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "BUZZ_ACP_SHARING_MANAGER",
        "ANTHROPIC_API_KEY",
    ] {
        assert!(!env.contains_key(key), "{key}");
    }
    let pod = &first["spec"]["podTemplate"];
    assert_eq!(pod["metadata"]["labels"][CODEX_ACCOUNT_LABEL], CODEX_KEY);
    assert_eq!(pod["spec"]["serviceAccountName"], "claude-runner");
    assert!(!first.to_string().contains("at-synthetic"));
    assert!(!pod["spec"]["volumes"]
        .to_string()
        .contains("claude-account"));
    f.clear_sandboxes();
    f.assign(json!([{"provider":"codex","account":b,"model":"gpt-5.4"}]))
        .await;
    let refused = shared_start(&f, stranger().public_key()).await;
    assert_eq!(refused["code"], "work_account_owner_only");
    let launched = f.mention(&mention(&owner()), None).await;
    assert_eq!(launched["ok"], true, "{launched}");
    let second = f.sandbox();
    let env = f.launch_env(&second);
    assert_eq!(env[CODEX_LAUNCH_TOKEN], "at-second");
    assert_eq!(env["BUZZ_ACP_MODEL"], "gpt-5.4");
    assert!(!second.to_string().contains("at-second"));
    let listed = accounts(&f, json!({"action":"list"})).await;
    let revoke = accounts(
        &f,
        json!({"action":"revoke","revision":listed["revision"],"account":b}),
    )
    .await;
    assert_eq!(revoke["ok"], true, "{revoke}");
    f.no_sandbox();
    let next = f.mention(&mention(&owner()), None).await;
    assert_eq!(next["code"], "work_account_revoked");
    f.no_sandbox();
}
