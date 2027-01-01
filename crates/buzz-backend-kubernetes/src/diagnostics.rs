//! Bounded, sanitized diagnostic evidence captured from a failed Sandbox Pod
//! before Pod cleanup.
//!
//! `buzz-sandbox-reaper reconcile` persists [`FailureDiagnostics`] onto the
//! Sandbox tombstone under [`FAILURE_DIAGNOSTICS`] in the same CAS merge patch
//! that suspends the Sandbox (before the Sandbox controller deletes the Pod).
//! `buzz-sandbox-reaper serve` (`pod_failure_watch`) reads it back after Pod
//! cleanup so Buzz thread notices and signed `buzz-sandbox-failed` tags retain
//! concrete failure evidence instead of collapsing to `"failed"`.
//!
//! Security and truthfulness invariants:
//! - Never reads or persists raw termination messages, arbitrary text, Pod
//!   condition messages, logs, environment variables, or secrets.
//! - Every string token is restricted to a strict ASCII grammar and bounded
//!   length, and the full serialized annotation is capped at
//!   [`MAX_FAILURE_DIAGNOSTICS_BYTES`].
//! - Never infers `OOMKilled` from exit code `137` or invents unavailable
//!   metrics. Configured `Pod.spec` resource limits are stored separately from
//!   observed usage samples (`usage` remains `None` under `v1/Pod`-only RBAC).
//! - Bound to the session's `generation` (and `initial-pod-uid` when present)
//!   so diagnostics cannot leak across generations.

use chrono::{DateTime, SecondsFormat, Utc};
use k8s_openapi::api::core::v1::{
    ContainerStateTerminated, ContainerStatus, Pod, ResourceRequirements,
};
use kube::core::DynamicObject;
use serde::{Deserialize, Serialize};

use crate::lifecycle::{
    annotation, is_fatal_waiting_reason, AGENT_CONTAINER, GENERATION, INITIAL_POD,
};

/// Sandbox annotation carrying bounded, sanitized JSON [`FailureDiagnostics`]
/// captured before Pod cleanup for a failed session generation.
pub const FAILURE_DIAGNOSTICS: &str = "sandbox.voltage.cloud/failure-diagnostics";

/// Schema version for [`FailureDiagnostics`].
pub const FAILURE_DIAGNOSTICS_VERSION: u32 = 1;

/// Maximum serialized byte length of the [`FAILURE_DIAGNOSTICS`] annotation.
pub const MAX_FAILURE_DIAGNOSTICS_BYTES: usize = 1024;

/// Maximum character length of the formatted failure detail surfaced in Buzz
/// notices and signed `buzz-sandbox-failed` tags.
pub const MAX_FAILURE_DETAIL_CHARS: usize = 200;

/// Maximum number of container entries persisted in [`FailureDiagnostics`].
const MAX_DIAGNOSTIC_CONTAINERS: usize = 2;

const MAX_TOKEN_LEN: usize = 64;
const MAX_CONTAINER_NAME_LEN: usize = 32;
const MAX_QUANTITY_LEN: usize = 24;

/// Closed set of standard Kubernetes `PodStatus.phase` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PodPhase {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
}

impl PodPhase {
    /// Canonical Kubernetes spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
        }
    }

    /// Parse a standard Kubernetes `PodStatus.phase` value; rejects arbitrary text.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "Pending" => Some(Self::Pending),
            "Running" => Some(Self::Running),
            "Succeeded" => Some(Self::Succeeded),
            "Failed" => Some(Self::Failed),
            "Unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Sanitized `ContainerStateTerminated` facts (never includes raw `message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminatedDiagnostics {
    /// Sanitized kubelet termination reason token (e.g. `OOMKilled`, `Error`).
    /// Never inferred from `exit_code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Container exit code reported by kubelet.
    pub exit_code: i32,
    /// POSIX signal number (`1..=128`) when reported by kubelet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Canonical RFC 3339 UTC `finishedAt` timestamp reported by kubelet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// `true` when extracted from `lastState.terminated` rather than current `state`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_last_state: bool,
}

/// Sanitized fatal `ContainerStateWaiting` facts (never includes raw `message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitingDiagnostics {
    /// Sanitized kubelet waiting reason token (e.g. `CrashLoopBackOff`, `ImagePullBackOff`).
    pub reason: String,
    /// Optional prior non-zero termination from `lastState.terminated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_terminated: Option<TerminatedDiagnostics>,
}

/// Wrapped enum of sanitized container failure states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContainerFailureState {
    Terminated(TerminatedDiagnostics),
    Waiting(WaitingDiagnostics),
}

/// Sanitized failure evidence for one container inside the Sandbox Pod.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerDiagnostics {
    /// Sanitized container name (for example `agent` or `tools`).
    pub name: String,
    /// Structured container failure state.
    pub state: ContainerFailureState,
    /// Restart count when greater than zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_count: Option<i32>,
}

/// Observed resource usage sample with explicit units and sample timestamp.
///
/// Never populated from `Pod.spec` requests or limits. Under current
/// `buzz-sandbox-reaper` RBAC (which reads only `v1/Pod` and `Sandbox`, with
/// no `metrics.k8s.io` or kubelet stats access), this remains `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceUsageSample {
    /// Observed memory usage in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Observed CPU usage in millicores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millicores: Option<u64>,
    /// Observed ephemeral storage usage in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_storage_bytes: Option<u64>,
    /// Canonical RFC 3339 UTC timestamp at which the usage sample was taken.
    pub sampled_at: String,
}

/// Configured container resource limits from `Pod.spec` (not observed usage).
///
/// Values are validated Kubernetes quantity strings carrying explicit units
/// (for example `4Gi`, `2000m`, `10Gi`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerResourceLimits {
    /// Sanitized container name (`agent`, `tools`, etc.).
    pub container: String,
    /// Configured memory limit quantity with unit (e.g. `4Gi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// Configured CPU limit quantity (e.g. `2`, `2000m`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    /// Configured ephemeral-storage limit quantity with unit (e.g. `10Gi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_storage: Option<String>,
}

/// Resource context captured alongside failure diagnostics, keeping observed
/// usage strictly separate from configured `Pod.spec` limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceDiagnostics {
    /// Observed usage sample with units and sample timestamp, when available.
    /// `None` when extracted solely from `v1/Pod` under existing RBAC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResourceUsageSample>,
    /// Configured container resource limits from `Pod.spec` (distinct from usage).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<ContainerResourceLimits>,
}

/// Generation-agnostic failure snapshot extracted from one `v1/Pod`.
///
/// Cached in `buzz-sandbox-reaper`'s Pod-watch memory keyed by `Pod.metadata.uid`
/// so eviction/crash evidence survives even if the Pod disappears before the
/// reconcile pass writes the tombstone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodDiagnosticSnapshot {
    /// Observed Kubernetes `PodStatus.phase`.
    pub pod_phase: Option<PodPhase>,
    /// Sanitized Kubernetes `PodStatus.reason` token (e.g. `Evicted`).
    pub pod_reason: Option<String>,
    /// Failing container states (at most 2).
    pub containers: Vec<ContainerDiagnostics>,
    /// Separate observed usage (when available) and configured `Pod.spec` limits.
    pub resources: Option<ResourceDiagnostics>,
}

impl PodDiagnosticSnapshot {
    /// Extract sanitized failure diagnostics from `pod`, returning `None` for
    /// healthy or cleanly completed Pods with no failure evidence.
    pub fn from_pod(pod: &Pod) -> Option<Self> {
        let status = pod.status.as_ref();
        let pod_phase = status
            .and_then(|s| s.phase.as_deref())
            .and_then(PodPhase::parse);
        let pod_reason = status
            .and_then(|s| s.reason.as_deref())
            .and_then(sanitize_reason_token);
        let pod_failed_or_reason =
            matches!(pod_phase, Some(PodPhase::Failed | PodPhase::Unknown)) || pod_reason.is_some();

        let mut containers = Vec::new();
        if let Some(statuses) = status.and_then(|s| s.container_statuses.as_ref()) {
            if let Some(agent) = statuses.iter().find(|c| c.name == AGENT_CONTAINER) {
                if let Some(diag) = extract_container_diagnostics(agent, pod_failed_or_reason) {
                    containers.push(diag);
                }
            }
        }
        if containers.len() < MAX_DIAGNOSTIC_CONTAINERS {
            if let Some(inits) = status.and_then(|s| s.init_container_statuses.as_ref()) {
                for init in inits {
                    if containers.len() >= MAX_DIAGNOSTIC_CONTAINERS {
                        break;
                    }
                    if let Some(diag) = extract_container_diagnostics(init, pod_failed_or_reason) {
                        containers.push(diag);
                    }
                }
            }
        }
        if containers.len() < MAX_DIAGNOSTIC_CONTAINERS {
            if let Some(statuses) = status.and_then(|s| s.container_statuses.as_ref()) {
                for other in statuses.iter().filter(|c| c.name != AGENT_CONTAINER) {
                    if containers.len() >= MAX_DIAGNOSTIC_CONTAINERS {
                        break;
                    }
                    if let Some(diag) = extract_container_diagnostics(other, pod_failed_or_reason) {
                        containers.push(diag);
                    }
                }
            }
        }

        if containers.is_empty() && !pod_failed_or_reason {
            return None;
        }

        let limits = extract_resource_limits(pod, &containers);
        let resources = (!limits.is_empty()).then_some(ResourceDiagnostics {
            // `v1/Pod` exposes only configured requests/limits, never live or
            // peak usage. Keep `usage: None` rather than inventing values or
            // conflating limits with usage.
            usage: None,
            limits,
        });

        Some(Self {
            pod_phase,
            pod_reason,
            containers,
            resources,
        })
    }

    /// Format a concise, sanitized summary string (bounded to
    /// [`MAX_FAILURE_DETAIL_CHARS`]) from this live Pod snapshot.
    pub fn summary_detail(&self) -> Option<String> {
        format_summary_detail(
            self.pod_phase,
            self.pod_reason.as_deref(),
            &self.containers,
            self.resources.as_ref(),
        )
    }
}

/// Persisted, generation-bound failure diagnostics stored on a failed Sandbox
/// tombstone under [`FAILURE_DIAGNOSTICS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDiagnostics {
    /// Schema version (must equal [`FAILURE_DIAGNOSTICS_VERSION`]).
    pub version: u32,
    /// Owning Sandbox `sandbox.voltage.cloud/generation`; prevents cross-generation leakage.
    pub generation: String,
    /// Bound `initial-pod-uid` that produced this evidence, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_uid: Option<String>,
    /// Canonical RFC 3339 UTC timestamp when diagnostics were captured.
    pub observed_at: String,
    /// Observed Kubernetes `PodStatus.phase`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_phase: Option<PodPhase>,
    /// Sanitized Kubernetes `PodStatus.reason` token (for example `Evicted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_reason: Option<String>,
    /// Failing container states (at most 2: `agent` and/or failing sidecar/init such as `tools`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerDiagnostics>,
    /// Separate observed usage (when available) and configured `Pod.spec` limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceDiagnostics>,
}

impl FailureDiagnostics {
    /// Bind a [`PodDiagnosticSnapshot`] to a Sandbox's `generation` and
    /// optional `initial-pod-uid`. Returns `None` if `generation` is invalid.
    pub fn from_snapshot(
        snapshot: &PodDiagnosticSnapshot,
        generation: &str,
        pod_uid: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Option<Self> {
        let generation = sanitize_identifier(generation)?;
        let pod_uid = pod_uid.and_then(sanitize_identifier);
        let diagnostics = Self {
            version: FAILURE_DIAGNOSTICS_VERSION,
            generation,
            pod_uid,
            observed_at: format_rfc3339(observed_at),
            pod_phase: snapshot.pod_phase,
            pod_reason: snapshot.pod_reason.clone(),
            containers: snapshot.containers.clone(),
            resources: snapshot.resources.clone(),
        };
        diagnostics.is_valid().then_some(diagnostics)
    }

    /// Encode to a compact JSON string strictly bounded by
    /// [`MAX_FAILURE_DIAGNOSTICS_BYTES`]. Progressively drops optional
    /// secondary detail if needed; returns `None` rather than ever failing or
    /// blocking cleanup.
    pub fn encode(&self) -> Option<String> {
        if !self.is_valid() {
            return None;
        }
        if let Ok(json) = serde_json::to_string(self) {
            if json.len() <= MAX_FAILURE_DIAGNOSTICS_BYTES {
                return Some(json);
            }
        }
        let mut trimmed = self.clone();
        trimmed.resources = None;
        if let Ok(json) = serde_json::to_string(&trimmed) {
            if json.len() <= MAX_FAILURE_DIAGNOSTICS_BYTES {
                return Some(json);
            }
        }
        trimmed.containers.truncate(1);
        serde_json::to_string(&trimmed)
            .ok()
            .filter(|json| json.len() <= MAX_FAILURE_DIAGNOSTICS_BYTES)
    }

    /// Parse and validate [`FAILURE_DIAGNOSTICS`] from a Sandbox, verifying
    /// schema version, strict token sanitization, byte bounds, and binding to
    /// the Sandbox's current `generation` (and `initial-pod-uid` when present).
    ///
    /// Returns `None` for missing, legacy, malformed, stale, cross-generation,
    /// or unsafe annotations so callers fall back cleanly.
    pub fn parse_for_sandbox(sandbox: &DynamicObject) -> Option<Self> {
        let raw = annotation(sandbox, FAILURE_DIAGNOSTICS)?;
        if raw.is_empty() || raw.len() > MAX_FAILURE_DIAGNOSTICS_BYTES {
            return None;
        }
        let expected_generation = annotation(sandbox, GENERATION)?;
        let parsed: Self = serde_json::from_str(raw).ok()?;
        if parsed.version != FAILURE_DIAGNOSTICS_VERSION {
            return None;
        }
        if parsed.generation != expected_generation {
            return None;
        }
        if let (Some(diag_uid), Some(initial_uid)) =
            (parsed.pod_uid.as_deref(), annotation(sandbox, INITIAL_POD))
        {
            if diag_uid != initial_uid {
                return None;
            }
        }
        parsed.is_valid().then_some(parsed)
    }

    /// Validate every field against strict sanitization and size invariants.
    pub fn is_valid(&self) -> bool {
        if self.version != FAILURE_DIAGNOSTICS_VERSION {
            return false;
        }
        if !is_valid_identifier(&self.generation) {
            return false;
        }
        if let Some(uid) = &self.pod_uid {
            if !is_valid_identifier(uid) {
                return false;
            }
        }
        if parse_rfc3339(&self.observed_at).is_none() {
            return false;
        }
        if let Some(reason) = &self.pod_reason {
            if !is_valid_reason_token(reason) {
                return false;
            }
        }
        if self.containers.len() > MAX_DIAGNOSTIC_CONTAINERS {
            return false;
        }
        if self.containers.iter().any(|c| !is_valid_container(c)) {
            return false;
        }
        if let Some(resources) = &self.resources {
            if !is_valid_resources(resources) {
                return false;
            }
        }
        self.pod_phase.is_some() || self.pod_reason.is_some() || !self.containers.is_empty()
    }

    /// Format a concise, sanitized summary string (bounded to
    /// [`MAX_FAILURE_DETAIL_CHARS`]) for Buzz thread failure notices and signed
    /// `buzz-sandbox-failed` tags.
    pub fn summary_detail(&self) -> Option<String> {
        if !self.is_valid() {
            return None;
        }
        format_summary_detail(
            self.pod_phase,
            self.pod_reason.as_deref(),
            &self.containers,
            self.resources.as_ref(),
        )
    }
}

fn format_summary_detail(
    pod_phase: Option<PodPhase>,
    pod_reason: Option<&str>,
    containers: &[ContainerDiagnostics],
    resources: Option<&ResourceDiagnostics>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for container in containers {
        let formatted = format_container_state(&container.state);
        if container.name == AGENT_CONTAINER {
            parts.push(formatted);
        } else {
            parts.push(format!("{}: {formatted}", container.name));
        }
    }

    if parts.is_empty() {
        match (pod_reason, pod_phase) {
            (Some(reason), Some(phase)) => {
                parts.push(format!("pod {reason} (phase {})", phase.as_str()));
            }
            (Some(reason), None) => parts.push(format!("pod {reason}")),
            (None, Some(phase)) => parts.push(format!("pod phase {}", phase.as_str())),
            (None, None) => return None,
        }
    } else {
        match (pod_reason, pod_phase) {
            (Some(reason), Some(phase)) => {
                parts.push(format!("pod {reason}, phase {}", phase.as_str()));
            }
            (Some(reason), None) => parts.push(format!("pod {reason}")),
            (None, Some(phase)) => parts.push(format!("pod phase {}", phase.as_str())),
            (None, None) => {}
        }
    }

    let mut out = parts.join("; ");

    if let Some(resources) = resources {
        if let Some(usage) = &resources.usage {
            if let Some(usage_str) = format_usage_summary(usage) {
                let candidate = format!("{out}; {usage_str}");
                if candidate.len() <= MAX_FAILURE_DETAIL_CHARS {
                    out = candidate;
                }
            }
        }
        if let Some(limits_str) = format_limits_summary(&resources.limits) {
            let candidate = format!("{out}; {limits_str}");
            if candidate.len() <= MAX_FAILURE_DETAIL_CHARS {
                out = candidate;
            }
        }
    }

    if out.len() > MAX_FAILURE_DETAIL_CHARS {
        out.truncate(MAX_FAILURE_DETAIL_CHARS);
    }
    Some(out)
}

fn format_container_state(state: &ContainerFailureState) -> String {
    match state {
        ContainerFailureState::Terminated(t) => format_terminated(t),
        ContainerFailureState::Waiting(w) => match &w.last_terminated {
            Some(last) => format!("{} (last: {})", w.reason, format_terminated_compact(last)),
            None => w.reason.clone(),
        },
    }
}

fn format_terminated(t: &TerminatedDiagnostics) -> String {
    let mut detail = match t.signal {
        Some(sig) => format!("exit {}, signal {sig}", t.exit_code),
        None => format!("exit {}", t.exit_code),
    };
    if t.from_last_state {
        detail.push_str(", last state");
    }
    match t.reason.as_deref() {
        Some(reason) => format!("{reason} ({detail})"),
        None => detail,
    }
}

fn format_terminated_compact(t: &TerminatedDiagnostics) -> String {
    match (t.reason.as_deref(), t.signal) {
        (Some(reason), Some(sig)) => format!("{reason}, exit {}, signal {sig}", t.exit_code),
        (Some(reason), None) => format!("{reason}, exit {}", t.exit_code),
        (None, Some(sig)) => format!("exit {}, signal {sig}", t.exit_code),
        (None, None) => format!("exit {}", t.exit_code),
    }
}

fn format_usage_summary(usage: &ResourceUsageSample) -> Option<String> {
    let mut metrics = Vec::new();
    if let Some(mem) = usage.memory_bytes {
        metrics.push(format!("mem {mem}B"));
    }
    if let Some(cpu) = usage.cpu_millicores {
        metrics.push(format!("cpu {cpu}m"));
    }
    if let Some(disk) = usage.ephemeral_storage_bytes {
        metrics.push(format!("storage {disk}B"));
    }
    if metrics.is_empty() {
        return None;
    }
    Some(format!(
        "usage {} at {}",
        metrics.join(", "),
        usage.sampled_at
    ))
}

fn format_limits_summary(limits: &[ContainerResourceLimits]) -> Option<String> {
    let mut entries = Vec::new();
    for item in limits {
        let mut qs = Vec::new();
        if let Some(mem) = &item.memory {
            qs.push(format!("mem {mem}"));
        }
        if let Some(cpu) = &item.cpu {
            qs.push(format!("cpu {cpu}"));
        }
        if let Some(disk) = &item.ephemeral_storage {
            qs.push(format!("storage {disk}"));
        }
        if !qs.is_empty() {
            entries.push(format!("{} {}", item.container, qs.join("/")));
        }
    }
    if entries.is_empty() {
        return None;
    }
    Some(format!("limit {}", entries.join(", ")))
}

fn extract_container_diagnostics(
    status: &ContainerStatus,
    pod_failed_or_reason: bool,
) -> Option<ContainerDiagnostics> {
    let name = sanitize_container_name(&status.name)?;
    let restart_count = (status.restart_count > 0).then_some(status.restart_count);

    if let Some(state) = &status.state {
        if let Some(terminated) = &state.terminated {
            if terminated.exit_code != 0 {
                return Some(ContainerDiagnostics {
                    name,
                    state: ContainerFailureState::Terminated(extract_terminated(terminated, false)),
                    restart_count,
                });
            }
            return None;
        }
        if let Some(waiting) = &state.waiting {
            if let Some(reason) = waiting
                .reason
                .as_deref()
                .filter(|r| is_fatal_waiting_reason(r))
                .and_then(sanitize_reason_token)
            {
                let last_terminated = status
                    .last_state
                    .as_ref()
                    .and_then(|s| s.terminated.as_ref())
                    .filter(|t| t.exit_code != 0)
                    .map(|t| extract_terminated(t, true));
                return Some(ContainerDiagnostics {
                    name,
                    state: ContainerFailureState::Waiting(WaitingDiagnostics {
                        reason,
                        last_terminated,
                    }),
                    restart_count,
                });
            }
        }
    }

    if pod_failed_or_reason {
        if let Some(terminated) = status
            .last_state
            .as_ref()
            .and_then(|s| s.terminated.as_ref())
            .filter(|t| t.exit_code != 0)
        {
            return Some(ContainerDiagnostics {
                name,
                state: ContainerFailureState::Terminated(extract_terminated(terminated, true)),
                restart_count,
            });
        }
    }

    None
}

fn extract_terminated(
    terminated: &ContainerStateTerminated,
    from_last_state: bool,
) -> TerminatedDiagnostics {
    // Deliberately ignore `terminated.message` (untrusted arbitrary text).
    TerminatedDiagnostics {
        reason: terminated.reason.as_deref().and_then(sanitize_reason_token),
        exit_code: terminated.exit_code,
        signal: terminated.signal.filter(|&sig| (1..=128).contains(&sig)),
        finished_at: terminated.finished_at.as_ref().map(|t| format_rfc3339(t.0)),
        from_last_state,
    }
}

fn extract_resource_limits(
    pod: &Pod,
    failing_containers: &[ContainerDiagnostics],
) -> Vec<ContainerResourceLimits> {
    let Some(spec) = pod.spec.as_ref() else {
        return Vec::new();
    };
    let mut target_names: Vec<&str> = failing_containers.iter().map(|c| c.name.as_str()).collect();
    if target_names.is_empty() {
        target_names.push(AGENT_CONTAINER);
    }
    let mut out = Vec::new();
    let all_specs = spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten());
    for cspec in all_specs {
        if out.len() >= MAX_DIAGNOSTIC_CONTAINERS {
            break;
        }
        if !target_names.contains(&cspec.name.as_str()) {
            continue;
        }
        if out
            .iter()
            .any(|existing: &ContainerResourceLimits| existing.container == cspec.name)
        {
            continue;
        }
        if let Some(limits) = cspec
            .resources
            .as_ref()
            .and_then(|r| extract_limits_for_container(&cspec.name, r))
        {
            out.push(limits);
        }
    }
    out
}

fn extract_limits_for_container(
    name: &str,
    resources: &ResourceRequirements,
) -> Option<ContainerResourceLimits> {
    let container = sanitize_container_name(name)?;
    let limits = resources.limits.as_ref()?;
    let memory = limits
        .get("memory")
        .and_then(|q| sanitize_k8s_quantity(&q.0));
    let cpu = limits.get("cpu").and_then(|q| sanitize_k8s_quantity(&q.0));
    let ephemeral_storage = limits
        .get("ephemeral-storage")
        .and_then(|q| sanitize_k8s_quantity(&q.0));
    if memory.is_none() && cpu.is_none() && ephemeral_storage.is_none() {
        return None;
    }
    Some(ContainerResourceLimits {
        container,
        memory,
        cpu,
        ephemeral_storage,
    })
}

fn format_rfc3339(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    if value.len() > 40 {
        return None;
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn is_valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sanitize_identifier(value: &str) -> Option<String> {
    is_valid_identifier(value).then(|| value.to_owned())
}

fn is_valid_reason_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn sanitize_reason_token(value: &str) -> Option<String> {
    is_valid_reason_token(value).then(|| value.to_owned())
}

fn is_valid_container_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CONTAINER_NAME_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn sanitize_container_name(value: &str) -> Option<String> {
    is_valid_container_name(value).then(|| value.to_owned())
}

fn is_valid_k8s_quantity(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_QUANTITY_LEN {
        return false;
    }
    let suffix_start = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let (number, suffix) = value.split_at(suffix_start);
    if number.is_empty() || number.starts_with('.') || number.ends_with('.') {
        return false;
    }
    if number.bytes().filter(|&b| b == b'.').count() > 1 {
        return false;
    }
    matches!(
        suffix,
        "" | "n"
            | "u"
            | "m"
            | "k"
            | "M"
            | "G"
            | "T"
            | "P"
            | "E"
            | "Ki"
            | "Mi"
            | "Gi"
            | "Ti"
            | "Pi"
            | "Ei"
    )
}

fn sanitize_k8s_quantity(value: &str) -> Option<String> {
    is_valid_k8s_quantity(value).then(|| value.to_owned())
}

fn is_valid_terminated(t: &TerminatedDiagnostics) -> bool {
    if let Some(reason) = &t.reason {
        if !is_valid_reason_token(reason) {
            return false;
        }
    }
    if let Some(sig) = t.signal {
        if !(1..=128).contains(&sig) {
            return false;
        }
    }
    if let Some(finished_at) = &t.finished_at {
        if parse_rfc3339(finished_at).is_none() {
            return false;
        }
    }
    true
}

fn is_valid_container(c: &ContainerDiagnostics) -> bool {
    if !is_valid_container_name(&c.name) {
        return false;
    }
    if let Some(rc) = c.restart_count {
        if rc <= 0 {
            return false;
        }
    }
    match &c.state {
        ContainerFailureState::Terminated(t) => is_valid_terminated(t),
        ContainerFailureState::Waiting(w) => {
            is_valid_reason_token(&w.reason)
                && w.last_terminated.as_ref().is_none_or(is_valid_terminated)
        }
    }
}

fn is_valid_resources(r: &ResourceDiagnostics) -> bool {
    if let Some(usage) = &r.usage {
        if parse_rfc3339(&usage.sampled_at).is_none() {
            return false;
        }
        if usage.memory_bytes.is_none()
            && usage.cpu_millicores.is_none()
            && usage.ephemeral_storage_bytes.is_none()
        {
            return false;
        }
    }
    if r.limits.len() > MAX_DIAGNOSTIC_CONTAINERS {
        return false;
    }
    for limit in &r.limits {
        if !is_valid_container_name(&limit.container) {
            return false;
        }
        if let Some(m) = &limit.memory {
            if !is_valid_k8s_quantity(m) {
                return false;
            }
        }
        if let Some(c) = &limit.cpu {
            if !is_valid_k8s_quantity(c) {
                return false;
            }
        }
        if let Some(e) = &limit.ephemeral_storage {
            if !is_valid_k8s_quantity(e) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2027-01-01T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sandbox_with(
        generation: &str,
        pod_uid: Option<&str>,
        raw_diag: Option<&str>,
    ) -> DynamicObject {
        let mut ann = json!({ (GENERATION): generation });
        if let Some(uid) = pod_uid {
            ann[INITIAL_POD] = json!(uid);
        }
        if let Some(diag) = raw_diag {
            ann[FAILURE_DIAGNOSTICS] = json!(diag);
        }
        serde_json::from_value(json!({
            "apiVersion": "agents.x-k8s.io/v1beta1",
            "kind": "Sandbox",
            "metadata": {
                "name": "sb-test",
                "uid": "sb-uid",
                "annotations": ann,
            },
            "spec": { "operatingMode": "Suspended" }
        }))
        .unwrap()
    }

    #[test]
    fn oomkilled_and_error_137_stay_distinct_and_raw_messages_are_dropped() {
        let oom_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-1", "uid": "pod-1" },
            "spec": {
                "containers": [{
                    "name": "agent",
                    "resources": { "limits": { "memory": "4Gi", "cpu": "2" } }
                }]
            },
            "status": {
                "phase": "Failed",
                "message": "SECRET_TOKEN=ghp_supersecret raw pod message",
                "containerStatuses": [{
                    "name": "agent",
                    "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                    "state": {
                        "terminated": {
                            "exitCode": 137,
                            "signal": 9,
                            "reason": "OOMKilled",
                            "message": "customer data secret-payload"
                        }
                    }
                }]
            }
        }))
        .unwrap();

        let oom_snap = PodDiagnosticSnapshot::from_pod(&oom_pod).unwrap();
        let oom_diag =
            FailureDiagnostics::from_snapshot(&oom_snap, "gen1", Some("pod-1"), ts()).unwrap();
        let encoded = oom_diag.encode().unwrap();
        assert!(!encoded.contains("SECRET_TOKEN"));
        assert!(!encoded.contains("customer data"));
        assert!(!encoded.contains("secret-payload"));
        assert!(oom_diag.resources.as_ref().unwrap().usage.is_none());
        assert_eq!(oom_diag.resources.as_ref().unwrap().limits.len(), 1);
        assert_eq!(
            oom_diag.summary_detail().as_deref(),
            Some("OOMKilled (exit 137, signal 9); pod phase Failed; limit agent mem 4Gi/cpu 2")
        );

        let err137_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-2", "uid": "pod-2" },
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "agent",
                    "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                    "state": {
                        "terminated": {
                            "exitCode": 137,
                            "reason": "Error",
                            "message": "killed"
                        }
                    }
                }]
            }
        }))
        .unwrap();
        let err_snap = PodDiagnosticSnapshot::from_pod(&err137_pod).unwrap();
        let err_diag =
            FailureDiagnostics::from_snapshot(&err_snap, "gen2", Some("pod-2"), ts()).unwrap();
        let err_detail = err_diag.summary_detail().unwrap();
        assert_eq!(err_detail, "Error (exit 137); pod phase Failed");
        assert!(!err_detail.contains("OOM"));
    }

    #[test]
    fn eviction_without_container_state_is_preserved() {
        let evicted_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-evict", "uid": "pod-evict" },
            "status": {
                "phase": "Failed",
                "reason": "Evicted",
                "message": "The node was low on resource: ephemeral-storage."
            }
        }))
        .unwrap();
        let snap = PodDiagnosticSnapshot::from_pod(&evicted_pod).unwrap();
        assert_eq!(snap.pod_phase, Some(PodPhase::Failed));
        assert_eq!(snap.pod_reason.as_deref(), Some("Evicted"));
        assert!(snap.containers.is_empty());

        let diag =
            FailureDiagnostics::from_snapshot(&snap, "gen-evict", Some("pod-evict"), ts()).unwrap();
        let encoded = diag.encode().unwrap();
        assert!(!encoded.contains("The node was low"));
        let sb = sandbox_with("gen-evict", Some("pod-evict"), Some(&encoded));
        let parsed = FailureDiagnostics::parse_for_sandbox(&sb).unwrap();
        assert_eq!(
            parsed.summary_detail().as_deref(),
            Some("pod Evicted (phase Failed)")
        );
    }

    #[test]
    fn rejects_stale_generation_mismatched_pod_uid_and_unsafe_inputs() {
        let snap = PodDiagnosticSnapshot {
            pod_phase: Some(PodPhase::Failed),
            pod_reason: Some("Evicted".into()),
            containers: Vec::new(),
            resources: None,
        };
        let diag =
            FailureDiagnostics::from_snapshot(&snap, "gen-old", Some("pod-old"), ts()).unwrap();
        let encoded = diag.encode().unwrap();

        // Cross-generation leak rejected
        let newer_gen = sandbox_with("gen-new", Some("pod-old"), Some(&encoded));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&newer_gen), None);

        // Mismatched pod UID rejected
        let other_pod = sandbox_with("gen-old", Some("pod-new"), Some(&encoded));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&other_pod), None);

        // Unsafe reason with spaces/URL rejected
        let unsafe_json = json!({
            "version": 1,
            "generation": "gen-old",
            "observed_at": "2027-01-01T02:00:00Z",
            "pod_reason": "see https://evil.invalid"
        })
        .to_string();
        let unsafe_sb = sandbox_with("gen-old", None, Some(&unsafe_json));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&unsafe_sb), None);

        // Unknown field rejected
        let extra_field = json!({
            "version": 1,
            "generation": "gen-old",
            "observed_at": "2027-01-01T02:00:00Z",
            "pod_phase": "Failed",
            "raw_message": "secret"
        })
        .to_string();
        let extra_sb = sandbox_with("gen-old", None, Some(&extra_field));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&extra_sb), None);

        // Wrong version rejected
        let wrong_ver = json!({
            "version": 2,
            "generation": "gen-old",
            "observed_at": "2027-01-01T02:00:00Z",
            "pod_phase": "Failed"
        })
        .to_string();
        let wrong_ver_sb = sandbox_with("gen-old", None, Some(&wrong_ver));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&wrong_ver_sb), None);

        // Oversized payload rejected
        let oversized = "x".repeat(MAX_FAILURE_DIAGNOSTICS_BYTES + 1);
        let oversized_sb = sandbox_with("gen-old", None, Some(&oversized));
        assert_eq!(FailureDiagnostics::parse_for_sandbox(&oversized_sb), None);
    }

    #[test]
    fn clean_exit_produces_no_failure_snapshot() {
        let ok_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-ok", "uid": "pod-ok" },
            "status": {
                "phase": "Succeeded",
                "containerStatuses": [{
                    "name": "agent",
                    "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                    "state": { "terminated": { "exitCode": 0, "reason": "Completed" } }
                }]
            }
        }))
        .unwrap();
        assert_eq!(PodDiagnosticSnapshot::from_pod(&ok_pod), None);
    }

    #[test]
    fn resource_usage_with_units_and_sample_time_stays_separate_from_limits() {
        let diag = FailureDiagnostics {
            version: FAILURE_DIAGNOSTICS_VERSION,
            generation: "gen-res".into(),
            pod_uid: Some("pod-res".into()),
            observed_at: "2027-01-01T02:00:00Z".into(),
            pod_phase: Some(PodPhase::Failed),
            pod_reason: None,
            containers: vec![ContainerDiagnostics {
                name: "agent".into(),
                state: ContainerFailureState::Terminated(TerminatedDiagnostics {
                    reason: Some("Error".into()),
                    exit_code: 137,
                    signal: Some(9),
                    finished_at: Some("2027-01-01T01:59:59Z".into()),
                    from_last_state: false,
                }),
                restart_count: None,
            }],
            resources: Some(ResourceDiagnostics {
                usage: Some(ResourceUsageSample {
                    memory_bytes: Some(3_800_000_000),
                    cpu_millicores: Some(1800),
                    ephemeral_storage_bytes: None,
                    sampled_at: "2027-01-01T01:59:55Z".into(),
                }),
                limits: vec![ContainerResourceLimits {
                    container: "agent".into(),
                    memory: Some("4Gi".into()),
                    cpu: Some("2".into()),
                    ephemeral_storage: None,
                }],
            }),
        };
        let encoded = diag.encode().unwrap();
        let sb = sandbox_with("gen-res", Some("pod-res"), Some(&encoded));
        let parsed = FailureDiagnostics::parse_for_sandbox(&sb).unwrap();
        let detail = parsed.summary_detail().unwrap();
        assert!(detail.contains("usage mem 3800000000B, cpu 1800m at 2027-01-01T01:59:55Z"));
        assert!(detail.contains("limit agent mem 4Gi/cpu 2"));

        // Usage without any metric or with an invalid timestamp is rejected.
        let empty_usage = json!({
            "version": 1,
            "generation": "gen-res",
            "observed_at": "2027-01-01T02:00:00Z",
            "pod_phase": "Failed",
            "resources": {
                "usage": { "sampled_at": "2027-01-01T01:59:55Z" }
            }
        })
        .to_string();
        assert_eq!(
            FailureDiagnostics::parse_for_sandbox(&sandbox_with(
                "gen-res",
                None,
                Some(&empty_usage)
            )),
            None
        );
    }

    #[test]
    fn crashloop_last_terminated_and_unknown_pod_phase_are_captured() {
        let crashloop_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-cl", "uid": "pod-cl" },
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "agent",
                    "image": "i", "imageID": "", "ready": false, "restartCount": 3,
                    "state": { "waiting": { "reason": "CrashLoopBackOff", "message": "back-off secret" } },
                    "lastState": { "terminated": { "exitCode": 137, "signal": 9, "reason": "OOMKilled", "message": "secret" } }
                }]
            }
        }))
        .unwrap();
        let snap = PodDiagnosticSnapshot::from_pod(&crashloop_pod).unwrap();
        assert_eq!(
            snap.summary_detail().as_deref(),
            Some("CrashLoopBackOff (last: OOMKilled, exit 137, signal 9); pod phase Running")
        );

        let unknown_pod: Pod = serde_json::from_value(json!({
            "metadata": { "name": "sb-unk", "uid": "pod-unk" },
            "status": { "phase": "Unknown" }
        }))
        .unwrap();
        let unk_snap = PodDiagnosticSnapshot::from_pod(&unknown_pod).unwrap();
        assert_eq!(
            unk_snap.summary_detail().as_deref(),
            Some("pod phase Unknown")
        );
    }
}
