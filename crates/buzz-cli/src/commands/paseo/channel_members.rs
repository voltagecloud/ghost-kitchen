//! Who is in the owner's channels, and adding, promoting, demoting or
//! removing the people among them.
//!
//! Every read is strong and bounded: a truncated read is an error, never a
//! shorter answer, and a channel whose roster cannot be read is unknown,
//! never empty. Writes name only keys from the relay-signed roster or the
//! relay-signed community member list, and only people: never the owner,
//! an agent (a key whose kind:0 carries an owner attestation, or one the
//! owner lists as its agent), a delegated gateway, or a member with the bot
//! role. Agents in channels (`channel_agents`) manages the owner's agents.
//!
//! With `--owner`, the hosted daemon's gateway key runs the same screen for
//! its owner: it lists the channels both share, and sends each change as a
//! delegated request (`delegated`) that the relay decides against the
//! owner's grant permissions and current channel role. Only the changes those
//! permissions name are planned: add a member, remove a member, promote a
//! member to admin, and demote an admin.
use std::collections::{HashMap, HashSet};

use buzz_core::{
    channel::MemberRole,
    kind::{
        KIND_AGENT_CHANNEL_GRANT, KIND_AGENT_GATEWAY_DELEGATION, KIND_MANAGED_AGENT,
        KIND_NIP43_MEMBERSHIP_LIST,
    },
};
use buzz_sdk::gateway::{Delegation, Permission, Permissions};
use nostr::{Event, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::channel_agents::{events, index_grants, index_rosters, relay_key, strong, Sharing};
use super::channel_invite::{follow_gateways, invite, remove_gateways, restricts, InviteLog};
use super::channels::{Channel, SHARED_TYPES};
use crate::{client::BuzzClient, error::CliError};

/// Most changes one `set` applies.
const MAX_CHANGES: usize = 64;
/// Keys per profile or delegation read, so no filter grows without bound.
const KEY_CHUNK: usize = 200;
/// Distinct keys one snapshot describes; more fails visibly.
const MAX_KEYS: usize = 1_000;
/// Largest `show` output. The plugin reads at most 256 KiB, so a larger
/// snapshot fails here with a message it maps, never as a cut-off read.
const MAX_SHOW_BYTES: usize = 240 * 1024;

#[derive(clap::Subcommand)]
pub(crate) enum ChannelMembersCmd {
    /// Print your stream and forum channels, each one's members with their
    /// roles, and the relay's community members, as JSON.
    ///
    /// Each key is classed as you (`self`), a `person`, one of your agents
    /// (`own_agent`) or gateways (`own_gateway`), or another owner's `agent`
    /// or `gateway`, and marked `community` when the relay's member list
    /// names it. A delegated key is a gateway even when it is the reading
    /// key. Each gateway carries `live`: whether exactly one owner, named in
    /// `owner`, delegates it live now. `community_known` is false when the
    /// relay publishes no readable member list.
    Show {
        /// Act as this owner's gateway under the owner's grant permissions.
        #[arg(long)]
        owner: Option<PublicKey>,
    },
    /// Apply desired roles from stdin, then print each change's re-read role.
    ///
    /// Input: {"changes":[{"channel_id":"<uuid>","pubkey":"<hex>","role":"absent|member|admin"}]}.
    /// Only people can change, never you, an agent, a gateway or a bot; a
    /// new person must be on the relay's community member list and joins as
    /// a member.
    Set {
        /// Act as this owner's gateway under the owner's grant permissions.
        #[arg(long)]
        owner: Option<PublicKey>,
    },
    /// Invite one person: add them to a channel, then each of their live,
    /// bound gateways, and print each key's outcome as JSON.
    ///
    /// A gateway counts only when the person's live kind 30181 head names it
    /// and its own profile names the person. Gateways join as members. The
    /// host logs the gateways it added so later removal acts only on them.
    /// Rerunning is safe and finishes what is missing.
    Add {
        /// Act as this owner's gateway under the owner's grant permissions.
        #[arg(long)]
        owner: Option<PublicKey>,
        #[arg(long)]
        channel: Uuid,
        #[arg(long)]
        pubkey: PublicKey,
    },
    /// Retry pending gateway changes the invite log holds: removals that did
    /// not confirm and invites with a retryable outcome.
    Converge {
        /// Act as this owner's gateway under the owner's grant permissions.
        #[arg(long)]
        owner: Option<PublicKey>,
    },
}

/// Whose key signs the changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Acting {
    /// The owner's own key: kind:9000 and kind:9001.
    Owner,
    /// The owner's gateway, with the permissions its live grant holds.
    Gateway(Permissions),
}

pub(super) async fn dispatch(
    command: ChannelMembersCmd,
    client: &BuzzClient,
) -> Result<(), CliError> {
    if client.auth_tag_owner_hex().is_some() {
        return Err(CliError::Auth(
            "channel member changes require the owner's direct signing key".into(),
        ));
    }
    match command {
        ChannelMembersCmd::Show { owner } => {
            let (owner, acting) = acting(client, owner).await?;
            let mut snapshot = load(client, owner, acting).await?;
            read_shared(client, &mut snapshot).await;
            println!("{}", bounded(&snapshot)?);
            Ok(())
        }
        ChannelMembersCmd::Set { owner } => {
            let input = super::read_stdin(super::MAX_SETUP_INPUT_BYTES)?;
            let (owner, acting) = acting(client, owner).await?;
            let report = set(client, owner, acting, &input).await?;
            println!("{report}");
            if report["results"]
                .as_array()
                .is_some_and(|results| results.iter().all(|r| r["ok"] == true))
            {
                Ok(())
            } else {
                Err(CliError::Other(
                    "some channel member changes did not complete; see the report".into(),
                ))
            }
        }
        ChannelMembersCmd::Add {
            owner,
            channel,
            pubkey,
        } => {
            let (owner, acting) = acting(client, owner).await?;
            let log = super::channel_invite::InviteLog::default_path()?;
            let report = super::channel_invite::invite(
                client, owner, acting, &log, channel, pubkey,
                // A new person joins as a member; an existing guest stays a
                // guest. Promoting is a role change, not an invite.
                None,
            )
            .await?;
            println!("{report}");
            if report["ok"] == true {
                Ok(())
            } else {
                Err(CliError::Other(
                    "the invite did not complete; see the report".into(),
                ))
            }
        }
        ChannelMembersCmd::Converge { owner } => {
            let log = super::channel_invite::InviteLog::default_path()?;
            println!(
                "{}",
                super::channel_invite::converge(client, owner, &log).await?
            );
            Ok(())
        }
    }
}

/// The owner and how this key acts for it. A gateway without a live grant
/// holding a member permission is refused before any read.
pub(super) async fn acting(
    client: &BuzzClient,
    owner: Option<PublicKey>,
) -> Result<(PublicKey, Acting), CliError> {
    let Some(owner) = owner.filter(|owner| *owner != client.keys().public_key()) else {
        return Ok((client.keys().public_key(), Acting::Owner));
    };
    let permissions = super::delegated::permissions(client, owner).await?;
    if !permissions.contains(Permission::ChannelMembers)
        && !permissions.contains(Permission::ChannelAdmins)
    {
        return Err(CliError::Auth(
            "the owner's grant does not include Manage channel members".into(),
        ));
    }
    Ok((owner, Acting::Gateway(permissions)))
}

/// What a key is, decided from relay data only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Class {
    #[serde(rename = "self")]
    Owner,
    Person,
    OwnAgent,
    OwnGateway,
    Agent,
    Gateway,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Identity {
    pub class: Class,
    pub name: Option<String>,
    /// The attested owner of an agent, or the delegating owner of a gateway,
    /// when the relay data names one verifiably.
    pub owner: Option<PublicKey>,
    /// For a gateway: its own profile names `owner` and that owner delegates
    /// it live (see [`live_delegators`]). Always false for other keys.
    pub live: bool,
    /// For a gateway: its own profile names `owner` (the gateway's half of
    /// the two-sided binding). A gateway that only other keys' delegation
    /// heads name is not bound, and readers judge it as itself.
    pub bound: bool,
}

/// The role a person may be given here. `absent` removes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Desired {
    Absent,
    Member,
    Admin,
    /// Read-only. The owner's own key assigns it; a delegated gateway cannot.
    Guest,
}

impl Desired {
    fn role(self) -> Option<MemberRole> {
        match self {
            Self::Absent => None,
            Self::Member => Some(MemberRole::Member),
            Self::Admin => Some(MemberRole::Admin),
            Self::Guest => Some(MemberRole::Guest),
        }
    }
}

/// One write that moves a person to the desired role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Write {
    /// A kind:9000 that adds the person or changes the role they hold.
    Put(MemberRole),
    /// A kind:9001.
    Remove,
}

/// Why a change did not reach its requested role. The plugin maps each code
/// to its own wording and never shows relay text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    StateUnknown,
    IneligibleChannel,
    ChannelArchived,
    /// The change names the owner: nobody removes or demotes themselves here.
    OwnKey,
    /// The key is an agent, a gateway, or a member with the bot role.
    NotAPerson,
    /// The person is an owner of the channel; ownership does not change here.
    OwnerRole,
    /// The person is the channel's only owner.
    LastOwner,
    CommunityUnknown,
    NotCommunityMember,
    /// A new person joins as a member; promotion is a separate change.
    AddAsMember,
    /// The relay refused: the owner may not add, remove or change roles here.
    NotAllowed,
    /// The gateway's grant does not include the permission this change needs.
    PermissionMissing,
    /// An admin is demoted to member before a gateway removes them.
    DemoteFirst,
    /// The owner's grant to this gateway is not live.
    NoDelegation,
    /// A gateway acting for the owner cannot assign the guest role; the
    /// delegated membership API has no guest path.
    GuestFromSetup,
    /// The relay does not yet advertise that a guest's gateways are held to
    /// their owner's role, or its document could not be read: a guest could
    /// still post through a gateway, so none is assigned.
    GuestNeedsRelaySupport,
    /// The person's own channel-add policy refuses additions by others.
    PersonRefusesAdditions,
    RelayRefused,
    Unavailable,
    Unconfirmed,
}

/// A roster's members with their roles, in roster order.
pub(crate) type Members = Vec<(PublicKey, MemberRole)>;

/// One channel the owner may post in, with the owner's role and its members.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ChannelView {
    pub channel: Channel,
    pub role: MemberRole,
    /// `None` when the roster is unknown.
    pub members: Option<Members>,
}

#[derive(Debug)]
pub(super) struct Snapshot {
    pub owner: PublicKey,
    pub acting: Acting,
    /// Archived ones included: they are listed read-only, and nothing
    /// changes there.
    pub channels: Vec<ChannelView>,
    /// The relay-signed community member list; `None` when there is none or
    /// it could not be trusted.
    pub community: Option<Vec<PublicKey>>,
    pub identities: HashMap<PublicKey, Identity>,
    /// The agents shared in each channel (see [`shared_in`]); `None` when
    /// not read or the read failed.
    pub shared: Option<HashMap<Uuid, Vec<PublicKey>>>,
    /// Shared agents whose grant carries a person allowlist, by channel
    /// (see [`allowlists_in`]); `None` when not read.
    pub allowlists: Option<Allowlists>,
    /// The relay advertises [`GATEWAY_OWNER_ROLE`], so assigning the guest
    /// role is safe. False when it does not or its document could not be read.
    pub guest_assignment: bool,
    pub warnings: Vec<String>,
}

/// The NIP-11 `supported_extensions` entry of a relay that checks a live
/// gateway's owner's posting role, and advertises it only once every replica
/// does.
pub(crate) const GATEWAY_OWNER_ROLE: &str = "buzz-gateway-owner-role";

/// Whether the relay advertises [`GATEWAY_OWNER_ROLE`]. Fails closed: an
/// unreadable or malformed document is `false`.
pub(super) async fn guest_assignment(client: &BuzzClient) -> bool {
    let Ok(text) = client.get_public("/").await else {
        return false;
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|info| {
            info["supported_extensions"].as_array().map(|list| {
                list.iter()
                    .any(|ext| ext.as_str() == Some(GATEWAY_OWNER_ROLE))
            })
        })
        .unwrap_or(false)
}

/// Every member and role of a relay-signed kind:39002, or `None` when a key
/// appears twice or a role is not one this build knows.
pub(crate) fn roster_members(roster: &Event) -> Option<Members> {
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    for tag in roster.tags.iter().map(|tag| tag.as_slice()) {
        if tag.first().map(String::as_str) != Some("p") {
            continue;
        }
        let key = PublicKey::from_hex(tag.get(1)?).ok()?;
        let role = tag.get(3)?.parse::<MemberRole>().ok()?;
        if !seen.insert(key) {
            return None;
        }
        members.push((key, role));
    }
    Some(members)
}

/// The members of a relay-signed kind:13534 community member list.
pub(super) fn community_members(list: &Event, relay: PublicKey) -> Option<Vec<PublicKey>> {
    if list.pubkey != relay
        || list.kind.as_u16() as u32 != KIND_NIP43_MEMBERSHIP_LIST
        || list.verify().is_err()
    {
        return None;
    }
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    for tag in list.tags.iter().map(|tag| tag.as_slice()) {
        if tag.first().map(String::as_str) == Some("member") {
            let key = PublicKey::from_hex(tag.get(1)?).ok()?;
            if seen.insert(key) {
                members.push(key);
            }
        }
    }
    Some(members)
}

/// Class every key from its newest profile, the gateway delegations naming
/// it, and the owner's own agent listings. Delegations win over everything,
/// the reading key included: a gateway is a gateway on every daemon, never
/// `self` on its own, so every reader classes it alike. Any owner
/// attestation, even one that no longer verifies, makes a key an agent: an
/// unclear key is never a person.
///
/// `delegations` maps a gateway to the first author of a head naming it;
/// `live` maps it to its one live delegating owner ([`live_delegators`]),
/// which is the `owner` reported when present.
pub(super) fn classify(
    owner: PublicKey,
    keys: &[PublicKey],
    profiles: &HashMap<PublicKey, Event>,
    delegations: &HashMap<PublicKey, PublicKey>,
    live: &HashMap<PublicKey, PublicKey>,
    listed: &HashSet<PublicKey>,
    now: u64,
) -> HashMap<PublicKey, Identity> {
    keys.iter()
        .map(|key| {
            let profile = profiles.get(key);
            let name = profile.and_then(super::speakers::name);
            let attests = profile.is_some_and(|profile| {
                profile
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice().first().map(String::as_str) == Some("auth"))
            });
            let attested =
                profile.and_then(|profile| buzz_sdk::sharing::profile_owner(profile, now).ok());
            let claimed = profile.and_then(buzz_sdk::gateway::profile_gateway_owner);
            let gateway = |delegator: PublicKey| {
                let class = if delegator == owner {
                    Class::OwnGateway
                } else {
                    Class::Gateway
                };
                (class, Some(delegator))
            };
            // A gateway's own profile naming its owner wins, so the reading
            // gateway key is never `self`. Heads that other keys sign only
            // class a key as an unbound gateway, and never the reading key.
            let (class, by) = if let Some(claimed) = claimed {
                gateway(claimed)
            } else if *key == owner {
                (Class::Owner, None)
            } else if let Some(delegator) = delegations.get(key) {
                gateway(*delegator)
            } else if attested == Some(owner) || listed.contains(key) {
                (Class::OwnAgent, Some(owner))
            } else if attests {
                (Class::Agent, attested)
            } else {
                (Class::Person, None)
            };
            (
                *key,
                Identity {
                    class,
                    name,
                    owner: by,
                    live: live.contains_key(key),
                    bound: claimed.is_some(),
                },
            )
        })
        .collect()
}

/// Newest profile per author; a tie keeps the lower event id.
pub(super) fn newest_profiles(profiles: Vec<Event>) -> HashMap<PublicKey, Event> {
    let mut newest: HashMap<PublicKey, Event> = HashMap::new();
    for profile in profiles {
        if profile.kind.as_u16() != 0 || profile.verify().is_err() {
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
    newest
}

async fn chunked(
    client: &BuzzClient,
    keys: &[PublicKey],
    filter: impl Fn(&[PublicKey]) -> Value,
    what: &str,
) -> Result<Vec<Event>, CliError> {
    let mut found = Vec::new();
    for chunk in keys.chunks(KEY_CHUNK) {
        found.extend(events(strong(client, filter(chunk)).await?, what)?);
    }
    Ok(found)
}

/// Class `keys` from their profiles, the gateway delegations naming them and
/// the owner's agent listings, and return the profiles read. More than
/// [`MAX_KEYS`] keys fail visibly.
async fn read_identities(
    client: &BuzzClient,
    owner: PublicKey,
    mut keys: Vec<PublicKey>,
    now: u64,
) -> Result<(HashMap<PublicKey, Identity>, HashMap<PublicKey, Event>), CliError> {
    keys.sort_by_key(PublicKey::to_hex);
    if keys.len() > MAX_KEYS {
        return Err(CliError::Other(format!(
            "query exceeded the exhaustive {MAX_KEYS}-key bound; too many members to read completely"
        )));
    }
    let profiles = newest_profiles(
        chunked(
            client,
            &keys,
            |chunk| json!({"kinds":[0],"authors":chunk}),
            "profile",
        )
        .await?,
    );
    let mut delegations = HashMap::new();
    let heads = chunked(
        client,
        &keys,
        |chunk| json!({"kinds":[KIND_AGENT_GATEWAY_DELEGATION],"#p":chunk}),
        "gateway delegation",
    )
    .await?;
    for head in &heads {
        if let Ok((delegation, _)) = Delegation::parse(head) {
            // An unbound gateway: a key two owners delegated to keeps the
            // first one read; readers judge it as itself either way.
            delegations.entry(delegation.gateway).or_insert(head.pubkey);
        }
    }
    let newest: Vec<Event> = profiles.values().cloned().collect();
    let live = live_delegators(
        |mut filter| async move {
            filter["consistency"] = json!("strong");
            let raw = client.query(&filter).await?;
            serde_json::from_str::<Vec<Event>>(&raw)
                .map_err(|e| CliError::Other(format!("invalid gateway response: {e}")))
        },
        &keys,
        &newest,
        now,
    )
    .await?;
    let listed: HashSet<PublicKey> = events(
        strong(
            client,
            json!({"kinds":[KIND_MANAGED_AGENT],"authors":[owner]}),
        )
        .await?,
        "agent listing",
    )?
    .iter()
    .filter(|listing| listing.pubkey == owner && listing.verify().is_ok())
    .filter_map(|listing| {
        listing
            .tags
            .identifier()
            .and_then(|d| PublicKey::from_hex(d).ok())
    })
    .collect();
    let identities = classify(owner, &keys, &profiles, &delegations, &live, &listed, now);
    Ok((identities, profiles))
}

/// Each key whose own profile names an owner that delegates it live, mapped
/// to that owner: [`buzz_sdk::gateway::gateways_of`], the two-sided rule the
/// harness's human test applies to thread controls, so a daemon and a
/// harness resolve a gateway to the same owner. Each owner is looked up once.
pub(super) async fn live_delegators<F, Fut>(
    query: F,
    keys: &[PublicKey],
    profiles: &[Event],
    now: u64,
) -> Result<HashMap<PublicKey, PublicKey>, CliError>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, CliError>>,
{
    Ok(buzz_sdk::gateway::gateways_of(query, keys, profiles, now)
        .await?
        .into_iter()
        .filter_map(|(key, verdict)| match verdict {
            buzz_sdk::gateway::GatewayOf::Live(owner) => Some((key, owner)),
            _ => None,
        })
        .collect())
}

/// Whether a channel is solo: private, with the owner on its roster and
/// otherwise only the owner's own agents and gateways. Nobody else can then
/// invoke an agent shared there, and the owner's other agents can hand it
/// work. An open channel is never solo: anyone in the community may join it.
pub(super) fn solo(
    owner: PublicKey,
    private: bool,
    members: &Members,
    identities: &HashMap<PublicKey, Identity>,
) -> bool {
    private
        && members.iter().any(|(key, _)| *key == owner)
        && members.iter().all(|(key, _)| {
            matches!(
                identities.get(key).map(|identity| identity.class),
                Some(Class::Owner | Class::OwnAgent | Class::OwnGateway)
            )
        })
}

/// Which of `channels` are solo (see [`solo`]). An open channel is never
/// solo: it needs no read, and one large open channel cannot push the
/// private ones past the key bound. A private channel whose roster cannot be
/// read is left out: whether it is solo is unknown.
pub(super) async fn solo_channels(
    client: &BuzzClient,
    channels: &[Channel],
) -> Result<HashMap<Uuid, bool>, CliError> {
    let (private, open): (Vec<Channel>, Vec<Channel>) = channels
        .iter()
        .cloned()
        .partition(|channel| channel.private);
    let mut found: HashMap<Uuid, bool> = open.iter().map(|channel| (channel.id, false)).collect();
    found.extend(
        audiences(client, &private)
            .await?
            .into_iter()
            .map(|(id, audience)| (id, audience.solo)),
    );
    Ok(found)
}

/// Who else is in a channel, from its relay-signed roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Audience {
    /// See [`solo`].
    pub solo: bool,
    /// Other people on the roster: keys classed as people, not in the bot
    /// role, as People in channels lists them.
    pub people: usize,
}

/// Who else is in each of `channels`, from their current relay-signed
/// rosters. A channel whose roster cannot be read is left out: it is unknown.
pub(super) async fn audiences(
    client: &BuzzClient,
    channels: &[Channel],
) -> Result<HashMap<Uuid, Audience>, CliError> {
    if channels.is_empty() {
        return Ok(HashMap::new());
    }
    let owner = client.keys().public_key();
    let relay = relay_key(client).await?;
    let ids: Vec<Uuid> = channels.iter().map(|channel| channel.id).collect();
    let rosters = index_rosters(
        events(
            strong(client, json!({"kinds":[39002],"authors":[relay],"#d":ids})).await?,
            "roster",
        )?,
        relay,
    )?;
    let members: HashMap<Uuid, Members> = rosters
        .iter()
        .filter_map(|(id, roster)| Some((*id, roster.as_ref().and_then(roster_members)?)))
        .collect();
    let keys: Vec<PublicKey> = members
        .values()
        .flatten()
        .map(|(key, _)| *key)
        .chain([owner])
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let (identities, _) = read_identities(client, owner, keys, Timestamp::now().as_secs()).await?;
    Ok(channels
        .iter()
        .filter_map(|channel| {
            let members = members.get(&channel.id)?;
            let people = members
                .iter()
                .filter(|(key, role)| {
                    *role != MemberRole::Bot
                        && identities.get(key).map(|identity| identity.class) == Some(Class::Person)
                })
                .count();
            Some((
                channel.id,
                Audience {
                    solo: solo(owner, channel.private, members, &identities),
                    people,
                },
            ))
        })
        .collect())
}

/// The agents shared in each listed channel: agents on its roster whose
/// verified owner is on it too and whose owner's current grant there is
/// enabled, or may be. These are the agents a person added there can invoke.
pub(super) fn shared_in(
    snapshot: &Snapshot,
    grants: Vec<Event>,
    now: u64,
) -> HashMap<Uuid, Vec<PublicKey>> {
    let mut by_author: HashMap<PublicKey, Vec<Event>> = HashMap::new();
    for grant in grants {
        if grant.verify().is_ok() {
            by_author.entry(grant.pubkey).or_default().push(grant);
        }
    }
    let heads: HashMap<PublicKey, _> = by_author
        .into_iter()
        .map(|(author, grants)| (author, index_grants(grants, author, now)))
        .collect();
    snapshot
        .channels
        .iter()
        .filter_map(|view| {
            let members = view.members.as_ref()?;
            let shared = members
                .iter()
                .filter(|(key, _)| {
                    let Some(identity) = snapshot.identities.get(key) else {
                        return false;
                    };
                    let Some(owner) = identity.owner else {
                        return false;
                    };
                    matches!(identity.class, Class::Agent | Class::OwnAgent)
                        && members.iter().any(|(member, _)| *member == owner)
                        && heads
                            .get(&owner)
                            .and_then(|heads| heads.get(&(view.channel.id, *key)))
                            .is_some_and(|(sharing, _)| *sharing != Sharing::Off)
                })
                .map(|(key, _)| *key)
                .collect();
            Some((view.channel.id, shared))
        })
        .collect()
}

/// Restricted shared agents and their people, by channel.
pub(super) type Allowlists = HashMap<Uuid, Vec<(PublicKey, Vec<PublicKey>)>>;

/// The shared agents in each channel whose current grant restricts invokers
/// to a person allowlist. Read-only: only the agent's verified owner's heads
/// count, as for [`shared_in`].
pub(super) fn allowlists_in(
    snapshot: &Snapshot,
    grants: &[Event],
    shared: &HashMap<Uuid, Vec<PublicKey>>,
) -> Allowlists {
    let mut by_author: HashMap<PublicKey, Vec<Event>> = HashMap::new();
    for grant in grants.iter().filter(|grant| grant.verify().is_ok()) {
        by_author
            .entry(grant.pubkey)
            .or_default()
            .push(grant.clone());
    }
    let heads: HashMap<PublicKey, _> = by_author
        .iter()
        .map(|(author, events)| (*author, super::channel_agents::index_heads(events, *author)))
        .collect();
    shared
        .iter()
        .map(|(channel, agents)| {
            let restricted = agents
                .iter()
                .filter_map(|agent| {
                    let owner = snapshot.identities.get(agent)?.owner?;
                    let people = heads
                        .get(&owner)?
                        .get(&(*channel, *agent))?
                        .people
                        .clone()?;
                    Some((*agent, people))
                })
                .collect();
            (*channel, restricted)
        })
        .collect()
}

/// Read every grant in the snapshot's channels and record which agents are
/// shared there. A failed read leaves them unknown, with a warning.
pub(super) async fn read_shared(client: &BuzzClient, snapshot: &mut Snapshot) {
    let ids: Vec<Uuid> = snapshot
        .channels
        .iter()
        .filter(|view| view.members.is_some())
        .map(|view| view.channel.id)
        .collect();
    if ids.is_empty() {
        snapshot.shared = Some(HashMap::new());
        return;
    }
    let grants = match strong(client, json!({"kinds":[KIND_AGENT_CHANNEL_GRANT],"#h":ids}))
        .await
        .and_then(|values| events(values, "grant"))
    {
        Ok(grants) => grants,
        Err(_) => {
            snapshot.warnings.push(
                "which agents are shared in your channels could not be read; refresh to retry"
                    .into(),
            );
            return;
        }
    };
    let shared = shared_in(snapshot, grants.clone(), Timestamp::now().as_secs());
    snapshot.allowlists = Some(allowlists_in(snapshot, &grants, &shared));
    snapshot.shared = Some(shared);
}

/// Read the owner's channels, their rosters, the community member list, and
/// what every key in them is.
pub(super) async fn load(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
) -> Result<Snapshot, CliError> {
    let relay = relay_key(client).await?;
    let gateway = client.keys().public_key();
    let now = Timestamp::now().as_secs();
    let mut warnings = Vec::new();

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
    let mut posting: HashMap<Uuid, (MemberRole, Members)> = HashMap::new();
    let mut unread = Vec::new();
    for (id, roster) in &rosters {
        let Some(members) = roster.as_ref().and_then(roster_members) else {
            unread.push(*id);
            continue;
        };
        let role_of = |who: PublicKey| members.iter().find(|(key, _)| *key == who).map(|m| m.1);
        // A gateway acts only where it posts too; the relay requires that.
        let shared =
            acting == Acting::Owner || role_of(gateway).is_some_and(|role| role.can_post());
        if let Some(role) = role_of(owner).filter(|role| role.can_post() && shared) {
            posting.insert(*id, (role, members));
        }
    }
    unread.sort();
    for channel in unread {
        warnings.push(format!(
            "the membership of channel {channel} could not be read, so it is not listed; refresh to retry"
        ));
    }

    let mut channels = Vec::new();
    if !posting.is_empty() {
        let ids: Vec<Uuid> = posting.keys().copied().collect();
        let mut seen = HashSet::new();
        for channel in strong(client, json!({"kinds":[39000],"#d":ids}))
            .await?
            .iter()
            .filter_map(Channel::parse)
        {
            if !SHARED_TYPES.contains(&channel.channel_type.as_str()) || !seen.insert(channel.id) {
                continue;
            }
            let Some((role, members)) = posting.get(&channel.id) else {
                continue;
            };
            channels.push(ChannelView {
                role: *role,
                members: Some(members.clone()),
                channel,
            });
        }
        channels.sort_by(|a, b| {
            (a.channel.name.as_str(), a.channel.id).cmp(&(b.channel.name.as_str(), b.channel.id))
        });
    }

    let lists = events(
        strong(
            client,
            json!({"kinds":[KIND_NIP43_MEMBERSHIP_LIST],"authors":[relay],"limit":1}),
        )
        .await?,
        "community member list",
    )?;
    let community = match lists.as_slice() {
        [] => None,
        [list] => {
            let members = community_members(list, relay);
            if members.is_none() {
                warnings.push(
                    "the relay's community member list could not be verified, so nobody can be added; refresh to retry".into(),
                );
            }
            members
        }
        _ => {
            warnings.push(
                "the relay returned more than one community member list, so nobody can be added; refresh to retry".into(),
            );
            None
        }
    };

    let keys: Vec<PublicKey> = channels
        .iter()
        .flat_map(|view| view.members.iter().flatten().map(|(key, _)| *key))
        .chain(community.iter().flatten().copied())
        .chain([owner])
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let (mut identities, profiles) = read_identities(client, owner, keys, now).await?;

    // Names for the owners of other people's agents and gateways.
    let mut owners: Vec<PublicKey> = identities
        .values()
        .filter_map(|identity| identity.owner)
        .filter(|key| !profiles.contains_key(key))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    owners.sort_by_key(PublicKey::to_hex);
    let owner_profiles = newest_profiles(
        chunked(
            client,
            &owners,
            |chunk| json!({"kinds":[0],"authors":chunk}),
            "profile",
        )
        .await?,
    );
    for key in owners {
        identities.entry(key).or_insert_with(|| Identity {
            class: Class::Person,
            name: owner_profiles.get(&key).and_then(super::speakers::name),
            owner: None,
            live: false,
            bound: false,
        });
    }

    Ok(Snapshot {
        owner,
        acting,
        channels,
        community,
        identities,
        shared: None,
        allowlists: None,
        guest_assignment: guest_assignment(client).await,
        warnings,
    })
}

/// The snapshot's JSON, or an error when it is larger than the plugin reads.
pub(super) fn bounded(snapshot: &Snapshot) -> Result<String, CliError> {
    let text = snapshot.to_json().to_string();
    if text.len() > MAX_SHOW_BYTES {
        return Err(CliError::Other(format!(
            "query exceeded the exhaustive {MAX_SHOW_BYTES}-byte output bound; too many channel members to read completely"
        )));
    }
    Ok(text)
}

impl Snapshot {
    /// Record a write the relay accepted, so later changes in the same `set`
    /// are planned against it.
    fn applied(&mut self, channel: Uuid, key: PublicKey, write: Write) {
        let Some(members) = self
            .channels
            .iter_mut()
            .find(|view| view.channel.id == channel)
            .and_then(|view| view.members.as_mut())
        else {
            return;
        };
        members.retain(|(member, _)| *member != key);
        if let Write::Put(role) = write {
            members.push((key, role));
        }
    }

    /// The person's role in `channel`: `Some(None)` when absent, `None`
    /// when the roster is unknown or the channel is not listed.
    pub(super) fn role(&self, channel: Uuid, key: &PublicKey) -> Option<Option<MemberRole>> {
        let view = self
            .channels
            .iter()
            .find(|view| view.channel.id == channel)?;
        let members = view.members.as_ref()?;
        Some(
            members
                .iter()
                .find(|(member, _)| member == key)
                .map(|(_, role)| *role),
        )
    }

    pub(super) fn to_json(&self) -> Value {
        let mut identities: Vec<(&PublicKey, &Identity)> = self.identities.iter().collect();
        identities.sort_by_key(|(key, _)| key.to_hex());
        let community: HashSet<&PublicKey> = self.community.iter().flatten().collect();
        let (acting_as, permissions): (&str, Vec<&str>) = match self.acting {
            Acting::Owner => ("owner", Vec::new()),
            Acting::Gateway(permissions) => (
                "gateway",
                permissions.iter().map(Permission::as_str).collect(),
            ),
        };
        json!({
            "owner": self.owner,
            "acting_as": acting_as,
            "permissions": permissions,
            "channels": self.channels.iter().map(|view| json!({
                "channel_id": view.channel.id,
                "name": view.channel.name,
                "type": view.channel.channel_type,
                "private": view.channel.private,
                "archived": view.channel.archived,
                "role": view.role.as_str(),
                "members": view.members.as_ref().map(|members| members.iter().map(|(key, role)| json!({
                    "pubkey": key, "role": role.as_str(),
                })).collect::<Vec<_>>()),
                // Null when unknown.
                "shared_agents": self.shared.as_ref().and_then(|shared| shared.get(&view.channel.id)),
                // Shared agents restricted to a person allowlist; null when unknown.
                "agent_allowlists": self.allowlists.as_ref().and_then(|lists| lists.get(&view.channel.id)).map(|list| list.iter().map(|(agent, people)| json!({"agent": agent, "people": people})).collect::<Vec<_>>()),
            })).collect::<Vec<_>>(),
            // Absent fields are unknown or false, which keeps the output small.
            "identities": identities.into_iter().map(|(key, identity)| {
                let mut entry = json!({"pubkey": key, "class": identity.class});
                if let Some(name) = &identity.name {
                    entry["name"] = json!(name);
                }
                if let Some(owner) = identity.owner {
                    entry["owner"] = json!(owner);
                }
                if matches!(identity.class, Class::Gateway | Class::OwnGateway) {
                    entry["live"] = json!(identity.live);
                    entry["bound"] = json!(identity.bound);
                }
                if community.contains(key) {
                    entry["community"] = json!(true);
                }
                entry
            }).collect::<Vec<_>>(),
            "community_known": self.community.is_some(),
            "guest_assignment": self.guest_assignment,
            "warnings": self.warnings,
        })
    }
}

/// The write that moves `key` in `channel` to `desired`, `None` when it is
/// there already, or why this host will not send one.
pub(super) fn plan(
    snapshot: &Snapshot,
    channel: Uuid,
    key: &PublicKey,
    desired: Desired,
) -> Result<Option<Write>, Reason> {
    match snapshot
        .channels
        .iter()
        .find(|view| view.channel.id == channel)
    {
        None => return Err(Reason::IneligibleChannel),
        Some(view) if view.channel.archived => return Err(Reason::ChannelArchived),
        Some(_) => {}
    }
    let current = snapshot.role(channel, key).ok_or(Reason::StateUnknown)?;
    if *key == snapshot.owner {
        return Err(Reason::OwnKey);
    }
    // Every roster and community key has an identity, so a key without
    // one is neither: there is nothing to remove, and it cannot be added.
    let Some(identity) = snapshot.identities.get(key) else {
        return match (desired, &snapshot.community) {
            (Desired::Absent, _) => Ok(None),
            (_, None) => Err(Reason::CommunityUnknown),
            _ => Err(Reason::NotCommunityMember),
        };
    };
    if identity.class != Class::Person || current == Some(MemberRole::Bot) {
        return Err(Reason::NotAPerson);
    }
    if current == desired.role() {
        return Ok(None);
    }
    if desired == Desired::Guest && !snapshot.guest_assignment {
        return Err(Reason::GuestNeedsRelaySupport);
    }
    if let Acting::Gateway(permissions) = snapshot.acting {
        return plan_delegated(snapshot, channel, key, permissions, current, desired);
    }
    match (current, desired.role()) {
        (Some(MemberRole::Owner), None) if sole_owner(snapshot, channel, key) => {
            Err(Reason::LastOwner)
        }
        (Some(MemberRole::Owner), Some(_)) => Err(Reason::OwnerRole),
        (Some(_), None) => Ok(Some(Write::Remove)),
        (_, None) => Ok(None),
        (None, Some(MemberRole::Member)) => match &snapshot.community {
            None => Err(Reason::CommunityUnknown),
            Some(community) if !community.contains(key) => Err(Reason::NotCommunityMember),
            Some(_) => Ok(Some(Write::Put(MemberRole::Member))),
        },
        // A guest add is one put-user with the guest role: the person never
        // holds posting rights first.
        (None, Some(MemberRole::Guest)) => match &snapshot.community {
            None => Err(Reason::CommunityUnknown),
            Some(community) if !community.contains(key) => Err(Reason::NotCommunityMember),
            Some(_) => Ok(Some(Write::Put(MemberRole::Guest))),
        },
        (None, Some(_)) => Err(Reason::AddAsMember),
        (Some(_), Some(role)) => Ok(Some(Write::Put(role))),
    }
}

/// The delegated changes: the four transitions the grant names, each within
/// the owner's current role, as the relay decides them.
pub(super) fn plan_delegated(
    snapshot: &Snapshot,
    channel: Uuid,
    key: &PublicKey,
    permissions: Permissions,
    current: Option<MemberRole>,
    desired: Desired,
) -> Result<Option<Write>, Reason> {
    let owner_role = snapshot
        .channels
        .iter()
        .find(|view| view.channel.id == channel)
        .map(|view| view.role)
        .ok_or(Reason::IneligibleChannel)?;
    if desired == Desired::Guest {
        return Err(Reason::GuestFromSetup);
    }
    let (permission, owner_may, write) = match (current, desired.role()) {
        (Some(MemberRole::Owner), None) if sole_owner(snapshot, channel, key) => {
            return Err(Reason::LastOwner)
        }
        (Some(MemberRole::Owner), _) => return Err(Reason::OwnerRole),
        (Some(MemberRole::Admin), None) => return Err(Reason::DemoteFirst),
        (None, Some(MemberRole::Member)) => match &snapshot.community {
            None => return Err(Reason::CommunityUnknown),
            Some(community) if !community.contains(key) => return Err(Reason::NotCommunityMember),
            Some(_) => (
                Permission::ChannelMembers,
                owner_role.can_post(),
                Write::Put(MemberRole::Member),
            ),
        },
        (None, Some(_)) => return Err(Reason::AddAsMember),
        (Some(MemberRole::Member), None) => (
            Permission::ChannelMembers,
            owner_role.is_elevated(),
            Write::Remove,
        ),
        (Some(MemberRole::Member), Some(role @ MemberRole::Admin))
        | (Some(MemberRole::Admin), Some(role @ MemberRole::Member)) => (
            Permission::ChannelAdmins,
            owner_role.is_elevated(),
            Write::Put(role),
        ),
        _ => return Err(Reason::NotAllowed),
    };
    if !permissions.contains(permission) {
        Err(Reason::PermissionMissing)
    } else if !owner_may {
        Err(Reason::NotAllowed)
    } else {
        Ok(Some(write))
    }
}

/// The delegated request for a planned write from `current`.
pub(super) fn delegated_change(
    current: Option<MemberRole>,
    write: Write,
) -> super::delegated::Change {
    use super::delegated::Change;
    match (current, write) {
        (_, Write::Remove) => Change::Remove,
        (None, Write::Put(_)) => Change::Add,
        (Some(MemberRole::Admin), Write::Put(_)) => Change::Demote,
        (Some(_), Write::Put(_)) => Change::Promote,
    }
}

fn sole_owner(snapshot: &Snapshot, channel: Uuid, key: &PublicKey) -> bool {
    let members = snapshot
        .channels
        .iter()
        .find(|view| view.channel.id == channel)
        .and_then(|view| view.members.as_ref());
    let mut owners = members
        .into_iter()
        .flatten()
        .filter(|(_, role)| *role == MemberRole::Owner);
    matches!(owners.next(), Some((owner, _)) if owner == key) && owners.next().is_none()
}

/// Map a refused write to a reason code from the relay's refusal text, as
/// `e2e_channel_members` checks against a real relay.
pub(super) fn refusal(error: &CliError) -> Reason {
    let text = match error {
        CliError::Relay { body, .. } => body.as_str(),
        CliError::Other(message) | CliError::Conflict(message) => message.as_str(),
        CliError::Auth(_) => return Reason::RelayRefused,
        _ => return Reason::Unavailable,
    };
    if text.contains("channel is archived") {
        Reason::ChannelArchived
    } else if text.contains("grant does not include") {
        Reason::PermissionMissing
    } else if text.contains("no active delegation") {
        Reason::NoDelegation
    } else if text.contains("demote the admin") {
        Reason::DemoteFirst
    } else if text.contains("policy:") {
        Reason::PersonRefusesAdditions
    } else if text.contains("last owner") {
        Reason::LastOwner
    } else if text.contains("not authorized")
        || text.contains("only owners/admins")
        || text.contains("only members can add")
        || text.contains("not an active member")
        || text.contains("current channel role")
    {
        Reason::NotAllowed
    } else {
        Reason::RelayRefused
    }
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
    pubkey: String,
    role: Desired,
}

pub(super) fn parse_changes(input: &str) -> Result<Vec<(Uuid, PublicKey, Desired)>, CliError> {
    let input: SetInput = serde_json::from_str(input)
        .map_err(|e| CliError::Usage(format!("invalid channel member changes: {e}")))?;
    if input.changes.is_empty() || input.changes.len() > MAX_CHANGES {
        return Err(CliError::Usage(format!(
            "give between 1 and {MAX_CHANGES} channel member changes"
        )));
    }
    let mut seen = HashSet::new();
    input
        .changes
        .into_iter()
        .map(|change| {
            if change.pubkey.len() != 64
                || !change
                    .pubkey
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(CliError::Usage(
                    "pubkey must be 64 lowercase hex characters".into(),
                ));
            }
            let key = PublicKey::from_hex(&change.pubkey)
                .map_err(|e| CliError::Usage(format!("invalid pubkey: {e}")))?;
            if !seen.insert((change.channel_id, key)) {
                return Err(CliError::Usage(
                    "each channel and person may appear once".into(),
                ));
            }
            Ok((change.channel_id, key, change.role))
        })
        .collect()
}

/// What `set` did for one change before the re-read.
enum Outcome {
    /// Already at the desired role; nothing was sent.
    Unchanged,
    /// This host refused; nothing was sent.
    Refused(Reason),
    /// The write was sent; the relay refused it if a reason is attached.
    Sent(Write, Option<(Reason, String)>),
}

pub(super) async fn set(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
    input: &str,
) -> Result<Value, CliError> {
    let log = InviteLog::default_path()?;
    set_with(client, owner, acting, input, &log).await
}

/// [`set`] against an explicit invite log: a person's logged gateways follow
/// every change to the person. A restriction changes them first; a grant of
/// access changes the person first, and a newly added person is invited with
/// their live, bound gateways.
pub(super) async fn set_with(
    client: &BuzzClient,
    owner: PublicKey,
    acting: Acting,
    input: &str,
    log: &InviteLog,
) -> Result<Value, CliError> {
    let changes = parse_changes(input)?;
    // Each accepted write is applied to this copy, so removing two co-owners
    // in one apply keeps the second as the last owner.
    let mut before = load(client, owner, acting).await?;
    let mut outcomes = Vec::new();
    let mut gateway_rows: Vec<Vec<Value>> = Vec::new();
    for (channel, key, desired) in &changes {
        let current = before.role(*channel, key).flatten();
        let entry = log
            .entry(*channel, *key)?
            .filter(|entry| !entry.gateways.is_empty() || entry.pending.is_pending());
        let mut rows = Vec::new();
        // A restriction changes the person's gateways first.
        let restrict =
            restricts(current, *desired) || (*desired == Desired::Absent && current.is_none());
        // The person's change must be allowed before any gateway moves, and
        // a gateway only changes when its own target role does: an admin
        // demoted to member keeps member gateways.
        let gateways_change = restrict
            && !(current == Some(MemberRole::Admin) && *desired == Desired::Member)
            && plan(&before, *channel, key, *desired).is_ok();
        if gateways_change {
            // A removal ends any unfinished invite, so converge cannot add
            // the person back.
            if *desired == Desired::Absent
                && entry
                    .as_ref()
                    .is_some_and(|entry| entry.pending.is_invited())
            {
                log.update(*channel, *key, |current| {
                    current.pending = super::channel_invite::InvitePendingState::None;
                })?;
            }
            if let Some(entry) = entry.clone().filter(|e| !e.gateways.is_empty()) {
                rows = if *desired == Desired::Guest {
                    // To guest: the gateways become guests too, before the
                    // person, but only if the person's own change is allowed;
                    // otherwise nothing changes for anyone.
                    if plan(&before, *channel, key, Desired::Guest).is_ok() {
                        let rows =
                            follow_gateways(client, owner, acting, &entry, Desired::Guest).await?;
                        if rows.iter().any(|row| row["ok"] != true) {
                            // `converge` retries with the person's current role.
                            log.update(*channel, *key, |entry| {
                                entry.pending = super::channel_invite::InvitePendingState::Invited;
                            })?;
                        }
                        rows
                    } else {
                        Vec::new()
                    }
                } else {
                    remove_gateways(client, owner, acting, log, entry).await?
                };
            }
        }
        let outcome = match plan(&before, *channel, key, *desired) {
            Err(reason) => Outcome::Refused(reason),
            Ok(None) => Outcome::Unchanged,
            Ok(Some(write)) => {
                let hex = key.to_hex();
                let result = match (acting, write) {
                    (Acting::Gateway(_), write) => {
                        let current = before.role(*channel, key).flatten();
                        let change = delegated_change(current, write);
                        super::delegated::send_member_change(client, owner, *channel, *key, change)
                            .await
                    }
                    (Acting::Owner, Write::Put(role)) => {
                        super::channels::put_member(client, *channel, &hex, role).await
                    }
                    (Acting::Owner, Write::Remove) => {
                        super::channels::remove_member(client, *channel, &hex).await
                    }
                };
                if result.is_ok() {
                    before.applied(*channel, *key, write);
                }
                Outcome::Sent(
                    write,
                    result
                        .err()
                        .map(|error| (refusal(&error), error.to_string())),
                )
            }
        };
        if !restrict && *desired != Desired::Absent && !matches!(outcome, Outcome::Refused(_)) {
            let added = current.is_none() && matches!(outcome, Outcome::Sent(_, None));
            if added
                || entry
                    .as_ref()
                    .is_some_and(|entry| entry.pending.is_invited())
            {
                let report =
                    invite(client, owner, acting, log, *channel, *key, Some(*desired)).await?;
                rows = report["gateways"].as_array().cloned().unwrap_or_default();
            } else if let Some(entry) = entry.filter(|entry| !entry.gateways.is_empty()) {
                // A grant of access: the person is done, gateways follow.
                rows = follow_gateways(client, owner, acting, &entry, *desired).await?;
            }
        }
        gateway_rows.push(rows);
        outcomes.push(outcome);
    }
    let after = load(client, owner, acting).await;
    let mut warnings = before.warnings.clone();
    if let Err(error) = &after {
        warnings.push(format!("changes could not be re-read: {error}"));
    }
    let results: Vec<Value> = changes
        .iter()
        .zip(outcomes)
        .zip(gateway_rows)
        .map(|(((channel, key, desired), outcome), rows)| {
            let confirmed = after
                .as_ref()
                .ok()
                .and_then(|after| after.role(*channel, key));
            let reached = confirmed == Some(desired.role());
            // The re-read is authoritative for anything sent or skipped: a
            // refused write whose role was reached anyway is done, and an
            // accepted one not seen is not.
            let write = match &outcome {
                Outcome::Sent(write, _) => Some(*write),
                _ => None,
            };
            let gateways_ok = rows.iter().all(|row| row["ok"] != false);
            let (reason, detail) = match outcome {
                Outcome::Refused(reason) => (Some(reason), None),
                _ if reached && !gateways_ok => (Some(Reason::Unconfirmed), None),
                _ if reached => (None, None),
                Outcome::Sent(_, Some((reason, detail))) => (Some(reason), Some(detail)),
                Outcome::Unchanged | Outcome::Sent(_, None) => (Some(Reason::Unconfirmed), None),
            };
            json!({
                "channel_id": channel, "pubkey": key, "requested": desired,
                // The role a kind:9000 asked for, or "remove" for a kind:9001.
                "write": write.map(|write| match write {
                    Write::Put(role) => role.as_str(),
                    Write::Remove => "remove",
                }),
                "confirmed": confirmed.map(|role| role.map_or("absent", |role| role.as_str())),
                "ok": reason.is_none(), "reason": reason, "detail": detail,
                "gateways": rows,
            })
        })
        .collect();
    // No snapshot: callers re-read with `show`, and a large one could push
    // the report past the plugin's reader after the writes went out.
    Ok(json!({"results": results, "warnings": warnings}))
}

#[cfg(test)]
#[path = "channel_members_tests.rs"]
pub(super) mod tests;
