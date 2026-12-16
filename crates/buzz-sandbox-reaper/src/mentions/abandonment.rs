//! A timeout is not evidence. Keep an exact pre-bind receipt in the leased
//! inbox and consult the committed Sandbox again before every publication.
use super::{journal::Journal, registry::Identity, worker, Error, IO_TIMEOUT};
use buzz_backend_kubernetes::{
    lifecycle::{
        annotation, sandbox_resource, Lifecycle, OperatingMode, ANNOTATION_PUBKEY_FULL, CHANNEL,
        ENDED_AT, ENDED_REASON, INITIAL_POD, OWNER, SESSION, THREAD,
    },
    provider::BindObserver,
    wire::ProviderError,
};
use kube::{core::DynamicObject, Api};
use nostr::{Event, EventBuilder, Kind, Tag};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

const TEXT: &str =
    "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.";

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    name: String,
    uid: String,
    session: String,
    channel: String,
    root: String,
    agent: String,
    relay: String,
    notice: Option<Event>,
    #[serde(default)]
    attempts: u8,
    #[serde(default)]
    retry_at: u64,
}

pub(super) struct Recorder<'a> {
    identity: &'a Identity,
    journal: Mutex<&'a mut Journal>,
}

impl<'a> Recorder<'a> {
    pub fn new(identity: &'a Identity, journal: &'a mut Journal) -> Self {
        Self {
            identity,
            journal: Mutex::new(journal),
        }
    }
}

impl BindObserver for Recorder<'_> {
    fn record<'a>(
        &'a self,
        sandbox: &'a DynamicObject,
    ) -> futures_util::future::BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let mut journal = self.journal.lock().await;
            let event = &journal
                .state
                .pending
                .as_ref()
                .ok_or("missing pending mention")?
                .event;
            let (channel, root) =
                worker::conversation(self.identity, event).map_err(|_| "invalid mention scope")?;
            let prompt = event.id.to_hex();
            let receipt = Receipt {
                name: sandbox
                    .metadata
                    .name
                    .clone()
                    .ok_or("missing Sandbox name")?,
                uid: sandbox.metadata.uid.clone().ok_or("missing Sandbox UID")?,
                session: annotation(sandbox, SESSION)
                    .ok_or("missing Sandbox session")?
                    .into(),
                channel,
                root,
                agent: self.identity.keys.public_key().to_hex(),
                relay: self.identity.relay.clone(),
                notice: None,
                attempts: 0,
                retry_at: 0,
            };
            if !receipt.matches(sandbox, self.identity) {
                return Err("inconsistent launch receipt".into());
            }
            if let Some(prior) = journal.state.launches.get(&prompt) {
                if prior.matches(sandbox, self.identity) {
                    return Ok(());
                }
                return Err("mention already bound to another launch".into());
            }
            if journal.state.launches.len() >= 128 {
                return Err("launch receipt capacity reached".into());
            }
            journal.state.launches.insert(prompt, receipt);
            journal
                .save()
                .await
                .map_err(|_| "saving launch receipt failed".into())
        })
    }
}

#[derive(Debug, PartialEq)]
enum Decision {
    Pending,
    Forget,
    Confirm,
}

impl Receipt {
    fn matches(&self, sandbox: &DynamicObject, identity: &Identity) -> bool {
        !self.uid.is_empty()
            && !self.session.is_empty()
            && self.agent == identity.keys.public_key().to_hex()
            && annotation(sandbox, ANNOTATION_PUBKEY_FULL) == Some(self.agent.as_str())
            && self.relay == identity.relay
            && sandbox.metadata.name.as_ref() == Some(&self.name)
            && sandbox.metadata.uid.as_ref() == Some(&self.uid)
            && annotation(sandbox, SESSION) == Some(self.session.as_str())
            && annotation(sandbox, OWNER) == Some(identity.owner.to_hex().as_str())
            && annotation(sandbox, CHANNEL) == Some(self.channel.as_str())
            && annotation(sandbox, THREAD) == Some(self.root.as_str())
    }

    fn decide(&self, sandbox: &DynamicObject, identity: &Identity) -> Decision {
        if !self.matches(sandbox, identity)
            || sandbox.metadata.deletion_timestamp.is_some()
            || annotation(sandbox, INITIAL_POD).is_some()
        {
            return Decision::Forget;
        }
        match (Lifecycle::of(sandbox), OperatingMode::of(sandbox)) {
            (Lifecycle::Live, OperatingMode::Running) => Decision::Pending,
            (Lifecycle::Ended, OperatingMode::Suspended)
                if annotation(sandbox, ENDED_REASON) == Some("bind-abandoned")
                    && annotation(sandbox, ENDED_AT)
                        .is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok()) =>
            {
                Decision::Confirm
            }
            _ => Decision::Forget,
        }
    }

    fn sign(&self, identity: &Identity, prompt: &str) -> Result<Event, Error> {
        // No cluster identifiers, parent identifiers or other prompts on the relay.
        let launch = nostr::EventId::from_byte_array(
            Sha256::digest(format!("buzz-bind-v1:{}:{}", self.uid, self.session)).into(),
        )
        .to_hex();
        let tags = [
            vec!["h", &self.channel],
            vec!["e", &self.root, "", "root"],
            vec!["e", prompt, "", "reply"],
            vec!["buzz-bind-abandoned", "1", &launch],
        ]
        .into_iter()
        .map(Tag::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Registration)?;
        EventBuilder::new(Kind::Custom(9), TEXT)
            .tags(tags)
            .sign_with_keys(&identity.keys)
            .map_err(|_| Error::Registration)
    }
}

/// The retry may have raced the reaper. Do not send generic checkpoint
/// guidance when this exact launch was abandoned between attempts.
pub(super) async fn confirmed(
    manager: &crate::manager::Manager,
    identity: &Identity,
    journal: &Journal,
    prompt: &str,
) -> Result<bool, Error> {
    let Some(receipt) = journal.state.launches.get(prompt) else {
        return Ok(false);
    };
    let api: Api<DynamicObject> =
        Api::namespaced_with(manager.cluster(), &identity.namespace, &sandbox_resource());
    let live = tokio::time::timeout(IO_TIMEOUT, api.get_opt(&receipt.name))
        .await
        .map_err(|_| Error::Deadline)?
        .map_err(|_| Error::Storage)?;
    Ok(live
        .as_ref()
        .is_some_and(|s| receipt.decide(s, identity) == Decision::Confirm))
}

pub(super) async fn flush(
    manager: &crate::manager::Manager,
    identity: &Identity,
    journal: &mut Journal,
) -> Result<(), Error> {
    flush_at(
        manager,
        identity,
        journal,
        nostr::Timestamp::now().as_secs(),
    )
    .await
}

pub(super) async fn flush_at(
    manager: &crate::manager::Manager,
    identity: &Identity,
    journal: &mut Journal,
    now: u64,
) -> Result<(), Error> {
    let api: Api<DynamicObject> =
        Api::namespaced_with(manager.cluster(), &identity.namespace, &sandbox_resource());
    // Limit time spent on follow-ups when a relay is unavailable. Rotate the
    // first receipt so a failed publisher cannot starve later conversations.
    let started = tokio::time::Instant::now();
    let mut prompts: Vec<_> = journal.state.launches.keys().cloned().collect();
    if prompts.is_empty() {
        return Ok(());
    }
    let first = journal.state.launch_cursor % prompts.len();
    prompts.rotate_left(first);
    for prompt in prompts {
        if started.elapsed() >= IO_TIMEOUT {
            break;
        }
        journal.state.launch_cursor = journal.state.launch_cursor.wrapping_add(1);
        let receipt = &journal.state.launches[&prompt];
        let Ok(Ok(current)) = tokio::time::timeout(IO_TIMEOUT, api.get_opt(&receipt.name)).await
        else {
            continue;
        };
        match current.as_ref().map(|s| receipt.decide(s, identity)) {
            Some(Decision::Pending) => continue,
            Some(Decision::Confirm) => {
                let receipt = journal
                    .state
                    .launches
                    .get_mut(&prompt)
                    .ok_or(Error::Storage)?;
                if receipt.notice.is_none() {
                    receipt.notice = Some(receipt.sign(identity, &prompt)?);
                }
                // Persist the next retry before I/O. A lost acknowledgement
                // replays the same signed event, even across a lease change.
                if now < receipt.retry_at {
                    continue;
                }
                receipt.retry_at = now.saturating_add(5 << receipt.attempts.min(7));
                receipt.attempts = receipt.attempts.saturating_add(1);
                tokio::time::timeout(IO_TIMEOUT, journal.save())
                    .await
                    .map_err(|_| Error::Deadline)??;
                let receipt = &journal.state.launches[&prompt];
                let event = receipt.notice.as_ref().ok_or(Error::Storage)?;
                if event.pubkey != identity.keys.public_key() || event.verify().is_err() {
                    return Err(Error::Storage);
                }
                let result = tokio::time::timeout(IO_TIMEOUT, async {
                    let mut publisher = worker::connect(identity).await?;
                    let current = api
                        .get_opt(&receipt.name)
                        .await
                        .map_err(|_| Error::Storage)?;
                    if current
                        .as_ref()
                        .is_some_and(|s| receipt.decide(s, identity) == Decision::Confirm)
                    {
                        let ok = publisher
                            .send_event(event.clone())
                            .await
                            .map_err(|_| Error::Relay)?;
                        if !ok.accepted {
                            return Err(Error::Relay);
                        }
                    }
                    Ok(())
                })
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    continue;
                }
            }
            _ => {}
        }
        journal.state.launches.remove(&prompt);
        tokio::time::timeout(IO_TIMEOUT, journal.save())
            .await
            .map_err(|_| Error::Deadline)??;
    }
    Ok(())
}
