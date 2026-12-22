//! Agent Sandbox session lifecycle, shared by the desktop provider and the
//! in-cluster `buzz-sandbox-reaper` reconciler.
//!
//! The classifier here is pure: callers observe the Sandbox, its Pod, and the
//! apiserver clock, and this module decides which lifecycle state the session
//! is in. Planning in the reaper turns a state into at most one action. No
//! state maps to "set `operatingMode: Running`" or "create a Sandbox": a
//! session that has ended is only ever resumed by an explicit recovery deploy.
//! That deploy comes from a desktop recovery action, or from the session
//! manager for a mention in the ended thread that the owner or a live
//! owner-delegated gateway signed, and only for a tombstone that ended before
//! that mention ([`ENDED_AT`]). A mention from anyone else never does.

use chrono::{DateTime, Duration, Utc};
use k8s_openapi::api::core::v1::Pod;
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::ResourceExt;

/// `app.kubernetes.io/managed-by` label key and the value this project writes.
pub const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
/// Management marker value for every object the provider creates.
pub const MANAGED_BY: &str = "buzz-backend-kubernetes";
/// Object-layout schema label key.
pub const LABEL_BINDING_VERSION: &str = "sandbox.voltage.cloud/binding-version";
/// Binding version of controller-owned Sandbox sessions.
pub const SANDBOX_BINDING_VERSION: &str = "2";
/// Full agent pubkey annotation.
pub const ANNOTATION_PUBKEY_FULL: &str = "sandbox.voltage.cloud/agent-pubkey-full";

/// UID of the first Pod the session's credentials were bound to.
pub const INITIAL_POD: &str = "sandbox.voltage.cloud/initial-pod-uid";
/// Session generation; also the checkpoint key segment.
pub const GENERATION: &str = "sandbox.voltage.cloud/generation";
/// Verified owner pubkey (hex) that launched the session.
pub const OWNER: &str = "sandbox.voltage.cloud/owner-pubkey";
/// Channel the session is bound to.
pub const CHANNEL: &str = "sandbox.voltage.cloud/channel-id";
/// Thread root the session is bound to.
pub const THREAD: &str = "sandbox.voltage.cloud/thread-root";
/// Label and annotation carrying the owning swarm UUID for swarm-dispatched workers.
pub const LABEL_SWARM_ID: &str = "sandbox.voltage.cloud/swarm-id";
/// Swarm UUID annotation on swarm-dispatched Sandboxes and Pods.
pub const SWARM_ID: &str = "sandbox.voltage.cloud/swarm-id";
/// Roster handle annotation (e.g. `brokkr-1`) on swarm-dispatched Sandboxes and Pods.
pub const SWARM_WORKER: &str = "sandbox.voltage.cloud/swarm-worker";
/// Optional parent thread root annotation for swarm fan-in reporting.
pub const SWARM_PARENT_THREAD: &str = "sandbox.voltage.cloud/swarm-parent-thread";
/// Optional assigned worker role (`builder` | `verifier` | `research`).
pub const SWARM_ROLE: &str = "sandbox.voltage.cloud/swarm-role";
/// Optional JSON array of repository-relative owned/focus paths for the worker.
pub const SWARM_OWNED_PATHS: &str = "sandbox.voltage.cloud/swarm-owned-paths";
/// Session identifier (equal to the generation).
pub const SESSION: &str = "sandbox.voltage.cloud/session-id";
/// Controller job session UUID (for example Order Up `coding_sessions.session`).
pub const JOB_SESSION: &str = "sandbox.voltage.cloud/job-session-id";
/// `enabled` when the session was launched with checkpoint-on-stop.
pub const CHECKPOINTING: &str = "sandbox.voltage.cloud/checkpointing";
/// Checkpoint key a recovered session restores from on first start.
pub const RESTORE_CHECKPOINT: &str = "sandbox.voltage.cloud/restore-checkpoint";
/// The ended tombstone's [`CHECKPOINT_SOURCE`] for [`RESTORE_CHECKPOINT`]:
/// whether the key is the previous session's final workspace. Absent when the
/// tombstone did not record one.
pub const RESTORE_CHECKPOINT_SOURCE: &str = "sandbox.voltage.cloud/restore-checkpoint-source";

/// `ending` | `ended`.
pub const LIFECYCLE: &str = "sandbox.voltage.cloud/lifecycle";
/// Why the session ended; see [`EndedReason`].
pub const ENDED_REASON: &str = "sandbox.voltage.cloud/ended-reason";
/// RFC 3339 apiserver time at which the tombstone was written.
pub const ENDED_AT: &str = "sandbox.voltage.cloud/ended-at";
/// `<s3 key>` | `missing` | `unconfigured`.
pub const CHECKPOINT: &str = "sandbox.voltage.cloud/checkpoint";
/// Where the tombstone's [`CHECKPOINT`] key came from:
/// [`CHECKPOINT_SOURCE_RECEIPT`] | [`CHECKPOINT_SOURCE_QUARANTINE`] |
/// [`CHECKPOINT_SOURCE_LISTED`] | [`CHECKPOINT_SOURCE_INHERITED`]. Absent when
/// [`CHECKPOINT`] is not a key.
pub const CHECKPOINT_SOURCE: &str = "sandbox.voltage.cloud/checkpoint-source";
/// Generation of the tombstone a recovered session replaced.
pub const RECOVERED_FROM: &str = "sandbox.voltage.cloud/recovered-from";
/// Session uptime in whole seconds, computed from the apiserver clock.
pub const ANNOTATION_UPTIME_SECONDS: &str = "sandbox.voltage.cloud/uptime-seconds";
/// Confirmed checkpoint archive size in bytes (decimal string).
pub const ANNOTATION_CHECKPOINT_BYTES: &str = "sandbox.voltage.cloud/checkpoint-bytes";

/// [`LIFECYCLE`] value while a stop is draining.
pub const LIFECYCLE_ENDING: &str = "ending";
/// [`LIFECYCLE`] value of a tombstone.
pub const LIFECYCLE_ENDED: &str = "ended";
/// [`CHECKPOINT`] value when no verified checkpoint exists.
pub const CHECKPOINT_MISSING: &str = "missing";
/// [`CHECKPOINT`] value when the session never had checkpointing.
pub const CHECKPOINT_UNCONFIGURED: &str = "unconfigured";
/// [`CHECKPOINT_SOURCE`]: the final save's termination receipt, confirmed by
/// S3. Only this source attests the session's final workspace.
pub const CHECKPOINT_SOURCE_RECEIPT: &str = "receipt";
/// [`CHECKPOINT_SOURCE`]: the newest object S3 lists in the session's own
/// prefix. It can be a turn checkpoint older than the final workspace.
pub const CHECKPOINT_SOURCE_LISTED: &str = "listed";
/// [`CHECKPOINT_SOURCE`]: the checkpoint a recovered session was restored from.
pub const CHECKPOINT_SOURCE_INHERITED: &str = "inherited";
/// [`CHECKPOINT_SOURCE`]: the archive the harness stored under the session's
/// [`QUARANTINE_DIR`] after its final verified save failed. It holds the final
/// workspace without the secret scan; excluded credential paths stay out.
pub const CHECKPOINT_SOURCE_QUARANTINE: &str = "quarantine";
/// Subdirectory of a session prefix (`<developer prefix><generation>/`) that
/// holds quarantine archives. Its objects are not session keys
/// ([`is_session_key`]), so a listing of the session prefix never picks one.
/// Matches `QUARANTINE` in `voltage/images/buzz-agent/checkpoint.py`.
pub const QUARANTINE_DIR: &str = "quarantine/";
/// [`CHECKPOINTING`] value written when checkpoint-on-stop is configured.
pub const CHECKPOINTING_ENABLED: &str = "enabled";
/// [`CHECKPOINTING`] value written when checkpoint-on-stop is not configured.
pub const CHECKPOINTING_DISABLED: &str = "disabled";

/// Agent container name inside the Sandbox Pod.
pub const AGENT_CONTAINER: &str = "agent";

/// Age after which an unbound Sandbox or a never-started bound Pod is abandoned.
pub const BIND_TIMEOUT_SECS: i64 = 1200;
/// Grace before a bound Pod stuck in a fatal waiting reason (for example
/// `ImagePullBackOff` or `CrashLoopBackOff`) is tombstoned as failed.
pub const FATAL_START_GRACE_SECS: i64 = 60;
/// How long a bound session's Pod may be absent before the session is lost.
pub const LOST_GRACE_SECS: i64 = 60;
/// Hold before a completed session without a checkpoint is tombstoned.
pub const MISSING_CHECKPOINT_HOLD_SECS: i64 = 24 * 60 * 60;
/// Tombstone retention; matches the 30-day checkpoint object expiry.
pub const ENDED_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

/// The Agent Sandbox `v1beta1` resource.
pub fn sandbox_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "agents.x-k8s.io",
        "v1beta1",
        "Sandbox",
    ))
}

/// Read one annotation.
pub fn annotation<'a>(object: &'a DynamicObject, key: &str) -> Option<&'a str> {
    object
        .metadata
        .annotations
        .as_ref()?
        .get(key)
        .map(String::as_str)
}

/// Is `pod` controlled by `sandbox`?
pub fn owned_pod(pod: &Pod, sandbox: &DynamicObject) -> bool {
    sandbox.metadata.uid.as_ref().is_some_and(|uid| {
        pod.owner_references().iter().any(|r| {
            &r.uid == uid
                && r.kind == "Sandbox"
                && r.api_version == "agents.x-k8s.io/v1beta1"
                && r.controller == Some(true)
        })
    })
}

/// `spec.operatingMode` of a Sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatingMode {
    Running,
    Suspended,
    /// Absent or a value this version does not know; never acted on.
    Other,
}

impl OperatingMode {
    /// Read `spec.operatingMode`.
    pub fn of(sandbox: &DynamicObject) -> Self {
        match sandbox.data["spec"]["operatingMode"].as_str() {
            Some("Running") => Self::Running,
            Some("Suspended") => Self::Suspended,
            _ => Self::Other,
        }
    }
}

/// The [`LIFECYCLE`] annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    /// No lifecycle record: an ordinary (possibly live) session.
    Live,
    /// A stop was requested and is draining.
    Ending,
    /// A tombstone.
    Ended,
    /// A value this version does not write, or (from
    /// [`Observation::from_objects`]) an `ending` record whose [`ENDED_REASON`]
    /// it cannot read; the object is left alone.
    Unrecognized,
}

impl Lifecycle {
    /// Read the [`LIFECYCLE`] annotation.
    pub fn of(sandbox: &DynamicObject) -> Self {
        match annotation(sandbox, LIFECYCLE) {
            None => Self::Live,
            Some(LIFECYCLE_ENDING) => Self::Ending,
            Some(LIFECYCLE_ENDED) => Self::Ended,
            Some(_) => Self::Unrecognized,
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedReason {
    Stopped,
    Completed,
    Failed,
    Replaced,
    Lost,
    BindingFailed,
    BindAbandoned,
}

impl EndedReason {
    /// Annotation spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Replaced => "replaced",
            Self::Lost => "lost",
            Self::BindingFailed => "binding-failed",
            Self::BindAbandoned => "bind-abandoned",
        }
    }

    /// Parse the annotation spelling.
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Stopped,
            Self::Completed,
            Self::Failed,
            Self::Replaced,
            Self::Lost,
            Self::BindingFailed,
            Self::BindAbandoned,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == value)
    }
}

/// Waiting reasons that indicate a Sandbox Pod cannot start without intervention.
pub fn is_fatal_waiting_reason(reason: &str) -> bool {
    matches!(
        reason,
        "CrashLoopBackOff"
            | "ImagePullBackOff"
            | "ErrImagePull"
            | "CreateContainerConfigError"
            | "CreateContainerError"
            | "InvalidImageName"
    )
}

/// Agent container progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Container {
    /// No running or terminated state has ever been reported.
    NeverStarted,
    /// Waiting in a fatal startup error state (for example `ImagePullBackOff`).
    WaitingFatal {
        reason: String,
    },
    Running,
    Terminated {
        finished_at: Option<DateTime<Utc>>,
        /// Exit code reported by kubelet (`Some(0)` for a clean exit).
        exit_code: Option<i32>,
        /// Optional termination reason (for example `Error` or `OOMKilled`).
        reason: Option<String>,
        /// Raw termination message (bounded by the kubelet to 4 KiB).
        message: Option<String>,
    },
}

/// The observed Pod named after the Sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodObservation {
    /// Empty when the Pod reports no UID; such a Pod never matches a binding.
    pub uid: String,
    pub created: Option<DateTime<Utc>>,
    pub deleting: bool,
    /// Controlled by the observed Sandbox.
    pub owned: bool,
    pub container: Container,
}

impl PodObservation {
    /// Observe a Pod against its Sandbox.
    pub fn from_pod(pod: &Pod, sandbox: &DynamicObject) -> Self {
        let agent_status = pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .and_then(|containers| containers.iter().find(|c| c.name == AGENT_CONTAINER));
        let state = agent_status.and_then(|c| c.state.as_ref());
        let container = match state {
            Some(state) if state.terminated.is_some() => {
                let terminated = state.terminated.as_ref();
                Container::Terminated {
                    finished_at: terminated.and_then(|t| t.finished_at.as_ref()).map(|t| t.0),
                    exit_code: terminated.map(|t| t.exit_code),
                    reason: terminated.and_then(|t| t.reason.clone()),
                    // A failed final save may leave an older harness receipt.
                    // Only a successful exit attests a fully drained workspace.
                    message: terminated
                        .filter(|t| t.exit_code == 0)
                        .and_then(|t| t.message.clone()),
                }
            }
            Some(state) if state.running.is_some() => Container::Running,
            Some(state)
                if state
                    .waiting
                    .as_ref()
                    .and_then(|w| w.reason.as_deref())
                    .is_some_and(is_fatal_waiting_reason) =>
            {
                let reason = state
                    .waiting
                    .as_ref()
                    .and_then(|w| w.reason.clone())
                    .unwrap_or_else(|| "CrashLoopBackOff".into());
                Container::WaitingFatal { reason }
            }
            _ => {
                // Also surface fatal waiting/termination states on init containers
                // (for example the native `tools` sidecar failing before `agent` starts).
                let init_fatal =
                    pod.status
                        .as_ref()
                        .and_then(|s| s.init_container_statuses.as_ref())
                        .and_then(|inits| {
                            inits.iter().find_map(|c| {
                                let st = c.state.as_ref()?;
                                if let Some(w) = &st.waiting {
                                    if w.reason.as_deref().is_some_and(is_fatal_waiting_reason) {
                                        return w.reason.clone();
                                    }
                                }
                                if let Some(t) = &st.terminated {
                                    if t.exit_code != 0 {
                                        return Some(t.reason.clone().unwrap_or_else(|| {
                                            format!("InitExit{}", t.exit_code)
                                        }));
                                    }
                                }
                                None
                            })
                        });
                match init_fatal {
                    Some(reason) => Container::WaitingFatal { reason },
                    None => Container::NeverStarted,
                }
            }
        };
        Self {
            uid: pod.metadata.uid.clone().unwrap_or_default(),
            created: pod.metadata.creation_timestamp.as_ref().map(|t| t.0),
            deleting: pod.metadata.deletion_timestamp.is_some(),
            owned: owned_pod(pod, sandbox),
            container,
        }
    }
}

/// Everything the classifier needs, extracted from live objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// Apiserver clock.
    pub now: DateTime<Utc>,
    pub managed: bool,
    pub binding_version: Option<String>,
    pub owner: Option<String>,
    pub created: Option<DateTime<Utc>>,
    pub deleting: bool,
    pub operating_mode: OperatingMode,
    pub lifecycle: Lifecycle,
    pub ended_reason: Option<EndedReason>,
    pub ended_at: Option<DateTime<Utc>>,
    pub initial_pod: Option<String>,
    pub pod: Option<PodObservation>,
    /// First apiserver time at which the bound Pod was seen absent.
    pub pod_missing_since: Option<DateTime<Utc>>,
}

impl Observation {
    /// Observe a Sandbox and the Pod with its name, if any.
    pub fn from_objects(
        sandbox: &DynamicObject,
        pod: Option<&Pod>,
        now: DateTime<Utc>,
        pod_missing_since: Option<DateTime<Utc>>,
    ) -> Self {
        let labels = sandbox.labels();
        let reason = annotation(sandbox, ENDED_REASON);
        let ended_reason = reason.and_then(EndedReason::parse);
        // An absent reason means `stopped`; an unreadable one is not absent,
        // so a draining stop is never finalized under a guessed reason.
        let lifecycle = match Lifecycle::of(sandbox) {
            Lifecycle::Ending if reason.is_some() && ended_reason.is_none() => {
                Lifecycle::Unrecognized
            }
            lifecycle => lifecycle,
        };
        Self {
            now,
            managed: labels.get(LABEL_MANAGED_BY).map(String::as_str) == Some(MANAGED_BY),
            binding_version: labels.get(LABEL_BINDING_VERSION).cloned(),
            owner: annotation(sandbox, OWNER).map(str::to_string),
            created: sandbox.metadata.creation_timestamp.as_ref().map(|t| t.0),
            deleting: sandbox.metadata.deletion_timestamp.is_some(),
            operating_mode: OperatingMode::of(sandbox),
            lifecycle,
            ended_reason,
            ended_at: annotation(sandbox, ENDED_AT)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc)),
            initial_pod: annotation(sandbox, INITIAL_POD).map(str::to_string),
            pod: pod.map(|pod| PodObservation::from_pod(pod, sandbox)),
            pod_missing_since,
        }
    }
}

/// Why an object is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignored {
    /// Missing the management marker or binding version 2.
    Unmarked,
    /// Owner annotation differs from the namespace's configured owner.
    ForeignOwner,
    /// The Pod with the Sandbox's name is not controlled by it.
    ForeignPod,
    /// Suspended or otherwise not Running, without a lifecycle record.
    NotRunning,
    /// An `ended` lifecycle that is not Suspended, an unknown lifecycle, or a
    /// bound session whose Pod reports no UID.
    Inconsistent,
}

impl Ignored {
    /// Event/metric spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unmarked => "unmarked",
            Self::ForeignOwner => "foreign-owner",
            Self::ForeignPod => "foreign-pod",
            Self::NotRunning => "not-running",
            Self::Inconsistent => "inconsistent",
        }
    }
}

/// A session's lifecycle state (spec table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Ignored(Ignored),
    /// Running, no first-Pod binding yet; `abandoned` once the Sandbox is
    /// [`BIND_TIMEOUT_SECS`] old.
    Binding {
        abandoned: bool,
    },
    /// Bound to this Pod, whose container never started; `expired` once the
    /// Pod is [`BIND_TIMEOUT_SECS`] old (until then a deploy repairs it).
    BindingIncomplete {
        expired: bool,
    },
    Active,
    /// Pod deleting, or a stop is draining while the Pod still exists.
    Draining,
    /// Stop requested and its Pod is gone; finalize with the recorded reason.
    Ending {
        reason: EndedReason,
    },
    /// The bound container exited cleanly (`exit_code == 0`).
    Completed {
        finished_at: Option<DateTime<Utc>>,
        message: Option<String>,
    },
    /// The bound container exited non-zero or failed to start in a fatal waiting state.
    Failed {
        exit_code: Option<i32>,
        finished_at: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
    /// The controller replaced the first Pod.
    Replaced,
    /// The bound Pod is gone; `confirmed` after [`LOST_GRACE_SECS`].
    Lost {
        confirmed: bool,
    },
    /// A tombstone; `expired` once retained for [`ENDED_RETENTION_SECS`].
    Ended {
        expired: bool,
    },
}

fn age(now: DateTime<Utc>, since: Option<DateTime<Utc>>) -> Option<Duration> {
    since.map(|since| now - since)
}

fn at_least(now: DateTime<Utc>, since: Option<DateTime<Utc>>, secs: i64) -> bool {
    age(now, since).is_some_and(|age| age >= Duration::seconds(secs))
}

/// Classify one observed session. `expected_owner` is the namespace's
/// configured owner (hex); a mismatching Sandbox is never touched.
pub fn classify(observation: &Observation, expected_owner: &str) -> State {
    let o = observation;
    if !o.managed || o.binding_version.as_deref() != Some(SANDBOX_BINDING_VERSION) {
        return State::Ignored(Ignored::Unmarked);
    }
    if o.owner.as_deref() != Some(expected_owner) {
        return State::Ignored(Ignored::ForeignOwner);
    }
    if o.deleting {
        return State::Draining;
    }
    match o.lifecycle {
        Lifecycle::Ended if o.operating_mode == OperatingMode::Suspended => {
            // Without a parseable timestamp the tombstone is kept forever:
            // a deferred deletion is free, a wrong one loses the record.
            return State::Ended {
                expired: at_least(o.now, o.ended_at, ENDED_RETENTION_SECS),
            };
        }
        Lifecycle::Ending => {
            return match &o.pod {
                Some(pod) if pod.owned => State::Draining,
                Some(_) => State::Ignored(Ignored::ForeignPod),
                None => State::Ending {
                    reason: o.ended_reason.unwrap_or(EndedReason::Stopped),
                },
            };
        }
        Lifecycle::Ended | Lifecycle::Unrecognized => return State::Ignored(Ignored::Inconsistent),
        Lifecycle::Live => {}
    }
    if o.operating_mode != OperatingMode::Running {
        return State::Ignored(Ignored::NotRunning);
    }
    if let Some(pod) = &o.pod {
        if !pod.owned {
            return State::Ignored(Ignored::ForeignPod);
        }
        if pod.deleting {
            return State::Draining;
        }
    }
    let Some(initial) = o.initial_pod.as_deref() else {
        return State::Binding {
            abandoned: at_least(o.now, o.created, BIND_TIMEOUT_SECS),
        };
    };
    let Some(pod) = &o.pod else {
        return State::Lost {
            confirmed: at_least(o.now, o.pod_missing_since, LOST_GRACE_SECS),
        };
    };
    // Every apiserver Pod has a UID. Without one, the binding cannot be
    // compared, and a guessed `Replaced` would tombstone a live session.
    if pod.uid.is_empty() {
        return State::Ignored(Ignored::Inconsistent);
    }
    if pod.uid != initial {
        return State::Replaced;
    }
    match &pod.container {
        Container::NeverStarted => State::BindingIncomplete {
            expired: at_least(o.now, pod.created, BIND_TIMEOUT_SECS),
        },
        Container::WaitingFatal { reason } => {
            if at_least(o.now, pod.created, FATAL_START_GRACE_SECS) {
                State::Failed {
                    exit_code: None,
                    finished_at: None,
                    reason: Some(reason.clone()),
                }
            } else {
                State::BindingIncomplete { expired: false }
            }
        }
        Container::Running => State::Active,
        Container::Terminated {
            exit_code: Some(code),
            finished_at,
            reason,
            ..
        } if *code != 0 => State::Failed {
            exit_code: Some(*code),
            finished_at: *finished_at,
            reason: reason.clone(),
        },
        Container::Terminated {
            finished_at,
            message,
            ..
        } => State::Completed {
            finished_at: *finished_at,
            message: message.clone(),
        },
    }
}

/// The checkpoint receipt the harness writes to its termination message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointReceipt {
    pub version: u32,
    pub checkpoint: String,
    /// Size of the saved checkpoint archive in bytes, when reported by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_bytes: Option<u64>,
    /// A hosted Claude subscription runner's usage-limit stop record, read by
    /// the Sandbox manager ([`account_limit_record`]). It never affects the
    /// checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_limit: Option<serde_json::Value>,
}

/// The usage-limit stop record in a runner's termination message, with or
/// without a checkpoint receipt. Untrusted: the caller bounds every value.
pub fn account_limit_record(message: &str) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(message.trim()).ok()?;
    (value["version"] == 1)
        .then(|| value.get("account_limit").cloned())
        .flatten()
        .filter(serde_json::Value::is_object)
}

/// Parse a termination-message receipt and bind it to the session's own
/// prefix (`<developer prefix><generation>/`). A receipt naming any other
/// generation or developer is refused: a compromised Pod must not be able to
/// point a tombstone at someone else's checkpoint.
pub fn receipt_key(message: &str, session_prefix: &str) -> Option<String> {
    let receipt: CheckpointReceipt = serde_json::from_str(message.trim()).ok()?;
    (receipt.version == 1 && is_session_key(&receipt.checkpoint, session_prefix))
        .then_some(receipt.checkpoint)
}

/// Is `key` one checkpoint object directly under `session_prefix`
/// (`<developer prefix><generation>/`)?
pub fn is_session_key(key: &str, session_prefix: &str) -> bool {
    let Some(rest) = key.strip_prefix(session_prefix) else {
        return false;
    };
    !session_prefix.is_empty()
        && session_prefix.ends_with('/')
        && !rest.is_empty()
        && !rest.contains('/')
        && !key.contains("..")
        && key.len() <= 512
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-/._".contains(&b))
}

/// Is `key` one checkpoint object of the session: a session key
/// ([`is_session_key`]) or a quarantine archive directly under
/// `<session_prefix>quarantine/`?
pub fn is_restorable_key(key: &str, session_prefix: &str) -> bool {
    is_session_key(key, session_prefix)
        || is_session_key(key, &format!("{session_prefix}{QUARANTINE_DIR}"))
}

/// Is a tombstone `checkpoint` value an actual key?
pub fn is_checkpoint_key(value: &str) -> bool {
    !value.is_empty() && value != CHECKPOINT_MISSING && value != CHECKPOINT_UNCONFIGURED
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
