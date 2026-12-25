//! Usage reports for the availability cache (`docs/work-account-routing.md`
//! §Availability cache).
//!
//! A [`Source`] reports an account's capacity as a fixed-shape [`Report`]:
//! account, provider, status and reset. The manager applies reports to the
//! owner's marks ([`crate::marks::record`]), which selection already reads,
//! so an account a report shows exhausted is skipped before any thread fails
//! on it. Selection reads only the cache and never waits for a source.
//!
//! A source never receives a credential: a [`Target`] names only the account
//! and its provider. The login stays where it is (for Claude, on the
//! account's volume, read only by its runner). The planned source is a
//! per-account login runner that reads usage beside its login and answers
//! the manager. Until a source is installed ([`crate::manager::Manager::with_usage_source`]),
//! no refresh runs.
use std::{sync::Arc, time::Duration};

use futures_util::future::{join_all, BoxFuture};
use nostr::PublicKey;
use tokio_util::sync::CancellationToken;

use crate::manager::Manager;
use crate::work_accounts::Store;

/// How long one report may take. A later one is unknown.
pub(crate) const REPORT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time between refreshes, before jitter.
const REFRESH: Duration = Duration::from_secs(5 * 60);
/// Up to this much is added to each wait, so managers and owners spread.
const JITTER_SECS: u64 = 60;

/// One account a source is asked about. It carries no credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) account: String,
    pub(crate) provider: String,
}

/// What a report says about capacity.
// `Available` and `Exhausted` are constructed by pluggable `Source`
// implementations (for example the Codex `wham/usage` broker source) and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Reported {
    /// Capacity for every limit the account can hit, credits included. A
    /// source that cannot confirm all of them reports [`Reported::Unknown`].
    Available,
    /// `usage_limit` or `out_of_credits`.
    Exhausted { limit: crate::marks::LimitKind },
    /// The account's brokered credentials were rejected or interrupted; the
    /// owner must sign in again.
    NeedsSignIn,
    /// No usable answer. Never treated as exhausted.
    Unknown,
}

impl Reported {
    fn name(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Exhausted { .. } => "exhausted",
            Self::NeedsSignIn => "needs_signin",
            Self::Unknown => "unknown",
        }
    }
}

/// One account's usage report. No field holds a token or a provider body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) account: String,
    pub(crate) provider: String,
    pub(crate) status: Reported,
    /// The provider's reset, in Unix seconds, if it reported one.
    pub(crate) resets_at: Option<u64>,
}

impl Report {
    fn unknown(target: &Target) -> Self {
        Self {
            account: target.account.clone(),
            provider: target.provider.clone(),
            status: Reported::Unknown,
            resets_at: None,
        }
    }
}

/// Where usage reports come from. An implementation maps every failure,
/// refusal or unreadable answer to `None`; it never logs or returns a token
/// or a provider response.
pub(crate) trait Source: Send + Sync {
    fn report<'a>(&'a self, owner: PublicKey, target: &'a Target) -> BoxFuture<'a, Option<Report>>;
}

/// Ask `source` about every target at once, each bounded by `timeout`. A
/// missing or late report, or one about another account or provider, is
/// unknown.
pub(crate) async fn probe(
    source: &dyn Source,
    owner: PublicKey,
    targets: &[Target],
    timeout: Duration,
) -> Vec<Report> {
    join_all(targets.iter().map(|target| async move {
        match tokio::time::timeout(timeout, source.report(owner, target)).await {
            Ok(Some(report))
                if report.account == target.account && report.provider == target.provider =>
            {
                report
            }
            _ => Report::unknown(target),
        }
    }))
    .await
}

/// Read reports for `targets` and record them for every worker of `owner`.
/// The reports count as read when the refresh started, so a thread that
/// fails meanwhile is not cleared by an older report.
pub(crate) async fn refresh(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    source: &dyn Source,
    targets: &[Target],
    timeout: Duration,
) -> Result<Vec<Report>, ()> {
    let read_at = nostr::Timestamp::now().as_secs();
    let reports = probe(source, owner, targets, timeout).await;
    crate::marks::record(client, namespace, owner, &reports, read_at).await?;
    for report in &reports {
        // Account, provider, status and reset only.
        tracing::debug!(
            account = %report.account,
            provider = %report.provider,
            status = report.status.name(),
            resets_at = ?report.resets_at,
            "work account usage report"
        );
    }
    Ok(reports)
}

/// The accounts of `store` a refresh asks about: every ready one.
pub(crate) fn targets(store: &Store) -> Vec<Target> {
    store
        .accounts
        .iter()
        .filter(|account| account.status == buzz_session_control::work_accounts::Status::Ready)
        .map(|account| Target {
            account: account.id.clone(),
            provider: account.provider.clone(),
        })
        .collect()
}

/// Refresh every owner's accounts every 5 minutes, with jitter, while a
/// source is installed and routing is on. One owner's failure only skips it.
pub(crate) async fn run(manager: Arc<Manager>, stop: CancellationToken) {
    let Some(source) = manager.usage_source() else {
        return;
    };
    if !manager.routing().enabled {
        return;
    }
    loop {
        for (owner, developer) in manager.config().owned_developers_slice() {
            let owner = *owner;
            if stop.is_cancelled() {
                return;
            }
            let client = manager.cluster();
            let namespace = developer.namespace.as_str();
            let Ok(store) = Store::load(client.clone(), namespace, owner).await else {
                tracing::warn!(developer = %developer.id, "usage refresh could not read the account store");
                continue;
            };
            let targets = targets(&store);
            if targets.is_empty() {
                continue;
            }
            let refreshed = refresh(
                &client,
                namespace,
                owner,
                source.as_ref(),
                &targets,
                REPORT_TIMEOUT,
            )
            .await;
            if refreshed.is_err() {
                tracing::warn!(developer = %developer.id, "usage refresh could not write the availability cache");
            }
        }
        let mut jitter = [0u8; 8];
        let jitter = match getrandom::fill(&mut jitter) {
            Ok(()) => u64::from_le_bytes(jitter) % JITTER_SECS,
            Err(_) => 0,
        };
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(REFRESH + Duration::from_secs(jitter)) => {}
        }
    }
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod tests;
