//! Add the daemon's gateway only to the owner's validated workspace channels.
//! Existing memberships are never removed, including non-workspace channels.
//! Direct messages, system, unknown and archived channels are never added.

use std::collections::HashSet;

use buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST;
use nostr::PublicKey;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::client::{extract_d_tag, BuzzClient};
use crate::error::CliError;

/// Membership and metadata reads fail visibly above this many events rather
/// than treating a truncated listing as complete.
const READ_BOUND: u32 = 2_000;

/// Channel types the gateway may join. Unknown types fail closed.
pub(super) const SHARED_TYPES: [&str; 2] = ["stream", "forum"];

/// One channel the owner belongs to, from its relay-signed kind:39000.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Channel {
    pub id: Uuid,
    pub name: String,
    /// The first `t` tag: `stream`, `forum`, `dm`, `system`, ...
    pub channel_type: String,
    pub private: bool,
    pub archived: bool,
}

impl Channel {
    pub(super) fn parse(event: &Value) -> Option<Self> {
        let tags = event.get("tags")?.as_array()?;
        let values = |tag: &Value| -> Vec<String> {
            tag.as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let tags: Vec<Vec<String>> = tags.iter().map(values).collect();
        let value = |name: &str| {
            tags.iter()
                .find(|tag| tag.first().map(String::as_str) == Some(name))
                .and_then(|tag| tag.get(1).cloned())
        };
        Some(Self {
            id: Uuid::parse_str(&extract_d_tag(event)).ok()?,
            name: value("name").unwrap_or_default(),
            channel_type: value("t")?,
            private: tags.iter().any(|tag| tag.len() == 1 && tag[0] == "private"),
            archived: value("archived").as_deref() == Some("true"),
        })
    }

    fn summary(&self) -> Value {
        json!({"channel_id": self.id, "name": self.name, "private": self.private})
    }
}

/// What sharing will change, decided without any I/O.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Plan {
    pub add: Vec<Channel>,
    pub present: Vec<Channel>,
    pub excluded: Vec<Channel>,
    /// Excluded channels the gateway already belongs to. Removing another
    /// member can need channel administration, so sharing only reports them.
    pub excluded_present: Vec<Channel>,
    /// Channels never shared: direct messages, system or unknown types, and
    /// archived channels, plus channels without an active owner workspace.
    pub skipped: usize,
}

/// Decide channel changes. Every `exclude` entry must match a channel by
/// UUID or exact name, so a typo cannot silently share a channel, except an
/// entry naming `pending`: a channel about to be created. That entry still
/// excludes the channel whenever it exists.
pub(super) fn plan(
    channels: Vec<Channel>,
    gateway_in: &HashSet<Uuid>,
    workspace_channels: &HashSet<Uuid>,
    exclude: &[String],
    pending: Option<&str>,
) -> Result<Plan, CliError> {
    let matches = |channel: &Channel, entry: &str| {
        Uuid::parse_str(entry).is_ok_and(|id| id == channel.id)
            || buzz_core::channel::canonical_channel_name(entry) == channel.name
    };
    let names_pending = |entry: &str| {
        pending.is_some_and(|name| buzz_core::channel::canonical_channel_name(entry) == name)
    };
    if let Some(unknown) = exclude.iter().find(|entry| {
        !names_pending(entry) && !channels.iter().any(|channel| matches(channel, entry))
    }) {
        return Err(CliError::Usage(format!(
            "--exclude {unknown:?} matches no channel you are in"
        )));
    }
    let mut plan = Plan::default();
    for channel in channels {
        if !SHARED_TYPES.contains(&channel.channel_type.as_str()) || channel.archived {
            plan.skipped += 1;
        } else if exclude.iter().any(|entry| matches(&channel, entry)) {
            if gateway_in.contains(&channel.id) {
                plan.excluded_present.push(channel.clone());
            }
            plan.excluded.push(channel);
        } else if !workspace_channels.contains(&channel.id) {
            plan.skipped += 1;
        } else if gateway_in.contains(&channel.id) {
            plan.present.push(channel);
        } else {
            plan.add.push(channel);
        }
    }
    for list in [
        &mut plan.add,
        &mut plan.present,
        &mut plan.excluded,
        &mut plan.excluded_present,
    ] {
        list.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    }
    Ok(plan)
}

/// Share the owner's workspace channels with `gateway` and return the report. A
/// gateway the community has not admitted yet gets no channels; the report
/// names the operator command instead.
pub(super) async fn share(
    client: &BuzzClient,
    gateway: PublicKey,
    exclude: &[String],
    pending: Option<&str>,
) -> Result<Value, CliError> {
    let gateway_hex = gateway.to_hex();
    let admission = admission(client, gateway).await?;
    if admission["admitted"] == false {
        return Ok(admission);
    }
    let channels = owner_channels(client).await?;
    let gateway_in: HashSet<Uuid> = channel_ids(client, &gateway_hex)
        .await?
        .into_iter()
        .collect();
    let selection = super::workspaces::load(client, client.keys().public_key()).await?;
    let workspace_channels = selection.workspaces.iter().map(|w| w.channel).collect();
    let plan = plan(channels, &gateway_in, &workspace_channels, exclude, pending)?;
    let (mut added, mut failed) = (Vec::new(), Vec::new());
    for channel in &plan.add {
        match add_member(client, channel.id, &gateway_hex).await {
            Ok(()) => added.push(channel.summary()),
            Err(error) => failed.push(json!({
                "channel_id": channel.id, "name": channel.name, "error": error.to_string(),
            })),
        }
    }
    let list =
        |channels: &[Channel]| -> Vec<Value> { channels.iter().map(Channel::summary).collect() };
    Ok(json!({
        "admitted": true,
        "added": added,
        "already_present": list(&plan.present),
        "excluded": list(&plan.excluded),
        // Still members: remove them with `buzz channels remove-member`.
        "excluded_but_present": list(&plan.excluded_present),
        "skipped": plan.skipped,
        "failed": failed,
    }))
}

pub(super) async fn admission(client: &BuzzClient, gateway: PublicKey) -> Result<Value, CliError> {
    let hex = gateway.to_hex();
    Ok(if admitted(client, &hex).await? {
        json!({"admitted": true})
    } else {
        json!({
            "admitted": false,
            "admin_command": format!("buzz-admin add-member --pubkey {hex} --role member"),
        })
    })
}

async fn owner_channels(client: &BuzzClient) -> Result<Vec<Channel>, CliError> {
    let ids = channel_ids(client, &client.keys().public_key().to_hex()).await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let id_set: HashSet<_> = ids.iter().copied().collect();
    Ok(client
        .query_all_bounded(json!({"kinds": [39000], "#d": ids}), READ_BOUND)
        .await?
        .iter()
        .filter_map(Channel::parse)
        .filter(|channel| id_set.contains(&channel.id))
        .collect())
}

/// This signed read also distinguishes a relay membership refusal from an empty roster.
pub(super) async fn onboarding(
    client: &BuzzClient,
    gateway: Option<nostr::PublicKey>,
    manager: PublicKey,
) -> Result<(), CliError> {
    let mut channels = owner_channels(client).await?;
    channels.retain(|channel| {
        SHARED_TYPES.contains(&channel.channel_type.as_str()) && !channel.archived
    });
    channels.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    let discovered = super::team::list_deployed(
        &super::team_journal_dir()?,
        client.relay_url(),
        &client.keys().public_key().to_hex(),
        &manager.to_hex(),
    );
    let (agents, catalog_error) = match discovered {
        Ok(agents) => (agents, None),
        Err(_) => (Vec::new(), Some("Local agent records could not be read. Setup and pairing remain available; repair the affected import journal before importing again.")),
    };
    let gateway_admitted = match gateway {
        Some(key) => Some(
            admitted(client, &key.to_hex()).await?
                && super::workspace_membership::active_gateways(client, client.keys().public_key())
                    .await?
                    .contains(&key),
        ),
        None => None,
    };
    // The hosted channel permissions the live grant delegates; null without
    // a gateway or a live grant.
    let gateway_permissions = match gateway {
        Some(key) => super::delegated::live_grant(client, client.keys().public_key(), key)
            .await?
            .map(|grant| {
                grant
                    .permissions()
                    .iter()
                    .map(|permission| permission.as_str())
                    .collect::<Vec<_>>()
            }),
        None => None,
    };
    // Unknown (null), never false or zero, when the rosters cannot be read.
    // Open channels are read apart, so one too large to read leaves the
    // private ones known.
    let (private, open): (Vec<Channel>, Vec<Channel>) = channels
        .iter()
        .cloned()
        .partition(|channel| channel.private);
    let mut audiences = super::channel_members::audiences(client, &private)
        .await
        .unwrap_or_default();
    audiences.extend(
        super::channel_members::audiences(client, &open)
            .await
            .unwrap_or_default(),
    );
    println!(
        "{}",
        json!({
            "channels": channels.iter().map(|channel| {
                let mut summary = channel.summary();
                let audience = audiences.get(&channel.id);
                // An open channel is never solo, even when its roster is unread.
                summary["solo"] = if channel.private {
                    json!(audience.map(|audience| audience.solo))
                } else {
                    json!(false)
                };
                summary["people"] = json!(audience.map(|audience| audience.people));
                summary
            }).collect::<Vec<_>>(),
            "agents": agents,
            "catalog_error": catalog_error,
            "gateway_admitted": gateway_admitted,
            "gateway_permissions": gateway_permissions,
        })
    );
    Ok(())
}

/// Whether the relay's NIP-43 member list names `gateway`. A relay that
/// publishes no list is treated as admitting it and refuses writes itself.
pub(super) async fn admitted(client: &BuzzClient, gateway: &str) -> Result<bool, CliError> {
    let response = client
        .query(&json!({"consistency": "strong", "kinds": [KIND_NIP43_MEMBERSHIP_LIST], "limit": 1}))
        .await?;
    let lists: Vec<Value> = serde_json::from_str(&response)
        .map_err(|_| CliError::Other("invalid community member list response".into()))?;
    let Some(list) = lists.first() else {
        return Ok(true);
    };
    Ok(list["tags"].as_array().is_some_and(|tags| {
        tags.iter().any(|tag| {
            tag.get(0).and_then(Value::as_str) == Some("member")
                && tag.get(1).and_then(Value::as_str) == Some(gateway)
        })
    }))
}

/// Channels whose current kind:39002 roster lists `pubkey`.
async fn channel_ids(client: &BuzzClient, pubkey: &str) -> Result<Vec<Uuid>, CliError> {
    Ok(client
        .query_all_bounded(json!({"kinds": [39002], "#p": [pubkey]}), READ_BOUND)
        .await?
        .iter()
        .filter_map(|event| Uuid::parse_str(&extract_d_tag(event)).ok())
        .collect())
}

/// Add `key` with the member role. Every membership write in `buzz paseo`
/// goes through this function, [`put_member`] or [`remove_member`].
pub(super) async fn add_member(
    client: &BuzzClient,
    channel: Uuid,
    key: &str,
) -> Result<(), CliError> {
    put_member(client, channel, key, buzz_sdk::MemberRole::Member).await
}

/// Add `key` with `role`, or change the role it holds.
pub(super) async fn put_member(
    client: &BuzzClient,
    channel: Uuid,
    key: &str,
    role: buzz_sdk::MemberRole,
) -> Result<(), CliError> {
    let builder = buzz_sdk::build_add_member(channel, key, Some(role))
        .map_err(|error| CliError::Other(format!("build_add_member failed: {error}")))?;
    write_membership(client, builder).await
}

/// Remove `key` from the channel.
pub(super) async fn remove_member(
    client: &BuzzClient,
    channel: Uuid,
    key: &str,
) -> Result<(), CliError> {
    let builder = buzz_sdk::build_remove_member(channel, key)
        .map_err(|error| CliError::Other(format!("build_remove_member failed: {error}")))?;
    write_membership(client, builder).await
}

/// Sign and submit a membership write as a new event. A duplicate reply can
/// only come from resending this same event, so it counts as written. The
/// relay applies an add in the transaction that stores it, so a stored add
/// is applied. It applies a removal after storing it, so a caller of
/// [`remove_member`] must confirm the result by reading the roster, as
/// `channel_agents` does.
async fn write_membership(
    client: &BuzzClient,
    builder: nostr::EventBuilder,
) -> Result<(), CliError> {
    let builder = super::super::unique_write(builder)?;
    let response = client.submit_event(client.sign_event(builder)?).await?;
    match super::super::parse_write_response(&response, "duplicate") {
        Ok(_) | Err(CliError::Conflict(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "channels_tests.rs"]
mod tests;
