//! One bounded, CAS-protected admission journal per origin owner and community.
//! A missing/ambiguous write acknowledgement propagates; replay converges on the
//! same receipt rather than replenishing the task's budget.

use buzz_sdk::sharing::{
    attribution::{delivery_key, Attribution, Kind},
    budget::Budget,
    policy::Task,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{api::PostParams, Api};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const LABEL: &str = "buzz.voltage.cloud/shared-admissions";
const DATA: &str = "admissions.json";
/// Deliveries live under their own key in the same Secret, so one
/// compare-and-swap write still commits them with the budget while a
/// manager that only knows `admissions.json` keeps reading its budgets.
const DELIVERIES: &str = "deliveries.json";
// A separate key keeps both strict v1 readers compatible on rollback.
const HANDOFFS: &str = "handoffs.json";
const MAX_TASKS: usize = 4096;
/// Pending or delivered attributions kept per journal. Each is bounded by
/// its budget's lifetime, like the budgets themselves.
const MAX_DELIVERIES: usize = 8192;
/// Schema of `admissions.json`, unchanged from the first release so that a
/// rollback to that manager keeps every budget. Rolling back drops the
/// pending deliveries (the older manager ignores and then rewrites the
/// Secret without them); a replay after the upgrade records them again and
/// charges nothing.
const VERSION: u32 = 1;
const MAX_BYTES: usize = 900 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("handoff already admitted; original pickup unknown")]
    Duplicate,
    #[error(transparent)]
    Refused(#[from] buzz_sdk::sharing::budget::Error),
    #[error("task admission storage unavailable; retry this task")]
    Storage,
    #[error("task admission capacity reached; wait for older tasks to expire")]
    Capacity,
    #[error("task admission journal is invalid; operator repair is required")]
    Journal,
    /// Admission was conditional on a return and the journal says otherwise.
    #[error(
        "this task is no longer a return to a handoff; ask a human to mention the agent again"
    )]
    NotReturn,
}

/// The pending delivery committed with a budget decision.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    attribution: Attribution,
    /// Unix time after which the record is pruned with its budget.
    expires: u64,
}

/// The budgets: the version 1 shape, read by every manager release.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Budgets {
    version: u32,
    relay: String,
    tasks: BTreeMap<String, Budget>,
}

/// Records committed together in the Secret.
struct Journal {
    budgets: Budgets,
    /// Assignment digest to the first delivery key, in the same CAS.
    handoffs: BTreeMap<String, String>,
    /// Keyed by [`delivery_key`]: (trigger event, target agent).
    deliveries: BTreeMap<String, Delivery>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Deliveries {
    deliveries: BTreeMap<String, Delivery>,
}

fn journal_name(relay: &str) -> Result<(String, String), Error> {
    let relay = crate::mobile_launch::relay_endpoint(relay).map_err(|_| Error::Journal)?;
    let digest = Sha256::digest(relay.as_bytes());
    let hash: String = digest[..20].iter().map(|b| format!("{b:02x}")).collect();
    Ok((relay, format!("buzz-shared-admissions-{hash}")))
}

/// The stored journal, or a new empty one.
fn load(prior: Option<&Secret>, relay: &str) -> Result<Journal, Error> {
    let Some(secret) = prior else {
        return Ok(Journal {
            budgets: Budgets {
                version: VERSION,
                relay: relay.to_owned(),
                tasks: BTreeMap::new(),
            },
            deliveries: BTreeMap::new(),
            handoffs: BTreeMap::new(),
        });
    };
    if secret
        .metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(LABEL))
        .map(String::as_str)
        != Some("v1")
    {
        return Err(Error::Journal);
    }
    let bytes = &secret
        .data
        .as_ref()
        .and_then(|d| d.get(DATA))
        .ok_or(Error::Journal)?
        .0;
    if bytes.len() > MAX_BYTES {
        return Err(Error::Capacity);
    }
    let budgets: Budgets = serde_json::from_slice(bytes).map_err(|_| Error::Journal)?;
    // A Secret written by a release without deliveries has none pending.
    let deliveries = match secret.data.as_ref().and_then(|d| d.get(DELIVERIES)) {
        Some(raw) if raw.0.len() > MAX_BYTES => return Err(Error::Capacity),
        Some(raw) => {
            serde_json::from_slice::<Deliveries>(&raw.0)
                .map_err(|_| Error::Journal)?
                .deliveries
        }
        None => BTreeMap::new(),
    };
    let handoffs: BTreeMap<String, String> =
        match secret.data.as_ref().and_then(|d| d.get(HANDOFFS)) {
            Some(raw) if raw.0.len() > MAX_BYTES => return Err(Error::Capacity),
            Some(raw) => serde_json::from_slice(&raw.0).map_err(|_| Error::Journal)?,
            None => BTreeMap::new(),
        };
    if handoffs.len() > deliveries.len() || handoffs.values().any(|id| !deliveries.contains_key(id))
    {
        return Err(Error::Journal);
    }
    if budgets.version != VERSION
        || budgets.relay != relay
        || budgets.tasks.len() > MAX_TASKS
        || deliveries.len() > MAX_DELIVERIES
    {
        return Err(Error::Journal);
    }
    Ok(Journal {
        budgets,
        handoffs,
        deliveries,
    })
}

/// Whether the journal would admit `task` as a return: a handoff back to
/// the agent that delegated its parent. Reads only; [`admit`] with
/// `require_return` makes the decision binding.
pub(crate) async fn is_return(
    client: kube::Client,
    namespace: &str,
    relay: &str,
    task: &Task,
    now: u64,
) -> Result<bool, Error> {
    let (relay, name) = journal_name(relay)?;
    let api: Api<Secret> = Api::namespaced(client, namespace);
    let prior = api.get_opt(&name).await.map_err(|_| Error::Storage)?;
    let journal = load(prior.as_ref(), &relay)?;
    let Some(mut budget) = journal.budgets.tasks.get(&Budget::key(task)).cloned() else {
        return Ok(false);
    };
    Ok(budget.admit(task, now).is_ok() && budget.is_return(task))
}

// Hash verified scope and ancestry, not a sender-supplied token, timestamp
// or renewable session proof. All fields before the exact message are fixed width.
fn assignment(task: &Task, content: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(task.scope.channel.as_bytes());
    digest.update(task.scope.root.as_bytes());
    digest.update(task.origin.request.as_bytes());
    digest.update(task.origin.agent.as_bytes());
    digest.update(task.origin.parent.as_bytes());
    digest.update(task.requester.as_bytes());
    digest.update(task.agent.as_bytes());
    digest.update(content.as_bytes());
    digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Persist an authorized task before either startup or harness delivery. The
/// namespace comes from the initial agent's verified, configured owner.
/// With `require_return`, a task the journal does not classify as a return
/// is refused before anything is written.
///
/// The budget decision and the pending delivery for (trigger, agent) commit
/// in one write. A refusal writes neither. A replay returns the attribution
/// committed first and charges nothing.
pub(crate) async fn admit(
    client: kube::Client,
    namespace: &str,
    relay: &str,
    (task, content): (&Task, &str),
    now: u64,
    require_return: bool,
    turn_running: bool,
) -> Result<Attribution, Error> {
    let (relay, name) = journal_name(relay)?;
    let api: Api<Secret> = Api::namespaced(client, namespace);
    let assignment = task.handoff.then(|| assignment(task, content));
    let delivery = delivery_key(task);
    for _ in 0..3 {
        let prior = api.get_opt(&name).await.map_err(|_| Error::Storage)?;
        let mut journal = load(prior.as_ref(), &relay)?;
        journal
            .budgets
            .tasks
            .retain(|_, budget| !budget.expired(now));
        journal
            .deliveries
            .retain(|_, delivery| now < delivery.expires);
        journal
            .handoffs
            .retain(|_, id| journal.deliveries.contains_key(id));
        if let Some(key) = &assignment {
            if journal.handoffs.get(key).is_some_and(|id| id != &delivery) {
                return Err(Error::Duplicate);
            }
        }
        let key = Budget::key(task);
        if !journal.budgets.tasks.contains_key(&key) {
            if journal.budgets.tasks.len() >= MAX_TASKS {
                return Err(Error::Capacity);
            }
            journal
                .budgets
                .tasks
                .insert(key.clone(), Budget::new(task, now)?);
        }
        let budget = journal.budgets.tasks.get_mut(&key).ok_or(Error::Journal)?;
        budget.admit(task, now)?;
        if require_return && !budget.is_return(task) {
            return Err(Error::NotReturn);
        }
        // Returns retain their existing one-answer-per-parent semantics.
        if let Some(key) = &assignment {
            if !budget.is_return(task) {
                journal.handoffs.insert(key.clone(), delivery.clone());
            }
        }
        let attribution = match journal.deliveries.get(&delivery) {
            Some(prior) => prior.attribution,
            None => {
                if journal.deliveries.len() >= MAX_DELIVERIES {
                    return Err(Error::Capacity);
                }
                let attribution = Attribution {
                    requester: if task.handoff {
                        task.requester
                    } else {
                        task.human
                    },
                    kind: Kind::classify(task, turn_running),
                };
                journal.deliveries.insert(
                    delivery.clone(),
                    Delivery {
                        attribution,
                        expires: task
                            .requested_at
                            .saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS),
                    },
                );
                attribution
            }
        };
        let body = serde_json::to_string(&journal.budgets).map_err(|_| Error::Journal)?;
        let deliveries = serde_json::to_string(&Deliveries {
            deliveries: journal.deliveries,
        })
        .map_err(|_| Error::Journal)?;
        let handoffs = serde_json::to_string(&journal.handoffs).map_err(|_| Error::Journal)?;
        if body.len() > MAX_BYTES
            || deliveries.len() > MAX_BYTES
            || handoffs.len() > MAX_BYTES
            || body.len() + deliveries.len() + handoffs.len() > 1024 * 1024
        {
            return Err(Error::Capacity);
        }
        let mut secret = Secret {
            type_: Some("Opaque".into()),
            string_data: Some(BTreeMap::from([
                (DATA.into(), body),
                (HANDOFFS.into(), handoffs),
                (DELIVERIES.into(), deliveries),
            ])),
            ..Default::default()
        };
        secret.metadata.name = Some(name.clone());
        secret.metadata.namespace = Some(namespace.into());
        secret.metadata.labels = Some(BTreeMap::from([(LABEL.into(), "v1".into())]));
        secret.metadata.resource_version = prior.and_then(|s| s.metadata.resource_version);
        let saved = if secret.metadata.resource_version.is_some() {
            api.replace(&name, &PostParams::default(), &secret).await
        } else {
            api.create(&PostParams::default(), &secret).await
        };
        match saved {
            Ok(_) => return Ok(attribution),
            Err(kube::Error::Api(e)) if e.code == 409 => continue,
            Err(_) => return Err(Error::Storage),
        }
    }
    Err(Error::Storage)
}

#[cfg(test)]
mod tests;
