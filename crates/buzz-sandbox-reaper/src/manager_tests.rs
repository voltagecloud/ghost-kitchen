use super::*;
use buzz_session_control::{build_request, Request as Envelope, KIND};
use nostr::nips::nip19::ToBech32;
use nostr::nips::nip44;
use nostr::{EventBuilder, Kind, Tag};
use serde_json::{json, Value};

#[path = "manager_tests/claude.rs"]
mod claude;
#[path = "manager_tests/deny_only.rs"]
mod deny_only;
#[path = "manager_tests/private_workers.rs"]
mod private_workers;
#[path = "manager_tests/routing.rs"]
mod routing;
#[path = "manager_tests/shared.rs"]
mod shared;
#[path = "manager_tests/staging_test.rs"]
mod staging_test;

const NAMESPACE: &str = "buzz-agent-staging-dev";

fn keys(byte: &str) -> Keys {
    Keys::parse(&byte.repeat(32)).unwrap()
}

/// The manager, developer `dev`'s agent and owner, the owner of
/// `another-dev` (a stranger to `dev`), and an unconfigured key.
fn manager_keys() -> Keys {
    keys("11")
}
fn agent() -> Keys {
    keys("22")
}
fn owner() -> Keys {
    keys("33")
}
fn stranger() -> Keys {
    keys("44")
}
fn other_agent() -> Keys {
    keys("55")
}

fn now() -> Timestamp {
    Timestamp::from(1_800_000_000)
}

fn manager() -> Manager {
    let config = ManagerConfig::parse(
        &config_json(&[("dev", &owner()), ("another-dev", &stranger())]).to_string(),
    )
    .unwrap();
    let client = buzz_backend_kubernetes::sandbox_fake::client(&Default::default());
    let enrollment = crate::enroll::tests::offline(Default::default());
    Manager::new(manager_keys(), config, client, enrollment)
        .with_list_relay("wss://relay.example.invalid", None)
        .with_deny_relay(std::sync::Arc::new(deny_only::FakeRelay::default()))
}

/// One attestation per owner, agent and conditions: signing is randomized,
/// and a retry resends the same payload.
fn tag(owner: &Keys, agent: &Keys, conditions: &str) -> String {
    static TAGS: std::sync::LazyLock<Mutex<HashMap<String, String>>> =
        std::sync::LazyLock::new(Mutex::default);
    let key = format!("{}:{}:{conditions}", owner.public_key(), agent.public_key());
    TAGS.lock()
        .unwrap()
        .entry(key)
        .or_insert_with(|| {
            buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), conditions).unwrap()
        })
        .clone()
}

/// A provider protocol request acting for `agent`, scoped to one thread.
fn payload(op: &str, agent: &Keys) -> Value {
    json!({
        "op": op,
        "agent": {"relay_url": "wss://relay.example.invalid",
            "private_key_nsec": agent.secret_key().to_bech32().unwrap(),
            "auth_tag": tag(&owner(), agent, ""),
            "launch": {"owner_pubkey": owner().public_key().to_hex()}},
        "provider_config": {"namespace": "buzz-agent-staging-victim",
            "image": format!("example.invalid/sprig@sha256:{}", "a".repeat(64)),
            "sandbox": {"channel_id": "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10",
                "thread_root": "b".repeat(64)}}
    })
}

struct Sent {
    signer: Keys,
    op: Op,
    request_id: String,
    payload: Value,
    auth: Option<String>,
    created_at: Timestamp,
}

impl Sent {
    /// A deploy from the configured developer's agent, attested by its owner.
    fn deploy() -> Self {
        Self {
            signer: agent(),
            op: Op::Deploy,
            request_id: "r-1".into(),
            payload: payload("deploy", &agent()),
            auth: Some(tag(&owner(), &agent(), "")),
            created_at: now(),
        }
    }

    fn event(&self) -> Event {
        let envelope = Envelope::new(self.op, self.request_id.clone(), self.payload.clone());
        build_request(
            &self.signer,
            &manager_keys().public_key(),
            self.auth.as_deref(),
            &envelope,
            self.created_at,
        )
        .unwrap()
    }
}

/// The admission's refusal code, or a label for the other outcomes.
fn outcome(admission: &Admission) -> String {
    match admission {
        Admission::Ignore { error, .. } => format!("ignore:{}", error.label()),
        Admission::Done { response, .. } => match response["code"].as_str() {
            Some(code) => code.to_string(),
            None => format!("done:{response}"),
        },
        Admission::Joined { .. } => "joined".into(),
        Admission::Start { .. } => "start".into(),
    }
}

fn admit(manager: &Manager, sent: &Sent) -> String {
    outcome(&manager.admit(&sent.event(), now()))
}

/// The code `sent` ends with: its admission refusal, or its job's. An
/// owner-level request from a key that is no configured owner is admitted,
/// and its job refuses it unless enrollment binds the key to an owner as
/// that owner's hosted gateway.
async fn decided(manager: &Manager, sent: &Sent) -> String {
    match manager.admit(&sent.event(), now()) {
        Admission::Start { job, .. } => {
            let response = job.work.run(manager).await;
            match response["code"].as_str() {
                Some(code) => code.to_string(),
                None if response["ok"] == true => "ok".into(),
                None => format!("done:{response}"),
            }
        }
        admission => outcome(&admission),
    }
}

#[tokio::test]
async fn an_attested_fresh_deploy_starts_in_the_owners_namespace() {
    let manager = manager();
    let sent = Sent::deploy();
    let event = sent.event();
    let Admission::Start {
        to,
        request_id,
        op,
        job,
    } = manager.admit(&event, now())
    else {
        panic!("not started");
    };
    assert_eq!(
        (to.requester, to.event, request_id.as_str(), op),
        (agent().public_key(), event.id, "r-1", Op::Deploy)
    );
    // Step 6: the payload's namespace is ignored.
    let Work::Provider {
        request: Request::Deploy(_),
        target,
        ..
    } = job.work
    else {
        panic!("not a managed deploy");
    };
    let managed = target.as_managed().expect("not a managed deploy");
    assert_eq!(managed.namespace, NAMESPACE);
    // The manager, not the request, says where the profile and checkpoints are.
    assert_eq!(
        *managed.env,
        std::collections::BTreeMap::from([
            ("BUZZ_DEVELOPER_ID".to_string(), "dev".to_string()),
            (
                "BUZZ_DEVELOPER_PROFILE_ARN".to_string(),
                "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf".to_string(),
            ),
            ("BUZZ_CHECKPOINT_BUCKET".to_string(), "fixture-checkpoints".to_string()),
            ("BUZZ_CHECKPOINT_PREFIX".to_string(), "dev/".to_string()),
        ])
    );
    assert_eq!(managed.agent, agent().public_key());
    assert_eq!(managed.owner, owner().public_key());
}

/// Step 1: an event that does not verify or is not for this manager gets
/// no reply.
#[tokio::test]
async fn unverifiable_or_unaddressed_events_are_ignored() {
    let manager = manager();
    let event = Sent::deploy().event();
    let mut tampered = serde_json::to_value(&event).unwrap();
    tampered["created_at"] = json!(now().as_secs() + 1);
    let tampered: Event = serde_json::from_value(tampered).unwrap();
    assert_eq!(
        outcome(&manager.admit(&tampered, now())),
        "ignore:bad_signature"
    );
    let elsewhere = build_request(
        &agent(),
        &stranger().public_key(),
        None,
        &Envelope::new(Op::Info, "r", json!({"op": "info"})),
        now(),
    )
    .unwrap();
    assert_eq!(
        outcome(&manager.admit(&elsewhere, now())),
        "ignore:wrong_recipient"
    );
    let plaintext = EventBuilder::new(Kind::Custom(KIND), Sent::deploy().payload.to_string())
        .tag(Tag::public_key(manager_keys().public_key()))
        .sign_with_keys(&agent())
        .unwrap();
    assert_eq!(
        outcome(&manager.admit(&plaintext, now())),
        "ignore:not_ciphertext"
    );
}

/// Step 2: the attestation must verify for the signer at the event's time,
/// and name a configured owner.
#[tokio::test]
async fn requests_without_a_configured_owners_attestation_are_refused() {
    let manager = manager();
    let cases = [
        (None, "no attestation"),
        (
            Some(tag(&other_agent(), &agent(), "")),
            "unconfigured owner",
        ),
        (Some(tag(&owner(), &other_agent(), "")), "another agent's"),
        (Some(tag(&owner(), &agent(), "created_at<1")), "expired"),
        (
            Some(tag(&owner(), &agent(), "created_at>1900000000")),
            "not yet valid",
        ),
    ];
    for (auth, case) in cases {
        let sent = Sent {
            auth,
            ..Sent::deploy()
        };
        assert_eq!(admit(&manager, &sent), "unauthorized_owner", "{case}");
    }
}

/// Step 3: the payload's agent key must be the signer's, so one attested
/// agent cannot act for another.
#[tokio::test]
async fn a_payload_for_another_agent_is_refused() {
    let manager = manager();
    let sent = Sent {
        payload: payload("deploy", &other_agent()),
        ..Sent::deploy()
    };
    assert_eq!(admit(&manager, &sent), "signer_mismatch");
    let mut unreadable = Sent::deploy();
    unreadable.payload["agent"]["private_key_nsec"] = json!("nsec1notakey");
    assert_eq!(admit(&manager, &unreadable), "signer_mismatch");
    let stop_as_deploy = Sent {
        payload: payload("stop", &agent()),
        ..Sent::deploy()
    };
    let outcome = admit(&manager, &stop_as_deploy);
    assert!(outcome.contains("does not match its payload"), "{outcome}");
    let mut mesh = Sent::deploy();
    mesh.payload["agent"]["provider"] = json!("relay-mesh");
    assert!(admit(&manager, &mesh).contains("relay-mesh"));
}

/// Step 4: created_at within 60 seconds of the manager's clock.
#[tokio::test]
async fn requests_outside_the_skew_are_refused() {
    let manager = manager();
    for (offset, expected) in [
        (-61, "stale_request"),
        (61, "stale_request"),
        (-60, "start"),
        (60, "start"),
    ] {
        let sent = Sent {
            created_at: Timestamp::from(now().as_secs().checked_add_signed(offset).unwrap()),
            request_id: format!("r{offset}"),
            ..Sent::deploy()
        };
        assert_eq!(admit(&manager, &sent), expected, "{offset:+}s");
    }
}

/// Step 5: the same event is refused the second time, even though its
/// request is still running; a retry is a new event.
#[tokio::test]
async fn a_replayed_event_is_refused() {
    let manager = manager();
    let event = Sent::deploy().event();
    assert_eq!(outcome(&manager.admit(&event, now())), "start");
    assert_eq!(outcome(&manager.admit(&event, now())), "replayed_request");
}

fn enroll(signer: Keys, auth: Option<String>, profile: Value) -> Sent {
    Sent {
        signer,
        op: Op::Enroll,
        payload: json!({"profile": profile}),
        auth,
        ..Sent::deploy()
    }
}

/// A valid profile of developer `id` owned by `owner`.
fn profile(id: &str, owner: &Keys) -> Value {
    crate::profile::tests::valid(id, &owner.public_key().to_hex())
}

/// Step 7 and enrollment steps 1 to 4: signed by a configured owner key
/// itself, for that owner and its own developer, with a partial profile's
/// shape. The merged profile's values are validated when the job runs.
/// Each refusal has its own code.
#[tokio::test]
async fn enroll_is_refused_unless_the_profile_is_the_signing_owners() {
    let manager = manager();
    let mine = || profile("dev", &owner());
    // A new GitHub token without its login.
    let mut invalid = mine();
    invalid["github"].as_object_mut().unwrap().remove("login");
    let mut without_developer = mine();
    without_developer
        .as_object_mut()
        .unwrap()
        .remove("developer");
    let mut empty_developer = mine();
    empty_developer["developer"] = json!("");
    let cases = [
        (
            enroll(agent(), Some(tag(&owner(), &agent(), "")), mine()),
            "signer_mismatch",
        ),
        (
            enroll(owner(), None, profile("dev", &stranger())),
            "profile_owner_mismatch",
        ),
        // The other developer's ID, so its ARN: refused, nothing runs.
        (
            enroll(owner(), None, profile("another-dev", &owner())),
            "profile_developer_mismatch",
        ),
        (enroll(owner(), None, invalid), "invalid_profile"),
        (
            Sent {
                payload: json!({"profile": mine(), "extra": true}),
                ..enroll(owner(), None, mine())
            },
            "invalid_profile",
        ),
        (enroll(owner(), None, mine()), "start"),
    ];
    for (sent, expected) in cases {
        assert_eq!(admit(&manager, &sent), expected);
    }
    assert_eq!(
        decided(&manager, &enroll(other_agent(), None, mine())).await,
        "unauthorized_owner"
    );
    // Without a developer ID, the signing owner's is filled in. Each runs on a
    // fresh manager: the same request ID would be refused as a replay.
    for profile in [without_developer, empty_developer] {
        assert_eq!(
            admit(&self::manager(), &enroll(owner(), None, profile)),
            "start"
        );
    }
    // A partial profile is admitted: its merge runs as the job.
    let mut partial = mine();
    partial.as_object_mut().unwrap().remove("via");
    assert_eq!(
        admit(&self::manager(), &enroll(owner(), None, partial)),
        "start"
    );
    // The refusal is the image's message, which names no value.
    let mut incomplete = mine();
    incomplete["via"]["unknown"] = json!("x");
    let invalid = manager.admit(&enroll(owner(), None, incomplete).event(), now());
    let Admission::Done { response, .. } = invalid else {
        panic!("not refused");
    };
    assert_eq!(
        response["error"],
        "Profile fields are incomplete or unsupported"
    );
}

/// An accepted enroll targets the signing owner's developer, so its ARN.
#[tokio::test]
async fn enroll_runs_for_the_signing_owners_developer() {
    let manager = manager();
    let sent = enroll(stranger(), None, profile("another-dev", &stranger()));
    let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
        panic!("not started");
    };
    let Work::Enroll {
        developer, profile, ..
    } = job.work
    else {
        panic!("not an enrollment");
    };
    assert_eq!(developer.id, "another-dev");
    assert!(developer
        .profile_secret_arn
        .ends_with("/agents/another-dev/profile-AbCdEf"));
    assert_eq!(profile["developer"], "another-dev");
}

/// `profile` is owner-level like `enroll`, carries an empty payload, and
/// describes the signing owner's developer.
#[tokio::test]
async fn profile_runs_only_for_the_signing_owner_with_an_empty_payload() {
    let profile = |signer: Keys, auth: Option<String>, payload: Value| Sent {
        signer,
        op: Op::Profile,
        payload,
        auth,
        ..Sent::deploy()
    };
    for (sent, expected) in [
        (
            profile(agent(), Some(tag(&owner(), &agent(), "")), json!({})),
            "signer_mismatch",
        ),
        (
            profile(owner(), None, json!({"profile": {}})),
            "invalid_profile",
        ),
    ] {
        assert_eq!(admit(&manager(), &sent), expected);
    }
    assert_eq!(
        decided(&manager(), &profile(other_agent(), None, json!({}))).await,
        "unauthorized_owner"
    );
    let Admission::Start { job, .. } =
        manager().admit(&profile(owner(), None, json!({})).event(), now())
    else {
        panic!("not started");
    };
    let Work::Profile { developer } = job.work else {
        panic!("not a profile request");
    };
    assert_eq!(developer.id, "dev");
}

/// An unknown envelope version or op is refused with its request id.
#[tokio::test]
async fn unknown_versions_and_ops_are_refused_with_their_request_id() {
    let manager = manager();
    let sealed = |envelope: Value| {
        let content = nip44::encrypt(
            agent().secret_key(),
            &manager_keys().public_key(),
            envelope.to_string(),
            nip44::Version::V2,
        )
        .unwrap();
        EventBuilder::new(Kind::Custom(KIND), content)
            .tag(Tag::public_key(manager_keys().public_key()))
            .sign_with_keys(&agent())
            .unwrap()
    };
    for (envelope, code) in [
        (
            json!({"v": 2, "op": "deploy", "request_id": "r-x", "payload": {}}),
            "unsupported_version",
        ),
        (
            json!({"v": 1, "op": "recover", "request_id": "r-x", "payload": {}}),
            "unsupported_op",
        ),
    ] {
        let admission = manager.admit(&sealed(envelope), now());
        assert_eq!(outcome(&admission), code);
        let Admission::Done { request_id, to, .. } = admission else {
            unreachable!()
        };
        assert_eq!(
            (request_id.as_str(), to.requester),
            ("r-x", agent().public_key())
        );
    }
}

/// Retries share one run: a duplicate of a running request joins it, and
/// one after it finished is answered from the record.
#[tokio::test]
async fn retries_of_a_request_id_join_or_replay_its_one_run() {
    let manager = manager();
    let first = Sent::deploy().event();
    let Admission::Start { job, .. } = manager.admit(&first, now()) else {
        panic!("not started");
    };
    let retry = Sent {
        created_at: Timestamp::from(now().as_secs() + 1),
        ..Sent::deploy()
    }
    .event();
    assert_eq!(outcome(&manager.admit(&retry, now())), "joined");
    // Each event differs (random NIP-44 nonce), so none is a replay.
    for _ in 2..MAX_WAITERS {
        assert_eq!(admit(&manager, &Sent::deploy()), "joined");
    }
    assert_eq!(admit(&manager, &Sent::deploy()), "manager_busy");
    let response = json!({"ok": true, "agent_id": "buzz-agent-x"});
    let waiters = manager.complete(&job.key, response.clone(), now());
    assert_eq!(waiters.len(), MAX_WAITERS);
    assert_eq!(
        &waiters[..2].iter().map(|w| w.event).collect::<Vec<_>>(),
        &[first.id, retry.id]
    );
    let late = Sent {
        created_at: Timestamp::from(now().as_secs() + 2),
        ..Sent::deploy()
    }
    .event();
    let Admission::Done {
        response: cached, ..
    } = manager.admit(&late, now())
    else {
        panic!("not answered from the record");
    };
    assert_eq!(cached, response);
    // The record expires with the replay window.
    let later = Timestamp::from(now().as_secs() + REPLAY_WINDOW_SECS + 1);
    let fresh = Sent {
        created_at: later,
        ..Sent::deploy()
    }
    .event();
    assert_eq!(outcome(&manager.admit(&fresh, later)), "start");
}

#[tokio::test]
async fn a_request_id_is_scoped_to_its_signer_and_bound_to_its_payload() {
    let manager = manager();
    assert_eq!(admit(&manager, &Sent::deploy()), "start");
    let changed = Sent {
        created_at: Timestamp::from(now().as_secs() + 1),
        payload: {
            let mut payload = payload("deploy", &agent());
            payload["provider_config"]["sandbox"]["thread_root"] = json!("c".repeat(64));
            payload
        },
        ..Sent::deploy()
    };
    assert_eq!(admit(&manager, &changed), "request_id_reused");
    let other = Sent {
        signer: other_agent(),
        payload: payload("deploy", &other_agent()),
        auth: Some(tag(&owner(), &other_agent(), "")),
        ..Sent::deploy()
    };
    assert_eq!(admit(&manager, &other), "start");
}

/// Running requests are bounded; a finished one frees its slot.
#[tokio::test]
async fn running_requests_are_bounded() {
    let manager = manager();
    let mut keys = Vec::new();
    for n in 0..MAX_RUNNING {
        let sent = Sent {
            request_id: format!("r-{n}"),
            ..Sent::deploy()
        };
        let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
            panic!("request {n} not started");
        };
        keys.push(job.key);
    }
    let one_more = Sent {
        request_id: "r-more".into(),
        ..Sent::deploy()
    };
    assert_eq!(admit(&manager, &one_more), "manager_busy");
    manager.complete(&keys[0], json!({"ok": true}), now());
    let again = Sent {
        created_at: Timestamp::from(now().as_secs() + 1),
        ..one_more
    };
    assert_eq!(admit(&manager, &again), "start");
}

#[tokio::test]
async fn info_is_authorized_like_any_request() {
    let manager = manager();
    let info = Sent {
        op: Op::Info,
        payload: json!({"op": "info"}),
        ..Sent::deploy()
    };
    assert_eq!(admit(&manager, &info), "start");
    let unattested = Sent {
        request_id: "r-2".into(),
        auth: None,
        ..info
    };
    assert_eq!(admit(&manager, &unattested), "unauthorized_owner");
}

/// The Terraform-rendered config for `developers` (ID and owner key).
fn config_json(developers: &[(&str, &Keys)]) -> Value {
    let developers: serde_json::Map<String, Value> = developers
        .iter()
        .map(|(id, owner)| {
            let entry = json!({"owner_pubkey": owner.public_key().to_hex(),
                "namespace": format!("buzz-agent-staging-{id}"),
                "profile_secret_arn": format!(
                    "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/{id}/profile-AbCdEf")});
            (id.to_string(), entry)
        })
        .collect();
    json!({"version": 1, "checkpoint_bucket": "fixture-checkpoints", "developers": developers})
}

#[test]
fn manager_config_maps_each_owner_to_its_namespace() {
    let config = ManagerConfig::parse(
        &config_json(&[("dev", &owner()), ("another-dev", &stranger())]).to_string(),
    )
    .unwrap();
    assert_eq!(config.len(), 2);
    assert_eq!(
        config.developer(&owner().public_key()).unwrap().region,
        "us-west-2"
    );
    assert_eq!(
        config
            .developer(&owner().public_key())
            .map(|d| d.namespace.as_str()),
        Some(NAMESPACE)
    );
    assert_eq!(
        config
            .developer(&stranger().public_key())
            .map(|d| d.namespace.as_str()),
        Some("buzz-agent-staging-another-dev")
    );
    assert_eq!(
        config
            .developer(&agent().public_key())
            .map(|d| d.namespace.as_str()),
        None
    );
    // Paseo provisioning is off unless Terraform turns it on.
    assert!(!config.paseo_daemons());
    let mut value = config_json(&[("dev", &owner())]);
    value["paseo_daemons"] = json!(true);
    let parsed = ManagerConfig::parse(&value.to_string()).unwrap();
    assert!(parsed.paseo_daemons());
    // Offers name the Buzz relay's host unless the config says otherwise.
    assert_eq!(parsed.paseo_relay_endpoint(), "relay.example.invalid:443");
    value["paseo_relay_endpoint"] = json!("paseo.example.test:8443");
    let parsed = ManagerConfig::parse(&value.to_string()).unwrap();
    assert_eq!(parsed.paseo_relay_endpoint(), "paseo.example.test:8443");
    value["paseo_relay_endpoint"] = json!("wss://relay.example.invalid:443");
    assert!(matches!(
        ManagerConfig::parse(&value.to_string()),
        Err(ManagerConfigError::InvalidPaseoRelayEndpoint)
    ));
}

#[test]
fn manager_config_refuses_unknown_versions_and_duplicate_owners() {
    let mut value = config_json(&[("dev", &owner())]);
    for version in [json!(2), json!(0)] {
        value["version"] = version.clone();
        assert_eq!(
            ManagerConfig::parse(&value.to_string()),
            Err(ManagerConfigError::UnsupportedVersion(
                version.as_u64().unwrap()
            ))
        );
    }
    let shared = config_json(&[("dev", &owner()), ("another-dev", &owner())]);
    // BTreeMap order: "another-dev" claims the owner first.
    assert_eq!(
        ManagerConfig::parse(&shared.to_string()),
        Err(ManagerConfigError::DuplicateOwner {
            developer: "dev".into()
        })
    );
}

#[test]
fn manager_config_refuses_each_invalid_field_and_names_it() {
    let invalid = |developer: &str, field| {
        Err(ManagerConfigError::InvalidField {
            developer: developer.into(),
            field,
        })
    };
    let cases = [
        (
            "/developers/dev/owner_pubkey",
            json!("A".repeat(64)),
            invalid("dev", "owner_pubkey"),
        ),
        (
            "/developers/dev/owner_pubkey",
            json!("a".repeat(63)),
            invalid("dev", "owner_pubkey"),
        ),
        (
            "/developers/dev/namespace",
            json!("Bad_NS"),
            invalid("dev", "namespace"),
        ),
        (
            "/developers/dev/profile_secret_arn",
            json!("voltage/staging"),
            invalid("dev", "profile_secret_arn"),
        ),
        // Another developer's secret, so `dev`'s owner could never write it.
        (
            "/developers/dev/profile_secret_arn",
            json!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/devx/profile-AbCdEf"),
            invalid("dev", "profile_secret_arn"),
        ),
        (
            "/developers/dev/profile_secret_arn",
            json!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdE"),
            invalid("dev", "profile_secret_arn"),
        ),
        (
            "/developers",
            json!({}),
            Err(ManagerConfigError::NoDevelopers),
        ),
        (
            "/checkpoint_bucket",
            json!("Not_A_Bucket"),
            Err(ManagerConfigError::InvalidCheckpointBucket),
        ),
        (
            "/checkpoint_bucket",
            json!("ab"),
            Err(ManagerConfigError::InvalidCheckpointBucket),
        ),
    ];
    for (pointer, bad, expected) in cases {
        let mut value = config_json(&[("dev", &owner())]);
        *value.pointer_mut(pointer).unwrap() = bad;
        assert_eq!(
            ManagerConfig::parse(&value.to_string()),
            expected,
            "{pointer}"
        );
    }
    for id in ["-bad", &"x".repeat(33)] {
        let value = config_json(&[(id, &owner())]);
        assert_eq!(ManagerConfig::parse(&value.to_string()), invalid(id, "id"));
    }
    let mut value = config_json(&[("dev", &owner())]);
    value["developers"]["dev"]["extra"] = json!(true);
    assert!(matches!(
        ManagerConfig::parse(&value.to_string()),
        Err(ManagerConfigError::Malformed(_))
    ));
    value = config_json(&[("dev", &owner())]);
    value.as_object_mut().unwrap().remove("checkpoint_bucket");
    assert!(matches!(
        ManagerConfig::parse(&value.to_string()),
        Err(ManagerConfigError::Malformed(_))
    ));
    value = config_json(&[("dev", &owner())]);
    value["namespace_prefix"] = json!("buzz-agent-staging-");
    assert!(matches!(
        ManagerConfig::parse(&value.to_string()),
        Err(ManagerConfigError::Malformed(_))
    ));
}

/// A registering deploy lists the agent without a channel in the
/// owner's Paseo daemon Secret, keeping the Secret's other keys. A failed
/// update preserves the successful deploy response and reports a separate
/// sync failure. Enrollment recovers the list without another deploy. Before
/// the owner enrolls with Paseo on, there is no Secret
/// and the deploy creates none.
#[tokio::test]
async fn a_registering_deploy_lists_the_agent_for_the_owners_paseo_daemon() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use buzz_backend_kubernetes::sandbox_fake;
    use std::io::{Read, Seek};
    use tracing::instrument::WithSubscriber;

    let cluster = sandbox_fake::Shared::default();
    let config = ManagerConfig::parse(&config_json(&[("dev", &owner())]).to_string()).unwrap();
    let developer = config.developer(&owner().public_key()).unwrap().clone();
    let enrollment = crate::enroll::tests::offline(Default::default())
        .with_paseo(crate::enroll::tests::daemon_secrets(&cluster));
    let manager = Manager::new(
        manager_keys(),
        config,
        sandbox_fake::client(&cluster),
        enrollment,
    )
    .with_sandbox_defaults(
        json!({"image": format!("example.invalid/sprig@sha256:{}", "a".repeat(64)), "pod_options": {"active_deadline_seconds": 3600}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let mut sent = Sent::deploy();
    sent.payload["agent"]["launch"]["policy_env"] = json!({"BUZZ_ACP_DISPLAY_NAME": "Brokkr"});
    let deploy = |sent: &Sent| {
        let Admission::Start { job, .. } = manager.admit(&sent.event(), now()) else {
            panic!("deploy refused");
        };
        job.work.run(&manager)
    };
    let response = deploy(&sent).await;
    assert_eq!(response["ok"], true, "{response}");
    assert!(!cluster
        .lock()
        .unwrap()
        .secrets
        .contains_key("paseo-daemon-dev"));

    let profile = crate::profile::tests::valid("dev", &developer.owner.to_hex());
    let secrets = crate::enroll::tests::daemon_secrets(&cluster);
    secrets.reserve_gateway(&developer, None).await.unwrap();
    secrets.write(&developer, &profile).await.unwrap();
    let env = || -> std::collections::BTreeMap<String, String> {
        let cluster = cluster.lock().unwrap();
        cluster.secrets["paseo-daemon-dev"]["data"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| {
                let bytes = STANDARD.decode(value.as_str().unwrap()).unwrap();
                (key.clone(), String::from_utf8(bytes).unwrap())
            })
            .collect()
    };
    let before = env();
    let providers: Value = serde_json::from_str(&before["BUZZ_PASEO_AGENTS"]).unwrap();
    assert_eq!(providers[0]["agent"], agent().public_key().to_hex());
    assert!(providers[0].get("channel").is_none());
    // A second launch into another channel must not change its provider.
    sent.request_id = "r-other-channel".into();
    sent.payload["provider_config"]["sandbox"]["channel_id"] =
        json!("1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f");
    let response = deploy(&sent).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(env(), before);
    // Exercise the real owner-start path in a different channel.
    let trigger = EventBuilder::new(Kind::Custom(9), "@agent investigate")
        .tags([
            Tag::parse(["h", "0b6c1f0e-2a7d-4c1e-9f3a-5d2b8e4c7a10"]).unwrap(),
            Tag::public_key(agent().public_key()),
        ])
        .custom_created_at(now())
        .sign_with_keys(&owner())
        .unwrap();
    let start = Sent {
        signer: owner(),
        op: Op::Start,
        request_id: "owner-start".into(),
        auth: None,
        payload: json!({"agent_pubkey": agent().public_key(), "relay_url": "wss://relay.example.invalid", "trigger": trigger}),
        created_at: now(),
    };
    let registration_name = Registration::name(
        owner().public_key(),
        agent().public_key(),
        "wss://relay.example.invalid",
    );
    let registration_before = cluster.lock().unwrap().secrets[&registration_name].clone();
    let Admission::Start { job, .. } = manager.admit(&start.event(), now()) else {
        panic!("start refused")
    };
    let response = job.work.run(&manager).await;
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(env(), before);
    assert_eq!(
        cluster.lock().unwrap().secrets[&registration_name],
        registration_before
    );
    // Only the daemon Secret refuses replacement (a conflict every time).
    let immutable = |value: bool| {
        cluster
            .lock()
            .unwrap()
            .secrets
            .get_mut("paseo-daemon-dev")
            .unwrap()["immutable"] = json!(value);
    };
    immutable(true);
    sent.request_id = "r-2".into();
    // A changed label changes the list; an unchanged list is not rewritten.
    sent.payload["agent"]["launch"]["policy_env"] = json!({"BUZZ_ACP_DISPLAY_NAME": "Brokkr II"});
    let output = tempfile::tempfile().unwrap();
    let mut reader = output.try_clone().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .with_writer(Mutex::new(output))
        .finish();
    let response = deploy(&sent).with_subscriber(subscriber).await;
    assert_eq!(response["ok"], true, "{response}");
    assert!(response["agent_id"].is_string(), "{response}");
    assert_eq!(response["paseo_sync"]["ok"], false, "{response}");
    assert_eq!(
        response["paseo_sync"]["code"], "paseo_store_failed",
        "{response}"
    );
    assert!(!response["paseo_sync"]["error"]
        .as_str()
        .unwrap()
        .contains("start it again"));
    assert_eq!(env(), before);
    reader.rewind().unwrap();
    let mut captured = String::new();
    reader.read_to_string(&mut captured).unwrap();
    let warning = captured
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| {
            event["fields"]["message"]
                == "Paseo agent list refresh failed after successful Sandbox registration"
        })
        .expect("a stale list needs an operator-visible warning");
    assert_eq!(warning["fields"]["developer"], "dev");
    assert_eq!(warning["fields"]["label"], "conflict");
    for key in [
        "PASEO_PASSWORD",
        "PASEO_DAEMON_KEYPAIR",
        "BUZZ_PRIVATE_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        if let Some(secret) = before.get(key) {
            assert!(!captured.contains(secret), "credential in warning: {key}");
        }
    }
    let deployed = cluster.lock().unwrap().sandboxes.clone();
    assert!(!deployed.is_empty(), "provider did not start its Sandbox");

    immutable(false);
    crate::enroll::tests::daemon_secrets(&cluster)
        .write(&developer, &profile)
        .await
        .unwrap();
    assert_eq!(
        cluster.lock().unwrap().sandboxes,
        deployed,
        "list recovery redeployed the Sandbox"
    );
    let mut expected = before;
    expected.insert(
        "BUZZ_PASEO_AGENTS".into(),
        json!([{"id": format!("brokkr-ii-{}", &agent().public_key().to_hex()[..8]), "label": "Brokkr II", "agent": agent().public_key().to_hex()}])
        .to_string(),
    );
    assert_eq!(env(), expected);
}

#[tokio::test]
async fn only_owner_encrypted_enrollment_can_set_the_daemon_read_token() {
    let request = |value: Value| Sent {
        payload: json!({"profile":profile("dev",&owner()),"paseo":value}),
        ..enroll(owner(), None, profile("dev", &owner()))
    };
    let sent = request(json!({"github_read_token":"github_pat_OwnerReadOnlyFixture"}));
    assert!(!sent.event().content.contains("github_pat_"));
    let Admission::Start { job, .. } = manager().admit(&sent.event(), now()) else {
        panic!("owner request refused")
    };
    let Work::Enroll {
        profile,
        git: Some(credentials),
        ..
    } = job.work
    else {
        panic!("token was not admitted separately")
    };
    let Some(crate::paseo::GitReadToken::Set(token)) = credentials.git else {
        panic!("missing Git token")
    };
    assert_eq!(token.as_str(), "github_pat_OwnerReadOnlyFixture");
    assert!(profile.get("paseo").is_none());
    for value in [
        json!({"github_read_token":"ghp_writeToken"}),
        json!({"github_read_token":"github_pat_with space"}),
        json!({"github_read_token":12}),
        json!({"github_read_token":"github_pat_valid","extra":true}),
    ] {
        assert_eq!(admit(&manager(), &request(value)), "invalid_profile");
    }
    let delegated = Sent {
        signer: agent(),
        auth: Some(tag(&owner(), &agent(), "")),
        ..sent
    };
    assert_eq!(admit(&manager(), &delegated), "signer_mismatch");
}

#[path = "manager_tests/paseo_shared.rs"]
mod paseo_shared;

#[path = "manager_tests/gateway_ops.rs"]
mod gateway_ops;

#[tokio::test]
async fn registered_settings_admit_only_the_direct_configured_owner() {
    let manager = manager();
    let mut sent = Sent::deploy();
    sent.op = Op::AgentConfig;
    sent.payload =
        json!({"action":"read","agent":agent().public_key(),"relay":"wss://relay.example.invalid"});
    assert_eq!(admit(&manager, &sent), "signer_mismatch");
    sent.auth = None;
    assert_eq!(decided(&manager, &sent).await, "unauthorized_owner");
    sent.signer = owner();
    sent.request_id = "r-owner".into();
    assert_eq!(admit(&manager, &sent), "start");
}

/// Only the owner key itself, or the owner's enrolled hosted gateway
/// (`manager_tests/gateway_ops.rs`), edits work accounts: an agent with the
/// owner's attestation is refused at admission, and any other signer once
/// enrollment shows it is no owner's gateway.
#[tokio::test]
async fn work_accounts_admit_only_the_direct_configured_owner() {
    let manager = manager();
    let mut sent = Sent::deploy();
    sent.op = Op::WorkAccounts;
    sent.payload = json!({"action":"list"});
    assert_eq!(admit(&manager, &sent), "signer_mismatch");
    sent.auth = None;
    assert_eq!(decided(&manager, &sent).await, "unauthorized_owner");
    sent.signer = owner();
    sent.request_id = "r-owner".into();
    assert_eq!(admit(&manager, &sent), "start");
    sent.payload = json!({"action":"list","account":"wa_x"});
    assert_eq!(admit(&manager, &sent), "invalid_work_accounts");
}

/// Routing is on by default; `false` is the operator's kill switch.
/// Mutation: default to off → the first assertion fails.
#[test]
fn work_account_routing_is_on_unless_switched_off() {
    let base = config_json(&[("dev", &owner())]);
    let config = ManagerConfig::parse(&base.to_string()).unwrap();
    assert!(config.routing.enabled);
    assert!(
        config.routing.claude.is_none(),
        "no runner, no Claude route"
    );
    let mut off = base.clone();
    off["work_account_routing"] = json!(false);
    let config = ManagerConfig::parse(&off.to_string()).unwrap();
    assert_eq!(config.routing, crate::routing::Policy::default());
    // The removed org allowlist is an unknown field, not a silent no-op.
    let mut orgs = base.clone();
    orgs["approved_work_orgs"] = json!({"codex": ["a1b2c3d4"]});
    assert!(ManagerConfig::parse(&orgs.to_string()).is_err());
}

#[test]
fn state_expiry_queues_match_linear_prune_for_monotonic_skewed_and_reused_keys() {
    let signer = agent().public_key();
    let event_id = |byte: u8| EventId::from_byte_array([byte; 32]);
    let req_key = |id: &str| RequestKey {
        signer,
        request_id: id.to_owned(),
    };
    let mut state = State::default();
    let mut ref_seen: HashMap<EventId, Timestamp> = HashMap::new();
    let mut ref_done: HashMap<RequestKey, Timestamp> = HashMap::new();

    // Insert seen events both monotonically and out-of-order (clock skew).
    for (byte, secs) in [(1, 1_000), (2, 1_050), (3, 1_020), (4, 1_100), (5, 995)] {
        let id = event_id(byte);
        let ts = Timestamp::from(secs);
        state.record_seen(id, ts);
        ref_seen.insert(id, ts);
    }

    // Track one still-running request plus done requests (monotonic & skewed).
    let running_key = req_key("running");
    state.requests.insert(
        running_key.clone(),
        Tracked {
            fingerprint: [0; 32],
            progress: Progress::Running { waiters: vec![] },
        },
    );
    for (id, secs) in [("d1", 1_000), ("d2", 1_080), ("d3", 1_010), ("d4", 1_200)] {
        let key = req_key(id);
        let ts = Timestamp::from(secs);
        state.requests.insert(
            key.clone(),
            Tracked {
                fingerprint: [1; 32],
                progress: Progress::Done {
                    response: Arc::new(json!({"id": id})),
                    at: ts,
                },
            },
        );
        state.record_done(key.clone(), ts);
        ref_done.insert(key, ts);
    }

    // Overwrite d2 with a newer completion timestamp before pruning: the older
    // queue entry must not evict the refreshed record early.
    let refreshed_key = req_key("d2");
    let refreshed_ts = Timestamp::from(1_500);
    state.requests.insert(
        refreshed_key.clone(),
        Tracked {
            fingerprint: [2; 32],
            progress: Progress::Done {
                response: Arc::new(json!({"id": "d2-new"})),
                at: refreshed_ts,
            },
        },
    );
    state.record_done(refreshed_key.clone(), refreshed_ts);
    ref_done.insert(refreshed_key, refreshed_ts);

    for probe in [1_595, 1_600, 1_611, 1_700, 2_000, 2_200] {
        let now = Timestamp::from(probe);
        let cutoff = probe.saturating_sub(REPLAY_WINDOW_SECS);
        state.prune(now);
        ref_seen.retain(|_, ts| ts.as_secs() >= cutoff);
        ref_done.retain(|_, ts| ts.as_secs() >= cutoff);

        assert_eq!(state.seen, ref_seen, "seen mismatch at probe {probe}");
        assert!(
            state.requests.contains_key(&running_key),
            "running request must never be pruned"
        );
        let actual_done: HashMap<RequestKey, Timestamp> = state
            .requests
            .iter()
            .filter_map(|(k, tracked)| match tracked.progress {
                Progress::Done { at, .. } => Some((k.clone(), at)),
                Progress::Running { .. } => None,
            })
            .collect();
        assert_eq!(actual_done, ref_done, "done mismatch at probe {probe}");
    }

    // Re-insert an expired RequestKey at a later timestamp and verify it lives
    // until the new window elapses.
    let reused = req_key("d1");
    let reused_ts = Timestamp::from(2_500);
    state.requests.insert(
        reused.clone(),
        Tracked {
            fingerprint: [3; 32],
            progress: Progress::Done {
                response: Arc::new(json!({"id": "d1-reused"})),
                at: reused_ts,
            },
        },
    );
    state.record_done(reused.clone(), reused_ts);
    state.prune(Timestamp::from(2_500 + REPLAY_WINDOW_SECS));
    assert!(state.requests.contains_key(&reused));
    state.prune(Timestamp::from(2_500 + REPLAY_WINDOW_SECS + 1));
    assert!(!state.requests.contains_key(&reused));
}
