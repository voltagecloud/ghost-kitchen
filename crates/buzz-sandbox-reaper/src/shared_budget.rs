//! One bounded, CAS-protected admission journal per origin owner and community.
//! A missing/ambiguous write acknowledgement propagates; replay converges on the
//! same receipt rather than replenishing the task's budget.

use buzz_sdk::sharing::{
    attribution::{delivery_key, Attribution, Kind},
    budget::{Budget, Settled},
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
/// What clearing finished handoffs needs. An older manager drops it, which
/// only restarts the retention time of the results it still finds.
const FINISHED: &str = "finished.json";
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
/// Kubernetes' limit on one Secret's data.
const MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Above this size each admission clears the oldest finished handoffs.
const KEEP_BYTES: usize = 512 * 1024;
/// A finished handoff stays at least this long, so an agent can still cite its
/// result and a redelivered event still finds its receipt.
const KEEP_FINISHED_SECONDS: u64 = 60 * 60;
/// New handoffs stop here, which takes more work within
/// [`KEEP_FINISHED_SECONDS`] than clearing can keep up with. The rest stays
/// free so a runaway loop cannot block the owner's new requests, which share
/// this Secret, or the results still due.
const MAX_HANDOFF_BYTES: usize = 768 * 1024;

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
    #[error("this handoff is older than finished work already cleared from its task; check the thread, then hand off again if the work is not done")]
    Stale,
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
    finished: Finished,
}

#[derive(Default, Deserialize, Serialize)]
struct Finished {
    /// Result delivery key to when this journal first held that result.
    results: BTreeMap<String, u64>,
    /// Budget key to the time through which its finished handoffs may be gone.
    /// An unrecorded handoff signed before then may be a replay of one.
    cleared: BTreeMap<String, u64>,
}

fn id((event, agent): (nostr::EventId, nostr::PublicKey)) -> String {
    format!("{event}:{agent}")
}

impl Journal {
    fn encode(&self) -> Result<[(&'static str, String); 4], Error> {
        #[derive(Serialize)]
        struct Deliveries<'a> {
            deliveries: &'a BTreeMap<String, Delivery>,
        }
        let deliveries = Deliveries {
            deliveries: &self.deliveries,
        };
        [
            (DATA, serde_json::to_string(&self.budgets)),
            (DELIVERIES, serde_json::to_string(&deliveries)),
            (HANDOFFS, serde_json::to_string(&self.handoffs)),
            (FINISHED, serde_json::to_string(&self.finished)),
        ]
        .map(|(key, text)| text.map(|text| (key, text)))
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Journal)?
        .try_into()
        .map_err(|_| Error::Journal)
    }

    /// Track the results this journal holds, and forget those it no longer does.
    fn note_finished(&mut self, now: u64) {
        let mut seen = std::mem::take(&mut self.finished.results);
        for budget in self.budgets.tasks.values() {
            for settled in budget.settled() {
                let key = id(settled.result);
                let at = seen.remove(&key).unwrap_or(now);
                self.finished.results.insert(key, at);
            }
        }
        let tasks = &self.budgets.tasks;
        self.finished
            .cleared
            .retain(|key, _| tasks.contains_key(key));
    }

    /// Clear up to `count` of the oldest finished handoffs that may go. Each
    /// task keeps its newest result, which its agent may still be working on.
    fn clear_finished(&mut self, count: usize, now: u64) -> usize {
        let mut old: Vec<(u64, String, Settled)> = Vec::new();
        for (key, budget) in &self.budgets.tasks {
            let mut settled: Vec<_> = budget.settled().collect();
            settled.pop();
            old.extend(settled.into_iter().filter_map(|settled| {
                let at = *self.finished.results.get(&id(settled.result))?;
                (at.saturating_add(KEEP_FINISHED_SECONDS) <= now)
                    .then(|| (at, key.clone(), settled))
            }));
        }
        old.sort_by_key(|(at, ..)| *at);
        old.truncate(count);
        for (at, key, settled) in &old {
            if let Some(budget) = self.budgets.tasks.get_mut(key) {
                budget.forget(settled);
            }
            for part in [settled.handoff, settled.result] {
                self.deliveries.remove(&id(part));
            }
            self.finished.results.remove(&id(settled.result));
            // A signer's clock may be a minute ahead (`task::scope`).
            let through = self.finished.cleared.entry(key.clone()).or_default();
            *through = (*through).max(at.saturating_add(60));
        }
        self.handoffs
            .retain(|_, delivery| self.deliveries.contains_key(delivery));
        old.len()
    }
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
            finished: Finished::default(),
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
    let finished = match secret.data.as_ref().and_then(|d| d.get(FINISHED)) {
        Some(raw) if raw.0.len() > MAX_BYTES => return Err(Error::Capacity),
        Some(raw) => serde_json::from_slice(&raw.0).map_err(|_| Error::Journal)?,
        None => Finished::default(),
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
        finished,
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
        let new = budget.admit(task, now)?;
        let new_handoff = new && task.handoff && !budget.is_return(task);
        let cleared = journal.finished.cleared.get(&key);
        if new_handoff && cleared.is_some_and(|through| task.created_at <= *through) {
            return Err(Error::Stale);
        }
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
        journal.note_finished(now);
        let size =
            |parts: &[(&str, String)]| parts.iter().map(|(_, text)| text.len()).sum::<usize>();
        let mut parts = journal.encode()?;
        while size(&parts) > KEEP_BYTES && journal.clear_finished(16, now) > 0 {
            parts = journal.encode()?;
        }
        let total = size(&parts);
        if parts.iter().any(|(_, text)| text.len() > MAX_BYTES)
            || total > MAX_TOTAL_BYTES
            || (new_handoff && total > MAX_HANDOFF_BYTES)
        {
            return Err(Error::Capacity);
        }
        let mut secret = Secret {
            type_: Some("Opaque".into()),
            string_data: Some(parts.map(|(key, text)| (key.into(), text)).into()),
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
