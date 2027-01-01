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

use std::borrow::Cow;

use chrono::{DateTime, Duration, Utc};
use k8s_openapi::api::core::v1::Pod;
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::ResourceExt;

pub use crate::diagnostics::{
    ContainerDiagnostics, ContainerFailureState, ContainerResourceLimits, FailureDiagnostics,
    PodDiagnosticSnapshot, PodPhase, ResourceDiagnostics, ResourceUsageSample,
    TerminatedDiagnostics, WaitingDiagnostics, FAILURE_DIAGNOSTICS, FAILURE_DIAGNOSTICS_VERSION,
    MAX_FAILURE_DETAIL_CHARS, MAX_FAILURE_DIAGNOSTICS_BYTES,
};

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
pub enum Container<'a> {
    /// No running or terminated state has ever been reported.
    NeverStarted,
    /// Waiting in a fatal startup error state (for example `ImagePullBackOff`).
    WaitingFatal {
        reason: Cow<'a, str>,
    },
    Running,
    Terminated {
        finished_at: Option<DateTime<Utc>>,
        /// Exit code reported by kubelet (`Some(0)` for a clean exit).
        exit_code: Option<i32>,
        /// Optional termination reason (for example `Error` or `OOMKilled`).
        reason: Option<&'a str>,
        /// Raw termination message (bounded by the kubelet to 4 KiB).
        message: Option<&'a str>,
    },
}

/// The observed Pod named after the Sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodObservation<'a> {
    /// Empty when the Pod reports no UID; such a Pod never matches a binding.
    pub uid: &'a str,
    pub created: Option<DateTime<Utc>>,
    pub deleting: bool,
    /// Controlled by the observed Sandbox.
    pub owned: bool,
    pub container: Container<'a>,
}

impl<'a> PodObservation<'a> {
    /// Observe a Pod against its Sandbox.
    pub fn from_pod(pod: &'a Pod, sandbox: &DynamicObject) -> Self {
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
                    reason: terminated.and_then(|t| t.reason.as_deref()),
                    // A failed final save may leave an older harness receipt.
                    // Only a successful exit attests a fully drained workspace.
                    message: terminated
                        .filter(|t| t.exit_code == 0)
                        .and_then(|t| t.message.as_deref()),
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
                    .and_then(|w| w.reason.as_deref())
                    .unwrap_or("CrashLoopBackOff");
                Container::WaitingFatal {
                    reason: Cow::Borrowed(reason),
                }
            }
            _ => {
                // Also surface fatal waiting/termination states on init containers
                // (for example the native `tools` sidecar failing before `agent` starts).
                let init_fatal: Option<Cow<'a, str>> = pod
                    .status
                    .as_ref()
                    .and_then(|s| s.init_container_statuses.as_ref())
                    .and_then(|inits| {
                        inits.iter().find_map(|c| {
                            let st = c.state.as_ref()?;
                            if let Some(w) = &st.waiting {
                                if let Some(reason) = w.reason.as_deref() {
                                    if is_fatal_waiting_reason(reason) {
                                        return Some(Cow::Borrowed(reason));
                                    }
                                }
                            }
                            if let Some(t) = &st.terminated {
                                if t.exit_code != 0 {
                                    return Some(match t.reason.as_deref() {
                                        Some(reason) => Cow::Borrowed(reason),
                                        None => Cow::Owned(format!("InitExit{}", t.exit_code)),
                                    });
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
            uid: pod.metadata.uid.as_deref().unwrap_or(""),
            created: pod.metadata.creation_timestamp.as_ref().map(|t| t.0),
            deleting: pod.metadata.deletion_timestamp.is_some(),
            owned: owned_pod(pod, sandbox),
            container,
        }
    }
}

/// Everything the classifier needs, extracted from live objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation<'a> {
    /// Apiserver clock.
    pub now: DateTime<Utc>,
    pub managed: bool,
    pub binding_version: Option<&'a str>,
    pub owner: Option<&'a str>,
    pub created: Option<DateTime<Utc>>,
    pub deleting: bool,
    pub operating_mode: OperatingMode,
    pub lifecycle: Lifecycle,
    pub ended_reason: Option<EndedReason>,
    pub ended_at: Option<DateTime<Utc>>,
    pub initial_pod: Option<&'a str>,
    pub pod: Option<PodObservation<'a>>,
    /// First apiserver time at which the bound Pod was seen absent.
    pub pod_missing_since: Option<DateTime<Utc>>,
}

impl<'a> Observation<'a> {
    /// Observe a Sandbox and the Pod with its name, if any.
    pub fn from_objects(
        sandbox: &'a DynamicObject,
        pod: Option<&'a Pod>,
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
            binding_version: labels.get(LABEL_BINDING_VERSION).map(String::as_str),
            owner: annotation(sandbox, OWNER),
            created: sandbox.metadata.creation_timestamp.as_ref().map(|t| t.0),
            deleting: sandbox.metadata.deletion_timestamp.is_some(),
            operating_mode: OperatingMode::of(sandbox),
            lifecycle,
            ended_reason,
            ended_at: annotation(sandbox, ENDED_AT)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc)),
            initial_pod: annotation(sandbox, INITIAL_POD),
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

/// Evidence that a Pod with the Sandbox's name is not controller-owned by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignPodEvidence<'a> {
    uid: &'a str,
}

impl ForeignPodEvidence<'_> {
    /// Observed Pod UID (may be empty if the object omitted one).
    pub fn uid(&self) -> &str {
        self.uid
    }
}

/// Evidence of a stale or incomplete Pod watch event on a bound session: the
/// Pod carries no UID, so binding identity cannot be verified and it must
/// never be treated as a replaced Pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleWatchEvidence<'a> {
    expected_uid: &'a str,
}

impl StaleWatchEvidence<'_> {
    /// The `initial-pod-uid` recorded on the Sandbox.
    pub fn expected_uid(&self) -> &str {
        self.expected_uid
    }
}

/// Evidence that the Sandbox's owned Pod is already terminating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainingPodEvidence<'a> {
    uid: &'a str,
}

impl DrainingPodEvidence<'_> {
    /// Observed Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }
}

/// Evidence that an unbound Sandbox is still within its initial bind window
/// (or lacks a creation timestamp and therefore never ages into abandonment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnboundPendingEvidence {
    created: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
}

impl UnboundPendingEvidence {
    /// Sandbox creation timestamp, if present.
    pub fn created(&self) -> Option<DateTime<Utc>> {
        self.created
    }

    /// Apiserver observation time.
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

/// Evidence that an unbound Sandbox exceeded [`BIND_TIMEOUT_SECS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingAbandonedEvidence {
    created: DateTime<Utc>,
    observed_at: DateTime<Utc>,
}

impl BindingAbandonedEvidence {
    /// Sandbox creation timestamp proving the bind timeout elapsed.
    pub fn created(&self) -> DateTime<Utc> {
        self.created
    }

    /// Apiserver observation time at or past expiry.
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

/// Evidence that a bound Sandbox's Pod is absent, but [`LOST_GRACE_SECS`] has
/// not yet elapsed (or absence was not previously timestamped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingWithinGraceEvidence<'a> {
    expected_uid: &'a str,
    missing_since: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
}

impl MissingWithinGraceEvidence<'_> {
    /// The `initial-pod-uid` recorded on the Sandbox.
    pub fn expected_uid(&self) -> &str {
        self.expected_uid
    }

    /// First apiserver time the Pod was observed missing, if already tracked.
    pub fn missing_since(&self) -> Option<DateTime<Utc>> {
        self.missing_since
    }

    /// Current apiserver observation time.
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

/// Evidence that a bound Sandbox's Pod remained absent for at least
/// [`LOST_GRACE_SECS`], authorizing a `lost` tombstone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostConfirmedEvidence<'a> {
    expected_uid: &'a str,
    missing_since: DateTime<Utc>,
    observed_at: DateTime<Utc>,
}

impl LostConfirmedEvidence<'_> {
    /// The `initial-pod-uid` recorded on the Sandbox.
    pub fn expected_uid(&self) -> &str {
        self.expected_uid
    }

    /// First apiserver time the Pod was observed missing.
    pub fn missing_since(&self) -> DateTime<Utc> {
        self.missing_since
    }

    /// Apiserver observation time proving the grace window elapsed.
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

/// Evidence that the Sandbox controller replaced the bound Pod with a new UID.
///
/// Fields are private so callers cannot fabricate replacement evidence with
/// matching or empty UIDs outside [`classify_disposition`] / [`classify_live_pod`].
///
/// ```compile_fail
/// use buzz_backend_kubernetes::lifecycle::ReplacedPodEvidence;
/// fn forge() -> ReplacedPodEvidence<'static> {
///     ReplacedPodEvidence {
///         expected_uid: "same",
///         observed_uid: "same",
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacedPodEvidence<'a> {
    expected_uid: &'a str,
    observed_uid: &'a str,
}

impl ReplacedPodEvidence<'_> {
    /// The `initial-pod-uid` originally bound to the session.
    pub fn expected_uid(&self) -> &str {
        self.expected_uid
    }

    /// The distinct non-empty UID of the owned replacement Pod.
    pub fn observed_uid(&self) -> &str {
        self.observed_uid
    }
}

/// Evidence that the bound Pod matches `initial-pod-uid` and is still starting
/// within its startup / fatal-wait grace period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundStartingEvidence<'a> {
    uid: &'a str,
    created: Option<DateTime<Utc>>,
    waiting_reason: Option<Cow<'a, str>>,
}

impl BoundStartingEvidence<'_> {
    /// Confirmed bound Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }

    /// Pod creation timestamp, if present.
    pub fn created(&self) -> Option<DateTime<Utc>> {
        self.created
    }

    /// Transient fatal waiting reason still inside [`FATAL_START_GRACE_SECS`], if any.
    pub fn waiting_reason(&self) -> Option<&str> {
        self.waiting_reason.as_deref()
    }
}

/// Evidence that the bound Pod never started within [`BIND_TIMEOUT_SECS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartExpiredEvidence<'a> {
    uid: &'a str,
    created: DateTime<Utc>,
    observed_at: DateTime<Utc>,
}

impl StartExpiredEvidence<'_> {
    /// Confirmed bound Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }

    /// Pod creation timestamp proving [`BIND_TIMEOUT_SECS`] elapsed.
    pub fn created(&self) -> DateTime<Utc> {
        self.created
    }

    /// Apiserver observation time at or past expiry.
    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

/// Evidence that the bound Pod matches `initial-pod-uid` and is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundRunningEvidence<'a> {
    uid: &'a str,
}

impl BoundRunningEvidence<'_> {
    /// Confirmed bound Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }
}

/// Evidence that the bound Pod's agent container exited cleanly (`exit_code == 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedPodEvidence<'a> {
    uid: &'a str,
    finished_at: Option<DateTime<Utc>>,
    message: Option<&'a str>,
}

impl CompletedPodEvidence<'_> {
    /// Confirmed bound Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }

    /// Container finish timestamp reported by kubelet.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.finished_at
    }

    /// Raw termination message (only retained for `exit_code == 0`).
    pub fn message(&self) -> Option<&str> {
        self.message
    }
}

/// Evidence that the bound Pod's agent container exited non-zero or stayed in
/// a fatal waiting state for at least [`FATAL_START_GRACE_SECS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPodEvidence<'a> {
    uid: &'a str,
    exit_code: Option<i32>,
    finished_at: Option<DateTime<Utc>>,
    reason: Option<Cow<'a, str>>,
}

impl FailedPodEvidence<'_> {
    /// Confirmed bound Pod UID.
    pub fn uid(&self) -> &str {
        self.uid
    }

    /// Non-zero container exit code, if terminated.
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// Container finish timestamp, if terminated.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.finished_at
    }

    /// Termination or fatal waiting reason reported by kubelet.
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

/// Runtime evidence classifying the Pod state of a live, running, managed
/// Sandbox before any destructive action can be planned.
///
/// Can only be obtained through the guarded entry points
/// [`classify_live_pod`] or [`classify_disposition`], which enforce ownership,
/// management markers, binding version, and lifecycle checks first.
///
/// ```compile_fail
/// use buzz_backend_kubernetes::lifecycle::{Observation, PodEvidence};
/// fn bypass<'a>(obs: &Observation<'a>) -> PodEvidence<'a> {
///     PodEvidence::from_live_observation(obs)
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodEvidence<'a> {
    /// Unowned Pod sharing the Sandbox's name.
    Foreign(ForeignPodEvidence<'a>),
    /// Bound Sandbox observed a Pod object without a UID (stale/partial watch).
    StaleWatch(StaleWatchEvidence<'a>),
    /// Owned Pod already carries a deletion timestamp.
    Draining(DrainingPodEvidence<'a>),
    /// Unbound Sandbox within [`BIND_TIMEOUT_SECS`] (or undated).
    UnboundPending(UnboundPendingEvidence),
    /// Unbound Sandbox at or past [`BIND_TIMEOUT_SECS`].
    BindingAbandoned(BindingAbandonedEvidence),
    /// Bound Pod missing inside [`LOST_GRACE_SECS`].
    MissingWithinGrace(MissingWithinGraceEvidence<'a>),
    /// Bound Pod missing for at least [`LOST_GRACE_SECS`].
    LostConfirmed(LostConfirmedEvidence<'a>),
    /// Owned Pod carries a distinct non-empty UID from `initial-pod-uid`.
    Replaced(ReplacedPodEvidence<'a>),
    /// Bound Pod starting within [`BIND_TIMEOUT_SECS`] / [`FATAL_START_GRACE_SECS`].
    BoundStarting(BoundStartingEvidence<'a>),
    /// Bound Pod never started before [`BIND_TIMEOUT_SECS`].
    StartExpired(StartExpiredEvidence<'a>),
    /// Bound Pod is actively running.
    BoundRunning(BoundRunningEvidence<'a>),
    /// Bound Pod exited cleanly.
    Completed(CompletedPodEvidence<'a>),
    /// Bound Pod failed to start past grace or exited non-zero.
    Failed(FailedPodEvidence<'a>),
}

/// Explicit runtime evidence authorizing a destructive tombstone transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestructiveEvidence<'a> {
    /// Unbound Sandbox exceeded [`BIND_TIMEOUT_SECS`].
    BindingAbandoned(BindingAbandonedEvidence),
    /// Bound Pod never started before [`BIND_TIMEOUT_SECS`].
    StartExpired(StartExpiredEvidence<'a>),
    /// Bound Pod remained absent for at least [`LOST_GRACE_SECS`].
    LostConfirmed(LostConfirmedEvidence<'a>),
    /// Controller replaced the bound Pod with a different UID.
    Replaced(ReplacedPodEvidence<'a>),
    /// Bound Pod exited cleanly.
    Completed(CompletedPodEvidence<'a>),
    /// Bound Pod failed to start past grace or exited non-zero.
    Failed(FailedPodEvidence<'a>),
}

/// Authorized destructive tombstone action backed by concrete
/// [`DestructiveEvidence`].
///
/// Fields are private so callers cannot fabricate a destructive action without
/// proving binding expiry, confirmed loss, Pod replacement, or container
/// termination via [`PodEvidence::disposition`].
///
/// ```compile_fail
/// use buzz_backend_kubernetes::lifecycle::{DestructiveAction, EndedReason};
/// fn forge(reason: EndedReason) -> DestructiveAction<'static> {
///     DestructiveAction { reason, evidence: todo!() }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestructiveAction<'a> {
    reason: EndedReason,
    evidence: DestructiveEvidence<'a>,
}

impl<'a> DestructiveAction<'a> {
    /// The [`EndedReason`] justified by this evidence.
    pub fn reason(&self) -> EndedReason {
        self.reason
    }

    /// Concrete evidence backing this destructive transition.
    pub fn evidence(&self) -> &DestructiveEvidence<'a> {
        &self.evidence
    }

    /// Convert into the corresponding [`State`].
    pub fn into_state(self) -> State {
        match self.evidence {
            DestructiveEvidence::BindingAbandoned(_) => State::Binding { abandoned: true },
            DestructiveEvidence::StartExpired(_) => State::BindingIncomplete { expired: true },
            DestructiveEvidence::LostConfirmed(_) => State::Lost { confirmed: true },
            DestructiveEvidence::Replaced(_) => State::Replaced,
            DestructiveEvidence::Completed(ev) => State::Completed {
                finished_at: ev.finished_at,
                message: ev.message.map(str::to_owned),
            },
            DestructiveEvidence::Failed(ev) => State::Failed {
                exit_code: ev.exit_code,
                finished_at: ev.finished_at,
                reason: ev.reason.map(Cow::into_owned),
            },
        }
    }
}

/// Non-destructive outcome for an observed live Sandbox Pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NonDestructiveDisposition {
    /// Leave the object untouched (foreign Pod or stale watch with missing UID).
    Ignore(Ignored),
    /// Keep the session alive without tombstoning (binding, running, draining,
    /// or missing within grace).
    KeepAlive(State),
}

impl NonDestructiveDisposition {
    /// Convert into the corresponding [`State`].
    pub fn into_state(self) -> State {
        match self {
            Self::Ignore(reason) => State::Ignored(reason),
            Self::KeepAlive(state) => state,
        }
    }
}

/// Exhaustive action disposition derived from [`PodEvidence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodDisposition<'a> {
    /// No destructive action is permitted for this observation.
    Preserve(NonDestructiveDisposition),
    /// Destructive finalization (tombstoning) is authorized by concrete evidence.
    EndSession(DestructiveAction<'a>),
}

impl PodDisposition<'_> {
    /// Whether this disposition authorizes ending/tombstoning the session.
    pub fn is_destructive(&self) -> bool {
        matches!(self, Self::EndSession(_))
    }

    /// Convert into the corresponding [`State`].
    pub fn into_state(self) -> State {
        match self {
            Self::Preserve(preserve) => preserve.into_state(),
            Self::EndSession(action) => action.into_state(),
        }
    }
}

impl<'a> PodEvidence<'a> {
    /// Private constructor: callers must go through [`classify_live_pod`] or
    /// [`classify_disposition`], which verify management, binding version,
    /// owner, deletion, lifecycle, and operating mode first.
    fn from_live_observation(o: &Observation<'a>) -> Self {
        if let Some(pod) = &o.pod {
            if !pod.owned {
                return Self::Foreign(ForeignPodEvidence { uid: pod.uid });
            }
            if pod.deleting {
                return Self::Draining(DrainingPodEvidence { uid: pod.uid });
            }
        }
        let Some(initial) = o.initial_pod else {
            return match o.created {
                Some(created) if at_least(o.now, Some(created), BIND_TIMEOUT_SECS) => {
                    Self::BindingAbandoned(BindingAbandonedEvidence {
                        created,
                        observed_at: o.now,
                    })
                }
                created => Self::UnboundPending(UnboundPendingEvidence {
                    created,
                    observed_at: o.now,
                }),
            };
        };
        let Some(pod) = &o.pod else {
            return match o.pod_missing_since {
                Some(missing_since) if at_least(o.now, Some(missing_since), LOST_GRACE_SECS) => {
                    Self::LostConfirmed(LostConfirmedEvidence {
                        expected_uid: initial,
                        missing_since,
                        observed_at: o.now,
                    })
                }
                missing_since => Self::MissingWithinGrace(MissingWithinGraceEvidence {
                    expected_uid: initial,
                    missing_since,
                    observed_at: o.now,
                }),
            };
        };
        // Every apiserver Pod has a UID. Without one, the binding cannot be
        // compared, and a guessed `Replaced` would tombstone a live session.
        if pod.uid.is_empty() {
            return Self::StaleWatch(StaleWatchEvidence {
                expected_uid: initial,
            });
        }
        if pod.uid != initial {
            return Self::Replaced(ReplacedPodEvidence {
                expected_uid: initial,
                observed_uid: pod.uid,
            });
        }
        match &pod.container {
            Container::NeverStarted => match pod.created {
                Some(created) if at_least(o.now, Some(created), BIND_TIMEOUT_SECS) => {
                    Self::StartExpired(StartExpiredEvidence {
                        uid: pod.uid,
                        created,
                        observed_at: o.now,
                    })
                }
                created => Self::BoundStarting(BoundStartingEvidence {
                    uid: pod.uid,
                    created,
                    waiting_reason: None,
                }),
            },
            Container::WaitingFatal { reason } => {
                if at_least(o.now, pod.created, FATAL_START_GRACE_SECS) {
                    Self::Failed(FailedPodEvidence {
                        uid: pod.uid,
                        exit_code: None,
                        finished_at: None,
                        reason: Some(reason.clone()),
                    })
                } else {
                    Self::BoundStarting(BoundStartingEvidence {
                        uid: pod.uid,
                        created: pod.created,
                        waiting_reason: Some(reason.clone()),
                    })
                }
            }
            Container::Running => Self::BoundRunning(BoundRunningEvidence { uid: pod.uid }),
            Container::Terminated {
                exit_code: Some(code),
                finished_at,
                reason,
                ..
            } if *code != 0 => Self::Failed(FailedPodEvidence {
                uid: pod.uid,
                exit_code: Some(*code),
                finished_at: *finished_at,
                reason: reason.map(Cow::Borrowed),
            }),
            Container::Terminated {
                finished_at,
                message,
                ..
            } => Self::Completed(CompletedPodEvidence {
                uid: pod.uid,
                finished_at: *finished_at,
                message: *message,
            }),
        }
    }

    /// Derive whether this Pod evidence authorizes a destructive tombstone or
    /// requires preserving the session.
    pub fn disposition(self) -> PodDisposition<'a> {
        match self {
            Self::Foreign(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::ForeignPod))
            }
            Self::StaleWatch(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::Inconsistent))
            }
            Self::Draining(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Draining))
            }
            Self::UnboundPending(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Binding {
                    abandoned: false,
                }))
            }
            Self::MissingWithinGrace(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Lost {
                    confirmed: false,
                }))
            }
            Self::BoundStarting(_) => PodDisposition::Preserve(
                NonDestructiveDisposition::KeepAlive(State::BindingIncomplete { expired: false }),
            ),
            Self::BoundRunning(_) => {
                PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Active))
            }
            Self::BindingAbandoned(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::BindAbandoned,
                evidence: DestructiveEvidence::BindingAbandoned(ev),
            }),
            Self::StartExpired(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::BindingFailed,
                evidence: DestructiveEvidence::StartExpired(ev),
            }),
            Self::LostConfirmed(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::Lost,
                evidence: DestructiveEvidence::LostConfirmed(ev),
            }),
            Self::Replaced(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::Replaced,
                evidence: DestructiveEvidence::Replaced(ev),
            }),
            Self::Completed(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::Completed,
                evidence: DestructiveEvidence::Completed(ev),
            }),
            Self::Failed(ev) => PodDisposition::EndSession(DestructiveAction {
                reason: EndedReason::Failed,
                evidence: DestructiveEvidence::Failed(ev),
            }),
        }
    }

    /// Convert directly into the session lifecycle [`State`].
    pub fn into_state(self) -> State {
        self.disposition().into_state()
    }
}

/// Guarded Pod classification for a live, running, managed, owner-matched
/// Sandbox. Returns `None` if ownership, management markers, binding version,
/// deletion, lifecycle, or operating mode forbid inspecting or acting on its
/// live Pod.
pub fn classify_live_pod<'a>(
    observation: &Observation<'a>,
    expected_owner: &str,
) -> Option<PodEvidence<'a>> {
    let o = observation;
    if !o.managed
        || o.binding_version != Some(SANDBOX_BINDING_VERSION)
        || o.owner != Some(expected_owner)
        || o.deleting
        || o.lifecycle != Lifecycle::Live
        || o.operating_mode != OperatingMode::Running
    {
        return None;
    }
    Some(PodEvidence::from_live_observation(o))
}

/// Guarded classification of one observed session into either a non-destructive
/// preservation outcome or a destructive action backed by explicit runtime
/// evidence.
///
/// Enforces every ownership, management-marker, binding-version, deletion,
/// lifecycle, and operating-mode guard before evaluating Pod evidence. A
/// foreign-owner, unmarked, non-running, or deleting Sandbox can never yield
/// [`PodDisposition::EndSession`].
pub fn classify_disposition<'a>(
    observation: &Observation<'a>,
    expected_owner: &str,
) -> PodDisposition<'a> {
    let o = observation;
    if !o.managed || o.binding_version != Some(SANDBOX_BINDING_VERSION) {
        return PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::Unmarked));
    }
    if o.owner != Some(expected_owner) {
        return PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::ForeignOwner));
    }
    if o.deleting {
        return PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Draining));
    }
    match o.lifecycle {
        Lifecycle::Ended if o.operating_mode == OperatingMode::Suspended => {
            // Without a parseable timestamp the tombstone is kept forever:
            // a deferred deletion is free, a wrong one loses the record.
            return PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Ended {
                expired: at_least(o.now, o.ended_at, ENDED_RETENTION_SECS),
            }));
        }
        Lifecycle::Ending => {
            return match &o.pod {
                Some(pod) if pod.owned => {
                    PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Draining))
                }
                Some(_) => {
                    PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::ForeignPod))
                }
                None => {
                    PodDisposition::Preserve(NonDestructiveDisposition::KeepAlive(State::Ending {
                        reason: o.ended_reason.unwrap_or(EndedReason::Stopped),
                    }))
                }
            };
        }
        Lifecycle::Ended | Lifecycle::Unrecognized => {
            return PodDisposition::Preserve(NonDestructiveDisposition::Ignore(
                Ignored::Inconsistent,
            ));
        }
        Lifecycle::Live => {}
    }
    if o.operating_mode != OperatingMode::Running {
        return PodDisposition::Preserve(NonDestructiveDisposition::Ignore(Ignored::NotRunning));
    }
    PodEvidence::from_live_observation(o).disposition()
}

/// Classify one observed session. `expected_owner` is the namespace's
/// configured owner (hex); a mismatching Sandbox is never touched.
pub fn classify(observation: &Observation<'_>, expected_owner: &str) -> State {
    classify_disposition(observation, expected_owner).into_state()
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

struct AccountLimitEnvelope {
    version: u32,
    account_limit: Option<serde_json::Value>,
}

impl<'de> serde::Deserialize<'de> for AccountLimitEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = AccountLimitEnvelope;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with version and optional account_limit")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut version = None;
                let mut account_limit = None;
                let mut saw_account_limit = false;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "version" => {
                            if version.is_some() {
                                return Err(serde::de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value::<u32>()?);
                        }
                        "account_limit" => {
                            if saw_account_limit {
                                return Err(serde::de::Error::duplicate_field("account_limit"));
                            }
                            saw_account_limit = true;
                            account_limit = map.next_value::<Option<serde_json::Value>>()?;
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                let version = version.ok_or_else(|| serde::de::Error::missing_field("version"))?;
                Ok(AccountLimitEnvelope {
                    version,
                    account_limit,
                })
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// The usage-limit stop record in a runner's termination message, with or
/// without a checkpoint receipt. Untrusted: the caller bounds every value.
pub fn account_limit_record(message: &str) -> Option<serde_json::Value> {
    let envelope: AccountLimitEnvelope = serde_json::from_str(message.trim()).ok()?;
    (envelope.version == 1)
        .then_some(envelope.account_limit)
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
