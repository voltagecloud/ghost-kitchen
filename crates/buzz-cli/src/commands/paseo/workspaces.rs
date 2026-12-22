//! Shared Paseo workspace contract. The bridge and `workspace list --owner`
//! share `select` and the metadata lookup helpers for identical validation,
//! ordering, caps, and directories.
use std::collections::{BTreeMap, HashSet};

use buzz_core::kind::KIND_PROJECT;
use nostr::{Event, PublicKey};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{client::BuzzClient, error::CliError};

/// Maximum number of active workspaces per owner.
pub(crate) const MAX_WORKSPACES: usize = 32;
/// Maximum distinct GitHub sources across active workspaces.
pub(crate) const MAX_SOURCES: usize = 64;
/// Exhaustive read bound; exceeding it fails the lookup, never truncates it.
pub(crate) const READ_BOUND: u32 = 10_000;

/// Validated owner-signed workspace, serialized by `workspace list`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Workspace {
    pub owner: PublicKey,
    /// The owner, or the gateway that created the workspace for it.
    pub signer: PublicKey,
    pub slug: String,
    pub name: String,
    pub channel: Uuid,
    pub sources: Vec<String>,
    pub directory: String,
    pub created_at: u64,
    /// `"channel"` when the record carries the public marker, else
    /// `"private"`. Whether the owner is public in the channel also depends
    /// on their other records there; see `buzz_sdk::workspace_activity`.
    pub activity: &'static str,
}

/// A rejected record, suitable for stderr without polluting list JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Skipped {
    pub slug: String,
    pub reason: String,
}

/// A workspace that is valid except that its channel is archived. The
/// daemon does not use it; Ghost Kitchen Setup lists it read-only.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct OnArchivedChannel {
    #[serde(flatten)]
    pub workspace: Workspace,
    pub channel_name: String,
}

/// Complete selection; callers must not reimplement filtering or ordering.
#[derive(Debug, Default)]
pub(crate) struct Selection {
    pub workspaces: Vec<Workspace>,
    pub skipped: Vec<Skipped>,
    /// Skipped only because their channel is archived, newest first. They
    /// take no workspace slot, so caps do not apply to them.
    pub on_archived_channels: Vec<OnArchivedChannel>,
    /// Channels shared with the reader. Empty unless the reader loaded them
    /// (the bridge does; see `shared_workspaces`).
    pub shared: Vec<super::shared_workspaces::SharedChannel>,
}

/// Stable directory identity, without filesystem access or symlink resolution.
pub(crate) fn directory_name(slug: &str) -> String {
    let bytes = slug.as_bytes();
    if !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(b))
    {
        slug.to_owned()
    } else {
        format!("_{}", &hex::encode(Sha256::digest(bytes))[..16])
    }
}

/// Require a canonical HTTPS GitHub repository URL, with no URL decorations.
pub(crate) fn validate_source(source: &str) -> Result<(), String> {
    let valid_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    let path = source
        .strip_prefix("https://github.com/")
        .ok_or("source must be https://github.com/<owner>/<repo>")?;
    let parts: Vec<_> = path.split('/').collect();
    if source.len() > 256 || parts.len() != 2 || !parts.iter().all(|s| valid_part(s)) {
        return Err("source must be at most 256 bytes and name one GitHub repository".into());
    }
    Ok(())
}

pub(crate) fn tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event
        .tags
        .iter()
        .find(|t| t.as_slice().first().map(String::as_str) == Some(name))
        .and_then(|t| t.as_slice().get(1).map(String::as_str))
}

/// Exact marker guard, also used before mutation of an existing project.
pub(crate) fn marked(event: &Event) -> bool {
    let tags: Vec<_> = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("buzz-paseo"))
        .collect();
    tags.len() == 1 && tags[0].as_slice() == ["buzz-paseo", "workspace"]
}

/// Borrowed view over a channel metadata event (`nostr::Event` or JSON `Value`),
/// letting callers that already hold typed `Event`s avoid `serde_json::to_value`.
pub(crate) trait MetadataEvent {
    fn is_group_metadata_for(&self, channel: Uuid) -> bool;
    fn is_stream_or_forum(&self) -> bool;
    fn is_archived(&self) -> bool;
    fn channel_name_for(&self, channel: Uuid) -> Option<String>;
}

impl MetadataEvent for Value {
    fn is_group_metadata_for(&self, channel: Uuid) -> bool {
        self["kind"] == 39000
            && self["tags"].as_array().is_some_and(|tags| {
                tags.iter().any(|t| {
                    t[0] == "d"
                        && t[1]
                            .as_str()
                            .is_some_and(|s| Uuid::parse_str(s).ok() == Some(channel))
                })
            })
    }

    fn is_stream_or_forum(&self) -> bool {
        let Some(tags) = self["tags"].as_array() else {
            return false;
        };
        tags.iter()
            .find(|t| t[0] == "t")
            .is_some_and(|tag| matches!(tag[1].as_str(), Some("stream" | "forum")))
    }

    fn is_archived(&self) -> bool {
        self["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|t| t[0] == "archived" && t[1] != "false"))
    }

    fn channel_name_for(&self, channel: Uuid) -> Option<String> {
        super::channels::Channel::parse(self)
            .filter(|c| c.id == channel)
            .map(|c| c.name)
    }
}

impl MetadataEvent for Event {
    fn is_group_metadata_for(&self, channel: Uuid) -> bool {
        self.kind.as_u16() == 39000
            && self.tags.iter().any(|t| {
                let parts = t.as_slice();
                parts.first().map(String::as_str) == Some("d")
                    && parts.get(1).and_then(|s| Uuid::parse_str(s).ok()) == Some(channel)
            })
    }

    fn is_stream_or_forum(&self) -> bool {
        self.tags
            .iter()
            .map(nostr::Tag::as_slice)
            .find(|t| t.first().map(String::as_str) == Some("t"))
            .is_some_and(|tag| matches!(tag.get(1).map(String::as_str), Some("stream" | "forum")))
    }

    fn is_archived(&self) -> bool {
        self.tags.iter().any(|t| {
            let parts = t.as_slice();
            parts.first().map(String::as_str) == Some("archived")
                && parts.get(1).map(String::as_str) != Some("false")
        })
    }

    fn channel_name_for(&self, channel: Uuid) -> Option<String> {
        let id = tag_value(self, "d").and_then(|d| Uuid::parse_str(d).ok())?;
        if id != channel {
            return None;
        }
        // Match `Channel::parse`: require a `t` tag with a value before reading `name`.
        tag_value(self, "t")?;
        Some(tag_value(self, "name").unwrap_or_default().to_owned())
    }
}

/// Channel policy: a workspace needs exactly one stream or forum channel,
/// unarchived. Returns `Some(archived)` for such a channel, None otherwise.
/// Metadata comes from the relay's authenticated, strong kind:39000 query,
/// never from project tags.
pub(crate) fn channel_state<M: MetadataEvent>(channel: Uuid, metadata: &[M]) -> Option<bool> {
    let mut matches = metadata.iter().filter(|e| e.is_group_metadata_for(channel));
    let event = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    event.is_stream_or_forum().then(|| event.is_archived())
}

/// The `name` of the channel's metadata, or "" when it has none.
pub(crate) fn channel_name<M: MetadataEvent>(channel: Uuid, metadata: &[M]) -> String {
    metadata
        .iter()
        .find_map(|event| event.channel_name_for(channel))
        .unwrap_or_default()
}

/// Record-level marker, `"channel"` or `"private"`; see
/// `buzz_sdk::workspace_activity::record_activity`. A gateway-signed record
/// is always private in slice 1.
fn activity_of(event: &Event) -> &'static str {
    if buzz_sdk::workspace_activity::record_activity(event) {
        buzz_sdk::workspace_activity::ACTIVITY_CHANNEL
    } else {
        "private"
    }
}

/// Validate one head. `archived_ok` accepts an archived channel.
pub(crate) fn parse<M: MetadataEvent>(
    event: &Event,
    metadata: &[M],
    archived_ok: bool,
) -> Result<Workspace, String> {
    buzz_sdk::validate_project_envelope(
        &event.tags.iter().cloned().collect::<Vec<_>>(),
        &event.content,
    )
    .map_err(|e| e.to_string())?;
    if !marked(event) {
        return Err("requires exactly one buzz-paseo workspace marker".into());
    }
    if event
        .tags
        .iter()
        .any(|t| t.as_slice().first().map(String::as_str) == Some("auth"))
    {
        return Err("NIP-OA agent records are not workspaces".into());
    }
    let slug = tag_value(event, "d").ok_or("missing slug")?;
    let channel = Uuid::parse_str(tag_value(event, "buzz-channel").ok_or("missing channel")?)
        .map_err(|_| "invalid channel UUID")?;
    match channel_state(channel, metadata) {
        Some(false) => {}
        Some(true) if archived_ok => {}
        _ => return Err("channel must be an unarchived stream or forum".into()),
    }
    let mut sources = Vec::new();
    for tag in event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("buzz-source"))
    {
        let [_, source] = tag.as_slice() else {
            return Err("invalid source tag".into());
        };
        validate_source(source)?;
        sources.push(source.clone());
    }
    if sources.len() > 16 {
        return Err("workspace exceeds 16 sources".into());
    }
    sources.sort();
    sources.dedup();
    Ok(Workspace {
        signer: event.pubkey,
        owner: event.pubkey,
        slug: slug.into(),
        name: tag_value(event, "name").unwrap_or(slug).into(),
        channel,
        sources,
        directory: directory_name(slug),
        created_at: event.created_at.as_secs(),
        activity: activity_of(event),
    })
}

/// Validate signed heads and select a deterministic bounded set. Newest heads
/// are chosen before validation, so an invalid replacement cannot revive an
/// older destination. Unmarked projects do not consume workspace slots.
pub(crate) fn select(owner: PublicKey, events: &[Event], metadata: &[Value]) -> Selection {
    select_with_gateways(owner, &[], events, metadata)
}

/// [`select`] that also accepts workspaces one of `gateways` created for
/// `owner` under a delegated create: signed by that gateway and naming the
/// owner in exactly one `buzz-owner` tag. The relay writes such a project
/// only through a delegated create checked against the owner's grant.
pub(crate) fn select_with_gateways(
    owner: PublicKey,
    gateways: &[PublicKey],
    events: &[Event],
    metadata: &[Value],
) -> Selection {
    select_with_directory(owner, gateways, events, metadata, directory_name)
}

/// [`select_with_gateways`] accepting typed `nostr::Event` metadata directly,
/// avoiding a `serde_json::to_value` round-trip when callers already hold `Event`s.
pub(crate) fn select_with_gateways_events(
    owner: PublicKey,
    gateways: &[PublicKey],
    events: &[Event],
    metadata: &[Event],
) -> Selection {
    select_with_directory(owner, gateways, events, metadata, directory_name)
}

/// Whether `event` is a workspace record `owner` or a trusted gateway signed.
pub(crate) fn signed_for(event: &Event, owner: PublicKey, gateways: &[PublicKey]) -> bool {
    let owners: Vec<_> = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some(OWNER_TAG))
        .collect();
    let owner_hex = owner.to_hex();
    if event.pubkey == owner {
        owners.is_empty()
    } else {
        gateways.contains(&event.pubkey)
            && matches!(owners.as_slice(), [tag] if tag.as_slice() == [OWNER_TAG, owner_hex.as_str()])
    }
}

/// Tag naming the owner on a workspace a gateway created for it.
const OWNER_TAG: &str = "buzz-owner";

fn select_with_directory<M: MetadataEvent>(
    owner: PublicKey,
    gateways: &[PublicKey],
    events: &[Event],
    metadata: &[M],
    directory: impl Fn(&str) -> String,
) -> Selection {
    let mut result = Selection::default();
    let mut heads: BTreeMap<(String, &str), &Event> = BTreeMap::new();
    for event in events {
        let slug = tag_value(event, "d").unwrap_or("<missing>");
        if !signed_for(event, owner, gateways)
            || u32::from(event.kind.as_u16()) != KIND_PROJECT
            || event.verify().is_err()
        {
            result.skipped.push(Skipped {
                slug: slug.into(),
                reason: "invalid owner, kind, or signature".into(),
            });
            continue;
        }
        // Each signer's coordinate has its own head; a slug two signers use
        // names one directory, which the collision rule below refuses.
        let coordinate = (event.pubkey.to_hex(), slug);
        if heads.get(&coordinate).is_none_or(|head| {
            (event.created_at, std::cmp::Reverse(event.id))
                > (head.created_at, std::cmp::Reverse(head.id))
        }) {
            heads.insert(coordinate, event);
        }
    }
    let mut candidates = Vec::new();
    for ((_, slug), head) in heads {
        if !head
            .tags
            .iter()
            .any(|t| t.as_slice().first().map(String::as_str) == Some("buzz-paseo"))
        {
            continue;
        }
        match parse(head, metadata, false) {
            Ok(mut workspace) => {
                workspace.owner = owner;
                workspace.directory = directory(slug);
                candidates.push(workspace);
            }
            Err(reason) => {
                if let Ok(mut workspace) = parse(head, metadata, true) {
                    workspace.owner = owner;
                    workspace.directory = directory(slug);
                    result.on_archived_channels.push(OnArchivedChannel {
                        channel_name: channel_name(workspace.channel, metadata),
                        workspace,
                    });
                }
                result.skipped.push(Skipped {
                    slug: slug.into(),
                    reason,
                });
            }
        }
    }
    result.on_archived_channels.sort_by(|a, b| {
        (b.workspace.created_at, &a.workspace.slug)
            .cmp(&(a.workspace.created_at, &b.workspace.slug))
    });
    candidates.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.slug.cmp(&b.slug)));
    let mut counts = BTreeMap::new();
    for w in &candidates {
        *counts.entry(w.directory.clone()).or_insert(0) += 1;
    }
    let mut sources = HashSet::new();
    for workspace in candidates {
        let mut next_sources = sources.clone();
        next_sources.extend(workspace.sources.iter().cloned());
        let reason = if counts[&workspace.directory] > 1 {
            Some("directory collision")
        } else if result.workspaces.len() >= MAX_WORKSPACES {
            Some("32 workspace cap")
        } else if next_sources.len() > MAX_SOURCES {
            Some("64 distinct source cap")
        } else {
            None
        };
        if let Some(reason) = reason {
            result.skipped.push(Skipped {
                slug: workspace.slug,
                reason: reason.into(),
            });
        } else {
            sources = next_sources;
            result.workspaces.push(workspace);
        }
    }
    result
}

/// Canonical channel UUIDs to read, deduplicated and sorted for stable batches.
pub(crate) fn metadata_ids(events: &[Event]) -> Vec<String> {
    let mut ids: Vec<_> = events
        .iter()
        .filter_map(|e| tag_value(e, "buzz-channel").and_then(|value| Uuid::parse_str(value).ok()))
        .map(|id| id.to_string())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Every gateway named by one of `owner`'s valid grant heads: live, expired,
/// or revoked. The owner keeps trusting the workspaces such a gateway created
/// after its grant lapses, is revoked, or is replaced by a new gateway key.
/// Each one was committed through a delegated create that the relay checked
/// against a live grant, and the relay refuses `buzz-owner` projects from any
/// other path, so a lapsed gateway cannot add or change one.
pub(crate) fn granted_gateways(owner: PublicKey, heads: &[Event]) -> Vec<PublicKey> {
    buzz_sdk::workspace_activity::granted_gateways(owner, heads)
}

/// Strong read of `owner`'s gateway grants: every gateway named by one of
/// its valid heads (see [`granted_gateways`]).
async fn read_granted_gateways(
    client: &BuzzClient,
    owner: PublicKey,
) -> Result<Vec<PublicKey>, CliError> {
    let heads: Vec<Event> = client
        .query_all_bounded(
            json!({"consistency":"strong", "kinds":[buzz_sdk::kind::KIND_AGENT_GATEWAY_DELEGATION], "authors":[owner]}),
            READ_BOUND,
        )
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|e| CliError::Other(format!("invalid gateway response: {e}")))?;
    Ok(granted_gateways(owner, &heads))
}

/// Strong read of the `30621` records of `owner` and `gateways`.
async fn read_records(
    client: &BuzzClient,
    owner: PublicKey,
    gateways: &[PublicKey],
) -> Result<Vec<Event>, CliError> {
    let authors: Vec<PublicKey> = std::iter::once(owner)
        .chain(gateways.iter().copied())
        .collect();
    client
        .query_all_bounded(
            json!({"consistency":"strong", "kinds":[KIND_PROJECT], "authors":authors}),
            READ_BOUND,
        )
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|e| CliError::Other(format!("invalid workspace response: {e}")))
}

/// Whether `owner` is a public owner in `channel` (Decision 1 of
/// `voltage/paseo-public-workspaces.md`). The rule itself lives in
/// `buzz_sdk::workspace_activity`, so every reader applies the same one.
pub(crate) async fn public_owner(
    client: &BuzzClient,
    owner: PublicKey,
    channel: Uuid,
) -> Result<bool, CliError> {
    // Always the owner's granted gateways, whoever reads: a gateway-signed
    // record in the channel keeps the owner private.
    let gateways = read_granted_gateways(client, owner).await?;
    let events = read_records(client, owner, &gateways).await?;
    Ok(buzz_sdk::workspace_activity::is_public_owner(
        &owner, channel, &events,
    ))
}

/// Strong, exhaustive read shared by bridge routing and daemon CLI output.
/// A failed read is an error, never an empty or partially validated selection.
/// Reads the owner's workspaces and those any gateway it has granted created
/// (see [`granted_gateways`]); a gateway reader adds its own.
pub(crate) async fn load(client: &BuzzClient, owner: PublicKey) -> Result<Selection, CliError> {
    // The owner's historical gateway heads count on both hosts, so a record
    // from a since-revoked gateway keeps binding; a gateway reader also
    // trusts its own key.
    let mut gateways = read_granted_gateways(client, owner).await?;
    let own = client.keys().public_key();
    if own != owner && !gateways.contains(&own) {
        gateways.push(own);
    }
    let events = read_records(client, owner, &gateways).await?;
    let ids = metadata_ids(&events);
    let mut metadata = Vec::new();
    for chunk in ids.chunks(256) {
        metadata.extend(
            client
                .query_all_bounded(
                    json!({"consistency":"strong", "kinds":[39000], "#d":chunk}),
                    READ_BOUND,
                )
                .await?,
        );
    }
    Ok(select_with_gateways(owner, &gateways, &events, &metadata))
}

#[cfg(test)]
#[path = "workspaces_tests.rs"]
mod tests;
