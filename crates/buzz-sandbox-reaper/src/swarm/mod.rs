//! Always-on routing-layer Swarm Coordinator (`docs/swarm-routing.md`).
//!
//! Fans out duplicate persona Sandboxes across isolated worker threads in a
//! developer's namespace, supports dynamic `AddWorkers` and multiple concurrent
//! swarms per parent thread/PA conversation, backfills on `work_account_busy`
//! or quota contention, and posts an idempotent fan-in summary back to the
//! parent thread when workers finish.

pub(crate) mod coder;
pub(crate) mod handler;
pub(crate) mod scheduler;
pub(crate) mod store;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use buzz_session_control::swarm::{
    DEFAULT_INACTIVITY_SECS, DEFAULT_MAX_CONCURRENCY, MAX_CONCURRENCY_HARD_CAP,
    MAX_INACTIVITY_SECS, MAX_WORKERS_HARD_CAP, MIN_INACTIVITY_SECS,
};
use serde::Deserialize;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::manager::Manager;

/// Safety limits for routing-layer swarms. All fields have safe built-in
/// defaults so swarms work immediately without any ConfigMap change.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SwarmLimits {
    /// Maximum total workers inside one swarm (across `Create` and `AddWorkers`).
    pub max_workers_per_swarm: usize,
    /// Maximum active (non-terminal) swarms per developer namespace.
    pub max_active_swarms_per_owner: usize,
    /// Maximum concurrent Sandbox launches across a single swarm.
    pub max_concurrency: u8,
    /// Maximum concurrent Sandbox launches in flight across all swarms in this
    /// manager process.
    pub global_launch_permits: usize,
    /// Default inactivity exit timeout for swarm workers, in seconds.
    pub default_worker_inactivity_secs: u64,
}

impl Default for SwarmLimits {
    fn default() -> Self {
        Self {
            max_workers_per_swarm: MAX_WORKERS_HARD_CAP,
            max_active_swarms_per_owner: 64,
            max_concurrency: 12,
            global_launch_permits: 12,
            default_worker_inactivity_secs: DEFAULT_INACTIVITY_SECS,
        }
    }
}

impl SwarmLimits {
    /// Validate optional operator-configured overrides at manager startup.
    pub fn is_valid(&self) -> bool {
        (1..=MAX_WORKERS_HARD_CAP).contains(&self.max_workers_per_swarm)
            && (1..=256).contains(&self.max_active_swarms_per_owner)
            && (1..=MAX_CONCURRENCY_HARD_CAP).contains(&self.max_concurrency)
            && (1..=32).contains(&self.global_launch_permits)
            && (MIN_INACTIVITY_SECS..=MAX_INACTIVITY_SECS)
                .contains(&self.default_worker_inactivity_secs)
    }

    /// Resolve the effective per-swarm concurrency limit for a request.
    pub fn effective_concurrency(&self, requested: u8) -> usize {
        let base = if requested == 0 {
            DEFAULT_MAX_CONCURRENCY
        } else {
            requested
        };
        usize::from(base.min(self.max_concurrency).max(1))
    }

    /// Resolve the effective worker inactivity timeout, in seconds.
    pub fn effective_inactivity(&self, requested: Option<u64>) -> u64 {
        requested
            .unwrap_or(self.default_worker_inactivity_secs)
            .clamp(MIN_INACTIVITY_SECS, MAX_INACTIVITY_SECS)
    }
}

/// Shared wakeup handle owned by [`Manager`] so `Op::Swarm` mutations trigger
/// an immediate scheduler pass instead of waiting for the next 5s tick.
#[derive(Clone, Default)]
pub(crate) struct Coordinator {
    notify: Arc<Notify>,
}

impl Coordinator {
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
    }

    pub(crate) fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }
}

/// Run the background swarm scheduler & fan-in reconciler until `stop` fires.
pub(crate) async fn run(manager: Arc<Manager>, stop: CancellationToken) {
    scheduler::run(manager, stop).await;
}
