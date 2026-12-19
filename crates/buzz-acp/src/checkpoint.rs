//! Checkpoint the workspace after all adapter processes have stopped, and in
//! the background after completed turns.
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::observer::{pod_event_counters, ObserverContext, ObserverHandle};

const RECEIPT_BUDGET: usize = 2048;

/// Bound of one `buzz-agent-checkpoint save`.
const SAVE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a running background save may continue after the stop path
/// starts, overlapping the drain, before the final save cancels it.
pub(crate) const TURN_SAVE_SETTLE: Duration = Duration::from_secs(60);

/// Longest quarantine that follows a failed final save.
const QUARANTINE_TIMEOUT: Duration = Duration::from_secs(90);

/// A quarantine with less time than this left before the stop deadline is
/// skipped (reported as `checkpoint_quarantine_failed`, reason `deadline`).
const QUARANTINE_MINIMUM: Duration = Duration::from_secs(10);

/// Time from the start of the stop path by which the quarantine must end:
/// the Sandbox Pod's 300s termination grace period
/// (`config::TERMINATION_GRACE_SECONDS` in buzz-backend-kubernetes), less the
/// 5s relay close that follows the checkpoint and a 5s margin. The drains
/// before the checkpoint have no shared bound (docs/remote-agents.md
/// §Stop and Delete), so the quarantine takes what remains of this budget
/// rather than adding a fixed term to it.
pub(crate) const STOP_BUDGET: Duration = Duration::from_secs(290);

const _: () = assert!(TURN_SAVE_SETTLE.as_secs() + SAVE_TIMEOUT.as_secs() < STOP_BUDGET.as_secs());

/// Why a stop checkpoint failed. Helper stderr is discarded because it may
/// carry storage credentials, so these variants are the whole diagnosis.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckpointError {
    #[error("could not start buzz-agent-checkpoint: {0}")]
    Spawn(std::io::Error),
    #[error("could not read the checkpoint helper: {0}")]
    Io(std::io::Error),
    #[error("checkpoint helper did not finish within {0:?}")]
    Timeout(Duration),
    #[error("checkpoint helper failed ({0})")]
    ExitStatus(std::process::ExitStatus),
    #[error("checkpoint receipt exceeds {RECEIPT_BUDGET} bytes")]
    ReceiptOversized,
    #[error("invalid checkpoint receipt: {0}")]
    ReceiptInvalid(&'static str),
    #[error("checkpoint save was cancelled")]
    Cancelled,
}

impl CheckpointError {
    fn reason(&self) -> &'static str {
        match self {
            Self::Spawn(_) => "spawn",
            Self::Io(_) => "io",
            Self::Timeout(_) => "timeout",
            Self::ExitStatus(_) => "exit_status",
            Self::ReceiptOversized => "receipt_oversized",
            Self::ReceiptInvalid(_) => "receipt_invalid",
            Self::Cancelled => "cancelled",
        }
    }

    /// The helper step that failed, from its exit code.
    fn step(&self) -> Option<&'static str> {
        match self {
            Self::ExitStatus(status) => helper_step(status.code()?),
            _ => None,
        }
    }

    fn details(&self) -> serde_json::Value {
        let mut details = serde_json::json!({"reason": self.reason()});
        if let Self::ExitStatus(status) = self {
            details["exit_code"] = status.code().into();
        }
        if let Some(step) = self.step() {
            details["step"] = step.into();
        }
        details
    }
}

/// `buzz-agent-checkpoint` exits with one code per step (`STEPS` in
/// `voltage/images/buzz-agent/checkpoint.py`), so a failure names its step
/// without the helper output.
fn helper_step(code: i32) -> Option<&'static str> {
    Some(match code {
        10 => "reading the checkpoint settings",
        11 => "scanning for secrets",
        12 => "packing the workspace",
        13 => "uploading the checkpoint",
        14 => "restoring the checkpoint",
        _ => return None,
    })
}

/// Only these fields reach activity; anything else the helper adds is ignored.
#[derive(Deserialize)]
struct Receipt {
    version: u32,
    key: String,
    sha256: String,
    repositories: u64,
    bytes: u64,
}

fn receipt(bytes: &[u8]) -> Result<serde_json::Value, CheckpointError> {
    let saved: Receipt = serde_json::from_slice(bytes)
        .map_err(|_| CheckpointError::ReceiptInvalid("malformed receipt"))?;
    if saved.version != 1 {
        return Err(CheckpointError::ReceiptInvalid("unsupported version"));
    }
    if saved.sha256.len() != 64 || !saved.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CheckpointError::ReceiptInvalid("invalid sha256"));
    }
    let key = saved.key.as_str();
    if key.is_empty()
        || key.len() > 200
        || key.starts_with('/')
        || key.contains("..")
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-/._".contains(&b))
    {
        return Err(CheckpointError::ReceiptInvalid("invalid key"));
    }
    Ok(serde_json::json!({"key":saved.key,"sha256":saved.sha256,
        "repositories":saved.repositories,"bytes":saved.bytes}))
}

/// Kubernetes container termination-message path. The kubelet mounts it into
/// every container, and the in-cluster reaper reads the receipt back from the
/// agent container's terminated status (`lifecycle::CheckpointReceipt` in
/// `buzz-backend-kubernetes`).
const TERMINATION_LOG: &str = "/dev/termination-log";

/// Termination-message wire format:
/// `{"version":1,"checkpoint":"<key>","checkpoint_bytes":<n>}`.
/// A hosted Claude subscription runner that stopped on a usage limit adds
/// `account_limit` (see [`record_account_limit`]), with or without a
/// checkpoint. Field order is the declaration order, so the bytes are stable.
/// Bounded completion metadata written by swarm workers to the termination log.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SwarmSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reply_event_id: Option<String>,
    pub excerpt: String,
}

#[derive(serde::Serialize)]
struct TerminationReceipt<'a> {
    version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkpoint_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_limit: Option<&'a serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    swarm_summary: Option<&'a SwarmSummary>,
}

/// The account-limit stop record of this process, set once when a runner
/// stops on a usage limit. Every later termination message carries it, so
/// the Sandbox manager sees it whether or not the final save succeeds.
static ACCOUNT_LIMIT: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
/// Optional bounded swarm completion summary recorded during a swarm worker run.
static SWARM_SUMMARY: std::sync::Mutex<Option<SwarmSummary>> = std::sync::Mutex::new(None);

/// Record the latest published reply metadata for a swarm worker so the
/// Swarm Coordinator can read it from `/dev/termination-log` on exit.
#[allow(dead_code)]
pub(crate) fn record_swarm_summary(last_reply_event_id: Option<String>, excerpt: &str) {
    let trimmed: String = excerpt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(240)
        .collect();
    if let Ok(mut guard) = SWARM_SUMMARY.lock() {
        *guard = Some(SwarmSummary {
            last_reply_event_id,
            excerpt: trimmed,
        });
    }
}

/// Record why a hosted Claude subscription runner stopped, for the Sandbox
/// manager's usage-limit continuation. Written to the termination message at
/// once, then kept in the final save's receipt.
pub(crate) fn record_account_limit(record: serde_json::Value) {
    let _ = ACCOUNT_LIMIT.set(record);
    if let Err(error) = write_termination(Path::new(TERMINATION_LOG), None, None) {
        tracing::warn!(%error, "could not write the account-limit termination record");
    }
}

/// The termination message for `checkpoint` and the account-limit record.
/// `None` when there is nothing to report: the message is left empty.
#[cfg(test)]
fn termination_record(
    checkpoint: Option<&str>,
    checkpoint_bytes: Option<u64>,
    account_limit: Option<&serde_json::Value>,
) -> serde_json::Result<Option<String>> {
    termination_record_full(checkpoint, checkpoint_bytes, account_limit, None)
}

fn termination_record_full(
    checkpoint: Option<&str>,
    checkpoint_bytes: Option<u64>,
    account_limit: Option<&serde_json::Value>,
    swarm_summary: Option<&SwarmSummary>,
) -> serde_json::Result<Option<String>> {
    if checkpoint.is_none() && account_limit.is_none() && swarm_summary.is_none() {
        return Ok(None);
    }
    serde_json::to_string(&TerminationReceipt {
        version: 1,
        checkpoint,
        checkpoint_bytes: checkpoint.and(checkpoint_bytes),
        account_limit,
        swarm_summary,
    })
    .map(Some)
}

fn helper(action: &str) -> Command {
    let mut command = crate::job_env::helper("buzz-agent-checkpoint");
    command.arg(action);
    command
}

/// The final save, after every adapter has stopped. When it fails, the
/// workspace is quarantined: stored without the secret scan under the
/// session's `quarantine/` prefix, so the work survives the Pod's node. The
/// quarantine ends by `stop_deadline` ([`STOP_BUDGET`] after the stop path
/// started). The failed save is still the result, so the harness exits
/// non-zero.
pub(crate) async fn save(
    observer: Option<&ObserverHandle>,
    stop_deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    final_save(
        observer,
        helper("save"),
        helper("quarantine"),
        Some(Path::new(TERMINATION_LOG)),
        stop_deadline,
    )
    .await
}

async fn final_save(
    observer: Option<&ObserverHandle>,
    save: Command,
    quarantine: Command,
    termination_log: Option<&Path>,
    stop_deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    let saved = save_with_command(observer, save, SAVE_TIMEOUT, termination_log).await;
    if saved.is_err() {
        let left = stop_deadline.saturating_duration_since(tokio::time::Instant::now());
        if left < QUARANTINE_MINIMUM {
            tracing::error!("no time left before the stop deadline to quarantine the workspace");
            if let Some(observer) = observer {
                observer.emit(
                    "checkpoint_quarantine_failed",
                    None,
                    &ObserverContext::default(),
                    serde_json::json!({"reason": "deadline"}),
                );
            }
        } else {
            quarantine_with_command(observer, quarantine, QUARANTINE_TIMEOUT.min(left)).await;
        }
    }
    saved.map_err(failed)
}

/// A background save after a completed turn. Its failure only logs: the
/// final save still runs, and quarantines the workspace if it fails too.
async fn turn_save(observer: Option<&ObserverHandle>) -> anyhow::Result<()> {
    save_with_command(observer, helper("save"), SAVE_TIMEOUT, None)
        .await
        .map_err(failed)
}

fn failed(error: CheckpointError) -> anyhow::Error {
    anyhow::Error::new(error).context("workspace checkpoint failed")
}

/// Store the workspace unscanned after a failed final save. It writes no
/// termination receipt: the reaper finds the archive by listing the
/// session's quarantine prefix. Reports `checkpoint_quarantined` with the
/// receipt, or `checkpoint_quarantine_failed` with the reason.
async fn quarantine_with_command(
    observer: Option<&ObserverHandle>,
    mut command: Command,
    timeout: Duration,
) {
    let emit = |kind, details| {
        if let Some(observer) = observer {
            observer.emit(kind, None, &ObserverContext::default(), details);
        }
    };
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    match run_checkpoint(command, timeout).await {
        Ok(details) => {
            if let Some(bytes) = details["bytes"].as_u64() {
                observer
                    .map_or_else(|| pod_event_counters(), ObserverHandle::pod_counters)
                    .record_checkpoint_bytes(bytes);
            }
            tracing::warn!(
                "final checkpoint failed; quarantined the workspace without the secret scan"
            );
            emit("checkpoint_quarantined", details);
        }
        Err(error) => {
            tracing::error!(
                reason = error.reason(),
                step = error.step(),
                "workspace quarantine failed: {error}"
            );
            emit("checkpoint_quarantine_failed", error.details());
        }
    }
}

type SaveFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Background checkpoints after completed turns. A node lost without warning
/// sends no SIGTERM, so the save on stop never runs; these bound the loss to
/// the work since the last one. Saves start only at idle points, one runs at
/// a time, at most one starts per `interval`, and the save on stop still runs
/// after the adapters exit. A completed turn whose save cannot start yet stays
/// pending until [`TurnCheckpoints::at_idle`] finds an idle point.
pub(crate) struct TurnCheckpoints {
    interval: Duration,
    start: Box<dyn FnMut() -> SaveFuture + Send>,
    last_started: Option<tokio::time::Instant>,
    running: Option<tokio::task::JoinHandle<()>>,
    pending: bool,
}

/// What the harness still has in progress when a turn completes.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Busy {
    /// A dispatched turn or heartbeat has not completed.
    pub(crate) turn_in_flight: bool,
    /// A prompt task has not been joined yet.
    pub(crate) prompt_tasks: bool,
    /// Accepted work waits for dispatch, including a retry in backoff.
    pub(crate) work_queued: bool,
}

impl Busy {
    fn any(self) -> bool {
        self.turn_in_flight || self.prompt_tasks || self.work_queued
    }
}

impl TurnCheckpoints {
    /// Saves through `buzz-agent-checkpoint save`; `interval` zero disables.
    pub(crate) fn new(interval: Duration, observer: Option<ObserverHandle>) -> Self {
        Self::with_start(
            interval,
            Box::new(move || {
                let observer = observer.clone();
                Box::pin(async move {
                    if let Err(error) = turn_save(observer.as_ref()).await {
                        tracing::warn!(%error, "turn checkpoint failed");
                    }
                })
            }),
        )
    }

    fn with_start(interval: Duration, start: Box<dyn FnMut() -> SaveFuture + Send>) -> Self {
        Self {
            interval,
            start,
            last_started: None,
            running: None,
            pending: false,
        }
    }

    /// After a completed turn has been handled and pending work dispatched:
    /// start a background save if nothing is `busy`, no save is running, and
    /// none started less than `interval` ago. Saving only at idle points keeps
    /// a save from reading a workspace that queued work is about to change. A
    /// turn that starts while the save runs can still race it, so only the
    /// final save on stop attests the workspace.
    pub(crate) fn after_turn(&mut self, busy: Busy) {
        if self.interval.is_zero() {
            return;
        }
        self.pending = true;
        self.at_idle(busy);
    }

    /// Whether a completed turn still waits for its save.
    pub(crate) fn is_pending(&self) -> bool {
        self.pending
    }

    /// Start the save a completed turn is still waiting for, under the same
    /// rules as [`TurnCheckpoints::after_turn`]. A turn's result arrives
    /// before its prompt task is joined, so the save can find the pool busy
    /// at that turn's own completion.
    pub(crate) fn at_idle(&mut self, busy: Busy) {
        if !self.pending || busy.any() || self.running.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let now = tokio::time::Instant::now();
        if self
            .last_started
            .is_some_and(|at| now.duration_since(at) < self.interval)
        {
            return;
        }
        self.pending = false;
        self.last_started = Some(now);
        self.running = Some(tokio::spawn((self.start)()));
    }

    /// Before the save on stop: let a running save finish by `deadline`,
    /// otherwise cancel it (its helper process group is killed, and it
    /// reports `checkpoint_failed` with reason `cancelled`).
    pub(crate) async fn settle(&mut self, deadline: tokio::time::Instant) {
        if let Some(mut task) = self.running.take() {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

/// Reports a started save that never finished, so every `checkpoint_started`
/// has an outcome: dropped (cancelled) before disarming, it emits
/// `checkpoint_failed` with reason `cancelled`.
struct CancelledOnDrop<'a>(Option<&'a ObserverHandle>);

impl Drop for CancelledOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(observer) = self.0.take() {
            observer.emit(
                "checkpoint_failed",
                None,
                &ObserverContext::default(),
                CheckpointError::Cancelled.details(),
            );
        }
    }
}

/// Record the saved checkpoint key as the container's termination message.
/// The file is never created: it exists only where the kubelet mounted it, so
/// `NotFound` is a local run and succeeds without writing. Any other open or
/// write failure is returned.
fn write_termination_receipt(
    path: &Path,
    key: &str,
    checkpoint_bytes: Option<u64>,
) -> std::io::Result<()> {
    write_termination(path, Some(key), checkpoint_bytes)
}

/// Replace the termination message with the receipt for `key` (when set) and
/// this process's account-limit record. With neither, the message is emptied.
fn write_termination(
    path: &Path,
    key: Option<&str>,
    checkpoint_bytes: Option<u64>,
) -> std::io::Result<()> {
    let swarm = SWARM_SUMMARY.lock().ok().and_then(|guard| guard.clone());
    let receipt =
        termination_record_full(key, checkpoint_bytes, ACCOUNT_LIMIT.get(), swarm.as_ref())?
            .unwrap_or_default();
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    std::io::Write::write_all(&mut file, receipt.as_bytes())
}

async fn save_with_command(
    observer: Option<&ObserverHandle>,
    mut command: Command,
    timeout: Duration,
    termination_log: Option<&Path>,
) -> Result<(), CheckpointError> {
    // Only the final save may attest that all workspace writes have stopped.
    // An account-limit record survives the reset.
    if let Some(path) = termination_log {
        let _ = write_termination(path, None, None);
    }
    let emit = |kind, details| {
        if let Some(observer) = observer {
            observer.emit(kind, None, &ObserverContext::default(), details);
        }
    };
    emit("checkpoint_started", serde_json::json!({}));
    let mut cancelled = CancelledOnDrop(observer);
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    let saved = run_checkpoint(command, timeout).await;
    cancelled.0 = None;
    match saved {
        Ok(details) => {
            let bytes = details["bytes"].as_u64();
            if let Some(bytes) = bytes {
                observer
                    .map_or_else(|| pod_event_counters(), ObserverHandle::pod_counters)
                    .record_checkpoint_bytes(bytes);
            }
            if let (Some(path), Some(key)) = (termination_log, details["key"].as_str()) {
                // The checkpoint itself is saved and the stop proceeds; the
                // reaper can still discover the saved object in the session prefix.
                if let Err(error) = write_termination_receipt(path, key, bytes) {
                    tracing::warn!(%error, "could not write the checkpoint termination receipt");
                    emit(
                        "checkpoint_receipt_failed",
                        serde_json::json!({"error_kind": error.kind().to_string()}),
                    );
                }
            }
            emit("checkpoint_saved", details);
            Ok(())
        }
        Err(error) => {
            tracing::error!(
                reason = error.reason(),
                step = error.step(),
                "workspace checkpoint failed: {error}"
            );
            emit("checkpoint_failed", error.details());
            Err(error)
        }
    }
}

async fn run_checkpoint(
    mut command: Command,
    timeout: Duration,
) -> Result<serde_json::Value, CheckpointError> {
    let mut child = command.spawn().map_err(CheckpointError::Spawn)?;
    // `id()` is `None` once the helper is reaped. Capture the group now so a
    // failed helper's surviving descendants are still killed.
    #[cfg(unix)]
    let mut group = KillGroupOnDrop(child.id().and_then(|id| i32::try_from(id).ok()));
    let stdout = child.stdout.take().ok_or_else(|| {
        CheckpointError::Io(std::io::Error::other("checkpoint output is missing"))
    })?;
    let result = tokio::time::timeout(timeout, async {
        let mut output = Vec::new();
        stdout
            .take(RECEIPT_BUDGET as u64 + 1)
            .read_to_end(&mut output)
            .await
            .map_err(CheckpointError::Io)?;
        if output.len() > RECEIPT_BUDGET {
            return Err(CheckpointError::ReceiptOversized);
        }
        let status = child.wait().await.map_err(CheckpointError::Io)?;
        if !status.success() {
            return Err(CheckpointError::ExitStatus(status));
        }
        receipt(&output)
    })
    .await
    .unwrap_or(Err(CheckpointError::Timeout(timeout)));
    #[cfg(unix)]
    if result.is_ok() {
        group.0 = None;
    }
    result
}

#[cfg(unix)]
struct KillGroupOnDrop(Option<i32>);

#[cfg(unix)]
impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const NO_LOG_PATH: &str = "/nonexistent/termination-log";

    fn valid_receipt() -> serde_json::Value {
        serde_json::json!({"version":1,"key":"developer/session/id.tar.gz",
            "sha256":"a".repeat(64),"repositories":2,"bytes":100})
    }

    /// The receipt bytes stay unchanged without an account-limit record, and
    /// the record is kept with or without a checkpoint.
    #[test]
    fn termination_record_keeps_the_receipt_and_adds_the_account_limit() {
        assert_eq!(termination_record(None, None, None).unwrap(), None);
        assert_eq!(
            termination_record(Some("p/1/k.tar.gz"), None, None)
                .unwrap()
                .unwrap(),
            r#"{"version":1,"checkpoint":"p/1/k.tar.gz"}"#
        );
        assert_eq!(
            termination_record(Some("p/1/k.tar.gz"), Some(1024), None)
                .unwrap()
                .unwrap(),
            r#"{"version":1,"checkpoint":"p/1/k.tar.gz","checkpoint_bytes":1024}"#
        );
        let limit = serde_json::json!({"limit": "usage_limit", "floor": 5});
        assert_eq!(
            termination_record(None, Some(1024), Some(&limit))
                .unwrap()
                .unwrap(),
            r#"{"version":1,"account_limit":{"floor":5,"limit":"usage_limit"}}"#
        );
        assert_eq!(
            termination_record(Some("p/1/k.tar.gz"), Some(1024), Some(&limit))
                .unwrap()
                .unwrap(),
            r#"{"version":1,"checkpoint":"p/1/k.tar.gz","checkpoint_bytes":1024,"account_limit":{"floor":5,"limit":"usage_limit"}}"#
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_receipt_is_rejected_before_the_helper_finishes() {
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 2049 /dev/zero; sleep 60"]);
        let started = std::time::Instant::now();
        let error = save_with_command(
            None,
            command,
            Duration::from_secs(10),
            Some(Path::new(NO_LOG_PATH)),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CheckpointError::ReceiptOversized));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn receipt_cannot_smuggle_raw_output_into_activity() {
        assert!(receipt(valid_receipt().to_string().as_bytes()).is_ok());
        // Unknown fields from a newer helper are accepted but never projected.
        let mut extra = valid_receipt();
        extra["raw_output"] = "synthetic secret".into();
        let projected = receipt(extra.to_string().as_bytes()).unwrap();
        assert_eq!(
            projected,
            serde_json::json!({"key":"developer/session/id.tar.gz",
                "sha256":"a".repeat(64),"repositories":2,"bytes":100})
        );
        for key in ["../another-developer", "", "/etc/passwd", "key with space"] {
            let mut invalid = valid_receipt();
            invalid["key"] = key.into();
            assert!(
                matches!(
                    receipt(invalid.to_string().as_bytes()),
                    Err(CheckpointError::ReceiptInvalid("invalid key"))
                ),
                "{key:?} must be rejected"
            );
        }
        let mut future = valid_receipt();
        future["version"] = 2.into();
        assert!(matches!(
            receipt(future.to_string().as_bytes()),
            Err(CheckpointError::ReceiptInvalid("unsupported version"))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_failures_record_their_reason_and_never_a_saved_checkpoint() {
        let cases = [
            (
                "exit 3",
                serde_json::json!({"reason":"exit_status","exit_code":3}),
            ),
            (
                "exit 11",
                serde_json::json!({"reason":"exit_status","exit_code":11,"step":"scanning for secrets"}),
            ),
            (
                "printf 'not a receipt'",
                serde_json::json!({"reason":"receipt_invalid"}),
            ),
            ("sleep 60 & wait", serde_json::json!({"reason":"timeout"})),
        ];
        for (script, details) in cases {
            let observer = ObserverHandle::in_process();
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            assert!(save_with_command(
                Some(&observer),
                command,
                Duration::from_millis(100),
                Some(Path::new(NO_LOG_PATH))
            )
            .await
            .is_err());
            let events = observer.snapshot();
            assert_eq!(
                events
                    .iter()
                    .map(|event| event.kind.as_str())
                    .collect::<Vec<_>>(),
                ["checkpoint_started", "checkpoint_failed"]
            );
            assert_eq!(events[1].payload, details, "{script}");
        }
        let observer = ObserverHandle::in_process();
        let command = Command::new("/nonexistent/checkpoint-helper");
        assert!(matches!(
            save_with_command(
                Some(&observer),
                command,
                Duration::from_secs(1),
                Some(Path::new(NO_LOG_PATH))
            )
            .await,
            Err(CheckpointError::Spawn(_))
        ));
        let failed = observer.snapshot().last().unwrap().clone();
        assert_eq!(failed.kind, "checkpoint_failed");
        assert_eq!(failed.payload, serde_json::json!({"reason":"spawn"}));
    }

    /// The helper is already reaped when its exit status is known, so the
    /// group kill must use the PID captured at spawn to reach descendants.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_helper_descendants_are_killed_after_the_helper_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "sleep 60 >/dev/null 2>&1 & echo $! > \"$1\"; exit 1",
            "checkpoint-test",
            pid_file.to_str().unwrap(),
        ]);
        assert!(matches!(
            save_with_command(
                None,
                command,
                Duration::from_secs(5),
                Some(Path::new(NO_LOG_PATH))
            )
            .await,
            Err(CheckpointError::ExitStatus(_))
        ));
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = nix::unistd::Pid::from_raw(pid);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // The orphan is reaped by init (or a subreaper) once killed.
        while nix::sys::signal::kill(pid, None).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "helper descendant survived a failed checkpoint"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_success_emits_verified_receipt_after_exit() {
        let counters = std::sync::Arc::new(crate::observer::PodEventCounters::new());
        let observer = ObserverHandle::with_counters(std::sync::Arc::clone(&counters), false);
        let valid = serde_json::json!({"version":1,"key":"developer/session/id.tar.gz",
            "sha256":"a".repeat(64),"repositories":2,"bytes":100})
        .to_string();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s' \"$1\"", "checkpoint-test", &valid]);
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("termination-log");
        std::fs::write(&log, "stale").unwrap();
        save_with_command(Some(&observer), command, Duration::from_secs(1), Some(&log))
            .await
            .unwrap();
        let events = observer.snapshot();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "checkpoint_started");
        assert_eq!(events[1].kind, "checkpoint_saved");
        assert_eq!(events[1].payload["key"], "developer/session/id.tar.gz");
        assert_eq!(counters.last_checkpoint_bytes(), Some(100));
        // Exact bytes: the reaper's `CheckpointReceipt` tests parse this literal.
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            r#"{"version":1,"checkpoint":"developer/session/id.tar.gz","checkpoint_bytes":100}"#
        );
    }

    /// A mounted log that cannot be written is reported, not swallowed; the
    /// checkpoint itself still counts as saved.
    #[cfg(unix)]
    #[tokio::test]
    async fn unwritable_receipt_is_reported_without_failing_the_checkpoint() {
        let observer = ObserverHandle::in_process();
        let valid = serde_json::json!({"version":1,"key":"developer/session/id.tar.gz",
            "sha256":"a".repeat(64),"repositories":2,"bytes":100})
        .to_string();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s' \"$1\"", "checkpoint-test", &valid]);
        // A directory exists but cannot be opened for writing.
        let dir = tempfile::tempdir().unwrap();
        save_with_command(
            Some(&observer),
            command,
            Duration::from_secs(1),
            Some(dir.path()),
        )
        .await
        .unwrap();
        let kinds: Vec<_> = observer
            .snapshot()
            .into_iter()
            .map(|event| event.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                "checkpoint_started",
                "checkpoint_receipt_failed",
                "checkpoint_saved"
            ]
        );
    }

    /// Local runs have no kubelet-mounted file; the receipt must never create
    /// one, and a failed checkpoint must never write one.
    #[cfg(unix)]
    #[tokio::test]
    async fn receipt_is_never_created_and_never_written_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("termination-log");
        let valid = serde_json::json!({"version":1,"key":"developer/session/id.tar.gz",
            "sha256":"a".repeat(64),"repositories":2,"bytes":100})
        .to_string();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s' \"$1\"", "checkpoint-test", &valid]);
        save_with_command(None, command, Duration::from_secs(1), Some(&absent))
            .await
            .unwrap();
        assert!(!absent.exists());
        let present = dir.path().join("present");
        std::fs::write(&present, "").unwrap();
        let mut failing = Command::new("sh");
        failing.args(["-c", "exit 1"]);
        assert!(
            save_with_command(None, failing, Duration::from_secs(1), Some(&present))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&present).unwrap(), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_final_save_invalidates_an_earlier_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("termination-log");
        std::fs::write(&log, r#"{"version":1,"checkpoint":"dev/g/old.tar.gz"}"#).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "exit 1"]);
        assert!(
            save_with_command(None, command, Duration::from_secs(1), Some(&log))
                .await
                .is_err()
        );
        assert!(std::fs::read_to_string(&log).unwrap().is_empty());
    }

    /// A failed final save quarantines the workspace and still fails the
    /// stop; a successful one never runs the quarantine. The quarantine
    /// writes no termination receipt (the reaper lists its prefix instead).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_final_save_quarantines_the_workspace() {
        let quarantined = serde_json::json!({"version":1,
            "key":"dev/g/quarantine/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz",
            "sha256":"b".repeat(64),"repositories":1,"bytes":100});
        let receipt = valid_receipt().to_string();
        let quarantine_receipt = quarantined.to_string();
        let cases = [
            (
                format!("printf '%s' '{receipt}'"),
                "touch \"$1\"; exit 0".to_string(),
                true,
                vec!["checkpoint_started", "checkpoint_saved"],
                serde_json::Value::Null,
            ),
            (
                "exit 11".to_string(),
                format!("touch \"$1\"; printf '%s' '{quarantine_receipt}'"),
                false,
                vec![
                    "checkpoint_started",
                    "checkpoint_failed",
                    "checkpoint_quarantined",
                ],
                // Only the validated receipt fields reach activity.
                serde_json::json!({
                    "key":"dev/g/quarantine/6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz",
                    "sha256":"b".repeat(64),"repositories":1,"bytes":100}),
            ),
            (
                "exit 11".to_string(),
                "touch \"$1\"; exit 13".to_string(),
                false,
                vec![
                    "checkpoint_started",
                    "checkpoint_failed",
                    "checkpoint_quarantine_failed",
                ],
                serde_json::json!({"reason":"exit_status","exit_code":13,
                    "step":"uploading the checkpoint"}),
            ),
        ];
        for (save_script, quarantine_script, saved, kinds, last) in cases {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("termination-log");
            std::fs::write(&log, "").unwrap();
            let ran = dir.path().join("quarantine-ran");
            let observer = ObserverHandle::in_process();
            let mut save = Command::new("sh");
            save.args(["-c", &save_script]);
            let mut quarantine = Command::new("sh");
            quarantine.args([
                "-c",
                &quarantine_script,
                "checkpoint-test",
                ran.to_str().unwrap(),
            ]);
            let deadline = tokio::time::Instant::now() + STOP_BUDGET;
            let result = final_save(Some(&observer), save, quarantine, Some(&log), deadline).await;
            assert_eq!(result.is_ok(), saved, "{save_script}");
            assert_eq!(
                ran.exists(),
                !saved,
                "quarantine runs only after a failed save"
            );
            let events = observer.snapshot();
            assert_eq!(
                events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
                kinds
            );
            if !saved {
                assert_eq!(events.last().unwrap().payload, last);
                assert!(std::fs::read_to_string(&log).unwrap().is_empty());
            }
        }
        // With the stop deadline (nearly) spent, the quarantine is skipped
        // and reported rather than cut off by the kubelet's SIGKILL.
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("quarantine-ran");
        let observer = ObserverHandle::in_process();
        let mut save = Command::new("sh");
        save.args(["-c", "exit 11"]);
        let mut quarantine = Command::new("sh");
        quarantine.args([
            "-c",
            "touch \"$1\"",
            "checkpoint-test",
            ran.to_str().unwrap(),
        ]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(
            final_save(Some(&observer), save, quarantine, None, deadline)
                .await
                .is_err()
        );
        assert!(!ran.exists());
        let last = observer.snapshot().last().unwrap().clone();
        assert_eq!(last.kind, "checkpoint_quarantine_failed");
        assert_eq!(last.payload, serde_json::json!({"reason":"deadline"}));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_save_emits_a_checkpoint_without_a_termination_receipt() {
        let observer = ObserverHandle::in_process();
        let valid = serde_json::json!({"version":1,"key":"dev/g/turn.tar.gz",
            "sha256":"a".repeat(64),"repositories":1,"bytes":100})
        .to_string();
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s' \"$1\"", "checkpoint-test", &valid]);
        save_with_command(Some(&observer), command, Duration::from_secs(1), None)
            .await
            .unwrap();
        let events = observer.snapshot();
        assert_eq!(events[0].kind, "checkpoint_started");
        let saved = &events[1];
        assert_eq!(saved.kind, "checkpoint_saved");
        assert_eq!(saved.payload["key"], "dev/g/turn.tar.gz");
    }

    fn counting(
        interval: Duration,
        hold: Duration,
    ) -> (
        TurnCheckpoints,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = started.clone();
        let checkpoints = TurnCheckpoints::with_start(
            interval,
            Box::new(move || {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(tokio::time::sleep(hold))
            }),
        );
        (checkpoints, started)
    }

    async fn settle_tasks() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn turn_checkpoints_are_single_flight_and_rate_limited() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut checkpoints, started) =
            counting(Duration::from_secs(600), Duration::from_secs(30));
        checkpoints.after_turn(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 1);
        // Within the interval: no new save.
        checkpoints.after_turn(Busy::default());
        assert_eq!(started.load(SeqCst), 1);
        // Past the interval but a save still running: no second save.
        let (mut slow, slow_started) = counting(Duration::from_secs(10), Duration::from_secs(60));
        slow.after_turn(Busy::default());
        settle_tasks().await;
        tokio::time::advance(Duration::from_secs(20)).await;
        slow.after_turn(Busy::default());
        assert_eq!(slow_started.load(SeqCst), 1);
        // Finished and past the interval: the next turn saves again.
        tokio::time::advance(Duration::from_secs(600)).await;
        settle_tasks().await;
        checkpoints.after_turn(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 2);
    }

    /// A save never starts while a turn is in flight, a prompt task is
    /// unjoined, or work is queued; the next idle point saves.
    #[tokio::test(start_paused = true)]
    async fn turn_checkpoints_start_only_when_the_pool_is_idle() {
        use std::sync::atomic::Ordering::SeqCst;
        for bits in 1..8u8 {
            let busy = Busy {
                turn_in_flight: bits & 1 != 0,
                prompt_tasks: bits & 2 != 0,
                work_queued: bits & 4 != 0,
            };
            let (mut checkpoints, started) =
                counting(Duration::from_secs(600), Duration::from_secs(1));
            checkpoints.after_turn(busy);
            settle_tasks().await;
            assert_eq!(started.load(SeqCst), 0, "{busy:?}");
            checkpoints.after_turn(Busy::default());
            settle_tasks().await;
            assert_eq!(started.load(SeqCst), 1, "{busy:?}");
        }
    }

    /// A completed turn whose save could not start saves at the next idle
    /// point without waiting for another turn, once the interval allows it.
    #[tokio::test(start_paused = true)]
    async fn a_deferred_turn_checkpoint_saves_at_the_next_idle_point() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut checkpoints, started) = counting(Duration::from_secs(600), Duration::from_secs(1));
        // The turn's own prompt task is still unjoined when its result arrives.
        checkpoints.after_turn(Busy {
            prompt_tasks: true,
            ..Busy::default()
        });
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 0);
        assert!(checkpoints.is_pending());
        checkpoints.at_idle(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 1);
        assert!(!checkpoints.is_pending());
        // Nothing pending: an idle point does not save.
        tokio::time::advance(Duration::from_secs(601)).await;
        checkpoints.at_idle(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 1);
        // A turn inside the interval stays pending until the interval ends.
        checkpoints.after_turn(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 2);
        checkpoints.after_turn(Busy::default());
        checkpoints.at_idle(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 2);
        assert!(checkpoints.is_pending());
        tokio::time::advance(Duration::from_secs(600)).await;
        settle_tasks().await;
        checkpoints.at_idle(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_interval_disables_turn_checkpoints() {
        let (mut checkpoints, started) = counting(Duration::ZERO, Duration::ZERO);
        checkpoints.after_turn(Busy::default());
        checkpoints.at_idle(Busy::default());
        settle_tasks().await;
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!checkpoints.is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn settle_waits_for_a_running_save_then_cancels_past_the_bound() {
        let (mut quick, _) = counting(Duration::from_secs(600), Duration::from_secs(5));
        quick.after_turn(Busy::default());
        settle_tasks().await;
        let before = tokio::time::Instant::now();
        quick.settle(before + Duration::from_secs(60)).await;
        assert_eq!(before.elapsed(), Duration::from_secs(5));
        let (mut stuck, _) = counting(Duration::from_secs(600), Duration::from_secs(3600));
        stuck.after_turn(Busy::default());
        settle_tasks().await;
        let before = tokio::time::Instant::now();
        stuck.settle(before + Duration::from_secs(60)).await;
        assert_eq!(before.elapsed(), Duration::from_secs(60));
        assert!(stuck.running.is_none());
    }

    /// A background save cancelled by the stop path reports its outcome.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_turn_save_reports_checkpoint_failed() {
        let observer = ObserverHandle::in_process();
        let saving = observer.clone();
        let mut checkpoints = TurnCheckpoints::with_start(
            Duration::from_secs(600),
            Box::new(move || {
                let observer = saving.clone();
                Box::pin(async move {
                    let mut command = Command::new("sh");
                    command.args(["-c", "sleep 300"]);
                    let _ =
                        save_with_command(Some(&observer), command, Duration::from_secs(600), None)
                            .await;
                })
            }),
        );
        checkpoints.after_turn(Busy::default());
        while observer.snapshot().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        checkpoints
            .settle(tokio::time::Instant::now() + Duration::from_millis(50))
            .await;
        let events = observer.snapshot();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["checkpoint_started", "checkpoint_failed"]);
        assert_eq!(
            events[1].payload,
            serde_json::json!({"reason": "cancelled"})
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_save_kills_its_helper_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("sleep 300 & echo $! > {}; wait", pid_file.display()),
        ]);
        command
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped());
        command.process_group(0);
        let save = tokio::spawn(run_checkpoint(command, Duration::from_secs(600)));
        let child_pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    break pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        save.abort();
        let _ = save.await;
        let pid = nix::unistd::Pid::from_raw(child_pid);
        let mut gone = false;
        for _ in 0..100 {
            if nix::sys::signal::kill(pid, None).is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "background helper survived cancellation");
    }
}
