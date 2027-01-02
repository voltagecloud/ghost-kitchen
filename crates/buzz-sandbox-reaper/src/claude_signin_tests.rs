use super::*;
use crate::work_accounts::Stored;
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::Pool;
use nostr::Keys;

const NS: &str = "buzz-agent-staging-dev";
const KEY: &str = "cccccccccccccccccccccccccc";

fn owner() -> Keys {
    Keys::parse(&"33".repeat(32)).unwrap()
}
fn claude() -> String {
    format!("wa_{KEY}")
}
fn codex() -> String {
    format!("wa_{}", "d".repeat(26))
}
fn runner() -> ClaudeRunner {
    ClaudeRunner {
        service_account: "claude-runner".into(),
        signin_service_account: "claude-signin".into(),
        storage_class: "claude-account".into(),
        storage_size: "1Gi".into(),
        profiles: BTreeMap::new(),
        store: crate::routing::ProfileStore::default(),
    }
}
fn defaults() -> serde_json::Map<String, Value> {
    json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "pod_options": {"priority_class_name": "agent-session",
            "node_selector": {"pool": "agents"}}})
    .as_object()
    .unwrap()
    .clone()
}

/// A browser-flow runner's control port, as the manager sees it.
#[derive(Default)]
struct FakeLink {
    progress: std::sync::Mutex<Option<Progress>>,
    /// The (address, token) of every call, and the codes written.
    calls: std::sync::Mutex<Vec<(SocketAddr, String)>>,
    codes: std::sync::Mutex<Vec<String>>,
    /// The runner's login already reached the account volume.
    promoted: std::sync::Mutex<bool>,
    /// Cancels the runner accepted.
    cancels: std::sync::Mutex<usize>,
    /// The runner predates /cancel.
    unsupported: std::sync::Mutex<bool>,
    /// One-shot credential payload returned on `POST /result`.
    claimed: std::sync::Mutex<Option<ClaimedCredential>>,
}

impl FakeLink {
    fn set(&self, state: &str, url: Option<&str>, needs_code: bool) {
        self.set_with_user_code(state, url, needs_code, None);
    }

    fn set_with_user_code(
        &self,
        state: &str,
        url: Option<&str>,
        needs_code: bool,
        user_code: Option<&str>,
    ) {
        *self.progress.lock().unwrap() = Some(Progress {
            state: SigninState::parse(state).expect("test state"),
            url: url.map(str::to_owned),
            needs_code,
            user_code: user_code.map(str::to_owned),
        });
    }

    fn set_claim(&self, credential: ClaimedCredential) {
        *self.claimed.lock().unwrap() = Some(credential);
        self.set("ready_to_claim", None, false);
    }
}

impl RunnerLink for FakeLink {
    fn status<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        self.calls.lock().unwrap().push((address, token.into()));
        let progress = self.progress.lock().unwrap().clone();
        Box::pin(async move { progress.ok_or(LinkError::Unavailable) })
    }

    fn code<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
        code: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        self.calls.lock().unwrap().push((address, token.into()));
        let mut progress = self.progress.lock().unwrap();
        let waiting = progress.as_ref().is_some_and(|p| p.needs_code);
        let reply = if waiting {
            self.codes.lock().unwrap().push(code.into());
            *progress = Some(Progress {
                state: SigninState::Verifying,
                url: None,
                needs_code: false,
                user_code: None,
            });
            Ok(progress.clone().unwrap())
        } else {
            Err(LinkError::NotWaiting)
        };
        Box::pin(async move { reply })
    }

    fn cancel<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<Progress, LinkError>> {
        self.calls.lock().unwrap().push((address, token.into()));
        let progress = self.progress.lock().unwrap().clone();
        let reply = match (progress, *self.promoted.lock().unwrap()) {
            _ if *self.unsupported.lock().unwrap() => Err(LinkError::Unsupported),
            (None, _) => Err(LinkError::Unavailable),
            (Some(_), true) => Err(LinkError::NotWaiting),
            (Some(progress), false) => {
                *self.cancels.lock().unwrap() += 1;
                Ok(progress)
            }
        };
        Box::pin(async move { reply })
    }

    fn claim_result<'a>(
        &'a self,
        address: SocketAddr,
        token: &'a str,
    ) -> Pending<'a, Result<ClaimedCredential, LinkError>> {
        self.calls.lock().unwrap().push((address, token.into()));
        let payload = self.claimed.lock().unwrap().take();
        Box::pin(async move { payload.ok_or(LinkError::NotWaiting) })
    }
}

const CONTROL: [u8; 32] = [7; 32];
const URL: &str =
    "https://claude.com/cai/oauth/authorize?code=true&client_id=c&code_challenge=x&state=s";

struct Fixture {
    state: sandbox_fake::Shared,
    client: kube::Client,
    runner: ClaudeRunner,
    defaults: serde_json::Map<String, Value>,
    link: FakeLink,
    codex_broker: Option<WorkAccountCodexBroker>,
}

impl Fixture {
    fn context(&self) -> Context<'_> {
        Context {
            client: self.client.clone(),
            namespace: NS,
            owner: owner().public_key(),
            runner: Some(&self.runner),
            defaults: &self.defaults,
            control: &CONTROL,
            link: &self.link,
            codex_broker: self.codex_broker.as_ref(),
        }
    }

    async fn alias_of(&self, account: &str) -> String {
        Store::load(self.client.clone(), NS, owner().public_key())
            .await
            .unwrap()
            .get(account)
            .unwrap()
            .alias
            .clone()
    }

    async fn status_of(&self, account: &str) -> Status {
        Store::load(self.client.clone(), NS, owner().public_key())
            .await
            .unwrap()
            .get(account)
            .unwrap()
            .status
    }

    /// Move the sign-in runner to `phase`, with `message` as its result.
    fn finish(&self, phase: &str, message: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        let pod = state.bare_pods.get_mut(&signin_pod(KEY)).unwrap();
        pod["status"] = json!({"phase": phase, "podIP": "10.0.0.7"});
        if let Some(message) = message {
            pod["status"]["containerStatuses"] = json!([{"name": "signin", "image": "i",
                "imageID": "", "ready": false, "restartCount": 0,
                "state": {"terminated": {"exitCode": 0, "message": message}}}]);
        }
    }
}

async fn fixture(claude_status: Status) -> Fixture {
    let state = sandbox_fake::Shared::default();
    let client = sandbox_fake::client(&state);
    let account = |id: String, provider: &str, status| Stored {
        id,
        provider: provider.into(),
        alias: provider.into(),
        org: None,
        status,
        created_at: 1,
        gemini_login: None,
        grok_login: None,
        codex_worker: (provider == "codex").then(|| {
            crate::work_accounts::CodexWorker::Active(
                serde_json::from_value(json!("at-synthetic")).unwrap(),
            )
        }),
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    };
    Store::write(
        client.clone(),
        NS,
        owner().public_key(),
        "",
        vec![
            account(claude(), "claude", claude_status),
            account(codex(), "codex", Status::Ready),
        ],
        Pool::default(),
    )
    .await
    .unwrap();
    Fixture {
        state,
        client,
        runner: runner(),
        defaults: defaults(),
        link: FakeLink::default(),
        codex_broker: None,
    }
}

/// The sign-in runner mounts only its account's volume and holds no agent
/// key, profile, Secret, or ServiceAccount token. The connect token is
/// returned once; the Pod keeps only its hash.
#[tokio::test]
async fn a_signin_runner_holds_only_its_account_volume() {
    let f = fixture(Status::Pending).await;
    let reply = start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    let token = reply["token"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 64);
    assert_eq!(reply["port"], SIGNIN_PORT);

    let state = f.state.lock().unwrap().claims.clone();
    let pods = f.state.lock().unwrap().bare_pods.clone();
    let claim = &state[&format!("claude-account-{KEY}")];
    assert_eq!(claim["spec"]["accessModes"], json!(["ReadWriteOncePod"]));
    assert_eq!(claim["spec"]["storageClassName"], "claude-account");
    assert_eq!(claim["metadata"]["labels"][CLAUDE_ACCOUNT_LABEL], KEY);

    let pod = &pods[&signin_pod(KEY)];
    let spec = &pod["spec"];
    assert_eq!(spec["serviceAccountName"], "claude-signin");
    assert_eq!(spec["automountServiceAccountToken"], false);
    assert_eq!(spec["priorityClassName"], "agent-session");
    assert_eq!(spec["nodeSelector"]["pool"], "agents");
    assert_eq!(pod["metadata"]["labels"][SIGNIN_LABEL], "v1");
    assert_eq!(pod["metadata"]["labels"][CLAUDE_ACCOUNT_LABEL], KEY);
    let volumes = spec["volumes"].as_array().unwrap();
    assert_eq!(volumes.len(), 1);
    assert_eq!(
        volumes[0]["persistentVolumeClaim"]["claimName"],
        format!("claude-account-{KEY}")
    );
    let container = &spec["containers"][0];
    assert_eq!(container["command"], json!([SIGNIN_COMMAND, "serve"]));
    // A small scratch allowance, not the namespace default.
    assert_eq!(
        container["resources"]["limits"]["ephemeral-storage"],
        "256Mi"
    );
    assert_eq!(
        container["resources"]["requests"]["ephemeral-storage"],
        "64Mi"
    );
    assert!(container.get("envFrom").is_none());
    let text = pod.to_string();
    assert!(!text.contains(&token), "the Pod holds the connect token");
    assert!(text.contains(&hex(&Sha256::digest(token.as_bytes()))));
    assert!(
        !text.contains("secret"),
        "the sign-in Pod references a Secret"
    );
    // One sign-in at a time.
    let again = start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap_err();
    assert_eq!(again["code"], "work_account_signin_running");
}

#[tokio::test]
async fn only_an_enabled_route_and_an_unrevoked_claude_account_sign_in() {
    let f = fixture(Status::Revoked).await;
    let mut disabled = f.context();
    disabled.runner = None;
    let error = start(&disabled, &claude(), Flow::Terminal)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_claude_disabled");
    for account in [claude(), codex(), format!("wa_{}", "e".repeat(26))] {
        let error = start(&f.context(), &account, Flow::Terminal)
            .await
            .unwrap_err();
        assert_eq!(error["code"], "invalid_work_accounts", "{account}");
    }
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    assert!(f.state.lock().unwrap().claims.is_empty());
}

/// A work runner holds the volume, so sign-in waits for it to end.
#[tokio::test]
async fn sign_in_waits_while_a_work_runner_holds_the_account() {
    let f = fixture(Status::Ready).await;
    f.state.lock().unwrap().bare_pods.insert(
        "worker".into(),
        json!({"metadata": {"name": "worker", "namespace": NS,
            "labels": {CLAUDE_ACCOUNT_LABEL: KEY}}, "status": {"phase": "Running"}}),
    );
    let error = start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_busy");
    // An ended Pod does not hold it.
    f.state.lock().unwrap().bare_pods.get_mut("worker").unwrap()["status"]["phase"] =
        json!("Succeeded");
    assert!(start(&f.context(), &claude(), Flow::Terminal).await.is_ok());
}

/// A finished claude.ai login makes the account ready and removes the
/// runner. The address is shown only while it waits for the owner.
#[tokio::test]
async fn a_subscription_signin_makes_the_account_ready() {
    let f = fixture(Status::Pending).await;
    start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(reply["state"], "starting");
    f.finish("Running", None);
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(reply["state"], "waiting");
    assert_eq!(reply["address"], "10.0.0.7");
    f.finish(
        "Succeeded",
        Some(r#"{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max"}"#),
    );
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(reply["state"], "ready", "{reply}");
    assert_eq!(reply["subscription_type"], "max");
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(reply["state"], "ready");
}

/// An API key login, no login, or an unreadable result never makes an
/// account ready. A reconnect that fails takes a ready account back to
/// needs sign-in.
#[tokio::test]
async fn anything_but_a_subscription_login_needs_sign_in() {
    for message in [
        r#"{"logged_in":true,"auth_method":"api_key","subscription_type":null}"#,
        r#"{"logged_in":false,"auth_method":null,"subscription_type":null}"#,
    ] {
        let f = fixture(Status::Ready).await;
        start(&f.context(), &claude(), Flow::Terminal)
            .await
            .unwrap();
        f.finish("Failed", Some(message));
        let reply = status(&f.context(), &claude()).await.unwrap();
        assert_eq!(reply["state"], "needs_signin", "{message}");
        assert_eq!(f.status_of(&claude()).await, Status::Pending);
    }
}

/// A runner that ends without a readable result (abandoned until its
/// deadline, a refused token, or a malformed or oversized result) changes
/// nothing: a ready account stays ready and a pending one stays pending.
/// Mutation: mark the account `Pending` when there is no result → the
/// ready case fails.
#[tokio::test]
async fn a_signin_without_a_result_keeps_the_account_as_it_was() {
    let long = format!(
        r#"{{"logged_in":true,"auth_method":"claude.ai","subscription_type":"{}"}}"#,
        "m".repeat(MAX_RESULT_BYTES)
    );
    for (before, after) in [(Status::Ready, "ready"), (Status::Pending, "needs_signin")] {
        for message in [
            None,
            Some("not json"),
            Some(r#"{"logged_in":true,"auth_method":"claude.ai","token":"x"}"#),
            Some(long.as_str()),
        ] {
            let f = fixture(before).await;
            start(&f.context(), &claude(), Flow::Terminal)
                .await
                .unwrap();
            f.finish("Failed", message);
            let reply = status(&f.context(), &claude()).await.unwrap();
            assert_eq!(reply["state"], after, "{message:?}");
            assert_eq!(f.status_of(&claude()).await, before);
            assert!(f.state.lock().unwrap().bare_pods.is_empty());
        }
    }
}

#[tokio::test]
async fn cancel_closes_the_runner_and_keeps_the_account() {
    let f = fixture(Status::Ready).await;
    start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    assert_eq!(
        cancel(&f.context(), &claude(), None).await.unwrap()["state"],
        "cancelled"
    );
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
}

/// Revocation deletes the account's volume and every Pod that holds it, and
/// nothing of another account.
#[tokio::test]
async fn revocation_deletes_the_volume_and_its_pods_only() {
    let f = fixture(Status::Ready).await;
    start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    let other = "e".repeat(26);
    {
        let mut state = f.state.lock().unwrap();
        state.claims.insert(
            format!("claude-account-{other}"),
            json!({"metadata": {"name": format!("claude-account-{other}")}}),
        );
        state.bare_pods.insert(
            "other-runner".into(),
            json!({"metadata": {"name": "other-runner", "namespace": NS,
                "labels": {CLAUDE_ACCOUNT_LABEL: other}}, "status": {"phase": "Running"}}),
        );
    }
    revoked(&f.client, NS, KEY).await.unwrap();
    let state = f.state.lock().unwrap();
    assert!(!state.claims.contains_key(&format!("claude-account-{KEY}")));
    assert!(!state.bare_pods.contains_key(&signin_pod(KEY)));
    assert!(state
        .claims
        .contains_key(&format!("claude-account-{other}")));
    assert!(state.bare_pods.contains_key("other-runner"));
}

/// The browser flow returns nothing secret. Its Pod opens only the control
/// port, holds only the control token's hash and a nonce, and the manager
/// derives the same token again from the Pod.
#[tokio::test]
async fn a_browser_signin_runner_holds_only_a_control_token_hash() {
    let f = fixture(Status::Pending).await;
    let reply = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let pod = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)].clone();
    // The attempt is the Pod's UID: nothing secret.
    assert_eq!(
        reply,
        json!({"ok": true, "account": claude(), "attempt": pod["metadata"]["uid"],
            "state": "starting", "needs_code": false})
    );
    let container = &pod["spec"]["containers"][0];
    assert_eq!(
        container["ports"],
        json!([{"containerPort": 7682, "name": "control", "protocol": "TCP"}])
    );
    let env: BTreeMap<String, String> = container["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|var| {
            (
                var["name"].as_str().unwrap().into(),
                var["value"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(env["BUZZ_CLAUDE_SIGNIN_FLOW"], "browser");
    assert!(!env.contains_key("BUZZ_CLAUDE_SIGNIN_TOKEN_SHA256"));
    let token = control_token(&CONTROL, &signin_pod(KEY), &env[NONCE_ENV]);
    assert_eq!(
        env["BUZZ_CLAUDE_SIGNIN_CONTROL_SHA256"],
        hex(&Sha256::digest(token.as_bytes()))
    );
    assert!(
        !pod.to_string().contains(&token),
        "the Pod holds the control token"
    );
    // Another manager key derives another token.
    assert_ne!(
        token,
        control_token(&[8; 32], &signin_pod(KEY), &env[NONCE_ENV])
    );
    assert_eq!(pod["metadata"]["labels"][SIGNIN_LABEL], "v1");
}

/// starting → waiting_for_code (with the URL) → verifying → ready. The
/// code goes to the runner once, with the derived token, and a ready
/// account still named "Claude Code" takes the reported email.
#[tokio::test]
async fn a_browser_signin_moves_from_link_to_code_to_ready() {
    let f = fixture(Status::Pending).await;
    rename(&f, "Claude Code").await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    // Pending Pod, then running without an IP, then an unreachable runner.
    assert_eq!(
        status(&f.context(), &claude()).await.unwrap()["state"],
        "starting"
    );
    f.finish("Running", None);
    assert_eq!(
        status(&f.context(), &claude()).await.unwrap()["state"],
        "starting"
    );
    f.link.set("waiting_for_code", Some(URL), true);
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(
        reply,
        json!({"ok": true, "account": claude(), "attempt": attempt, "state": "waiting_for_code",
            "url": URL, "needs_code": true})
    );
    let reply = code(&f.context(), &claude(), &attempt, "fixture-code#state")
        .await
        .unwrap();
    assert_eq!(reply["state"], "verifying");
    assert_eq!(
        *f.link.codes.lock().unwrap(),
        vec!["fixture-code#state".to_string()]
    );
    // Single use: a second code is refused by the runner.
    let again = code(&f.context(), &claude(), &attempt, "another-code")
        .await
        .unwrap_err();
    assert_eq!(again["code"], "work_account_signin_no_code");
    let (address, token) = f.link.calls.lock().unwrap()[0].clone();
    assert_eq!(address, "10.0.0.7:7682".parse().unwrap());
    let pod = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)].clone();
    let nonce = pod["spec"]["containers"][0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .find(|var| var["name"] == NONCE_ENV)
        .unwrap()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(token, control_token(&CONTROL, &signin_pod(KEY), &nonce));
    f.finish(
        "Succeeded",
        Some(r#"{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max","email":"owner@example.invalid"}"#),
    );
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(
        reply,
        json!({"ok": true, "account": claude(), "attempt": attempt, "state": "ready",
            "needs_code": false, "subscription_type": "max"})
    );
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
    assert_eq!(f.alias_of(&claude()).await, "owner@example.invalid");
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
}

async fn rename(f: &Fixture, alias: &str) {
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let mut accounts = store.accounts.clone();
    accounts
        .iter_mut()
        .find(|a| a.id == claude())
        .unwrap()
        .alias = alias.into();
    Store::write(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        accounts,
        store.pool.clone(),
    )
    .await
    .unwrap();
}

/// An owner-chosen name stays; an email that is no valid name is ignored.
#[tokio::test]
async fn only_a_default_name_takes_the_email() {
    for (alias, email, expected) in [
        ("Team Max", "owner@example.invalid", "Team Max"),
        (
            "Claude Code",
            &*format!("{}@example.invalid", "x".repeat(60)),
            "Claude Code",
        ),
    ] {
        let f = fixture(Status::Pending).await;
        rename(&f, alias).await;
        start(&f.context(), &claude(), Flow::Browser).await.unwrap();
        f.finish(
            "Succeeded",
            Some(&format!(r#"{{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max","email":"{email}"}}"#)),
        );
        assert_eq!(
            status(&f.context(), &claude()).await.unwrap()["state"],
            "ready"
        );
        assert_eq!(f.alias_of(&claude()).await, expected);
    }
}

/// A browser attempt reports its own result, and only a verified
/// subscription changes the account: a non-subscription login or an
/// inconclusive check is `failed`, a runner without a result is `expired`,
/// and in each case a ready account stays ready (the runner staged its
/// login off the volume, so the current login is untouched).
#[tokio::test]
async fn a_browser_signin_fails_or_expires_without_changing_the_account() {
    let api_key =
        r#"{"logged_in":true,"auth_method":"api_key","subscription_type":null,"email":null}"#;
    let inconclusive = r#"{"logged_in":false,"auth_method":null,"subscription_type":null,"email":null,"inconclusive":true}"#;
    for before in [Status::Ready, Status::Pending] {
        for (result, after) in [
            (Some(api_key), "failed"),
            (Some(inconclusive), "failed"),
            (None, "expired"),
        ] {
            let f = fixture(before).await;
            start(&f.context(), &claude(), Flow::Browser).await.unwrap();
            f.finish("Failed", result);
            let reply = status(&f.context(), &claude()).await.unwrap();
            assert_eq!(reply["state"], after, "{before:?} {result:?}");
            assert!(reply.get("subscription_type").is_none());
            assert_eq!(f.status_of(&claude()).await, before, "{result:?}");
            assert!(f.state.lock().unwrap().bare_pods.is_empty());
        }
    }
}

/// A browser runner stages its login on its own scratch volume, off the
/// account volume.
#[tokio::test]
async fn a_browser_runner_stages_its_login_off_the_account_volume() {
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let pod = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)].clone();
    let staging = pod["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|volume| volume["name"] == "staging")
        .unwrap()
        .clone();
    assert_eq!(staging["emptyDir"]["sizeLimit"], "64Mi");
    assert_eq!(pod["spec"]["terminationGracePeriodSeconds"], 5);
    let env = &pod["spec"]["containers"][0]["env"];
    assert!(env
        .as_array()
        .unwrap()
        .iter()
        .any(|var| var["name"] == STAGING_ENV && var["value"] == STAGING_PATH));
    assert_ne!(STAGING_PATH, CLAUDE_ACCOUNT_PATH);
    // The terminal flow is unchanged.
    cancel(&f.context(), &claude(), started["attempt"].as_str())
        .await
        .unwrap();
    start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    let pod = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)].clone();
    assert_eq!(pod["spec"]["volumes"].as_array().unwrap().len(), 1);
}

/// A code or cancel for an earlier attempt never reaches its replacement:
/// the code is refused before the runner sees it, and the cancel leaves
/// the replacement open. A finished runner's removal names its UID.
#[tokio::test]
async fn a_stale_attempt_cannot_use_or_close_its_replacement() {
    let f = fixture(Status::Pending).await;
    let first = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let first = first["attempt"].as_str().unwrap().to_owned();
    cancel(&f.context(), &claude(), Some(&first)).await.unwrap();
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    let second = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let second = second["attempt"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    f.finish("Running", None);
    f.link.set("waiting_for_code", Some(URL), true);
    let error = code(&f.context(), &claude(), &first, "stale-code#state")
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_signin_closed");
    assert!(
        f.link.codes.lock().unwrap().is_empty(),
        "a stale code reached the runner"
    );
    // A cancel for the gone attempt reports the stored account.
    assert_eq!(
        cancel(&f.context(), &claude(), Some(&first)).await.unwrap()["state"],
        "needs_signin"
    );
    assert!(
        f.state
            .lock()
            .unwrap()
            .bare_pods
            .contains_key(&signin_pod(KEY)),
        "a stale cancel closed the replacement"
    );
    // A cancel without an attempt (a terminal Setup screen) closes only a
    // terminal runner.
    let error = cancel(&f.context(), &claude(), None).await.unwrap_err();
    assert_eq!(error["code"], "work_account_signin_browser");
    assert!(f.state.lock().unwrap().bare_pods.len() == 1);
    code(&f.context(), &claude(), &second, "fresh-code#state")
        .await
        .unwrap();
    // A runner being deleted takes no code.
    f.state
        .lock()
        .unwrap()
        .bare_pods
        .get_mut(&signin_pod(KEY))
        .unwrap()["metadata"]["deletionTimestamp"] = "2026-12-12T00:00:00Z".into();
    let error = code(&f.context(), &claude(), &second, "fresh-code#state")
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_signin_closed");
    for bad in ["", "has space", &"x".repeat(65)] {
        let error = cancel(&f.context(), &claude(), Some(bad))
            .await
            .unwrap_err();
        assert_eq!(error["code"], "invalid_work_accounts", "{bad:?}");
    }
}

/// A code needs a running browser-flow runner and a plausible value.
#[tokio::test]
async fn a_code_needs_a_waiting_browser_runner() {
    let f = fixture(Status::Pending).await;
    let error = code(&f.context(), &claude(), "pod-uid-1", "fixture-code")
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_signin_closed");
    start(&f.context(), &claude(), Flow::Terminal)
        .await
        .unwrap();
    f.finish("Running", None);
    let terminal = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)]["metadata"]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let error = code(&f.context(), &claude(), &terminal, "fixture-code")
        .await
        .unwrap_err();
    assert_eq!(
        error["code"], "work_account_signin_no_code",
        "a terminal runner took a code"
    );
    cancel(&f.context(), &claude(), None).await.unwrap();
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Running", None);
    f.link.set("waiting_for_browser", Some(URL), false);
    let error = code(&f.context(), &claude(), &attempt, "fixture-code")
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_signin_no_code");
    for bad in ["", "has space", "new\nline", "short", &"x".repeat(1025)] {
        let error = code(&f.context(), &claude(), &attempt, bad)
            .await
            .unwrap_err();
        assert_eq!(error["code"], "invalid_work_accounts", "{bad:?}");
    }
    assert!(f.link.codes.lock().unwrap().is_empty());
}

/// Only an HTTPS Anthropic authorize URL is relayed; a waiting runner
/// without one is reported as starting, with no URL.
#[test]
fn only_anthropic_authorize_urls_are_relayed() {
    use buzz_session_control::work_accounts::authorize_url;
    assert_eq!(authorize_url(URL).as_deref(), Some(URL));
    for bad in [
        "http://claude.ai/oauth/authorize?x",
        "https://claude.ai:8443/oauth/authorize?x",
        "https://evil.example/oauth/authorize?x",
        "https://claude.ai.evil.example/oauth/authorize?x",
        "https://user@claude.ai/oauth/authorize?x",
        "https://claude.ai/login?x",
        "https://claude.ai/oauth/authorize?x\n",
    ] {
        assert_eq!(authorize_url(bad), None, "{bad}");
    }
    let progress = |state: &str, url: Option<&str>| Progress {
        state: SigninState::parse(state).expect("test state"),
        url: url.map(str::to_owned),
        needs_code: true,
        user_code: None,
    };
    let reply = progress_reply(
        "a",
        "u",
        progress(
            "waiting_for_code",
            Some("https://evil.example/oauth/authorize?x"),
        ),
    );
    assert_eq!(
        reply,
        json!({"ok": true, "account": "a", "attempt": "u", "state": "starting", "needs_code": false})
    );
    let reply = progress_reply("a", "u", progress("verifying", Some(URL)));
    assert_eq!(
        reply,
        json!({"ok": true, "account": "a", "attempt": "u", "state": "verifying", "needs_code": false})
    );
    let reply = progress_reply("a", "u", progress("ready", Some(URL)));
    assert_eq!(reply["state"], "starting", "a runner cannot claim ready");
}

/// Cancel never discards a login that may already be on the account
/// volume (Tyr's re-review of 2f0667391): a finished runner is finalized
/// and its result recorded; a running runner that already promoted keeps
/// running and its status is returned; an unreachable running runner is
/// not deleted. Only a runner that confirms the cancel is deleted.
/// Mutation: delete the Pod without asking or reading its phase → the
/// verified result is lost and the account stays pending.
#[tokio::test]
async fn cancel_never_discards_a_login_that_may_be_saved() {
    let verified = r#"{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max","email":"owner@example.invalid","inconclusive":false}"#;
    // Finished: the cancel finalizes it.
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Succeeded", Some(verified));
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "ready", "{reply}");
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
    assert!(f.state.lock().unwrap().bare_pods.is_empty());

    // Running and already promoted: not deleted, still verifying.
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Running", None);
    f.link.set("verifying", None, false);
    *f.link.promoted.lock().unwrap() = true;
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "verifying", "{reply}");
    assert_eq!(
        f.state.lock().unwrap().bare_pods.len(),
        1,
        "a promoted runner was deleted"
    );

    // Running and unreachable: not deleted, retryable.
    *f.link.progress.lock().unwrap() = None;
    let error = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "work_account_runner_failed");
    assert_eq!(f.state.lock().unwrap().bare_pods.len(), 1);

    // Running and not promoted: the runner confirms, then it is deleted.
    *f.link.promoted.lock().unwrap() = false;
    f.link.set("waiting_for_code", Some(URL), true);
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "cancelled");
    assert_eq!(*f.link.cancels.lock().unwrap(), 1);
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    assert_eq!(f.status_of(&claude()).await, Status::Pending);
}

/// A cancel queued behind the status read that finished the runner never
/// says "cancelled" over a saved login (Tyr's recheck of 54862c94d): the
/// attempt is gone, so the reply is the stored account. A runner from the
/// previous image, without /cancel, is deleted as before.
/// Mutation: reply "cancelled" when the named attempt is gone → the saved
/// login is reported as cancelled.
#[tokio::test]
async fn a_cancel_after_the_result_was_recorded_reports_the_account() {
    let verified = r#"{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max","email":"owner@example.invalid","inconclusive":false}"#;
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Succeeded", Some(verified));
    assert_eq!(
        status(&f.context(), &claude()).await.unwrap()["state"],
        "ready"
    );
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "ready", "{reply}");
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
    // A repeat is stable.
    let again = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(again["state"], "ready");

    // A runner without /cancel is deleted, as the previous image was.
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Running", None);
    f.link.set("waiting_for_browser", Some(URL), false);
    *f.link.unsupported.lock().unwrap() = true;
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "cancelled");
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
}

/// A cancelled reconnect leaves the previous login ready, and an attempt
/// that ended with an error is reported as such, whether a status read or
/// the cancel itself finished it.
#[tokio::test]
async fn a_cancel_reports_the_previous_login_and_errors_truthfully() {
    let api_key =
        r#"{"logged_in":true,"auth_method":"api_key","subscription_type":null,"email":null}"#;
    // A status read finished the reconnect as failed; the queued cancel
    // reports the stored account, still ready on its previous login.
    let f = fixture(Status::Ready).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Failed", Some(api_key));
    assert_eq!(
        status(&f.context(), &claude()).await.unwrap()["state"],
        "failed"
    );
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "ready", "{reply}");
    assert!(
        reply.get("attempt").is_none(),
        "a stored state named the attempt: {reply}"
    );
    assert_eq!(f.status_of(&claude()).await, Status::Ready);
    // The cancel itself finishes an attempt that ended with an error.
    let f = fixture(Status::Pending).await;
    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    f.finish("Failed", Some(api_key));
    let reply = cancel(&f.context(), &claude(), Some(&attempt))
        .await
        .unwrap();
    assert_eq!(reply["state"], "failed", "{reply}");
    assert_eq!(reply["attempt"], attempt.as_str());
    assert_eq!(f.status_of(&claude()).await, Status::Pending);
}

#[tokio::test]
async fn unified_claude_browser_signin_is_volumeless_saves_token_and_deletes_legacy_pvc() {
    let f = fixture(Status::Ready).await;
    // Simulate a legacy PVC (e.g. wa_embr33v before Renew migration).
    ensure_claim(&f.context(), &f.runner, KEY).await.unwrap();
    assert!(f.state.lock().unwrap().claims.contains_key(&claim(KEY)));

    let started = start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    let pod = f.state.lock().unwrap().bare_pods[&signin_pod(KEY)].clone();
    // Zero PVC mounted on the browser Pod; only emptyDir staging.
    let volumes = pod["spec"]["volumes"].as_array().unwrap();
    assert_eq!(volumes.len(), 1);
    assert_eq!(volumes[0]["name"], "staging");
    assert!(volumes[0].get("persistentVolumeClaim").is_none());
    let env: BTreeMap<String, String> = pod["spec"]["containers"][0]["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().into(),
                v["value"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(env[PROVIDER_ENV], "claude");
    assert_eq!(env[MODE_ENV], "setup_token");

    f.finish("Running", None);
    let setup_token = format!("sk-ant-oat01-{}", "A9_z".repeat(12));
    f.link.set_claim(ClaimedCredential::Claude {
        token: setup_token.clone(),
        email: Some("dev@voltage.cloud".into()),
    });
    let reply = status(&f.context(), &claude()).await.unwrap();
    assert_eq!(reply["state"], "ready");
    assert_eq!(reply["attempt"], attempt);
    assert!(f.state.lock().unwrap().bare_pods.is_empty());
    // Legacy PVC was deleted during Renew migration!
    assert!(!f.state.lock().unwrap().claims.contains_key(&claim(KEY)));
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let saved = store.get(&claude()).unwrap();
    assert_eq!(saved.status, Status::Ready);
    assert_eq!(saved.claude_token().unwrap().value(), setup_token);
    assert!(saved.token_expires_at.is_some());
}

#[tokio::test]
async fn unified_codex_and_gemini_browser_signin_persist_broker_and_login() {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use base64::Engine;

    let mut f = fixture(Status::Pending).await;
    let gemini_id = format!("wa_{}", "g".repeat(26));
    let codex_pending = format!("wa_{}", "x".repeat(26));
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let mut accounts = store.accounts.clone();
    accounts.push(Stored {
        id: codex_pending.clone(),
        provider: Provider::Codex.as_str().into(),
        alias: "Codex".into(),
        org: None,
        status: Status::Pending,
        created_at: 2,
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    });
    accounts.push(Stored {
        id: gemini_id.clone(),
        provider: Provider::Gemini.as_str().into(),
        alias: "Gemini".into(),
        org: None,
        status: Status::Pending,
        created_at: 3,
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    });
    Store::write(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        accounts,
        store.pool,
    )
    .await
    .unwrap();

    // Codex without broker configured fails cleanly.
    let err = start(&f.context(), &codex_pending, Flow::Browser)
        .await
        .unwrap_err();
    assert_eq!(err["code"], "work_account_codex_disabled");

    // Attach K8s-CAS broker and run full Codex device-auth sign-in.
    f.codex_broker = Some(
        WorkAccountCodexBroker::new(
            f.client.clone(),
            crate::codex_login::OAuth::local("http://127.0.0.1:1/oauth/token").unwrap(),
            [NS.to_owned()],
            "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
            "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n".into(),
        )
        .unwrap(),
    );
    let started = start(&f.context(), &codex_pending, Flow::Browser)
        .await
        .unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    let codex_key = claude_key(&codex_pending).unwrap();
    {
        let mut st = f.state.lock().unwrap();
        let pod = st.bare_pods.get_mut(&signin_pod(codex_key)).unwrap();
        pod["status"] = json!({"phase": "Running", "podIP": "10.0.0.8"});
    }
    f.link.set_with_user_code(
        "waiting_for_browser",
        Some("https://auth.openai.com/codex/device"),
        false,
        Some("WXYZ-12345"),
    );
    let waiting = status(&f.context(), &codex_pending).await.unwrap();
    assert_eq!(
        waiting,
        json!({"ok": true, "account": codex_pending, "attempt": attempt,
            "state": "waiting_for_browser", "needs_code": false,
            "url": "https://auth.openai.com/codex/device", "user_code": "WXYZ-12345"})
    );
    let jwt = |claims: Value| format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
    f.link.set_claim(ClaimedCredential::Codex {
        tokens: crate::codex_login::Tokens {
            id_token: jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-9"}})),
            access_token: jwt(json!({"exp": 1_900_000_000i64})),
            refresh_token: "rt-fixture".into(),
            account_id: "acct-9".into(),
        },
        email: Some("codex@voltage.cloud".into()),
    });
    let ready = status(&f.context(), &codex_pending).await.unwrap();
    assert_eq!(ready["state"], "ready");
    assert!(f
        .state
        .lock()
        .unwrap()
        .secrets
        .contains_key(&format!("buzz-codex-broker-{codex_key}")));
    let saved = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let saved_codex = saved.get(&codex_pending).unwrap();
    assert_eq!(saved_codex.status, Status::Ready);
    assert_eq!(saved_codex.alias, "codex@voltage.cloud");
    assert!(saved_codex.codex_grant().is_some());

    // Now run full Gemini browser sign-in with Google OAuth URL + `/` code.
    let started = start(&f.context(), &gemini_id, Flow::Browser)
        .await
        .unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    let gemini_key = claude_key(&gemini_id).unwrap();
    {
        let mut st = f.state.lock().unwrap();
        let pod = st.bare_pods.get_mut(&signin_pod(gemini_key)).unwrap();
        pod["status"] = json!({"phase": "Running", "podIP": "10.0.0.9"});
    }
    let google_url = "https://accounts.google.com/o/oauth2/v2/auth?client_id=agy&state=xyz";
    f.link.set("waiting_for_code", Some(google_url), true);
    let waiting = status(&f.context(), &gemini_id).await.unwrap();
    assert_eq!(waiting["state"], "waiting_for_code");
    assert_eq!(waiting["url"], google_url);
    assert_eq!(waiting["needs_code"], true);
    let sent = code(&f.context(), &gemini_id, &attempt, "4/0AeanS0_code")
        .await
        .unwrap();
    assert_eq!(sent["state"], "verifying");
    let valid_login = STANDARD.encode(
        json!({"auth_method": "consumer", "id_token_email": "alice@voltage.cloud",
            "token": {"access_token": "ya29.fixture"}})
        .to_string(),
    );
    f.link.set_claim(ClaimedCredential::Gemini {
        login: valid_login.clone(),
        email: Some("alice@voltage.cloud".into()),
    });
    let ready = status(&f.context(), &gemini_id).await.unwrap();
    assert_eq!(ready["state"], "ready");
    let saved = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let saved_gemini = saved.get(&gemini_id).unwrap();
    assert_eq!(saved_gemini.status, Status::Ready);
    assert_eq!(saved_gemini.org.as_deref(), Some("voltage.cloud"));
    assert_eq!(saved_gemini.alias, "alice@voltage.cloud");
    assert_eq!(
        saved_gemini.gemini_login.as_ref().unwrap().value(),
        valid_login
    );
}

#[tokio::test]
async fn concurrent_revoke_during_codex_claim_cleans_up_broker_secret_and_fails() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let mut f = fixture(Status::Pending).await;
    let codex_id = format!("wa_{}", "r".repeat(26));
    let codex_key = claude_key(&codex_id).unwrap();
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let mut accounts = store.accounts.clone();
    accounts.push(Stored {
        id: codex_id.clone(),
        provider: Provider::Codex.as_str().into(),
        alias: "Codex".into(),
        org: None,
        status: Status::Pending,
        created_at: 2,
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    });
    let written = Store::write(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        accounts,
        store.pool,
    )
    .await
    .unwrap();
    f.codex_broker = Some(
        WorkAccountCodexBroker::new(
            f.client.clone(),
            crate::codex_login::OAuth::local("http://127.0.0.1:1/oauth/token").unwrap(),
            [NS.to_owned()],
            "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
            "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n".into(),
        )
        .unwrap(),
    );
    let started = start(&f.context(), &codex_id, Flow::Browser).await.unwrap();
    let attempt = started["attempt"].as_str().unwrap().to_owned();
    {
        let mut st = f.state.lock().unwrap();
        let pod = st.bare_pods.get_mut(&signin_pod(codex_key)).unwrap();
        pod["status"] = json!({"phase": "Running", "podIP": "10.0.0.10"});
    }
    // Simulate a concurrent revoke after start() and right before save_codex_grant() writes.
    let mut revoked_accounts = written.accounts.clone();
    revoked_accounts
        .iter_mut()
        .find(|a| a.id == codex_id)
        .unwrap()
        .status = Status::Revoked;
    Store::write(
        f.client.clone(),
        NS,
        owner().public_key(),
        &written.revision,
        revoked_accounts,
        written.pool,
    )
    .await
    .unwrap();

    let jwt = |claims: Value| format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
    f.link.set_claim(ClaimedCredential::Codex {
        tokens: crate::codex_login::Tokens {
            id_token: jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-r"}})),
            access_token: jwt(json!({"exp": 1_900_000_000i64})),
            refresh_token: "rt-fixture".into(),
            account_id: "acct-r".into(),
        },
        email: Some("codex@voltage.cloud".into()),
    });
    let reply = claim_and_persist(
        &f.context(),
        &codex_id,
        codex_key,
        Provider::Codex.as_str(),
        &attempt,
        "10.0.0.10:7682".parse().unwrap(),
        "tok",
    )
    .await
    .unwrap();
    assert_eq!(reply["state"], "failed");
    assert!(
        !f.state
            .lock()
            .unwrap()
            .secrets
            .contains_key(&format!("buzz-codex-broker-{codex_key}")),
        "broker Secret was orphaned after concurrent revoke"
    );
}

/// Finishing a sign-in preserves the owner's stored `model_policy`.
#[tokio::test]
async fn signin_mark_preserves_existing_model_policy() {
    let f = fixture(Status::Pending).await;
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let policy = crate::model_policy::ModelPolicy::defaults();
    Store::write_with_policy(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        store.accounts,
        store.pool,
        Some(policy.clone()),
    )
    .await
    .unwrap();
    let verified = r#"{"logged_in":true,"auth_method":"claude.ai","subscription_type":"max","email":"owner@example.invalid","inconclusive":false}"#;
    start(&f.context(), &claude(), Flow::Browser).await.unwrap();
    f.finish("Succeeded", Some(verified));
    assert_eq!(
        status(&f.context(), &claude()).await.unwrap()["state"],
        "ready"
    );
    let updated = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    assert_eq!(updated.model_policy, Some(policy));
}

/// Renewing a legacy `at-` Codex account via unified browser sign-in preserves
/// `model_policy` and clears `codex_worker` + legacy `token` so `Store::parse`
/// accepts the upgraded broker-grant entry.
#[tokio::test]
async fn unified_codex_renew_preserves_model_policy_and_clears_legacy_worker() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let mut f = fixture(Status::Ready).await;
    let codex_id = format!("wa_{}", "m".repeat(26));
    let codex_key = claude_key(&codex_id).unwrap();
    let legacy_token = AccountToken::new(format!("at-{}", "9".repeat(24)));
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let mut accounts = store.accounts.clone();
    accounts.push(Stored {
        id: codex_id.clone(),
        provider: Provider::Codex.as_str().into(),
        alias: "Codex".into(),
        org: None,
        status: Status::Ready,
        created_at: 2,
        gemini_login: None,
        grok_login: None,
        codex_worker: Some(crate::work_accounts::CodexWorker::Active(
            legacy_token.clone(),
        )),
        codex_grant: None,
        token: Some(legacy_token),
        token_expires_at: None,
        max_data_tier: None,
    });
    let policy = crate::model_policy::ModelPolicy::defaults();
    Store::write_with_policy(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        accounts,
        store.pool,
        Some(policy.clone()),
    )
    .await
    .unwrap();
    f.codex_broker = Some(
        WorkAccountCodexBroker::new(
            f.client.clone(),
            crate::codex_login::OAuth::local("http://127.0.0.1:1/oauth/token").unwrap(),
            [NS.to_owned()],
            "https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token".into(),
            "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----\n".into(),
        )
        .unwrap(),
    );

    start(&f.context(), &codex_id, Flow::Browser).await.unwrap();
    {
        let mut st = f.state.lock().unwrap();
        let pod = st.bare_pods.get_mut(&signin_pod(codex_key)).unwrap();
        pod["status"] = json!({"phase": "Running", "podIP": "10.0.0.11"});
    }
    let jwt = |claims: Value| format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
    f.link.set_claim(ClaimedCredential::Codex {
        tokens: crate::codex_login::Tokens {
            id_token: jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-m"}})),
            access_token: jwt(json!({"exp": 1_900_000_000i64})),
            refresh_token: "rt-migrated".into(),
            account_id: "acct-m".into(),
        },
        email: Some("migrated@voltage.cloud".into()),
    });
    let reply = status(&f.context(), &codex_id).await.unwrap();
    assert_eq!(reply["state"], "ready");

    let updated = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    assert_eq!(updated.model_policy, Some(policy));
    let saved = updated.get(&codex_id).unwrap();
    assert_eq!(saved.status, Status::Ready);
    assert!(saved.codex_worker.is_none());
    assert!(saved.token.is_none());
    assert!(saved.codex_grant().is_some());
}

#[tokio::test]
async fn signin_spec_never_inherits_user_namespace_seccomp_or_shm_options() {
    let mut f = fixture(Status::Pending).await;
    let mut ctx_defaults = defaults();
    ctx_defaults.insert(
        "pod_options".into(),
        json!({
            "priority_class_name": "agent-session",
            "node_selector": {"pool": "agents"},
            "host_users": false,
            "seccomp_localhost_profile": "buzz-worker-bwrap.json",
            "proc_mount": "Unmasked",
            "shm_size_limit": "512Mi",
        }),
    );
    f.defaults = ctx_defaults;
    for flow in [Flow::Terminal, Flow::Browser] {
        let pod = signin_spec(
            &f.context(),
            &runner(),
            KEY,
            "claude",
            "00".repeat(32).as_str(),
            flow,
            "nonce",
        )
        .expect("signin_spec");
        let spec = pod.spec.expect("pod spec");
        assert_eq!(spec.host_users, None);
        assert_eq!(
            spec.security_context
                .as_ref()
                .and_then(|sc| sc.seccomp_profile.as_ref())
                .map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );
        let csc = spec.containers[0]
            .security_context
            .as_ref()
            .expect("container sc");
        assert_eq!(csc.seccomp_profile, None);
        assert_eq!(csc.proc_mount, None);
        assert!(spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .all(|v| v.name != "dshm"));
    }
}

#[tokio::test]
async fn grok_signin_progress_claim_and_mark_cleanup_track_grok_account_label() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let f = fixture(Status::Pending).await;
    let grok_key = "g".repeat(26);
    let grok_id = format!("wa_{grok_key}");
    let store = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let mut accounts = store.accounts.clone();
    accounts.push(Stored {
        id: grok_id.clone(),
        provider: Provider::Grok.as_str().into(),
        alias: "Grok".into(),
        org: None,
        status: Status::Pending,
        created_at: 2,
        gemini_login: None,
        grok_login: None,
        codex_worker: None,
        codex_grant: None,
        token: None,
        token_expires_at: None,
        max_data_tier: None,
    });
    Store::write(
        f.client.clone(),
        NS,
        owner().public_key(),
        &store.revision,
        accounts,
        store.pool,
    )
    .await
    .unwrap();

    // progress_reply_for validates xAI device-auth URL + user_code and rejects non-device grok.com URLs.
    let ok_progress = Progress {
        state: SigninState::WaitingForBrowser,
        url: Some("https://accounts.x.ai/oauth2/device?user_code=WQZ8-GWWQ".into()),
        needs_code: false,
        user_code: Some("WQZ8-GWWQ".into()),
    };
    let reply = progress_reply_for("grok", &grok_id, "pod-grok-1", ok_progress);
    assert_eq!(reply["state"], "waiting_for_browser");
    assert_eq!(
        reply["url"],
        "https://accounts.x.ai/oauth2/device?user_code=WQZ8-GWWQ"
    );
    assert_eq!(reply["user_code"], "WQZ8-GWWQ");
    assert_eq!(reply["needs_code"], false);

    let bad_progress = Progress {
        state: SigninState::WaitingForBrowser,
        url: Some("https://grok.com/supergrok".into()),
        needs_code: false,
        user_code: Some("WQZ8-GWWQ".into()),
    };
    let bad_reply = progress_reply_for("grok", &grok_id, "pod-grok-1", bad_progress);
    assert!(bad_reply.get("url").is_none());

    // claim_and_persist stores GrokLogin and marks the account Ready.
    let login_b64 = STANDARD.encode(
        json!({"https://auth.x.ai::u": {"key": "xai-claimed-token", "email": "dev@voltage.cloud"}})
            .to_string(),
    );
    *f.link.claimed.lock().unwrap() = Some(ClaimedCredential::Grok {
        login: login_b64.clone(),
        email: Some("dev@voltage.cloud".into()),
    });
    claim_and_persist(
        &f.context(),
        &grok_id,
        &grok_key,
        "grok",
        "pod-grok-1",
        SocketAddr::from(([127, 0, 0, 1], 19999)),
        "tok",
    )
    .await
    .unwrap();
    let updated = Store::load(f.client.clone(), NS, owner().public_key())
        .await
        .unwrap();
    let saved = updated.get(&grok_id).unwrap();
    assert_eq!(saved.status, Status::Ready);
    assert_eq!(saved.alias, "dev@voltage.cloud");
    assert_eq!(saved.grok_login.as_ref().unwrap().value(), login_b64);

    // mark_cleanup reports cleanup_pending=true when a revoked Grok Pod still holds GROK_ACCOUNT_LABEL.
    let pods: Api<Pod> = Api::namespaced(f.client.clone(), NS);
    let pod: Pod = serde_json::from_value(json!({
        "metadata": {
            "name": "grok-leftover",
            "labels": {
                buzz_backend_kubernetes::GROK_ACCOUNT_LABEL: grok_key,
            }
        }
    }))
    .unwrap();
    pods.create(&PostParams::default(), &pod).await.unwrap();
    let mut public = json!({
        "accounts": [{
            "id": grok_id,
            "provider": "grok",
            "alias": "dev@voltage.cloud",
            "org": null,
            "status": "revoked",
        }]
    });
    mark_cleanup(&f.client, NS, &mut public).await;
    assert_eq!(
        public["accounts"][0]["cleanup_pending"], true,
        "mark_cleanup must detect live GROK_ACCOUNT_LABEL pods"
    );
}
