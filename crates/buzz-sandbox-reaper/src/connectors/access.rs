//! Read-only discovery for a verified live parent. Do not create or follow a
//! thread pin. The question is what a new task for this persona could use.
use std::collections::BTreeSet;

use buzz_session_control::work_accounts::Pool;
use buzz_session_control::{ManagerError, RefusalCode};
use nostr::{PublicKey, Timestamp};
use serde_json::{json, Value};

use super::{App, Apps, ProbeError, State};
use crate::{
    auto_routing::{self, Effective},
    manager::{Developer, Manager},
    marks, work_accounts,
};

impl App {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::Slack => "Slack",
            Self::GoogleDrive => "Google Drive",
            Self::HubSpot => "HubSpot",
            Self::DocuSign => "DocuSign",
            Self::Grain => "Grain",
        }
    }
}

struct Snapshot {
    registration: String,
    pool: Pool,
    store: work_accounts::Store,
}

async fn snapshot(
    manager: &Manager,
    dev: &Developer,
    agent: PublicKey,
    relay: &str,
) -> Option<Snapshot> {
    let policy = manager.routing();
    if !policy.enabled
        || !policy.connectors.enabled(&dev.namespace)
        || manager.private_worker(agent).is_some()
    {
        return None;
    }
    let client = manager.cluster();
    let (secret, saved) =
        work_accounts::registration(&client, &dev.namespace, dev.owner, agent, relay)
            .await
            .ok()?;
    if !saved.routes.is_empty() {
        return None;
    }
    let Effective::Auto {
        mut pool, store, ..
    } = auto_routing::effective(&client, &dev.namespace, policy, &saved)
        .await
        .ok()?
    else {
        return None;
    };
    let marks = marks::load(&client, &dev.namespace, dev.owner).await.ok()?;
    let now = Timestamp::now().as_secs();
    for tier in &mut pool.tiers {
        tier.retain(|id| {
            store
                .get(id)
                .is_some_and(|account| account.provider == crate::routing::Provider::Codex.as_str())
                && marks.exhausted(id, now).is_none()
        });
    }
    Some(Snapshot {
        registration: secret.metadata.resource_version?,
        pool,
        store,
    })
}

async fn lookup(
    manager: &Manager,
    dev: &Developer,
    agent: PublicKey,
    relay: &str,
) -> Option<Value> {
    let inventory = manager.routing().connectors.inventory.as_ref()?;
    let deadline = tokio::time::Instant::now() + super::PROBE_BUDGET;
    let before = snapshot(manager, dev, agent, relay).await?;
    let mut routes = BTreeSet::<Apps>::new();
    let mut failure = None;
    for id in before.pool.tiers.iter().flatten() {
        let probe = inventory.list(&dev.namespace, before.store.get(id)?);
        match tokio::time::timeout_at(deadline, probe).await {
            Ok(Ok(apps)) => {
                routes.insert(
                    apps.into_iter()
                        .filter_map(|(app, state)| (state == State::Ready).then_some(app))
                        .collect(),
                );
            }
            Ok(Err(error)) => failure = Some(error),
            Err(_) => {
                failure = Some(ProbeError::Timeout);
                break;
            }
        }
    }
    // The owner could have switched this persona off, changed the pool or
    // reconnected while Codex was refreshing installed tools.
    let after = snapshot(manager, dev, agent, relay).await?;
    if before.registration != after.registration
        || before.store.revision != after.store.revision
        || before.pool != after.pool
    {
        return None;
    }
    let status = match (failure, routes.is_empty()) {
        (Some(error), true) => return Some(unverified(error)),
        (Some(_), false) => "partial",
        (None, true) => "no_eligible_codex_account",
        (None, false) => "complete",
    };
    // Distinct sets preserve which apps can be used together without
    // exposing account IDs, aliases, the number of seats or raw app data.
    let verified: Vec<_> = routes
        .iter()
        .filter(|set| !set.is_empty())
        .map(|apps| apps.iter().map(App::label).collect::<Vec<_>>())
        .collect();
    Some(json!({
        "ok": true,
        "status": status,
        "scope": "Eligible Codex routes for this persona. Each group was verified together. Launch and action permissions are checked separately.",
        "supported": ["Gmail","Slack","Google Drive","HubSpot","DocuSign","Grain"],
        "verified_groups": verified,
        "probe_error": failure.map(ProbeError::reason),
    }))
}

fn unverified(error: ProbeError) -> Value {
    ManagerError::new(
        RefusalCode::ConnectorAccessUnverified,
        format!(
            "Could not verify routed app access because {}.",
            error.reason()
        ),
    )
    .to_value()
}

pub(crate) async fn report(
    manager: &Manager,
    dev: &Developer,
    agent: PublicKey,
    relay: &str,
) -> Value {
    let started = tokio::time::Instant::now();
    let reply = match tokio::time::timeout(
        super::LOOKUP_TIMEOUT,
        lookup(manager, dev, agent, relay),
    )
    .await
    {
        Ok(Some(reply)) => reply,
        Err(_) => unverified(ProbeError::Timeout),
        Ok(None) => ManagerError::new(
            RefusalCode::ConnectorAccessUnverified,
            "Could not verify routed app access. Check automatic routing and sign-in in Work accounts.",
        )
        .to_value(),
    };
    let refusal = ManagerError::from_reply_value(&reply);
    let refusal_code = refusal
        .as_ref()
        .and_then(ManagerError::code)
        .map(RefusalCode::metric_label);
    let refusal_error = refusal.as_ref().and_then(ManagerError::error_message);
    // Discovery has no requested app list. Log only the outcome, never the inventory.
    tracing::info!(
        namespace = %dev.namespace,
        status = reply["status"].as_str().or(refusal_code),
        probe_error = reply["probe_error"].as_str().or(refusal_error),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "connector access check finished"
    );
    reply
}
