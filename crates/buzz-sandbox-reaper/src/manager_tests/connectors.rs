//! Connector routing through signed launches and the worker scheduler.
use super::*;
use crate::connectors::{App, Catalog, Probe, ProbeError, State};
use std::sync::Arc;

fn ready<const N: usize>(apps: [App; N]) -> Catalog {
    apps.into_iter().map(|app| (app, State::Ready)).collect()
}

struct ConnectorFixture(Probe);
impl crate::connectors::Inventory for ConnectorFixture {
    fn list<'a>(
        &'a self,
        namespace: &'a str,
        account: &'a Stored,
    ) -> futures_util::future::BoxFuture<'a, Probe> {
        assert_eq!(namespace, NAMESPACE);
        assert_eq!(account.id, codex_id());
        Box::pin(async { self.0.clone() })
    }
}

fn connector_event(signer: &Keys, text: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), text)
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(signer)
        .unwrap()
}

fn enable_connectors(f: &mut Fixture, apps: Probe) {
    f.manager.config.routing.connectors = crate::connectors::Routing {
        namespaces: [NAMESPACE.to_owned()].into(),
        inventory: Some(std::sync::Arc::new(ConnectorFixture(apps))),
    };
}

async fn ask(f: &Fixture, event: &Event, key: &Keys) -> Value {
    use buzz_session_control::swarm::{Delegation, Request};
    let scope = Delegation {
        channel_id: CHANNEL.into(),
        thread_root: event.id.to_hex(),
        request: Request::ConnectorAccess {},
    };
    assert!(!scope.request.gateway_may());
    let proof = EventBuilder::new(
        Kind::Custom(buzz_session_control::KIND),
        serde_json::to_string(&scope).unwrap(),
    )
    .sign_with_keys(key)
    .unwrap();
    let dev = f.manager.config().developer(&owner().public_key()).unwrap();
    crate::swarm::coder::handle(&f.manager, dev, agent().public_key(), proof).await
}

#[tokio::test]
async fn scheduled_gateway_keeps_delegation_without_interactive_discovery() {
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Ok(ready([crate::connectors::App::Gmail])));
    let event = scheduled();
    let gateway = delegation(Some(manager_keys().public_key()));
    let response = f.mention(&event, Some(&gateway)).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_delegation(&f);
    let env = f.launch_env(&f.sandbox());
    assert!(!env.contains_key("BUZZ_CODER_CONNECTOR_ACCESS"));
    let key = Keys::parse(&env["BUZZ_CODER_SECRET"]).unwrap();
    assert_eq!(ask(&f, &event, &key).await["code"], "delegation_denied");
}

#[tokio::test]
async fn connector_access_requires_a_live_parent_and_does_not_repin_or_post() {
    use crate::connectors::App::*;
    let mut f = fixture(Value::Null).await;
    let client = f.manager.cluster();
    let store = Store::load(client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    Store::write(
        client.clone(),
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        store.accounts,
        Pool {
            tiers: vec![vec![claude_id()], vec![codex_id()]],
        },
    )
    .await
    .unwrap();
    enable_connectors(&mut f, Ok(ready([Gmail, HubSpot])));
    let event = connector_event(&owner(), "Do you have access to HubSpot or DocuSign?");
    let response = f.mention(&event, None).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_runner(&f, &f.sandbox());
    let env = f.launch_env(&f.sandbox());
    assert_eq!(env["BUZZ_CODER_CONNECTOR_ACCESS"], "1");
    assert!(env["BUZZ_ACP_TEAM_INSTRUCTIONS"].contains("connector_access"));
    let key = Keys::parse(&env["BUZZ_CODER_SECRET"]).unwrap();
    let before = f.state.lock().unwrap().secrets.clone();
    let answer = ask(&f, &event, &key).await;
    assert_eq!(answer["status"], "complete", "{answer}");
    assert_eq!(answer["verified_groups"], json!([["Gmail", "HubSpot"]]));
    assert!(!answer.to_string().contains(&codex_id()));
    assert_eq!(
        ask(&f, &event, &Keys::generate()).await["code"],
        "delegation_denied"
    );
    assert_eq!(
        ask(&f, &connector_event(&owner(), "other"), &key).await["ok"],
        false
    );
    assert!(before == f.state.lock().unwrap().secrets);
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
    enable_connectors(&mut f, Ok(ready([DocuSign])));
    assert_eq!(
        ask(&f, &event, &key).await["verified_groups"],
        json!([["DocuSign"]])
    );
    enable_connectors(&mut f, Err(ProbeError::Refresh));
    let failure = ask(&f, &event, &key).await;
    assert_eq!(failure["code"], "connector_access_unverified");
    assert!(failure["error"].as_str().unwrap().contains("refresh"));
    enable_connectors(
        &mut f,
        Ok([(Grain, State::NoCallableTool), (DocuSign, State::Disabled)].into()),
    );
    let empty = ask(&f, &event, &key).await;
    assert_eq!(empty["status"], "complete");
    assert_eq!(empty["verified_groups"], json!([]));
    let now = Timestamp::now().as_secs();
    crate::marks::claim(
        &client,
        NAMESPACE,
        owner().public_key(),
        &codex_id(),
        crate::marks::Mark {
            limit: crate::marks::LimitKind::UsageLimit,
            until: now + 3600,
        },
        None,
        "fixture",
        now,
    )
    .await
    .unwrap();
    assert_eq!(
        ask(&f, &event, &key).await["status"],
        "no_eligible_codex_account"
    );
    f.manager.config.routing.connectors.namespaces.clear();
    assert_eq!(ask(&f, &event, &key).await["ok"], false);
}

#[tokio::test]
async fn connector_access_respects_owner_overrides_and_does_not_accept_an_account() {
    use buzz_session_control::swarm::Request;
    assert!(serde_json::from_value::<Request>(
        json!({"action":"connector_access","account":"other"})
    )
    .is_err());
    let mut f = fixture(json!([{"provider":"claude","account":claude_id()}])).await;
    enable_connectors(&mut f, Ok(ready([crate::connectors::App::Slack])));
    let event = connector_event(&owner(), "Which plugins do you have?");
    assert_eq!(f.mention(&event, None).await["ok"], true);
    let key = Keys::parse(&f.launch_env(&f.sandbox())["BUZZ_CODER_SECRET"]).unwrap();
    assert_eq!(
        ask(&f, &event, &key).await["code"],
        "connector_access_unverified"
    );
    let dev = f.manager.config().developer(&owner().public_key()).unwrap();
    let owner = owner().public_key();
    let result =
        crate::swarm::handler::handle(&f.manager, owner, owner, dev, Request::ConnectorAccess {})
            .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn tool_question_starts_with_discovery_but_a_real_search_still_needs_the_app() {
    for (signer, delegated) in [(owner(), None), (gateway(), Some(delegation(None)))] {
        let mut f = fixture(Value::Null).await;
        enable_connectors(&mut f, Ok(Default::default()));
        let event = connector_event(
            &signer,
            "@agent check whether you have a HubSpot contact search tool.",
        );
        let response = f.mention(&event, delegated.as_ref()).await;
        assert_eq!(response["ok"], true, "{response}");
        let env = f.launch_env(&f.sandbox());
        assert_eq!(env["BUZZ_CODER_CONNECTOR_ACCESS"], "1");
        let key = Keys::parse(&env["BUZZ_CODER_SECRET"]).unwrap();
        let answer = ask(&f, &event, &key).await;
        assert_eq!(answer["status"], "complete", "{answer}");
        assert_eq!(answer["verified_groups"], json!([]));

        for text in [
            "@agent use the HubSpot contact search tool to find Alex",
            "@agent check Alex’s email with the HubSpot contact search tool",
        ] {
            let mut f = fixture(Value::Null).await;
            enable_connectors(&mut f, Ok(Default::default()));
            let event = connector_event(&signer, text);
            let response = f.mention(&event, delegated.as_ref()).await;
            assert_eq!(response["code"], "work_account_apps_missing", "{response}");
            f.no_sandbox();
        }
    }
}

#[tokio::test]
async fn connectors_route_an_owner_or_gateway_mention_to_codex_with_the_same_persona() {
    use crate::connectors::App::*;
    for (signer, delegated) in [(owner(), None), (gateway(), Some(delegation(None)))] {
        let mut f = fixture(Value::Null).await;
        enable_connectors(&mut f, Ok(ready([Gmail, HubSpot])));
        let event = connector_event(&signer, "@agent check Gmail and update HubSpot");
        let response = f.mention(&event, delegated.as_ref()).await;
        assert_eq!(response["ok"], true, "{response}");
        let env = f.launch_env(&f.sandbox());
        assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], "codex-acp");
        assert!(env["BUZZ_ACP_TEAM_INSTRUCTIONS"].contains(crate::connectors::HANDOFF));
        assert_delegation(&f);
        let pins = crate::routing::list_pins(
            &f.manager.client,
            NAMESPACE,
            owner().public_key(),
            agent().public_key(),
            RELAY,
        )
        .await
        .unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].account, codex_id());
        assert_eq!(pins[0].apps, [Gmail, HubSpot].into());
        assert_eq!(pins[0].thread_root, event.id.to_hex());
        // A later mention must keep the live pin without probing another account.
        enable_connectors(&mut f, Err(ProbeError::Refresh));
        assert_eq!(f.mention(&event, delegated.as_ref()).await["ok"], true);
    }
}

#[tokio::test]
async fn connectors_missing_or_unverified_do_not_start_a_fallback_or_create_a_pin() {
    for (apps, expected) in [
        (
            Ok(ready([crate::connectors::App::Gmail])),
            "work_account_apps_missing",
        ),
        (Err(ProbeError::Refresh), "work_account_apps_unknown"),
    ] {
        let mut f = fixture(Value::Null).await;
        enable_connectors(&mut f, apps);
        let response = f
            .mention(
                &connector_event(&owner(), "@agent check Gmail and update HubSpot"),
                None,
            )
            .await;
        assert_eq!(response["code"], expected, "{response}");
        let message = response["error"].as_str().unwrap();
        assert!(message.contains("HubSpot"), "{message}");
        if expected == "work_account_apps_missing" {
            assert!(!message.contains("Gmail"));
        } else {
            assert!(message.contains("refresh"), "{message}");
        }
        let expected_code = buzz_session_control::RefusalCode::parse(expected).unwrap();
        assert!(crate::routing::Refusal::notice(&expected_code).is_some());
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
}

#[tokio::test]
async fn connectors_preserve_custom_account_and_exclude_other_namespaces() {
    let mut f = fixture(json!([{"provider":"claude","account":claude_id()}])).await;
    enable_connectors(&mut f, Err(ProbeError::Refresh));
    let event = connector_event(&owner(), "@agent use Slack");
    let result = f.mention(&event, None).await;
    assert_eq!(result["ok"], true, "{result}");
    assert_runner(&f, &f.sandbox());
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Err(ProbeError::Refresh));
    f.manager.config.routing.connectors.namespaces.clear();
    let result = f.mention(&event, None).await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(!f
        .launch_env(&f.sandbox())
        .contains_key("BUZZ_ACP_TEAM_INSTRUCTIONS"));
}

#[tokio::test]
async fn quota_never_moves_a_connector_thread_to_a_provider_without_its_apps() {
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Ok(ready([crate::connectors::App::Gmail])));
    let event = connector_event(&owner(), "use Gmail");
    assert_eq!(f.mention(&event, None).await["ok"], true);
    f.clear_sandboxes();
    let now = Timestamp::now().as_secs();
    crate::marks::claim(
        &f.manager.client,
        NAMESPACE,
        owner().public_key(),
        &codex_id(),
        crate::marks::Mark {
            limit: crate::marks::LimitKind::UsageLimit,
            until: now + 3600,
        },
        None,
        "fixture",
        now,
    )
    .await
    .unwrap();
    let continuation = crate::mobile_launch::Start::continuation(
        owner().public_key(),
        agent().public_key(),
        RELAY,
        (CHANNEL, &event.id.to_hex()),
        now,
        true,
    )
    .unwrap();
    let result = continuation
        .pin(f.manager.client.clone(), NAMESPACE, f.manager.routing())
        .await;
    assert_eq!(result.err().unwrap()["code"], "work_accounts_exhausted");
    f.no_sandbox();
    let pins = crate::routing::list_pins(
        &f.manager.client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert_eq!(pins[0].account, codex_id());
}

#[tokio::test]
async fn scheduler_uses_the_verified_worker_brief_and_leaves_the_parent_pin_alone() {
    check_worker_launch(State::Ready).await;
    check_worker_launch(State::NoCallableTool).await;
}

async fn check_worker_launch(state: State) {
    use crate::connectors::App::*;
    use buzz_session_control::swarm::{CreateRequest, NotifyMode, Request, WorkerSpec, SWARM_TAG};
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Ok([(DocuSign, state)].into()));
    let parent = mention(&owner());
    assert_eq!(f.mention(&parent, None).await["ok"], true);
    let swarm_id = uuid::Uuid::new_v4().to_string();
    let trigger = EventBuilder::new(
        Kind::Custom(9),
        "[swarm: Check Slack and DocuSign] [worker-1]\n\nUse DocuSign to check whether a template exists",
    )
    .tag(Tag::parse(["h", CHANNEL]).unwrap())
    .tag(Tag::public_key(agent().public_key()))
    .tag(Tag::parse([SWARM_TAG, &swarm_id, "worker-1"]).unwrap())
    .sign_with_keys(&owner())
    .unwrap();
    let root = trigger.id.to_hex();
    let request = Request::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some(parent.id.to_hex()),
        title: "Check Slack and DocuSign".into(),
        max_concurrency: 1,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "worker-1".into(),
            agent_pubkey: agent().public_key(),
            trigger,
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let manager = Arc::new(f.manager);
    let key = owner().public_key();
    let dev = manager.config().developer(&key).unwrap();
    let response = crate::swarm::handler::handle(&manager, key, key, dev, request).await;
    assert!(response.is_ok(), "{response:?}");
    crate::swarm::scheduler::run_once(&manager, &Arc::new(tokio::sync::Semaphore::new(2)), false)
        .await;
    let pins = crate::routing::list_pins(
        &manager.cluster(),
        NAMESPACE,
        key,
        agent().public_key(),
        RELAY,
    )
    .await
    .unwrap();
    if state != State::Ready {
        let stored = crate::swarm::store::get(&manager.cluster(), NAMESPACE, &swarm_id)
            .await
            .unwrap()
            .unwrap();
        let detail = serde_json::to_value(stored.record.to_detail()).unwrap();
        let worker = &detail["workers"][0];
        assert_eq!(
            worker["last_error_code"], "work_account_apps_missing",
            "{detail}"
        );
        let reason = worker["summary_excerpt"].as_str().unwrap();
        assert!(
            reason.contains("DocuSign") && reason.contains("no callable tool"),
            "{reason}"
        );
        assert!(!reason.contains("Slack"));
        assert_eq!(pins.len(), 1);
        assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
        return;
    }
    assert_eq!(pins.len(), 2);
    assert!(pins
        .iter()
        .any(|p| p.thread_root == parent.id.to_hex() && p.apps.is_empty()));
    assert!(pins
        .iter()
        .any(|p| p.thread_root == root && p.account == codex_id() && p.apps == [DocuSign].into()));
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 2);
}

#[tokio::test]
async fn a_slow_second_probe_keeps_verified_routes_and_marks_the_report_partial() {
    use crate::connectors::Inventory;
    struct Slow;
    impl Inventory for Slow {
        fn list<'a>(
            &'a self,
            _: &'a str,
            account: &'a Stored,
        ) -> futures_util::future::BoxFuture<'a, Probe> {
            Box::pin(async move {
                if account.alias == "slow" {
                    std::future::pending().await
                } else {
                    Ok(ready([App::Gmail]))
                }
            })
        }
    }
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Err(ProbeError::Refresh));
    f.manager.config.routing.connectors.inventory = Some(Arc::new(Slow));
    let client = f.manager.cluster();
    let store = Store::load(client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let fast = store.get(&codex_id()).unwrap().clone();
    let slow = Stored {
        id: format!("wa_{}", "s".repeat(26)),
        alias: "slow".into(),
        ..fast.clone()
    };
    let pool = Pool {
        tiers: vec![vec![fast.id.clone(), slow.id.clone()]],
    };
    Store::write(
        client,
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        vec![fast, slow],
        pool,
    )
    .await
    .unwrap();
    tokio::time::pause();
    let event = connector_event(&owner(), "Use Gmail");
    let response = f.mention(&event, None).await;
    assert_eq!(response["ok"], true, "{response}");
    let key = Keys::parse(&f.launch_env(&f.sandbox())["BUZZ_CODER_SECRET"]).unwrap();
    let answer = ask(&f, &event, &key).await;
    assert_eq!(answer["status"], "partial", "{answer}");
    assert!(answer["probe_error"]
        .as_str()
        .unwrap()
        .contains("timed out"));
    assert_eq!(answer["verified_groups"], json!([["Gmail"]]));
}

#[tokio::test]
async fn account_tiers_require_all_apps_on_one_login_and_honor_pool_exclusions() {
    use crate::connectors::{App::*, Inventory};
    struct Seats;
    impl Inventory for Seats {
        fn list<'a>(
            &'a self,
            _: &'a str,
            account: &'a Stored,
        ) -> futures_util::future::BoxFuture<'a, Probe> {
            Box::pin(async move {
                Ok(match account.alias.as_str() {
                    "email" => ready([Gmail]),
                    "crm" => ready([HubSpot]),
                    "both" => ready([Gmail, HubSpot]),
                    "unverified" => return Err(ProbeError::Refresh),
                    _ => panic!("out of pool or exhausted"),
                })
            })
        }
    }
    let mut f = fixture(Value::Null).await;
    let routing = &mut f.manager.config.routing.connectors;
    routing.namespaces.insert(NAMESPACE.into());
    routing.inventory = Some(Arc::new(Seats));
    let client = f.manager.cluster();
    let store = Store::load(client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let template = store.get(&codex_id()).unwrap();
    let seat = |c: char, alias: &str| Stored {
        id: format!("wa_{}", c.to_string().repeat(26)),
        alias: alias.into(),
        ..template.clone()
    };
    let email = seat('e', "email");
    let crm = seat('f', "crm");
    let both = seat('g', "both");
    let unknown = seat('i', "unverified");
    let pool = Pool {
        tiers: vec![
            vec![email.id.clone(), crm.id.clone()],
            vec![both.id.clone()],
            vec![unknown.id.clone()],
        ],
    };
    Store::write(
        client.clone(),
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        vec![seat('h', "excluded"), email, crm, both.clone(), unknown],
        pool,
    )
    .await
    .unwrap();
    let store = Store::load(client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let routing = &f.manager.config.routing.connectors;
    let required = [Gmail, HubSpot].into();
    for (tiers, reason) in [
        (vec![store.pool.tiers[0].clone()], "separately"),
        (vec![], "No eligible Codex account"),
    ] {
        let refusal = routing
            .eligible(NAMESPACE, &store, &Pool { tiers }, &required, |_| None)
            .await
            .unwrap_err();
        let message = refusal["error"].as_str().unwrap();
        assert!(
            message.contains(reason) && message.contains("Gmail") && message.contains("HubSpot"),
            "{message}"
        );
    }
    let event = connector_event(&owner(), "Use Gmail and HubSpot");
    let result = f.mention(&event, None).await;
    assert_eq!(result["ok"], true, "{result}");
    let pins = crate::routing::list_pins(
        &client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert_eq!(pins[0].account, both.id);
    let key = Keys::parse(&f.launch_env(&f.sandbox())["BUZZ_CODER_SECRET"]).unwrap();
    let now = Timestamp::now().as_secs();
    crate::marks::claim(
        &client,
        NAMESPACE,
        owner().public_key(),
        &both.id,
        crate::marks::Mark {
            limit: crate::marks::LimitKind::UsageLimit,
            until: now + 3600,
        },
        None,
        "fixture",
        now,
    )
    .await
    .unwrap();
    let answer = ask(&f, &event, &key).await;
    assert_eq!(answer["status"], "partial", "{answer}");
    assert!(answer["probe_error"].as_str().unwrap().contains("refresh"));
    assert_eq!(answer["verified_groups"], json!([["Gmail"], ["HubSpot"]]));

    // Continue with the exhausted account and one email-only alternative.
    // A missing HubSpot tool on the latter must not look like another limit.
    f.clear_sandboxes();
    let pool = Pool {
        tiers: vec![vec![both.id.clone(), store.pool.tiers[0][0].clone()]],
    };
    Store::write(
        client.clone(),
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        store.accounts,
        pool,
    )
    .await
    .unwrap();
    let continuation = crate::mobile_launch::Start::continuation(
        owner().public_key(),
        agent().public_key(),
        RELAY,
        (CHANNEL, &event.id.to_hex()),
        now,
        true,
    )
    .unwrap();
    let refusal = continuation
        .pin(client.clone(), NAMESPACE, f.manager.routing())
        .await
        .err()
        .unwrap();
    assert_eq!(refusal["code"], "work_account_apps_missing", "{refusal}");
    assert!(crate::connectors::notice(&refusal)
        .unwrap()
        .contains("HubSpot"));
    let unchanged = crate::routing::list_pins(
        &client,
        NAMESPACE,
        owner().public_key(),
        agent().public_key(),
        RELAY,
    )
    .await
    .unwrap();
    assert_eq!(unchanged[0].account, both.id);
    f.no_sandbox();
}

#[tokio::test]
async fn connector_refusals_only_report_the_requested_services() {
    use std::io::{Read, Seek};
    use tracing::instrument::WithSubscriber;

    let mut f = fixture(Value::Null).await;
    enable_connectors(
        &mut f,
        Ok([
            (App::DocuSign, State::Disabled),
            (App::HubSpot, State::Ready),
        ]
        .into()),
    );
    let event = connector_event(&owner(), "Use Grain and DocuSign to check the meeting");
    let output = tempfile::tempfile().unwrap();
    let mut reader = output.try_clone().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::sync::Mutex::new(output))
        .finish();
    let response = f.mention(&event, None).with_subscriber(subscriber).await;
    reader.rewind().unwrap();
    let mut captured = String::new();
    reader.read_to_string(&mut captured).unwrap();
    let warning = captured
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|entry| entry["fields"]["message"] == "connector routing refused launch")
        .unwrap();
    let fields = &warning["fields"];
    assert_eq!(fields["namespace"], NAMESPACE);
    assert_eq!(fields["code"], "work_account_apps_missing");
    assert_eq!(
        serde_json::from_str::<Value>(fields["check"].as_str().unwrap()).unwrap(),
        json!({"checked":{"docu_sign":"disabled","grain":"not_reported"}})
    );
    assert!(!warning.to_string().contains("meeting"));
    assert!(!warning.to_string().contains(&codex_id()));
    assert_eq!(response["code"], "work_account_apps_missing");
    let message = response["error"].as_str().unwrap();
    assert!(message.contains("DocuSign as disabled"), "{message}");
    assert!(message.contains("didn't report Grain"), "{message}");
    assert!(!response.to_string().contains("HubSpot"));
    assert!(!response.to_string().contains(&codex_id()));
    f.no_sandbox();
}

#[tokio::test]
async fn connector_reconnect_discards_a_stale_refusal() {
    struct Reconnect(kube::Client);
    impl crate::connectors::Inventory for Reconnect {
        fn list<'a>(
            &'a self,
            namespace: &'a str,
            _: &'a Stored,
        ) -> futures_util::future::BoxFuture<'a, Probe> {
            Box::pin(async move {
                let key = owner().public_key();
                let store = Store::load(self.0.clone(), namespace, key).await.unwrap();
                Store::write(
                    self.0.clone(),
                    namespace,
                    key,
                    &store.revision,
                    store.accounts,
                    Pool {
                        tiers: vec![vec![claude_id()]],
                    },
                )
                .await
                .unwrap();
                Ok([(App::Grain, State::Disabled)].into())
            })
        }
    }
    let mut f = fixture(Value::Null).await;
    enable_connectors(&mut f, Err(ProbeError::Refresh));
    f.manager.config.routing.connectors.inventory = Some(Arc::new(Reconnect(f.manager.cluster())));
    let event = connector_event(&owner(), "Check Grain meetings");
    let response = f.mention(&event, None).await;
    assert_eq!(response["code"], "work_account_apps_unknown", "{response}");
    assert!(response["error"]
        .as_str()
        .unwrap()
        .contains("routing configuration changed"));
    assert!(!response.to_string().contains("disabled"));
    f.no_sandbox();
}
