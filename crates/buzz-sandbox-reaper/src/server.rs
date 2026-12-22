//! The reaper's only listener: `/metrics`, `/healthz`, `/readyz`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use metrics_exporter_prometheus::PrometheusHandle;
use tokio::time::Instant;

/// Shortest probe window, whatever the pass interval. A loop starts a pass
/// at least every `max(interval, PASS_DEADLINE)`, which this window (at
/// least three intervals) always exceeds; see `reconcile::PASS_DEADLINE`.
pub const MIN_WINDOW: Duration = Duration::from_secs(120);

/// Per-namespace loop progress. Liveness tracks pass *starts*, so a slow
/// dependency (S3, the apiserver) fails only readiness; restarting the
/// process for it would only discard the reaper's memory.
pub struct Health {
    started: Instant,
    /// A loop that has not attempted a pass within this window is wedged.
    window: Duration,
    namespaces: HashMap<String, (AtomicU64, AtomicU64)>,
}

impl Health {
    /// `interval` is the pass interval; both probes allow three missed passes.
    pub fn new(namespaces: impl IntoIterator<Item = String>, interval: Duration) -> Self {
        Self {
            started: Instant::now(),
            window: (interval * 3).max(MIN_WINDOW),
            namespaces: namespaces
                .into_iter()
                .map(|ns| (ns, (AtomicU64::new(0), AtomicU64::new(0))))
                .collect(),
        }
    }

    /// Milliseconds since `started` shifted by +1 so `0` unambiguously means unset.
    fn now_stamp(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }

    /// Record that a pass started: the loop is alive.
    pub fn started(&self, namespace: &str) {
        if let Some((attempted, _)) = self.namespaces.get(namespace) {
            attempted.store(self.now_stamp(), Ordering::Release);
        }
    }

    /// Record one finished pass. Only [`Health::started`] proves liveness.
    pub fn record(&self, namespace: &str, ok: bool) {
        if !ok {
            return;
        }
        if let Some((_, succeeded)) = self.namespaces.get(namespace) {
            succeeded.store(self.now_stamp(), Ordering::Release);
        }
    }

    fn is_fresh(&self, stamp: u64, now_ms: u64) -> bool {
        if stamp == 0 {
            return false;
        }
        let at_ms = stamp - 1;
        Duration::from_millis(now_ms.saturating_sub(at_ms)) <= self.window
    }

    /// Every namespace loop is still running passes.
    pub fn live(&self) -> bool {
        let elapsed = self.started.elapsed();
        if elapsed <= self.window {
            return true;
        }
        let now_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        self.namespaces
            .values()
            .all(|(attempted, _)| self.is_fresh(attempted.load(Ordering::Acquire), now_ms))
    }

    /// Every namespace had a successful pass recently.
    pub fn ready(&self) -> bool {
        let now_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.namespaces
            .values()
            .all(|(_, succeeded)| self.is_fresh(succeeded.load(Ordering::Acquire), now_ms))
    }
}

#[derive(Clone)]
struct App {
    health: Arc<Health>,
    metrics: PrometheusHandle,
}

/// The router served on `--listen`.
pub fn router(health: Arc<Health>, metrics: PrometheusHandle) -> Router {
    Router::new()
        .route(
            "/metrics",
            get(|State(app): State<App>| async move { app.metrics.render() }),
        )
        .route(
            "/healthz",
            get(|State(app): State<App>| async move {
                if app.health.live() {
                    (StatusCode::OK, "ok")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "reconcile loop stalled")
                }
            }),
        )
        .route(
            "/readyz",
            get(|State(app): State<App>| async move {
                if app.health.ready() {
                    (StatusCode::OK, "ok")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "no recent successful pass")
                }
            }),
        )
        .with_state(App { health, metrics })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_needs_a_success_in_every_namespace() {
        let health = Health::new(["a".to_string(), "b".to_string()], Duration::from_secs(30));
        assert!(health.live(), "a fresh process is live within its window");
        assert!(!health.ready());
        health.record("a", true);
        assert!(!health.ready(), "namespace b has not succeeded");
        health.record("b", false);
        assert!(!health.ready());
        health.record("b", true);
        assert!(health.ready());
    }

    /// A pass stuck on S3 for longer than the window keeps the process live
    /// (it started recently) but not ready (nothing succeeded recently).
    #[tokio::test(start_paused = true)]
    async fn a_slow_dependency_fails_readiness_not_liveness() {
        let health = Health::new(["a".to_string()], Duration::from_secs(30));
        health.record("a", true);
        tokio::time::advance(MIN_WINDOW).await;
        health.started("a");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(health.live());
        assert!(!health.ready());
        // A loop that stops starting passes is not live.
        tokio::time::advance(MIN_WINDOW).await;
        assert!(!health.live());
    }

    #[tokio::test]
    async fn serves_metrics_and_probes() {
        use tower::ServiceExt;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let health = Arc::new(Health::new(["a".to_string()], Duration::from_secs(30)));
        let app = router(Arc::clone(&health), handle);
        let status = |path: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    axum::http::Request::get(path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };
        assert_eq!(status("/metrics").await, StatusCode::OK);
        assert_eq!(status("/healthz").await, StatusCode::OK);
        assert_eq!(status("/readyz").await, StatusCode::SERVICE_UNAVAILABLE);
        health.record("a", true);
        assert_eq!(status("/readyz").await, StatusCode::OK);
        assert_eq!(status("/other").await, StatusCode::NOT_FOUND);
    }

    #[tokio::test(start_paused = true)]
    async fn atomic_health_probes_handle_t0_updates_and_ignore_unknown_namespaces() {
        let health = Health::new(["a".to_string(), "b".to_string()], Duration::from_secs(30));
        // Updating at t=0ms must distinguish "recorded at 0ms" from "unset (0)".
        health.started("a");
        health.record("a", true);
        health.started("unknown");
        health.record("unknown", true);
        assert!(!health.ready(), "b still unset");
        health.started("b");
        health.record("b", true);
        assert!(health.ready());
        assert!(health.live());

        tokio::time::advance(MIN_WINDOW + Duration::from_millis(1)).await;
        assert!(!health.ready());
        assert!(!health.live());

        health.started("a");
        assert!(!health.live(), "b still stale");
        health.started("b");
        assert!(health.live());
        assert!(!health.ready());
    }
}
