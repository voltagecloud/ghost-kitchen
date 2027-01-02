//! The owner's enrolled hosted gateway acting in the owner's name (dev01,
//! 2026-12-12: "most, keep destructive local"). The manager finds the owner
//! from enrollment, never from the request: the hosted daemon's key is the
//! `BUZZ_PRIVATE_KEY` of exactly one developer's daemon Secret.
use super::*;
use crate::gateway_delegation::{Delegations, Unknown};
use crate::work_accounts::{Store, Stored};
use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::work_accounts::{Pool, Status};
use std::sync::{Arc, Mutex};

const CLAUDE: &str = "wa_cccccccccccccccccccccccccc";
const RELAY: &str = "wss://relay.example.invalid";

/// The owner's delegation to the gateway, as the relay would report it.
/// Records the relay each read was asked for.
#[derive(Clone)]
struct FakeDelegations(Arc<Mutex<Result<bool, Unknown>>>, Arc<Mutex<Vec<String>>>);

impl Delegations for FakeDelegations {
    fn live<'a>(
        &'a self,
        _: &'a kube::Client,
        _: &'a str,
        relay: &'a str,
        _: PublicKey,
        _: PublicKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, Unknown>> + Send + 'a>>
    {
        self.1.lock().unwrap().push(relay.to_owned());
        let answer = *self.0.lock().unwrap();
        Box::pin(async move { answer })
    }
}

/// A delegation that is live on one relay only.
struct LiveOn(String);

impl Delegations for LiveOn {
    fn live<'a>(
        &'a self,
        _: &'a kube::Client,
        _: &'a str,
        relay: &'a str,
        _: PublicKey,
        _: PublicKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, Unknown>> + Send + 'a>>
    {
        let live =
            crate::mobile_launch::relay_endpoint(relay).ok().as_deref() == Some(self.0.as_str());
        Box::pin(async move { Ok(live) })
    }
}

struct Hosted {
    manager: Manager,
    /// The relays the delegation reads were asked for.
    relays: Arc<Mutex<Vec<String>>>,
    /// What the delegation read answers: live, revoked, or unreadable.
    delegation: Arc<Mutex<Result<bool, Unknown>>>,
    cluster: sandbox_fake::Shared,
    /// Developer `dev`'s hosted gateway, which acts for `owner()`.
    gateway: Keys,
    /// Developer `another-dev`'s hosted gateway, which acts for `stranger()`.
    other_gateway: Keys,
    written: crate::enroll::tests::Written,
}

fn daemon_key(cluster: &sandbox_fake::Shared, developer: &str) -> Keys {
    use base64::Engine;
    let encoded = cluster.lock().unwrap().secrets[&format!("paseo-daemon-{developer}")]["data"]
        ["BUZZ_PRIVATE_KEY"]
        .as_str()
        .unwrap()
        .to_owned();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    Keys::parse(std::str::from_utf8(&raw).unwrap()).unwrap()
}

/// Both developers enrolled with a hosted daemon, routing on, `owner()`'s
/// profile stored, one ready Claude account, and `agent()` registered.
async fn hosted() -> Hosted {
    let cluster = sandbox_fake::Shared::default();
    let mut manager = super::manager();
    manager.client = sandbox_fake::client(&cluster);
    manager.config.routing = crate::routing::Policy::on();
    let secrets = crate::enroll::tests::daemon_secrets(&cluster);
    for (id, key) in [("dev", owner()), ("another-dev", stranger())] {
        let developer = manager.config.developer(&key.public_key()).unwrap().clone();
        secrets.reserve_gateway(&developer, None).await.unwrap();
        secrets
            .write(
                &developer,
                &crate::profile::tests::valid(id, &key.public_key().to_hex()),
            )
            .await
            .unwrap();
    }
    let developer = manager
        .config
        .developer(&owner().public_key())
        .unwrap()
        .clone();
    let written = crate::enroll::tests::Written::default();
    written.lock().unwrap().push((
        developer.profile_secret_arn.clone(),
        developer.region.clone(),
        crate::profile::tests::valid("dev", &owner().public_key().to_hex()).to_string(),
    ));
    manager.enrollment = crate::enroll::tests::offline(written.clone()).with_paseo(secrets);
    manager.refresh_gateways().await.unwrap();
    let delegation = Arc::new(Mutex::new(Ok(true)));
    let relays = Arc::new(Mutex::new(Vec::new()));
    manager.delegations = Box::new(FakeDelegations(delegation.clone(), relays.clone()));
    Store::write(
        manager.client.clone(),
        NAMESPACE,
        owner().public_key(),
        "",
        vec![Stored {
            id: CLAUDE.into(),
            provider: "claude".into(),
            alias: "claude-a".into(),
            org: None,
            status: Status::Ready,
            created_at: 1,
            gemini_login: None,
            grok_login: None,
            codex_worker: None,
            codex_grant: None,
            token: None,
            token_expires_at: None,
            max_data_tier: None,
        }],
        Pool::default(),
    )
    .await
    .unwrap();
    crate::mobile_launch::Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url": RELAY, "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &agent(), ""),
            "launch": {"command": "claude-agent-acp", "args": [], "env": {},
                "policy_env": {"BUZZ_ACP_SESSION_POLICY": "thread"},
                "owner_pubkey": owner().public_key().to_hex()}}),
    )
    .unwrap()
    .save(manager.client.clone(), NAMESPACE)
    .await
    .unwrap();
    Hosted {
        relays,
        delegation,
        gateway: daemon_key(&cluster, "dev"),
        other_gateway: daemon_key(&cluster, "another-dev"),
        manager,
        cluster,
        written,
    }
}

impl Hosted {
    /// Sign `payload` as `signer`, with no attestation, and run it to its
    /// final response.
    async fn send(&self, signer: &Keys, op: Op, payload: Value) -> Value {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sent = Sent {
            signer: signer.clone(),
            op,
            request_id: format!("gateway-{n}"),
            payload,
            auth: None,
            created_at: now(),
        };
        match self.manager.admit(&sent.event(), now()) {
            Admission::Start { job, .. } => job.work.run(&self.manager).await,
            Admission::Done { response, .. } => response,
            other => panic!("unexpected admission {}", outcome(&other)),
        }
    }

    async fn store(&self, owner: &Keys, namespace: &str) -> Store {
        Store::load(self.manager.client.clone(), namespace, owner.public_key())
            .await
            .unwrap()
    }

    fn registration_revision(&self) -> String {
        let name = crate::mobile_launch::Registration::name(
            owner().public_key(),
            agent().public_key(),
            RELAY,
        );
        self.cluster.lock().unwrap().secrets[&name]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

/// Each read the gateway may send answers exactly as the owner's own
/// request does: `workaccounts` list, read and the three sign-in actions,
/// and `profile`.
/// Mutation: make `gateway_may` refuse any of these → that case is refused.
#[tokio::test]
async fn a_hosted_gateway_reads_as_its_owner() {
    let hosted = hosted().await;
    let agent = agent().public_key();
    for (op, payload) in [
        (Op::WorkAccounts, json!({"action": "list"})),
        (Op::WorkAccounts, json!({"action": "list", "relay": RELAY})),
        (
            Op::WorkAccounts,
            json!({"action": "read", "agent": agent, "relay": RELAY}),
        ),
        (
            Op::WorkAccounts,
            json!({"action": "signin_status", "account": CLAUDE}),
        ),
        (
            Op::WorkAccounts,
            json!({"action": "signin", "account": CLAUDE}),
        ),
        (
            Op::WorkAccounts,
            json!({"action": "signin_cancel", "account": CLAUDE}),
        ),
        (Op::Profile, json!({})),
    ] {
        let mut owners = hosted.send(&owner(), op, payload.clone()).await;
        let gateways = hosted.send(&hosted.gateway, op, payload.clone()).await;
        if op == Op::Profile {
            // The owner's profile carries the daemon's pairing; a gateway's
            // never does.
            assert!(owners.get("paseo").is_some(), "{owners}");
            assert!(gateways.get("paseo").is_none(), "{gateways}");
            owners.as_object_mut().unwrap().remove("paseo");
        }
        assert_eq!(gateways, owners, "{op:?} {payload}");
        assert_ne!(gateways["code"], "signer_mismatch", "{payload}");
        assert_ne!(gateways["code"], "unauthorized_owner", "{payload}");
    }
    let read = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "read", "agent": agent, "relay": RELAY}),
        )
        .await;
    assert_eq!(read["ok"], true, "{read}");
    let list = hosted
        .send(&hosted.gateway, Op::WorkAccounts, json!({"action": "list"}))
        .await;
    assert_eq!(list["ok"], true, "{list}");
    assert_eq!(list["accounts"][0]["id"], CLAUDE);
}

/// Each edit the gateway may send changes the owner's state: connect,
/// rename, assign, and `enroll` of the default credentials.
/// Mutation: make `gateway_may` refuse any of these → that case is refused.
#[tokio::test]
async fn a_hosted_gateway_edits_as_its_owner() {
    let hosted = hosted().await;
    let revision = hosted.store(&owner(), NAMESPACE).await.revision;
    let connected = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "connect", "revision": revision, "provider": "claude", "alias": "claude-b"}),
        )
        .await;
    assert_eq!(connected["ok"], true, "{connected}");
    let store = hosted.store(&owner(), NAMESPACE).await;
    assert_eq!(store.accounts.len(), 2);

    let renamed = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "rename", "revision": store.revision, "account": CLAUDE, "alias": "claude-main"}),
        )
        .await;
    assert_eq!(renamed["ok"], true, "{renamed}");
    assert_eq!(
        hosted
            .store(&owner(), NAMESPACE)
            .await
            .get(CLAUDE)
            .unwrap()
            .alias,
        "claude-main"
    );

    let assigned = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "assign", "agent": agent().public_key(), "relay": RELAY,
                "revision": hosted.registration_revision(),
                "routes": [{"provider": "claude", "account": CLAUDE}]}),
        )
        .await;
    assert_eq!(assigned["ok"], true, "{assigned}");
    assert_eq!(assigned["routes"][0]["account"], CLAUDE, "{assigned}");

    let store = hosted.store(&owner(), NAMESPACE).await;
    let pooled = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "pool", "revision": store.revision, "tiers": [[CLAUDE]]}),
        )
        .await;
    assert_eq!(pooled["ok"], true, "{pooled}");
    assert_eq!(pooled["pool"]["tiers"], json!([[CLAUDE]]), "{pooled}");

    let policy = crate::model_policy::ModelPolicy::defaults();
    let policy_reply = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "set_model_policy", "revision": pooled["revision"], "policy": policy}),
        )
        .await;
    assert_eq!(policy_reply["ok"], true, "{policy_reply}");
    assert_eq!(
        policy_reply["model_policy"]["default_level"], "standard",
        "{policy_reply}"
    );

    let level_reply = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "set_level", "agent": agent().public_key(), "relay": RELAY,
                "revision": hosted.registration_revision(), "level": "deep"}),
        )
        .await;
    assert_eq!(level_reply["ok"], true, "{level_reply}");
    assert_eq!(level_reply["level"], "deep", "{level_reply}");

    let enrolled = hosted
        .send(
            &hosted.gateway,
            Op::Enroll,
            json!({"profile": {"version": 1, "developer": "dev",
                "owner_pubkey": owner().public_key().to_hex(),
                "models": {"claude_oauth_token": "sk-ant-oat01-fixtureGatewayToken"}}}),
        )
        .await;
    // Replacing credentials stays owner-key only until dev01 decides its
    // hosted write boundary: the profile holds GitHub, SSH signing, model
    // and vault credentials.
    assert_eq!(enrolled["code"], "signer_mismatch", "{enrolled}");
    let written = hosted.written.lock().unwrap();
    assert_eq!(written.len(), 1, "a gateway enroll wrote a profile");
    assert!(!written
        .iter()
        .any(|(_, _, text)| text.contains("sk-ant-oat01-fixtureGatewayToken")));
}

/// The owner's daemon Secret's hosted work accounts, parsed.
fn delivered(cluster: &sandbox_fake::Shared) -> Option<Value> {
    use base64::Engine;
    let encoded = cluster.lock().unwrap().secrets["paseo-daemon-dev"]["data"]
        [crate::paseo::WORK_ACCOUNTS_KEY]
        .as_str()?
        .to_owned();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    Some(serde_json::from_slice(&raw).unwrap())
}

/// Hosted Ghost Kitchen Setup stores a subscription token as the gateway, and the
/// owner's daemon Secret receives it. A saved token whose delivery fails is
/// `work_account_delivery_failed`, never a success; repeating the request
/// at the revision it read delivers it. Revoking removes it.
/// Mutation: skip `work_accounts_changed` after a store edit, or ignore its
/// failure → the daemon keeps the old token or the failure reads as success.
#[tokio::test]
async fn a_gateway_token_reaches_the_daemon_and_a_failed_delivery_is_retried() {
    const FIRST: &str = "sk-ant-oat01-fixtureGatewayFirst";
    const SECOND: &str = "sk-ant-oat01-fixtureGatewaySecond";
    let hosted = hosted().await;
    assert!(delivered(&hosted.cluster).is_none());
    let set = |revision: &Value, token: &str| json!({"action": "set_token", "revision": revision, "account": CLAUDE, "token": token});
    let revision = json!(hosted.store(&owner(), NAMESPACE).await.revision);
    let first = hosted
        .send(&hosted.gateway, Op::WorkAccounts, set(&revision, FIRST))
        .await;
    assert_eq!(first["accounts"][0]["token"], true, "{first}");
    assert!(!first.to_string().contains(FIRST));
    assert_eq!(
        delivered(&hosted.cluster).unwrap(),
        json!({"version": 1, "accounts": [{"id": CLAUDE, "provider": "claude",
            "alias": "claude-a", "token": FIRST}]})
    );

    // The store write commits; the daemon read after it fails.
    let revision = first["revision"].clone();
    hosted.cluster.lock().unwrap().before_secret_update =
        Some(Box::new(|state| state.fail_secret_reads = 1));
    let failed = hosted
        .send(&hosted.gateway, Op::WorkAccounts, set(&revision, SECOND))
        .await;
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["code"], "work_account_delivery_failed", "{failed}");
    assert!(!failed.to_string().contains(SECOND));
    let store = hosted.store(&owner(), NAMESPACE).await;
    assert_eq!(
        store.get(CLAUDE).unwrap().token.as_ref().unwrap().value(),
        SECOND
    );
    assert_eq!(
        delivered(&hosted.cluster).unwrap()["accounts"][0]["token"],
        FIRST
    );
    let retried = hosted
        .send(&hosted.gateway, Op::WorkAccounts, set(&revision, SECOND))
        .await;
    assert_eq!(retried["ok"], true, "{retried}");
    assert_eq!(retried["revision"], json!(store.revision));
    assert_eq!(
        delivered(&hosted.cluster).unwrap()["accounts"][0]["token"],
        SECOND
    );

    let revoked = hosted
        .send(
            &owner(),
            Op::WorkAccounts,
            json!({"action": "revoke", "revision": store.revision, "account": CLAUDE}),
        )
        .await;
    assert_eq!(revoked["ok"], true, "{revoked}");
    assert!(delivered(&hosted.cluster).is_none());
}

/// Review B1 (#476): a daemon Secret that keeps failing delivery never
/// blocks a revoke's cleanup. The revoke is saved, the Claude account's
/// volume is deleted, and only then is the failed delivery reported.
/// Mutation: run `work_accounts_changed` before the revoke cleanup in
/// `Work::Accounts` → the volume survives.
#[tokio::test]
async fn a_failing_delivery_never_blocks_a_revokes_cleanup() {
    let mut hosted = hosted().await;
    hosted.manager.config.routing.claude = Some(super::claude::runner());
    // The sign-in runner uses the manager's agent image.
    hosted.manager.defaults = std::sync::Arc::new(
        json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
        "service_account": "agent-workspace"})
        .as_object()
        .unwrap()
        .clone(),
    );
    let signin = hosted
        .send(
            &owner(),
            Op::WorkAccounts,
            json!({"action": "signin", "account": CLAUDE}),
        )
        .await;
    assert_eq!(signin["ok"], true, "{signin}");
    let volume = format!(
        "claude-account-{}",
        crate::routing::claude_key(CLAUDE).unwrap()
    );
    assert!(hosted.cluster.lock().unwrap().claims.contains_key(&volume));
    let revision = hosted.store(&owner(), NAMESPACE).await.revision;
    let token = hosted
        .send(
            &owner(),
            Op::WorkAccounts,
            json!({"action": "set_token", "revision": revision, "account": CLAUDE,
                "token": "sk-ant-oat01-fixtureRevokeCleanup"}),
        )
        .await;
    assert_eq!(token["ok"], true, "{token}");
    // A daemon Secret without its pairing fails every delivery.
    hosted
        .cluster
        .lock()
        .unwrap()
        .secrets
        .get_mut("paseo-daemon-dev")
        .and_then(|secret| secret["data"].as_object_mut())
        .unwrap()
        .remove("PASEO_PASSWORD");
    let revoked = hosted
        .send(
            &owner(),
            Op::WorkAccounts,
            json!({"action": "revoke", "revision": token["revision"], "account": CLAUDE}),
        )
        .await;
    assert_eq!(revoked["code"], "work_account_delivery_failed", "{revoked}");
    let store = hosted.store(&owner(), NAMESPACE).await;
    assert_eq!(store.get(CLAUDE).unwrap().status, Status::Revoked);
    assert!(
        !hosted.cluster.lock().unwrap().claims.contains_key(&volume),
        "a failing delivery blocked the revoke's volume cleanup"
    );
}

/// A saved token whose delivery failed reaches the daemon with no client
/// retry: the manager's delivery pass runs at start and on its interval.
/// One developer's failed refresh is logged and skipped; the others are
/// still delivered.
/// Mutation: drop the pass from `deliver_work_accounts`, or stop at the
/// first failure in `reconcile_work_accounts` → the daemon keeps the old
/// token.
#[tokio::test]
async fn the_delivery_pass_repairs_a_failed_delivery_without_a_retry() {
    const TOKEN: &str = "sk-ant-oat01-fixtureRepairedByThePass";
    let hosted = hosted().await;
    let revision = hosted.store(&owner(), NAMESPACE).await.revision;
    hosted.cluster.lock().unwrap().before_secret_update =
        Some(Box::new(|state| state.fail_secret_reads = 1));
    let failed = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "set_token", "revision": revision, "account": CLAUDE, "token": TOKEN}),
        )
        .await;
    assert_eq!(failed["code"], "work_account_delivery_failed", "{failed}");
    assert!(delivered(&hosted.cluster).is_none());

    // A failing developer first does not stop the pass.
    let developer = |key: &Keys| {
        hosted
            .manager
            .config
            .developer(&key.public_key())
            .unwrap()
            .clone()
    };
    hosted.cluster.lock().unwrap().fail_secret_reads = 1;
    let failures = hosted
        .manager
        .enrollment
        .reconcile_work_accounts([developer(&stranger()), developer(&owner())])
        .await;
    assert_eq!(failures, 1);
    assert_eq!(
        delivered(&hosted.cluster).unwrap()["accounts"][0]["token"],
        TOKEN
    );

    // The running manager's loop delivers on its first pass.
    let revision = hosted.store(&owner(), NAMESPACE).await.revision;
    let mut store = hosted.store(&owner(), NAMESPACE).await;
    store.accounts[0].token = None;
    Store::write(
        hosted.manager.client.clone(),
        NAMESPACE,
        owner().public_key(),
        &revision,
        store.accounts,
        Pool::default(),
    )
    .await
    .unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let watch = async {
        for _ in 0..200 {
            if delivered(&hosted.cluster).is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        stop.cancel();
    };
    tokio::join!(hosted.manager.deliver_work_accounts(stop.clone()), watch);
    assert!(
        delivered(&hosted.cluster).is_none(),
        "the pass left a cleared token"
    );
}

/// A sign-in that finds its account ready refreshes the daemon too: a
/// finished sign-in can rename the account it marks ready.
/// Mutation: skip `work_accounts_changed` after a ready sign-in → the
/// daemon keeps the old account list.
#[tokio::test]
async fn a_ready_signin_refreshes_the_daemon() {
    const TOKEN: &str = "sk-ant-oat01-fixtureSigninRefresh";
    let hosted = hosted().await;
    let store = hosted.store(&owner(), NAMESPACE).await;
    let mut accounts = store.accounts.clone();
    accounts[0].alias = "ada@example.com".into();
    accounts[0].token = Some(serde_json::from_value(json!(TOKEN)).unwrap());
    Store::write(
        hosted.manager.client.clone(),
        NAMESPACE,
        owner().public_key(),
        &store.revision,
        accounts,
        Pool::default(),
    )
    .await
    .unwrap();
    assert!(delivered(&hosted.cluster).is_none());
    let reply = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({"action": "signin_status", "account": CLAUDE}),
        )
        .await;
    assert_eq!(reply["state"], "ready", "{reply}");
    assert_eq!(
        delivered(&hosted.cluster).unwrap()["accounts"][0]["alias"],
        "ada@example.com"
    );
}

/// Revoke, `agentconfig`, `enroll` (worker profile) and `enroll_gemini` stay
/// owner-key only. Each is refused before anything changes.
/// Mutation: allow any of them in `gateway_may` (or allow every
/// `workaccounts` request) → that case runs.
#[tokio::test]
async fn a_hosted_gateway_is_refused_the_owner_key_only_ops() {
    use base64::Engine;
    let hosted = hosted().await;
    let store = hosted.store(&owner(), NAMESPACE).await;
    let agent = agent().public_key();
    for (op, payload) in [
        (
            Op::WorkAccounts,
            json!({"action": "revoke", "revision": store.revision, "account": CLAUDE}),
        ),
        (
            Op::AgentConfig,
            json!({"action": "read", "agent": agent, "relay": RELAY}),
        ),
        (
            Op::Enroll,
            json!({"profile": {"version": 1, "developer": "dev",
                "owner_pubkey": owner().public_key().to_hex()},
                "paseo": {"github_read_token": "github_pat_fixtureReadToken"}}),
        ),
        (
            Op::Enroll,
            json!({"profile": {"version": 1, "developer": "dev",
                "owner_pubkey": owner().public_key().to_hex(),
                "github": {"token": "github_pat_fixtureGatewayToken"}}}),
        ),
        (Op::AgentConfig, json!({"action": "list", "relay": RELAY})),
        (
            Op::WorkAccounts,
            json!({"action": "enroll_gemini", "revision": store.revision, "account": CLAUDE,
                "login": base64::engine::general_purpose::STANDARD.encode(
                    json!({"auth_method": "consumer", "id_token_email": "a@voltage.cloud",
                        "token": {"refresh_token": "synthetic"}}).to_string())}),
        ),
    ] {
        let response = hosted.send(&hosted.gateway, op, payload.clone()).await;
        assert_eq!(response["code"], "signer_mismatch", "{op:?} {payload}");
    }
    let after = hosted.store(&owner(), NAMESPACE).await;
    assert_eq!(after.get(CLAUDE).unwrap().status, Status::Ready);
    assert_eq!(after.revision, store.revision);
    assert_eq!(hosted.written.lock().unwrap().len(), 1, "nothing enrolled");
    // The owner key itself may still revoke.
    let revoked = hosted
        .send(
            &owner(),
            Op::WorkAccounts,
            json!({"action": "revoke", "revision": store.revision, "account": CLAUDE}),
        )
        .await;
    assert_eq!(revoked["ok"], true, "{revoked}");
}

struct FakeGitHubVerifier(Arc<Mutex<Result<String, &'static str>>>);

impl crate::enroll::GitHubVerifier for FakeGitHubVerifier {
    fn login<'a>(
        &'a self,
        _token: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, &'static str>> + Send + 'a>,
    > {
        let answer = self.0.lock().unwrap().clone();
        Box::pin(async move { answer })
    }
}

fn daemon_secret_key(cluster: &sandbox_fake::Shared, developer: &str, key: &str) -> Option<String> {
    use base64::Engine;
    let encoded = cluster.lock().unwrap().secrets[&format!("paseo-daemon-{developer}")]["data"]
        .get(key)?
        .as_str()?
        .to_owned();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    Some(String::from_utf8(raw).unwrap())
}

/// Gateway-allowed `set_credentials` updates ONLY the hosted Paseo daemon's
/// `buzz-paseo` Secret (`github_read_token`, `via_profile`, `op_token`) without
/// ever writing the owner-signed worker profile, and verifies `github_read_token`
/// against the developer's enrolled GitHub login (failing closed on mismatch or
/// GitHub API error).
#[tokio::test]
async fn a_hosted_gateway_updates_only_daemon_credentials_and_verifies_github_login() {
    let mut hosted = hosted().await;
    let verifier_answer = Arc::new(Mutex::new(Ok::<String, &'static str>("ada-l".into())));
    hosted.manager.enrollment = hosted
        .manager
        .enrollment
        .with_github_verifier(Arc::new(FakeGitHubVerifier(verifier_answer.clone())));

    let before_writes = hosted.written.lock().unwrap().len();
    let before_gateway_key = daemon_secret_key(&hosted.cluster, "dev", "BUZZ_PRIVATE_KEY");

    // 1. Matching GitHub login saves github_read_token in buzz-paseo Secret only.
    let saved = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {"github_read_token": "github_pat_fixtureMatchedToken"}
            }),
        )
        .await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        saved["credential_presence"],
        json!({"github_read_token": true, "via_profile": false, "op_token": false})
    );
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", crate::paseo::GIT_READ_TOKEN_KEY).as_deref(),
        Some("github_pat_fixtureMatchedToken")
    );
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", "BUZZ_PRIVATE_KEY"),
        before_gateway_key
    );
    assert_eq!(
        hosted.written.lock().unwrap().len(),
        before_writes,
        "set_credentials must never write the owner-signed worker profile"
    );

    // 2. Mismatched GitHub login fails closed and leaves Secret unchanged.
    *verifier_answer.lock().unwrap() = Ok("someone-else".into());
    let mismatched = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {"github_read_token": "github_pat_fixtureWrongUser"}
            }),
        )
        .await;
    assert_eq!(mismatched["ok"], false, "{mismatched}");
    assert_eq!(mismatched["code"], "github_login_mismatch", "{mismatched}");
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", crate::paseo::GIT_READ_TOKEN_KEY).as_deref(),
        Some("github_pat_fixtureMatchedToken")
    );

    // 3. GitHub API failure fails closed and leaves Secret unchanged.
    *verifier_answer.lock().unwrap() =
        Err("could not reach GitHub to check the profile's token; retry");
    let failed = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {"github_read_token": "github_pat_fixtureApiDown"}
            }),
        )
        .await;
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["code"], "github_login_mismatch", "{failed}");
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", crate::paseo::GIT_READ_TOKEN_KEY).as_deref(),
        Some("github_pat_fixtureMatchedToken")
    );

    // 4. Setting via pair and clearing github_read_token succeeds without GitHub check.
    let via = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {
                    "github_read_token": null,
                    "via_profile": "[providers]\n[services]\n",
                    "op_token": "ops_fixtureDaemonToken"
                }
            }),
        )
        .await;
    assert_eq!(via["ok"], true, "{via}");
    assert_eq!(
        via["credential_presence"],
        json!({"github_read_token": false, "via_profile": true, "op_token": true})
    );
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", crate::paseo::GIT_READ_TOKEN_KEY),
        None
    );
    assert_eq!(
        daemon_secret_key(&hosted.cluster, "dev", crate::paseo::OP_TOKEN_KEY).as_deref(),
        Some("ops_fixtureDaemonToken")
    );

    // 5. Partial via pair fails closed.
    let partial = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {"via_profile": "[providers]\n"}
            }),
        )
        .await;
    assert_eq!(partial["ok"], false, "{partial}");
    assert_eq!(partial["code"], "invalid_daemon_via_pair", "{partial}");

    // 6. Clearing via pair removes both keys.
    let cleared = hosted
        .send(
            &hosted.gateway,
            Op::WorkAccounts,
            json!({
                "action": "set_credentials",
                "credentials": {"via_profile": null, "op_token": null}
            }),
        )
        .await;
    assert_eq!(cleared["ok"], true, "{cleared}");
    assert_eq!(
        cleared["credential_presence"],
        json!({"github_read_token": false, "via_profile": false, "op_token": false})
    );
    assert_eq!(
        hosted.written.lock().unwrap().len(),
        before_writes,
        "set_credentials must never write the owner-signed worker profile"
    );
}

/// Only a key that enrollment binds to exactly one owner acts, and only for
/// that owner: a key enrolled for no owner, an agent key carrying the
/// owner's attestation, and a key bound to two owners are refused. Another
/// developer's gateway reaches only its own owner's accounts.
/// Mutation: take the owner from anywhere but enrollment, or accept the
/// first of two bindings → a case acts for the wrong owner.
#[tokio::test]
async fn only_a_gateway_enrolled_for_one_owner_acts_and_only_for_that_owner() {
    let hosted = hosted().await;
    let list = json!({"action": "list"});
    let unenrolled = keys("77");
    let response = hosted
        .send(&unenrolled, Op::WorkAccounts, list.clone())
        .await;
    assert_eq!(response["code"], "unauthorized_owner", "{response}");
    let response = hosted.send(&unenrolled, Op::Profile, json!({})).await;
    assert_eq!(response["code"], "unauthorized_owner", "{response}");

    // An agent attested by the owner is not the owner's gateway.
    let attested = Sent {
        signer: agent(),
        op: Op::WorkAccounts,
        request_id: "attested".into(),
        payload: list.clone(),
        auth: Some(tag(&owner(), &agent(), "")),
        created_at: now(),
    };
    assert_eq!(admit(&hosted.manager, &attested), "signer_mismatch");

    // Another developer's gateway lists and edits only its own owner's
    // accounts, in its own namespace.
    let theirs = hosted
        .send(&hosted.other_gateway, Op::WorkAccounts, list.clone())
        .await;
    assert_eq!(theirs["ok"], true, "{theirs}");
    assert_eq!(theirs["accounts"], json!([]), "{theirs}");
    let connected = hosted
        .send(
            &hosted.other_gateway,
            Op::WorkAccounts,
            json!({"action": "connect", "revision": "", "provider": "claude", "alias": "theirs"}),
        )
        .await;
    assert_eq!(connected["ok"], true, "{connected}");
    assert_eq!(hosted.store(&owner(), NAMESPACE).await.accounts.len(), 1);
    assert_eq!(
        hosted
            .store(&stranger(), "buzz-agent-staging-another-dev")
            .await
            .accounts
            .len(),
        1
    );

    // One key in both developers' daemon Secrets names no single owner
    // once the index is rebuilt.
    let (ours, theirs) = {
        let cluster = hosted.cluster.lock().unwrap();
        (
            cluster.secrets["paseo-daemon-dev"]["data"]["BUZZ_PRIVATE_KEY"].clone(),
            cluster.secrets["paseo-daemon-another-dev"]["data"]["BUZZ_PRIVATE_KEY"].clone(),
        )
    };
    hosted
        .cluster
        .lock()
        .unwrap()
        .secrets
        .get_mut("paseo-daemon-another-dev")
        .unwrap()["data"]["BUZZ_PRIVATE_KEY"] = ours;
    hosted.manager.refresh_gateways().await.unwrap();
    let response = hosted
        .send(&hosted.gateway, Op::WorkAccounts, list.clone())
        .await;
    assert_eq!(response["code"], "unauthorized_owner", "{response}");

    // A gateway its owner no longer holds is refused even before the index
    // is rebuilt: the job reads the owner's own daemon Secret.
    // Mutation: skip the job's `private_gateways` check → the list runs.
    {
        let mut cluster = hosted.cluster.lock().unwrap();
        cluster.secrets.get_mut("paseo-daemon-another-dev").unwrap()["data"]["BUZZ_PRIVATE_KEY"] =
            theirs.clone();
    }
    hosted.manager.refresh_gateways().await.unwrap();
    assert_eq!(
        hosted
            .send(&hosted.gateway, Op::WorkAccounts, list.clone())
            .await["ok"],
        true
    );
    hosted
        .cluster
        .lock()
        .unwrap()
        .secrets
        .get_mut("paseo-daemon-dev")
        .unwrap()["data"]["BUZZ_PRIVATE_KEY"] = theirs;
    let response = hosted
        .send(&hosted.gateway, Op::WorkAccounts, list.clone())
        .await;
    assert_eq!(response["code"], "unauthorized_owner", "{response}");
    // That job dropped the key from the index: its next request is refused
    // at admission, before it takes any shared capacity.
    // Mutation: skip `forget` → the next request is admitted again.
    let next = Sent {
        signer: hosted.gateway.clone(),
        op: Op::WorkAccounts,
        request_id: "after-rotation".into(),
        payload: list,
        auth: None,
        created_at: now(),
    };
    let before = hosted.manager.state.lock().unwrap().requests.len();
    assert_eq!(admit(&hosted.manager, &next), "unauthorized_owner");
    assert_eq!(hosted.manager.state.lock().unwrap().requests.len(), before);
}

/// The hosted gateway runs the whole browser sign-in, including the pasted
/// code: each sign-in action reaches the Claude runner's checks, never the
/// owner-key refusal.
/// Mutation: leave `SignInCode` out of `gateway_may` → `signer_mismatch`.
#[tokio::test]
async fn a_hosted_gateway_runs_the_browser_signin_and_its_code() {
    let hosted = hosted().await;
    for payload in [
        json!({"action": "signin", "account": CLAUDE, "flow": "browser"}),
        json!({"action": "signin_status", "account": CLAUDE}),
        json!({"action": "signin_code", "account": CLAUDE, "attempt": "pod-uid-1",
            "code": "fixture-code#state"}),
        json!({"action": "signin_cancel", "account": CLAUDE, "attempt": "pod-uid-1"}),
    ] {
        let response = hosted
            .send(&hosted.gateway, Op::WorkAccounts, payload.clone())
            .await;
        assert_ne!(response["code"], "signer_mismatch", "{payload} {response}");
        assert_ne!(
            response["code"], "unauthorized_owner",
            "{payload} {response}"
        );
    }
}

/// Requests from keys that are no owner and no owner's gateway are refused
/// before they take a replay entry or a request-table slot, so a flood of
/// them never makes the manager busy for an owner (Tyr's #396 review). A
/// gateway's owner-key-only request is refused the same way. Before the
/// first index rebuild a gateway is told to retry, again at no cost.
/// Mutation: admit `Work::Gateway` for an unindexed key (the old
/// decide-in-the-job path) → the table fills and the owner gets
/// `manager_busy`.
#[tokio::test]
async fn unknown_signers_never_charge_the_request_table() {
    let hosted = hosted().await;
    let flood = |n: usize, signer: &Keys, op: Op, payload: Value| Sent {
        signer: signer.clone(),
        op,
        request_id: format!("flood-{n}"),
        payload,
        auth: None,
        created_at: now(),
    };
    for n in 0..MAX_REQUESTS + 8 {
        let stranger = Keys::generate();
        let sent = flood(n, &stranger, Op::WorkAccounts, json!({"action": "list"}));
        assert_eq!(admit(&hosted.manager, &sent), "unauthorized_owner");
    }
    let revoke = json!({"action": "revoke", "revision": "1", "account": CLAUDE});
    let sent = flood(0, &hosted.gateway, Op::WorkAccounts, revoke);
    assert_eq!(admit(&hosted.manager, &sent), "signer_mismatch");
    {
        let state = hosted.manager.state.lock().unwrap();
        assert!(
            state.seen.is_empty(),
            "a refused signer took a replay entry"
        );
        assert!(
            state.requests.is_empty(),
            "a refused signer took a request slot"
        );
    }
    let owners = Sent {
        signer: owner(),
        op: Op::WorkAccounts,
        request_id: "owner-after-flood".into(),
        payload: json!({"action": "list"}),
        auth: None,
        created_at: now(),
    };
    assert!(matches!(
        hosted.manager.admit(&owners.event(), now()),
        Admission::Start { .. }
    ));

    // Before the index is first built, a gateway is asked to retry.
    let fresh = Manager::new(
        hosted.manager.keys.clone(),
        hosted.manager.config.clone(),
        hosted.manager.client.clone(),
        crate::enroll::tests::offline(crate::enroll::tests::Written::default())
            .with_paseo(crate::enroll::tests::daemon_secrets(&hosted.cluster)),
    );
    let sent = flood(
        1,
        &hosted.gateway,
        Op::WorkAccounts,
        json!({"action": "list"}),
    );
    assert_eq!(admit(&fresh, &sent), "gateway_unavailable");
    assert!(fresh.state.lock().unwrap().requests.is_empty());
    fresh.refresh_gateways().await.unwrap();
    assert!(matches!(
        fresh.admit(&sent.event(), now()),
        Admission::Start { .. }
    ));
}

/// A finished gateway request is not answered again from the record: the
/// daemon Secret may have changed since its job confirmed the binding, so a
/// repeat asks for a new request. The owner's repeat is still answered.
/// Mutation: answer a gateway's repeat from `Progress::Done` → the old
/// response is delivered.
#[tokio::test]
async fn a_gateway_repeat_is_never_answered_from_the_record() {
    let hosted = hosted().await;
    let sent = |signer: &Keys| Sent {
        signer: signer.clone(),
        op: Op::WorkAccounts,
        request_id: "repeat".into(),
        payload: json!({"action": "list"}),
        auth: None,
        created_at: now(),
    };
    for signer in [&hosted.gateway, &owner()] {
        let first = sent(signer);
        let Admission::Start { job, .. } = hosted.manager.admit(&first.event(), now()) else {
            panic!("not started");
        };
        let key = job.key.clone();
        let response = job.work.run(&hosted.manager).await;
        hosted.manager.complete(&key, response, now());
        // A new event with the same request ID and payload.
        let mut again = sent(signer);
        again.created_at = Timestamp::from(now().as_secs() + 1);
        let outcome = admit(&hosted.manager, &again);
        if *signer == hosted.gateway {
            assert_eq!(outcome, "gateway_retry");
        } else {
            assert!(outcome.starts_with("done:"), "{outcome}");
            assert!(outcome.contains("claude-a"), "{outcome}");
        }
    }
}

/// A gateway acts only while its owner delegates to it (Tyr's #404 review):
/// a revoked or expired grant is refused for good, an unreadable relay is
/// retryable, and an owner without a registered agent is told why. The
/// owner key itself never needs a delegation.
/// Mutation: skip the delegation check in `Work::Gateway` → a revoked
/// gateway still connects an account.
#[tokio::test]
async fn a_gateway_acts_only_while_its_owner_delegates_to_it() {
    let hosted = hosted().await;
    let connect =
        || json!({"action": "connect", "revision": hosted_revision(), "provider": "claude"});
    fn hosted_revision() -> &'static str {
        "5"
    }
    let store = hosted.store(&owner(), NAMESPACE).await;
    for (answer, code) in [
        (Ok(false), "unauthorized_owner"),
        (Err(Unknown::Unavailable), "gateway_unavailable"),
        (Err(Unknown::NoIdentity), "gateway_unverified"),
    ] {
        *hosted.delegation.lock().unwrap() = answer;
        let response = hosted
            .send(&hosted.gateway, Op::WorkAccounts, connect())
            .await;
        assert_eq!(response["code"], code, "{answer:?} {response}");
        let response = hosted
            .send(
                &hosted.gateway,
                Op::WorkAccounts,
                json!({"action": "signin_code", "account": CLAUDE, "attempt": "pod-uid-1",
                    "code": "fixture-code#state"}),
            )
            .await;
        assert_eq!(response["code"], code, "{answer:?} {response}");
    }
    assert_eq!(
        hosted.store(&owner(), NAMESPACE).await.revision,
        store.revision,
        "a gateway without a live delegation changed the store"
    );
    // The owner key needs no delegation.
    let owners = hosted
        .send(&owner(), Op::WorkAccounts, json!({"action": "list"}))
        .await;
    assert_eq!(owners["ok"], true, "{owners}");
    *hosted.delegation.lock().unwrap() = Ok(true);
    let response = hosted
        .send(&hosted.gateway, Op::WorkAccounts, json!({"action": "list"}))
        .await;
    assert_eq!(response["ok"], true, "{response}");
}

/// The relay read uses one of the owner's own registered agent identities;
/// an owner without one cannot be confirmed.
#[tokio::test]
async fn the_delegation_read_uses_an_owner_registration() {
    let hosted = hosted().await;
    let relay = crate::gateway_delegation::RelayDelegations;
    // `stranger()` has no registration in this namespace.
    let answer = relay
        .live(
            &hosted.manager.client,
            NAMESPACE,
            RELAY,
            stranger().public_key(),
            hosted.gateway.public_key(),
        )
        .await;
    assert_eq!(answer, Err(Unknown::NoIdentity));
}

/// One developer's unreadable daemon Secret leaves only that developer's
/// gateway unknown; the other owners' gateways keep working.
/// Mutation: fail the whole rebuild on one bad Secret → the healthy
/// gateway is refused after a rebuild on a fresh manager.
#[tokio::test]
async fn one_bad_daemon_secret_leaves_other_gateways_working() {
    let hosted = hosted().await;
    hosted
        .cluster
        .lock()
        .unwrap()
        .secrets
        .get_mut("paseo-daemon-another-dev")
        .unwrap()["metadata"]["annotations"]["buzz.voltage.cloud/paseo-state"] = json!("garbled");
    let mut fresh = Manager::new(
        hosted.manager.keys.clone(),
        hosted.manager.config.clone(),
        hosted.manager.client.clone(),
        crate::enroll::tests::offline(crate::enroll::tests::Written::default())
            .with_paseo(crate::enroll::tests::daemon_secrets(&hosted.cluster)),
    );
    fresh.delegations = Box::new(FakeDelegations(
        hosted.delegation.clone(),
        hosted.relays.clone(),
    ));
    let all: Vec<_> = fresh.config.owned_developers().collect();
    assert!(
        fresh.enrollment.shared_daemon_keys(&all).await.is_err(),
        "the garbled Secret should fail a whole-batch read"
    );
    fresh.refresh_gateways().await.unwrap();
    assert!(matches!(
        fresh.gateways.lookup(&hosted.gateway.public_key()),
        crate::gateway_index::Lookup::Owner(_)
    ));
    assert_eq!(
        fresh.gateways.lookup(&hosted.other_gateway.public_key()),
        crate::gateway_index::Lookup::Unknown
    );
}

/// The delegation is read on the manager's own relay only: the job asks
/// for it, and an owner registration for another relay is never used to
/// read it (Tyr's re-review of 0f227cd0d).
/// Mutation: take the first registration on any relay → the other relay's
/// identity is returned.
#[tokio::test]
async fn the_delegation_is_read_on_the_managers_relay() {
    let mut hosted = hosted().await;
    let response = hosted
        .send(&hosted.gateway, Op::WorkAccounts, json!({"action": "list"}))
        .await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(
        *hosted.relays.lock().unwrap(),
        vec![crate::mobile_launch::relay_endpoint(RELAY).unwrap()]
    );
    // A second agent of the owner, registered on another relay.
    let other_relay = "wss://other.example.invalid";
    let other = keys("88");
    crate::mobile_launch::Registration::new(
        owner().public_key(),
        other.public_key(),
        json!({"relay_url": other_relay, "private_key_nsec": other.secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &other, ""),
            "launch": {"command": "claude-agent-acp", "args": [], "env": {},
                "policy_env": {"BUZZ_ACP_SESSION_POLICY": "thread"},
                "owner_pubkey": owner().public_key().to_hex()}}),
    )
    .unwrap()
    .save(hosted.manager.client.clone(), NAMESPACE)
    .await
    .unwrap();
    for (relay, agent) in [
        (RELAY, agent().public_key()),
        (other_relay, other.public_key()),
    ] {
        let identity = crate::gateway_delegation::identity(
            &hosted.manager.client,
            NAMESPACE,
            relay,
            owner().public_key(),
        )
        .await
        .unwrap_or_else(|_| panic!("no identity on {relay}"));
        assert_eq!(identity.keys.public_key(), agent, "{relay}");
    }
    // A grant that is live only on another relay never authorizes the
    // gateway here; the same grant on the manager's relay does.
    for (live_on, expected) in [(other_relay, "unauthorized_owner"), (RELAY, "ok")] {
        let live_on = crate::mobile_launch::relay_endpoint(live_on).unwrap();
        hosted.manager.delegations = Box::new(LiveOn(live_on.clone()));
        let response = hosted
            .send(&hosted.gateway, Op::WorkAccounts, json!({"action": "list"}))
            .await;
        let outcome = response["code"]
            .as_str()
            .unwrap_or(if response["ok"] == true { "ok" } else { "?" });
        assert_eq!(outcome, expected, "live on {live_on}: {response}");
    }
    // No registration on a third relay: nothing to read with.
    assert!(matches!(
        crate::gateway_delegation::identity(
            &hosted.manager.client,
            NAMESPACE,
            "wss://third.example.invalid",
            owner().public_key(),
        )
        .await,
        Err(Unknown::NoIdentity)
    ));
}

#[tokio::test]
async fn hosted_gateway_can_create_and_expand_swarms_until_revoked() {
    use buzz_session_control::swarm::SWARM_TAG;
    use nostr::{EventBuilder, Kind, Tag};

    let hosted = hosted().await;
    let channel = uuid::Uuid::new_v4().to_string();
    let swarm_id = uuid::Uuid::new_v4().to_string();
    let make_trigger = |roster: &str, text: &str| {
        EventBuilder::new(Kind::Custom(9), text)
            .tag(Tag::parse(["h", &channel]).unwrap())
            .tag(Tag::public_key(agent().public_key()))
            .tag(Tag::parse([SWARM_TAG, &swarm_id, roster]).unwrap())
            .sign_with_keys(&hosted.gateway)
            .unwrap()
    };

    // Live delegated Paseo gateway creates a swarm with two duplicates of the same persona.
    let created = hosted
        .send(
            &hosted.gateway,
            Op::Swarm,
            json!({
                "action": "create",
                "swarm_id": swarm_id,
                "relay_url": RELAY,
                "channel_id": channel,
                "title": "PA gateway swarm",
                "max_concurrency": 4,
                "notify_mode": "none",
                "workers": [
                    {
                        "roster_name": "brokkr-1",
                        "agent_pubkey": agent().public_key().to_hex(),
                        "trigger": make_trigger("brokkr-1", "task 1"),
                    },
                    {
                        "roster_name": "brokkr-2",
                        "agent_pubkey": agent().public_key().to_hex(),
                        "trigger": make_trigger("brokkr-2", "task 2"),
                    }
                ]
            }),
        )
        .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["swarm"]["workers"].as_array().unwrap().len(), 2);

    // Same PA gateway dynamically appends a 3rd duplicate worker.
    let added = hosted
        .send(
            &hosted.gateway,
            Op::Swarm,
            json!({
                "action": "add_workers",
                "swarm_id": swarm_id,
                "workers": [{
                    "roster_name": "brokkr-3",
                    "agent_pubkey": agent().public_key().to_hex(),
                    "trigger": make_trigger("brokkr-3", "task 3"),
                }]
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["swarm"]["workers"].as_array().unwrap().len(), 3);

    // Revoking delegation immediately blocks further swarm operations from the gateway.
    *hosted.delegation.lock().unwrap() = Ok(false);
    let refused = hosted
        .send(
            &hosted.gateway,
            Op::Swarm,
            json!({"action": "status", "swarm_id": swarm_id}),
        )
        .await;
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["code"], "unauthorized_owner");
}
