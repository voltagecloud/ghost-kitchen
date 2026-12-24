//! Unit & fake-apiserver integration tests for the routing-layer Swarm Coordinator.

use std::collections::BTreeMap;
use std::sync::Arc;

use buzz_backend_kubernetes::sandbox_fake;
use buzz_session_control::swarm::{
    AddWorkersRequest, CreateRequest, NotifyMode, Request as SwarmRequest, WorkerSpec, SWARM_TAG,
};
use buzz_session_control::{build_request, Op, Request as Envelope};
use nostr::nips::nip19::ToBech32;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use super::scheduler::{format_fan_in_summary, is_retryable_launch_failure, run_once};
use super::store::{self, SwarmState, WorkerState};
use super::SwarmLimits;
use crate::manager::{Admission, Manager, ManagerConfig};
use crate::mobile_launch::Registration;

const NAMESPACE: &str = "buzz-agent-staging-dev";
const RELAY: &str = "wss://relay.example.invalid";
const CHANNEL: &str = "11111111-2222-4333-8444-555555555555";

fn owner_keys() -> Keys {
    Keys::parse(&"11".repeat(32)).unwrap()
}

fn manager_keys() -> Keys {
    Keys::parse(&"22".repeat(32)).unwrap()
}

fn brokkr_keys() -> Keys {
    Keys::parse(&"33".repeat(32)).unwrap()
}

fn tyr_keys() -> Keys {
    Keys::parse(&"44".repeat(32)).unwrap()
}

fn signed_trigger(
    signer: &Keys,
    channel: &str,
    agent: PublicKey,
    swarm_id: &str,
    roster: &str,
    content: &str,
) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .tag(Tag::parse(["h", channel]).unwrap())
        .tag(Tag::public_key(agent))
        .tag(Tag::parse([SWARM_TAG, swarm_id, roster]).unwrap())
        .sign_with_keys(signer)
        .unwrap()
}

fn make_auth_tag(owner: &Keys, agent: PublicKey) -> String {
    buzz_sdk::nip_oa::compute_auth_tag(owner, &agent, "").unwrap()
}

async fn register_persona(client: kube::Client, owner: &Keys, agent: &Keys) {
    let nsec = agent.secret_key().to_bech32().unwrap();
    let auth = make_auth_tag(owner, agent.public_key());
    let payload = json!({
        "relay_url": RELAY,
        "private_key_nsec": nsec,
        "auth_tag": auth,
        "launch": {
            "command": "codex-acp",
            "args": [],
            "owner_pubkey": owner.public_key().to_hex(),
            "env": {},
            "policy_env": {
                "BUZZ_ACP_SESSION_POLICY": "thread"
            }
        }
    });
    let reg = Registration::new(owner.public_key(), agent.public_key(), payload).unwrap();
    reg.save(client, NAMESPACE).await.unwrap();
}

fn make_manager(cluster: &sandbox_fake::Shared) -> Arc<Manager> {
    let config_json = json!({
        "version": 1,
        "checkpoint_bucket": "bucket",
        "work_account_routing": false,
        "developers": {
            "dev": {
                "owner_pubkey": owner_keys().public_key().to_hex(),
                "namespace": NAMESPACE,
                "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
            }
        }
    });
    let config = ManagerConfig::parse(&config_json.to_string()).unwrap();
    let client = sandbox_fake::client(cluster);
    let enrollment = crate::enroll::tests::offline(Default::default());
    let mut defaults = serde_json::Map::new();
    defaults.insert(
        "image".into(),
        json!(format!(
            "ghcr.io/example/buzz-agent@sha256:{}",
            "a".repeat(64)
        )),
    );
    defaults.insert("inactivity_seconds".into(), json!(7200));
    defaults.insert(
        "pod_options".into(),
        json!({ "active_deadline_seconds": 3600 }),
    );
    let manager =
        Manager::new(manager_keys(), config, client, enrollment).with_sandbox_defaults(defaults);
    Arc::new(manager)
}

async fn send_swarm(
    manager: &Manager,
    signer: &Keys,
    req_id: &str,
    payload: SwarmRequest,
) -> Value {
    let envelope = Envelope::new(Op::Swarm, req_id, serde_json::to_value(payload).unwrap());
    let event = build_request(
        signer,
        &manager.keys().public_key(),
        None,
        &envelope,
        Timestamp::now(),
    )
    .unwrap();
    match manager.admit(&event, Timestamp::now()) {
        Admission::Start { job, .. } => {
            let key = job.key;
            let response = job.work.run(manager).await;
            manager.complete(&key, response.clone(), Timestamp::now());
            response
        }
        Admission::Done { response, .. } => response,
        _ => panic!("unexpected admission variant"),
    }
}

#[tokio::test]
async fn create_add_workers_list_and_cancel_duplicate_personas() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    let tyr = tyr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;
    register_persona(manager.cluster(), &owner, &tyr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let parent = "a".repeat(64);
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some(parent.clone()),
        title: "Parallel fixes".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![
            WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-1",
                    "slice 1",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "brokkr-2".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-2",
                    "slice 2",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "tyr-1".into(),
                agent_pubkey: tyr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    tyr.public_key(),
                    &swarm_id,
                    "tyr-1",
                    "review",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
        ],
    });
    let resp = send_swarm(&manager, &owner, "swarm-create-1", create.clone()).await;
    assert_eq!(resp["ok"], true, "{resp}");
    assert_eq!(resp["swarm"]["workers"].as_array().unwrap().len(), 3);

    // Idempotent replay with same swarm_id succeeds without duplicating workers.
    let replay = send_swarm(&manager, &owner, "swarm-create-replay", create).await;
    assert_eq!(replay["ok"], true, "{replay}");
    assert_eq!(replay["swarm"]["workers"].as_array().unwrap().len(), 3);

    // Dynamically append a 3rd duplicate Brokkr worker while swarm is active.
    let add = SwarmRequest::AddWorkers(AddWorkersRequest {
        swarm_id: swarm_id.clone(),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-3".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-3",
                "slice 3",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let added = send_swarm(&manager, &owner, "swarm-add-1", add).await;
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["swarm"]["workers"].as_array().unwrap().len(), 4);

    // A second independent swarm on the EXACT SAME parent_thread_root is allowed.
    let swarm_id_2 = uuid::Uuid::new_v4().to_string();
    let create_2 = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id_2.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some(parent.clone()),
        title: "Second parallel swarm in same PA thread".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: None,
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id_2,
                "brokkr-1",
                "other task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let resp_2 = send_swarm(&manager, &owner, "swarm-create-2", create_2).await;
    assert_eq!(resp_2["ok"], true, "{resp_2}");

    // List filtered by parent_thread_root returns both swarms.
    let listed = send_swarm(
        &manager,
        &owner,
        "swarm-list-1",
        SwarmRequest::List {
            channel_id: Some(CHANNEL.into()),
            parent_thread_root: Some(parent),
            active_only: true,
            cursor: None,
            limit: None,
        },
    )
    .await;
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["swarms"].as_array().unwrap().len(), 2);

    // Cancel a single worker; swarm remains Active.
    let cancel_one = send_swarm(
        &manager,
        &owner,
        "swarm-cancel-one",
        SwarmRequest::Cancel {
            swarm_id: swarm_id.clone(),
            worker: Some("brokkr-3".into()),
        },
    )
    .await;
    assert_eq!(cancel_one["ok"], true);
    assert_eq!(cancel_one["swarm"]["state"], "active");

    // Cancel entire swarm; transitions to Cancelled and refuses further AddWorkers.
    let cancel_all = send_swarm(
        &manager,
        &owner,
        "swarm-cancel-all",
        SwarmRequest::Cancel {
            swarm_id: swarm_id.clone(),
            worker: None,
        },
    )
    .await;
    assert_eq!(cancel_all["ok"], true);
    assert_eq!(cancel_all["swarm"]["state"], "cancelled");

    let add_after_cancel = send_swarm(
        &manager,
        &owner,
        "swarm-add-after-cancel",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-4".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-4",
                    "late",
                ),
                role: None,
                owned_paths: Vec::new(),
            }],
        }),
    )
    .await;
    assert_eq!(add_after_cancel["ok"], false);
    assert_eq!(add_after_cancel["code"], "swarm_already_finished");
}

#[tokio::test]
async fn scheduler_respects_max_concurrency_and_launches_duplicate_personas() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Three duplicate Brokkrs".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![
            WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-1",
                    "task 1",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "brokkr-2".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-2",
                    "task 2",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "brokkr-3".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-3",
                    "task 3",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
        ],
    });
    let resp = send_swarm(&manager, &owner, "swarm-conc-1", create).await;
    assert_eq!(resp["ok"], true, "{resp}");

    // One scheduler pass should launch exactly 2 of the 3 duplicate Brokkrs
    // (bounded by max_concurrency = 2) and leave brokkr-3 Queued.
    let permits = Arc::new(Semaphore::new(8));
    run_once(&manager, &permits, false).await;

    let stored = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let running: Vec<&str> = stored
        .record
        .workers
        .iter()
        .filter(|w| w.state == WorkerState::Running)
        .map(|w| w.roster_name.as_str())
        .collect();
    let queued: Vec<&str> = stored
        .record
        .workers
        .iter()
        .filter(|w| w.state == WorkerState::Queued)
        .map(|w| w.roster_name.as_str())
        .collect();
    assert_eq!(running.len(), 2, "workers: {:?}", stored.record.workers);
    assert_eq!(queued, vec!["brokkr-3"]);

    // Verify two distinct Sandboxes exist for the exact same Brokkr pubkey.
    let sb_names: Vec<_> = stored
        .record
        .workers
        .iter()
        .filter_map(|w| w.sandbox_name.as_deref())
        .collect();
    assert_eq!(sb_names.len(), 2);
    assert_ne!(sb_names[0], sb_names[1]);

    // Simulate brokkr-1's Sandbox completing and being tombstoned by the reaper.
    {
        let mut guard = cluster.lock().unwrap();
        let sb = guard.sandboxes.get_mut(sb_names[0]).unwrap();
        sb["spec"]["operatingMode"] = json!("Suspended");
        let anns = sb["metadata"]["annotations"].as_object_mut().unwrap();
        anns.insert(
            buzz_backend_kubernetes::lifecycle::LIFECYCLE.into(),
            json!("ended"),
        );
        anns.insert(
            buzz_backend_kubernetes::lifecycle::ENDED_REASON.into(),
            json!("completed"),
        );
        anns.insert(
            buzz_backend_kubernetes::lifecycle::ENDED_AT.into(),
            json!("2026-12-18T00:00:00Z"),
        );
        guard.pods.remove(sb_names[0]);
    }

    // Second scheduler pass reconciles brokkr-1 -> Completed and backfills brokkr-3 -> Running.
    run_once(&manager, &permits, false).await;
    let stored = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let w1 = stored
        .record
        .workers
        .iter()
        .find(|w| w.roster_name == "brokkr-1")
        .unwrap();
    let w3 = stored
        .record
        .workers
        .iter()
        .find(|w| w.roster_name == "brokkr-3")
        .unwrap();
    assert_eq!(w1.state, WorkerState::Completed);
    assert_eq!(w3.state, WorkerState::Running);
    assert_eq!(stored.record.state, SwarmState::Active);

    // Also verify classify_worker detects Completed, pod UID mismatch (replaced),
    // and confirmed Sandbox absence (sandbox_deleted).
    let sb_obj: kube::core::DynamicObject = serde_json::from_value(json!({
        "apiVersion": "agents.x-k8s.io/v1beta1",
        "kind": "Sandbox",
        "metadata": {
            "name": "sb-term",
            "uid": "sb-uid-1",
            "labels": {
                "app.kubernetes.io/managed-by": "buzz-backend-kubernetes",
                "sandbox.voltage.cloud/binding-version": "2"
            },
            "annotations": {
                "sandbox.voltage.cloud/owner-pubkey": owner.public_key().to_hex(),
                "sandbox.voltage.cloud/initial-pod-uid": "pod-uid-1"
            }
        },
        "spec": { "operatingMode": "Running" }
    }))
    .unwrap();
    let pod_obj: k8s_openapi::api::core::v1::Pod = serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "sb-term",
            "uid": "pod-uid-1",
            "ownerReferences": [{
                "apiVersion": "agents.x-k8s.io/v1beta1",
                "kind": "Sandbox",
                "name": "sb-term",
                "uid": "sb-uid-1",
                "controller": true
            }]
        },
        "status": {
            "phase": "Succeeded",
            "containerStatuses": [{
                "name": "agent",
                "ready": false,
                "state": {
                    "terminated": {
                        "exitCode": 0
                    }
                }
            }]
        }
    }))
    .unwrap();
    let outcome = super::scheduler::classify_worker(
        Some(&sb_obj),
        Some(&pod_obj),
        &owner.public_key().to_hex(),
        Some("pod-uid-1"),
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(outcome.state, WorkerState::Completed);

    // Mismatched Pod UID must NOT attribute replacement's Completed to old worker.
    let replaced = super::scheduler::classify_worker(
        Some(&sb_obj),
        Some(&pod_obj),
        &owner.public_key().to_hex(),
        Some("pod-uid-old"),
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(replaced.state, WorkerState::Failed);
    assert_eq!(replaced.error_code.as_deref(), Some("replaced"));

    // Confirmed absent Sandbox classifies as Failed("sandbox_deleted").
    let deleted = super::scheduler::classify_worker(
        None,
        None,
        &owner.public_key().to_hex(),
        Some("pod-uid-1"),
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(deleted.state, WorkerState::Failed);
    assert_eq!(deleted.error_code.as_deref(), Some("sandbox_deleted"));
}

#[tokio::test]
async fn rejects_foreign_trigger_signer_and_unregistered_persona() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let stranger = Keys::generate();
    let brokkr = brokkr_keys();
    let swarm_id = uuid::Uuid::new_v4().to_string();

    // Foreign trigger signer refused.
    let bad_signer = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Forged".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: None,
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &stranger,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "hi",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let resp = send_swarm(&manager, &owner, "swarm-forged", bad_signer).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "swarm_signer_mismatch");

    // Unregistered persona refused.
    let unregistered = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Missing reg".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: None,
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "hi",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let resp = send_swarm(&manager, &owner, "swarm-unreg", unregistered).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "launch_not_registered");
}

#[test]
fn launch_diagnostics_preserve_uncoded_failures_without_granting_retries() {
    let wire = json!({"ok": false, "error": "manager_busy", "retryable": true});
    let status = buzz_session_control::ReplyStatus::from_value(&wire);
    let (refusal, message) = super::scheduler::launch_failure_details(status.as_ref());
    assert_eq!(message, "manager_busy");
    assert!(refusal.is_none());

    let wire = json!({"ok": false, "code": "manager_busy", "error": "capacity reached"});
    let status = buzz_session_control::ReplyStatus::from_value(&wire);
    let (refusal, message) = super::scheduler::launch_failure_details(status.as_ref());
    assert_eq!(message, "capacity reached");
    assert!(refusal.is_some_and(is_retryable_launch_failure));
}

#[test]
fn retryable_classification_and_limits_validation() {
    for (wire, expected) in [
        (json!({"ok": false, "code": "work_account_busy"}), true),
        (
            json!({"ok": false, "code": "work_account_revoked", "retryable": false}),
            false,
        ),
        (
            json!({"ok": false, "code": "work_account_busy", "retryable": false}),
            false,
        ),
        (
            json!({"ok": false, "code": "future_code", "retryable": true}),
            true,
        ),
        (json!({"ok": false, "code": "future_code"}), false),
        (
            json!({"ok": false, "code": "manager_busy", "write_indeterminate": true}),
            false,
        ),
    ] {
        let error = buzz_session_control::ManagerError::from_reply_value(&wire).unwrap();
        assert_eq!(is_retryable_launch_failure(&error), expected, "{wire}");
    }
    let defaults = SwarmLimits::default();
    assert!(defaults.is_valid());
    let summary = format_fan_in_summary(&store::SwarmRecord {
        version: 1,
        swarm_id: "11111111-2222-4333-8444-555555555555".into(),
        owner: owner_keys().public_key(),
        requester: owner_keys().public_key(),
        coder: None,
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some("b".repeat(64)),
        title: "Audit".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::All,
        worker_inactivity_seconds: Some(300),
        initial_spec: None,
        created_at: 100,
        updated_at: 200,
        state: SwarmState::Completed,
        admitted: true,
        cancel_requested: false,
        workers: vec![store::WorkerRecord {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr_keys().public_key(),
            thread_root: "c".repeat(64),
            trigger: signed_trigger(
                &owner_keys(),
                CHANNEL,
                brokkr_keys().public_key(),
                "11111111-2222-4333-8444-555555555555",
                "brokkr-1",
                "x",
            ),
            role: None,
            owned_paths: Vec::new(),
            state: WorkerState::Completed,
            attempts: 1,
            retry_after: 0,
            claim_id: None,
            claim_expires_at: None,
            stop_requested: false,
            sandbox_name: Some("sb-1".into()),
            generation: None,
            pod_uid: None,
            last_error_code: None,
            completion_event_id: None,
            summary_excerpt: Some("[brokkr-1] Done".into()),
            started_at: Some(100),
            finished_at: Some(200),
            each_notified: false,
            pending_each_event: None,
        }],
        parent_summary_event_id: None,
        pending_summary_event: None,
        parent_summary_attempts: 0,
    });
    assert!(summary.contains("Swarm **Audit**"));
    assert!(summary.contains("[brokkr-1]"));
    assert!(summary.contains("buzz://message?channel="));
    let _ = BTreeMap::<String, String>::new();
}

fn make_manager_with_config(cluster: &sandbox_fake::Shared, extra: Value) -> Arc<Manager> {
    let mut cfg = json!({
        "version": 1,
        "checkpoint_bucket": "bucket",
        "work_account_routing": false,
        "developers": {
            "dev": {
                "owner_pubkey": owner_keys().public_key().to_hex(),
                "namespace": NAMESPACE,
                "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf"
            }
        }
    });
    if let (Some(dst), Some(src)) = (cfg.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let config = ManagerConfig::parse(&cfg.to_string()).unwrap();
    let client = sandbox_fake::client(cluster);
    let enrollment = crate::enroll::tests::offline(Default::default());
    let mut defaults = serde_json::Map::new();
    defaults.insert(
        "image".into(),
        json!(format!(
            "ghcr.io/example/buzz-agent@sha256:{}",
            "a".repeat(64)
        )),
    );
    defaults.insert("inactivity_seconds".into(), json!(7200));
    defaults.insert(
        "pod_options".into(),
        json!({ "active_deadline_seconds": 3600 }),
    );
    Arc::new(
        Manager::new(manager_keys(), config, client, enrollment).with_sandbox_defaults(defaults),
    )
}

#[tokio::test]
async fn competing_launch_claims_and_restart_recovery_on_both_sides_of_provider_creation() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Claim and restart".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![
            WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-1",
                    "t1",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "brokkr-2".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-2",
                    "t2",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
        ],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "claim-create", create).await["ok"],
        true
    );

    let dev = manager.developers().next().unwrap();
    let stored = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let w1 = stored.record.workers[0].clone();

    // Two competing claimants race for brokkr-1: strictly one must win!
    let (c1, c2) = tokio::join!(
        super::scheduler::claim_worker_for_launch(&manager, &dev, &stored.record, &w1),
        super::scheduler::claim_worker_for_launch(&manager, &dev, &stored.record, &w1),
    );
    assert_eq!(
        usize::from(c1.is_some()) + usize::from(c2.is_some()),
        1,
        "exactly one competing claimant may win Launching"
    );

    // Side A (restart BEFORE provider created the Sandbox): expire brokkr-1's
    // claim lease and verify reconciler requeues it (and next pass launches it).
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].claim_expires_at = Some(1);
        Ok(true)
    })
    .await
    .unwrap();

    // Side B (restart AFTER provider created the Sandbox): launch brokkr-2
    // normally, then reset its record back to stranded `Launching` while its
    // Sandbox already exists on the cluster; reconciler must adopt it as Running
    // without launching a second Sandbox.
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;
    let after = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.record.workers[0].state, WorkerState::Running);
    assert_eq!(after.record.workers[1].state, WorkerState::Running);

    let w2_sb = after.record.workers[1].sandbox_name.clone().unwrap();
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[1].state = WorkerState::Launching;
        rec.workers[1].claim_id = Some("stranded-claim".into());
        rec.workers[1].claim_expires_at = Some(1);
        Ok(true)
    })
    .await
    .unwrap();

    run_once(&manager, &permits, false).await;
    let adopted = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(adopted.record.workers[1].state, WorkerState::Running);
    assert_eq!(adopted.record.workers[1].claim_id, None);
    assert_eq!(
        adopted.record.workers[1].sandbox_name.as_deref(),
        Some(w2_sb.as_str())
    );
}

#[tokio::test]
async fn cancel_while_launch_is_in_flight_fences_and_stops_sandbox() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Cancel mid-launch".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "cm-create", create).await["ok"],
        true
    );

    let dev = manager.developers().next().unwrap();
    let stored = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let w1 = stored.record.workers[0].clone();

    // 1. Claim worker (simulating launch paused before provider returns).
    let (claim_id, attempts, det_name) =
        super::scheduler::claim_worker_for_launch(&manager, &dev, &stored.record, &w1)
            .await
            .expect("claim must succeed");

    // 2. Cancel while provider creation is paused in flight: must persist
    //    `stop_requested = true` and stay `active` (`stopping: 1`).
    let cancel = send_swarm(
        &manager,
        &owner,
        "cm-cancel",
        SwarmRequest::Cancel {
            swarm_id: swarm_id.clone(),
            worker: None,
        },
    )
    .await;
    assert_eq!(cancel["ok"], true, "{cancel}");
    assert_eq!(cancel["stopping"], 1, "{cancel}");
    assert_eq!(cancel["swarm"]["state"], "active", "{cancel}");

    // 3. Now simulate provider creation finishing and creating the Sandbox.
    let meta = buzz_backend_kubernetes::provider::SwarmMeta {
        swarm_id: swarm_id.clone(),
        worker: w1.roster_name.clone(),
        parent_thread_root: None,
        role: None,
        owned_paths: Vec::new(),
    };
    let start = crate::mobile_launch::Start::swarm(
        owner.public_key(),
        brokkr.public_key(),
        RELAY,
        CHANNEL,
        &w1.thread_root,
        w1.trigger.created_at.as_secs(),
        meta,
    )
    .unwrap();
    let launch = start
        .request(manager.cluster(), NAMESPACE, manager.routing())
        .await;
    let (resp, deployed) = manager
        .run_swarm_launch(
            &dev,
            owner.public_key(),
            brokkr.public_key(),
            launch,
            &stored.record,
            None::<&mut buzz_backend_kubernetes::provider::NoObserver>,
        )
        .await;
    assert_eq!(resp["ok"], true, "{resp}");
    assert!(
        deployed.as_ref().is_some_and(|d| !d.generation.is_empty()),
        "provider must return exact Sandbox generation directly: {deployed:?}"
    );
    assert!(cluster.lock().unwrap().sandboxes.contains_key(&det_name));

    // 4. Late launch completion MUST fence against cancel and suspend the Sandbox.
    //    Because stop_named_generation returns StopState::Ending while the Pod
    //    is draining, `stop_requested` stays true and swarm stays Active until
    //    reconciliation observes Ended/Absent.
    super::scheduler::finalize_worker_launch(
        &manager,
        &dev,
        &stored.record,
        &w1,
        &claim_id,
        attempts,
        &det_name,
        resp,
        deployed,
        None,
    )
    .await;

    let mid_rec = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mid_rec.record.state, SwarmState::Active);
    assert!(mid_rec.record.workers[0].stop_requested);
    assert_eq!(mid_rec.record.workers[0].claim_id, None);
    let sb = cluster
        .lock()
        .unwrap()
        .sandboxes
        .get(&det_name)
        .cloned()
        .unwrap();
    assert_eq!(sb["spec"]["operatingMode"], "Suspended");
    assert_eq!(
        sb["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::LIFECYCLE],
        "ending"
    );

    // Reconciling while still Ending MUST keep stop_requested = true & Active.
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;
    let still_ending = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_ending.record.state, SwarmState::Active);
    assert!(still_ending.record.workers[0].stop_requested);

    // Once the controller/reaper marks the Sandbox Ended, the next tick clears
    // stop_requested and transitions the swarm to Cancelled.
    {
        let mut guard = cluster.lock().unwrap();
        let sb = guard.sandboxes.get_mut(&det_name).unwrap();
        let anns = sb["metadata"]["annotations"].as_object_mut().unwrap();
        anns.insert(
            buzz_backend_kubernetes::lifecycle::LIFECYCLE.into(),
            json!("ended"),
        );
        anns.insert(
            buzz_backend_kubernetes::lifecycle::ENDED_AT.into(),
            json!("2026-12-18T00:00:00Z"),
        );
        guard.pods.remove(&det_name);
    }
    run_once(&manager, &permits, false).await;
    let final_rec = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_rec.record.state, SwarmState::Cancelled);
    assert!(!final_rec.record.workers[0].stop_requested);
}

#[tokio::test]
async fn dispatch_rechecks_private_workers_and_applies_job_binding() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    let tyr = tyr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;
    register_persona(manager.cluster(), &owner, &tyr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let t_brokkr = signed_trigger(
        &owner,
        CHANNEL,
        brokkr.public_key(),
        &swarm_id,
        "brokkr-1",
        "private later",
    );
    let t_tyr = signed_trigger(
        &owner,
        CHANNEL,
        tyr.public_key(),
        &swarm_id,
        "tyr-1",
        "bound job root",
    );
    let tyr_root = t_tyr.id.to_hex();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Policy rechecks".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![
            WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: t_brokkr,
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "tyr-1".into(),
                agent_pubkey: tyr.public_key(),
                trigger: t_tyr,
                role: None,
                owned_paths: Vec::new(),
            },
        ],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "pol-create", create).await["ok"],
        true
    );

    // Plant a malformed controller job-bind Secret for tyr-1's (channel, root)
    // to prove run_swarm_launch executes crate::job_binding::apply.
    let norm_relay = crate::mobile_launch::relay_endpoint(RELAY).unwrap();
    let key = serde_json::to_vec(&(
        "job-bind-v1",
        NAMESPACE,
        tyr.public_key().to_hex(),
        CHANNEL,
        tyr_root.as_str(),
        norm_relay.as_str(),
    ))
    .unwrap();
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&key);
    let bind_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let bind_name = format!("job-bind-{}", &bind_hex[..48]);
    let mut bad_secret = k8s_openapi::api::core::v1::Secret {
        type_: Some("Opaque".into()),
        string_data: Some(BTreeMap::from([(
            "binding.json".into(),
            "{not-json".into(),
        )])),
        ..Default::default()
    };
    bad_secret.metadata.name = Some(bind_name);
    bad_secret.metadata.namespace = Some(NAMESPACE.into());
    kube::Api::<k8s_openapi::api::core::v1::Secret>::namespaced(manager.cluster(), NAMESPACE)
        .create(&kube::api::PostParams::default(), &bad_secret)
        .await
        .unwrap();

    // Restart manager with brokkr newly designated a private worker AND a
    // configured job_controller_pubkey so job_binding::apply runs for tyr-1.
    let dm_chan = uuid::Uuid::new_v4().to_string();
    let brokkr_hex = brokkr.public_key().to_hex();
    let controller = Keys::parse(&"55".repeat(32)).unwrap();
    let restarted = make_manager_with_config(
        &cluster,
        json!({
            "developers": {
                "dev": {
                    "owner_pubkey": owner.public_key().to_hex(),
                    "namespace": NAMESPACE,
                    "profile_secret_arn": "arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/dev/profile-AbCdEf",
                    "job_controller_pubkey": controller.public_key().to_hex()
                }
            },
            "private_workers": {
                brokkr_hex.clone(): {
                    "channel_id": dm_chan,
                    "relay_url": RELAY,
                    "profile_secret_arn": format!("arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/silverbullet/agent/{brokkr_hex}-AbCdEf"),
                    "service_account": format!("silverbullet-{}", &brokkr_hex[..12])
                }
            }
        }),
    );

    let permits = Arc::new(Semaphore::new(4));
    run_once(&restarted, &permits, false).await;

    let stored = store::get(&restarted.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let w_brokkr = &stored.record.workers[0];
    let w_tyr = &stored.record.workers[1];
    assert_eq!(w_brokkr.state, WorkerState::Failed);
    assert_eq!(
        w_brokkr.last_error_code.as_deref(),
        Some("private_worker_denied")
    );
    assert_eq!(w_tyr.state, WorkerState::Failed);
    assert!(
        w_tyr
            .last_error_code
            .as_deref()
            .is_some_and(|c| c.starts_with("job_bind_")),
        "expected job_binding::apply refusal, got {:?}",
        w_tyr.last_error_code
    );
    assert!(
        cluster.lock().unwrap().sandboxes.is_empty(),
        "neither private worker nor invalid job-bound worker may create a Sandbox"
    );
}

#[tokio::test]
async fn create_replay_capacity_race_and_add_replay_after_finish() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager_with_config(
        &cluster,
        json!({
            "swarm_limits": {
                "max_active_swarms_per_owner": 1
            }
        }),
    );
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    // 1. Two distinct creates racing for the single owner capacity slot:
    //    strictly one must succeed and one must fail with swarm_capacity_exceeded.
    let s1 = uuid::Uuid::new_v4().to_string();
    let s2 = uuid::Uuid::new_v4().to_string();
    let c1 = SwarmRequest::Create(CreateRequest {
        swarm_id: s1.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Race 1".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(&owner, CHANNEL, brokkr.public_key(), &s1, "brokkr-1", "a"),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let c2 = SwarmRequest::Create(CreateRequest {
        swarm_id: s2.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Race 2".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(&owner, CHANNEL, brokkr.public_key(), &s2, "brokkr-1", "b"),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let (r1, r2) = tokio::join!(
        send_swarm(&manager, &owner, "race-1", c1.clone()),
        send_swarm(&manager, &owner, "race-2", c2.clone()),
    );
    let oks = usize::from(r1["ok"] == true) + usize::from(r2["ok"] == true);
    assert_eq!(oks, 1, "r1={r1}, r2={r2}");
    let (winner_id, winner_req) = if r1["ok"] == true {
        assert_eq!(r2["code"], "swarm_capacity_exceeded");
        (s1, c1)
    } else {
        assert_eq!(r1["code"], "swarm_capacity_exceeded");
        (s2, c2)
    };

    // 2. Conflicting replay (different max_concurrency) MUST be rejected.
    let SwarmRequest::Create(mut bad_replay) = winner_req.clone() else {
        unreachable!();
    };
    bad_replay.max_concurrency = 3;
    let bad = send_swarm(
        &manager,
        &owner,
        "bad-replay-conc",
        SwarmRequest::Create(bad_replay),
    )
    .await;
    assert_eq!(bad["ok"], false, "{bad}");
    assert_eq!(bad["code"], "swarm_exists");

    // 3. AddWorkers succeeds, then Cancel finishes the swarm; exact replay of
    //    that AddWorkers MUST still succeed (lost-ACK recovery).
    let add_req = SwarmRequest::AddWorkers(AddWorkersRequest {
        swarm_id: winner_id.clone(),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-2".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &winner_id,
                "brokkr-2",
                "added",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "add-1", add_req.clone()).await["ok"],
        true
    );
    // Exact original Create replay still succeeds even after AddWorkers grew workers!
    assert_eq!(
        send_swarm(&manager, &owner, "orig-replay", winner_req).await["ok"],
        true
    );
    // Cancel finishes swarm & frees the owner capacity slot.
    assert_eq!(
        send_swarm(
            &manager,
            &owner,
            "cancel-winner",
            SwarmRequest::Cancel {
                swarm_id: winner_id.clone(),
                worker: None,
            }
        )
        .await["swarm"]["state"],
        "cancelled"
    );
    // Exact replay of AddWorkers after finish succeeds!
    let add_replay = send_swarm(&manager, &owner, "add-replay-after-finish", add_req).await;
    assert_eq!(add_replay["ok"], true, "{add_replay}");
}

#[tokio::test]
async fn fan_in_persists_signed_events_before_send_for_exact_replay() {
    check_fan_in(None).await;
    check_fan_in(Some(Keys::generate().public_key())).await;
}

async fn check_fan_in(coder: Option<PublicKey>) {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let parent = "d".repeat(64);
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some(parent.clone()),
        title: "Idempotent fan-in".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::Each,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "fi-create", create).await["ok"],
        true
    );
    let dev = manager.developers().next().unwrap();
    let (finished, _) = store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.coder = coder;
        rec.workers[0].state = WorkerState::Completed;
        rec.workers[0].finished_at = Some(200);
        rec.workers[0].summary_excerpt = Some("done".into());
        rec.refresh_state(200);
        Ok(true)
    })
    .await
    .unwrap();

    let norm_relay = crate::mobile_launch::relay_endpoint(RELAY).unwrap();
    let reg_name = Registration::name(owner.public_key(), brokkr.public_key(), &norm_relay);
    let reg_secret =
        kube::Api::<k8s_openapi::api::core::v1::Secret>::namespaced(manager.cluster(), NAMESPACE)
            .get(&reg_name)
            .await
            .unwrap();
    let identity =
        crate::mentions::Identity::read(reg_secret, NAMESPACE, owner.public_key(), &norm_relay)
            .unwrap();

    // Persist per-worker Each event before send; calling again after a simulated
    // lost ACK / restart MUST return the exact same signed event ID.
    let (after_each_1, ev_each_1) = super::scheduler::ensure_pending_each_event(
        &manager,
        &dev,
        &finished,
        &finished.workers[0],
        &identity,
        &parent,
    )
    .await
    .unwrap();
    let reloaded = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap()
        .record;
    let (_, ev_each_2) = super::scheduler::ensure_pending_each_event(
        &manager,
        &dev,
        &reloaded,
        &reloaded.workers[0],
        &identity,
        &parent,
    )
    .await
    .unwrap();
    assert_eq!(ev_each_1.id, ev_each_2.id);

    // Same invariant for final aggregated summary event.
    let (_, ev_sum_1) = super::scheduler::ensure_pending_summary_event(
        &manager,
        &dev,
        &after_each_1,
        &identity,
        &parent,
    )
    .await
    .unwrap();
    let reloaded = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap()
        .record;
    let (_, ev_sum_2) = super::scheduler::ensure_pending_summary_event(
        &manager, &dev, &reloaded, &identity, &parent,
    )
    .await
    .unwrap();
    assert_eq!(ev_sum_1.id, ev_sum_2.id);
    for event in [ev_each_1, ev_sum_1] {
        event.verify().unwrap();
        let mentions: Vec<_> = event.tags.public_keys().copied().collect();
        if coder.is_some() {
            assert!(mentions.is_empty());
        } else {
            assert_eq!(mentions, [owner.public_key()]);
        }
    }
}

#[tokio::test]
async fn deleted_sandbox_reconciles_running_worker_and_list_paginates_with_cursor() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    // Create 5 swarms to test cursor pagination + confirmed Sandbox deletion.
    let mut ids = Vec::new();
    for i in 0..5 {
        let sid = uuid::Uuid::new_v4().to_string();
        let req = SwarmRequest::Create(CreateRequest {
            swarm_id: sid.clone(),
            relay_url: RELAY.into(),
            channel_id: CHANNEL.into(),
            parent_thread_root: None,
            title: format!("Swarm {i}"),
            max_concurrency: 1,
            notify_mode: NotifyMode::None,
            worker_inactivity_seconds: Some(300),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &sid,
                    "brokkr-1",
                    &format!("task {i}"),
                ),
                role: None,
                owned_paths: Vec::new(),
            }],
        });
        assert_eq!(
            send_swarm(&manager, &owner, &format!("pg-{i}"), req).await["ok"],
            true
        );
        ids.push(sid);
    }

    // Launch all 5 workers, then delete swarm 0's Sandbox directly from cluster.
    let permits = Arc::new(Semaphore::new(8));
    run_once(&manager, &permits, false).await;
    let s0 = store::get(&manager.cluster(), NAMESPACE, &ids[0])
        .await
        .unwrap()
        .unwrap();
    let sb0 = s0.record.workers[0].sandbox_name.clone().unwrap();
    assert_eq!(s0.record.workers[0].state, WorkerState::Running);
    cluster.lock().unwrap().sandboxes.remove(&sb0);

    run_once(&manager, &permits, false).await;
    let s0_after = store::get(&manager.cluster(), NAMESPACE, &ids[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s0_after.record.workers[0].state, WorkerState::Failed);
    assert_eq!(
        s0_after.record.workers[0].last_error_code.as_deref(),
        Some("sandbox_deleted")
    );

    // Paginate List with limit=2 and verify every swarm is returned once with
    // stable cursor and bounded response size.
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let resp = send_swarm(
            &manager,
            &owner,
            &format!("page-{pages}"),
            SwarmRequest::List {
                channel_id: None,
                parent_thread_root: None,
                active_only: false,
                cursor: cursor.clone(),
                limit: Some(2),
            },
        )
        .await;
        assert_eq!(resp["ok"], true, "{resp}");
        assert!(
            serde_json::to_string(&resp).unwrap().len()
                <= buzz_session_control::swarm::MAX_LIST_RESPONSE_BYTES
        );
        let batch = resp["swarms"].as_array().unwrap();
        assert!(batch.len() <= 2);
        for item in batch {
            seen.push(item["swarm_id"].as_str().unwrap().to_owned());
        }
        cursor = resp["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    seen.sort();
    let mut expected = ids;
    expected.sort();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn interrupted_bind_requeues_and_finishes_secret_creation() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Interrupted bind".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "ib-create", create).await["ok"],
        true
    );

    // 1. Run a real launch once to obtain an authentic fingerprinted Sandbox,
    //    then strip its bound credentials Secret, Pod, and `initial-pod-uid`
    //    annotation to reproduce the EXACT state of a crash between Sandbox
    //    creation and bound Secret creation (`LifecycleState::Binding`).
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;

    let launched = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(launched.record.workers[0].state, WorkerState::Running);
    let det_name = launched.record.workers[0].sandbox_name.clone().unwrap();

    let bound_secret_name = {
        let mut guard = cluster.lock().unwrap();
        let sb = guard.sandboxes.get_mut(&det_name).unwrap();
        let secret_name = sb["spec"]["podTemplate"]["spec"]["containers"][0]["envFrom"][0]
            ["secretRef"]["name"]
            .as_str()
            .expect("Sandbox podTemplate must reference bound credentials Secret")
            .to_owned();
        sb["metadata"]["annotations"]
            .as_object_mut()
            .unwrap()
            .remove(buzz_backend_kubernetes::lifecycle::INITIAL_POD);
        assert!(
            guard.secrets.remove(&secret_name).is_some(),
            "bound credentials Secret {secret_name} must exist before stripping"
        );
        secret_name
    };

    // Reset worker back to `Launching` with an expired claim lease (simulating
    // a manager restart before completing bind / writing the bound Secret).
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].state = WorkerState::Launching;
        rec.workers[0].claim_id = Some("crashed-mid-bind".into());
        rec.workers[0].claim_expires_at = Some(1);
        rec.workers[0].pod_uid = None;
        rec.workers[0].started_at = None;
        Ok(true)
    })
    .await
    .unwrap();

    // Reconcile + dispatch MUST NOT adopt the unbound Sandbox as Running; it
    // must requeue and re-run idempotent deploy so the bound Secret is recreated!
    run_once(&manager, &permits, false).await;

    let after = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.record.workers[0].state,
        WorkerState::Running,
        "worker: {:?}",
        after.record.workers[0]
    );
    assert!(
        cluster
            .lock()
            .unwrap()
            .secrets
            .contains_key(&bound_secret_name),
        "idempotent recovery deploy must recreate the missing bound credentials Secret {bound_secret_name}"
    );
}

#[tokio::test]
async fn delayed_stop_retry_does_not_suspend_newer_generation() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Generation fence".into(),
        max_concurrency: 1,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "gen-create", create).await["ok"],
        true
    );
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;

    let running = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let sb_name = running.record.workers[0].sandbox_name.clone().unwrap();
    let old_gen = running.record.workers[0]
        .generation
        .clone()
        .expect("launch must record generation");

    // Simulate a pending stop for old_gen while a newer generation has already
    // replaced the same-name Sandbox (e.g. human follow-up recovery).
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.cancel_requested = true;
        rec.workers[0].state = WorkerState::Cancelled;
        rec.workers[0].stop_requested = true;
        rec.workers[0].generation = Some(old_gen.clone());
        rec.refresh_state(Timestamp::now().as_secs());
        Ok(true)
    })
    .await
    .unwrap();
    {
        let mut guard = cluster.lock().unwrap();
        let sb = guard.sandboxes.get_mut(&sb_name).unwrap();
        sb["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::GENERATION] =
            json!("gen-newer-replacement");
        sb["spec"]["operatingMode"] = json!("Running");
    }

    run_once(&manager, &permits, false).await;

    let after = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.record.state, SwarmState::Cancelled);
    assert!(!after.record.workers[0].stop_requested);
    // Newer generation Sandbox MUST remain Running (not suspended!).
    let sb = cluster
        .lock()
        .unwrap()
        .sandboxes
        .get(&sb_name)
        .cloned()
        .unwrap();
    assert_eq!(sb["spec"]["operatingMode"], "Running");
    assert_eq!(
        sb["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::GENERATION],
        "gen-newer-replacement"
    );
}

#[tokio::test]
async fn live_slot_reservation_survives_competing_create_and_replay_survives_default_change() {
    let cluster = sandbox_fake::Shared::default();
    let manager_a = make_manager_with_config(
        &cluster,
        json!({
            "swarm_limits": {
                "max_active_swarms_per_owner": 1,
                "max_concurrency": 6,
                "default_worker_inactivity_secs": 300
            }
        }),
    );
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager_a.cluster(), &owner, &brokkr).await;

    // 1. Reserve slot for A and PAUSE before creating A's Secret. Competing B
    //    MUST receive swarm_capacity_exceeded and MUST NOT evict A's pending slot.
    let swarm_a = uuid::Uuid::new_v4().to_string();
    let swarm_b = uuid::Uuid::new_v4().to_string();
    store::reserve_owner_slot(
        &manager_a.cluster(),
        NAMESPACE,
        owner.public_key(),
        &swarm_a,
        1,
    )
    .await
    .unwrap();
    let create_b = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_b.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Competing B".into(),
        max_concurrency: 8,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: None,
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_b,
                "brokkr-1",
                "b",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    let blocked = send_swarm(&manager_a, &owner, "b-blocked", create_b.clone()).await;
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert_eq!(blocked["code"], "swarm_capacity_exceeded");
    assert!(store::is_owner_slot_held(
        &manager_a.cluster(),
        NAMESPACE,
        owner.public_key(),
        &swarm_a
    )
    .await
    .unwrap());

    // 2. Expire A's pending reservation lease -> now B CAN prune stale A and succeed.
    {
        let mut guard = cluster.lock().unwrap();
        let idx_name = store::SwarmRecord::owner_index_secret_name(owner.public_key());
        let sec = guard.secrets.get_mut(&idx_name).unwrap();
        let stale = json!({
            "version": 1,
            "owner": owner.public_key().to_hex(),
            "entries": [{ "swarm_id": swarm_a, "reserved_at": 1, "token": "tok-a", "admitted": false }]
        });
        use base64::Engine;
        sec["data"]["slots.json"] =
            json!(base64::engine::general_purpose::STANDARD.encode(stale.to_string()));
    }
    let ok_b = send_swarm(&manager_a, &owner, "b-ok", create_b.clone()).await;
    assert_eq!(ok_b["ok"], true, "{ok_b}");

    // 3. Restart manager with DIFFERENT defaults (inactivity 600, max_concurrency 4)
    //    and replay the exact same CreateRequest B -> MUST succeed!
    let manager_b = make_manager_with_config(
        &cluster,
        json!({
            "swarm_limits": {
                "max_active_swarms_per_owner": 1,
                "max_concurrency": 4,
                "default_worker_inactivity_secs": 600
            }
        }),
    );
    let replay_b = send_swarm(&manager_b, &owner, "b-replay-after-defaults", create_b).await;
    assert_eq!(replay_b["ok"], true, "{replay_b}");
}

#[tokio::test]
async fn reclamation_vs_creator_commit_is_strictly_linearizable() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager_with_config(
        &cluster,
        json!({
            "swarm_limits": {
                "max_active_swarms_per_owner": 1
            }
        }),
    );
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    // Interleaving 1: A reserves the sole slot, lease expires, B reads A's
    // expired reservation and pauses RIGHT BEFORE `api.replace`. While B is
    // paused, A creates its unadmitted Secret AND commits its slot (CAS write
    // advancing resourceVersion). When B resumes its stale replace, it MUST
    // conflict, reload, see A admitted, and fail with CapacityExceeded!
    let swarm_a = uuid::Uuid::new_v4().to_string();
    let swarm_b = uuid::Uuid::new_v4().to_string();
    let res_a = store::reserve_owner_slot(
        &manager.cluster(),
        NAMESPACE,
        owner.public_key(),
        &swarm_a,
        1,
    )
    .await
    .unwrap();
    // Expire A's reservation lease without touching its token.
    {
        let mut guard = cluster.lock().unwrap();
        let idx_name = store::SwarmRecord::owner_index_secret_name(owner.public_key());
        let sec = guard.secrets.get_mut(&idx_name).unwrap();
        let stale = json!({
            "version": 1,
            "owner": owner.public_key().to_hex(),
            "entries": [{
                "swarm_id": swarm_a,
                "reserved_at": 1,
                "token": res_a.token,
                "admitted": false
            }]
        });
        use base64::Engine;
        sec["data"]["slots.json"] =
            json!(base64::engine::general_purpose::STANDARD.encode(stale.to_string()));
    }

    let client_for_a = manager.cluster();
    let swarm_a_clone = swarm_a.clone();
    let token_a = res_a.token.clone();
    let owner_pk = owner.public_key();
    let brokkr_pk = brokkr.public_key();
    let trigger_a = signed_trigger(&owner, CHANNEL, brokkr_pk, &swarm_a, "brokkr-1", "a");
    let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_ran_clone = Arc::clone(&hook_ran);

    let b_res = store::reserve_owner_slot_with_hook(
        &manager.cluster(),
        NAMESPACE,
        owner_pk,
        &swarm_b,
        1,
        move || {
            let ran = hook_ran_clone.swap(true, std::sync::atomic::Ordering::SeqCst);
            let client = client_for_a.clone();
            let sid = swarm_a_clone.clone();
            let tok = token_a.clone();
            let trig = trigger_a.clone();
            Box::pin(async move {
                if ran {
                    return;
                }
                // A resumes while B is paused right before replacing the index!
                let now = Timestamp::now().as_secs();
                let rec = store::SwarmRecord {
                    version: 1,
                    swarm_id: sid.clone(),
                    owner: owner_pk,
                    requester: owner_pk,
                    coder: None,
                    relay_url: RELAY.into(),
                    channel_id: CHANNEL.into(),
                    parent_thread_root: None,
                    title: "Swarm A".into(),
                    max_concurrency: 1,
                    notify_mode: NotifyMode::None,
                    worker_inactivity_seconds: Some(300),
                    initial_spec: None,
                    created_at: now,
                    updated_at: now,
                    state: SwarmState::Active,
                    admitted: false,
                    cancel_requested: false,
                    workers: vec![store::WorkerRecord {
                        roster_name: "brokkr-1".into(),
                        agent_pubkey: brokkr_pk,
                        thread_root: trig.id.to_hex(),
                        trigger: trig,
                        role: None,
                        owned_paths: Vec::new(),
                        state: WorkerState::Queued,
                        attempts: 0,
                        retry_after: 0,
                        claim_id: None,
                        claim_expires_at: None,
                        stop_requested: false,
                        sandbox_name: None,
                        generation: None,
                        pod_uid: None,
                        last_error_code: None,
                        completion_event_id: None,
                        summary_excerpt: None,
                        started_at: None,
                        finished_at: None,
                        each_notified: false,
                        pending_each_event: None,
                    }],
                    parent_summary_event_id: None,
                    pending_summary_event: None,
                    parent_summary_attempts: 0,
                };
                store::create(&client, NAMESPACE, &rec).await.unwrap();
                let committed = store::commit_owner_slot(&client, NAMESPACE, owner_pk, &sid, &tok)
                    .await
                    .unwrap();
                assert!(committed, "A must win CAS commit while B is paused");
            })
        },
    )
    .await;
    assert_eq!(
        b_res,
        Err(store::StoreError::CapacityExceeded),
        "B MUST fail CapacityExceeded after A commits the slot"
    );

    // Interleaving 2: an unadmitted Secret whose reservation was NOT committed
    // is NEVER dispatched by the scheduler.
    let swarm_unadmitted = uuid::Uuid::new_v4().to_string();
    let now = Timestamp::now().as_secs();
    let trig_u = signed_trigger(
        &owner,
        CHANNEL,
        brokkr_pk,
        &swarm_unadmitted,
        "brokkr-1",
        "u",
    );
    let rec_u = store::SwarmRecord {
        version: 1,
        swarm_id: swarm_unadmitted.clone(),
        owner: owner_pk,
        requester: owner_pk,
        coder: None,
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Unadmitted".into(),
        max_concurrency: 1,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        initial_spec: None,
        created_at: now,
        updated_at: now,
        state: SwarmState::Active,
        admitted: false,
        cancel_requested: false,
        workers: vec![store::WorkerRecord {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr_pk,
            thread_root: trig_u.id.to_hex(),
            trigger: trig_u,
            role: None,
            owned_paths: Vec::new(),
            state: WorkerState::Queued,
            attempts: 0,
            retry_after: 0,
            claim_id: None,
            claim_expires_at: None,
            stop_requested: false,
            sandbox_name: None,
            generation: None,
            pod_uid: None,
            last_error_code: None,
            completion_event_id: None,
            summary_excerpt: None,
            started_at: None,
            finished_at: None,
            each_notified: false,
            pending_each_event: None,
        }],
        parent_summary_event_id: None,
        pending_summary_event: None,
        parent_summary_attempts: 0,
    };
    store::create(&manager.cluster(), NAMESPACE, &rec_u)
        .await
        .unwrap();
    // Trying to commit an evicted/unknown token returns Ok(false).
    assert!(!store::commit_owner_slot(
        &manager.cluster(),
        NAMESPACE,
        owner_pk,
        &swarm_unadmitted,
        "evicted-token"
    )
    .await
    .unwrap());
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;
    let after_u = store::get(&manager.cluster(), NAMESPACE, &swarm_unadmitted)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_u.record.workers[0].state,
        WorkerState::Queued,
        "scheduler must never dispatch workers for an unadmitted swarm"
    );
}

#[tokio::test]
async fn missing_generation_cancel_never_suspends_replacement_sandbox() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Missing gen fence".into(),
        max_concurrency: 1,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: signed_trigger(
                &owner,
                CHANNEL,
                brokkr.public_key(),
                &swarm_id,
                "brokkr-1",
                "task",
            ),
            role: None,
            owned_paths: Vec::new(),
        }],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "mg-create", create).await["ok"],
        true
    );
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;

    let running = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let sb_name = running.record.workers[0].sandbox_name.clone().unwrap();
    assert!(
        running.record.workers[0].generation.is_some(),
        "normal launch must persist generation directly from provider"
    );

    // Simulate a legacy/unrecorded generation (`generation: None`) followed by
    // a same-name replacement Sandbox (carrying RECOVERED_FROM from a recovery).
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].generation = None;
        Ok(true)
    })
    .await
    .unwrap();
    {
        let mut guard = cluster.lock().unwrap();
        let sb = guard.sandboxes.get_mut(&sb_name).unwrap();
        let anns = sb["metadata"]["annotations"].as_object_mut().unwrap();
        anns.insert(
            buzz_backend_kubernetes::lifecycle::GENERATION.into(),
            json!("gen-recovered-replacement"),
        );
        anns.insert(
            buzz_backend_kubernetes::lifecycle::RECOVERED_FROM.into(),
            json!("gen-original"),
        );
        sb["spec"]["operatingMode"] = json!("Running");
    }

    // Cancel MUST NOT issue an unfenced stop and MUST leave replacement Running!
    let cancel = send_swarm(
        &manager,
        &owner,
        "mg-cancel",
        SwarmRequest::Cancel {
            swarm_id: swarm_id.clone(),
            worker: None,
        },
    )
    .await;
    assert_eq!(cancel["ok"], true, "{cancel}");
    run_once(&manager, &permits, false).await;

    let sb = cluster
        .lock()
        .unwrap()
        .sandboxes
        .get(&sb_name)
        .cloned()
        .unwrap();
    assert_eq!(
        sb["spec"]["operatingMode"], "Running",
        "cancel with missing generation must NEVER suspend a replacement Sandbox"
    );
    assert_eq!(
        sb["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::GENERATION],
        "gen-recovered-replacement"
    );
}

#[tokio::test]
async fn admission_cleanup_paused_before_retire_never_deletes_committed_swarm() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let owner_pk = owner.public_key();
    let brokkr_pk = brokkr.public_key();
    let res = store::reserve_owner_slot(&manager.cluster(), NAMESPACE, owner_pk, &swarm_id, 4)
        .await
        .unwrap();

    // Expire pending reservation timestamp and write an unpublished Secret
    // (`admitted: false`, `created_at: 1`) so cleanup considers it expired.
    {
        let mut guard = cluster.lock().unwrap();
        let idx_name = store::SwarmRecord::owner_index_secret_name(owner_pk);
        let sec = guard.secrets.get_mut(&idx_name).unwrap();
        let stale = json!({
            "version": 1,
            "owner": owner_pk.to_hex(),
            "entries": [{
                "swarm_id": swarm_id,
                "reserved_at": 1,
                "token": res.token,
                "admitted": false
            }]
        });
        use base64::Engine;
        sec["data"]["slots.json"] =
            json!(base64::engine::general_purpose::STANDARD.encode(stale.to_string()));
    }
    let trig = signed_trigger(&owner, CHANNEL, brokkr_pk, &swarm_id, "brokkr-1", "a");
    let rec = store::SwarmRecord {
        version: 1,
        swarm_id: swarm_id.clone(),
        owner: owner_pk,
        requester: owner_pk,
        coder: None,
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Cleanup race".into(),
        max_concurrency: 1,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        initial_spec: None,
        created_at: 1,
        updated_at: 1,
        state: SwarmState::Active,
        admitted: false,
        cancel_requested: false,
        workers: vec![store::WorkerRecord {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr_pk,
            thread_root: trig.id.to_hex(),
            trigger: trig,
            role: None,
            owned_paths: Vec::new(),
            state: WorkerState::Queued,
            attempts: 0,
            retry_after: 0,
            claim_id: None,
            claim_expires_at: None,
            stop_requested: false,
            sandbox_name: None,
            generation: None,
            pod_uid: None,
            last_error_code: None,
            completion_event_id: None,
            summary_excerpt: None,
            started_at: None,
            finished_at: None,
            each_notified: false,
            pending_each_event: None,
        }],
        parent_summary_event_id: None,
        pending_summary_event: None,
        parent_summary_attempts: 0,
    };
    let stored = store::create(&manager.cluster(), NAMESPACE, &rec)
        .await
        .unwrap();
    let stale_uid = stored.secret.metadata.uid.clone();
    let stale_rv = stored.secret.metadata.resource_version.clone();

    // Pause cleanup RIGHT AFTER its pending-index read; let the creator finish
    // commit_owner_slot + promote `admitted = true`; then resume cleanup!
    let dev = manager.developers().next().unwrap();
    let client_for_creator = manager.cluster();
    let sid_clone = swarm_id.clone();
    let tok_clone = res.token.clone();
    let now = Timestamp::now().as_secs();
    let result = super::scheduler::reconcile_unadmitted_swarm_with_hook(
        &manager,
        &dev,
        stored,
        now,
        move || {
            let client = client_for_creator.clone();
            let sid = sid_clone.clone();
            let tok = tok_clone.clone();
            Box::pin(async move {
                assert!(
                    store::commit_owner_slot(&client, NAMESPACE, owner_pk, &sid, &tok)
                        .await
                        .unwrap()
                );
                let (promoted, _) = store::update_cas(&client, NAMESPACE, &sid, |r| {
                    r.admitted = true;
                    Ok(true)
                })
                .await
                .unwrap();
                assert!(promoted.admitted);
            })
        },
    )
    .await;

    // Cleanup MUST preserve/promote the committed swarm and NEVER delete it.
    assert!(result.is_some(), "cleanup must preserve committed swarm");
    let still_present = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .expect("committed swarm Secret must still exist");
    assert!(still_present.record.admitted);

    // Even a direct preconditioned delete using the stale pre-promotion
    // resourceVersion MUST be rejected by Kubernetes preconditions!
    assert!(
        !store::delete_swarm_secret_preconditioned(
            &manager.cluster(),
            NAMESPACE,
            &swarm_id,
            stale_uid,
            stale_rv
        )
        .await
    );
    assert!(store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn replacement_then_reconcile_then_cancel_never_suspends_replacement() {
    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = brokkr_keys();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    // Two workers in one swarm:
    // - brokkr-1: Running with generation: None -> replaced -> reconcile -> cancel
    // - brokkr-2: stranded Launching with generation: None -> replaced -> reconcile -> cancel
    let swarm_id = uuid::Uuid::new_v4().to_string();
    let create = SwarmRequest::Create(CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Reconcile replacement safety".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![
            WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-1",
                    "running worker",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
            WorkerSpec {
                roster_name: "brokkr-2".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-2",
                    "stranded launching worker",
                ),
                role: None,
                owned_paths: Vec::new(),
            },
        ],
    });
    assert_eq!(
        send_swarm(&manager, &owner, "rr-create", create).await["ok"],
        true
    );
    let permits = Arc::new(Semaphore::new(4));
    run_once(&manager, &permits, false).await;

    let launched = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    let sb1 = launched.record.workers[0].sandbox_name.clone().unwrap();
    let sb2 = launched.record.workers[1].sandbox_name.clone().unwrap();

    // Clear recorded generations on both workers; set brokkr-2 back to stranded
    // Launching with expired lease; replace both Sandboxes with recovered ones.
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].generation = None;
        rec.workers[1].state = WorkerState::Launching;
        rec.workers[1].generation = None;
        rec.workers[1].pod_uid = None;
        rec.workers[1].claim_id = Some("stranded".into());
        rec.workers[1].claim_expires_at = Some(1);
        Ok(true)
    })
    .await
    .unwrap();
    {
        let mut guard = cluster.lock().unwrap();
        for (sb_name, new_gen) in [(&sb1, "gen-repl-1"), (&sb2, "gen-repl-2")] {
            let sb = guard.sandboxes.get_mut(sb_name).unwrap();
            let anns = sb["metadata"]["annotations"].as_object_mut().unwrap();
            anns.insert(
                buzz_backend_kubernetes::lifecycle::GENERATION.into(),
                json!(new_gen),
            );
            anns.insert(
                buzz_backend_kubernetes::lifecycle::RECOVERED_FROM.into(),
                json!("gen-orig"),
            );
            sb["spec"]["operatingMode"] = json!("Running");
        }
    }

    // 1. Reconcile FIRST (before cancel): MUST NOT adopt or save replacement's
    //    generation for either Running or stranded Launching workers!
    run_once(&manager, &permits, false).await;
    let after_reconcile = store::get(&manager.cluster(), NAMESPACE, &swarm_id)
        .await
        .unwrap()
        .unwrap();
    for w in &after_reconcile.record.workers {
        assert_eq!(
            w.state,
            WorkerState::Failed,
            "worker {} must be marked Failed(replaced), not adopted: {w:?}",
            w.roster_name
        );
        assert_eq!(w.last_error_code.as_deref(), Some("replaced"));
        assert_eq!(
            w.generation, None,
            "reconciler must NEVER save a replacement's generation on {}",
            w.roster_name
        );
    }

    // 2. Cancel + reconcile again: BOTH replacement Sandboxes MUST stay Running!
    let cancel = send_swarm(
        &manager,
        &owner,
        "rr-cancel",
        SwarmRequest::Cancel {
            swarm_id: swarm_id.clone(),
            worker: None,
        },
    )
    .await;
    assert_eq!(cancel["ok"], true, "{cancel}");
    run_once(&manager, &permits, false).await;

    let guard = cluster.lock().unwrap();
    for (sb_name, expected_gen) in [(&sb1, "gen-repl-1"), (&sb2, "gen-repl-2")] {
        let sb = guard.sandboxes.get(sb_name).unwrap();
        assert_eq!(
            sb["spec"]["operatingMode"], "Running",
            "replacement Sandbox {sb_name} must remain Running after reconcile + cancel"
        );
        assert_eq!(
            sb["metadata"]["annotations"][buzz_backend_kubernetes::lifecycle::GENERATION],
            expected_gen
        );
    }
}

#[tokio::test]
async fn builder_owned_paths_enforced_across_create_add_and_release_on_completion() {
    use buzz_session_control::swarm::WorkerRole;

    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = Keys::generate();
    let tyr = Keys::generate();
    register_persona(manager.cluster(), &owner, &brokkr).await;
    register_persona(manager.cluster(), &owner, &tyr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();

    // 1. Create with overlapping builders is rejected at admission.
    let bad_create = send_swarm(
        &manager,
        &owner,
        "own-bad-create",
        SwarmRequest::Create(CreateRequest {
            swarm_id: swarm_id.clone(),
            relay_url: RELAY.into(),
            channel_id: CHANNEL.into(),
            parent_thread_root: None,
            title: "Overlap test".into(),
            max_concurrency: 2,
            notify_mode: NotifyMode::None,
            worker_inactivity_seconds: Some(300),
            workers: vec![
                WorkerSpec {
                    roster_name: "brokkr-1".into(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: signed_trigger(
                        &owner,
                        CHANNEL,
                        brokkr.public_key(),
                        &swarm_id,
                        "brokkr-1",
                        "a",
                    ),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["./crates/a/".into()],
                },
                WorkerSpec {
                    roster_name: "brokkr-2".into(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: signed_trigger(
                        &owner,
                        CHANNEL,
                        brokkr.public_key(),
                        &swarm_id,
                        "brokkr-2",
                        "b",
                    ),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/a/src/lib.rs".into()],
                },
            ],
        }),
    )
    .await;
    assert_eq!(bad_create["code"], "swarm_invalid", "{bad_create}");

    // 2. Create with one builder owning `crates/a`.
    let created = send_swarm(
        &manager,
        &owner,
        "own-create",
        SwarmRequest::Create(CreateRequest {
            swarm_id: swarm_id.clone(),
            relay_url: RELAY.into(),
            channel_id: CHANNEL.into(),
            parent_thread_root: None,
            title: "Disjoint test".into(),
            max_concurrency: 3,
            notify_mode: NotifyMode::None,
            worker_inactivity_seconds: Some(300),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-1",
                    "a",
                ),
                role: Some(WorkerRole::Builder),
                owned_paths: vec!["./crates/a/".into()],
            }],
        }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["swarm"]["workers"][0]["role"], "builder");
    assert_eq!(
        created["swarm"]["workers"][0]["owned_paths"],
        json!(["crates/a"])
    );

    // 3. AddWorkers with another builder overlapping `crates/a` fails with swarm_overlapping_paths.
    let bad_add = send_swarm(
        &manager,
        &owner,
        "own-bad-add",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-2".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-2",
                    "b",
                ),
                role: Some(WorkerRole::Builder),
                owned_paths: vec!["crates/a/src/main.rs".into()],
            }],
        }),
    )
    .await;
    assert_eq!(bad_add["code"], "swarm_overlapping_paths", "{bad_add}");

    // 4. AddWorkers with a read-only verifier on `crates/a` and a disjoint builder on `crates/b` succeeds.
    let ok_add = send_swarm(
        &manager,
        &owner,
        "own-ok-add",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![
                WorkerSpec {
                    roster_name: "tyr-1".into(),
                    agent_pubkey: tyr.public_key(),
                    trigger: signed_trigger(
                        &owner,
                        CHANNEL,
                        tyr.public_key(),
                        &swarm_id,
                        "tyr-1",
                        "verify",
                    ),
                    role: Some(WorkerRole::Verifier),
                    owned_paths: vec!["crates/a".into()],
                },
                WorkerSpec {
                    roster_name: "brokkr-2".into(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: signed_trigger(
                        &owner,
                        CHANNEL,
                        brokkr.public_key(),
                        &swarm_id,
                        "brokkr-2",
                        "b",
                    ),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/b".into()],
                },
            ],
        }),
    )
    .await;
    assert_eq!(ok_add["ok"], true, "{ok_add}");

    // 5. While `brokkr-1` still has `stop_requested = true` (unconfirmed shutdown),
    //    it retains ownership and blocks a replacement builder on `crates/a`.
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].state = WorkerState::Running;
        rec.workers[0].stop_requested = true;
        Ok(true)
    })
    .await
    .unwrap();
    let blocked_while_stopping = send_swarm(
        &manager,
        &owner,
        "own-stopping-add",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-3".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-3",
                    "too early",
                ),
                role: Some(WorkerRole::Builder),
                owned_paths: vec!["crates/a/src/lib.rs".into()],
            }],
        }),
    )
    .await;
    assert_eq!(
        blocked_while_stopping["code"], "swarm_overlapping_paths",
        "{blocked_while_stopping}"
    );

    // 6. Once `brokkr-1` reaches confirmed terminal state (`!stop_requested`),
    //    a new builder may claim `crates/a`.
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.workers[0].state = WorkerState::Cancelled;
        rec.workers[0].stop_requested = false;
        Ok(true)
    })
    .await
    .unwrap();
    let reused_add = send_swarm(
        &manager,
        &owner,
        "own-reuse-add",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-3".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "brokkr-3",
                    "follow-up",
                ),
                role: Some(WorkerRole::Builder),
                owned_paths: vec!["crates/a/src/lib.rs".into()],
            }],
        }),
    )
    .await;
    assert_eq!(reused_add["ok"], true, "{reused_add}");
}

#[tokio::test]
async fn swarm_detail_response_bounded_across_incremental_adds() {
    use buzz_session_control::swarm::{WorkerRole, MAX_DETAIL_RESPONSE_BYTES};

    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = Keys::generate();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let big_paths = |prefix: &str| -> Vec<String> {
        (0..32)
            .map(|i| format!("{prefix}/p{i:02}/{}", "x".repeat(235)))
            .collect()
    };

    let created = send_swarm(
        &manager,
        &owner,
        "size-create",
        SwarmRequest::Create(CreateRequest {
            swarm_id: swarm_id.clone(),
            relay_url: RELAY.into(),
            channel_id: CHANNEL.into(),
            parent_thread_root: None,
            title: "Bounded detail".into(),
            max_concurrency: 2,
            notify_mode: NotifyMode::None,
            worker_inactivity_seconds: Some(300),
            workers: vec![WorkerSpec {
                roster_name: "w-0".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id,
                    "w-0",
                    "task 0",
                ),
                role: Some(WorkerRole::Builder),
                owned_paths: big_paths("w0"),
            }],
        }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");

    let mut admitted_rosters = vec!["w-0".to_owned()];
    let mut rejected = false;
    for idx in 1..=10 {
        // Mark previously admitted workers as Running with runtime IDs already
        // populated so AddWorkers exercises the reserve for completion_event_id,
        // last_error_code, finished_at, and summary_excerpt on active workers.
        store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
            for (i, w) in rec.workers.iter_mut().enumerate() {
                if w.sandbox_name.is_none() {
                    w.state = WorkerState::Running;
                    w.sandbox_name = Some(format!("buzz-agent-0123456789ab-{i:012}"));
                    w.generation = Some(format!("gen-{i:032}"));
                    w.pod_uid = Some(uuid::Uuid::new_v4().to_string());
                    w.started_at = Some(1_700_000_000);
                }
            }
            Ok(true)
        })
        .await
        .unwrap();
        let roster = format!("w-{idx}");
        let resp = send_swarm(
            &manager,
            &owner,
            &format!("size-add-{idx}"),
            SwarmRequest::AddWorkers(AddWorkersRequest {
                swarm_id: swarm_id.clone(),
                workers: vec![WorkerSpec {
                    roster_name: roster.clone(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: signed_trigger(
                        &owner,
                        CHANNEL,
                        brokkr.public_key(),
                        &swarm_id,
                        &roster,
                        "task",
                    ),
                    role: Some(WorkerRole::Builder),
                    owned_paths: big_paths(&format!("w{idx}")),
                }],
            }),
        )
        .await;
        if resp["ok"] != true {
            assert_eq!(resp["code"], "swarm_too_large", "{resp}");
            rejected = true;
            break;
        }
        admitted_rosters.push(roster);
    }
    assert!(rejected, "expected incremental adds to hit swarm_too_large");

    // Even after every admitted worker finishes with a worst-case 240 four-byte
    // UTF-8 summary excerpt and runtime IDs, Status must stay strictly under
    // MAX_DETAIL_RESPONSE_BYTES and MAX_PLAINTEXT_BYTES.
    let worst_excerpt = "🦀".repeat(240);
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        for (i, w) in rec.workers.iter_mut().enumerate() {
            w.state = WorkerState::Completed;
            w.sandbox_name = Some(format!("buzz-agent-0123456789ab-{i:012}"));
            w.generation = Some(format!("gen-{i:032}"));
            w.pod_uid = Some(uuid::Uuid::new_v4().to_string());
            w.completion_event_id = Some(format!("{i:064x}"));
            w.summary_excerpt = Some(worst_excerpt.clone());
            w.started_at = Some(1_700_000_000);
            w.finished_at = Some(1_700_000_300);
        }
        rec.refresh_state(1_700_000_300);
        Ok(true)
    })
    .await
    .unwrap();

    let status = send_swarm(
        &manager,
        &owner,
        "size-status",
        SwarmRequest::Status {
            swarm_id: swarm_id.clone(),
        },
    )
    .await;
    assert_eq!(status["ok"], true, "{status}");
    assert!(
        status["swarm"].get("owned_paths_truncated").is_none(),
        "admitted swarm must not require owned_paths truncation"
    );
    let returned_workers = status["swarm"]["workers"].as_array().unwrap();
    let returned_rosters: Vec<&str> = returned_workers
        .iter()
        .map(|w| w["roster_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        returned_rosters,
        admitted_rosters
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "status must return every admitted worker without omitting any"
    );
    for w in returned_workers {
        assert_eq!(
            w["summary_excerpt"].as_str(),
            Some(worst_excerpt.as_str()),
            "admission reserve must keep every admitted worker's 240-char excerpt intact without truncation"
        );
    }
    let bytes = serde_json::to_vec(&status).unwrap();
    assert!(
        bytes.len() <= MAX_DETAIL_RESPONSE_BYTES,
        "status reply {} exceeded {MAX_DETAIL_RESPONSE_BYTES}",
        bytes.len()
    );
    assert!(bytes.len() < buzz_session_control::MAX_PLAINTEXT_BYTES);
}

#[tokio::test]
async fn replay_rejects_mismatched_role_or_owned_paths() {
    use buzz_session_control::swarm::WorkerRole;

    let cluster = sandbox_fake::Shared::default();
    let manager = make_manager(&cluster);
    let owner = owner_keys();
    let brokkr = Keys::generate();
    register_persona(manager.cluster(), &owner, &brokkr).await;

    let swarm_id = uuid::Uuid::new_v4().to_string();
    let t1 = signed_trigger(
        &owner,
        CHANNEL,
        brokkr.public_key(),
        &swarm_id,
        "brokkr-1",
        "build a",
    );
    let create_req = CreateRequest {
        swarm_id: swarm_id.clone(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: None,
        title: "Replay scope".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::None,
        worker_inactivity_seconds: Some(300),
        workers: vec![WorkerSpec {
            roster_name: "brokkr-1".into(),
            agent_pubkey: brokkr.public_key(),
            trigger: t1.clone(),
            role: Some(WorkerRole::Builder),
            owned_paths: vec!["crates/a".into()],
        }],
    };
    let created = send_swarm(
        &manager,
        &owner,
        "rep-create",
        SwarmRequest::Create(create_req.clone()),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");

    // 1. Exact AddWorkers replay with mutated role (builder -> verifier) must fail.
    let bad_exact_replay = send_swarm(
        &manager,
        &owner,
        "rep-add-exact-mismatch",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![WorkerSpec {
                roster_name: "brokkr-1".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: t1.clone(),
                role: Some(WorkerRole::Verifier),
                owned_paths: vec!["crates/a".into()],
            }],
        }),
    )
    .await;
    assert_eq!(
        bad_exact_replay["code"], "swarm_duplicate_roster",
        "{bad_exact_replay}"
    );

    // 2. Mixed-batch AddWorkers replay with mutated owned_paths must fail.
    let t2 = signed_trigger(
        &owner,
        CHANNEL,
        brokkr.public_key(),
        &swarm_id,
        "brokkr-2",
        "build b",
    );
    let bad_mixed_replay = send_swarm(
        &manager,
        &owner,
        "rep-add-mixed-mismatch",
        SwarmRequest::AddWorkers(AddWorkersRequest {
            swarm_id: swarm_id.clone(),
            workers: vec![
                WorkerSpec {
                    roster_name: "brokkr-1".into(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: t1.clone(),
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/other".into()],
                },
                WorkerSpec {
                    roster_name: "brokkr-2".into(),
                    agent_pubkey: brokkr.public_key(),
                    trigger: t2,
                    role: Some(WorkerRole::Builder),
                    owned_paths: vec!["crates/b".into()],
                },
            ],
        }),
    )
    .await;
    assert_eq!(
        bad_mixed_replay["code"], "swarm_duplicate_roster",
        "{bad_mixed_replay}"
    );

    // 3. Legacy Create replay (initial_spec = None) with mutated role must fail with swarm_exists.
    store::update_cas(&manager.cluster(), NAMESPACE, &swarm_id, |rec| {
        rec.initial_spec = None;
        Ok(true)
    })
    .await
    .unwrap();
    let mut mutated_create = create_req.clone();
    mutated_create.workers[0].role = Some(WorkerRole::Verifier);
    let bad_legacy_create = send_swarm(
        &manager,
        &owner,
        "rep-create-legacy-mismatch",
        SwarmRequest::Create(mutated_create),
    )
    .await;
    assert_eq!(
        bad_legacy_create["code"], "swarm_exists",
        "{bad_legacy_create}"
    );
    // Exact legacy Create replay still succeeds.
    let ok_legacy_create = send_swarm(
        &manager,
        &owner,
        "rep-create-legacy-ok",
        SwarmRequest::Create(create_req),
    )
    .await;
    assert_eq!(ok_legacy_create["ok"], true, "{ok_legacy_create}");
}
