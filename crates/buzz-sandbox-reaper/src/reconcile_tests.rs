//! Reconcile passes against an in-memory apiserver over the real
//! `kube::Client` path. Every test asserts on the requests actually sent.

use super::*;
use crate::evidence::tests::FakeStore;
use buzz_backend_kubernetes::lifecycle::{BIND_TIMEOUT_SECS, MISSING_CHECKPOINT_HOLD_SECS, OWNER};
use proptest::prelude::*;
use serde_json::Value;

#[path = "fake_apiserver.rs"]
mod fake;

const NS: &str = "buzz-agent-staging-dev";
const GENERATION_ID: &str = "0123456789abcdef0123456789abcdef";

fn owner() -> String {
    "a".repeat(64)
}

fn config() -> Namespace {
    Namespace {
        developer: "dev".into(),
        owner_pubkey: owner(),
        checkpoint_prefix: "dev/".into(),
    }
}

fn key() -> String {
    format!("dev/{GENERATION_ID}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz")
}

fn receipt(key: &str) -> String {
    json!({"version": 1, "checkpoint": key}).to_string()
}

fn ago(state: &fake::State, secs: i64) -> String {
    (state.now - chrono::Duration::seconds(secs)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A managed, owner-matching Sandbox `age` seconds old.
fn sandbox(state: &fake::State, name: &str, age: i64, mode: &str, annotations: Value) -> Value {
    let mut all = json!({
        (OWNER): owner(),
        (GENERATION): GENERATION_ID,
        (CHECKPOINTING): "enabled",
    });
    fake::merge(&mut all, &annotations);
    json!({
        "apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
        "metadata": {
            "name": name, "namespace": NS, "uid": format!("sb-{name}"),
            "resourceVersion": "1", "creationTimestamp": ago(state, age),
            "labels": {(LABEL_MANAGED_BY): MANAGED_BY, (LABEL_BINDING_VERSION): "2"},
            "annotations": all,
        },
        "spec": {"operatingMode": mode},
    })
}

/// The Sandbox-owned Pod named `name`, `age` seconds old, with this agent
/// container state.
fn pod(state: &fake::State, name: &str, uid: &str, age: i64, container: Value) -> Value {
    json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {
            "name": name, "namespace": NS, "uid": uid,
            "creationTimestamp": ago(state, age),
            "labels": {(LABEL_MANAGED_BY): MANAGED_BY, (LABEL_BINDING_VERSION): "2"},
            "ownerReferences": [{"apiVersion": "agents.x-k8s.io/v1beta1", "kind": "Sandbox",
                "name": name, "uid": format!("sb-{name}"), "controller": true}],
        },
        "status": {"containerStatuses": [{"name": "agent", "image": "i", "imageID": "",
            "ready": false, "restartCount": 0, "state": container}]},
    })
}

fn terminated(message: Option<&str>) -> Value {
    let mut state = json!({"terminated": {"exitCode": 0, "finishedAt": "2027-01-15T08:00:00Z"}});
    if let Some(message) = message {
        state["terminated"]["message"] = message.into();
    }
    state
}

fn reconciler(state: &fake::Shared, store: FakeStore) -> Reconciler<FakeStore> {
    Reconciler {
        client: fake::client(state),
        store,
        dry_run: false,
    }
}

fn store_with(keys: &[String]) -> FakeStore {
    FakeStore {
        keys: keys.to_vec(),
        ..Default::default()
    }
}

/// Every non-GET request except Event creation.
fn writes(state: &fake::Shared) -> Vec<fake::Call> {
    state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.method != http::Method::GET && !c.path.ends_with("/events"))
        .cloned()
        .collect()
}

fn events(state: &fake::Shared) -> Vec<Value> {
    state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.method == http::Method::POST && c.path.ends_with("/events"))
        .map(|c| c.body.clone())
        .collect()
}

fn stored(state: &fake::Shared, name: &str) -> Value {
    state.lock().unwrap().sandboxes[name].clone()
}

fn observe(memory: &mut Memory, pod: Value) {
    memory.observe_pod(&serde_json::from_value(pod).unwrap());
}

async fn pass(reconciler: &Reconciler<FakeStore>, memory: &mut Memory) -> Result<Summary, String> {
    reconciler.pass(NS, &config(), memory).await
}

#[tokio::test]
async fn a_completed_session_with_a_verified_receipt_is_tombstoned_once() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let p = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(&[key()]));
    let mut memory = Memory::default();
    let summary = pass(&r, &mut memory).await.unwrap();
    assert_eq!(summary.tombstoned, 1);
    let sent = writes(&state);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, http::Method::PATCH);
    // One CAS merge patch carrying the observed resourceVersion.
    assert_eq!(sent[0].body["metadata"]["resourceVersion"], "1");
    let ended = stored(&state, "s");
    let now = state.lock().unwrap().now;
    assert_eq!(ended["spec"]["operatingMode"], "Suspended");
    let annotations = &ended["metadata"]["annotations"];
    assert_eq!(annotations[LIFECYCLE], LIFECYCLE_ENDED);
    assert_eq!(annotations[ENDED_REASON], "completed");
    assert_eq!(annotations[CHECKPOINT], key());
    assert_eq!(annotations[CHECKPOINT_SOURCE], "receipt");
    // ended-at is the apiserver's clock, not ours.
    assert_eq!(
        annotations[ENDED_AT],
        now.to_rfc3339_opts(SecondsFormat::Secs, true)
    );
    let sent = events(&state);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["message"],
        format!(
            "session ended (completed); checkpoint: {} (source: receipt)",
            key()
        )
    );
    // The next pass sees an unexpired tombstone and does nothing.
    let summary = pass(&r, &mut memory).await.unwrap();
    assert_eq!(summary.tombstoned, 0);
    assert_eq!(writes(&state).len(), 1);
}

/// The hold runs from the reaper's first apiserver-time observation. A
/// node-written `finishedAt` two days in the past does not shorten it.
#[tokio::test]
async fn a_completed_session_without_a_checkpoint_is_held_for_24_hours() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let mut p = pod(&s, "s", "pod-1", 600, terminated(None));
        p["status"]["containerStatuses"][0]["state"]["terminated"]["finishedAt"] =
            ago(&s, 48 * 3600).into();
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    let summary = pass(&r, &mut memory).await.unwrap();
    assert_eq!(summary.held, 1);
    assert!(writes(&state).is_empty());
    let warned = events(&state);
    assert_eq!(warned.len(), 1);
    assert_eq!(warned[0]["reason"], "CheckpointMissing");
    // Still held one second before the hold ends; a repeated hold does not
    // repeat its Event.
    state.lock().unwrap().now += chrono::Duration::seconds(24 * 3600 - 1);
    assert_eq!(pass(&r, &mut memory).await.unwrap().held, 1);
    assert!(writes(&state).is_empty());
    assert_eq!(events(&state).len(), 1);
    state.lock().unwrap().now += chrono::Duration::seconds(1);
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 1);
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        "missing"
    );
}

/// A recovered session whose restore failed exits without a receipt. Its
/// tombstone carries the checkpoint it was recovered from, so the developer
/// can retry recovery instead of losing the original work.
#[tokio::test]
async fn a_failed_recovery_carries_its_restore_checkpoint_forward() {
    const PREVIOUS: &str = "fedcba9876543210fedcba9876543210";
    let original = format!("dev/{PREVIOUS}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Running",
            json!({
                (INITIAL_POD): "pod-1",
                (RESTORE_CHECKPOINT): original,
                (RECOVERED_FROM): PREVIOUS,
            }),
        );
        let mut p = pod(&s, "s", "pod-1", 600, terminated(None));
        p["status"]["containerStatuses"][0]["state"]["terminated"]["finishedAt"] =
            ago(&s, 60).into();
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(std::slice::from_ref(&original)));
    let mut memory = Memory::default();
    // Still held and reported: this session saved nothing of its own.
    assert_eq!(pass(&r, &mut memory).await.unwrap().held, 1);
    assert_eq!(events(&state)[0]["reason"], "CheckpointMissing");
    state.lock().unwrap().now += chrono::Duration::seconds(24 * 3600);
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 1);
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[CHECKPOINT], original);
    assert_eq!(annotations[CHECKPOINT_SOURCE], "inherited");
}

/// A recovered session that saved turn checkpoints of its own records the
/// newest of them, not the older checkpoint it was restored from: the image
/// restores before the harness starts, so its own saves include that work.
#[tokio::test]
async fn a_recovered_session_prefers_its_own_listed_checkpoint_to_the_inherited_one() {
    const PREVIOUS: &str = "fedcba9876543210fedcba9876543210";
    let original = format!("dev/{PREVIOUS}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({
                (INITIAL_POD): "pod-1",
                (LIFECYCLE): "ending",
                (ENDED_REASON): "stopped",
                (RESTORE_CHECKPOINT): original,
                (RECOVERED_FROM): PREVIOUS,
            }),
        );
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, store_with(&[original, key()]));
    assert_eq!(
        pass(&r, &mut Memory::default()).await.unwrap().tombstoned,
        1
    );
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[CHECKPOINT], key());
    assert_eq!(annotations[CHECKPOINT_SOURCE], "listed");
    assert_eq!(
        r.store.probes.lock().unwrap().as_slice(),
        [
            format!("dev/{GENERATION_ID}/quarantine/"),
            format!("dev/{GENERATION_ID}/"),
        ],
        "the inherited key is not consulted"
    );
}

/// The staging incident of 2026-11-09: the final save failed, the harness
/// quarantined the workspace, and its spot node was reclaimed minutes later.
/// The session ends at once on its quarantine archive, which outranks an
/// older turn checkpoint, instead of holding a workspace that lives only on
/// the Pod's node. Without an archive the 24-hour hold still applies (see
/// `a_completed_session_without_a_checkpoint_is_held_for_24_hours`).
#[tokio::test]
async fn a_failed_final_save_ends_at_once_on_its_quarantine_archive() {
    let quarantine =
        format!("dev/{GENERATION_ID}/quarantine/00000000-0000-0000-0000-000000000009.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let mut failed = terminated(None);
        failed["terminated"]["exitCode"] = 1.into();
        let p = pod(&s, "s", "pod-1", 600, failed);
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(&[key(), quarantine.clone()]));
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!((summary.held, summary.tombstoned), (0, 1));
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[ENDED_REASON], "completed");
    assert_eq!(annotations[CHECKPOINT], quarantine);
    assert_eq!(annotations[CHECKPOINT_SOURCE], "quarantine");
    let sent = events(&state);
    assert_eq!(sent.len(), 1, "no CheckpointMissing hold");
    assert_eq!(
        sent[0]["message"],
        format!("session ended (completed); checkpoint: {quarantine} (source: quarantine)")
    );
}

/// `stop` suspends the Sandbox; the controller deletes the Pod after the
/// harness wrote its receipt. The watch captured it, so the tombstone
/// records the checkpoint even though the Pod is gone.
#[tokio::test]
async fn a_stopped_session_records_the_receipt_its_deleted_pod_left_behind() {
    let state = fake::Shared::default();
    let gone_pod;
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({(INITIAL_POD): "pod-1", (LIFECYCLE): "ending", (ENDED_REASON): "stopped"}),
        );
        gone_pod = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, store_with(&[key()]));
    let mut memory = Memory::default();
    observe(&mut memory, gone_pod);
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 1);
    let annotations = stored(&state, "s")["metadata"]["annotations"].clone();
    assert_eq!(annotations[ENDED_REASON], "stopped");
    assert_eq!(annotations[CHECKPOINT], key());
}

#[tokio::test]
async fn a_receipt_s3_does_not_confirm_is_recorded_as_missing() {
    let state = fake::Shared::default();
    let planted;
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({(INITIAL_POD): "pod-1", (LIFECYCLE): "ending", (ENDED_REASON): "stopped"}),
        );
        planted = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    observe(&mut memory, planted);
    pass(&r, &mut memory).await.unwrap();
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        "missing"
    );
}

#[tokio::test]
async fn an_s3_outage_defers_the_tombstone() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let p = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let store = FakeStore {
        keys: vec![key()],
        fail: true,
        ..Default::default()
    };
    let r = reconciler(&state, store);
    assert!(pass(&r, &mut Memory::default()).await.is_err());
    assert!(writes(&state).is_empty());
}

#[tokio::test]
async fn a_replaced_session_is_tombstoned_with_the_old_pods_receipt() {
    let state = fake::Shared::default();
    let old_pod;
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        old_pod = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        let new_pod = pod(&s, "s", "pod-2", 5, json!({"running": {}}));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), new_pod);
    }
    let r = reconciler(&state, store_with(&[key()]));
    let mut memory = Memory::default();
    observe(&mut memory, old_pod);
    pass(&r, &mut memory).await.unwrap();
    let annotations = stored(&state, "s")["metadata"]["annotations"].clone();
    assert_eq!(annotations[ENDED_REASON], "replaced");
    assert_eq!(annotations[CHECKPOINT], key());
}

#[tokio::test]
async fn a_lost_pod_is_tombstoned_only_after_the_grace() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    pass(&r, &mut memory).await.unwrap();
    state.lock().unwrap().now += chrono::Duration::seconds(59);
    pass(&r, &mut memory).await.unwrap();
    assert!(writes(&state).is_empty());
    state.lock().unwrap().now += chrono::Duration::seconds(1);
    pass(&r, &mut memory).await.unwrap();
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][ENDED_REASON],
        "lost"
    );
}

/// A node lost without warning leaves no termination receipt. The session
/// still ends with the newest checkpoint the harness saved after a turn.
#[tokio::test]
async fn a_lost_session_records_its_newest_turn_checkpoint() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        s.sandboxes.insert("s".into(), sb);
    }
    let older = format!("dev/{GENERATION_ID}/00000000-0000-0000-0000-000000000001.tar.gz");
    let r = reconciler(&state, store_with(&[older, key()]));
    let mut memory = Memory::default();
    pass(&r, &mut memory).await.unwrap();
    state.lock().unwrap().now += chrono::Duration::seconds(60);
    pass(&r, &mut memory).await.unwrap();
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[ENDED_REASON], "lost");
    assert_eq!(annotations[CHECKPOINT], key());
    assert_eq!(annotations[CHECKPOINT_SOURCE], "listed");
}

#[tokio::test]
async fn abandoned_bindings_are_tombstoned_without_probing_s3() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let unbound = sandbox(&s, "unbound", 1200, "Running", json!({}));
        let young = sandbox(&s, "young", 1199, "Running", json!({}));
        let stuck = sandbox(
            &s,
            "stuck",
            1300,
            "Running",
            json!({(INITIAL_POD): "pod-s"}),
        );
        let stuck_pod = pod(&s, "stuck", "pod-s", 1200, json!({"waiting": {}}));
        s.sandboxes.insert("unbound".into(), unbound);
        s.sandboxes.insert("young".into(), young);
        s.sandboxes.insert("stuck".into(), stuck);
        s.pods.insert("stuck".into(), stuck_pod);
    }
    let r = reconciler(&state, FakeStore::default());
    pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(
        stored(&state, "unbound")["metadata"]["annotations"][ENDED_REASON],
        "bind-abandoned"
    );
    assert_eq!(
        stored(&state, "stuck")["metadata"]["annotations"][ENDED_REASON],
        "binding-failed"
    );
    assert!(stored(&state, "young")["metadata"]["annotations"]
        .get(LIFECYCLE)
        .is_none());
    assert!(r.store.probes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sessions_without_checkpointing_are_tombstoned_as_unconfigured() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Running",
            json!({(INITIAL_POD): "pod-1", (CHECKPOINTING): "disabled"}),
        );
        let p = pod(&s, "s", "pod-1", 600, terminated(None));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, FakeStore::default());
    pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        "unconfigured"
    );
}

/// The CAS loses to a concurrent writer that already tombstoned the
/// session: the reaper re-reads, re-classifies (Ended), and writes nothing
/// further instead of replaying its stale tombstone.
#[tokio::test]
async fn a_cas_conflict_re_reads_and_re_classifies() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Running",
            json!({(INITIAL_POD): "pod-1", (CHECKPOINTING): "disabled"}),
        );
        let p = pod(&s, "s", "pod-1", 600, terminated(None));
        let now = s.now.to_rfc3339_opts(SecondsFormat::Secs, true);
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
        s.race = Some((
            "s".into(),
            json!({"spec": {"operatingMode": "Suspended"},
                "metadata": {"annotations": {(LIFECYCLE): "ended", (ENDED_REASON): "stopped",
                    (ENDED_AT): now, (CHECKPOINT): "missing"}}}),
        ));
    }
    let r = reconciler(&state, FakeStore::default());
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.conflicts, 1);
    assert_eq!(summary.tombstoned, 0);
    assert_eq!(summary.states.get("ended"), Some(&1));
    assert_eq!(writes(&state).len(), 1, "only the losing CAS attempt");
    // The peer's tombstone stands.
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][ENDED_REASON],
        "stopped"
    );
}

#[path = "reconcile/inventory_tests.rs"]
mod inventory_tests;

#[tokio::test]
async fn foreign_owners_are_left_alone_and_reported_once() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let foreign = sandbox(&s, "s", 5000, "Running", json!({(OWNER): "b".repeat(64)}));
        s.sandboxes.insert("s".into(), foreign);
        // Unmarked objects are not even listed.
        let mut unmarked = sandbox(&s, "u", 5000, "Running", json!({}));
        unmarked["metadata"]["labels"] = json!({});
        s.sandboxes.insert("u".into(), unmarked);
    }
    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    pass(&r, &mut memory).await.unwrap();
    pass(&r, &mut memory).await.unwrap();
    assert!(writes(&state).is_empty());
    let reported = events(&state);
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0]["reason"], "SandboxIgnored");
    assert_eq!(reported[0]["involvedObject"]["name"], "s");
}

#[tokio::test]
async fn without_an_apiserver_date_the_pass_writes_nothing() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        s.no_date = true;
        let sb = sandbox(&s, "s", 5000, "Running", json!({}));
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, FakeStore::default());
    assert!(pass(&r, &mut Memory::default()).await.is_err());
    assert!(writes(&state).is_empty());
}

#[tokio::test]
async fn dry_run_decides_but_writes_nothing() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 5000, "Running", json!({}));
        s.sandboxes.insert("s".into(), sb);
    }
    let r = Reconciler {
        dry_run: true,
        ..reconciler(&state, FakeStore::default())
    };
    pass(&r, &mut Memory::default()).await.unwrap();
    assert!(writes(&state).is_empty());
    assert!(events(&state).is_empty());
}

#[test]
fn receipt_memory_is_bounded_and_pruned_to_bound_pods() {
    let s = fake::State::default();
    let mut memory = Memory::default();
    for i in 0..MAX_RECEIPTS + 10 {
        observe(
            &mut memory,
            pod(&s, "s", &format!("pod-{i}"), 0, terminated(Some("{}"))),
        );
    }
    assert_eq!(memory.receipts.len(), MAX_RECEIPTS);
    // Oversized and blank messages are not receipts.
    let mut fresh = Memory::default();
    for message in ["x".repeat(MAX_RECEIPT_BYTES + 1), " ".into()] {
        observe(
            &mut fresh,
            pod(&s, "s", "pod-x", 0, terminated(Some(&message))),
        );
    }
    assert!(fresh.receipts.is_empty());
    memory.retain(&HashSet::new(), &HashSet::from(["pod-3".to_string()]));
    assert_eq!(
        memory.receipts.keys().collect::<Vec<_>>(),
        [&"pod-3".to_string()]
    );
}

// ── Never resurrect ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Session {
    owner_matches: bool,
    mode: &'static str,
    lifecycle: Option<&'static str>,
    age: i64,
    ended_ago: Option<i64>,
    bound: bool,
    /// (uid matches the binding, Pod age, container: waiting/running/terminated)
    pod: Option<(bool, i64, u8)>,
    checkpointing: bool,
    receipt: bool,
}

fn any_session() -> impl Strategy<Value = Session> {
    // Weighted toward owner-matching, Running, live-lifecycle sessions near
    // the bind timeout, so live sessions are common in every case.
    (
        (
            proptest::bool::weighted(0.8),
            prop_oneof![3 => Just("Running"), 1 => Just("Suspended"), 1 => Just("Paused")],
            prop_oneof![
                3 => Just(None),
                1 => Just(Some("ending")),
                1 => Just(Some("ended")),
                1 => Just(Some("bogus"))
            ],
            prop_oneof![0i64..2400, 0i64..3_000_000],
            proptest::option::of(0i64..3_000_000),
        ),
        (
            any::<bool>(),
            proptest::option::weighted(0.7, (any::<bool>(), 0i64..3000, 0u8..3)),
            any::<bool>(),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                (owner_matches, mode, lifecycle, age, ended_ago),
                (bound, pod, checkpointing, receipt),
            )| {
                Session {
                    owner_matches,
                    mode,
                    lifecycle,
                    age,
                    ended_ago,
                    bound,
                    pod,
                    checkpointing,
                    receipt,
                }
            },
        )
}

fn install(s: &mut fake::State, i: usize, session: &Session) {
    let name = format!("s{i}");
    let mut annotations = json!({
        (CHECKPOINTING): if session.checkpointing { "enabled" } else { "disabled" },
    });
    if !session.owner_matches {
        annotations[OWNER] = "c".repeat(64).into();
    }
    if let Some(lifecycle) = session.lifecycle {
        annotations[LIFECYCLE] = lifecycle.into();
    }
    if let Some(ended) = session.ended_ago {
        annotations[ENDED_AT] = ago(s, ended).into();
    }
    if session.bound {
        annotations[INITIAL_POD] = format!("pod-{i}-a").into();
    }
    let sb = sandbox(s, &name, session.age, session.mode, annotations);
    s.sandboxes.insert(name.clone(), sb);
    if let Some((same_uid, age, container)) = session.pod {
        let uid = if same_uid {
            format!("pod-{i}-a")
        } else {
            format!("pod-{i}-b")
        };
        let container = match container {
            0 => json!({"waiting": {}}),
            1 => json!({"running": {}}),
            _ => terminated(session.receipt.then(|| receipt(&key())).as_deref()),
        };
        let p = pod(s, &name, &uid, age, container);
        s.pods.insert(name, p);
    }
}

impl Session {
    /// Must no pass tombstone this session, `elapsed` seconds after install?
    /// Active (bound, same-uid Pod running), still binding (unbound younger
    /// than the bind timeout, or a never-started bound Pod younger than it),
    /// or draining (a stop with its Pod still present).
    fn live(&self, elapsed: i64) -> bool {
        let young = |age: i64| age + elapsed < BIND_TIMEOUT_SECS;
        match (self.lifecycle, self.bound, self.pod) {
            (Some("ending"), _, Some(_)) => true,
            (None, true, Some((true, _, 1))) => true,
            (None, true, Some((true, pod_age, 0))) => young(pod_age),
            (None, false, _) => young(self.age),
            _ => false,
        }
    }
}

/// Every write in `calls` is a tombstone of a session that is owner-matching,
/// not already ended, and not `live`, or the deletion of an expired one.
fn check_writes(
    calls: &[fake::Call],
    before: &BTreeMap<String, Value>,
    live: &HashSet<String>,
    now: DateTime<Utc>,
) -> Result<(), TestCaseError> {
    for call in calls
        .iter()
        .filter(|c| c.method != http::Method::GET && !c.path.ends_with("/events"))
    {
        let name = call.path.rsplit('/').next().unwrap().to_string();
        let original = &before[&name];
        match call.method {
            http::Method::PATCH => {
                prop_assert!(!live.contains(&name), "tombstoned live session {}", name);
                let body = &call.body;
                prop_assert_eq!(&body["spec"], &json!({"operatingMode": "Suspended"}));
                prop_assert!(body["metadata"]["resourceVersion"].is_string());
                let annotations = body["metadata"]["annotations"].as_object().unwrap();
                prop_assert_eq!(&annotations[LIFECYCLE], LIFECYCLE_ENDED);
                let keys: HashSet<&str> = annotations.keys().map(String::as_str).collect();
                prop_assert_eq!(
                    keys,
                    HashSet::from([
                        LIFECYCLE,
                        ENDED_REASON,
                        ENDED_AT,
                        CHECKPOINT,
                        CHECKPOINT_SOURCE,
                        ANNOTATION_UPTIME_SECONDS,
                        ANNOTATION_CHECKPOINT_BYTES,
                        FAILURE_DIAGNOSTICS,
                    ])
                );
                prop_assert!(
                    annotations[FAILURE_DIAGNOSTICS].is_null()
                        || annotations[FAILURE_DIAGNOSTICS]
                            .as_str()
                            .is_some_and(|s| s.len() <= buzz_backend_kubernetes::lifecycle::MAX_FAILURE_DIAGNOSTICS_BYTES)
                );
                // Only a key carries a source; `missing` clears it.
                prop_assert_eq!(
                    annotations[CHECKPOINT_SOURCE].is_null(),
                    annotations[CHECKPOINT] == "missing"
                        || annotations[CHECKPOINT] == "unconfigured"
                );
                // Without a checkpoint key, checkpoint-bytes must be null.
                if annotations[CHECKPOINT_SOURCE].is_null() {
                    prop_assert!(annotations[ANNOTATION_CHECKPOINT_BYTES].is_null());
                }
                prop_assert_eq!(&original["metadata"]["annotations"][OWNER], &json!(owner()));
                prop_assert_ne!(&original["metadata"]["annotations"][LIFECYCLE], "ended");
            }
            http::Method::DELETE => {
                let annotations = &original["metadata"]["annotations"];
                prop_assert_eq!(&original["spec"]["operatingMode"], "Suspended");
                prop_assert_eq!(&annotations[LIFECYCLE], "ended");
                let ended = DateTime::parse_from_rfc3339(annotations[ENDED_AT].as_str().unwrap())
                    .unwrap()
                    .with_timezone(&Utc);
                prop_assert!(now - ended >= chrono::Duration::days(30));
            }
            ref other => prop_assert!(false, "unexpected write {} {}", other, call.path),
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Over arbitrary namespaces and two passes with the clock advanced in
    /// between (reaching the lost grace, the 24h hold, and tombstone
    /// expiry), no pass creates a Sandbox or writes `Running`, tombstones a
    /// live session, writes anything but the tombstone shape to an
    /// owner-matching session that is not already ended, or deletes anything
    /// but a Suspended `ended` tombstone past retention.
    #[test]
    fn no_pass_resurrects_or_discards_a_live_session(
        sessions in proptest::collection::vec(any_session(), 1..6),
        verified in any::<bool>(),
        advance in prop_oneof![Just(60i64), Just(MISSING_CHECKPOINT_HOLD_SECS), 0i64..3_000_000],
    ) {
        let state = fake::Shared::default();
        {
            let mut s = state.lock().unwrap();
            for (i, session) in sessions.iter().enumerate() {
                install(&mut s, i, session);
            }
        }
        let live = |elapsed: i64| -> HashSet<String> {
            sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| session.live(elapsed))
                .map(|(i, _)| format!("s{i}"))
                .collect()
        };
        let store = if verified { store_with(&[key()]) } else { FakeStore::default() };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _runtime = runtime.enter();
        let r = reconciler(&state, store);
        let mut memory = Memory::default();
        for elapsed in [0, advance] {
            let (before, now, seen) = {
                let mut s = state.lock().unwrap();
                s.now += chrono::Duration::seconds(elapsed);
                (s.sandboxes.clone(), s.now, s.calls.len())
            };
            runtime.block_on(pass(&r, &mut memory)).unwrap();
            let calls = state.lock().unwrap().calls[seen..].to_vec();
            check_writes(&calls, &before, &live(elapsed), now)?;
        }
    }
}

#[tokio::test]
async fn repeated_failed_recovery_preserves_original_checkpoint() {
    const ORIGINAL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PREVIOUS: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let original = format!("dev/{ORIGINAL}/saved.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        // Generation B inherited A's checkpoint. Recovery created C with
        // recovered-from=B and restore-checkpoint=A's key, as recover() writes.
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({
                (INITIAL_POD): "pod-c",
                (LIFECYCLE): "ending",
                (RESTORE_CHECKPOINT): original,
                (RECOVERED_FROM): PREVIOUS,
            }),
        );
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, store_with(std::slice::from_ref(&original)));
    assert_eq!(
        pass(&r, &mut Memory::default()).await.unwrap().tombstoned,
        1
    );
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        original,
        "a second failed recovery must not orphan the original checkpoint"
    );
}

/// A failed final save exits non-zero, so its leftover receipt attests
/// nothing. The newest listed checkpoint stands in, recorded as `listed`
/// (never as a verified `receipt`) after the 24h hold.
#[tokio::test]
async fn failed_final_save_does_not_verify_an_earlier_turn_receipt() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        // A background save populated /dev/termination-log. The final save
        // failed and the harness exited 1, leaving that same receipt in place.
        let mut p = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        p["status"]["containerStatuses"][0]["state"]["terminated"]["exitCode"] = 1.into();
        p["status"]["containerStatuses"][0]["state"]["terminated"]["finishedAt"] =
            ago(&s, 10).into();
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(&[key()]));
    let mut memory = Memory::default();
    let result = pass(&r, &mut memory).await.unwrap();
    assert_eq!(
        result.held, 1,
        "retain the unsaved workspace for the 24h hold"
    );
    assert_eq!(result.tombstoned, 0);
    state.lock().unwrap().now += chrono::Duration::seconds(MISSING_CHECKPOINT_HOLD_SECS);
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 1);
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[ENDED_REASON], "completed");
    assert_eq!(annotations[CHECKPOINT], key());
    assert_eq!(annotations[CHECKPOINT_SOURCE], "listed");
    assert_eq!(
        r.store.probes.lock().unwrap().as_slice(),
        [
            format!("dev/{GENERATION_ID}/quarantine/"),
            format!("dev/{GENERATION_ID}/"),
            format!("dev/{GENERATION_ID}/quarantine/"),
            format!("dev/{GENERATION_ID}/")
        ],
        "the receipt is never probed as if it were attested"
    );
}

#[tokio::test]
async fn denied_tombstone_is_a_failed_pass() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({
                (LIFECYCLE): "ending", (CHECKPOINTING): "disabled"
            }),
        );
        s.sandboxes.insert("s".into(), sb);
        s.reject_writes = true;
    }
    let r = reconciler(&state, FakeStore::default());
    assert!(
        pass(&r, &mut Memory::default()).await.is_err(),
        "RBAC-denied writes must fail --once and not mark readiness successful"
    );
}

/// An Ending session whose Pod was deleted while the reaper was down: memory
/// holds no receipt, so the checkpoint comes from listing the session's own
/// prefix. Before the listing fallback this recorded `missing` and made the
/// saved work unrecoverable.
#[tokio::test]
async fn a_restarted_reaper_lists_the_checkpoint_of_a_deleted_pod() {
    let ending = |s: &fake::State| {
        sandbox(
            s,
            "s",
            600,
            "Suspended",
            json!({(INITIAL_POD): "pod-1", (LIFECYCLE): "ending", (ENDED_REASON): "stopped"}),
        )
    };
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = ending(&s);
        s.sandboxes.insert("s".into(), sb);
    }
    let foreign = "dev/ffffffffffffffffffffffffffffffff/later.tar.gz".to_string();
    let r = reconciler(&state, store_with(&[key(), foreign]));
    assert_eq!(
        pass(&r, &mut Memory::default()).await.unwrap().tombstoned,
        1
    );
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[ENDED_REASON], "stopped");
    assert_eq!(annotations[CHECKPOINT], key());
    assert_eq!(annotations[CHECKPOINT_SOURCE], "listed");
    assert_eq!(
        r.store.probes.lock().unwrap().as_slice(),
        [
            format!("dev/{GENERATION_ID}/quarantine/"),
            format!("dev/{GENERATION_ID}/")
        ]
    );

    // S3 down: no tombstone this pass, rather than a false `missing`.
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = ending(&s);
        s.sandboxes.insert("s".into(), sb);
    }
    let store = FakeStore {
        keys: vec![key()],
        fail: true,
        ..Default::default()
    };
    let r = reconciler(&state, store);
    assert!(pass(&r, &mut Memory::default()).await.is_err());
    assert!(writes(&state).is_empty());
}

/// A generation the provider could not have written never names a prefix
/// to list or verify: the session ends with `missing`, without asking S3.
#[tokio::test]
async fn an_invalid_generation_is_recorded_as_missing_without_probing() {
    const BAD: &str = "0123456789ABCDEF0123456789ABCDEF";
    let planted = format!("dev/{BAD}/x.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({(INITIAL_POD): "pod-1", (LIFECYCLE): "ending", (GENERATION): BAD}),
        );
        s.sandboxes.insert("s".into(), sb);
    }
    let r = reconciler(&state, store_with(std::slice::from_ref(&planted)));
    let mut memory = Memory::default();
    let gone = pod(
        &state.lock().unwrap(),
        "s",
        "pod-1",
        600,
        terminated(Some(&receipt(&planted))),
    );
    observe(&mut memory, gone);
    pass(&r, &mut memory).await.unwrap();
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        "missing"
    );
    assert!(r.store.probes.lock().unwrap().is_empty());
}

/// The exact receipt bytes buzz-acp writes (#13's wire format), not a
/// re-serialization of the reaper's own type.
#[tokio::test]
async fn the_harness_receipt_wire_format_is_accepted() {
    const KEY: &str =
        "dev/0123456789abcdef0123456789abcdef/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz";
    const RECEIPT: &str = r#"{"version":1,"checkpoint":"dev/0123456789abcdef0123456789abcdef/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz"}"#;
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let p = pod(&s, "s", "pod-1", 600, terminated(Some(RECEIPT)));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(&[KEY.to_string()]));
    assert_eq!(
        pass(&r, &mut Memory::default()).await.unwrap().tombstoned,
        1
    );
    assert_eq!(
        stored(&state, "s")["metadata"]["annotations"][CHECKPOINT],
        KEY
    );
}

/// Recovery replaces the expired tombstone (new uid, Running) between the
/// reaper's read and its DELETE. The uid precondition fails, and the reaper
/// re-reads and leaves the new session alone.
#[tokio::test]
async fn a_recovery_racing_the_expiry_delete_is_left_alone() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let old = sandbox(
            &s,
            "s",
            31 * 24 * 3600,
            "Suspended",
            json!({(LIFECYCLE): "ended", (ENDED_AT): ago(&s, 30 * 24 * 3600),
                (ENDED_REASON): "stopped", (CHECKPOINT): "missing"}),
        );
        let now = ago(&s, 0);
        s.sandboxes.insert("s".into(), old);
        s.race = Some((
            "s".into(),
            json!({"metadata": {"uid": "sb-s-recovered", "creationTimestamp": now,
                "annotations": {(LIFECYCLE): null, (ENDED_AT): null, (ENDED_REASON): null,
                    (CHECKPOINT): null, (RECOVERED_FROM): GENERATION_ID,
                    (GENERATION): "fedcba9876543210fedcba9876543210"}},
                "spec": {"operatingMode": "Running"}}),
        ));
    }
    let r = reconciler(&state, FakeStore::default());
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.conflicts, 1);
    assert_eq!(summary.deleted, 0);
    assert_eq!(summary.states.get("binding"), Some(&1));
    let sent = writes(&state);
    assert_eq!(sent.len(), 1, "only the refused DELETE");
    assert_eq!(sent[0].method, http::Method::DELETE);
    let live = stored(&state, "s");
    assert_eq!(live["metadata"]["uid"], "sb-s-recovered");
    assert_eq!(live["spec"]["operatingMode"], "Running");
}

/// A deploy binds the first Pod while the reaper's bind-abandoned tombstone
/// is in flight. The CAS fails, and the re-read session is Active.
#[tokio::test]
async fn a_bind_racing_the_abandoned_tombstone_is_left_alone() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let unbound = sandbox(&s, "s", 1300, "Running", json!({}));
        let running = pod(&s, "s", "pod-1", 30, json!({"running": {}}));
        s.sandboxes.insert("s".into(), unbound);
        s.pods.insert("s".into(), running);
        s.race = Some((
            "s".into(),
            json!({"metadata": {"annotations": {(INITIAL_POD): "pod-1"}}}),
        ));
    }
    let r = reconciler(&state, FakeStore::default());
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.conflicts, 1);
    assert_eq!(summary.tombstoned, 0);
    assert_eq!(summary.states.get("active"), Some(&1));
    let sent = writes(&state);
    assert_eq!(sent.len(), 1, "only the refused PATCH");
    assert_eq!(
        sent[0].body["metadata"]["annotations"][ENDED_REASON],
        "bind-abandoned"
    );
    let live = stored(&state, "s");
    assert_eq!(live["spec"]["operatingMode"], "Running");
    assert!(live["metadata"]["annotations"].get(LIFECYCLE).is_none());
}

/// A Sandbox that changes before every write is retried MAX_ATTEMPTS times,
/// then deferred to the next pass as a failure.
#[tokio::test]
async fn a_sandbox_that_keeps_changing_is_deferred_after_max_attempts() {
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 5000, "Running", json!({}));
        s.sandboxes.insert("s".into(), sb);
        s.race = Some((
            "s".into(),
            json!({"metadata": {"annotations": {"example.com/touched": "yes"}}}),
        ));
        s.sticky_race = true;
    }
    let r = reconciler(&state, FakeStore::default());
    assert!(pass(&r, &mut Memory::default()).await.is_err());
    let sent = writes(&state);
    assert_eq!(sent.len(), MAX_ATTEMPTS);
    assert!(sent.iter().all(|c| c.method == http::Method::PATCH));
    assert!(stored(&state, "s")["metadata"]["annotations"]
        .get(LIFECYCLE)
        .is_none());
}

/// The namespace loop: the Pod watch's Delete event carries the receipt into
/// memory, the next pass records that receipt's key (not the newer key a
/// listing would pick), and each pass is recorded in health.
#[tokio::test(start_paused = true)]
async fn the_namespace_loop_keeps_receipts_from_watched_deletions() {
    let interval = Duration::from_secs(30);
    let newer = format!("dev/{GENERATION_ID}/ffffffff-0000-0000-0000-000000000000.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        // A stop is draining: the Pod is still there and still running.
        let sb = sandbox(
            &s,
            "s",
            600,
            "Suspended",
            json!({(INITIAL_POD): "pod-1", (LIFECYCLE): "ending", (ENDED_REASON): "stopped"}),
        );
        let running = pod(&s, "s", "pod-1", 600, json!({"running": {}}));
        let mut exited = pod(&s, "s", "pod-1", 600, terminated(Some(&receipt(&key()))));
        exited["metadata"]["resourceVersion"] = "2".into();
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), running);
        s.watch = vec![json!({"type": "DELETED", "object": exited})];
    }
    let reconciler = Arc::new(reconciler(&state, store_with(&[key(), newer])));
    let health = Arc::new(Health::new([NS.to_string()], interval));
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_namespace(
        Arc::clone(&reconciler),
        NS.to_string(),
        config(),
        interval,
        Arc::clone(&health),
        cancel.clone(),
    ));
    tokio::time::sleep(interval * 3 / 2).await;
    cancel.cancel();
    task.await.unwrap();
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[LIFECYCLE], LIFECYCLE_ENDED);
    assert_eq!(annotations[CHECKPOINT], key());
    assert!(health.live());
    assert!(health.ready());
}

/// A deny-only session saves below `<developer prefix>deny-only/` (B4). Its
/// receipt is verified there, so its thread can be restored from it later.
#[tokio::test]
async fn a_deny_only_session_records_its_checkpoint_under_the_deny_only_prefix() {
    let deny_only =
        format!("dev/deny-only/{GENERATION_ID}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(&s, "s", 600, "Running", json!({(INITIAL_POD): "pod-1"}));
        let p = pod(
            &s,
            "s",
            "pod-1",
            600,
            terminated(Some(&receipt(&deny_only))),
        );
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(std::slice::from_ref(&deny_only)));
    assert_eq!(
        pass(&r, &mut Memory::default()).await.unwrap().tombstoned,
        1
    );
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[CHECKPOINT], deny_only);
    assert_eq!(annotations[CHECKPOINT_SOURCE], "receipt");
}

/// A deny-only session restored from its thread's earlier deny-only
/// checkpoint, that saved nothing of its own, carries that checkpoint
/// forward.
#[tokio::test]
async fn a_failed_deny_only_recovery_carries_its_restore_checkpoint_forward() {
    const PREVIOUS: &str = "fedcba9876543210fedcba9876543210";
    let original = format!("dev/deny-only/{PREVIOUS}/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz");
    let state = fake::Shared::default();
    {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "s",
            600,
            "Running",
            json!({
                (INITIAL_POD): "pod-1",
                (RESTORE_CHECKPOINT): original,
                (RECOVERED_FROM): PREVIOUS,
            }),
        );
        let p = pod(&s, "s", "pod-1", 600, terminated(None));
        s.sandboxes.insert("s".into(), sb);
        s.pods.insert("s".into(), p);
    }
    let r = reconciler(&state, store_with(std::slice::from_ref(&original)));
    let mut memory = Memory::default();
    pass(&r, &mut memory).await.unwrap();
    state.lock().unwrap().now += chrono::Duration::seconds(24 * 3600);
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 1);
    let annotations = &stored(&state, "s")["metadata"]["annotations"];
    assert_eq!(annotations[CHECKPOINT], original);
    assert_eq!(annotations[CHECKPOINT_SOURCE], "inherited");
}

#[test]
fn uptime_seconds_clamps_skew_and_handles_missing_timestamp() {
    let now = DateTime::from_timestamp(1_800_000_600, 0).unwrap();
    let created = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let future = DateTime::from_timestamp(1_800_000_900, 0).unwrap();
    assert_eq!(uptime_seconds(Some(created), now), Some(600));
    assert_eq!(uptime_seconds(Some(now), now), Some(0));
    assert_eq!(uptime_seconds(Some(future), now), Some(0));
    assert_eq!(uptime_seconds(None, now), None);
}

#[test]
fn tombstone_stamps_uptime_and_checkpoint_bytes_and_exports_bounded_metrics() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let state = fake::Shared::default();
    let ckpt_key = key();
    {
        let mut s = state.lock().unwrap();
        // Two active sandboxes (120s and 480s old).
        let active_young = sandbox(
            &s,
            "active-young",
            120,
            "Running",
            json!({(INITIAL_POD): "pod-y"}),
        );
        let pod_young = pod(&s, "active-young", "pod-y", 120, json!({"running": {}}));
        let active_old = sandbox(
            &s,
            "active-old",
            480,
            "Running",
            json!({(INITIAL_POD): "pod-o"}),
        );
        let pod_old = pod(&s, "active-old", "pod-o", 480, json!({"running": {}}));
        // One completed sandbox (900s old) with verified receipt & S3 byte size.
        let done = sandbox(
            &s,
            "done-sb",
            900,
            "Running",
            json!({(INITIAL_POD): "pod-d"}),
        );
        let pod_done = pod(
            &s,
            "done-sb",
            "pod-d",
            900,
            terminated(Some(&receipt(&ckpt_key))),
        );
        // One already-tombstoned sandbox with a confirmed checkpoint key.
        let ended_with_ckpt = sandbox(
            &s,
            "ended-ckpt",
            3600,
            "Suspended",
            json!({
                (LIFECYCLE): LIFECYCLE_ENDED,
                (ENDED_REASON): "stopped",
                (ENDED_AT): ago(&s, 60),
                (CHECKPOINT): "dev/fedcba9876543210fedcba9876543210/prev.tar.gz",
                (CHECKPOINT_SOURCE): "receipt",
            }),
        );
        // One already-tombstoned sandbox with missing checkpoint (should not count as observed).
        let ended_missing = sandbox(
            &s,
            "ended-missing",
            3600,
            "Suspended",
            json!({
                (LIFECYCLE): LIFECYCLE_ENDED,
                (ENDED_REASON): "lost",
                (ENDED_AT): ago(&s, 60),
                (CHECKPOINT): "missing",
            }),
        );
        s.sandboxes.insert("active-young".into(), active_young);
        s.pods.insert("active-young".into(), pod_young);
        s.sandboxes.insert("active-old".into(), active_old);
        s.pods.insert("active-old".into(), pod_old);
        s.sandboxes.insert("done-sb".into(), done);
        s.pods.insert("done-sb".into(), pod_done);
        s.sandboxes.insert("ended-ckpt".into(), ended_with_ckpt);
        s.sandboxes.insert("ended-missing".into(), ended_missing);
    }

    let store = FakeStore {
        keys: vec![ckpt_key.clone()],
        sizes: HashMap::from([(ckpt_key.clone(), 5_242_880)]),
        ..Default::default()
    };
    let _enter = rt.enter();
    let r = reconciler(&state, store);

    let recorder = prometheus_builder().build_recorder();
    let handle = recorder.handle();
    let mut memory = Memory::default();
    let summary = metrics::with_local_recorder(&recorder, || {
        describe_telemetry_metrics();
        rt.block_on(async {
            let res = pass(&r, &mut memory).await;
            record_pass(NS, &res);
            res
        })
    })
    .unwrap();

    assert_eq!(summary.tombstoned, 1);
    assert_eq!(summary.active_uptime_seconds_total, 600);
    assert_eq!(summary.active_oldest_uptime_seconds, 480);
    // 1 newly tombstoned with confirmed checkpoint + 1 existing tombstone with confirmed checkpoint.
    assert_eq!(summary.checkpoint_objects_observed, 2);

    let annotations = &stored(&state, "done-sb")["metadata"]["annotations"];
    assert_eq!(annotations[ANNOTATION_UPTIME_SECONDS], "900");
    assert_eq!(annotations[ANNOTATION_CHECKPOINT_BYTES], "5242880");

    let rendered = handle.render();
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_active_uptime_seconds_total{{namespace=\"{NS}\"}} 600"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_active_oldest_uptime_seconds{{namespace=\"{NS}\"}} 480"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_checkpoint_objects_observed{{namespace=\"{NS}\"}} 2"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_session_duration_seconds_sum{{namespace=\"{NS}\",reason=\"completed\"}} 900"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_checkpoint_bytes_sum{{namespace=\"{NS}\",source=\"receipt\"}} 5242880"
        )),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "buzz_sandbox_checkpoint_bytes_total{{namespace=\"{NS}\"}} 5242880"
        )),
        "{rendered}"
    );
    // Cardinality guardrail: never include pod_name or agent_pubkey labels.
    assert!(!rendered.contains("pod_name="), "{rendered}");
    assert!(!rendered.contains("agent_pubkey="), "{rendered}");
    assert!(!rendered.contains("done-sb"), "{rendered}");
}

#[tokio::test]
async fn empty_namespace_reports_zero_active_uptime_gauges() {
    let state = fake::Shared::default();
    let r = reconciler(&state, FakeStore::default());
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.active_uptime_seconds_total, 0);
    assert_eq!(summary.active_oldest_uptime_seconds, 0);
    assert_eq!(summary.checkpoint_objects_observed, 0);
}

fn test_signing_identity() -> crate::mentions::Identity {
    let keys = nostr::Keys::generate();
    let owner_keys = nostr::Keys::generate();
    crate::mentions::Identity {
        name: "test-agent".into(),
        namespace: NS.into(),
        revision: "1".into(),
        registered_at: 0,
        owner: owner_keys.public_key(),
        keys,
        auth: nostr::Tag::parse(["auth", &owner_keys.public_key().to_hex()]).unwrap(),
        relay: "wss://relay.example.test".into(),
    }
}

fn failed_tag_detail(event: &nostr::Event) -> Option<String> {
    event.tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.first().map(String::as_str) == Some(crate::pod_failure_watch::SANDBOX_FAILED_TAG))
            .then(|| slice.get(2).cloned())
            .flatten()
    })
}

/// Regression: OOMKilled (exit 137) vs Error (exit 137) stay distinct through
/// reconcile tombstone -> Pod cleanup -> post-cleanup Buzz failure notice.
#[tokio::test]
async fn failure_cleanup_notice_distinguishes_oomkilled_from_error_137_without_pod() {
    let state = fake::Shared::default();
    let now = {
        let mut s = state.lock().unwrap();
        let sb_oom = sandbox(
            &s,
            "sb-oom",
            120,
            "Running",
            json!({ (INITIAL_POD): "pod-oom" }),
        );
        s.sandboxes.insert("sb-oom".into(), sb_oom);
        let sb_err137 = sandbox(
            &s,
            "sb-err137",
            120,
            "Running",
            json!({ (INITIAL_POD): "pod-err137" }),
        );
        s.sandboxes.insert("sb-err137".into(), sb_err137);
        let mut oom_pod = pod(
            &s,
            "sb-oom",
            "pod-oom",
            120,
            json!({
                "terminated": {
                    "exitCode": 137,
                    "signal": 9,
                    "reason": "OOMKilled",
                    "finishedAt": "2027-01-15T08:00:00Z",
                    "message": "SECRET_TOKEN=do-not-persist customer-data"
                }
            }),
        );
        oom_pod["spec"] = json!({
            "containers": [{
                "name": "agent",
                "resources": { "limits": { "memory": "4Gi", "cpu": "2" } }
            }]
        });
        oom_pod["status"]["phase"] = json!("Failed");
        oom_pod["status"]["message"] = json!("raw pod message secret");
        s.pods.insert("sb-oom".into(), oom_pod);

        let mut err137_pod = pod(
            &s,
            "sb-err137",
            "pod-err137",
            120,
            json!({
                "terminated": {
                    "exitCode": 137,
                    "reason": "Error",
                    "finishedAt": "2027-01-15T08:00:00Z",
                    "message": "raw error termination message"
                }
            }),
        );
        err137_pod["status"]["phase"] = json!("Failed");
        s.pods.insert("sb-err137".into(), err137_pod);
        s.now
    };

    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    let summary = pass(&r, &mut memory).await.unwrap();
    assert_eq!(summary.tombstoned, 2);

    // Simulate Sandbox controller deleting Pods after `operatingMode: Suspended`.
    {
        let mut s = state.lock().unwrap();
        s.pods.clear();
    }

    let identity = test_signing_identity();
    let thread_root = "b".repeat(64);

    // 1. OOMKilled tombstone observed with pod = None
    let oom_sb: DynamicObject = serde_json::from_value(stored(&state, "sb-oom")).unwrap();
    assert_eq!(annotation(&oom_sb, ENDED_REASON), Some("failed"));
    let oom_raw = annotation(&oom_sb, FAILURE_DIAGNOSTICS).expect("persisted OOM diagnostics");
    assert!(!oom_raw.contains("SECRET_TOKEN"));
    assert!(!oom_raw.contains("customer-data"));
    assert!(!oom_raw.contains("raw pod message"));
    let oom_parsed = FailureDiagnostics::parse_for_sandbox(&oom_sb).unwrap();
    assert!(oom_parsed.resources.as_ref().unwrap().usage.is_none());
    assert_eq!(oom_parsed.resources.as_ref().unwrap().limits.len(), 1);

    let oom_detail =
        crate::pod_failure_watch::failure_detail(&oom_sb, None, &owner(), now).unwrap();
    assert_eq!(
        oom_detail,
        "OOMKilled (exit 137, signal 9); pod phase Failed; limit agent mem 4Gi/cpu 2"
    );
    let oom_event = crate::pod_failure_watch::build_failure_notice(
        &identity,
        "chan-1",
        &thread_root,
        "sb-oom",
        &oom_detail,
    )
    .unwrap();
    assert!(oom_event.verify().is_ok());
    assert!(oom_event.content.contains(&oom_detail));
    assert_eq!(
        failed_tag_detail(&oom_event).as_deref(),
        Some(oom_detail.as_str())
    );

    // 2. Error (exit 137) tombstone observed with pod = None — must NOT infer OOMKilled
    let err_sb: DynamicObject = serde_json::from_value(stored(&state, "sb-err137")).unwrap();
    assert_eq!(annotation(&err_sb, ENDED_REASON), Some("failed"));
    let err_detail =
        crate::pod_failure_watch::failure_detail(&err_sb, None, &owner(), now).unwrap();
    assert_eq!(err_detail, "Error (exit 137); pod phase Failed");
    assert!(!err_detail.contains("OOM"));
    let err_event = crate::pod_failure_watch::build_failure_notice(
        &identity,
        "chan-1",
        &thread_root,
        "sb-err137",
        &err_detail,
    )
    .unwrap();
    assert!(err_event.verify().is_ok());
    assert_eq!(
        failed_tag_detail(&err_event).as_deref(),
        Some(err_detail.as_str())
    );
}

/// Regression: Pod eviction without containerStatuses captured by Pod watch
/// survives Pod disappearance -> Lost tombstone -> Buzz failure notice.
#[tokio::test]
async fn eviction_without_container_state_survives_pod_disappearance_and_cleanup() {
    let state = fake::Shared::default();
    let evicted_pod: Pod = serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "sb-evict",
            "namespace": NS,
            "uid": "pod-evict",
            "labels": {(LABEL_MANAGED_BY): MANAGED_BY, (LABEL_BINDING_VERSION): "2"},
            "ownerReferences": [{
                "apiVersion": "agents.x-k8s.io/v1beta1",
                "kind": "Sandbox",
                "name": "sb-evict",
                "uid": "sb-sb-evict",
                "controller": true
            }]
        },
        "status": {
            "phase": "Failed",
            "reason": "Evicted",
            "message": "The node was low on resource: ephemeral-storage. SECRET=nope"
        }
    }))
    .unwrap();

    {
        let mut s = state.lock().unwrap();
        let sb_evict = sandbox(
            &s,
            "sb-evict",
            300,
            "Running",
            json!({ (INITIAL_POD): "pod-evict" }),
        );
        s.sandboxes.insert("sb-evict".into(), sb_evict);
    }

    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    // Pod watch observes the evicted Pod right before Kubernetes deletes it.
    memory.observe_pod(&evicted_pod);

    // First pass sees Pod absent -> starts LOST_GRACE_SECS timer.
    let first = pass(&r, &mut memory).await.unwrap();
    assert_eq!(first.tombstoned, 0);

    // Advance past LOST_GRACE_SECS; Pod is still absent -> tombstones as `lost`
    // while persisting the cached eviction diagnostics.
    let now = {
        let mut s = state.lock().unwrap();
        s.now += chrono::Duration::seconds(buzz_backend_kubernetes::lifecycle::LOST_GRACE_SECS);
        s.now
    };
    let second = pass(&r, &mut memory).await.unwrap();
    assert_eq!(second.tombstoned, 1);

    let sb: DynamicObject = serde_json::from_value(stored(&state, "sb-evict")).unwrap();
    assert_eq!(annotation(&sb, ENDED_REASON), Some("lost"));
    let raw = annotation(&sb, FAILURE_DIAGNOSTICS).expect("eviction diagnostics persisted");
    assert!(!raw.contains("SECRET=nope"));
    assert!(!raw.contains("The node was low"));

    let detail = crate::pod_failure_watch::failure_detail(&sb, None, &owner(), now).unwrap();
    assert_eq!(detail, "pod Evicted (phase Failed)");
}

/// Regression: native `tools` sidecar OOMKilled is preserved alongside `agent`
/// failure after Pod cleanup.
#[tokio::test]
async fn sidecar_tools_oomkilled_is_preserved_after_cleanup() {
    let state = fake::Shared::default();
    let now = {
        let mut s = state.lock().unwrap();
        let sb_tools = sandbox(
            &s,
            "sb-tools",
            120,
            "Running",
            json!({ (INITIAL_POD): "pod-tools" }),
        );
        s.sandboxes.insert("sb-tools".into(), sb_tools);
        let mut tools_pod = pod(
            &s,
            "sb-tools",
            "pod-tools",
            120,
            json!({ "terminated": { "exitCode": 1, "reason": "Error" } }),
        );
        tools_pod["spec"] = json!({
            "initContainers": [{
                "name": "tools",
                "resources": { "limits": { "memory": "8Gi" } }
            }],
            "containers": [{
                "name": "agent",
                "resources": { "limits": { "memory": "2Gi" } }
            }]
        });
        tools_pod["status"]["phase"] = json!("Failed");
        tools_pod["status"]["initContainerStatuses"] = json!([{
            "name": "tools",
            "image": "i",
            "imageID": "",
            "ready": false,
            "restartCount": 0,
            "state": { "terminated": { "exitCode": 137, "signal": 9, "reason": "OOMKilled" } }
        }]);
        s.pods.insert("sb-tools".into(), tools_pod);
        s.now
    };

    let r = reconciler(&state, FakeStore::default());
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.tombstoned, 1);

    let sb: DynamicObject = serde_json::from_value(stored(&state, "sb-tools")).unwrap();
    let detail = crate::pod_failure_watch::failure_detail(&sb, None, &owner(), now).unwrap();
    assert_eq!(
        detail,
        "Error (exit 1); tools: OOMKilled (exit 137, signal 9); pod phase Failed; limit agent mem 2Gi, tools mem 8Gi"
    );
}

/// Regression: clean completion leaves no failure diagnostics, clears any stale
/// annotation, and produces no failure notice.
#[tokio::test]
async fn clean_completion_writes_no_failure_diagnostics_and_clears_stale_annotation() {
    let state = fake::Shared::default();
    let ckpt = key();
    let now = {
        let mut s = state.lock().unwrap();
        let sb_clean = sandbox(
            &s,
            "sb-clean",
            120,
            "Running",
            json!({
                (INITIAL_POD): "pod-clean",
                (FAILURE_DIAGNOSTICS): "{\"stale\":true}"
            }),
        );
        s.sandboxes.insert("sb-clean".into(), sb_clean);
        let mut clean_pod = pod(
            &s,
            "sb-clean",
            "pod-clean",
            120,
            terminated(Some(&receipt(&ckpt))),
        );
        clean_pod["status"]["phase"] = json!("Succeeded");
        s.pods.insert("sb-clean".into(), clean_pod);
        s.now
    };

    let r = reconciler(&state, store_with(&[ckpt]));
    let summary = pass(&r, &mut Memory::default()).await.unwrap();
    assert_eq!(summary.tombstoned, 1);

    let sb: DynamicObject = serde_json::from_value(stored(&state, "sb-clean")).unwrap();
    assert_eq!(annotation(&sb, ENDED_REASON), Some("completed"));
    assert_eq!(annotation(&sb, FAILURE_DIAGNOSTICS), None);
    assert_eq!(
        crate::pod_failure_watch::failure_detail(&sb, None, &owner(), now),
        None
    );
}

/// Regression: transient `ErrImagePull` during startup grace is cached, cleared
/// once the same Pod UID recovers to healthy `Running` with `agent` running,
/// and does not leak into a later `Lost` tombstone or Buzz failure notice.
#[tokio::test]
async fn transient_startup_error_is_cleared_after_recovery_and_later_pod_loss() {
    let state = fake::Shared::default();
    let other_failing_pod = {
        let mut s = state.lock().unwrap();
        let sb = sandbox(
            &s,
            "sb-recover",
            10,
            "Running",
            json!({ (INITIAL_POD): "pod-recover" }),
        );
        s.sandboxes.insert("sb-recover".into(), sb);

        // Keep a second bound Sandbox so `memory.retain` preserves `pod-other`
        // across passes while we verify recovery only clears the recovered UID.
        let sb_other = sandbox(
            &s,
            "sb-other",
            10,
            "Running",
            json!({ (INITIAL_POD): "pod-other" }),
        );
        s.sandboxes.insert("sb-other".into(), sb_other);

        let mut startup_err = pod(
            &s,
            "sb-recover",
            "pod-recover",
            10,
            json!({ "waiting": { "reason": "ErrImagePull" } }),
        );
        startup_err["status"]["phase"] = json!("Pending");
        s.pods.insert("sb-recover".into(), startup_err);

        let mut other = pod(
            &s,
            "sb-other",
            "pod-other",
            10,
            json!({ "waiting": { "reason": "ErrImagePull" } }),
        );
        other["status"]["phase"] = json!("Pending");
        other
    };

    let r = reconciler(&state, FakeStore::default());
    let mut memory = Memory::default();
    observe(&mut memory, other_failing_pod);

    // 1. Within startup grace, ErrImagePull is cached and not yet tombstoned.
    let grace_pass = pass(&r, &mut memory).await.unwrap();
    assert_eq!(grace_pass.tombstoned, 0);
    assert!(memory.diagnostics.contains_key("pod-recover"));
    assert!(memory.diagnostics.contains_key("pod-other"));

    // 2. Same Pod UID recovers to Running with its agent container running.
    {
        let mut s = state.lock().unwrap();
        let mut healthy = pod(
            &s,
            "sb-recover",
            "pod-recover",
            20,
            json!({ "running": {} }),
        );
        healthy["status"]["phase"] = json!("Running");
        healthy["status"]["containerStatuses"][0]["ready"] = json!(true);
        s.pods.insert("sb-recover".into(), healthy);
    }
    let recovered_pass = pass(&r, &mut memory).await.unwrap();
    assert_eq!(recovered_pass.tombstoned, 0);
    assert!(
        !memory.diagnostics.contains_key("pod-recover"),
        "stale startup diagnostics must clear once the same pod recovers"
    );
    assert!(
        memory.diagnostics.contains_key("pod-other"),
        "recovery of one pod UID must preserve diagnostics cached for other UIDs"
    );

    // 3. Pod later disappears and ages past LOST_GRACE_SECS -> Lost tombstone.
    {
        let mut s = state.lock().unwrap();
        s.pods.remove("sb-recover");
    }
    assert_eq!(pass(&r, &mut memory).await.unwrap().tombstoned, 0);
    let now = {
        let mut s = state.lock().unwrap();
        s.now += chrono::Duration::seconds(buzz_backend_kubernetes::lifecycle::LOST_GRACE_SECS);
        s.now
    };
    let lost_pass = pass(&r, &mut memory).await.unwrap();
    assert_eq!(lost_pass.tombstoned, 2);

    let sb: DynamicObject = serde_json::from_value(stored(&state, "sb-recover")).unwrap();
    assert_eq!(annotation(&sb, ENDED_REASON), Some("lost"));
    assert_eq!(
        annotation(&sb, FAILURE_DIAGNOSTICS),
        None,
        "stale ErrImagePull must not appear in the Lost tombstone"
    );
    let sb_other: DynamicObject = serde_json::from_value(stored(&state, "sb-other")).unwrap();
    assert_eq!(annotation(&sb_other, ENDED_REASON), Some("lost"));
    assert!(
        annotation(&sb_other, FAILURE_DIAGNOSTICS).is_some(),
        "unrecovered sibling UID must still carry its cached failure diagnostics"
    );
    let recover_event = events(&state)
        .into_iter()
        .find(|e| e["involvedObject"]["name"] == "sb-recover")
        .expect("SessionEnded event for sb-recover");
    let event_msg = recover_event["message"].as_str().unwrap_or_default();
    assert!(!event_msg.contains("ErrImagePull"), "{event_msg}");
    assert!(!event_msg.contains("diagnostics:"), "{event_msg}");

    let detail = crate::pod_failure_watch::failure_detail(&sb, None, &owner(), now).unwrap();
    assert_eq!(detail, "pod lost");
    assert!(!detail.contains("ErrImagePull"), "{detail}");

    let identity = test_signing_identity();
    let thread_root = "b".repeat(64);
    let notice = crate::pod_failure_watch::build_failure_notice(
        &identity,
        "chan-1",
        &thread_root,
        "sb-recover",
        &detail,
    )
    .unwrap();
    assert!(notice.verify().is_ok());
    assert!(!notice.content.contains("ErrImagePull"));
    assert_eq!(failed_tag_detail(&notice).as_deref(), Some("pod lost"));
}

/// Regression: `Memory::observe_pod` preserves cached diagnostics on incomplete
/// observations (missing status, missing phase, missing containerStatuses,
/// non-running agent), preserves genuine sidecar failures (`tools`), preserves
/// checkpoint receipts, and records a real subsequent failure after recovery.
#[tokio::test]
async fn diagnostics_memory_preserves_incomplete_status_sidecar_and_subsequent_failure() {
    let s = fake::State::default();
    let mut memory = Memory::default();

    // Seed a cached startup failure for pod-partial and a checkpoint receipt for pod-receipt.
    let mut initial_err = pod(
        &s,
        "sb-partial",
        "pod-partial",
        10,
        json!({ "waiting": { "reason": "ErrImagePull" } }),
    );
    initial_err["status"]["phase"] = json!("Pending");
    observe(&mut memory, initial_err);
    observe(
        &mut memory,
        pod(
            &s,
            "sb-receipt",
            "pod-receipt",
            10,
            terminated(Some(&receipt(&key()))),
        ),
    );
    assert!(memory.diagnostics.contains_key("pod-partial"));
    assert!(memory.receipts.contains_key("pod-receipt"));

    // Incomplete observations for pod-partial must NOT clear cached failure evidence.
    let partial_observations = [
        // Missing status entirely.
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "sb-partial", "namespace": NS, "uid": "pod-partial" }
        }),
        // Running phase without containerStatuses.
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "sb-partial", "namespace": NS, "uid": "pod-partial" },
            "status": { "phase": "Running" }
        }),
        // Agent running without Pod phase.
        pod(
            &s,
            "sb-partial",
            "pod-partial",
            15,
            json!({ "running": {} }),
        ),
        // Non-Running phase with agent running.
        {
            let mut p = pod(
                &s,
                "sb-partial",
                "pod-partial",
                15,
                json!({ "running": {} }),
            );
            p["status"]["phase"] = json!("Pending");
            p
        },
        // Running phase with agent not running (non-fatal waiting).
        {
            let mut p = pod(
                &s,
                "sb-partial",
                "pod-partial",
                15,
                json!({ "waiting": { "reason": "ContainerCreating" } }),
            );
            p["status"]["phase"] = json!("Running");
            p
        },
    ];
    for obs in partial_observations {
        observe(&mut memory, obs);
        assert!(
            memory.diagnostics.contains_key("pod-partial"),
            "partial observation must not clear cached diagnostics"
        );
    }

    // Genuine current failure in `tools` sidecar while `agent` is running must be preserved.
    let mut sidecar_fail = pod(
        &s,
        "sb-partial",
        "pod-partial",
        20,
        json!({ "running": {} }),
    );
    sidecar_fail["status"]["phase"] = json!("Running");
    sidecar_fail["status"]["initContainerStatuses"] = json!([{
        "name": "tools",
        "image": "i",
        "imageID": "",
        "ready": false,
        "restartCount": 0,
        "state": { "terminated": { "exitCode": 137, "signal": 9, "reason": "OOMKilled" } }
    }]);
    observe(&mut memory, sidecar_fail);
    let sidecar_detail = memory
        .diagnostics
        .get("pod-partial")
        .and_then(PodDiagnosticSnapshot::summary_detail)
        .expect("tools sidecar failure must remain cached");
    assert!(
        sidecar_detail.contains("tools: OOMKilled (exit 137, signal 9)"),
        "{sidecar_detail}"
    );
    assert!(
        memory.receipts.contains_key("pod-receipt"),
        "receipt cache must remain unaffected"
    );

    // End-to-end: transient ErrImagePull -> healthy recovery -> real subsequent
    // Evicted failure -> Pod disappearance -> Lost tombstone carries Evicted,
    // not the cleared ErrImagePull.
    let state = fake::Shared::default();
    {
        let mut st = state.lock().unwrap();
        let sb = sandbox(
            &st,
            "sb-refail",
            10,
            "Running",
            json!({ (INITIAL_POD): "pod-refail" }),
        );
        st.sandboxes.insert("sb-refail".into(), sb);
        let mut startup_err = pod(
            &st,
            "sb-refail",
            "pod-refail",
            10,
            json!({ "waiting": { "reason": "ErrImagePull" } }),
        );
        startup_err["status"]["phase"] = json!("Pending");
        st.pods.insert("sb-refail".into(), startup_err);
    }
    let r = reconciler(&state, FakeStore::default());
    let mut mem = Memory::default();
    assert_eq!(pass(&r, &mut mem).await.unwrap().tombstoned, 0);
    assert!(mem.diagnostics.contains_key("pod-refail"));

    // Healthy recovery clears transient ErrImagePull.
    {
        let mut st = state.lock().unwrap();
        let mut healthy = pod(&st, "sb-refail", "pod-refail", 20, json!({ "running": {} }));
        healthy["status"]["phase"] = json!("Running");
        st.pods.insert("sb-refail".into(), healthy);
    }
    assert_eq!(pass(&r, &mut mem).await.unwrap().tombstoned, 0);
    assert!(!mem.diagnostics.contains_key("pod-refail"));

    // Subsequent real failure (Evicted) observed by Pod watch before Pod disappears.
    let evicted = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "sb-refail",
            "namespace": NS,
            "uid": "pod-refail"
        },
        "status": {
            "phase": "Failed",
            "reason": "Evicted"
        }
    });
    observe(&mut mem, evicted);
    {
        let mut st = state.lock().unwrap();
        st.pods.remove("sb-refail");
    }
    assert_eq!(pass(&r, &mut mem).await.unwrap().tombstoned, 0);
    let now = {
        let mut st = state.lock().unwrap();
        st.now += chrono::Duration::seconds(buzz_backend_kubernetes::lifecycle::LOST_GRACE_SECS);
        st.now
    };
    assert_eq!(pass(&r, &mut mem).await.unwrap().tombstoned, 1);

    let sb: DynamicObject = serde_json::from_value(stored(&state, "sb-refail")).unwrap();
    assert_eq!(annotation(&sb, ENDED_REASON), Some("lost"));
    let detail = crate::pod_failure_watch::failure_detail(&sb, None, &owner(), now).unwrap();
    assert_eq!(detail, "pod Evicted (phase Failed)");
    assert!(!detail.contains("ErrImagePull"), "{detail}");
}
