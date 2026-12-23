//! Deny-only start profile, list writes and shared admission
//! (`voltage/paseo-public-workspaces.md`, Decision 4 step 1). Each test runs
//! a production path against the fake cluster and an in-memory relay.
use super::*;
use crate::deny_only::{self as deny, Relay, Signer};
use crate::enroll::test_store::MapStore;
use buzz_backend_kubernetes::sandbox_fake;
use buzz_sdk::sharing::deny_list;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

const CHANNEL: &str = "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10";
const DENY_SA: &str = "agent-deny-only";

fn deny_arn() -> String {
    "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/deny-only-profile-AbCdEf".into()
}
fn full_arn() -> String {
    "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
        .into()
}

/// An in-memory relay for deny-only reads and list writes. Empty, it has
/// no grant and no list, so a start is full and every sender is admitted.
#[derive(Default)]
pub(super) struct FakeRelay {
    events: Mutex<Vec<Event>>,
    /// Kinds whose reads fail.
    fail_kinds: Mutex<BTreeSet<u16>>,
    fail_publish: Mutex<bool>,
    /// Accept a publish without storing it, as a lagging relay would.
    drop_publish: Mutex<bool>,
    /// Every read filter, in order.
    reads: Mutex<Vec<Value>>,
}

fn matches(filter: &Value, event: &Event) -> bool {
    let any = |name: &str, value: Value| {
        filter[name]
            .as_array()
            .is_none_or(|values| values.contains(&value))
    };
    let tag = |key: &str| {
        filter[format!("#{key}")].as_array().is_none_or(|values| {
            event.tags.iter().any(|t| {
                let t = t.as_slice();
                t.first().map(String::as_str) == Some(key)
                    && t.get(1).is_some_and(|v| values.contains(&json!(v)))
            })
        })
    };
    any("kinds", json!(event.kind.as_u16()))
        && any("authors", json!(event.pubkey))
        && tag("d")
        && tag("h")
}

impl Relay for FakeRelay {
    fn query<'a>(
        &'a self,
        _signer: &'a Signer<'a>,
        filter: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Event>, ()>> + Send + 'a>> {
        Box::pin(async move {
            self.reads.lock().unwrap().push(filter.clone());
            let failing = self.fail_kinds.lock().unwrap().clone();
            if filter["kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|kind| failing.contains(&(kind.as_u64().unwrap() as u16)))
            {
                return Err(());
            }
            // Replaceable: keep the newest per author and `d`.
            let mut newest: BTreeMap<(String, String), Event> = BTreeMap::new();
            for event in self.events.lock().unwrap().iter() {
                if !matches(&filter, event) {
                    continue;
                }
                let d = event
                    .tags
                    .iter()
                    .find(|t| t.as_slice()[0] == "d")
                    .map(|t| t.as_slice()[1].clone())
                    .unwrap_or_default();
                let key = (event.pubkey.to_hex(), d);
                if newest
                    .get(&key)
                    .is_none_or(|current| current.created_at <= event.created_at)
                {
                    newest.insert(key, event.clone());
                }
            }
            Ok(newest.into_values().collect())
        })
    }

    fn publish<'a>(
        &'a self,
        _signer: &'a Signer<'a>,
        event: Event,
    ) -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send + 'a>> {
        Box::pin(async move {
            if *self.fail_publish.lock().unwrap() {
                return Err(());
            }
            if !*self.drop_publish.lock().unwrap() {
                self.events.lock().unwrap().push(event);
            }
            Ok(())
        })
    }
}

impl FakeRelay {
    fn grant(&self, enabled: bool) {
        self.share(
            agent().public_key(),
            uuid::Uuid::parse_str(CHANNEL).unwrap(),
            enabled,
        );
    }

    pub(super) fn share(&self, target: PublicKey, channel: uuid::Uuid, enabled: bool) {
        let event = buzz_sdk::sharing::Grant::builder(target, channel, enabled)
            .unwrap()
            .sign_with_keys(&owner())
            .unwrap();
        self.events.lock().unwrap().push(event);
    }

    fn list(&self) -> Option<Vec<PublicKey>> {
        let d = deny_list::d_tag(&owner().public_key());
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.pubkey == manager_keys().public_key()
                    && e.tags.iter().any(|t| t.as_slice() == ["d", d.as_str()])
            })
            .max_by_key(|e| e.created_at)
            .map(deny_list::agents)
    }

    pub(super) fn seed_list(&self, agents: &[PublicKey]) {
        let event = deny_list::build(&owner().public_key(), agents)
            .unwrap()
            .custom_created_at(Timestamp::from(1))
            .sign_with_keys(&manager_keys())
            .unwrap();
        self.events.lock().unwrap().push(event);
    }
}

struct Fixture {
    manager: Manager,
    relay: Arc<FakeRelay>,
    store: Arc<MapStore>,
    state: sandbox_fake::Shared,
}

fn fixture(configured: bool) -> Fixture {
    let mut value = config_json(&[("dev", &owner()), ("another-dev", &stranger())]);
    value["shared_tasks"] = true.into();
    if configured {
        value["developers"]["dev"]["deny_only"] =
            json!({"service_account": DENY_SA, "profile_secret_arn": deny_arn()});
    }
    let store = Arc::new(MapStore::default());
    store.0.lock().unwrap().insert(
        full_arn(),
        json!({"version":1,"developer":"dev","owner_pubkey":owner().public_key().to_hex(),
            "git":{"name":"Dev","email":"dev@example.invalid","ssh_signing_key":"SIGNING"},
            "github":{"login":"dev","token":"GITHUB"},
            "via":{"profile":"VIA","op_token":"OP"},
            "models":{"anthropic_api_key":"MODEL"}})
        .to_string(),
    );
    let config = ManagerConfig::parse(&value.to_string())
        .unwrap()
        .with_profile_store(store.clone());
    let state = sandbox_fake::Shared::default();
    let relay = Arc::new(FakeRelay::default());
    let manager = Manager::new(
        manager_keys(),
        config,
        sandbox_fake::client(&state),
        crate::enroll::tests::offline(Default::default()),
    )
    .with_sandbox_defaults(
        json!({"image": format!("example.invalid/agent@sha256:{}", "a".repeat(64)),
            "pod_options": {"active_deadline_seconds": 3600}})
        .as_object()
        .unwrap()
        .clone(),
    )
    .with_list_relay("wss://relay.example.invalid", None)
    .with_deny_relay(relay.clone());
    Fixture {
        manager,
        relay,
        store,
        state,
    }
}

impl Fixture {
    async fn deploy(&self) -> Value {
        let Admission::Start { job, .. } = self.manager.admit(&Sent::deploy().event(), now())
        else {
            panic!("deploy refused at admission")
        };
        job.work.run(&self.manager).await
    }

    /// The launch environment of the only Sandbox, from its launch Secret.
    fn launch_env(&self) -> BTreeMap<String, String> {
        let state = self.state.lock().unwrap();
        let sandbox = state.sandboxes.values().next().unwrap();
        let name = sandbox["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .unwrap();
        let secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(state.secrets[name].clone()).unwrap();
        secret
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, String::from_utf8(v.0).unwrap()))
            .collect()
    }

    fn service_accounts(&self) -> Vec<Option<String>> {
        self.state
            .lock()
            .unwrap()
            .sandboxes
            .values()
            .map(|s| {
                s["spec"]["podTemplate"]["spec"]["serviceAccountName"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    }
}

#[tokio::test]
async fn enabled_grant_lists_the_agent_before_a_deny_only_start() {
    let f = fixture(true);
    f.relay.grant(true);
    let response = f.deploy().await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(f.relay.list(), Some(vec![agent().public_key()]));
    assert_eq!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    // The deny-only profile has no write or data credential.
    let stored: Value = serde_json::from_str(&f.store.0.lock().unwrap()[&deny_arn()]).unwrap();
    assert!(stored.get("github").is_none() && stored.get("via").is_none());
    assert!(stored["git"].get("ssh_signing_key").is_none());
    assert_eq!(stored["deny_only"], true);
    assert_eq!(stored["models"]["anthropic_api_key"], "MODEL");
    // Its own checkpoint prefix, not the developer's.
    assert_eq!(f.launch_env()["BUZZ_CHECKPOINT_PREFIX"], "dev/deny-only/");
    // A deny-only session never signs delegation.
    assert!(!f.launch_env().contains_key("BUZZ_CODER_SECRET"));
}

async fn register(f: &Fixture) {
    Registration::new(
        owner().public_key(),
        agent().public_key(),
        json!({"relay_url": "wss://relay.example.invalid",
            "private_key_nsec": agent().secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), &agent(), ""),
            "launch": {"command": "codex-acp", "args": [], "env": {},
                "owner_pubkey": owner().public_key()}}),
    )
    .unwrap()
    .save(f.manager.kube(), NAMESPACE)
    .await
    .unwrap();
}

fn owner_mention() -> Event {
    EventBuilder::new(Kind::Custom(9), "@agent task")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(&owner())
        .unwrap()
}

/// The owner's own mention or start keeps the owner's full profile in a
/// channel where the agent is shared: the grant lets others wake it, not
/// take the owner's credentials away from the owner.
#[tokio::test]
async fn owner_mention_and_start_run_full_when_shared() {
    let f = fixture(true);
    register(&f).await;
    f.relay.grant(true);
    let response = f
        .manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            &owner_mention(),
            None,
        )
        .await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(f.service_accounts().len(), 1);
    assert_ne!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    assert_eq!(f.launch_env()["BUZZ_CHECKPOINT_PREFIX"], "dev/");
    assert!(!f.launch_env().contains_key(deny::ENV));
    assert_eq!(f.relay.list(), None, "a full start writes no list");
    // A verified full-credential owner start signs delegation whether or not
    // the session is routed to a work account.
    let env = f.launch_env();
    assert!(Keys::parse(&env["BUZZ_CODER_SECRET"]).is_ok());
    assert_eq!(
        env["BUZZ_CODER_MANAGER"],
        f.manager.keys().public_key().to_hex()
    );

    let f = fixture(true);
    register(&f).await;
    f.relay.grant(true);
    let start = Sent {
        signer: owner(),
        op: Op::Start,
        request_id: "s-1".into(),
        payload: json!({"agent_pubkey": agent().public_key(),
            "relay_url": "wss://relay.example.invalid", "trigger": owner_mention()}),
        auth: None,
        created_at: now(),
    };
    let Admission::Start { job, .. } = f.manager.admit(&start.event(), now()) else {
        panic!("owner start refused at admission")
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_ne!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
}

/// The owner's start needs no grant read, so an unreadable grant does not
/// strip the owner's credentials. Agent-signed deploys still fail closed
/// (`a_failed_grant_read_starts_deny_only`).
#[tokio::test]
async fn an_owner_start_runs_full_when_the_grant_is_unreadable() {
    let f = fixture(true);
    register(&f).await;
    f.relay
        .fail_kinds
        .lock()
        .unwrap()
        .insert(buzz_sdk::kind::KIND_AGENT_CHANNEL_GRANT as u16);
    let response = f
        .manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            &owner_mention(),
            None,
        )
        .await;
    assert_eq!(response["ok"], true, "{response}");
    assert_ne!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
}

/// A thread whose live session a non-owner started deny-only stays
/// deny-only when the owner mentions the agent there: its context holds
/// non-owner input. Mutation: drop the thread check → the owner's start
/// takes the full path and syncs no restricted profile.
#[tokio::test]
async fn an_owner_mention_in_a_live_deny_only_thread_stays_deny_only() {
    let f = fixture(true);
    register(&f).await;
    f.relay.grant(true);
    let mention = owner_mention();
    let mut live = session(DENY_SA);
    live["metadata"]["annotations"]["sandbox.voltage.cloud/thread-root"] =
        mention.id.to_hex().into();
    f.state.lock().unwrap().sandboxes.insert("s".into(), live);
    f.manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            &mention,
            None,
        )
        .await;
    // Only the deny-only path syncs the restricted profile and lists the agent.
    assert!(f.store.0.lock().unwrap().contains_key(&deny_arn()));
    assert_eq!(f.relay.list(), Some(vec![agent().public_key()]));
}

/// An owner reply in a thread whose deny-only session has ended recovers it
/// deny-only, from its deny-only checkpoint. Mutation: let the thread check
/// skip ended Sandboxes → the recovery starts full under `dev/` with the
/// `dev/deny-only/` checkpoint, which the image refuses to restore.
#[tokio::test]
async fn an_owner_reply_in_an_ended_deny_only_thread_recovers_deny_only() {
    use buzz_backend_kubernetes::lifecycle::{
        CHECKPOINT, ENDED_AT, ENDED_REASON, GENERATION, LIFECYCLE, LIFECYCLE_ENDED,
    };
    let f = fixture(true);
    register(&f).await;
    f.relay.grant(true);
    let root = "c".repeat(64);
    let now_secs = now().as_secs();
    let start = crate::mobile_launch::Start::continuation(
        owner().public_key(),
        agent().public_key(),
        "wss://relay.example.invalid",
        (CHANNEL, &root),
        now_secs,
        false,
    )
    .unwrap();
    let launch = start
        .request(f.manager.kube(), NAMESPACE, f.manager.routing())
        .await;
    let developer = f.manager.config.developer(&owner().public_key()).unwrap();
    let started = f
        .manager
        .run_launch(
            developer,
            owner().public_key(),
            agent().public_key(),
            launch,
        )
        .await;
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    let key = {
        let mut state = f.state.lock().unwrap();
        let sandbox = state.sandboxes.values_mut().next().unwrap();
        let generation = sandbox["metadata"]["annotations"][GENERATION]
            .as_str()
            .unwrap()
            .to_owned();
        let key = format!("dev/deny-only/{generation}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
        sandbox["spec"]["operatingMode"] = json!("Suspended");
        let annotations = &mut sandbox["metadata"]["annotations"];
        annotations[LIFECYCLE] = json!(LIFECYCLE_ENDED);
        annotations[ENDED_REASON] = json!("completed");
        // Ended well before the owner's reply, which is signed at the wall clock.
        let ended = Timestamp::now().as_secs() as i64 - 600;
        annotations[ENDED_AT] = json!(chrono::DateTime::from_timestamp(ended, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        annotations[CHECKPOINT] = json!(key);
        state.pods.clear();
        key
    };
    // A result from another agent restores this thread with the same profile.
    let full = deny::thread_ran_full(
        &f.manager.kube(),
        developer,
        agent().public_key(),
        CHANNEL,
        &root,
    )
    .await;
    assert_eq!(full, Ok(false));
    let reply = EventBuilder::new(Kind::Custom(9), "@agent follow up")
        .tags([
            Tag::parse(["h", CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
            Tag::parse(["e", &root, "", "root"]).unwrap(),
        ])
        .sign_with_keys(&owner())
        .unwrap();
    let recovered = f
        .manager
        .start_mention(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            &reply,
            None,
        )
        .await;
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    let env = f.launch_env();
    assert_eq!(env["BUZZ_CHECKPOINT_PREFIX"], "dev/deny-only/");
    assert_eq!(env.get(deny::ENV).map(String::as_str), Some("1"));
    let state = f.state.lock().unwrap();
    let sandbox = state.sandboxes.values().next().unwrap();
    assert_eq!(
        sandbox["metadata"]["annotations"]["sandbox.voltage.cloud/restore-checkpoint"],
        key.as_str()
    );
}

/// A launch that is not the owner's own start (here a manager launch such
/// as a shared requester's task or a controller job) still follows the
/// grant. A continuation keeps the profile its stopped session ran with.
#[tokio::test]
async fn manager_launches_follow_the_grant_and_continuations_keep_their_profile() {
    for (owner_started, deny_only) in [(false, true), (true, false)] {
        let mut f = fixture(true);
        f.manager
            .config
            .routing
            .connectors
            .namespaces
            .insert(NAMESPACE.into());
        register(&f).await;
        f.relay.grant(true);
        let start = crate::mobile_launch::Start::continuation(
            owner().public_key(),
            agent().public_key(),
            "wss://relay.example.invalid",
            (CHANNEL, &"c".repeat(64)),
            now().as_secs(),
            owner_started,
        )
        .unwrap();
        let launch = start
            .request(f.manager.kube(), NAMESPACE, f.manager.routing())
            .await;
        let developer = f.manager.config.developer(&owner().public_key()).unwrap();
        let response = f
            .manager
            .run_launch(
                developer,
                owner().public_key(),
                agent().public_key(),
                launch,
            )
            .await;
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(
            f.service_accounts() == vec![Some(DENY_SA.to_owned())],
            deny_only,
            "owner_started={owner_started}"
        );
        // Only the verified full owner start signs; a manager start does not.
        assert!(!f.launch_env().contains_key("BUZZ_CODER_CONNECTOR_ACCESS"));
        assert_eq!(
            f.launch_env().contains_key("BUZZ_CODER_SECRET"),
            owner_started,
            "owner_started={owner_started}"
        );
    }
}

#[tokio::test]
async fn a_failed_list_write_starts_nothing() {
    let f = fixture(true);
    f.relay.grant(true);
    *f.relay.fail_publish.lock().unwrap() = true;
    assert_eq!(f.deploy().await["code"], "deny_only_list");
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn an_unconfirmed_list_write_starts_nothing() {
    let f = fixture(true);
    f.relay.grant(true);
    *f.relay.drop_publish.lock().unwrap() = true;
    assert_eq!(f.deploy().await["code"], "deny_only_list");
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn a_failed_grant_read_starts_deny_only() {
    let f = fixture(true);
    f.relay
        .fail_kinds
        .lock()
        .unwrap()
        .insert(buzz_sdk::kind::KIND_AGENT_CHANNEL_GRANT as u16);
    assert_eq!(f.deploy().await["ok"], true);
    assert_eq!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    assert_eq!(f.relay.list(), Some(vec![agent().public_key()]));
}

#[tokio::test]
async fn a_shared_agent_without_a_deny_only_sandbox_does_not_start() {
    let f = fixture(false);
    f.relay.grant(true);
    assert_eq!(f.deploy().await["code"], "deny_only_unconfigured");
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn a_full_start_keeps_the_owner_profile_and_unlists_the_agent() {
    let f = fixture(true);
    register(&f).await;
    f.relay.grant(false);
    f.relay
        .seed_list(&[agent().public_key(), other_agent().public_key()]);
    let start = Sent {
        signer: owner(),
        op: Op::Start,
        request_id: "s-unlist".into(),
        payload: json!({"agent_pubkey": agent().public_key(),
            "relay_url": "wss://relay.example.invalid", "trigger": owner_mention()}),
        auth: None,
        created_at: now(),
    };
    let Admission::Start { job, .. } = f.manager.admit(&start.event(), now()) else {
        panic!("owner start refused at admission")
    };
    let response = job.work.run(&f.manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_ne!(f.service_accounts(), vec![Some(DENY_SA.to_owned())]);
    assert_eq!(f.relay.list(), Some(vec![other_agent().public_key()]));
    assert_eq!(f.launch_env()["BUZZ_CHECKPOINT_PREFIX"], "dev/");
}

#[tokio::test]
async fn deny_only_agent_cannot_escalate_via_agent_signed_op_deploy() {
    const OTHER_CHANNEL: &str = "7d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6";
    let f = fixture(true);
    f.relay.seed_list(&[agent().public_key()]);

    // 1. Agent-signed Op::Deploy targeting an unshared channel must be refused.
    let mut unshared = Sent::deploy();
    unshared.request_id = "esc-unshared".into();
    unshared.payload["provider_config"]["sandbox"] =
        json!({"channel_id": OTHER_CHANNEL, "thread_root": "c".repeat(64)});
    let Admission::Start { job, .. } = f.manager.admit(&unshared.event(), now()) else {
        panic!("deploy refused at admission")
    };
    let resp = job.work.run(&f.manager).await;
    assert_eq!(resp["code"], "deny_only_escalation", "{resp}");
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
    assert_eq!(f.relay.list(), Some(vec![agent().public_key()]));

    // 2. Agent-signed Op::Deploy targeting a DM (no thread_root) must also be refused.
    let mut dm = Sent::deploy();
    dm.request_id = "esc-dm".into();
    dm.payload["provider_config"]["sandbox"] = json!({"channel_id": OTHER_CHANNEL});
    let Admission::Start { job, .. } = f.manager.admit(&dm.event(), now()) else {
        panic!("dm deploy refused at admission")
    };
    let resp = job.work.run(&f.manager).await;
    assert_eq!(resp["code"], "deny_only_escalation", "{resp}");
    assert!(f.state.lock().unwrap().sandboxes.is_empty());
}

#[tokio::test]
async fn kind_restricted_nip_oa_tag_is_refused_for_session_control() {
    let f = fixture(true);
    let mut restricted = Sent::deploy();
    restricted.request_id = "kind9-only".into();
    restricted.auth = Some(tag(&owner(), &agent(), "kind=9"));
    match f.manager.admit(&restricted.event(), now()) {
        Admission::Done { response, .. } => {
            assert_eq!(response["ok"], false, "{response}");
            assert_eq!(response["code"], "unauthorized_owner", "{response}");
        }
        _ => {
            panic!("kind=9 NIP-OA attestation must be refused for kind:24210 session control")
        }
    }
}

fn handoff_task(requester: PublicKey) -> buzz_sdk::sharing::policy::Task {
    let id = EventId::all_zeros();
    buzz_sdk::sharing::policy::Task {
        scope: buzz_sdk::sharing::task::Scope {
            channel: uuid::Uuid::parse_str(CHANNEL).unwrap(),
            root: id,
        },
        requester,
        origin_requester: stranger().public_key(),
        agent: other_agent().public_key(),
        owner: owner().public_key(),
        origin: buzz_sdk::sharing::task::Origin {
            request: id,
            agent: other_agent().public_key(),
            parent: id,
        },
        human: stranger().public_key(),
        gateway: None,
        origin_owner: owner().public_key(),
        trigger: id,
        handoff: true,
        requester_owner: Some(owner().public_key()),
        created_at: 1,
        requested_at: 1,
    }
}

async fn sender(f: &Fixture) -> Result<(), Value> {
    let keys = other_agent();
    let reader = Signer {
        relay: "wss://relay.example.invalid",
        keys: &keys,
        auth: None,
    };
    deny::check_sender(
        &f.manager,
        Some(&reader),
        &handoff_task(agent().public_key()),
    )
    .await
}

#[tokio::test]
async fn a_listed_agent_cannot_hand_off_whatever_origin_it_cites() {
    let f = fixture(true);
    f.relay.seed_list(&[agent().public_key()]);
    let refused = sender(&f).await.unwrap_err();
    assert_eq!(refused["error"], deny::SENDER_DENIED);
    // An unlisted agent with no grant in the channel is admitted.
    let f = fixture(true);
    f.relay.seed_list(&[other_agent().public_key()]);
    assert!(sender(&f).await.is_ok());
}

#[tokio::test]
async fn an_agent_shared_in_the_channel_cannot_hand_off() {
    let f = fixture(true);
    f.relay.grant(true);
    let refused = sender(&f).await.unwrap_err();
    assert_eq!(refused["error"], deny::SENDER_DENIED);
}

#[tokio::test]
async fn an_unreadable_list_refuses_the_handoff() {
    let f = fixture(true);
    f.relay
        .fail_kinds
        .lock()
        .unwrap()
        .insert(buzz_sdk::kind::KIND_PROJECT as u16);
    let refused = sender(&f).await.unwrap_err();
    assert_eq!(refused["error"], deny::SENDER_UNCHECKED);
}

pub(super) fn session(service_account: &str) -> Value {
    let hex = agent().public_key().to_hex();
    json!({"apiVersion":"agents.x-k8s.io/v1beta1","kind":"Sandbox",
        "metadata":{"name":"s","namespace":"buzz-agent-staging-dev",
            "labels":{"sandbox.voltage.cloud/agent-pubkey":&hex[..32],
                "app.kubernetes.io/managed-by":"buzz-backend-kubernetes"},
            "annotations":{"sandbox.voltage.cloud/agent-pubkey-full":hex,
                "sandbox.voltage.cloud/channel-id":CHANNEL,"sandbox.voltage.cloud/thread-root":"b".repeat(64)}},
        "spec":{"operatingMode":"Running","podTemplate":{"spec":{"serviceAccountName":service_account}}}})
}

async fn runs_full(f: &Fixture) -> Result<bool, ()> {
    deny::runs_full(
        &f.manager.kube(),
        f.manager.config.developer(&owner().public_key()).unwrap(),
        agent().public_key(),
        CHANNEL,
        &"b".repeat(64),
    )
    .await
}

#[tokio::test]
async fn a_session_started_full_refuses_non_owner_tasks_until_restarted() {
    let f = fixture(true);
    assert_eq!(
        runs_full(&f).await,
        Ok(false),
        "no session: the start decides"
    );
    f.state
        .lock()
        .unwrap()
        .sandboxes
        .insert("s".into(), session("agent-workspace"));
    assert_eq!(runs_full(&f).await, Ok(true));
    f.state
        .lock()
        .unwrap()
        .sandboxes
        .insert("s".into(), session(DENY_SA));
    assert_eq!(runs_full(&f).await, Ok(false));
}

/// B3: a full start of the agent in another thread, while its deny-only
/// Sandbox is still being created, must not unlist it. The deny-only start
/// holds the list lock until the Sandbox exists; the full start then sees
/// the live deny-only session and keeps the agent listed.
#[tokio::test]
async fn a_full_start_during_a_deny_only_start_keeps_the_agent_listed() {
    const OTHER_CHANNEL: &str = "7d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6";
    let f = fixture(true);
    register(&f).await;
    f.relay.grant(true);
    let (release, hold) = tokio::sync::oneshot::channel();
    f.state.lock().unwrap().hold_next_sandbox_create = Some(hold);
    let other_mention = EventBuilder::new(Kind::Custom(9), "@agent private task")
        .tags([
            Tag::parse(["h", OTHER_CHANNEL]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .sign_with_keys(&owner())
        .unwrap();
    let full = Sent {
        signer: owner(),
        op: Op::Start,
        request_id: "r-2".into(),
        payload: json!({"agent_pubkey": agent().public_key(),
            "relay_url": "wss://relay.example.invalid", "trigger": other_mention}),
        auth: None,
        created_at: now(),
    }
    .event();
    let listed = || {
        f.relay
            .list()
            .unwrap_or_default()
            .contains(&agent().public_key())
    };
    let create_in_flight = || async {
        while f.state.lock().unwrap().hold_next_sandbox_create.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let deny_only = f.deploy();
    let full_start = async {
        create_in_flight().await;
        let Admission::Start { job, .. } = f.manager.admit(&full, now()) else {
            panic!("full deploy refused at admission")
        };
        job.work.run(&f.manager).await
    };
    let releaser = async {
        create_in_flight().await;
        // Give the full start time to unlist the agent, if it can.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while listed() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        release.send(()).unwrap();
    };
    let (denied, full, ()) = tokio::join!(deny_only, full_start, releaser);
    assert_eq!(denied["ok"], true, "{denied}");
    assert_eq!(full["ok"], true, "{full}");
    let mut accounts = f.service_accounts();
    accounts.sort();
    assert_eq!(accounts.len(), 2, "{accounts:?}");
    assert!(accounts.contains(&Some(DENY_SA.to_owned())), "{accounts:?}");
    assert!(
        listed(),
        "the full start unlisted a starting deny-only agent"
    );
}

/// A version 2 head and a head this manager cannot parse both start
/// deny-only: the first is an enabled grant, the second fails closed.
#[tokio::test]
async fn version_two_and_unparseable_grant_heads_start_deny_only() {
    use buzz_sdk::kind::KIND_AGENT_CHANNEL_GRANT;
    let channel = uuid::Uuid::parse_str(CHANNEL).unwrap();
    let keys = other_agent();
    let reader = Signer {
        relay: "wss://relay.example.invalid",
        keys: &keys,
        auth: None,
    };
    async fn profile(relay: &FakeRelay, reader: &Signer<'_>, channel: uuid::Uuid) -> deny::Profile {
        deny::start_profile(
            relay,
            Some(reader),
            owner().public_key(),
            agent().public_key(),
            channel,
        )
        .await
    }
    let relay = FakeRelay::default();
    assert_eq!(profile(&relay, &reader, channel).await, deny::Profile::Full);
    let v2 =
        buzz_sdk::sharing::Grant::builder_with_people(agent().public_key(), channel, true, vec![])
            .unwrap()
            .sign_with_keys(&owner())
            .unwrap();
    relay.events.lock().unwrap().push(v2);
    assert_eq!(
        profile(&relay, &reader, channel).await,
        deny::Profile::DenyOnly
    );
    for content in [r#"{"version":3}"#.to_string(), "not json".to_string()] {
        let relay = FakeRelay::default();
        let head = EventBuilder::new(Kind::Custom(KIND_AGENT_CHANNEL_GRANT as u16), content)
            .tags([
                Tag::parse([
                    "d",
                    &buzz_sdk::sharing::Grant::coordinate(agent().public_key(), channel),
                ])
                .unwrap(),
                Tag::parse(["h", CHANNEL]).unwrap(),
                Tag::parse(["p", &agent().public_key().to_hex()]).unwrap(),
            ])
            .sign_with_keys(&owner())
            .unwrap();
        relay.events.lock().unwrap().push(head);
        assert_eq!(
            profile(&relay, &reader, channel).await,
            deny::Profile::DenyOnly
        );
    }
}
