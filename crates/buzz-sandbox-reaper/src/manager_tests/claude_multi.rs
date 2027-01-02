//! More than one Claude account in a worker's list
//! (`docs/work-account-routing.md` §Usage limit during a thread): a busy
//! runner moves a new thread to the next ready account, a usage limit
//! continues the thread once on the next account with one notice, and an
//! exhausted list fails before any model request with the earliest reset.
use super::*;
use crate::continuation::{continue_thread, Outcome, Pacing, Stopped};
use crate::marks::{self, Mark};
use buzz_backend_kubernetes::lifecycle::{
    CHECKPOINT, ENDED_AT, ENDED_REASON, GENERATION, INITIAL_POD, LIFECYCLE, LIFECYCLE_ENDED,
};
use futures_util::future::BoxFuture;
use std::time::Duration;

fn both() -> Value {
    json!([
        {"provider": "claude", "account": claude_id()},
        {"provider": "claude", "account": claude2_id()}
    ])
}

const FAST: Pacing = Pacing {
    retry: Duration::from_millis(10),
    deadline: Duration::from_secs(5),
};

impl Fixture {
    /// The Claude account key of each Sandbox, by thread root.
    fn accounts_by_thread(&self) -> BTreeMap<String, String> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .values()
            .map(|sandbox| {
                let template = &sandbox["spec"]["podTemplate"]["metadata"];
                (
                    template["annotations"][buzz_backend_kubernetes::lifecycle::THREAD]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                    template["labels"][buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect()
    }

    async fn pins(&self) -> BTreeMap<String, crate::routing::Pin> {
        crate::routing::list_pins(
            &self.manager.client,
            NAMESPACE,
            owner().public_key(),
            agent().public_key(),
            RELAY,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|pin| (pin.thread_root.clone(), pin))
        .collect()
    }

    async fn mark(&self, account: &str, until: u64, pod: &str, now: u64) {
        let mark = Mark {
            limit: marks::LimitKind::UsageLimit,
            until,
        };
        let claimed = marks::claim(
            &self.manager.client,
            NAMESPACE,
            owner().public_key(),
            account,
            mark,
            None,
            pod,
            now,
        )
        .await
        .unwrap();
        assert!(claimed);
    }

    /// End the one live session as the reaper would after its runner
    /// stopped. Returns the stopped runner Pod.
    fn end_session(&self) -> Runner {
        end_session(&self.state)
    }

    /// Continue `stopped`, collecting the notices it posts.
    async fn continue_thread(&self, stopped: &Stopped) -> (Outcome, Vec<String>) {
        let posted = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&posted);
        let post = move |text: String| -> BoxFuture<'static, ()> {
            sink.lock().unwrap().push(text);
            Box::pin(async {})
        };
        let developer = self
            .manager
            .config
            .developer(&owner().public_key())
            .unwrap()
            .clone();
        let outcome = continue_thread(
            &self.manager,
            &developer,
            owner().public_key(),
            RELAY,
            stopped,
            FAST,
            &post,
        )
        .await;
        let posted = posted.lock().unwrap().clone();
        (outcome, posted)
    }
}

/// A stopped runner Pod: its UID and its name, which is its Sandbox's.
struct Runner {
    uid: String,
    name: String,
}

/// End the one live session as the reaper would after its runner stopped:
/// suspended, ended two minutes ago, with a verified checkpoint.
fn end_session(state: &sandbox_fake::Shared) -> Runner {
    let mut state = state.lock().unwrap();
    let (name, uid) = state
        .pods
        .iter()
        .next()
        .map(|(name, uid)| (name.clone(), uid.clone()))
        .unwrap();
    let sandbox = state.sandboxes.get_mut(&name).unwrap();
    assert_eq!(
        sandbox["metadata"]["annotations"][INITIAL_POD],
        uid.as_str()
    );
    let generation = sandbox["metadata"]["annotations"][GENERATION]
        .as_str()
        .unwrap()
        .to_owned();
    sandbox["spec"]["operatingMode"] = json!("Suspended");
    let annotations = &mut sandbox["metadata"]["annotations"];
    annotations[LIFECYCLE] = json!(LIFECYCLE_ENDED);
    annotations[ENDED_REASON] = json!("completed");
    annotations[ENDED_AT] = json!(chrono::DateTime::from_timestamp(
        Timestamp::now().as_secs() as i64 - 120,
        0
    )
    .unwrap()
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    annotations[CHECKPOINT] = json!(format!(
        "dev/{generation}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz"
    ));
    state.pods.clear();
    Runner { uid, name }
}

/// The owner's reply in the thread of `root`.
fn reply(root: &Event) -> Event {
    EventBuilder::new(Kind::Custom(9), "@agent next")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(&owner())
        .unwrap()
}

fn stopped(runner: &Runner, account: String, root: &Event, resets_at: Option<i64>) -> Stopped {
    Stopped {
        pod: runner.uid.clone(),
        session: runner.name.clone(),
        account,
        provider: crate::routing::Provider::Claude,
        agent: agent().public_key(),
        channel: CHANNEL.into(),
        root: root.id.to_hex(),
        limit: marks::LimitKind::UsageLimit,
        resets_at,
        floor: root.created_at.as_secs(),
        service_account: None,
    }
}

/// Two Claude accounts run two threads at once: the first thread's runner
/// holds the first account, so the second thread pins the second. A third
/// thread finds both busy and gets the retryable `work_account_busy`.
/// Mutation: drop the `busy` skip in `routing::select` → the second thread
/// pins the first account and fails busy.
#[tokio::test]
async fn two_claude_accounts_run_two_threads_in_parallel() {
    let f = fixture(both()).await;
    let first = mention(&owner());
    let second = mention(&owner());
    assert_eq!(f.mention(&first, None).await["ok"], true);
    let response = f.mention(&second, None).await;
    assert_eq!(response["ok"], true, "{response}");
    let accounts = f.accounts_by_thread();
    assert_eq!(accounts[&first.id.to_hex()], CLAUDE_KEY);
    assert_eq!(accounts[&second.id.to_hex()], CLAUDE2_KEY);
    let pins = f.pins().await;
    assert_eq!(pins[&first.id.to_hex()].account, claude_id());
    assert_eq!(pins[&second.id.to_hex()].account, claude2_id());
    assert_eq!(pins[&second.id.to_hex()].reason, "first_launch");

    let third = mention(&owner());
    let response = f.mention(&third, None).await;
    assert_eq!(response["code"], "work_account_busy", "{response}");
    assert_eq!(response["retryable"], true);
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 2);
    // A busy refusal pins nothing, so the thread can take whichever account
    // frees first.
    assert!(!f.pins().await.contains_key(&third.id.to_hex()));
}

#[tokio::test]
async fn codex_limit_continues_on_the_second_enrolled_workspace() {
    let f = codex::worker().await;
    let second = codex::second(&f).await;
    super::auto::set_pool(&f, json!([[codex_id()], [second.clone()]])).await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    let pod = f.end_session();
    let mut stop = stopped(
        &pod,
        codex_id(),
        &root,
        Some(Timestamp::now().as_secs() as i64 + 3600),
    );
    stop.provider = crate::routing::Provider::Codex;
    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Continued, "{posted:?}");
    assert_eq!(posted.len(), 1);
    assert!(posted[0].contains("Continuing on Codex (B)"));
    assert_eq!(f.pins().await[&root.id.to_hex()].account, second);
    assert_eq!(
        f.launch_env(&f.sandbox())[buzz_backend_kubernetes::CODEX_LAUNCH_TOKEN],
        "at-second"
    );
    assert_eq!(f.continue_thread(&stop).await.0, Outcome::Duplicate);
}

/// The exact Codex error staging reported ("Your workspace is out of
/// credits. Add credits to continue.") stops the runner with an
/// `out_of_credits` record (`buzz-acp` `account_limit`). The manager marks
/// the Codex workspace for every worker of the owner and continues the
/// automatic thread on the owner's Claude account, switching the harness.
/// The next new thread of the same persona skips the marked workspace too.
/// Mutation: drop `out_of_credits` from `Stopped::of` → nothing continues.
#[tokio::test]
async fn an_out_of_credits_codex_workspace_continues_on_the_owners_claude_account() {
    check_codex_continuation(
        "out_of_credits",
        marks::LimitKind::OutOfCredits,
        "is out of credits",
    )
    .await;
}

#[tokio::test]
async fn usage_limit_without_reset_continues_once_from_codex_to_claude() {
    check_codex_continuation(
        "usage_limit",
        marks::LimitKind::UsageLimit,
        "is at its usage limit",
    )
    .await;
}

async fn check_codex_continuation(label: &str, expected: marks::LimitKind, notice: &str) {
    use buzz_backend_kubernetes::lifecycle;
    let f = codex::worker().await;
    super::auto::set_pool(&f, json!([[codex_id()], [claude_id()]])).await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    assert_eq!(f.pins().await[&root.id.to_hex()].account, codex_id());
    assert_delegation(&f);
    let runner = f.end_session();
    // The stop record `buzz-acp` writes for that error, on the runner Pod
    // the manager labelled with the Codex account.
    let record = json!({"version": 1, "account_limit": {"limit": label,
        "resets_at": null, "floor": root.created_at.as_secs()}});
    let pod: k8s_openapi::api::core::v1::Pod = serde_json::from_value(json!({
        "metadata": {"name": runner.name, "uid": runner.uid,
            "labels": {buzz_backend_kubernetes::CODEX_ACCOUNT_LABEL: CODEX_KEY},
            "annotations": {lifecycle::ANNOTATION_PUBKEY_FULL: agent().public_key().to_hex(),
                lifecycle::CHANNEL: CHANNEL, lifecycle::THREAD: root.id.to_hex()}},
        "status": {"containerStatuses": [{"name": "agent", "image": "agent", "imageID": "",
            "ready": false, "restartCount": 0,
            "state": {"terminated": {"exitCode": 0, "message": record.to_string()}}}]}}))
    .unwrap();
    let stop = Stopped::of(&pod).expect("a subscription limit continues");
    assert_eq!(stop.limit, expected);
    assert_eq!(stop.account, codex_id());
    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Continued, "{posted:?}");
    assert_eq!(posted.len(), 1);
    assert!(
        posted[0].starts_with(&format!("Codex (codex) {notice}")),
        "{posted:?}"
    );
    assert!(
        posted[0].contains("Continuing on Claude (claude)"),
        "{posted:?}"
    );
    let pin = &f.pins().await[&root.id.to_hex()];
    assert_eq!(
        (pin.account.as_str(), pin.reason.as_str()),
        (claude_id().as_str(), "usage_limit")
    );
    let sandbox = f.sandbox();
    assert_runner(&f, &sandbox);
    // The synthetic stopped Pod lacks a ServiceAccount. The continuation
    // cannot prove a full owner start and must not gain delegation.
    assert!(!f.launch_env(&sandbox).contains_key("BUZZ_CODER_SECRET"));
    assert_eq!(
        f.launch_env(&sandbox)["BUZZ_ACP_AGENT_COMMAND"],
        "claude-agent-acp"
    );
    assert_eq!(
        f.launch_env(&sandbox)["BUZZ_ACP_REPLAY_FLOOR"],
        root.created_at.as_secs().to_string()
    );
    let marks = marks::load(&f.manager.client, NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let now = Timestamp::now().as_secs();
    assert!(marks.exhausted(&codex_id(), now).is_some());
    assert_eq!(marks.exhausted(&claude_id(), now), None);
    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Duplicate);
    assert!(posted.is_empty());
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
    // A new thread of the same persona skips the marked workspace.
    f.clear_sandboxes();
    let next = mention(&owner());
    assert_eq!(f.mention(&next, None).await["ok"], true);
    assert_eq!(f.pins().await[&next.id.to_hex()].account, claude_id());
}

/// A runner that stops on its usage limit continues once on the next
/// account: one notice, an updated pin, and one recovered session on the
/// new account that replays from the failed request. A second observation
/// of the same stopped Pod changes nothing.
#[tokio::test]
async fn a_usage_limit_continues_once_on_the_next_account_with_one_notice() {
    let f = fixture(both()).await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    assert_eq!(f.accounts_by_thread()[&root.id.to_hex()], CLAUDE_KEY);
    let pod = f.end_session();
    let now = Timestamp::now().as_secs();
    let reset = now + 3600;
    let stop = stopped(&pod, claude_id(), &root, Some(reset as i64));

    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Continued);
    assert_eq!(
        posted,
        [format!(
            "Claude (claude) is at its usage limit until {}. Continuing on Claude (Claude B).",
            crate::continuation::reset_text(reset, now)
        )]
    );
    let pin = &f.pins().await[&root.id.to_hex()];
    assert_eq!(pin.account, claude2_id());
    assert_eq!(pin.reason, "usage_limit");
    let sandbox = f.sandbox();
    assert_eq!(
        f.accounts_by_thread()[&root.id.to_hex()],
        CLAUDE2_KEY,
        "the recovered session runs on the second account"
    );
    let env = f.launch_env(&sandbox);
    assert_eq!(
        env["BUZZ_ACP_REPLAY_FLOOR"],
        root.created_at.as_secs().to_string()
    );
    assert!(env["BUZZ_ACP_REPLAY_FLOOR_MAX_AGE"].parse::<u64>().unwrap() >= 60);
    assert_eq!(env["BUZZ_ACP_ACCOUNT_CONTINUATION"], "true");

    // The same stop seen again: no second notice, launch, or pin change.
    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Duplicate);
    assert!(posted.is_empty());
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 1);
    // The mark is owner-wide: a new thread starts on the second account.
    f.clear_sandboxes();
    let next = mention(&owner());
    assert_eq!(f.mention(&next, None).await["ok"], true);
    assert_eq!(f.accounts_by_thread()[&next.id.to_hex()], CLAUDE2_KEY);
}

#[tokio::test]
async fn only_the_authorized_gemini_generation_receives_its_account_login() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use buzz_backend_kubernetes::GEMINI_LAUNCH_LOGIN;

    let f = fixture(json!([])).await;
    let client = &f.manager.client;
    let owner_key = owner().public_key();
    let account_op = |payload| {
        let request: Accounts = serde_json::from_value(payload).unwrap();
        request.run(client.clone(), NAMESPACE, owner_key, true)
    };
    let mut store = account_op(json!({"action":"list"})).await;
    let mut enrollments = Vec::new();
    for alias in ["selected", "other"] {
        store = account_op(json!({"action":"connect", "revision":store["revision"],
            "provider":"gemini", "alias":alias}))
        .await;
        let account = store["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["alias"] == alias)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let login = STANDARD.encode(
            json!({
                "auth_method": "consumer", "id_token_email": format!("{alias}@voltage.cloud"),
                "token": {"refresh_token": format!("synthetic-{alias}")}
            })
            .to_string(),
        );
        store = account_op(
            json!({"action":"enroll_gemini", "revision":store["revision"],
            "account":account, "login":login}),
        )
        .await;
        assert_eq!(store["ok"], true);
        assert!(!store.to_string().contains(&login));
        enrollments.push((account, login));
    }
    let (selected, login) = &enrollments[0];
    let register = |command| {
        let mut payload = launch_payload();
        payload["launch"]["command"] = json!(command);
        payload["launch"]["env"][GEMINI_LAUNCH_LOGIN] = json!("forged");
        payload["launch"]["policy_env"][GEMINI_LAUNCH_LOGIN] = json!("also-forged");
        async move {
            Registration::new(owner_key, agent().public_key(), payload)
                .unwrap()
                .save(client.clone(), NAMESPACE)
                .await
                .unwrap();
        }
    };
    for command in ["claude-agent-acp", "codex-acp"] {
        register(command).await;
        let response = f.mention(&mention(&owner()), None).await;
        assert_eq!(response["ok"], true, "{response}");
        let sandbox = f.sandbox();
        let env = f.launch_env(&sandbox);
        assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], command);
        assert_eq!(env["BUZZ_DEVELOPER_PROFILE_ARN"], LEGACY_PROFILE);
        assert!(!env.contains_key(GEMINI_LAUNCH_LOGIN));
        assert!(!sandbox.to_string().contains(login));
        f.clear_sandboxes();
    }

    f.assign(json!([{"provider":"gemini", "account":selected}]))
        .await;
    let root = mention(&owner());
    f.state.lock().unwrap().fail_binding_secret_creates = 1;
    let failed = f.mention(&root, None).await;
    assert_eq!(failed["ok"], false, "{failed}");
    let sandbox = f.sandbox();
    let secret_name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
        ["secretRef"]["name"]
        .as_str()
        .unwrap();
    assert!(!f.state.lock().unwrap().secrets.contains_key(secret_name));
    let retried = f.mention(&root, None).await;
    assert_eq!(retried["ok"], true, "{retried}");
    assert_eq!(f.sandbox()["metadata"]["uid"], sandbox["metadata"]["uid"]);
    let env = f.launch_env(&f.sandbox());
    assert_eq!(env[GEMINI_LAUNCH_LOGIN], *login);
    assert_eq!(env["BUZZ_ACP_AGENT_COMMAND"], "/usr/local/bin/agy");
    assert!(!f.sandbox().to_string().contains(login));
    {
        let state = f.state.lock().unwrap();
        let secret = &state.secrets[secret_name];
        assert_eq!(secret["immutable"], true);
        assert_eq!(secret["metadata"]["ownerReferences"][0]["kind"], "Pod");
        assert_eq!(
            secret["metadata"]["ownerReferences"][0]["uid"],
            state.pods[sandbox["metadata"]["name"].as_str().unwrap()]
        );
    }

    f.revoke(selected).await;
    let refused = f.mention(&mention(&owner()), None).await;
    assert_eq!(refused["code"], "work_account_revoked", "{refused}");
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.sandboxes.len(),
        1,
        "revocation must prevent another launch"
    );
    assert_eq!(
        state
            .secrets
            .values()
            .filter(|secret| secret["data"][GEMINI_LAUNCH_LOGIN].is_string())
            .count(),
        1
    );
}

/// A worker whose harness no Claude delivery can replace keeps its pin
/// when its Gemini account is exhausted: the continuation never strands
/// the thread on an account it cannot start.
#[tokio::test]
async fn gemini_limit_keeps_the_pin_when_the_worker_cannot_run_claude() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let f = fixture(json!([])).await;
    let client = &f.manager.client;
    let owner_key = owner().public_key();
    let gemini = format!("wa_{}", "g".repeat(26));
    let mut payload = launch_payload();
    payload["launch"]["command"] = json!("buzz-agent");
    Registration::new(owner_key, agent().public_key(), payload)
        .unwrap()
        .save(client.clone(), NAMESPACE)
        .await
        .unwrap();
    let mut store = Store::load(client.clone(), NAMESPACE, owner_key)
        .await
        .unwrap();
    let login = STANDARD.encode(
        json!({"auth_method": "consumer", "id_token_email": "dev@voltage.cloud",
               "token": {"refresh_token": "synthetic-sign-in"}})
        .to_string(),
    );
    store.accounts.push(Stored {
        id: gemini.clone(),
        provider: crate::routing::Provider::Gemini.as_str().into(),
        alias: "Gemini A".into(),
        org: None,
        status: Status::Ready,
        created_at: 1,
        gemini_login: Some(serde_json::from_value(json!(login)).unwrap()),
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
    });
    Store::write(
        client.clone(),
        NAMESPACE,
        owner_key,
        &store.revision,
        store.accounts,
        store.pool,
    )
    .await
    .unwrap();
    f.assign(json!([
        {"provider": "gemini", "account": gemini},
        {"provider": "claude", "account": claude_id()}
    ]))
    .await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    assert_eq!(f.pins().await[&root.id.to_hex()].account, gemini);
    let pod = f.end_session();
    let tombstone = f.sandbox();
    let mut stop = stopped(&pod, gemini.clone(), &root, None);
    stop.provider = crate::routing::Provider::Gemini;

    let (outcome, notices) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("I could not continue"));
    assert_eq!(f.pins().await[&root.id.to_hex()].account, gemini);
    assert_eq!(f.sandbox(), tombstone);
}

#[tokio::test]
async fn a_cleared_or_changed_list_cannot_recover_on_the_default_profile() {
    for replacement in [json!([]), both()] {
        let f = fixture(both()).await;
        let owner_key = owner().public_key();
        let developer = f.manager.config.developer(&owner_key).unwrap();
        assert_eq!(developer.profile_secret_arn, LEGACY_PROFILE);
        // The default developer profile in the fixture has token-based API billing.
        let root = mention(&owner());
        assert_eq!(f.mention(&root, None).await["ok"], true);
        let runner = f.end_session();
        let tombstone = f.sandbox();
        let stop = stopped(&runner, claude_id(), &root, None);
        let notices = Mutex::new(Vec::new());
        let post = |text: String| -> BoxFuture<'_, ()> {
            let f = &f;
            let notices = &notices;
            let replacement = &replacement;
            let root = &root;
            Box::pin(async move {
                if text.contains("Continuing on") {
                    assert_eq!(f.pins().await[&root.id.to_hex()].account, claude2_id());
                    f.assign(json!([])).await;
                    if replacement
                        .as_array()
                        .is_some_and(|routes| !routes.is_empty())
                    {
                        f.assign(replacement.clone()).await;
                    }
                }
                notices.lock().unwrap().push(text);
            })
        };
        let outcome =
            continue_thread(&f.manager, developer, owner_key, RELAY, &stop, FAST, &post).await;
        assert_eq!(outcome, Outcome::Stopped);
        assert_eq!(
            f.sandbox(),
            tombstone,
            "recovery deployed a different generation"
        );
        let notices = notices.into_inner().unwrap();
        assert_eq!(notices.len(), 2);
        assert!(notices[1].contains("I could not continue on Claude (Claude B)"));
    }
}

/// Every account exhausted: a new thread fails before any Sandbox with the
/// earliest reset, and a stopped thread posts that reset instead of
/// continuing.
#[tokio::test]
async fn every_account_exhausted_fails_before_a_model_request_with_the_earliest_reset() {
    let f = fixture(both()).await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    let pod = f.end_session();
    let now = Timestamp::now().as_secs();
    f.mark(&claude2_id(), now + 1800, "other-pod", now).await;
    let stop = stopped(&pod, claude_id(), &root, Some((now + 7200) as i64));
    let (outcome, posted) = f.continue_thread(&stop).await;
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(posted.len(), 1);
    assert!(
        posted[0].ends_with(&format!(
            "Every work account in this worker's list is at its usage limit. The earliest reset is {}. Mention me again after that.",
            crate::continuation::reset_text(now + 1800, now)
        )),
        "{}",
        posted[0]
    );
    // Nothing relaunched: the ended session stays ended, on the first account.
    assert_eq!(f.pins().await[&root.id.to_hex()].account, claude_id());
    assert_eq!(f.state.lock().unwrap().pods.len(), 0);

    f.clear_sandboxes();
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["code"], "work_accounts_exhausted", "{response}");
    assert_eq!(response["retryable"], false);
    assert_eq!(response["resets_at"], now + 1800);
    f.no_sandbox();
}

/// A mark ends at its time: an expired mark no longer skips the account.
/// Mutation: make `Marks::exhausted` ignore `until` → the first thread
/// avoids the first account.
#[tokio::test]
async fn an_exhaustion_mark_expires() {
    let f = fixture(both()).await;
    let now = Timestamp::now().as_secs();
    f.mark(&claude_id(), now - 1, "old-pod", now - 100).await;
    let first = mention(&owner());
    assert_eq!(f.mention(&first, None).await["ok"], true);
    assert_eq!(f.accounts_by_thread()[&first.id.to_hex()], CLAUDE_KEY);
    f.clear_sandboxes();
    f.mark(&claude_id(), now + 600, "new-pod", now).await;
    let second = mention(&owner());
    assert_eq!(f.mention(&second, None).await["ok"], true);
    assert_eq!(f.accounts_by_thread()[&second.id.to_hex()], CLAUDE2_KEY);
}

/// A revoked account after an exhausted one stops the continuation: the
/// thread does not fall through to a later entry.
#[tokio::test]
async fn a_revoked_next_account_stops_the_continuation() {
    let f = fixture(json!([
        {"provider": "claude", "account": claude_id()},
        {"provider": "claude", "account": claude2_id()},
        {"provider": "codex", "account": codex_id()}
    ]))
    .await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    let pod = f.end_session();
    f.revoke(&claude2_id()).await;
    let (outcome, posted) = f
        .continue_thread(&stopped(&pod, claude_id(), &root, None))
        .await;
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(posted.len(), 1);
    assert!(
        posted[0]
            .contains("I could not continue: A work account in this worker's list was revoked."),
        "{}",
        posted[0]
    );
    assert_eq!(f.pins().await[&root.id.to_hex()].account, claude_id());
}

/// The harness measures its replay window from its own start
/// (`buzz-acp` `startup_watermark_with_floor`:
/// `floor.clamp(start - max_age, start)`), and that start can come many
/// minutes after the continuation began: the old session must end first,
/// and the Pod must schedule and restore. Here the continuation waits for
/// the stopped session to end, then launches; the window it passes still
/// replays the failed request for a runner that starts an hour later.
/// Mutation: derive the window from the floor's age when the continuation
/// starts (`now - floor + 60`) → the late runner skips the failed request.
#[tokio::test]
async fn a_runner_that_starts_late_still_replays_the_failed_request() {
    let f = fixture(both()).await;
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    let (name, uid) = {
        let state = f.state.lock().unwrap();
        let (name, uid) = state.pods.iter().next().unwrap();
        (name.clone(), uid.clone())
    };
    // The failed request is ten minutes old when the continuation starts.
    let now = Timestamp::now().as_secs();
    let mut stop = stopped(&Runner { uid, name }, claude_id(), &root, None);
    stop.floor = now - 600;

    // The reaper ends the stopped session only after the continuation began.
    let state = std::sync::Arc::clone(&f.state);
    let ((outcome, posted), _) = tokio::join!(f.continue_thread(&stop), async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        end_session(&state)
    });
    assert_eq!(outcome, Outcome::Continued, "{posted:?}");
    assert_eq!(posted.len(), 1, "{posted:?}");
    let env = f.launch_env(&f.sandbox());
    assert_eq!(env["BUZZ_ACP_REPLAY_FLOOR"], stop.floor.to_string());
    let max_age: u64 = env["BUZZ_ACP_REPLAY_FLOOR_MAX_AGE"].parse().unwrap();
    for late in [65, 10 * 60, 60 * 60] {
        let start = now + late;
        let watermark = stop.floor.clamp(start - max_age, start);
        assert_eq!(
            watermark, stop.floor,
            "a runner starting {late} s after the continuation skips the failed request"
        );
    }
}

/// Stage the race in the review: the runner on the first account stops,
/// the reaper ends its session, and the owner's next mention restarts the
/// thread on the second account before the continuation launches.
async fn owner_restarts_the_thread(f: &Fixture) -> (Event, Runner) {
    let root = mention(&owner());
    assert_eq!(f.mention(&root, None).await["ok"], true);
    let runner = f.end_session();
    // The first account's limit is already marked, so the owner's mention
    // moves the pin and restores the thread on the second account.
    let now = Timestamp::now().as_secs();
    f.mark(&claude_id(), now + 3600, "earlier-stop", now).await;
    let response = f.mention(&reply(&root), None).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(f.accounts_by_thread()[&root.id.to_hex()], CLAUDE2_KEY);
    (root, runner)
}

/// The owner restarted the thread and it is still running: the
/// continuation ends without a launch or a "could not continue" notice.
/// Mutation: recover any session that ended before now, or drop the
/// initial-Pod check → the continuation waits out its deadline on
/// `session_active` and posts a false failure notice.
#[tokio::test]
async fn an_owner_restart_ends_the_continuation_without_a_failure_notice() {
    let f = fixture(both()).await;
    let (root, runner) = owner_restarts_the_thread(&f).await;
    let restarted = f.sandbox();
    let (outcome, posted) = f
        .continue_thread(&stopped(&runner, claude_id(), &root, None))
        .await;
    assert_eq!(outcome, Outcome::Elsewhere);
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(
        posted[0].ends_with("Continuing on Claude (Claude B)."),
        "{}",
        posted[0]
    );
    assert_eq!(f.sandbox(), restarted, "the owner's session is untouched");
}

/// The owner's restarted session has since ended too: the continuation
/// does not recover it, so the old request is not run again in a thread
/// the owner has moved on from.
/// Mutation: recover any session that ended before now, or drop the
/// initial-Pod check → the owner's ended session is recovered.
#[tokio::test]
async fn a_later_ended_session_is_never_recovered_by_the_continuation() {
    let f = fixture(both()).await;
    let (root, runner) = owner_restarts_the_thread(&f).await;
    let later = f.end_session();
    assert_ne!(later.uid, runner.uid);
    let ended = f.sandbox();
    let (outcome, _) = f
        .continue_thread(&stopped(&runner, claude_id(), &root, None))
        .await;
    assert_eq!(outcome, Outcome::Elsewhere);
    assert_eq!(f.sandbox(), ended, "the later session stays ended");
    assert!(f.state.lock().unwrap().pods.is_empty());
}

/// Connect and enroll one Gemini account with a synthetic sign-in, and
/// assign it as the worker's only route. Returns the account and the login.
async fn gemini_worker(f: &Fixture) -> (String, String) {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let client = &f.manager.client;
    let account_op = |payload| {
        let request: Accounts = serde_json::from_value(payload).unwrap();
        request.run(client.clone(), NAMESPACE, owner().public_key(), true)
    };
    let store = account_op(json!({"action":"list"})).await;
    let store = account_op(json!({"action":"connect", "revision":store["revision"],
        "provider":"gemini", "alias":"selected"}))
    .await;
    let account = store["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["alias"] == "selected")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let login = STANDARD.encode(
        json!({"auth_method": "consumer", "id_token_email": "selected@voltage.cloud",
            "token": {"refresh_token": "synthetic-revocation-race"}})
        .to_string(),
    );
    let store = account_op(
        json!({"action":"enroll_gemini", "revision":store["revision"],
        "account":account, "login":login}),
    )
    .await;
    assert_eq!(store["ok"], true, "{store}");
    f.assign(json!([{"provider":"gemini", "account":account}]))
        .await;
    (account, login)
}

/// Revoke `account` through the owner's `workaccounts` operation, as Setup
/// does; the revoke must succeed.
async fn revoke_through_manager(f: &Fixture, account: &str) {
    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let reply = accounts(
        f,
        json!({"action": "revoke", "revision": store.revision, "account": account}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
}

/// Whether any stored launch Secret holds `login`, and whether any Pod that
/// could read one is still running.
fn login_reachable(f: &Fixture, login: &str) -> (bool, usize) {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let encoded = STANDARD.encode(login);
    let state = f.state.lock().unwrap();
    let stored = state.secrets.values().any(|secret| {
        secret["data"][buzz_backend_kubernetes::GEMINI_LAUNCH_LOGIN]
            .as_str()
            .is_some_and(|value| value == encoded || value == login)
    });
    (stored, state.pods.len())
}

/// Heimdall's interleaving on b0cb55d2d: a launch resolves its Gemini pin
/// and copies the sign-in, the owner's revoke succeeds, and only then does
/// the launch create its Sandbox. Credential admission reads the revoked
/// store and refuses, so the new generation never receives the login.
/// Mutation: drop the `gate.admit()` call in `sandbox::bind` → the launch
/// Secret holds the revoked login.
#[tokio::test]
async fn a_launch_whose_sandbox_appears_after_a_revoke_never_receives_the_login() {
    let f = fixture(json!([])).await;
    let (account, login) = gemini_worker(&f).await;
    let (release, hold) = tokio::sync::oneshot::channel();
    f.state.lock().unwrap().hold_next_sandbox_create = Some(hold);
    let root = mention(&owner());
    let launch = f.mention(&root, None);
    let revoke = async {
        // The launch has resolved and delivered; its Sandbox create is in flight.
        while f.state.lock().unwrap().hold_next_sandbox_create.is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        revoke_through_manager(&f, &account).await;
        release.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(launch, revoke);
    assert_eq!(response["ok"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("work_account_revoked")),
        "{response}"
    );
    let (stored, _) = login_reachable(&f, &login);
    assert!(
        !stored,
        "a generation created after revoke received the login"
    );
}

/// The other order: the launch passed credential admission before the
/// revoke, and its launch Secret write is still in flight when the revoke
/// succeeds. The revoke ends the Sandbox, whose container has not started,
/// so no Pod is left that could read the Secret (the Secret is owned by
/// that Pod and is collected with it).
/// Mutation: skip `revoked_sandboxes` for Gemini in `Work::Accounts` → the
/// Sandbox starts on the revoked login.
#[tokio::test]
async fn a_launch_admitted_before_a_revoke_is_ended_before_its_container_starts() {
    let f = fixture(json!([])).await;
    let (account, login) = gemini_worker(&f).await;
    let (release, hold) = tokio::sync::oneshot::channel();
    f.state.lock().unwrap().hold_next_binding_secret_create = Some(hold);
    let root = mention(&owner());
    let launch = f.mention(&root, None);
    let revoke = async {
        while f
            .state
            .lock()
            .unwrap()
            .hold_next_binding_secret_create
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        revoke_through_manager(&f, &account).await;
        release.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(launch, revoke);
    assert_eq!(response["ok"], false, "{response}");
    let state = f.state.lock().unwrap();
    assert!(
        state.sandboxes.is_empty(),
        "the unstarted Sandbox survived revoke"
    );
    assert!(
        state.pods.is_empty(),
        "a Pod can still read the revoked login"
    );
    drop(state);
    let _ = login;
}

/// A revoke ends every session on the account, a running one included:
/// nothing is exempt by launch phase, so a retry cannot mistake a session
/// that started during cleanup for one that was active before it.
/// Mutation: skip started Pods in `revoked_sessions` → the running session
/// survives the revoke.
#[tokio::test]
async fn a_gemini_revoke_ends_a_running_session() {
    let f = fixture(json!([])).await;
    let (account, login) = gemini_worker(&f).await;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    revoke_through_manager(&f, &account).await;
    let (_, running) = login_reachable(&f, &login);
    assert_eq!(running, 0, "a session on the revoked account still runs");
    f.no_sandbox();
    let refused = f.mention(&mention(&owner()), None).await;
    assert_eq!(refused["code"], "work_account_revoked", "{refused}");
}

/// A Claude launch whose controller has not created its Pod yet has no Pod
/// for the revoke cleanup to find. The revoke lists Sandboxes by account
/// label, so it ends that Sandbox too.
/// Mutation: drop the `revoked_sandboxes` call in `claude_signin::revoked`
/// → the Pod-less Sandbox survives.
#[tokio::test]
async fn a_claude_revoke_ends_a_sandbox_whose_pod_does_not_exist_yet() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    {
        // The controller has not yet created this session's Pod.
        let mut state = f.state.lock().unwrap();
        let name = state.sandboxes.keys().next().unwrap().clone();
        state.pods.remove(&name);
    }
    revoke_through_manager(&f, &claude_id()).await;
    f.no_sandbox();
}

/// Heimdall's re-review of d53323afd: a deletion is only accepted, not
/// finished, when DELETE returns. The launch passed admission and its
/// Secret write is in flight. The revoke asks to delete the Sandbox; the
/// Secret then lands while the Pod still exists, so the Pod starts on the
/// revoked login, and the controller recreates the Pod once while the
/// Sandbox is being deleted. The revoke may report success only once no Pod
/// of that Sandbox, by UID, remains.
/// Mutation: return right after the first Sandbox DELETE in
/// `revoked_sandboxes` (the d53323afd behaviour) → the Pod is still there
/// when the revoke succeeds.
#[tokio::test]
async fn a_revoke_succeeds_only_after_an_admitted_generation_is_gone() {
    let f = fixture(json!([])).await;
    let (account, _login) = gemini_worker(&f).await;
    let (release, hold) = tokio::sync::oneshot::channel();
    {
        let mut state = f.state.lock().unwrap();
        state.hold_next_binding_secret_create = Some(hold);
        state.deferred_deletion = true;
        state.recreate_pods = 1;
    }
    let root = mention(&owner());
    let launch = f.mention(&root, None);
    let done = std::sync::atomic::AtomicBool::new(false);
    let revoke = async {
        while f
            .state
            .lock()
            .unwrap()
            .hold_next_binding_secret_create
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let (name, uid) = {
            let state = f.state.lock().unwrap();
            let (name, sandbox) = state.sandboxes.iter().next().unwrap();
            (name.clone(), sandbox["metadata"]["uid"].clone())
        };
        revoke_through_manager(&f, &account).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        // The guarantee at the moment the revoke reports success.
        let state = f.state.lock().unwrap();
        assert!(
            !state.pods.contains_key(&name),
            "the revoke succeeded while a Pod of the admitted generation still existed"
        );
        assert!(
            state
                .sandboxes
                .get(&name)
                .is_none_or(|sandbox| sandbox["metadata"]["uid"] != uid),
            "the revoke succeeded while the admitted Sandbox still existed"
        );
    };
    // The API server's side: the Secret write lands after the revoke asked
    // for deletion, then garbage collection finishes deletions over time.
    let cluster = async {
        let mut release = Some(release);
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(3)).await;
            let deleting = !f.state.lock().unwrap().deleting_sandboxes.is_empty();
            if deleting {
                if let Some(release) = release.take() {
                    release.send(()).unwrap();
                    // Let the Secret land and the Pod start before collecting.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                f.state.lock().unwrap().collect();
            }
        }
    };
    let (response, (), ()) = tokio::join!(launch, revoke, cluster);
    assert_eq!(response["ok"], false, "{response}");
}

/// A deletion that never finishes cannot be reported as a finished
/// revoke: the revoke fails as retryable, the store stays revoked, and a
/// retry repeats the fence.
/// Mutation: return `Ok(())` at the fence deadline → the revoke succeeds
/// with the Pod still present.
#[tokio::test(start_paused = true)]
async fn a_revoke_whose_fence_never_completes_fails_and_can_be_retried() {
    let f = fixture(json!([])).await;
    let (account, _login) = gemini_worker(&f).await;
    {
        // An admitted generation whose container has not started yet.
        let mut state = f.state.lock().unwrap();
        state.fail_binding_secret_creates = 1;
    }
    let failed = f.mention(&mention(&owner()), None).await;
    assert_eq!(failed["ok"], false, "{failed}");
    f.state.lock().unwrap().deferred_deletion = true;
    let store = Store::load(f.manager.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let reply = accounts(
        &f,
        json!({"action": "revoke", "revision": store.revision, "account": account}),
    )
    .await;
    assert_eq!(reply["code"], "work_account_revoke_incomplete", "{reply}");
    assert_eq!(f.state.lock().unwrap().pods.len(), 1);
    // The cluster finishes the deletion; the retried revoke confirms it.
    f.state.lock().unwrap().collect();
    f.state.lock().unwrap().collect();
    revoke_through_manager(&f, &account).await;
    let state = f.state.lock().unwrap();
    assert!(state.pods.is_empty() && state.sandboxes.is_empty());
}

/// Run a revoke of `account` on a fresh manager over the same cluster, as
/// after a manager restart: nothing from an earlier attempt is in memory.
async fn revoke_on_fresh_manager(f: &Fixture, account: &str) -> Value {
    let mut fresh = super::super::manager();
    fresh.client = sandbox_fake::client(&f.state);
    fresh.config.routing = f.manager.config.routing.clone();
    let store = Store::load(fresh.client.clone(), NAMESPACE, owner().public_key())
        .await
        .unwrap();
    let developer = fresh
        .config
        .developer(&owner().public_key())
        .unwrap()
        .clone();
    Work::Accounts {
        owner: owner().public_key(),
        developer,
        request: serde_json::from_value(
            json!({"action": "revoke", "revision": store.revision, "account": account}),
        )
        .unwrap(),
    }
    .run(&fresh)
    .await
}

/// A launch admitted before the revoke, with its container not started:
/// one Sandbox and its Pod, no launch Secret yet. Returns the Sandbox name.
async fn admitted_unstarted(f: &Fixture) -> String {
    f.state.lock().unwrap().fail_binding_secret_creates = 1;
    let failed = f.mention(&mention(&owner()), None).await;
    assert_eq!(failed["ok"], false, "{failed}");
    let state = f.state.lock().unwrap();
    assert_eq!((state.sandboxes.len(), state.pods.len()), (1, 1));
    state.sandboxes.keys().next().unwrap().clone()
}

/// Heimdall's first retry case on 0ce45a5a9: the first revoke times out,
/// then the Sandbox is gone while its Pod is still being deleted. A retry
/// on a fresh manager must not succeed while that Pod exists; it finds the
/// Pod by its account label and succeeds once the Pod is gone.
/// Mutation: list only Sandboxes in `revoked_sessions` → the retry
/// succeeds with the orphaned Pod present.
#[tokio::test(start_paused = true)]
async fn a_retry_waits_for_a_pod_whose_sandbox_is_already_gone() {
    let f = fixture(json!([])).await;
    let (account, _) = gemini_worker(&f).await;
    let name = admitted_unstarted(&f).await;
    f.state.lock().unwrap().deferred_deletion = true;
    let first = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(first["code"], "work_account_revoke_incomplete", "{first}");
    f.state.lock().unwrap().orphan(&name);
    let retry = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(retry["code"], "work_account_revoke_incomplete", "{retry}");
    assert!(f.state.lock().unwrap().pods.contains_key(&name));
    f.state.lock().unwrap().collect();
    let retry = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(retry["ok"], true, "{retry}");
    assert!(f.state.lock().unwrap().pods.is_empty());
}

/// Heimdall's second retry case on 0ce45a5a9: the Pod was unstarted when
/// the first revoke inspected it, and started while its deletion was under
/// way. A retry on a fresh manager must not treat it as a session that was
/// already active; it waits until the Pod is gone.
/// Mutation: skip started Pods in `revoked_sessions` → the retry succeeds
/// with the started Pod present.
#[tokio::test(start_paused = true)]
async fn a_retry_waits_for_a_pod_that_started_during_cleanup() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let f = fixture(json!([])).await;
    let (account, login) = gemini_worker(&f).await;
    let name = admitted_unstarted(&f).await;
    f.state.lock().unwrap().deferred_deletion = true;
    let first = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(first["code"], "work_account_revoke_incomplete", "{first}");
    {
        // The launch Secret written before the revoke lands now, and the
        // kubelet starts the deleting Pod with it.
        let mut state = f.state.lock().unwrap();
        let secret = state.sandboxes[&name]["spec"]["podTemplate"]["spec"]["containers"][0]
            ["envFrom"][0]["secretRef"]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        state.secrets.insert(
            secret.clone(),
            json!({"apiVersion": "v1", "kind": "Secret",
                "metadata": {"name": secret, "namespace": NAMESPACE},
                "data": {buzz_backend_kubernetes::GEMINI_LAUNCH_LOGIN: STANDARD.encode(&login)}}),
        );
    }
    // The background cascade removed the Sandbox first; the started Pod is
    // what is left.
    f.state.lock().unwrap().orphan(&name);
    let retry = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(retry["code"], "work_account_revoke_incomplete", "{retry}");
    assert!(f.state.lock().unwrap().pods.contains_key(&name));
    f.state.lock().unwrap().collect();
    let retry = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(retry["ok"], true, "{retry}");
    let state = f.state.lock().unwrap();
    assert!(state.pods.is_empty() && state.sandboxes.is_empty());
}

/// A same-name replacement that does not carry the revoked account (here,
/// the worker moved to its developer profile) is another session. Another
/// client replaces the Sandbox between the revoke's list and its DELETE;
/// the UID precondition refuses the delete, the replacement survives, and
/// it does not hold the revoke back.
/// Mutation: drop the UID precondition in `revoked_sessions` → the
/// replacement is deleted.
#[tokio::test]
async fn a_revoke_preserves_a_same_name_replacement_without_the_account() {
    let f = fixture(json!([])).await;
    let (account, _) = gemini_worker(&f).await;
    let name = admitted_unstarted(&f).await;
    let mut replacement = f.state.lock().unwrap().sandboxes[&name].clone();
    for path in ["/metadata/labels", "/spec/podTemplate/metadata/labels"] {
        replacement
            .pointer_mut(path)
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove(buzz_backend_kubernetes::GEMINI_ACCOUNT_LABEL);
    }
    replacement["metadata"]["uid"] = "sandbox-uid-replacement".into();
    let swapped = name.clone();
    f.state.lock().unwrap().before_sandbox_delete = Some(Box::new(move |state| {
        state.sandboxes.insert(swapped.clone(), replacement);
        state.pods.insert(swapped, "pod-uid-replacement".into());
    }));
    let reply = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(reply["ok"], true, "{reply}");
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.sandboxes[&name]["metadata"]["uid"],
        "sandbox-uid-replacement"
    );
    assert_eq!(state.pods[&name], "pod-uid-replacement");
}

/// Whether the owner's account list marks `account` as needing cleanup.
async fn cleanup_pending(f: &Fixture, account: &str) -> bool {
    let listed = accounts(f, json!({"action": "list"})).await;
    listed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == account)
        .unwrap()["cleanup_pending"]
        == true
}

/// Heimdall on be5c175c8: a Gemini revoke that timed out must keep its
/// retry in Setup. The account list marks it `cleanup_pending` while a
/// labelled session survives, a retry finishes it, and the mark clears.
/// Mutation: mark only Claude accounts in `mark_cleanup` → the Gemini
/// account is not marked and Setup disables the retry.
#[tokio::test(start_paused = true)]
async fn a_timed_out_gemini_revoke_keeps_finish_revoking_until_cleanup_is_done() {
    let f = fixture(json!([])).await;
    let (account, _) = gemini_worker(&f).await;
    admitted_unstarted(&f).await;
    f.state.lock().unwrap().deferred_deletion = true;
    let first = revoke_on_fresh_manager(&f, &account).await;
    assert_eq!(first["code"], "work_account_revoke_incomplete", "{first}");
    assert!(cleanup_pending(&f, &account).await);
    f.state.lock().unwrap().collect();
    f.state.lock().unwrap().collect();
    revoke_through_manager(&f, &account).await;
    assert!(!cleanup_pending(&f, &account).await);
}

/// The same for Claude once its volume is gone: a surviving labelled
/// session keeps the account marked.
/// Mutation: mark Claude accounts only by their volume → the account is
/// not marked while its session survives.
#[tokio::test(start_paused = true)]
async fn a_timed_out_claude_revoke_stays_marked_after_its_volume_is_gone() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    f.state.lock().unwrap().deferred_deletion = true;
    let first = revoke_on_fresh_manager(&f, &claude_id()).await;
    assert_eq!(first["code"], "work_account_runner_failed", "{first}");
    assert!(
        f.state.lock().unwrap().claims.is_empty(),
        "the volume survived"
    );
    assert!(cleanup_pending(&f, &claude_id()).await);
    f.state.lock().unwrap().collect();
    f.state.lock().unwrap().collect();
    revoke_through_manager(&f, &claude_id()).await;
    assert!(!cleanup_pending(&f, &claude_id()).await);
}

/// Heimdall on be5c175c8: the Claude cleanup deleted by name before the
/// UID-bound pass, so a same-name replacement of the developer profile,
/// swapped in after the list, was deleted. Now every delete is UID-bound.
/// Mutation: restore a by-name Sandbox delete in `claude_signin::revoked`
/// → the replacement is deleted.
#[tokio::test]
async fn a_claude_revoke_preserves_a_same_name_replacement_without_the_account() {
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let response = f.mention(&mention(&owner()), None).await;
    assert_eq!(response["ok"], true, "{response}");
    let name = f
        .state
        .lock()
        .unwrap()
        .sandboxes
        .keys()
        .next()
        .unwrap()
        .clone();
    let mut replacement = f.state.lock().unwrap().sandboxes[&name].clone();
    for path in ["/metadata/labels", "/spec/podTemplate/metadata/labels"] {
        replacement
            .pointer_mut(path)
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove(buzz_backend_kubernetes::CLAUDE_ACCOUNT_LABEL);
    }
    replacement["metadata"]["uid"] = "sandbox-uid-replacement".into();
    let swapped = name.clone();
    f.state.lock().unwrap().before_sandbox_delete = Some(Box::new(move |state| {
        state.sandboxes.insert(swapped.clone(), replacement);
        state.pods.insert(swapped, "pod-uid-replacement".into());
    }));
    revoke_through_manager(&f, &claude_id()).await;
    let state = f.state.lock().unwrap();
    assert_eq!(
        state.sandboxes[&name]["metadata"]["uid"],
        "sandbox-uid-replacement"
    );
    assert_eq!(state.pods[&name], "pod-uid-replacement");
}

#[tokio::test]
async fn setup_token_claude_account_runs_multiple_concurrent_threads_without_pvc_or_busy() {
    const SETUP_TOKEN: &str = "sk-ant-oat01-concurrentMultiPodToken_42";
    let f = fixture(json!([{"provider": "claude", "account": claude_id()}])).await;
    let listed = accounts(&f, json!({"action": "list"})).await;
    let saved = accounts(
        &f,
        json!({
            "action": "set_token",
            "revision": listed["revision"],
            "account": claude_id(),
            "token": SETUP_TOKEN
        }),
    )
    .await;
    assert_eq!(saved["ok"], true, "{saved}");

    let first = mention(&owner());
    let second = mention(&owner());
    let third = mention(&owner());
    for root in [&first, &second, &third] {
        let reply = f.mention(root, None).await;
        assert_eq!(reply["ok"], true, "{reply}");
    }
    assert_eq!(f.state.lock().unwrap().sandboxes.len(), 3);
    let by_thread = f.accounts_by_thread();
    for root in [&first, &second, &third] {
        assert_eq!(by_thread[&root.id.to_hex()], CLAUDE_KEY);
    }
    let sandboxes: Vec<_> = f
        .state
        .lock()
        .unwrap()
        .sandboxes
        .values()
        .cloned()
        .collect();
    for sandbox in &sandboxes {
        let pod = &sandbox["spec"]["podTemplate"];
        assert!(
            !pod["spec"]["volumes"]
                .to_string()
                .contains("claude-account"),
            "token-shared Claude pod must not mount an EBS PVC"
        );
        let env = f.launch_env(sandbox);
        assert_eq!(env[buzz_backend_kubernetes::CLAUDE_RUNNER], "1");
        assert_eq!(
            env[buzz_backend_kubernetes::CLAUDE_LAUNCH_TOKEN],
            SETUP_TOKEN
        );
    }
}
