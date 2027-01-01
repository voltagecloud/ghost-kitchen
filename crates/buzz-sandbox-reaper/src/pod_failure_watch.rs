//! Fast thread notification when a managed Sandbox Pod crashes or fails startup.
//!
//! `buzz-sandbox-reaper reconcile` intentionally stays Kubernetes-only with no
//! Secret or relay access. This watcher runs inside `buzz-sandbox-reaper serve`
//! (which already holds developer namespace Secret read access and relay
//! connectivity) and posts a single signed failure notice to the Sandbox's
//! bound Buzz thread whenever a Pod terminates non-zero, stalls in a fatal
//! waiting reason, or is tombstoned as failed/lost.
//!
//! This unblocks `buzz acp-bridge` (single-agent and thread modes), Paseo's
//! `notifyOnFinish`, `delegated-watch`, and Order Up within seconds instead of
//! waiting on long session deadlines.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use buzz_backend_kubernetes::lifecycle::{
    self, annotation, sandbox_resource, EndedReason, FailureDiagnostics, Lifecycle, Observation,
    PodDiagnosticSnapshot, State, ANNOTATION_PUBKEY_FULL, CHANNEL, ENDED_REASON, GENERATION,
    LABEL_BINDING_VERSION, LABEL_MANAGED_BY, MANAGED_BY, OWNER, SANDBOX_BINDING_VERSION, THREAD,
};
use chrono::Utc;
use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::core::DynamicObject;
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::manager::{Developer, Manager};
use crate::mentions::Identity;
use crate::mobile_launch::{relay_endpoint, Registration};

/// Annotation stamped once a pod-failure notice has been published for a
/// Sandbox generation, preventing duplicate notices across manager restarts.
pub const FAILURE_NOTIFIED: &str = "sandbox.voltage.cloud/failure-notified";

/// Custom tag on kind-9 failure notices so `buzz acp-bridge` immediately
/// fails the active ACP turn rather than silently ending it as `idle`.
pub const SANDBOX_FAILED_TAG: &str = "buzz-sandbox-failed";

const SCAN_INTERVAL: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_NOTIFIED_ENTRIES: usize = 2048;

/// Bounded FIFO deduplication ring for `(sandbox_name, generation)` failure
/// notices. Evicts only the oldest entry once at capacity instead of clearing
/// the entire set at a cliff.
#[derive(Debug)]
struct RecentNotifications {
    cap: usize,
    order: VecDeque<Arc<(String, String)>>,
    seen: HashSet<Arc<(String, String)>>,
}

impl RecentNotifications {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            seen: HashSet::new(),
        }
    }

    fn contains(&self, key: &(String, String)) -> bool {
        self.seen.contains(key)
    }

    fn insert(&mut self, key: (String, String)) -> bool {
        let key = Arc::new(key);
        if !self.seen.insert(Arc::clone(&key)) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        true
    }
}

fn sandbox_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY},{LABEL_BINDING_VERSION}={SANDBOX_BINDING_VERSION}")
}

fn pod_selector() -> String {
    format!("{LABEL_MANAGED_BY}={MANAGED_BY}")
}

/// Extract a short failure detail if this Sandbox/Pod is in a failed state
/// that warrants an immediate thread notice.
pub(crate) fn failure_detail(
    sandbox: &DynamicObject,
    pod: Option<&Pod>,
    expected_owner: &str,
    now: chrono::DateTime<Utc>,
) -> Option<String> {
    let obs = Observation::from_objects(sandbox, pod, now, None);
    let state = lifecycle::classify(&obs, expected_owner);
    match state {
        State::Failed {
            exit_code, reason, ..
        } => {
            if let Some(live_detail) = pod
                .filter(|_| {
                    obs.pod
                        .as_ref()
                        .is_some_and(|p| p.owned && obs.initial_pod == Some(p.uid))
                })
                .and_then(PodDiagnosticSnapshot::from_pod)
                .and_then(|snap| snap.summary_detail())
            {
                return Some(live_detail);
            }
            let detail = match (reason.as_deref(), exit_code) {
                (Some(r), Some(c)) => format!("{r} (exit {c})"),
                (None, Some(c)) => format!("exit {c}"),
                (Some(r), None) => r.to_owned(),
                (None, None) => "pod failed".to_owned(),
            };
            Some(detail)
        }
        State::Ended { .. } => {
            let ended = annotation(sandbox, ENDED_REASON).and_then(EndedReason::parse)?;
            let fallback = match ended {
                EndedReason::Failed => "failed",
                EndedReason::BindingFailed => "binding-failed",
                EndedReason::Lost => "pod lost",
                _ => return None,
            };
            Some(
                FailureDiagnostics::parse_for_sandbox(sandbox)
                    .and_then(|diag| diag.summary_detail())
                    .unwrap_or_else(|| fallback.to_owned()),
            )
        }
        _ => {
            if Lifecycle::of(sandbox) == Lifecycle::Ended {
                let ended = annotation(sandbox, ENDED_REASON).and_then(EndedReason::parse)?;
                if matches!(
                    ended,
                    EndedReason::Failed | EndedReason::BindingFailed | EndedReason::Lost
                ) {
                    return Some(
                        FailureDiagnostics::parse_for_sandbox(sandbox)
                            .and_then(|diag| diag.summary_detail())
                            .unwrap_or_else(|| ended.as_str().to_owned()),
                    );
                }
            }
            None
        }
    }
}

/// Build the signed kind-9 thread notice for a failed Sandbox.
pub(crate) fn build_failure_notice(
    identity: &Identity,
    channel_id: &str,
    thread_root: &str,
    sandbox_name: &str,
    detail: &str,
) -> Option<Event> {
    let content = format!(
        "This thread's agent session ended without a saved checkpoint: Sandbox pod failed ({detail}). Start a new thread or retry."
    );
    let h_tag = Tag::parse(["h", channel_id]).ok()?;
    let root_tag = Tag::parse(["e", thread_root, "", "root"]).ok()?;
    let reply_tag = Tag::parse(["e", thread_root, "", "reply"]).ok()?;
    let failed_tag = Tag::parse([SANDBOX_FAILED_TAG, sandbox_name, detail]).ok()?;
    EventBuilder::new(Kind::Custom(9), content)
        .tag(h_tag)
        .tag(root_tag)
        .tag(reply_tag)
        .tag(failed_tag)
        .sign_with_keys(&identity.keys)
        .ok()
}

async fn publish_notice(identity: &Identity, event: &Event) -> Result<(), String> {
    let ok = buzz_ws_client::publish_event(
        &identity.relay,
        event.clone(),
        &identity.keys,
        Some(&identity.auth),
        IO_TIMEOUT.as_secs(),
    )
    .await
    .map_err(|e| format!("publish failed: {e}"))?;
    if ok.accepted {
        Ok(())
    } else {
        Err(format!("relay rejected notice: {}", ok.message))
    }
}

async fn scan_developer(
    manager: &Manager,
    owner: PublicKey,
    developer: &Developer,
    relay: &str,
    notified: &mut RecentNotifications,
) {
    let Ok(relay_ep) = relay_endpoint(relay) else {
        return;
    };
    let sandboxes_api: Api<DynamicObject> =
        Api::namespaced_with(manager.cluster(), &developer.namespace, &sandbox_resource());
    let pods_api: Api<Pod> = Api::namespaced(manager.cluster(), &developer.namespace);
    let secrets_api: Api<Secret> = Api::namespaced(manager.cluster(), &developer.namespace);

    let Ok(Ok(sandboxes)) = tokio::time::timeout(
        IO_TIMEOUT,
        sandboxes_api.list(&ListParams::default().labels(&sandbox_selector())),
    )
    .await
    else {
        return;
    };
    if sandboxes.items.is_empty() {
        return;
    }
    let pods: BTreeMap<String, Pod> = match tokio::time::timeout(
        IO_TIMEOUT,
        pods_api.list(&ListParams::default().labels(&pod_selector())),
    )
    .await
    {
        Ok(Ok(list)) => list
            .items
            .into_iter()
            .filter_map(|p| {
                let name = p.metadata.name.clone()?;
                Some((name, p))
            })
            .collect(),
        _ => BTreeMap::new(),
    };

    let owner_hex = owner.to_hex();
    let now = Utc::now();
    for sb in &sandboxes.items {
        let Some(name) = sb.metadata.name.as_deref() else {
            continue;
        };
        if annotation(sb, OWNER) != Some(owner_hex.as_str()) {
            continue;
        }
        let Some(generation) = annotation(sb, GENERATION) else {
            continue;
        };
        if annotation(sb, FAILURE_NOTIFIED) == Some(generation) {
            continue;
        }
        let Some(detail) = failure_detail(sb, pods.get(name), &owner_hex, now) else {
            continue;
        };
        let key = (name.to_owned(), generation.to_owned());
        if notified.contains(&key) {
            continue;
        }
        let (Some(channel_id), Some(thread_root), Some(agent_hex)) = (
            annotation(sb, CHANNEL),
            annotation(sb, THREAD),
            annotation(sb, ANNOTATION_PUBKEY_FULL),
        ) else {
            continue;
        };
        let Ok(agent_pk) = PublicKey::from_hex(agent_hex) else {
            continue;
        };
        let secret_name = Registration::name(owner, agent_pk, &relay_ep);
        let Ok(Ok(Some(secret))) =
            tokio::time::timeout(IO_TIMEOUT, secrets_api.get_opt(&secret_name)).await
        else {
            continue;
        };
        let Ok(identity) = Identity::read(secret, &developer.namespace, owner, &relay_ep) else {
            continue;
        };
        let Some(event) = build_failure_notice(&identity, channel_id, thread_root, name, &detail)
        else {
            continue;
        };
        match publish_notice(&identity, &event).await {
            Ok(()) => {
                tracing::info!(
                    namespace = %developer.namespace,
                    sandbox = name,
                    generation,
                    detail = %detail,
                    event_id = %event.id,
                    "published sandbox pod failure notice to Buzz thread"
                );
                notified.insert(key);
                let patch = json!({
                    "metadata": {
                        "annotations": {
                            FAILURE_NOTIFIED: generation,
                        }
                    }
                });
                match tokio::time::timeout(
                    IO_TIMEOUT,
                    sandboxes_api.patch(name, &PatchParams::default(), &Patch::Merge(&patch)),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(
                            namespace = %developer.namespace,
                            sandbox = name,
                            %err,
                            "failed to stamp failure-notified annotation on Sandbox"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            namespace = %developer.namespace,
                            sandbox = name,
                            "timed out stamping failure-notified annotation on Sandbox"
                        );
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    namespace = %developer.namespace,
                    sandbox = name,
                    detail = %detail,
                    %err,
                    "failed to publish sandbox pod failure notice; will retry"
                );
            }
        }
    }
}

pub(crate) async fn run(manager: Arc<Manager>, relay: String, stop: CancellationToken) {
    let mut notified = RecentNotifications::new(MAX_NOTIFIED_ENTRIES);
    let mut tick = tokio::time::interval(SCAN_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            _ = tick.tick() => {
                for (owner, developer) in manager.mention_bindings() {
                    if stop.is_cancelled() {
                        break;
                    }
                    scan_developer(&manager, owner, developer, &relay, &mut notified).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_backend_kubernetes::lifecycle::{INITIAL_POD, LIFECYCLE, LIFECYCLE_ENDED};

    #[test]
    fn failure_detail_detects_nonzero_exit_and_ignores_clean_exit() {
        let owner = "a".repeat(64);
        let now = Utc::now();
        let sb: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "agents.x-k8s.io/v1beta1",
            "kind": "Sandbox",
            "metadata": {
                "name": "sb-tyr",
                "uid": "sb-uid",
                "labels": {
                    LABEL_MANAGED_BY: MANAGED_BY,
                    LABEL_BINDING_VERSION: SANDBOX_BINDING_VERSION,
                },
                "annotations": {
                    OWNER: owner,
                    INITIAL_POD: "pod-uid-1",
                }
            },
            "spec": { "operatingMode": "Running" }
        }))
        .unwrap();

        let crashed_pod: Pod = serde_json::from_value(json!({
            "metadata": {
                "name": "sb-tyr",
                "uid": "pod-uid-1",
                "ownerReferences": [{
                    "apiVersion": "agents.x-k8s.io/v1beta1",
                    "kind": "Sandbox",
                    "name": "sb-tyr",
                    "uid": "sb-uid",
                    "controller": true
                }]
            },
            "status": {
                "containerStatuses": [{
                    "name": "agent",
                    "image": "test",
                    "imageID": "test",
                    "ready": false,
                    "restartCount": 0,
                    "state": { "terminated": { "exitCode": 1, "reason": "Error" } }
                }]
            }
        }))
        .unwrap();
        assert_eq!(
            failure_detail(&sb, Some(&crashed_pod), &owner, now).as_deref(),
            Some("Error (exit 1)")
        );

        let clean_pod: Pod = serde_json::from_value(json!({
            "metadata": {
                "name": "sb-tyr",
                "uid": "pod-uid-1",
                "ownerReferences": [{
                    "apiVersion": "agents.x-k8s.io/v1beta1",
                    "kind": "Sandbox",
                    "name": "sb-tyr",
                    "uid": "sb-uid",
                    "controller": true
                }]
            },
            "status": {
                "containerStatuses": [{
                    "name": "agent",
                    "image": "test",
                    "imageID": "test",
                    "ready": false,
                    "restartCount": 0,
                    "state": { "terminated": { "exitCode": 0, "reason": "Completed" } }
                }]
            }
        }))
        .unwrap();
        assert_eq!(failure_detail(&sb, Some(&clean_pod), &owner, now), None);

        let tombstoned_failed: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "agents.x-k8s.io/v1beta1",
            "kind": "Sandbox",
            "metadata": {
                "name": "sb-tyr",
                "uid": "sb-uid",
                "labels": {
                    LABEL_MANAGED_BY: MANAGED_BY,
                    LABEL_BINDING_VERSION: SANDBOX_BINDING_VERSION,
                },
                "annotations": {
                    OWNER: owner,
                    LIFECYCLE: LIFECYCLE_ENDED,
                    ENDED_REASON: "failed",
                }
            },
            "spec": { "operatingMode": "Suspended" }
        }))
        .unwrap();
        assert_eq!(
            failure_detail(&tombstoned_failed, None, &owner, now).as_deref(),
            Some("failed")
        );
    }

    #[test]
    fn recent_notifications_evicts_oldest_fifo_without_cliff_clear() {
        let mut recent = RecentNotifications::new(3);
        let k1 = ("sb-1".to_owned(), "1".to_owned());
        let k2 = ("sb-2".to_owned(), "1".to_owned());
        let k3 = ("sb-3".to_owned(), "1".to_owned());
        let k4 = ("sb-4".to_owned(), "1".to_owned());

        assert!(recent.insert(k1.clone()));
        assert!(!recent.insert(k1.clone()));
        assert!(recent.insert(k2.clone()));
        assert!(recent.insert(k3.clone()));
        assert!(recent.contains(&k1));
        assert!(recent.contains(&k2));
        assert!(recent.contains(&k3));

        // Exceeding capacity evicts only the oldest entry (k1) while preserving k2 and k3.
        assert!(recent.insert(k4.clone()));
        assert!(!recent.contains(&k1));
        assert!(recent.contains(&k2));
        assert!(recent.contains(&k3));
        assert!(recent.contains(&k4));
    }

    #[test]
    fn legacy_missing_stale_and_unsafe_diagnostics_fall_back_safely() {
        use buzz_backend_kubernetes::lifecycle::FAILURE_DIAGNOSTICS;

        let owner = "a".repeat(64);
        let now = Utc::now();
        let make_ended =
            |reason: &str, generation: &str, pod_uid: Option<&str>, diag: Option<&str>| {
                let mut ann = json!({
                    OWNER: owner,
                    GENERATION: generation,
                    LIFECYCLE: LIFECYCLE_ENDED,
                    ENDED_REASON: reason,
                });
                if let Some(uid) = pod_uid {
                    ann[INITIAL_POD] = json!(uid);
                }
                if let Some(d) = diag {
                    ann[FAILURE_DIAGNOSTICS] = json!(d);
                }
                serde_json::from_value::<DynamicObject>(json!({
                    "apiVersion": "agents.x-k8s.io/v1beta1",
                    "kind": "Sandbox",
                    "metadata": {
                        "name": "sb-tyr",
                        "uid": "sb-uid",
                        "labels": {
                            LABEL_MANAGED_BY: MANAGED_BY,
                            LABEL_BINDING_VERSION: SANDBOX_BINDING_VERSION,
                        },
                        "annotations": ann,
                    },
                    "spec": { "operatingMode": "Suspended" }
                }))
                .unwrap()
            };

        // Missing / legacy tombstones preserve exact fallback strings.
        assert_eq!(
            failure_detail(
                &make_ended("failed", "gen-1", None, None),
                None,
                &owner,
                now
            )
            .as_deref(),
            Some("failed")
        );
        assert_eq!(
            failure_detail(
                &make_ended("binding-failed", "gen-1", None, None),
                None,
                &owner,
                now
            )
            .as_deref(),
            Some("binding-failed")
        );
        assert_eq!(
            failure_detail(&make_ended("lost", "gen-1", None, None), None, &owner, now).as_deref(),
            Some("pod lost")
        );

        // Valid persisted diagnostics surface after Pod cleanup.
        let valid_diag = json!({
            "version": 1,
            "generation": "gen-1",
            "pod_uid": "pod-1",
            "observed_at": "2027-01-01T00:00:00Z",
            "pod_phase": "Failed",
            "pod_reason": "Evicted"
        })
        .to_string();
        assert_eq!(
            failure_detail(
                &make_ended("lost", "gen-1", Some("pod-1"), Some(&valid_diag)),
                None,
                &owner,
                now
            )
            .as_deref(),
            Some("pod Evicted (phase Failed)")
        );

        // Cross-generation stale diagnostics are rejected and fall back.
        assert_eq!(
            failure_detail(
                &make_ended("failed", "gen-2", Some("pod-1"), Some(&valid_diag)),
                None,
                &owner,
                now
            )
            .as_deref(),
            Some("failed")
        );

        // Mismatched initial-pod-uid diagnostics are rejected and fall back.
        assert_eq!(
            failure_detail(
                &make_ended("failed", "gen-1", Some("pod-2"), Some(&valid_diag)),
                None,
                &owner,
                now
            )
            .as_deref(),
            Some("failed")
        );

        // Malformed / unsafe diagnostics are rejected and fall back.
        for bad in [
            "{not json",
            r#"{"version":1,"generation":"gen-1","observed_at":"2027-01-01T00:00:00Z","pod_reason":"see https://evil.invalid"}"#,
            r#"{"version":1,"generation":"gen-1","observed_at":"2027-01-01T00:00:00Z","pod_phase":"Failed","extra":"nope"}"#,
        ] {
            assert_eq!(
                failure_detail(
                    &make_ended("failed", "gen-1", None, Some(bad)),
                    None,
                    &owner,
                    now
                )
                .as_deref(),
                Some("failed"),
                "unsafe input must fall back: {bad}"
            );
        }

        // Unaffected success: completed / stopped tombstones never notify even with stale diagnostics.
        assert_eq!(
            failure_detail(
                &make_ended("completed", "gen-1", Some("pod-1"), Some(&valid_diag)),
                None,
                &owner,
                now
            ),
            None
        );
        assert_eq!(
            failure_detail(
                &make_ended("stopped", "gen-1", Some("pod-1"), Some(&valid_diag)),
                None,
                &owner,
                now
            ),
            None
        );
    }
}
