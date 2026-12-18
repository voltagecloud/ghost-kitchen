//! Which of the owner's agents are in which of the owner's channels, and
//! whether each one is shared with that channel.
//!
//! Every read is strong and bounded: a truncated read is an error, never a
//! shorter answer. A pair whose state cannot be read is reported as unknown
//! (`null`), never as absent. Writes touch only keys that the owner lists as
//! its agents (kind:30177) and whose current kind:0 attests this owner, never
//! the owner, a delegated gateway, or a human member.
use std::collections::{HashMap, HashSet};

use buzz_core::{
    channel::MemberRole,
    kind::{KIND_AGENT_CHANNEL_GRANT, KIND_AGENT_GATEWAY_DELEGATION, KIND_MANAGED_AGENT},
};
use buzz_sdk::{gateway::Delegation, sharing::Grant};
use nostr::{Event, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::channels::{Channel, SHARED_TYPES};
use crate::commands::grant_v2::{self, Features, Head};
use crate::{client::BuzzClient, commands::parse_write_response, error::CliError};

/// Reads fail visibly above this many events.
const READ_BOUND: u32 = 2_000;
/// Most pairs one `set` changes.
const MAX_CHANGES: usize = 128;
/// Channels the mention launcher watches for one agent.
pub(super) const LAUNCHER_CHANNELS: usize = 64;

#[derive(clap::Subcommand)]
pub(crate) enum ChannelAgentsCmd {
    /// Print your stream and forum channels, your agents, and each pair's
    /// membership and sharing as JSON.
    ///
    /// Each agent's `registered` says whether your Sandbox manager has a
    /// registration for it (null when unknown). Archived agents are listed
    /// under `excluded_agents` only; `set` still accepts them.
    Show {
        /// The Sandbox manager to ask which agents are registered.
        #[arg(long, env = "BUZZ_MANAGER_PUBKEY", hide_env_values = true)]
        manager: Option<String>,
    },
    /// Apply desired states from stdin, then print each pair's re-read state.
    ///
    /// Input: {"changes":[{"channel_id":"<uuid>","agent":"<hex>","state":"absent|private|shared"}]}.
    /// Adds before sharing and unshares before removing; removal also
    /// disables the agent's grant there.
    Set,
    /// Add only missing private memberships in a shared workspace. Same
    /// stdin as set, restricted to one channel and private states.
    JoinPrivate,
    /// Share your agents in a channel only while it is solo, then print each
    /// pair's re-read state as `set` does.
    ///
    /// A channel is solo when it is private and its members are you and
    /// otherwise only your own agents and gateways. Then only you and your
    /// other agents can invoke the shared agents. Otherwise nothing is
    /// written and `solo` is false. Rerun freely: shared agents stay shared.
    ShareSolo {
        #[arg(long)]
        channel: Uuid,
        /// One of your agents to share there; repeat for each.
        #[arg(long = "agent", required = true)]
        agents: Vec<PublicKey>,
    },
    /// Classify each of your agents in each of your channels with other
    /// people for default sharing, and print the classes as JSON.
    ///
    /// Classes: `shared`, `explicit_private` (a disabled or malformed
    /// grant), `indistinguishable` (no grant: the old default or a private
    /// choice that wrote nothing), `unknown` (a read failed or a head is
    /// ambiguous), and `out_of_scope` (solo channel, non-posting role, or an
    /// archived agent). Report only: nothing is written. Writing default
    /// grants waits for an atomic create-if-absent grant write.
    MigrateSharing,
    /// Edit who may invoke one shared agent in one channel (a person
    /// allowlist), then print the re-read state.
    ///
    /// Input: {"channel_id":"<uuid>","agent":"<hex>","action":"set|add|remove|clear","people":["<hex>"]}.
    /// `clear` takes no people and lifts the restriction. Writes grant
    /// version 2 and only when the relay advertises grant-v2; otherwise
    /// nothing is written.
    People,
}

pub(super) async fn dispatch(
    command: ChannelAgentsCmd,
    client: &BuzzClient,
) -> Result<(), CliError> {
    if client.auth_tag_owner_hex().is_some() {
        return Err(CliError::Auth(
            "channel agent changes require the owner's direct signing key".into(),
        ));
    }
    match command {
        ChannelAgentsCmd::Show { manager } => {
            println!("{}", show(client, manager.as_deref()).await?);
            Ok(())
        }
        ChannelAgentsCmd::JoinPrivate => {
            let input = super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?;
            println!("{}", join_private(client, &input).await?);
            Ok(())
        }
        ChannelAgentsCmd::Set => {
            let input = super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?;
            let report = set(client, &input).await?;
            println!("{report}");
            completed(&report)
        }
        ChannelAgentsCmd::People => {
            let input = super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?;
            let report = people(client, &input).await?;
            println!("{report}");
            if report["ok"] == true {
                Ok(())
            } else {
                Err(CliError::Other(
                    "the allowlist change did not complete; see the report".into(),
                ))
            }
        }
        ChannelAgentsCmd::ShareSolo { channel, agents } => {
            let report = share_solo(client, channel, &agents).await?;
            println!("{report}");
            completed(&report)
        }
        ChannelAgentsCmd::MigrateSharing => {
            println!("{}", migrate_sharing(client).await?);
            Ok(())
        }
    }
}

/// Fail after printing a report in which any change did not complete.
fn completed(report: &Value) -> Result<(), CliError> {
    if report["results"]
        .as_array()
        .is_some_and(|results| results.iter().all(|r| r["ok"] == true))
    {
        Ok(())
    } else {
        Err(CliError::Other(
            "some channel agent changes did not complete; see the report".into(),
        ))
    }
}

/// The three states the owner chooses between for one agent in one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Absent,
    Private,
    Shared,
}

/// The agent's entry in the relay-signed kind:39002 roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Presence {
    Absent,
    /// Listed with a role that cannot post, such as guest.
    NonPosting,
    Posting,
    Unknown,
}

/// The owner's current grant head for the pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sharing {
    /// No head, a disabled head, or a head no task can satisfy.
    Off,
    On,
    /// Ambiguous or future-dated; treated as possibly enabled.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pair {
    pub presence: Presence,
    pub sharing: Sharing,
    /// The current grant head's `created_at`, so a new head replaces it.
    pub grant_at: Option<u64>,
    /// The roster names the agent as the channel's only owner.
    pub sole_owner: bool,
}

impl Pair {
    const UNKNOWN: Self = Self {
        presence: Presence::Unknown,
        sharing: Sharing::Unknown,
        grant_at: None,
        sole_owner: false,
    };

    /// What members see; `None` when it cannot be read.
    pub(super) fn state(&self) -> Option<State> {
        match (self.presence, self.sharing) {
            (Presence::Unknown, _) => None,
            (Presence::Absent | Presence::NonPosting, _) => Some(State::Absent),
            (Presence::Posting, Sharing::Unknown) => None,
            (Presence::Posting, Sharing::On) => Some(State::Shared),
            (Presence::Posting, Sharing::Off) => Some(State::Private),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Step {
    Add,
    Share,
    Unshare,
    Remove,
}

/// Why a pair did not reach its requested state. The plugin maps each code
/// to its own wording and never shows relay text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    StateUnknown,
    IneligibleChannel,
    IneligibleAgent,
    NotChannelAdmin,
    OwnerCannotAdd,
    AgentRefusesAdditions,
    /// The agent is the channel's only owner. The relay accepts its removal
    /// but keeps it, so the CLI does not send one.
    LastOwner,
    ChannelArchived,
    GrantNeedsMembership,
    /// The relay does not advertise the feature this write needs.
    FeatureUnavailable,
    /// The pair has no grant to restrict.
    NotShared,
    InvalidPeople,
    RelayRefused,
    Unavailable,
    Unconfirmed,
}

/// The writes that move `pair` to `desired`, in order: add before share,
/// unshare before add or remove. Empty when nothing is left to do. An
/// unknown grant is disabled or re-enabled explicitly, never trusted.
pub(super) fn plan(pair: Pair, desired: State) -> Result<Vec<Step>, Reason> {
    if pair.presence == Presence::Unknown {
        return Err(Reason::StateUnknown);
    }
    let listed = pair.presence != Presence::Absent;
    let posting = pair.presence == Presence::Posting;
    let mut steps = Vec::new();
    match desired {
        State::Absent => {
            if pair.sharing != Sharing::Off {
                steps.push(Step::Unshare);
            }
            if listed {
                steps.push(Step::Remove);
            }
        }
        State::Private => {
            if pair.sharing != Sharing::Off {
                steps.push(Step::Unshare);
            }
            if !posting {
                steps.push(Step::Add);
            }
            // Record the choice as a disabled grant, so default sharing can
            // tell it from an agent that was never shared. The grant needs
            // membership, so it follows the add.
            if pair.sharing == Sharing::Off && pair.grant_at.is_none() {
                steps.push(Step::Unshare);
            }
        }
        State::Shared => {
            if !posting {
                steps.push(Step::Add);
            }
            if pair.sharing != Sharing::On {
                steps.push(Step::Share);
            }
        }
    }
    Ok(steps)
}

/// Map a refused write to a reason code from the relay's refusal text.
/// The phrases are the relay's, as `e2e_channel_agents` checks against a
/// real relay: `invalid: actor not authorized`, `invalid: only members can
/// add people in this channel`, `invalid: policy:nobody …`, `invalid:
/// channel is archived`, and `invalid agent grant: …`.
pub(super) fn refusal(step: Step, error: &CliError) -> Reason {
    let text = match error {
        CliError::Relay { body, .. } => body.as_str(),
        CliError::Other(message) | CliError::Conflict(message) => message.as_str(),
        _ => return Reason::Unavailable,
    };
    if text.contains("channel is archived") {
        Reason::ChannelArchived
    } else if text.contains("policy:") {
        Reason::AgentRefusesAdditions
    } else if text.contains("owner and agent must be channel members") {
        Reason::GrantNeedsMembership
    } else if text.contains("agent's verified owner")
        || text.contains("agent has no current profile")
    {
        // The agent's profile changed after the read.
        Reason::IneligibleAgent
    } else if text.contains("not authorized")
        || text.contains("only members can add")
        || text.contains("not a channel member")
        || text.contains("not an active member")
        || text.contains("may change")
        || text.contains("cannot add")
    {
        match step {
            Step::Remove => Reason::NotChannelAdmin,
            Step::Add => Reason::OwnerCannotAdd,
            Step::Share | Step::Unshare => Reason::GrantNeedsMembership,
        }
    } else {
        Reason::RelayRefused
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Agent {
    pub pubkey: PublicKey,
    pub name: String,
    /// Channels whose current roster lists the agent, including ones the owner is not in.
    pub channels: usize,
}

#[derive(Debug, Default)]
pub(super) struct Snapshot {
    pub owner: Option<PublicKey>,
    pub channels: Vec<Channel>,
    /// Archived channels the owner posts in. `show` names them; nothing
    /// changes there until they are unarchived.
    pub archived_channels: Vec<Channel>,
    pub agents: Vec<Agent>,
    pub pairs: HashMap<(Uuid, PublicKey), Pair>,
    pub excluded: Vec<Value>,
    pub warnings: Vec<String>,
    /// Keys the Sandbox manager listed as registered, and whether that list
    /// is complete. `None` when it was not read.
    pub registered: Option<(HashSet<PublicKey>, bool)>,
    /// Agents in the relay's NIP-IA archive. `show` leaves them out of
    /// `agents`; `set` may still change them.
    pub archived: HashSet<PublicKey>,
    /// Whether each channel is solo (`channel_members::solo`). A channel
    /// missing here is unknown; only `show` reads it.
    pub solo: HashMap<Uuid, bool>,
    /// Channels whose roster or metadata could not be read or was
    /// ambiguous. Their pairs are not listed; migration fails on any.
    pub unresolved: Vec<Uuid>,
    /// The newest grant head per pair, either version.
    pub heads: HashMap<(Uuid, PublicKey), Head>,
    /// What the relay advertises; none when unread.
    pub features: Features,
}

/// `show`: the relay state, the Sandbox manager's registrations and the
/// relay's archive, read concurrently so a slow manager does not add to a
/// slow relay.
pub(super) async fn show(client: &BuzzClient, manager: Option<&str>) -> Result<Value, CliError> {
    let registered = async {
        match manager {
            Some(manager) => Some(match super::Manager::new(client, manager) {
                Ok(manager) => super::registered_settings::registered(&manager).await,
                Err(error) => Err(error),
            }),
            None => None,
        }
    };
    let (snapshot, registered, archived) = tokio::join!(
        load(client),
        registered,
        crate::commands::agents::fetch_archived_snapshot(client)
    );
    let mut snapshot = snapshot?;
    annotate(&mut snapshot, registered, archived);
    match super::channel_members::solo_channels(client, &snapshot.channels).await {
        Ok(solo) => snapshot.solo = solo,
        Err(_) => snapshot.warnings.push(
            "who else is in your channels could not be read, so whether only you and your agents are in each one is unknown; refresh to retry".into(),
        ),
    }
    Ok(snapshot.to_json())
}

/// Add what `show` reads besides the relay state: which agents the Sandbox
/// manager has registered, and which the relay has archived. A failed read
/// leaves every agent listed together, with a warning; it never marks an
/// agent unregistered or hides it.
pub(super) fn annotate(
    snapshot: &mut Snapshot,
    registered: Option<Result<(Vec<PublicKey>, bool), CliError>>,
    archived: Result<Vec<String>, CliError>,
) {
    match registered {
        None => {}
        Some(Ok((keys, truncated))) => {
            if truncated {
                snapshot.warnings.push(
                    "your Sandbox manager has more registrations than it lists, so agents it did not list are shown with the registered ones".into(),
                );
            }
            snapshot.registered = Some((keys.into_iter().collect(), !truncated));
        }
        Some(Err(_)) => snapshot.warnings.push(
            "which agents your Sandbox manager has registered could not be read, so all agents are listed together; refresh to retry".into(),
        ),
    }
    match archived {
        Ok(keys) => {
            let keys: HashSet<String> = keys.into_iter().collect();
            snapshot.archived = snapshot
                .agents
                .iter()
                .map(|agent| agent.pubkey)
                .filter(|key| keys.contains(&key.to_hex()))
                .collect();
        }
        Err(_) => snapshot.warnings.push(
            "the relay's list of archived agents could not be read, so archived agents may be listed; refresh to retry".into(),
        ),
    }
}

impl Snapshot {
    pub(super) fn pair(&self, channel: Uuid, agent: PublicKey) -> Pair {
        self.pairs
            .get(&(channel, agent))
            .copied()
            .unwrap_or(Pair::UNKNOWN)
    }

    /// `pairs` lists every pair that is listed, shared or unknown; any other
    /// pair of a listed channel and agent is known absent and unshared. This
    /// keeps the output small enough for the plugin's bounded reader.
    pub(super) fn to_json(&self) -> Value {
        let (listed, archived): (Vec<&Agent>, Vec<&Agent>) = self
            .agents
            .iter()
            .partition(|agent| !self.archived.contains(&agent.pubkey));
        let mut pairs = Vec::new();
        for channel in &self.channels {
            for agent in &listed {
                let pair = self.pair(channel.id, agent.pubkey);
                if pair.presence == Presence::Absent && pair.sharing == Sharing::Off {
                    continue;
                }
                pairs.push(json!({
                    "channel_id": channel.id,
                    "agent": agent.pubkey,
                    "member": match pair.presence {
                        Presence::Unknown => Value::Null,
                        presence => json!(presence == Presence::Posting),
                    },
                    "listed": match pair.presence {
                        Presence::Unknown => Value::Null,
                        presence => json!(presence != Presence::Absent),
                    },
                    "shared": match pair.sharing {
                        Sharing::Unknown => Value::Null,
                        sharing => json!(sharing == Sharing::On),
                    },
                    "state": pair.state(),
                    // Null without a restriction (everyone who may post).
                    "people": self.heads.get(&(channel.id, agent.pubkey)).and_then(|h| h.people.clone()),
                }));
            }
        }
        let registered = |key: &PublicKey| match &self.registered {
            Some((keys, _)) if keys.contains(key) => json!(true),
            Some((_, true)) => json!(false),
            _ => Value::Null,
        };
        let mut excluded = self.excluded.clone();
        excluded.extend(archived.iter().map(|agent| {
            json!({
                "pubkey": agent.pubkey, "reason": "archived",
                "name": agent.name, "channels": agent.channels,
            })
        }));
        json!({
            "owner": self.owner,
            "channels": self.channels.iter().map(|channel| json!({
                "channel_id": channel.id, "name": channel.name,
                "type": channel.channel_type, "private": channel.private,
                // Null when unknown.
                "solo": self.solo.get(&channel.id),
            })).collect::<Vec<_>>(),
            "agents": listed.iter().map(|agent| json!({
                "pubkey": agent.pubkey, "name": agent.name, "channels": agent.channels,
                "registered": registered(&agent.pubkey),
            })).collect::<Vec<_>>(),
            "pairs": pairs,
            "archived_channels": self.archived_channels.iter().map(|channel| json!({
                "channel_id": channel.id, "name": channel.name,
            })).collect::<Vec<_>>(),
            "excluded_agents": excluded,
            "features": self.features.to_json(),
            "warnings": self.warnings,
        })
    }
}

pub(super) async fn relay_key(client: &BuzzClient) -> Result<PublicKey, CliError> {
    let info: Value = serde_json::from_str(&client.get_public("/").await?)
        .map_err(|e| CliError::Other(format!("invalid relay info: {e}")))?;
    info["self"]
        .as_str()
        .and_then(|key| PublicKey::parse(key).ok())
        .ok_or_else(|| CliError::Other("relay info missing valid self key".into()))
}

pub(super) async fn strong(client: &BuzzClient, mut filter: Value) -> Result<Vec<Value>, CliError> {
    filter["consistency"] = json!("strong");
    client.query_all_bounded(filter, READ_BOUND).await
}

pub(super) fn events(values: Vec<Value>, what: &str) -> Result<Vec<Event>, CliError> {
    values
        .into_iter()
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|e| CliError::Other(format!("invalid {what} event: {e}")))
        })
        .collect()
}

/// Current rosters by channel; `None` marks a channel with more than one.
/// Every roster must be relay-signed: anything else fails the whole read.
pub(super) fn index_rosters(
    rosters: Vec<Event>,
    relay: PublicKey,
) -> Result<HashMap<Uuid, Option<Event>>, CliError> {
    let mut index: HashMap<Uuid, Option<Event>> = HashMap::new();
    for event in rosters {
        if event.pubkey != relay || event.kind.as_u16() != 39002 || event.verify().is_err() {
            return Err(CliError::Other("untrusted current roster".into()));
        }
        let Some(channel) = event
            .tags
            .identifier()
            .and_then(|d| Uuid::parse_str(d).ok())
        else {
            continue;
        };
        index
            .entry(channel)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(event));
    }
    Ok(index)
}

/// The key's entry in a roster, if the roster is known.
pub(super) fn presence(roster: Option<&Event>, key: &PublicKey) -> Presence {
    let Some(roster) = roster else {
        return Presence::Unknown;
    };
    let key = key.to_hex();
    let entries: Vec<_> = roster
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().is_some_and(|p| p == "p") && tag.get(1) == Some(&key))
        .collect();
    match entries.as_slice() {
        [] => Presence::Absent,
        [entry] => match entry
            .get(3)
            .and_then(|role| role.parse::<MemberRole>().ok())
        {
            Some(role) if role.can_post() => Presence::Posting,
            Some(_) => Presence::NonPosting,
            None => Presence::Unknown,
        },
        _ => Presence::Unknown,
    }
}

/// Whether the roster's only `owner` entry is `key`.
pub(super) fn sole_owner(roster: Option<&Event>, key: &PublicKey) -> bool {
    let key = key.to_hex();
    let mut owners = roster.into_iter().flat_map(|roster| {
        roster.tags.iter().map(|tag| tag.as_slice()).filter(|tag| {
            tag.first().is_some_and(|p| p == "p") && tag.get(3).is_some_and(|role| role == "owner")
        })
    });
    matches!(owners.next(), Some(entry) if entry.get(1) == Some(&key)) && owners.next().is_none()
}

/// Grant heads by pair. Duplicate or future-dated enabled heads are unknown,
/// so a change rewrites them; malformed heads deny tasks, so they are off.
pub(super) fn index_grants(
    grants: Vec<Event>,
    owner: PublicKey,
    now: u64,
) -> HashMap<(Uuid, PublicKey), (Sharing, u64)> {
    let mut index: HashMap<(Uuid, PublicKey), (Sharing, u64)> = HashMap::new();
    for event in grants {
        if event.pubkey != owner {
            continue;
        }
        let Some((agent, channel)) = event.tags.identifier().and_then(|d| {
            let (agent, channel) = d.split_once(':')?;
            Some((
                PublicKey::from_hex(agent).ok()?,
                Uuid::parse_str(channel).ok()?,
            ))
        }) else {
            continue;
        };
        let at = event.created_at.as_secs();
        // A future-dated head, enabled or not, may be replaced by nothing
        // the owner writes now, so its effect is unknown.
        let sharing = match grant_v2::parse_head(&event) {
            _ if at > now.saturating_add(60) => Sharing::Unknown,
            Some(grant) if grant.agent == agent && grant.channel == channel && grant.enabled => {
                Sharing::On
            }
            _ => Sharing::Off,
        };
        index
            .entry((channel, agent))
            .and_modify(|(seen, seen_at)| {
                *seen = Sharing::Unknown;
                *seen_at = (*seen_at).max(at);
            })
            .or_insert((sharing, at));
    }
    index
}

/// The newest well-formed head per pair, either version, signed by `owner`.
pub(super) fn index_heads(grants: &[Event], owner: PublicKey) -> HashMap<(Uuid, PublicKey), Head> {
    let mut newest: HashMap<(Uuid, PublicKey), (&Event, Head)> = HashMap::new();
    for event in grants.iter().filter(|event| event.pubkey == owner) {
        let Some(head) = grant_v2::parse_head(event) else {
            continue;
        };
        if event.tags.identifier() != Some(&Grant::coordinate(head.agent, head.channel)) {
            continue;
        }
        let key = (head.channel, head.agent);
        let newer = newest
            .get(&key)
            .is_none_or(|(seen, _)| (event.created_at, event.id) > (seen.created_at, seen.id));
        if newer {
            newest.insert(key, (event, head));
        }
    }
    newest
        .into_iter()
        .map(|(key, (_, head))| (key, head))
        .collect()
}

/// Read the owner's channels, agents, rosters and grants.
pub(super) async fn load(client: &BuzzClient) -> Result<Snapshot, CliError> {
    let owner = client.keys().public_key();
    let relay = relay_key(client).await?;
    let now = Timestamp::now().as_secs();
    let mut snapshot = Snapshot {
        owner: Some(owner),
        features: Features::fetch(client).await,
        ..Snapshot::default()
    };

    let rosters = index_rosters(
        events(
            strong(
                client,
                json!({"kinds":[39002],"authors":[relay],"#p":[owner]}),
            )
            .await?,
            "roster",
        )?,
        relay,
    )?;
    let ids: Vec<Uuid> = rosters
        .iter()
        .filter(|(_, roster)| presence(roster.as_ref(), &owner) == Presence::Posting)
        .map(|(id, _)| *id)
        .collect();
    let mut unread: Vec<Uuid> = rosters
        .iter()
        .filter(|(_, roster)| roster.is_none())
        .map(|(id, _)| *id)
        .collect();
    unread.sort();
    for channel in unread {
        snapshot.unresolved.push(channel);
        snapshot.warnings.push(format!(
            "the membership of channel {channel} could not be read, so it is not listed; refresh to retry"
        ));
    }
    if !ids.is_empty() {
        let mut seen = HashSet::new();
        let mut described = HashSet::new();
        for channel in strong(client, json!({"kinds":[39000],"#d":ids}))
            .await?
            .iter()
            .filter_map(Channel::parse)
        {
            if ids.contains(&channel.id) {
                described.insert(channel.id);
            }
            if ids.contains(&channel.id)
                && SHARED_TYPES.contains(&channel.channel_type.as_str())
                && seen.insert(channel.id)
            {
                if channel.archived {
                    snapshot.archived_channels.push(channel);
                } else {
                    snapshot.channels.push(channel);
                }
            }
        }
        for channels in [&mut snapshot.channels, &mut snapshot.archived_channels] {
            channels.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        }
        // A roster with no readable metadata is not a known channel type.
        // Other types are left out on purpose; only a missing read is unresolved.
        snapshot
            .unresolved
            .extend(ids.iter().filter(|id| !described.contains(*id)).copied());
    }

    snapshot.agents = owned(client, owner, now, &mut snapshot.excluded)
        .await?
        .agents;

    count_channels_with(client, relay, &mut snapshot.agents, &mut snapshot.warnings).await?;

    if !snapshot.channels.is_empty() && !snapshot.agents.is_empty() {
        let channel_ids: Vec<Uuid> = snapshot.channels.iter().map(|channel| channel.id).collect();
        let grant_events = events(
            strong(
                client,
                json!({"kinds":[KIND_AGENT_CHANNEL_GRANT],"authors":[owner],"#h":channel_ids}),
            )
            .await?,
            "grant",
        )?;
        snapshot.heads = index_heads(&grant_events, owner);
        let grants = index_grants(grant_events, owner, now);
        for channel in &snapshot.channels {
            for agent in &snapshot.agents {
                let (sharing, at) = grants
                    .get(&(channel.id, agent.pubkey))
                    .map_or((Sharing::Off, None), |(sharing, at)| (*sharing, Some(*at)));
                let roster = rosters.get(&channel.id).and_then(Option::as_ref);
                snapshot.pairs.insert(
                    (channel.id, agent.pubkey),
                    Pair {
                        presence: presence(roster, &agent.pubkey),
                        sharing,
                        grant_at: at,
                        sole_owner: sole_owner(roster, &agent.pubkey),
                    },
                );
            }
        }
    }
    // Archived channels: presence only, so migration can report placed
    // agents there as out of scope. Nothing writes to them.
    for channel in &snapshot.archived_channels {
        let roster = rosters.get(&channel.id).and_then(Option::as_ref);
        for agent in &snapshot.agents {
            snapshot.pairs.insert(
                (channel.id, agent.pubkey),
                Pair {
                    presence: presence(roster, &agent.pubkey),
                    ..Pair::UNKNOWN
                },
            );
        }
    }
    Ok(snapshot)
}

/// Set each agent's `channels` from the relay-signed rosters that list it.
pub(super) async fn count_channels(
    client: &BuzzClient,
    agents: &mut [Agent],
    warnings: &mut Vec<String>,
) -> Result<(), CliError> {
    if agents.is_empty() {
        return Ok(());
    }
    let relay = relay_key(client).await?;
    count_channels_with(client, relay, agents, warnings).await
}

async fn count_channels_with(
    client: &BuzzClient,
    relay: PublicKey,
    agents: &mut [Agent],
    warnings: &mut Vec<String>,
) -> Result<(), CliError> {
    if agents.is_empty() {
        return Ok(());
    }
    let keys: Vec<PublicKey> = agents.iter().map(|agent| agent.pubkey).collect();
    let listed = index_rosters(
        events(
            strong(client, json!({"kinds":[39002],"authors":[relay],"#p":keys})).await?,
            "roster",
        )?,
        relay,
    )?;
    for agent in agents {
        agent.channels = listed
            .values()
            .filter(|roster| presence(roster.as_ref(), &agent.pubkey) != Presence::Absent)
            .count();
        if agent.channels > LAUNCHER_CHANNELS {
            warnings.push(format!(
                "{} ({}) belongs to {} channels; the mention launcher watches at most {LAUNCHER_CHANNELS} and stops launching it until it belongs to {LAUNCHER_CHANNELS} or fewer",
                agent.name,
                &agent.pubkey.to_hex()[..8],
                agent.channels
            ));
        }
    }
    Ok(())
}

/// The owner's agents and gateways.
pub(super) struct Owned {
    /// Keys the owner lists (kind:30177) that are neither the owner nor a
    /// gateway, whose newest kind:0 attests the owner.
    pub agents: Vec<Agent>,
    /// Every key the owner ever delegated to as a gateway, live or not.
    pub gateways: HashSet<PublicKey>,
}

/// Read the owner's agents; listed keys that fail verification go to `excluded`.
pub(super) async fn owned(
    client: &BuzzClient,
    owner: PublicKey,
    now: u64,
    excluded: &mut Vec<Value>,
) -> Result<Owned, CliError> {
    // Every key the owner ever delegated to, live or not, is a gateway.
    let gateways: HashSet<PublicKey> = events(
        strong(
            client,
            json!({"kinds":[KIND_AGENT_GATEWAY_DELEGATION],"authors":[owner]}),
        )
        .await?,
        "gateway delegation",
    )?
    .iter()
    .filter(|head| head.pubkey == owner)
    .filter_map(|head| Delegation::parse(head).ok())
    .map(|(delegation, _)| delegation.gateway)
    .collect();
    let mut candidates = HashSet::new();
    for listing in events(
        strong(
            client,
            json!({"kinds":[KIND_MANAGED_AGENT],"authors":[owner]}),
        )
        .await?,
        "agent listing",
    )? {
        if listing.pubkey != owner
            || listing.kind.as_u16() as u32 != KIND_MANAGED_AGENT
            || listing.verify().is_err()
        {
            continue;
        }
        if let Some(key) = listing
            .tags
            .identifier()
            .and_then(|d| PublicKey::from_hex(d).ok())
        {
            if key != owner && !gateways.contains(&key) {
                candidates.insert(key);
            }
        }
    }
    let agents = verified_agents(client, owner, &candidates, now, excluded).await?;
    Ok(Owned { agents, gateways })
}

/// Keep candidates whose newest kind:0 attests `owner`; report the rest.
async fn verified_agents(
    client: &BuzzClient,
    owner: PublicKey,
    candidates: &HashSet<PublicKey>,
    now: u64,
    excluded: &mut Vec<Value>,
) -> Result<Vec<Agent>, CliError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut newest: HashMap<PublicKey, Event> = HashMap::new();
    for profile in events(
        strong(client, json!({"kinds":[0],"authors":candidates})).await?,
        "agent profile",
    )? {
        if profile.kind.as_u16() != 0 || !candidates.contains(&profile.pubkey) {
            continue;
        }
        let replace = newest.get(&profile.pubkey).is_none_or(|current| {
            profile
                .created_at
                .cmp(&current.created_at)
                .then_with(|| current.id.cmp(&profile.id))
                .is_gt()
        });
        if replace {
            newest.insert(profile.pubkey, profile);
        }
    }
    let mut agents = Vec::new();
    let mut keys: Vec<_> = candidates.iter().copied().collect();
    keys.sort_by_key(PublicKey::to_hex);
    for key in keys {
        let Some(profile) = newest.get(&key) else {
            excluded.push(json!({"pubkey": key, "reason": "no_profile"}));
            continue;
        };
        if buzz_sdk::sharing::profile_owner(profile, now).ok() != Some(owner) {
            excluded.push(json!({"pubkey": key, "reason": "not_attested"}));
            continue;
        }
        agents.push(Agent {
            pubkey: key,
            name: super::speakers::name(profile)
                .unwrap_or_else(|| format!("Agent {}", &key.to_hex()[..8])),
            channels: 0,
        });
    }
    agents.sort_by(|a, b| a.name.cmp(&b.name).then(a.pubkey.cmp(&b.pubkey)));
    Ok(agents)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetInput {
    changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    channel_id: Uuid,
    agent: String,
    state: State,
}

pub(super) fn parse_changes(input: &str) -> Result<Vec<(Uuid, PublicKey, State)>, CliError> {
    let input: SetInput = serde_json::from_str(input)
        .map_err(|e| CliError::Usage(format!("invalid channel agent changes: {e}")))?;
    if input.changes.is_empty() || input.changes.len() > MAX_CHANGES {
        return Err(CliError::Usage(format!(
            "give between 1 and {MAX_CHANGES} channel agent changes"
        )));
    }
    let mut seen = HashSet::new();
    input
        .changes
        .into_iter()
        .map(|change| {
            if change.agent.len() != 64
                || !change
                    .agent
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(CliError::Usage(
                    "agent must be 64 lowercase hex characters".into(),
                ));
            }
            let agent = PublicKey::from_hex(&change.agent)
                .map_err(|e| CliError::Usage(format!("invalid agent key: {e}")))?;
            if !seen.insert((change.channel_id, agent)) {
                return Err(CliError::Usage(
                    "each channel and agent pair may appear once".into(),
                ));
            }
            Ok((change.channel_id, agent, change.state))
        })
        .collect()
}

/// Sign and publish a grant head newer than `after`, so it replaces the
/// current one.
async fn write_grant(
    client: &BuzzClient,
    builder: nostr::EventBuilder,
    after: Option<u64>,
) -> Result<(), CliError> {
    let now = Timestamp::now().as_secs();
    let at = after.map_or(now, |at| at.saturating_add(1).max(now));
    let builder = builder.custom_created_at(Timestamp::from(at));
    let response = client.submit_event(client.sign_event(builder)?).await?;
    parse_write_response(&response, "sharing changed concurrently; rerun")?;
    Ok(())
}

/// Initialize sharing for a newly joined worker. Any existing owner decision,
/// including a revocation made before a retry, takes precedence. The default
/// grant is written create-only, and only when the relay advertises
/// grant-create-only; otherwise nothing is written and the agent stays private.
pub(super) async fn share_new_worker(
    client: &BuzzClient,
    channel: Uuid,
    agent: PublicKey,
) -> Result<bool, CliError> {
    let heads = events(
        strong(
            client,
            json!({
                "kinds": [KIND_AGENT_CHANNEL_GRANT],
                "authors": [client.keys().public_key()],
                "#h": [channel],
                "#d": [Grant::coordinate(agent, channel)],
                "limit": 1,
            }),
        )
        .await?,
        "sharing grant",
    )?;
    match heads.as_slice() {
        [] => {
            if !Features::fetch(client).await.grant_create_only {
                eprintln!("{}", grant_v2::NEEDS_CREATE_ONLY);
                return Ok(false);
            }
            write_grant(
                client,
                grant_v2::build_guarded_default(agent, channel)?,
                None,
            )
            .await?;
            Ok(true)
        }
        [head] if head.pubkey == client.keys().public_key() => grant_v2::parse_head(head)
            .filter(|grant| grant.channel == channel && grant.agent == agent)
            .map(|grant| grant.enabled)
            .ok_or_else(|| CliError::Other("invalid current sharing grant".into())),
        _ => Err(CliError::Other("sharing grant could not be read".into())),
    }
}

/// Run one pair's planned writes, stopping at the first refusal so the
/// remaining order still holds.
async fn apply(
    client: &BuzzClient,
    before: &Snapshot,
    channel: Uuid,
    agent: PublicKey,
    desired: State,
) -> (Vec<Step>, Vec<Step>, Option<(Reason, String)>) {
    if !before.channels.iter().any(|c| c.id == channel) {
        return (
            vec![],
            vec![],
            Some((
                Reason::IneligibleChannel,
                "not one of your active stream or forum channels".into(),
            )),
        );
    }
    if !before.agents.iter().any(|a| a.pubkey == agent) {
        return (
            vec![],
            vec![],
            Some((
                Reason::IneligibleAgent,
                "not an agent whose profile attests you as owner".into(),
            )),
        );
    }
    let pair = before.pair(channel, agent);
    let steps = match plan(pair, desired) {
        Ok(steps) => steps,
        Err(reason) => {
            return (
                vec![],
                vec![],
                Some((reason, "current state could not be read".into())),
            )
        }
    };
    let mut done = Vec::new();
    for step in &steps {
        if *step == Step::Remove && pair.sole_owner {
            return (
                steps,
                done,
                Some((
                    Reason::LastOwner,
                    "the agent is the channel's only owner".into(),
                )),
            );
        }
        let result = match step {
            Step::Add => super::channels::add_member(client, channel, &agent.to_hex()).await,
            Step::Remove => super::channels::remove_member(client, channel, &agent.to_hex()).await,
            Step::Share | Step::Unshare => {
                match grant_v2::replacement(
                    before.features,
                    before.heads.get(&(channel, agent)),
                    agent,
                    channel,
                    *step == Step::Share,
                    None,
                ) {
                    Ok(builder) => write_grant(client, builder, pair.grant_at).await,
                    Err(error) => {
                        return (
                            steps,
                            done,
                            Some((Reason::FeatureUnavailable, error.to_string())),
                        )
                    }
                }
            }
        };
        if let Err(error) = result {
            let reason = refusal(*step, &error);
            return (steps, done, Some((reason, error.to_string())));
        }
        done.push(*step);
    }
    (steps, done, None)
}

// The ordinary private-state planner can disable or create a grant.
// Joining a workspace must never do either, even if sharing changed.
fn missing_private(pair: Pair) -> bool {
    pair.presence == Presence::Absent && pair.sharing == Sharing::Off
}

fn explicitly_rejected(response: &str) -> bool {
    serde_json::from_str::<Value>(response).is_ok_and(|value| value["accepted"] == false)
}

async fn join_private(client: &BuzzClient, input: &str) -> Result<Value, CliError> {
    let changes = parse_changes(input)?;
    let channel = changes[0].0;
    if changes
        .iter()
        .any(|(id, _, state)| *id != channel || *state != State::Private)
    {
        return Err(CliError::Usage(
            "expected private additions in one workspace".into(),
        ));
    }
    let owner = client.keys().public_key();
    // Until a submission starts, a failed read leaves the entire unattempted
    // suffix retryable. Never replay an accepted or ambiguous submission.
    let requested: Vec<_> = changes.iter().map(|(_, agent, _)| *agent).collect();
    let mut retry = requested.clone();
    let Ok(before) = load(client).await else {
        return Ok(json!({"retry": retry, "confirmed": 0}));
    };
    if before.unresolved.contains(&channel) {
        return Ok(json!({"retry": retry, "confirmed": 0}));
    }
    if !before.channels.iter().any(|c| c.id == channel) {
        return Err(CliError::Auth("active posting membership required".into()));
    }
    let Ok(archived) = crate::commands::agents::fetch_archived_snapshot_with(client, true).await
    else {
        return Ok(json!({"retry": retry, "confirmed": 0}));
    };
    let mut attempted = Vec::new();
    for (_, agent, _) in changes {
        if before.pair(channel, agent).state().is_none() {
            continue;
        }
        if !before.agents.iter().any(|a| a.pubkey == agent)
            || archived.contains(&agent.to_hex())
            || !missing_private(before.pair(channel, agent))
        {
            retry.retain(|key| *key != agent);
            continue;
        }
        if !matches!(
            super::workspace_membership::posting_member(client, channel, owner).await,
            Ok(true)
        ) {
            break;
        }
        match super::workspace_membership::roster_role(client, channel, agent).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                retry.retain(|key| *key != agent);
                continue;
            }
            Err(_) => break,
        }
        attempted.push(agent);
        // Preserve the raw acknowledgement. The general write parser also
        // reports a malformed acknowledgement as a refusal.
        let builder = buzz_sdk::build_add_member(
            channel,
            &agent.to_hex(),
            Some(buzz_sdk::MemberRole::Member),
        )
        .map_err(|error| CliError::Other(error.to_string()))?;
        let event = client.sign_event(super::super::unique_write(builder)?)?;
        // Send once. A second connection failure could hide a lost response
        // to an already committed add and make it appear safe to replay.
        let rejected = match client.post_json_once_authed("/events", &json!(event)).await {
            Ok(raw) => explicitly_rejected(&raw),
            Err(CliError::Relay {
                status: 400 | 401 | 403 | 404 | 422 | 429,
                ..
            }) => true,
            Err(CliError::Network(error)) => error.is_connect(),
            // A timeout, lost acknowledgement or server error may follow a committed add.
            Err(_) => false,
        };
        if !rejected {
            retry.retain(|key| *key != agent);
        }
    }
    let after = load(client).await;
    if let Ok(snapshot) = &after {
        retry.retain(|agent| {
            let pair = snapshot.pair(channel, *agent);
            pair.state().is_none() || missing_private(pair)
        });
    }
    let unconfirmed: Vec<_> = requested
        .iter()
        .filter(|agent| {
            let confirmed = attempted.contains(agent)
                && after.as_ref().is_ok_and(|snapshot| {
                    snapshot.pair(channel, **agent).state() == Some(State::Private)
                });
            !retry.contains(agent) && !confirmed
        })
        .copied()
        .collect();
    let confirmed = requested.len() - retry.len() - unconfirmed.len();
    Ok(json!({"retry": retry, "confirmed": confirmed, "unconfirmed": unconfirmed}))
}

pub(super) async fn set(client: &BuzzClient, input: &str) -> Result<Value, CliError> {
    let changes = parse_changes(input)?;
    let before = load(client).await?;
    let mut outcomes = Vec::new();
    for (channel, agent, desired) in &changes {
        outcomes.push(apply(client, &before, *channel, *agent, *desired).await);
    }
    let after = load(client).await;
    let mut warnings = before.warnings.clone();
    if let Err(error) = &after {
        warnings.push(format!("changes could not be re-read: {error}"));
    }
    let results: Vec<Value> = changes
        .iter()
        .zip(outcomes)
        .map(|((channel, agent, desired), (steps, done, failure))| {
            let confirmed = after
                .as_ref()
                .ok()
                .map(|after| after.pair(*channel, *agent));
            let ok = confirmed
                .is_some_and(|pair| plan(pair, *desired).is_ok_and(|left| left.is_empty()));
            // The re-read is authoritative: a refused write whose state was
            // reached anyway is done, and an accepted one not seen is not.
            let (reason, detail) = match failure {
                _ if ok => (None, None),
                Some((reason, detail)) => (Some(reason), Some(detail)),
                None => (Some(Reason::Unconfirmed), None),
            };
            json!({
                "channel_id": channel, "agent": agent, "requested": desired,
                "steps": steps, "completed": done,
                "confirmed": confirmed.and_then(|pair| pair.state()),
                "ok": ok, "reason": reason, "detail": detail,
            })
        })
        .collect();
    Ok(json!({
        "results": results,
        "snapshot": after.ok().map(|after| after.to_json()),
        "warnings": warnings,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeopleInput {
    channel_id: Uuid,
    agent: PublicKey,
    action: PeopleAction,
    #[serde(default)]
    people: Vec<PublicKey>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PeopleAction {
    Set,
    Add,
    Remove,
    Clear,
}

/// The allowlist after `action`, or `None` for no restriction. `current` is
/// the head's list; add and remove on no list start from empty.
fn next_people(
    action: PeopleAction,
    current: Option<&[PublicKey]>,
    given: Vec<PublicKey>,
) -> Option<Vec<PublicKey>> {
    let base: Vec<PublicKey> = current.map(<[_]>::to_vec).unwrap_or_default();
    match action {
        PeopleAction::Clear => None,
        PeopleAction::Set => Some(grant_v2::normalize(given)),
        PeopleAction::Add => Some(grant_v2::normalize([base, given].concat())),
        PeopleAction::Remove => Some(grant_v2::normalize(
            base.into_iter()
                .filter(|key| !given.contains(key))
                .collect(),
        )),
    }
}

fn people_report(
    channel: Uuid,
    agent: PublicKey,
    outcome: (bool, Option<Reason>, Option<String>),
    people: Option<&Vec<PublicKey>>,
    features: Features,
) -> Value {
    json!({
        "channel_id": channel, "agent": agent, "ok": outcome.0,
        "reason": outcome.1, "detail": outcome.2, "people": people,
        "features": features.to_json(),
    })
}

/// `people`: edit one agent's person allowlist in one channel. The pair must
/// be one of the owner's attested agents in an eligible channel. Writes
/// grant version 2, only while the relay advertises grant-v2; otherwise
/// nothing is written.
pub(super) async fn people(client: &BuzzClient, input: &str) -> Result<Value, CliError> {
    let input: PeopleInput = serde_json::from_str(input)
        .map_err(|e| CliError::Usage(format!("invalid allowlist change: {e}")))?;
    let (channel, agent) = (input.channel_id, input.agent);
    let owner = client.keys().public_key();
    let features = Features::fetch(client).await;
    let fail = |reason: Reason, detail: &str, people: Option<&Vec<PublicKey>>| {
        Ok(people_report(
            channel,
            agent,
            (false, Some(reason), Some(detail.into())),
            people,
            features,
        ))
    };
    if !features.grant_v2 {
        return fail(Reason::FeatureUnavailable, grant_v2::NEEDS_V2, None);
    }
    if input.action == PeopleAction::Clear && !input.people.is_empty() {
        return Err(CliError::Usage("clear takes no people".into()));
    }
    if input.people.len() > grant_v2::MAX_PEOPLE {
        return Err(CliError::Usage("give at most 64 people".into()));
    }
    let before = load(client).await?;
    if !before.channels.iter().any(|c| c.id == channel) {
        return fail(
            Reason::IneligibleChannel,
            "not one of your active stream or forum channels",
            None,
        );
    }
    if !before.agents.iter().any(|a| a.pubkey == agent) {
        return fail(
            Reason::IneligibleAgent,
            "not an agent whose profile attests you as owner",
            None,
        );
    }
    let pair = before.pair(channel, agent);
    let head = before.heads.get(&(channel, agent));
    let current = head.and_then(|h| h.people.clone());
    let next = next_people(input.action, current.as_deref(), input.people.clone());
    if let Some(next) = &next {
        if grant_v2::validate_people(next, owner, agent).is_err() {
            return fail(
                Reason::InvalidPeople,
                "people exclude the owner and the agent, and hold at most 64",
                current.as_ref(),
            );
        }
    }
    if next == current {
        return Ok(people_report(
            channel,
            agent,
            (true, None, None),
            current.as_ref(),
            features,
        ));
    }
    // A restriction needs a head to restrict. Clearing needs only the head.
    if next.is_some() && head.is_none() {
        return fail(
            Reason::NotShared,
            "share the agent in this channel first",
            None,
        );
    }
    if pair.sharing == Sharing::Unknown {
        return fail(
            Reason::StateUnknown,
            "the current grant could not be read",
            None,
        );
    }
    let enabled = pair.sharing == Sharing::On;
    let builder =
        match grant_v2::replacement(features, head, agent, channel, enabled, Some(next.clone())) {
            Ok(builder) => builder,
            Err(error) => return fail(Reason::FeatureUnavailable, &error.to_string(), None),
        };
    let wrote = write_grant(client, builder, pair.grant_at).await;
    let after = load(client).await?;
    let confirmed = after
        .heads
        .get(&(channel, agent))
        .and_then(|h| h.people.clone());
    let ok = confirmed == next;
    let (reason, detail) = match (&wrote, ok) {
        (_, true) => (None, None),
        (Err(error), false) => (Some(refusal(Step::Share, error)), Some(error.to_string())),
        (Ok(()), false) => (Some(Reason::Unconfirmed), None),
    };
    Ok(people_report(
        channel,
        agent,
        (ok, reason, detail),
        confirmed.as_ref(),
        features,
    ))
}

/// `share-solo`: `set` every agent to shared in `channel`, but only after a
/// fresh read finds the channel solo. The report adds `channel_id` and
/// `solo`; it leaves out `set`'s snapshot, which callers re-read with `show`.
pub(super) async fn share_solo(
    client: &BuzzClient,
    channel: Uuid,
    agents: &[PublicKey],
) -> Result<Value, CliError> {
    let agents: Vec<PublicKey> = agents
        .iter()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if agents.len() > MAX_CHANGES {
        return Err(CliError::Usage(format!(
            "give at most {MAX_CHANGES} agents"
        )));
    }
    let metadata: Vec<Channel> = strong(client, json!({"kinds":[39000],"#d":[channel]}))
        .await?
        .iter()
        .filter_map(Channel::parse)
        .filter(|found| found.id == channel)
        .collect();
    let [target] = metadata.as_slice() else {
        return Err(CliError::Other(
            "solo_unknown: the channel could not be read; nothing was shared".into(),
        ));
    };
    if !SHARED_TYPES.contains(&target.channel_type.as_str()) || target.archived {
        return Err(CliError::Usage(
            "ineligible_channel: not an active stream or forum channel; nothing was shared".into(),
        ));
    }
    let solo = super::channel_members::solo_channels(client, std::slice::from_ref(target))
        .await
        .ok()
        .and_then(|solo| solo.get(&channel).copied())
        .ok_or_else(|| {
            CliError::Other(
                "solo_unknown: who is in the channel could not be read; nothing was shared".into(),
            )
        })?;
    if !solo {
        return Ok(json!({"channel_id": channel, "solo": false, "results": [], "warnings": []}));
    }
    let changes: Vec<Value> = agents
        .iter()
        .map(|agent| json!({"channel_id": channel, "agent": agent.to_hex(), "state": "shared"}))
        .collect();
    let mut report = set(client, &json!({ "changes": changes }).to_string()).await?;
    if let Some(fields) = report.as_object_mut() {
        fields.remove("snapshot");
        fields.insert("channel_id".into(), json!(channel));
        fields.insert("solo".into(), json!(true));
    }
    Ok(report)
}

/// How default sharing treats one pair of an owner's channel and agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Class {
    Shared,
    ExplicitPrivate,
    Indistinguishable,
    Unknown,
    OutOfScope,
}

impl Class {
    /// The JSON name, as `Serialize` writes it.
    fn name(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::ExplicitPrivate => "explicit_private",
            Self::Indistinguishable => "indistinguishable",
            Self::Unknown => "unknown",
            Self::OutOfScope => "out_of_scope",
        }
    }
}

/// The class of `pair`. `people` is how many other people the channel's
/// roster lists, `None` when unread. `None` result: the agent is not in the
/// channel, so there is nothing to migrate.
pub(super) fn classify(pair: Pair, people: Option<usize>, archived: bool) -> Option<Class> {
    match pair.presence {
        Presence::Absent => None,
        Presence::Unknown => Some(Class::Unknown),
        Presence::NonPosting => Some(Class::OutOfScope),
        Presence::Posting if archived => Some(Class::OutOfScope),
        Presence::Posting => Some(match (people, pair.sharing, pair.grant_at) {
            (None, ..) => Class::Unknown,
            (Some(0), ..) => Class::OutOfScope,
            (Some(_), Sharing::On, _) => Class::Shared,
            (Some(_), Sharing::Unknown, _) => Class::Unknown,
            (Some(_), Sharing::Off, Some(_)) => Class::ExplicitPrivate,
            (Some(_), Sharing::Off, None) => Class::Indistinguishable,
        }),
    }
}

/// Read the owner's pairs with the other people in each channel and the
/// relay's agent archive. Any failed read fails the whole run: a partial
/// answer must not look like a complete migration.
async fn classified(
    client: &BuzzClient,
) -> Result<(Snapshot, Vec<(Uuid, PublicKey, Class)>), CliError> {
    let (snapshot, archived) = tokio::join!(
        load(client),
        crate::commands::agents::fetch_archived_snapshot_with(client, true)
    );
    let snapshot = snapshot?;
    if !snapshot.unresolved.is_empty() {
        return Err(CliError::Other(format!(
            "migration_unknown: {} channel(s) could not be read completely; nothing was classified",
            snapshot.unresolved.len()
        )));
    }
    let archived: HashSet<String> = archived?.into_iter().collect();
    let audiences = super::channel_members::audiences(client, &snapshot.channels).await?;
    let mut pairs = Vec::new();
    for channel in &snapshot.channels {
        let people = audiences.get(&channel.id).map(|audience| audience.people);
        for agent in &snapshot.agents {
            let pair = snapshot.pair(channel.id, agent.pubkey);
            if let Some(class) = classify(pair, people, archived.contains(&agent.pubkey.to_hex())) {
                pairs.push((channel.id, agent.pubkey, class));
            }
        }
    }
    for channel in &snapshot.archived_channels {
        for agent in &snapshot.agents {
            let class = match snapshot.pair(channel.id, agent.pubkey).presence {
                Presence::Absent => continue,
                Presence::Unknown => Class::Unknown,
                Presence::Posting | Presence::NonPosting => Class::OutOfScope,
            };
            pairs.push((channel.id, agent.pubkey, class));
        }
    }
    Ok((snapshot, pairs))
}

fn class_report(pairs: &[(Uuid, PublicKey, Class)]) -> Value {
    let mut counts: HashMap<Class, usize> = HashMap::new();
    for (_, _, class) in pairs {
        *counts.entry(*class).or_default() += 1;
    }
    json!({
        "pairs": pairs.iter().map(|(channel, agent, class)| json!({
            "channel_id": channel, "agent": agent, "class": class,
        })).collect::<Vec<_>>(),
        "counts": counts
            .into_iter()
            .map(|(class, n)| (class.name().to_owned(), json!(n)))
            .collect::<serde_json::Map<_, _>>(),
    })
}

/// `migrate-sharing`: report each placed pair's class for default sharing.
/// It writes nothing: a default grant must never replace an owner's head,
/// which needs an atomic create-if-absent write that kind 30180 lacks today.
pub(super) async fn migrate_sharing(client: &BuzzClient) -> Result<Value, CliError> {
    let (snapshot, pairs) = classified(client).await?;
    let mut report = class_report(&pairs);
    report["warnings"] = json!(snapshot.warnings);
    Ok(report)
}

#[cfg(test)]
#[path = "channel_agents_tests.rs"]
mod tests;
