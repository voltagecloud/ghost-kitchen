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
            swarm_id,
            workers: vec![WorkerSpec {
                roster_name: "brokkr-4".into(),
                agent_pubkey: brokkr.public_key(),
                trigger: signed_trigger(
                    &owner,
                    CHANNEL,
                    brokkr.public_key(),
                    &swarm_id_2,
                    "brokkr-4",
                    "late",
                ),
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

    // Also verify classify_worker extracts swarm_summary from a terminated Pod's log.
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
                        "exitCode": 0,
                        "message": "{\"version\":1,\"swarm_summary\":{\"last_reply_event_id\":\"abcd\",\"excerpt\":\"[brokkr-1] Opened PR #42\"}}"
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
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(outcome.state, WorkerState::Completed);
    assert_eq!(outcome.completion_event_id.as_deref(), Some("abcd"));
    assert_eq!(
        outcome.summary_excerpt.as_deref(),
        Some("[brokkr-1] Opened PR #42")
    );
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
        }],
    });
    let resp = send_swarm(&manager, &owner, "swarm-unreg", unregistered).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "launch_not_registered");
}

#[test]
fn retryable_classification_and_limits_validation() {
    assert!(is_retryable_launch_failure(
        &json!({"ok": false, "code": "work_account_busy"}),
        "work_account_busy"
    ));
    assert!(!is_retryable_launch_failure(
        &json!({"ok": false, "code": "work_account_revoked", "retryable": false}),
        "work_account_revoked"
    ));
    let defaults = SwarmLimits::default();
    assert!(defaults.is_valid());
    let summary = format_fan_in_summary(&store::SwarmRecord {
        version: 1,
        swarm_id: "11111111-2222-4333-8444-555555555555".into(),
        owner: owner_keys().public_key(),
        requester: owner_keys().public_key(),
        relay_url: RELAY.into(),
        channel_id: CHANNEL.into(),
        parent_thread_root: Some("b".repeat(64)),
        title: "Audit".into(),
        max_concurrency: 2,
        notify_mode: NotifyMode::All,
        worker_inactivity_seconds: Some(300),
        created_at: 100,
        updated_at: 200,
        state: SwarmState::Completed,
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
            state: WorkerState::Completed,
            attempts: 1,
            retry_after: 0,
            sandbox_name: Some("sb-1".into()),
            pod_uid: None,
            last_error_code: None,
            completion_event_id: None,
            summary_excerpt: Some("[brokkr-1] Done".into()),
            started_at: Some(100),
            finished_at: Some(200),
            each_notified: false,
        }],
        parent_summary_event_id: None,
        parent_summary_attempts: 0,
    });
    assert!(summary.contains("Swarm **Audit**"));
    assert!(summary.contains("[brokkr-1]"));
    assert!(summary.contains("buzz://message?channel="));
    let _ = BTreeMap::<String, String>::new();
}
