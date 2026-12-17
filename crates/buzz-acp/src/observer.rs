//! In-process observer bus for ACP session activity.
//!
//! This is intentionally process-local infrastructure: it lets the harness
//! collect raw ACP JSON-RPC activity and publish owner-scoped encrypted relay
//! frames without exposing a local HTTP port.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

use buzz_core::agent_turn_metric::PodTelemetrySnapshot;
use serde::Serialize;
use tokio::sync::broadcast;

const OBSERVER_BUFFER_CAP: usize = 1_000;

/// Lightweight lock-free per-pod counters for event throughput, uptime, and
/// latest checkpoint size.
#[derive(Debug)]
pub struct PodEventCounters {
    observer_frames_sent: AtomicU64,
    observer_frames_dropped: AtomicU64,
    turn_metrics_published: AtomicU64,
    job_events_published: AtomicU64,
    relay_events_total: AtomicU64,
    last_checkpoint_bytes: AtomicU64,
    has_checkpoint_bytes: AtomicBool,
    started_at: Instant,
}

impl Default for PodEventCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl PodEventCounters {
    /// Create a fresh set of counters anchored at the current instant.
    pub fn new() -> Self {
        Self {
            observer_frames_sent: AtomicU64::new(0),
            observer_frames_dropped: AtomicU64::new(0),
            turn_metrics_published: AtomicU64::new(0),
            job_events_published: AtomicU64::new(0),
            relay_events_total: AtomicU64::new(0),
            last_checkpoint_bytes: AtomicU64::new(0),
            has_checkpoint_bytes: AtomicBool::new(false),
            started_at: Instant::now(),
        }
    }

    /// Count an observer telemetry frame (`kind:24200`) sent over the relay.
    pub fn record_observer_frame_sent(&self) {
        self.observer_frames_sent.fetch_add(1, Ordering::Relaxed);
        self.relay_events_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Count an observer telemetry frame dropped due to rate-limit queue overflow.
    pub fn record_observer_frame_dropped(&self) {
        self.observer_frames_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a durable turn metric event (`kind:44200`) published.
    ///
    /// Note: the underlying HTTP `submit_event` call counts `relay_events_total`,
    /// so this method increments `turn_metrics_published` without double-counting.
    pub fn record_turn_metric_published(&self) {
        self.turn_metrics_published.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a scoped job event (`kind:24211`) published over the relay.
    pub fn record_job_event_published(&self) {
        self.job_events_published.fetch_add(1, Ordering::Relaxed);
        self.relay_events_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Count any other relay event submitted over WS or HTTP.
    pub fn record_relay_event(&self) {
        self.relay_events_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record the byte size of the latest saved or quarantined workspace checkpoint.
    pub fn record_checkpoint_bytes(&self, bytes: u64) {
        self.last_checkpoint_bytes.store(bytes, Ordering::Relaxed);
        self.has_checkpoint_bytes.store(true, Ordering::Release);
    }

    pub fn observer_frames_sent(&self) -> u64 {
        self.observer_frames_sent.load(Ordering::Relaxed)
    }

    pub fn observer_frames_dropped(&self) -> u64 {
        self.observer_frames_dropped.load(Ordering::Relaxed)
    }

    pub fn turn_metrics_published(&self) -> u64 {
        self.turn_metrics_published.load(Ordering::Relaxed)
    }

    pub fn job_events_published(&self) -> u64 {
        self.job_events_published.load(Ordering::Relaxed)
    }

    pub fn relay_events_total(&self) -> u64 {
        self.relay_events_total.load(Ordering::Relaxed)
    }

    pub fn last_checkpoint_bytes(&self) -> Option<u64> {
        if self.has_checkpoint_bytes.load(Ordering::Acquire) {
            Some(self.last_checkpoint_bytes.load(Ordering::Relaxed))
        } else {
            None
        }
    }

    /// Elapsed whole seconds since this counter instance was initialized.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Capture a serializable point-in-time snapshot for `kind:44200` and
    /// `buzz_acp::activity` JSONL emission.
    pub fn snapshot(&self) -> PodTelemetrySnapshot {
        PodTelemetrySnapshot {
            events_emitted: self.relay_events_total(),
            observer_frames_sent: self.observer_frames_sent(),
            observer_frames_dropped: self.observer_frames_dropped(),
            turn_metrics_published: self.turn_metrics_published(),
            job_events_published: self.job_events_published(),
            uptime_secs: self.uptime_secs(),
            checkpoint_bytes: self.last_checkpoint_bytes(),
        }
    }
}

/// Process-wide pod event counters shared across relay, checkpoint, job-event,
/// turn-metric, and activity-log paths inside one `buzz-acp` pod.
pub fn pod_event_counters() -> &'static PodEventCounters {
    static COUNTERS: OnceLock<PodEventCounters> = OnceLock::new();
    COUNTERS.get_or_init(PodEventCounters::new)
}

/// Best-effort metadata attached to observer events.
#[derive(Clone, Debug, Default)]
pub struct ObserverContext {
    /// Buzz channel UUID for the current turn, when channel-scoped.
    pub channel_id: Option<String>,
    /// ACP session ID associated with the current turn, once known.
    pub session_id: Option<String>,
    /// Local UUID for one prompt turn.
    pub turn_id: Option<String>,
    /// RFC3339 timestamp at which the current turn began, when known.
    pub started_at: Option<String>,
}

/// Handle used by the harness to publish local observer events.
#[derive(Clone)]
pub struct ObserverHandle {
    inner: Arc<ObserverInner>,
}

struct ObserverInner {
    tx: broadcast::Sender<ObserverEvent>,
    buffer: Mutex<VecDeque<ObserverEvent>>,
    seq: AtomicU64,
    counters: Option<Arc<PodEventCounters>>,
    activity: Option<Mutex<crate::activity::ActivityRecorder>>,
}

fn new_observer_handle(activity: bool, counters: Option<Arc<PodEventCounters>>) -> ObserverHandle {
    let (tx, _) = broadcast::channel(OBSERVER_BUFFER_CAP);
    let recorder = activity.then(|| {
        let rec = match &counters {
            Some(c) => crate::activity::ActivityRecorder::with_counters(Arc::clone(c)),
            None => crate::activity::ActivityRecorder::with_process_counters(),
        };
        Mutex::new(rec)
    });
    ObserverHandle {
        inner: Arc::new(ObserverInner {
            tx,
            buffer: Mutex::new(VecDeque::with_capacity(OBSERVER_BUFFER_CAP)),
            seq: AtomicU64::new(1),
            counters,
            activity: recorder,
        }),
    }
}

/// Event delivered through the in-process observer bus.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserverEvent {
    /// Monotonic process-local sequence number.
    pub seq: u64,
    /// RFC3339 UTC timestamp.
    pub timestamp: String,
    /// Observer event kind, for example `acp_read` or `turn_started`.
    pub kind: String,
    /// Pool slot index for the agent process that emitted the event.
    pub agent_index: Option<usize>,
    /// Buzz channel UUID for channel-scoped events.
    pub channel_id: Option<String>,
    /// ACP session ID when known.
    pub session_id: Option<String>,
    /// Local UUID for one prompt turn.
    pub turn_id: Option<String>,
    /// RFC3339 timestamp at which the current turn began, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Raw or semantic event payload.
    pub payload: serde_json::Value,
}

impl ObserverHandle {
    /// Create an in-process observer feed.
    pub fn in_process() -> Self {
        new_observer_handle(false, None)
    }

    /// Create an observer feed with bounded JSONL activity through tracing.
    pub(crate) fn with_activity_log() -> Self {
        new_observer_handle(true, None)
    }

    /// Create an in-process observer feed backed by explicit counters (for tests).
    #[cfg(test)]
    pub(crate) fn with_counters(counters: Arc<PodEventCounters>, activity: bool) -> Self {
        new_observer_handle(activity, Some(counters))
    }

    /// Pod telemetry counters associated with this observer handle.
    pub fn pod_counters(&self) -> &PodEventCounters {
        match self.inner.counters.as_deref() {
            Some(c) => c,
            None => pod_event_counters(),
        }
    }

    /// Subscribe to live observer events.
    pub fn subscribe(&self) -> broadcast::Receiver<ObserverEvent> {
        self.inner.tx.subscribe()
    }

    /// Return the current replay buffer.
    pub fn snapshot(&self) -> Vec<ObserverEvent> {
        match self.inner.buffer.lock() {
            Ok(buffer) => buffer.iter().cloned().collect(),
            Err(error) => {
                tracing::warn!(target: "observer", "observer replay buffer lock poisoned: {error}");
                Vec::new()
            }
        }
    }

    /// Emit a local observer event.
    pub fn emit(
        &self,
        kind: impl Into<String>,
        agent_index: Option<usize>,
        context: &ObserverContext,
        mut payload: serde_json::Value,
    ) {
        // A Claude account runner's tools can print its OAuth token; the
        // observer feed never carries one.
        crate::transcript::redact_oauth_value(&mut payload);
        let event = ObserverEvent {
            seq: self.inner.seq.fetch_add(1, Ordering::Relaxed),
            timestamp: chrono::Utc::now().to_rfc3339(),
            kind: kind.into(),
            agent_index,
            channel_id: context.channel_id.clone(),
            session_id: context.session_id.clone(),
            turn_id: context.turn_id.clone(),
            started_at: context.started_at.clone(),
            payload,
        };

        // Release the recorder before logging so stderr never blocks other emitters.
        let record = self.inner.activity.as_ref().and_then(|activity| {
            match activity.lock() {
                Ok(recorder) => recorder,
                Err(poisoned) => poisoned.into_inner(),
            }
            .record(&event)
        });
        if let Some(record) = record {
            tracing::info!(target: "buzz_acp::activity", schema = "buzz.activity.v1", record = %record);
        }

        match self.inner.buffer.lock() {
            Ok(mut buffer) => {
                if buffer.len() >= OBSERVER_BUFFER_CAP {
                    buffer.pop_front();
                }
                buffer.push_back(event.clone());
            }
            Err(error) => {
                tracing::warn!(target: "observer", "observer replay buffer lock poisoned: {error}");
            }
        }

        let _ = self.inner.tx.send(event);
    }
}

/// Build observer context values from optional channel/session/turn IDs.
pub fn context_for(
    channel_id: Option<uuid::Uuid>,
    session_id: Option<String>,
    turn_id: Option<String>,
) -> ObserverContext {
    ObserverContext {
        channel_id: channel_id.map(|id| id.to_string()),
        session_id,
        turn_id,
        started_at: None,
    }
}

/// Attach the authoritative start timestamp to every observer frame for a turn.
pub fn context_for_turn(
    channel_id: Option<uuid::Uuid>,
    session_id: Option<String>,
    turn_id: String,
    started_at: String,
) -> ObserverContext {
    ObserverContext {
        channel_id: channel_id.map(|id| id.to_string()),
        session_id,
        turn_id: Some(turn_id),
        started_at: Some(started_at),
    }
}

#[cfg(test)]
mod oauth_redaction_tests {
    use super::*;

    /// Review S1: the observer feed never carries a Claude OAuth token.
    /// Mutation: drop the redaction in `emit` → the token reaches the feed.
    #[test]
    fn emitted_payloads_redact_claude_oauth_tokens() {
        let observer = ObserverHandle::in_process();
        let mut feed = observer.subscribe();
        observer.emit(
            "tool_output",
            Some(0),
            &context_for(None, None, None),
            serde_json::json!({"text": "sk-ant-ort01-Secret_Refresh-123"}),
        );
        let event = feed.try_recv().unwrap();
        assert_eq!(event.payload["text"], "[redacted-claude-token]");
        assert!(observer.snapshot()[0]
            .payload
            .to_string()
            .find("sk-ant")
            .is_none());
    }

    #[test]
    fn pod_event_counters_track_throughput_uptime_and_checkpoint_bytes() {
        let counters = PodEventCounters::new();
        assert_eq!(counters.last_checkpoint_bytes(), None);
        assert_eq!(counters.observer_frames_sent(), 0);
        assert_eq!(counters.observer_frames_dropped(), 0);
        assert_eq!(counters.turn_metrics_published(), 0);
        assert_eq!(counters.job_events_published(), 0);
        assert_eq!(counters.relay_events_total(), 0);

        counters.record_observer_frame_sent();
        counters.record_observer_frame_sent();
        counters.record_observer_frame_dropped();
        counters.record_relay_event();
        counters.record_turn_metric_published();
        counters.record_job_event_published();
        counters.record_checkpoint_bytes(204_800);

        let snap = counters.snapshot();
        assert_eq!(snap.observer_frames_sent, 2);
        assert_eq!(snap.observer_frames_dropped, 1);
        assert_eq!(snap.turn_metrics_published, 1);
        assert_eq!(snap.job_events_published, 1);
        // 2 observer frames + 1 relay event + 1 job event = 4 total relay events.
        assert_eq!(snap.events_emitted, 4);
        assert_eq!(snap.checkpoint_bytes, Some(204_800));
        assert!(snap.uptime_secs <= 5);
    }
}
