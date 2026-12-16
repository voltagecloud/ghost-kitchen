//! Shared workspaces (`voltage/paseo-shared-workspaces.md`, stage 1): a
//! channel is shared with the reader when the reader is a current member and
//! another current member (or that member's granted gateway) bound it to a
//! workspace record. Nothing else of a teammate's record is used.
//!
//! The selection is pure over signed events. [`load_shared_with`] performs
//! the strong, paged reads through any transport (the CLI client, or the
//! bridge's relay), and fails as a whole when one read fails.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;

use buzz_core::kind::{KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA, KIND_PROJECT};
use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use uuid::Uuid;

use super::workspaces::{self, channel_name, parse, tag_value};
use crate::error::CliError;

/// Maximum shared workspaces per reader, separate from the owned cap.
pub(crate) const MAX_SHARED: usize = 32;
/// Authors or channels per read.
pub(crate) const CHUNK: usize = 256;
/// Tag naming the owner on a record a gateway created for it.
const OWNER_TAG: &str = "buzz-owner";

/// One channel shared with the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedChannel {
    pub channel: Uuid,
    /// The relay channel name (kind 39000); never a teammate's record name.
    pub name: String,
    /// The reader's own roster role is a posting role.
    pub can_post: bool,
    /// Newest qualifying record, for ordering only.
    pub created_at: u64,
}

impl SharedChannel {
    /// The daemon directory name: `@` and the channel UUID.
    pub(crate) fn directory(&self) -> String {
        directory_of(self.channel)
    }

    /// The `shared[]` entry of `workspace list --with-shared`.
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "channel": self.channel,
            "name": self.name,
            "directory": self.directory(),
            "can_post": self.can_post,
        })
    }
}

/// `@<uuid>`, the reserved directory of a shared channel.
pub(crate) fn directory_of(channel: Uuid) -> String {
    format!("@{channel}")
}

/// The channel of a shared directory name, when it is exactly `@<canonical uuid>`.
pub(crate) fn channel_of_directory(directory: &str) -> Option<Uuid> {
    let channel = Uuid::parse_str(directory.strip_prefix('@')?).ok()?;
    (directory_of(channel) == directory).then_some(channel)
}

/// Complete selection.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SharedSelection {
    /// Newest qualifying record first, then lowest channel UUID; at most
    /// [`MAX_SHARED`].
    pub shared: Vec<SharedChannel>,
    /// Qualifying channels dropped by the cap, in the same order.
    pub over_cap: Vec<Uuid>,
}

/// A channel the reader belongs to.
struct Membership {
    role_can_post: bool,
    members: Vec<PublicKey>,
}

/// The current memberships of `reader` in relay-signed rosters. A roster that
/// does not verify, is malformed, does not list the reader exactly once, or
/// repeats a channel grants nothing.
fn memberships(
    reader: PublicKey,
    relay: PublicKey,
    rosters: &[Event],
) -> BTreeMap<Uuid, Membership> {
    let mut found: BTreeMap<Uuid, Option<Membership>> = BTreeMap::new();
    for roster in rosters {
        let Some(channel) = tag_value(roster, "d").and_then(|d| Uuid::parse_str(d).ok()) else {
            continue;
        };
        let membership = buzz_sdk::gateway::channel_role(roster, relay, channel, reader)
            .zip(super::channel_members::roster_members(roster))
            .map(|(role, members)| Membership {
                role_can_post: role.can_post(),
                members: members.into_iter().map(|(key, _)| key).collect(),
            });
        // Two rosters for one channel are ambiguous: fail closed.
        found
            .entry(channel)
            .and_modify(|slot| *slot = None)
            .or_insert(membership);
    }
    found
        .into_iter()
        .filter_map(|(channel, membership)| Some((channel, membership?)))
        .collect()
}

/// Every gateway named by a grant head of each of `members`, live or not.
type Gateways = HashMap<PublicKey, HashSet<PublicKey>>;

fn gateway_map(members: &[PublicKey], grants: &[Event]) -> Gateways {
    members
        .iter()
        .map(|m| {
            (
                *m,
                workspaces::granted_gateways(*m, grants)
                    .into_iter()
                    .collect(),
            )
        })
        .collect()
}

/// Whether `event` is a record that qualifies as `member`'s binding in
/// `channel`'s membership: signed by a current member other than the reader
/// with no `buzz-owner` tag, or by a gateway granted by a current member
/// other than the reader that names exactly that member.
fn confers(
    event: &Event,
    reader: PublicKey,
    members: &HashSet<PublicKey>,
    gateways: &Gateways,
) -> bool {
    let owners: Vec<_> = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some(OWNER_TAG))
        .collect();
    let eligible = |key: PublicKey| key != reader && members.contains(&key);
    // The reader's own gateway acts for the reader, so its untagged record is
    // the reader's, not a teammate's. Only the reader's own grants decide
    // this: another member's grant cannot name a key and so suppress that
    // key's records.
    let readers_gateway =
        |key: PublicKey| gateways.get(&reader).is_some_and(|set| set.contains(&key));
    match owners.as_slice() {
        [] => eligible(event.pubkey) && !readers_gateway(event.pubkey),
        [tag] => tag
            .as_slice()
            .get(1)
            .filter(|_| tag.as_slice().len() == 2)
            .and_then(|owner| PublicKey::from_hex(owner).ok())
            .is_some_and(|owner| {
                eligible(owner)
                    && gateways
                        .get(&owner)
                        .is_some_and(|set| set.contains(&event.pubkey))
            }),
        _ => false,
    }
}

/// Channels that pass rules 1, 2 and 4, with the reader's role.
fn candidates(
    reader: PublicKey,
    relay: PublicKey,
    owned: &HashSet<Uuid>,
    rosters: &[Event],
    metadata: &[Value],
) -> BTreeMap<Uuid, Membership> {
    memberships(reader, relay, rosters)
        .into_iter()
        .filter(|(channel, _)| {
            !owned.contains(channel) && workspaces::channel_state(*channel, metadata) == Some(false)
        })
        .collect()
}

/// The keys whose grant heads and records are read: the current members of
/// every candidate channel, deduplicated and sorted.
fn members_of(candidates: &BTreeMap<Uuid, Membership>) -> Vec<PublicKey> {
    let set: BTreeSet<PublicKey> = candidates
        .values()
        .flat_map(|m| m.members.iter().copied())
        .collect();
    set.into_iter().collect()
}

/// The record authors: the members plus the gateways their grant heads name.
fn record_authors(members: &[PublicKey], gateways: &Gateways) -> Vec<PublicKey> {
    let set: BTreeSet<PublicKey> = members
        .iter()
        .copied()
        .chain(gateways.values().flatten().copied())
        .collect();
    set.into_iter().collect()
}

fn select_from(
    reader: PublicKey,
    candidates: &BTreeMap<Uuid, Membership>,
    metadata: &[Value],
    gateways: &Gateways,
    records: &[Event],
) -> SharedSelection {
    // The newest head of each (signer, d) coordinate, before validation, so
    // an invalid replacement cannot revive an older binding.
    let mut heads: BTreeMap<(String, String), &Event> = BTreeMap::new();
    for event in records {
        if u32::from(event.kind.as_u16()) != KIND_PROJECT || event.verify().is_err() {
            continue;
        }
        let coordinate = (
            event.pubkey.to_hex(),
            tag_value(event, "d").unwrap_or_default().to_owned(),
        );
        if heads.get(&coordinate).is_none_or(|head| {
            (event.created_at, std::cmp::Reverse(event.id))
                > (head.created_at, std::cmp::Reverse(head.id))
        }) {
            heads.insert(coordinate, event);
        }
    }
    let member_sets: HashMap<Uuid, HashSet<PublicKey>> = candidates
        .iter()
        .map(|(channel, m)| (*channel, m.members.iter().copied().collect()))
        .collect();
    let mut newest: BTreeMap<Uuid, u64> = BTreeMap::new();
    for head in heads.into_values() {
        let Ok(record) = parse(head, metadata, false) else {
            continue;
        };
        let Some(members) = member_sets.get(&record.channel) else {
            continue;
        };
        if confers(head, reader, members, gateways) {
            let at = newest.entry(record.channel).or_insert(0);
            *at = (*at).max(record.created_at);
        }
    }
    let mut ordered: Vec<(Uuid, u64)> = newest.into_iter().collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut result = SharedSelection::default();
    for (channel, created_at) in ordered {
        if result.shared.len() >= MAX_SHARED {
            result.over_cap.push(channel);
            continue;
        }
        result.shared.push(SharedChannel {
            channel,
            name: channel_name(channel, metadata),
            can_post: candidates[&channel].role_can_post,
            created_at,
        });
    }
    result
}

/// Read and select the channels shared with `reader`. `read` runs one strong
/// filter to completion and fails when the read fails, exceeds its bound, or
/// does not advance; any such failure fails the whole load (no partial
/// result). `owned` is the channels of the reader's owned workspaces, which
/// are never shared.
pub(crate) async fn load_shared_with<F, Fut>(
    reader: PublicKey,
    relay: PublicKey,
    owned: &HashSet<Uuid>,
    mut read: F,
) -> Result<SharedSelection, CliError>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Vec<Event>, CliError>>,
{
    let rosters = read(json!({
        "kinds": [KIND_NIP29_GROUP_MEMBERS],
        "authors": [relay.to_hex()],
        "#p": [reader.to_hex()],
    }))
    .await?;
    let channels: Vec<String> = rosters
        .iter()
        .filter_map(|roster| tag_value(roster, "d").and_then(|d| Uuid::parse_str(d).ok()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|channel| !owned.contains(channel))
        .map(|channel| channel.to_string())
        .collect();
    let mut metadata = Vec::new();
    for chunk in channels.chunks(CHUNK) {
        for event in read(json!({"kinds": [KIND_NIP29_GROUP_METADATA], "#d": chunk})).await? {
            metadata.push(
                serde_json::to_value(event)
                    .map_err(|e| CliError::Other(format!("invalid channel metadata: {e}")))?,
            );
        }
    }
    let candidates = candidates(reader, relay, owned, &rosters, &metadata);
    let members = members_of(&candidates);
    let mut grants = Vec::new();
    for chunk in members.chunks(CHUNK) {
        grants.extend(
            read(json!({
                "kinds": [buzz_sdk::kind::KIND_AGENT_GATEWAY_DELEGATION],
                "authors": chunk.iter().map(PublicKey::to_hex).collect::<Vec<_>>(),
            }))
            .await?,
        );
    }
    let gateways = gateway_map(&members, &grants);
    let mut records = Vec::new();
    for chunk in record_authors(&members, &gateways).chunks(CHUNK) {
        records.extend(
            read(json!({
                "kinds": [KIND_PROJECT],
                "authors": chunk.iter().map(PublicKey::to_hex).collect::<Vec<_>>(),
            }))
            .await?,
        );
    }
    let selection = select_from(reader, &candidates, &metadata, &gateways, &records);
    for channel in &selection.over_cap {
        eprintln!("shared workspace {channel}: skipped, over the {MAX_SHARED} shared cap");
    }
    Ok(selection)
}

/// [`load_shared_with`] through the CLI client: strong, paged, bounded.
pub(crate) async fn load_shared(
    client: &crate::client::BuzzClient,
    reader: PublicKey,
    owned: &HashSet<Uuid>,
) -> Result<SharedSelection, CliError> {
    let relay = super::workspace_membership::relay_key(client).await?;
    load_shared_with(reader, relay, owned, |mut filter| async move {
        filter["consistency"] = json!("strong");
        client
            .query_all_bounded(filter, workspaces::READ_BOUND)
            .await?
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<Event>, _>>()
            .map_err(|e| CliError::Other(format!("invalid shared workspace response: {e}")))
    })
    .await
}

#[cfg(test)]
#[path = "shared_workspaces_tests.rs"]
mod tests;
