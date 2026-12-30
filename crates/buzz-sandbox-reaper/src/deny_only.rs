//! Deny-only Sandboxes: the start profile of an agent that non-owners can wake.
//!
//! See `voltage/paseo-public-workspaces.md`, Decision 4 step 1.
//!
//! - **Start profile.** The owner's own start (a signed mention or start, a
//!   live delegated gateway, or a continuation of a full session) runs with
//!   the owner's full profile in every channel, unless a session of the agent
//!   in that thread ran deny-only (live or ended). Every other thread start reads
//!   the owner's `30180` grant for the session's channel. An enabled grant, or
//!   a failed read, starts the session deny-only: it runs as the developer's
//!   deny-only ServiceAccount with the deny-only profile (no GitHub token, no
//!   via or 1Password credentials, no Lific client certificate, no SSH signing
//!   key), its own checkpoint prefix (`<developer>/deny-only/`),
//!   `BUZZ_DENY_ONLY=1` and no sub-agents.
//!   A developer without a configured deny-only Sandbox cannot start one.
//!   Non-owners still cannot steer an owner-started session: admission
//!   refuses their tasks for a thread whose live session runs full.
//! - **The list.** Before a deny-only start, the manager adds the agent to its
//!   signed `deny-only:<owner>` list and confirms the write with a strong read.
//!   If that fails, nothing starts. A full start removes the agent once no
//!   live deny-only session of it remains; a failed removal leaves it listed.
//! - **Admission.** A shared task whose signer is a deny-only agent (listed,
//!   or shared by its owner's grant in the task's channel) is refused, whatever
//!   origin it cites. The manager separately validates a live full Pod's
//!   countersignature for same-owner work. A return passes only when the admission
//!   journal classifies as a return. A non-owner task for a thread whose
//!   live session runs full is refused; the non-owner starts a new thread.

use std::future::Future;
use std::pin::Pin;

use buzz_backend_kubernetes::lifecycle::{self, Lifecycle};
use buzz_backend_kubernetes::provider::Target;
use buzz_backend_kubernetes::wire::Request;
use buzz_sdk::kind::{KIND_AGENT_CHANNEL_GRANT, KIND_PROJECT};
use buzz_sdk::sharing::{deny_list, Grant};
use kube::api::{DynamicObject, ListParams};
use kube::Api;
use nostr::{Event, Keys, PublicKey, Tag, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::manager::{Developer, Manager};

/// The launch variable that tells the image and the harness to run deny-only.
pub(crate) const ENV: &str = "BUZZ_DENY_ONLY";

/// Shown in the thread when a deny-only start or admission cannot proceed.
pub(crate) const UNCONFIGURED: &str = "This agent is shared in this channel, so it must run without write or data credentials, but this manager has no deny-only Sandbox for its owner. It did not start.";
pub(crate) const LIST_FAILED: &str =
    "I could not record this agent as shared, so it did not start. Try again.";
pub(crate) const SENDER_DENIED: &str =
    "I don't take work from that agent: it is shared, so non-owners can steer it.";
pub(crate) const SENDER_UNCHECKED: &str =
    "I can't check whether that agent is shared, so I don't take work from it.";

/// The configured deny-only Sandbox of one developer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sandbox {
    /// A ServiceAccount whose role reads only the deny-only profile.
    pub service_account: String,
    /// `voltage/staging/agents/<developer>/deny-only-profile-xxxxxx`.
    pub profile_secret_arn: String,
}

/// A key that reads from or writes to a relay.
pub(crate) struct Signer<'a> {
    pub relay: &'a str,
    pub keys: &'a Keys,
    pub auth: Option<&'a Tag>,
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The relay boundary. Production uses [`WsRelay`]; tests an in-memory relay.
pub trait Relay: Send + Sync {
    /// A strong read of at most the filter's limit.
    fn query<'a>(
        &'a self,
        signer: &'a Signer<'a>,
        filter: Value,
    ) -> Boxed<'a, Result<Vec<Event>, ()>>;
    /// Publish and wait for the relay's acceptance.
    fn publish<'a>(&'a self, signer: &'a Signer<'a>, event: Event) -> Boxed<'a, Result<(), ()>>;
}

/// The production relay client.
pub struct WsRelay;

impl Relay for WsRelay {
    fn query<'a>(
        &'a self,
        signer: &'a Signer<'a>,
        filter: Value,
    ) -> Boxed<'a, Result<Vec<Event>, ()>> {
        Box::pin(async move {
            let auth = signer.auth.ok_or(())?;
            crate::shared_tasks::query_as(signer.relay, signer.keys, auth, filter).await
        })
    }

    fn publish<'a>(&'a self, signer: &'a Signer<'a>, event: Event) -> Boxed<'a, Result<(), ()>> {
        Box::pin(async move {
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                let mut connection = buzz_ws_client::NostrWsConnection::connect_authenticated(
                    signer.relay,
                    signer.keys,
                    signer.auth,
                )
                .await
                .map_err(|_| ())?;
                let reply = connection.send_event(event).await.map_err(|_| ())?;
                reply.accepted.then_some(()).ok_or(())
            })
            .await
            .map_err(|_| ())?
        })
    }
}

/// Where the manager's own key reads and writes its lists.
pub(crate) struct ManagerRelay {
    pub url: String,
    pub auth: Option<Tag>,
}

/// The profile a session starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    Full,
    DenyOnly,
}

/// Whether `owner`'s enabled grant shares `agent` in `channel`. A missing
/// grant is `Ok(false)`; an unreadable or ambiguous one is `Err`.
pub(crate) async fn shared_in(
    relay: &dyn Relay,
    reader: &Signer<'_>,
    owner: PublicKey,
    agent: PublicKey,
    channel: Uuid,
) -> Result<bool, ()> {
    let events = relay
        .query(
            reader,
            json!({"kinds":[KIND_AGENT_CHANNEL_GRANT],"authors":[owner],"#h":[channel],
                "#d":[Grant::coordinate(agent, channel)],"limit":1}),
        )
        .await?;
    let Some(head) = events.first() else {
        return Ok(false);
    };
    if events.len() > 1 || head.pubkey != owner || head.verify().is_err() {
        return Err(());
    }
    let grant = Grant::parse(head).map_err(|_| ())?;
    if grant.agent != agent || grant.channel != channel {
        return Err(());
    }
    Ok(grant.enabled)
}

/// The grant's start profile: an enabled grant or a failed read starts
/// deny-only. [`enforce`] skips it for the owner's own start.
pub(crate) async fn start_profile(
    relay: &dyn Relay,
    reader: Option<&Signer<'_>>,
    owner: PublicKey,
    agent: PublicKey,
    channel: Uuid,
) -> Profile {
    let Some(reader) = reader else {
        return Profile::DenyOnly;
    };
    match shared_in(relay, reader, owner, agent, channel).await {
        Ok(false) => Profile::Full,
        Ok(true) | Err(()) => Profile::DenyOnly,
    }
}

/// The manager's newest list for each of `owners`, read with its own key.
async fn lists(
    relay: &dyn Relay,
    signer: &Signer<'_>,
    owners: &[PublicKey],
) -> Result<Vec<Event>, ()> {
    if owners.is_empty() {
        return Ok(Vec::new());
    }
    let manager = signer.keys.public_key();
    let d: Vec<String> = owners.iter().map(deny_list::d_tag).collect();
    let events = relay
        .query(
            signer,
            json!({"kinds":[KIND_PROJECT],"authors":[manager],"#d":d,"limit":owners.len()}),
        )
        .await?;
    // A list that fails verification is not trusted to omit anyone.
    if events
        .iter()
        .any(|event| event.pubkey != manager || event.verify().is_err())
    {
        return Err(());
    }
    Ok(events)
}

fn newest<'a>(events: &'a [Event], owner: &PublicKey) -> Option<&'a Event> {
    let d = deny_list::d_tag(owner);
    events
        .iter()
        .filter(|event| event.tags.iter().any(|t| t.as_slice() == ["d", d.as_str()]))
        .max_by_key(|event| (event.created_at, std::cmp::Reverse(event.id)))
}

/// Add `agent` to (or remove it from) `owner`'s list, then confirm with a
/// strong read that the relay's current list is the one written.
pub(crate) async fn set_listed(
    relay: &dyn Relay,
    signer: &Signer<'_>,
    owner: PublicKey,
    agent: PublicKey,
    listed: bool,
) -> Result<(), ()> {
    let current = lists(relay, signer, &[owner]).await?;
    let current = newest(&current, &owner);
    let mut agents = current.map(deny_list::agents).unwrap_or_default();
    if agents.contains(&agent) == listed {
        return Ok(());
    }
    if listed {
        agents.push(agent);
    } else {
        agents.retain(|a| *a != agent);
    }
    // A replaceable record: the new one must be strictly newer.
    let at = current
        .map_or(0, |event| event.created_at.as_secs().saturating_add(1))
        .max(Timestamp::now().as_secs());
    let event = deny_list::build(&owner, &agents)
        .map_err(|_| ())?
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(signer.keys)
        .map_err(|_| ())?;
    let id = event.id;
    relay.publish(signer, event).await?;
    let confirmed = lists(relay, signer, &[owner]).await?;
    (newest(&confirmed, &owner).map(|event| event.id) == Some(id))
        .then_some(())
        .ok_or(())
}

/// Whether `agent` is on any configured developer's list.
pub(crate) async fn listed_anywhere(
    relay: &dyn Relay,
    signer: &Signer<'_>,
    owners: &[PublicKey],
    agent: PublicKey,
) -> Result<bool, ()> {
    let events = lists(relay, signer, owners).await?;
    Ok(owners.iter().any(|owner| {
        newest(&events, owner).is_some_and(|list| deny_list::agents(list).contains(&agent))
    }))
}

/// The thread sessions of `agent` in `namespace`, with or without the
/// ended tombstones.
async fn sessions(
    client: &kube::Client,
    namespace: &str,
    agent: PublicKey,
    include_ended: bool,
) -> Result<Vec<DynamicObject>, ()> {
    let hex = agent.to_hex();
    let api: Api<DynamicObject> =
        Api::namespaced_with(client.clone(), namespace, &lifecycle::sandbox_resource());
    let listed = api
        .list(&ListParams::default().labels(&format!(
            "sandbox.voltage.cloud/agent-pubkey={}",
            &hex[..32]
        )))
        .await
        .map_err(|_| ())?;
    Ok(listed
        .items
        .into_iter()
        .filter(|sandbox| {
            lifecycle::annotation(sandbox, lifecycle::ANNOTATION_PUBKEY_FULL) == Some(hex.as_str())
                && (include_ended || Lifecycle::of(sandbox) != Lifecycle::Ended)
        })
        .collect())
}

/// The live (not ended) thread sessions of `agent` in `namespace`.
async fn live_sessions(
    client: &kube::Client,
    namespace: &str,
    agent: PublicKey,
) -> Result<Vec<DynamicObject>, ()> {
    sessions(client, namespace, agent, false).await
}

fn service_account(sandbox: &DynamicObject) -> Option<&str> {
    sandbox.data["spec"]["podTemplate"]["spec"]["serviceAccountName"].as_str()
}

/// For each session of `agent` in `channel`/`root`, whether it runs as the
/// developer's deny-only ServiceAccount.
async fn thread_profiles(
    client: &kube::Client,
    developer: &Developer,
    agent: PublicKey,
    (channel, root): (&str, &str),
    include_ended: bool,
) -> Result<Vec<bool>, ()> {
    let deny_only = developer
        .deny_only
        .as_ref()
        .map(|sandbox| sandbox.service_account.as_str());
    let sessions = sessions(client, &developer.namespace, agent, include_ended).await?;
    Ok(sessions
        .iter()
        .filter(|sandbox| {
            lifecycle::annotation(sandbox, lifecycle::CHANNEL) == Some(channel)
                && lifecycle::annotation(sandbox, lifecycle::THREAD) == Some(root)
        })
        .map(|sandbox| deny_only.is_some() && service_account(sandbox) == deny_only)
        .collect())
}

/// Whether `agent` has a live session in `channel`/`root` that did not start
/// deny-only. `Ok(false)` when it has none or its session runs as the
/// developer's deny-only ServiceAccount.
pub(crate) async fn runs_full(
    client: &kube::Client,
    developer: &Developer,
    agent: PublicKey,
    channel: &str,
    root: &str,
) -> Result<bool, ()> {
    let profiles = thread_profiles(client, developer, agent, (channel, root), false).await?;
    Ok(profiles.iter().any(|deny_only| !deny_only))
}

/// Whether a session of `agent` in `channel`/`root` ran deny-only, live or
/// ended. An ended one counts: the thread still holds non-owner input, and
/// its tombstone's checkpoint restores only under the deny-only prefix.
pub(crate) async fn thread_ran_deny_only(
    client: &kube::Client,
    developer: &Developer,
    agent: PublicKey,
    channel: Uuid,
    root: &str,
) -> Result<bool, ()> {
    let channel = channel.to_string();
    let profiles = thread_profiles(client, developer, agent, (&channel, root), true).await?;
    Ok(profiles.into_iter().any(|deny_only| deny_only))
}

/// Whether `agent` has a session in `channel`/`root`, live or ended, and none
/// of them ran deny-only.
pub(crate) async fn thread_ran_full(
    client: &kube::Client,
    developer: &Developer,
    agent: PublicKey,
    channel: &str,
    root: &str,
) -> Result<bool, ()> {
    let profiles = thread_profiles(client, developer, agent, (channel, root), true).await?;
    Ok(!profiles.is_empty() && profiles.iter().all(|deny_only| !deny_only))
}

/// Whether any live session of `agent` runs deny-only. A failed read counts.
pub(crate) async fn any_deny_only(
    client: &kube::Client,
    developer: &Developer,
    agent: PublicKey,
) -> bool {
    let Some(sandbox) = developer.deny_only.as_ref() else {
        return false;
    };
    live_sessions(client, &developer.namespace, agent)
        .await
        .map_or(true, |sessions| {
            sessions
                .iter()
                .any(|session| service_account(session) == Some(sandbox.service_account.as_str()))
        })
}

/// The deny-only profile: the developer profile without the GitHub login,
/// the via and 1Password credentials, the Lific client certificate and the
/// SSH signing key, marked `"deny_only": true`. The image refuses a
/// deny-only launch whose profile carries any of them.
pub(crate) fn strip_profile(profile: &mut Value) -> Result<Value, ()> {
    let object = profile.as_object_mut().ok_or(())?;
    object.remove("github");
    object.remove("via");
    object.remove("lific");
    object
        .get_mut("git")
        .and_then(Value::as_object_mut)
        .ok_or(())?
        .remove("ssh_signing_key");
    object.insert("deny_only".into(), true.into());
    Ok(profile.clone())
}

fn refusal(code: &str, message: &str) -> Value {
    json!({"ok":false,"code":code,"error":message})
}

/// Who initiated a Sandbox deploy:
/// - `Owner`: the verified owner's own start: an owner-signed `Op::Start` or
///   mention, a live delegated gateway acting for the owner, or the manager's
///   continuation of a session that ran full. Runs full in a shared channel.
/// - `Manager`: any other start by the manager from a trusted registration,
///   such as a shared requester's task, a controller job or a swarm worker.
///   The channel's grant decides.
/// - `AgentDeploy`: signed by the agent key itself (`Op::Deploy` + NIP-OA auth tag),
///   which is also present inside any running deny-only Sandbox for that agent.
///   The grant decides, and it never escalates a deny-only agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartCaller {
    Owner,
    Manager,
    AgentDeploy,
}

impl StartCaller {
    /// The caller of a checked owner or manager launch.
    pub(crate) fn of(launch: &crate::mobile_launch::Launch) -> Self {
        if launch.authority.full() {
            Self::Owner
        } else {
            Self::Manager
        }
    }
}

/// Held from a deny-only list write until the Sandbox exists, so that a
/// concurrent full start cannot unlist the agent in between, together with
/// whether `Work::Provider` may overwrite the durable launch registration.
pub(crate) struct EnforceOutcome<'a> {
    pub(crate) hold: Option<tokio::sync::MutexGuard<'a, ()>>,
    pub(crate) allow_registration_save: bool,
}

/// Whether `agent` is already known to be deny-only (either currently listed on
/// `owner`'s deny-only list, or running a live deny-only Sandbox). A failed
/// list read fails closed (`true`) so an agent-signed `Op::Deploy` cannot
/// bypass escalation checks during a relay blip.
async fn is_agent_already_deny_only(
    manager: &Manager,
    developer: &Developer,
    owner: PublicKey,
    agent: PublicKey,
) -> bool {
    if any_deny_only(&manager.kube(), developer, agent).await {
        return true;
    }
    let Some(signer) = manager.list_signer() else {
        return false;
    };
    listed_anywhere(manager.deny_relay(), &signer, &[owner], agent)
        .await
        .unwrap_or(true)
}

/// Choose the start profile of a deploy and bind it to the launch.
/// Runs on every start path, after any account delivery and before the
/// provider: the list is written before a deny-only session starts.
///
/// For a deny-only start the caller keeps the returned hold until
/// `provider::run` has returned: a full start removes the agent from the
/// list only when no live deny-only Sandbox of it exists, and a Sandbox that
/// is still being created is not live yet.
pub(crate) async fn enforce<'a>(
    manager: &'a Manager,
    developer: &Developer,
    request: &mut Request,
    target: &mut Target,
    caller: StartCaller,
) -> Result<EnforceOutcome<'a>, Value> {
    let (Request::Deploy(deploy), Some((agent, owner, has_sharing_manager))) = (
        request,
        target.as_managed().map(|managed| {
            (
                managed.agent,
                managed.owner,
                managed.env.contains_key("BUZZ_ACP_SHARING_MANAGER"),
            )
        }),
    ) else {
        return Ok(EnforceOutcome {
            hold: None,
            allow_registration_save: true,
        });
    };
    // Private workers or managers with shared tasks disabled do not run
    // deny-only Sandboxes.
    if !manager.shared_tasks_enabled() || manager.private_worker(agent).is_some() {
        return Ok(EnforceOutcome {
            hold: None,
            allow_registration_save: true,
        });
    }
    let channel = deploy.provider_config["sandbox"]["channel_id"]
        .as_str()
        .and_then(|channel| Uuid::parse_str(channel).ok());

    // An agent-signed Op::Deploy (key present inside a deny-only Sandbox) must
    // never escape deny-only by targeting a DM / non-thread scope that omits
    // BUZZ_ACP_SHARING_MANAGER or channel_id.
    let Some(channel) = channel.filter(|_| has_sharing_manager) else {
        if caller == StartCaller::AgentDeploy {
            let guard = manager.deny_list_lock().await;
            let already_deny_only =
                is_agent_already_deny_only(manager, developer, owner, agent).await;
            drop(guard);
            if already_deny_only {
                tracing::warn!(
                    %agent,
                    "refused agent-signed Op::Deploy escaping deny-only via non-thread scope"
                );
                return Err(refusal(
                    "deny_only_escalation",
                    "a deny-only agent cannot deploy a full-credential session; the owner must start it directly",
                ));
            }
        }
        return Ok(EnforceOutcome {
            hold: None,
            allow_registration_save: true,
        });
    };
    let relay = manager.deny_relay();
    let keys = Keys::parse(&deploy.agent.private_key_nsec).ok();
    let auth = deploy
        .agent
        .auth_tag
        .as_deref()
        .and_then(|tag| buzz_sdk::nip_oa::parse_auth_tag(tag).ok());
    // Never let an untrusted agent-signed Op::Deploy redirect kind:30180 grant
    // reads to an attacker-chosen relay when the manager has a configured relay.
    let trusted_relay = manager
        .default_relay_url()
        .map(str::to_owned)
        .or_else(|| crate::mobile_launch::relay_endpoint(&deploy.agent.relay_url).ok());
    let reader = match (&keys, &trusted_relay) {
        (Some(keys), Some(endpoint)) => Some(Signer {
            relay: endpoint,
            keys,
            auth: auth.as_ref(),
        }),
        _ => None,
    };
    let root = deploy.provider_config["sandbox"]["thread_root"].as_str();
    // The owner's own start keeps the owner's profile in a shared channel.
    // A thread whose session, live or ended, ran deny-only stays deny-only:
    // a non-owner started it, so it holds non-owner input, and its
    // checkpoint restores only under the deny-only prefix. A failed read
    // falls back to the grant.
    let owner_full = caller == StartCaller::Owner
        && match root {
            Some(root) => {
                thread_ran_deny_only(&manager.kube(), developer, agent, channel, root).await
                    == Ok(false)
            }
            None => true,
        };
    let profile = if owner_full {
        Profile::Full
    } else {
        start_profile(relay, reader.as_ref(), owner, agent, channel).await
    };
    let guard = manager.deny_list_lock().await;
    let list_signer = manager.list_signer();
    let already_deny_only = if caller == StartCaller::AgentDeploy {
        is_agent_already_deny_only(manager, developer, owner, agent).await
    } else {
        false
    };
    if profile == Profile::Full {
        if caller == StartCaller::AgentDeploy && already_deny_only {
            tracing::warn!(
                %agent,
                %channel,
                "refused agent-signed Op::Deploy escalating a deny-only agent to full credentials"
            );
            return Err(refusal(
                "deny_only_escalation",
                "a deny-only agent cannot deploy a full-credential session; the owner must start it directly",
            ));
        }
        // Remove only when no deny-only session of the agent remains.
        if let Some(signer) = list_signer.as_ref() {
            if !any_deny_only(&manager.kube(), developer, agent).await
                && set_listed(relay, signer, owner, agent, false)
                    .await
                    .is_err()
            {
                tracing::warn!(%agent, "deny-only list removal failed; the agent stays listed");
            }
        }
        return Ok(EnforceOutcome {
            hold: None,
            allow_registration_save: true,
        });
    }
    let sandbox = developer
        .deny_only
        .as_ref()
        .ok_or_else(|| refusal("deny_only_unconfigured", UNCONFIGURED))?;
    manager
        .sync_deny_only_profile(developer)
        .await
        .map_err(|()| refusal("deny_only_profile", LIST_FAILED))?;
    let signer = list_signer.ok_or_else(|| refusal("deny_only_list", LIST_FAILED))?;
    set_listed(relay, &signer, owner, agent, true)
        .await
        .map_err(|()| {
            tracing::warn!(%agent, "deny-only list write failed; the session does not start");
            refusal("deny_only_list", LIST_FAILED)
        })?;
    let Some(mut managed) = target.as_managed_mut() else {
        return Ok(EnforceOutcome {
            hold: Some(guard),
            allow_registration_save: true,
        });
    };
    let (defaults, env) = managed.defaults_and_env_mut();
    defaults.insert(
        "service_account".into(),
        sandbox.service_account.clone().into(),
    );
    match defaults
        .get_mut("pod_options")
        .and_then(Value::as_object_mut)
    {
        Some(options) => {
            options.insert("enable_subagents".into(), false.into());
        }
        None => {
            defaults.insert("pod_options".into(), json!({"enable_subagents": false}));
        }
    }
    env.insert(
        "BUZZ_DEVELOPER_PROFILE_ARN".into(),
        sandbox.profile_secret_arn.clone(),
    );
    // Its own checkpoints only: it can neither read the developer's other
    // checkpoints nor change one that a fully credentialed session restores.
    // A restart of this thread restores from this prefix.
    env.insert(
        "BUZZ_CHECKPOINT_PREFIX".into(),
        manager.deny_only_checkpoint_prefix(developer),
    );
    env.insert(ENV.into(), "1".into());
    tracing::info!(%agent, %channel, "starting deny-only session");
    Ok(EnforceOutcome {
        hold: Some(guard),
        allow_registration_save: !already_deny_only,
    })
}

/// Refuse a shared task whose signer is a deny-only agent. The caller skips
/// this check only for a task the admission journal classifies as a return
/// (`shared_budget::is_return`), never for a completion tag alone.
pub(crate) async fn check_sender(
    manager: &Manager,
    reader: Option<&Signer<'_>>,
    task: &buzz_sdk::sharing::policy::Task,
) -> Result<(), Value> {
    if !task.handoff {
        return Ok(());
    }
    let unchecked = || refusal("shared_task_denied", SENDER_UNCHECKED);
    let denied = || refusal("shared_task_denied", SENDER_DENIED);
    let relay = manager.deny_relay();
    let signer = manager.list_signer().ok_or_else(unchecked)?;
    let owners: Vec<PublicKey> = manager.owners().collect();
    match listed_anywhere(relay, &signer, &owners, task.requester).await {
        Ok(true) => return Err(denied()),
        Ok(false) => {}
        Err(()) => return Err(unchecked()),
    }
    // An agent its owner shares here but runs outside this manager.
    let owner = task.requester_owner.ok_or_else(unchecked)?;
    let reader = reader.ok_or_else(unchecked)?;
    match shared_in(relay, reader, owner, task.requester, task.scope.channel).await {
        Ok(false) => Ok(()),
        Ok(true) => Err(denied()),
        Err(()) => Err(unchecked()),
    }
}

/// The text a non-owner sees for a session that runs with full credentials.
pub(crate) fn shared_after_start(owner: &PublicKey) -> String {
    format!(
        "This thread's session runs with {}'s credentials, so it takes only its owner's requests. \
         Mention the agent in a new thread to start a shared session.",
        owner.to_hex()
    )
}

#[cfg(test)]
mod strip_tests {
    use super::strip_profile;
    use serde_json::json;

    #[test]
    fn the_restricted_profile_drops_every_write_and_data_credential() {
        let mut profile = json!({
            "version": 1, "developer": "dev", "owner_pubkey": "a".repeat(64),
            "git": {"name": "Dev", "email": "dev@example.invalid", "ssh_signing_key": "SIGNING"},
            "github": {"login": "dev", "token": "GITHUB"},
            "via": {"profile": "VIA", "op_token": "OP"},
            "lific": {"url": "https://lific.buzz-lific.svc.cluster.local:9444/mcp",
                "tls_crt": "CERT", "tls_key": "KEY", "ca_crt": "CA"},
            "models": {"anthropic_api_key": "MODEL"}
        });
        let stripped = strip_profile(&mut profile).unwrap();
        for field in ["github", "via", "lific"] {
            assert!(stripped.get(field).is_none(), "{field} survived");
        }
        assert!(stripped["git"].get("ssh_signing_key").is_none());
        assert_eq!(stripped["deny_only"], true);
        assert_eq!(stripped["models"]["anthropic_api_key"], "MODEL");
    }
}
