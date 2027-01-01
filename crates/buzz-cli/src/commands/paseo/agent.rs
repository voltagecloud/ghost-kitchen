//! `buzz paseo agent`: list the owner's agents, add one agent on its own, and
//! archive or unarchive an agent the owner owns.
//!
//! `add` runs the team importer for one agent, seated in a channel the owner
//! already posts in: it creates no channel, gives the agent no team section,
//! and never writes a team's journal. Its journal is keyed by an add ID the
//! caller chooses before the first write, so a retry after a lost reply
//! reuses the same identity, welcome thread and deploy request.
//!
//! Archiving (NIP-IA) is a visibility hint. The relay records it and lists
//! the key in its kind:13535 archive, which pickers read. The agent can
//! still post, mentions still start it, its Sandbox manager registration and
//! hosted daemon provider stay, and its channel memberships and sharing do
//! not change. Only keys the owner lists as agents and whose current kind:0
//! attests the owner are accepted: never the owner or a gateway.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use buzz_persona::runtime::AgentRuntime;
use nostr::{PublicKey, Timestamp};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::channel_agents::{self, Agent, Presence};
use super::channels::{Channel, SHARED_TYPES};
use super::team::{self, Journal, Member, Team};
use super::Manager;
use crate::{
    client::BuzzClient,
    error::{AddRefusal, CliError},
};

/// Longest agent name, in characters.
const MAX_NAME_CHARS: usize = 64;
/// The agent settings editor's instruction bound, in bytes.
const MAX_INSTRUCTIONS_BYTES: usize = 16_384;
/// Re-reads of the relay's archive list after a change is accepted.
const CONFIRM_READS: u32 = 5;

#[derive(clap::Subcommand)]
pub(crate) enum AgentCmd {
    /// Print your agents with their archive and registration state as JSON.
    ///
    /// `archived` and `registered` are null when they could not be read.
    List {
        /// The Sandbox manager to ask which agents are registered.
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
    },
    /// Create a worker, start it once, and add it to your active stream and forum channels.
    /// Set first_channel_only to true in the JSON input to join only its first channel.
    /// Set keep_private to true to disable default sharing in the channels it joins.
    ///
    /// Input on stdin: {"name":"…","instructions":"…","harness":"codex|claude|gemini|buzz-agent","channel_id":"<uuid>"}.
    /// The agent joins that channel and answers a welcome there. Rerun with
    /// the same --id to resume; it never creates a second identity.
    Add {
        /// Chosen before the first attempt and reused by every retry.
        #[arg(long)]
        id: Uuid,
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: String,
    },
    /// Hide one of your agents from pickers that read the relay's archive.
    /// It keeps running, posting, its channels and its registration.
    Archive {
        #[arg(long)]
        agent: PublicKey,
    },
    /// Show an archived agent of yours in pickers again.
    Unarchive {
        #[arg(long)]
        agent: PublicKey,
    },
}

pub(super) async fn dispatch(command: AgentCmd, client: &BuzzClient) -> Result<(), CliError> {
    match command {
        AgentCmd::List { manager } => {
            println!("{}", list(client, manager.as_deref()).await?);
            Ok(())
        }
        AgentCmd::Add { id, manager } => {
            let input = super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?;
            let report = add(client, &manager, id, &input, &super::team_journal_dir()?).await?;
            println!("{report}");
            outcome(&report)
        }
        AgentCmd::Archive { agent } => {
            println!("{}", set_archived(client, agent, true).await?);
            Ok(())
        }
        AgentCmd::Unarchive { agent } => {
            println!("{}", set_archived(client, agent, false).await?);
            Ok(())
        }
    }
}

/// `list`: the owner's agents, how many channels each is in, and whether
/// the relay archived it and the Sandbox manager registered it.
pub(super) async fn list(client: &BuzzClient, manager: Option<&str>) -> Result<Value, CliError> {
    let owner = client.keys().public_key();
    let mut excluded = Vec::new();
    let registered = async {
        match manager {
            Some(manager) => Some(match Manager::new(client, manager) {
                Ok(manager) => super::registered_settings::registered(&manager).await,
                Err(error) => Err(error),
            }),
            None => None,
        }
    };
    let (owned, archived, registered) = tokio::join!(
        channel_agents::owned(client, owner, Timestamp::now().as_secs(), &mut excluded),
        crate::commands::agents::fetch_archived_snapshot(client),
        registered,
    );
    let mut agents = owned?.agents;
    let mut warnings = Vec::new();
    channel_agents::count_channels(client, &mut agents, &mut warnings).await?;
    let archived: Option<HashSet<String>> = match archived {
        Ok(keys) => Some(keys.into_iter().collect()),
        Err(_) => {
            warnings.push("the relay's list of archived agents could not be read, so whether each agent is archived is unknown; refresh to retry".into());
            None
        }
    };
    let registered: Option<(HashSet<PublicKey>, bool)> = match registered {
        None => None,
        Some(Ok((keys, truncated))) => Some((keys.into_iter().collect(), !truncated)),
        Some(Err(_)) => {
            warnings.push("which agents your Sandbox manager has registered could not be read; refresh to retry".into());
            None
        }
    };
    Ok(json!({
        "owner": owner,
        "agents": agents.iter().map(|agent| json!({
            "pubkey": agent.pubkey,
            "name": agent.name,
            "channels": agent.channels,
            "archived": archived.as_ref().map(|keys| keys.contains(&agent.pubkey.to_hex())),
            "registered": match &registered {
                Some((keys, _)) if keys.contains(&agent.pubkey) => json!(true),
                Some((_, true)) => json!(false),
                _ => Value::Null,
            },
        })).collect::<Vec<_>>(),
        "warnings": warnings,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddInput {
    name: String,
    instructions: String,
    harness: String,
    channel_id: Uuid,
    #[serde(default)]
    first_channel_only: bool,
    #[serde(default)]
    keep_private: bool,
}

/// One agent to add, validated before any read or write.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Plan {
    pub name: String,
    pub instructions: String,
    pub harness: &'static str,
    pub channel: Uuid,
    pub first_channel_only: bool,
    pub keep_private: bool,
}

pub(super) fn parse_plan(input: &str) -> Result<Plan, CliError> {
    let invalid = |why: &str| {
        CliError::Usage(format!("invalid_agent_plan: {why}"))
            .before_agent_write(AddRefusal::InvalidAgentPlan)
    };
    let input: AddInput = serde_json::from_str(input)
        .map_err(|_| invalid("expected name, instructions, harness and channel_id"))?;
    let name = input.name.trim().to_owned();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(&format!(
            "use a name of 1 to {MAX_NAME_CHARS} characters without control characters"
        )));
    }
    let instructions = input.instructions.trim().to_owned();
    if instructions.len() > MAX_INSTRUCTIONS_BYTES || instructions.contains('\0') {
        return Err(invalid(&format!(
            "use instructions of at most {MAX_INSTRUCTIONS_BYTES} bytes"
        )));
    }
    // The label set is the shared runtime table's; `harness_label` returns the
    // same `&'static str` the caller passed, so the stored string is unchanged.
    let harness = AgentRuntime::from_harness_label(&input.harness)
        .and_then(|runtime| runtime.harness_label())
        .ok_or_else(|| invalid("harness must be codex, claude, gemini or buzz-agent"))?;
    Ok(Plan {
        name,
        instructions,
        harness,
        channel: input.channel_id,
        first_channel_only: input.first_channel_only,
        keep_private: input.keep_private,
    })
}

/// The journal's team key for one add.
fn team_name(id: Uuid) -> String {
    format!("agent-{id}")
}

pub(super) fn journal_path(directory: &Path, id: Uuid, relay: &str, owner: &str) -> PathBuf {
    Journal::path(directory, &team_name(id), relay, owner)
}

/// What an earlier attempt of this add saved: its identity and whether it
/// deployed. A plan with another name or channel is refused.
pub(super) fn earlier(
    journal: Option<&Journal>,
    plan: &Plan,
) -> Result<Option<(PublicKey, bool)>, CliError> {
    let Some(journal) = journal else {
        return Ok(None);
    };
    let differs = || {
        CliError::Usage("agent_add_differs: this add ID already belongs to an agent with another name or channel".into()).before_agent_write(AddRefusal::AgentAddDiffers)
    };
    if journal
        .channel_id
        .is_some_and(|channel| channel != plan.channel)
        || journal.members.iter().any(|entry| entry.name != plan.name)
    {
        return Err(differs());
    }
    match journal.members.first() {
        Some(entry) => {
            let key = PublicKey::from_hex(&entry.pubkey)
                .map_err(|_| CliError::Other("the add's journal holds an invalid key".into()))?;
            Ok(Some((key, entry.deployed)))
        }
        None => Ok(None),
    }
}

/// Whether another live (unarchived) agent of the owner already uses `name`,
/// ignoring case and surrounding space.
pub(super) fn name_taken(
    name: &str,
    agents: &[Agent],
    archived: &HashSet<String>,
    own: Option<PublicKey>,
) -> bool {
    let wanted = name.trim().to_lowercase();
    agents.iter().any(|agent| {
        Some(agent.pubkey) != own
            && !archived.contains(&agent.pubkey.to_hex())
            && agent.name.trim().to_lowercase() == wanted
    })
}

/// Refuse a channel the owner does not post in, or one that cannot hold agents.
async fn channel_ready(
    client: &BuzzClient,
    owner: PublicKey,
    channel: Uuid,
) -> Result<(), CliError> {
    let unknown = |_| {
        CliError::Other("agent_channel_unknown: the channel could not be read; retry".into())
            .before_agent_write(AddRefusal::AgentChannelUnknown)
    };
    let relay = channel_agents::relay_key(client).await.map_err(unknown)?;
    let rosters = channel_agents::index_rosters(
        channel_agents::events(
            channel_agents::strong(
                client,
                json!({"kinds":[39002],"authors":[relay],"#d":[channel]}),
            )
            .await
            .map_err(unknown)?,
            "roster",
        )
        .map_err(unknown)?,
        relay,
    )
    .map_err(unknown)?;
    let posting = match rosters.get(&channel) {
        Some(Some(roster)) => channel_agents::presence(Some(roster), &owner) == Presence::Posting,
        Some(None) => return Err(unknown(CliError::Other(String::new()))),
        None => false,
    };
    let metadata = channel_agents::strong(client, json!({"kinds":[39000],"#d":[channel]}))
        .await
        .map_err(unknown)?;
    let usable = metadata.iter().filter_map(Channel::parse).any(|parsed| {
        parsed.id == channel
            && SHARED_TYPES.contains(&parsed.channel_type.as_str())
            && !parsed.archived
    });
    if !posting || !usable {
        return Err(CliError::Usage(
            "agent_channel_ineligible: choose an active stream or forum channel you can post in"
                .into(),
        )
        .before_agent_write(AddRefusal::AgentChannelIneligible));
    }
    Ok(())
}

/// `add`: check the plan against the relay, then create and start the agent.
pub(super) async fn add(
    client: &BuzzClient,
    manager: &str,
    id: Uuid,
    input: &str,
    directory: &Path,
) -> Result<Value, CliError> {
    let plan = parse_plan(input)?;
    let owner = client.keys().public_key();
    let path = journal_path(directory, id, client.relay_url(), &owner.to_hex());
    let saved = earlier(Journal::load(&path)?.as_ref(), &plan)?;
    // A deployed add only reports again; its channel may have changed since.
    if !saved.is_some_and(|(_, deployed)| deployed) {
        let unknown = |_| {
            CliError::Other(
                "agent_names_unknown: your agents could not be read to check the name; retry"
                    .into(),
            )
            .before_agent_write(AddRefusal::AgentNamesUnknown)
        };
        let mut excluded = Vec::new();
        let owned = channel_agents::owned(client, owner, Timestamp::now().as_secs(), &mut excluded)
            .await
            .map_err(unknown)?;
        let archived: HashSet<String> = crate::commands::agents::fetch_archived_snapshot(client)
            .await
            .map_err(unknown)?
            .into_iter()
            .collect();
        if name_taken(
            &plan.name,
            &owned.agents,
            &archived,
            saved.map(|(key, _)| key),
        ) {
            return Err(CliError::Usage(
                "agent_name_taken: another of your unarchived agents already has this name".into(),
            )
            .before_agent_write(AddRefusal::AgentNameTaken));
        }
        channel_ready(client, owner, plan.channel).await?;
    }
    let manager = Manager::new(client, manager)
        .map_err(|error| error.before_agent_write(AddRefusal::InvalidManager))?;
    commit(client, &manager, id, &plan, directory).await
}

/// Create and start the agent through the team importer, seated in the
/// plan's channel and journaled under the add ID.
pub(super) async fn commit(
    client: &BuzzClient,
    manager: &Manager,
    id: Uuid,
    plan: &Plan,
    directory: &Path,
) -> Result<Value, CliError> {
    let team = Team {
        name: team_name(id),
        instructions: String::new(),
        members: vec![Member {
            name: plan.name.clone(),
            runtime: plan.harness.to_owned(),
            instructions: plan.instructions.clone(),
            model: None,
            effort: None,
            about: None,
            avatar: None,
        }],
    };
    let options = team::Options {
        adopt_journal_manager: false,
        first_channel_only: plan.first_channel_only,
        keep_private: plan.keep_private,
        channel: None,
        model: None,
        journal_dir: directory.to_owned(),
        existing_channel: Some(plan.channel),
    };
    team::import(client, manager, &team, options)
        .await
        .map_err(CliError::unconfirmed_agent_add)
}

/// Fail after reporting when the agent did not deploy, so a retry is visibly needed.
pub(super) fn outcome(report: &Value) -> Result<(), CliError> {
    if report["pending_channel_count"].as_u64().unwrap_or(0) > 0 {
        return Err(CliError::Other("some channel memberships or sharing grants are pending; check pending_channels and retry with the same --id".into()));
    }
    if report["failed"].as_array().is_none_or(Vec::is_empty) {
        return Ok(());
    }
    Err(CliError::Other(
        "the agent did not deploy; rerun `buzz paseo agent add` with the same --id to retry".into(),
    ))
}

/// Keys in the relay's archive list.
async fn archived_keys(client: &BuzzClient) -> Result<HashSet<String>, CliError> {
    crate::commands::agents::fetch_archived_snapshot(client)
        .await
        .map(|keys| keys.into_iter().collect())
        .map_err(|_| {
            CliError::Other(
                "archive_state_unknown: the relay's list of archived agents could not be read; nothing was changed"
                    .into(),
            )
        })
}

/// Which owned agent `agent` is, refusing the owner, a gateway, and any key
/// the owner does not list or whose current profile does not attest it.
pub(super) fn owned_target(
    owner: PublicKey,
    owned: &channel_agents::Owned,
    agent: PublicKey,
) -> Result<&Agent, CliError> {
    if agent == owner {
        return Err(CliError::Usage(
            "agent_is_owner: your own key cannot be archived here".into(),
        ));
    }
    if owned.gateways.contains(&agent) {
        return Err(CliError::Usage(
            "agent_is_gateway: a gateway key cannot be archived here".into(),
        ));
    }
    owned
        .agents
        .iter()
        .find(|entry| entry.pubkey == agent)
        .ok_or_else(|| {
            CliError::Usage(
                "agent_not_owned: this key is not an agent you list whose profile names you as its owner"
                    .into(),
            )
        })
}

/// Archive or unarchive one owned agent, then confirm it in the relay's list.
pub(super) async fn set_archived(
    client: &BuzzClient,
    agent: PublicKey,
    archive: bool,
) -> Result<Value, CliError> {
    let owner = client.keys().public_key();
    let mut excluded = Vec::new();
    let owned =
        channel_agents::owned(client, owner, Timestamp::now().as_secs(), &mut excluded).await?;
    let name = owned_target(owner, &owned, agent)?.name.clone();
    let report = |changed: bool| json!({"agent": agent, "name": name, "archived": archive, "changed": changed});
    let target = agent.to_hex();
    if archived_keys(client).await?.contains(&target) == archive {
        return Ok(report(false));
    }
    let auth = crate::commands::agents::resolve_auth(
        client,
        &target,
        &owner.to_hex(),
        false,
        &mut std::io::sink(),
    )
    .await?;
    let builder = if archive {
        buzz_sdk::builders::build_archive_identity_request(&target, "", None, None, auth.as_ref())
    } else {
        buzz_sdk::builders::build_unarchive_identity_request(&target, "", None, auth.as_ref())
    }
    .map_err(|error| CliError::Usage(format!("invalid archive request: {error}")))?;
    let response = client
        .submit_event(client.sign_event_unchecked(builder)?)
        .await?;
    match crate::commands::parse_write_response(&response, "archive request already stored") {
        Ok(_) | Err(CliError::Conflict(_)) => {}
        Err(error) => return Err(error),
    }
    for attempt in 0..CONFIRM_READS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if archived_keys(client).await?.contains(&target) == archive {
            return Ok(report(true));
        }
    }
    Err(CliError::Other(
        "archive_unconfirmed: the relay accepted the request, but its archive list does not show the change; refresh later"
            .into(),
    ))
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
