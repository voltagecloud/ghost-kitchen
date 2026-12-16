//! Snapshot memberships once for new workers. A retry consults current rosters
//! and the pending IDs in the import journal, so it cannot enroll a worker in
//! a newly created channel or restore a membership the owner already removed.
use super::super::{channel_agents, channels, workspace_membership};
use crate::{client::BuzzClient, error::CliError};
use channel_agents::Presence;
use nostr::{Event, PublicKey};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) struct Target {
    pub name: String,
    id: Uuid,
    roster: Event,
}

impl Target {
    pub async fn join(&self, client: &BuzzClient, worker: &PublicKey) -> Result<(), CliError> {
        match channel_agents::presence(Some(&self.roster), worker) {
            Presence::Posting => return Ok(()),
            Presence::Unknown => {
                return Err(CliError::Other(
                    "worker membership could not be read".into(),
                ))
            }
            Presence::Absent => {
                super::join_worker(client, self.id, worker).await?;
                // A role-less invitation honors the channel's default, which can be guest.
                if workspace_membership::roster_role(client, self.id, *worker)
                    .await?
                    .is_some_and(|role| role.can_post())
                {
                    return Ok(());
                }
            }
            Presence::NonPosting => {}
        }
        Err(CliError::Other(
            "worker posting access is unconfirmed; grant the worker posting access and retry"
                .into(),
        ))
    }
}

pub(super) async fn discover(client: &BuzzClient) -> Result<BTreeMap<Uuid, Target>, CliError> {
    let owner = client.keys().public_key();
    let relay = channel_agents::relay_key(client).await?;
    let rows = channel_agents::strong(
        client,
        json!({"kinds":[39002],"authors":[relay],"#p":[owner]}),
    )
    .await?;
    let mut targets = BTreeMap::new();
    if rows.is_empty() {
        return Ok(targets);
    }
    let mut rosters =
        channel_agents::index_rosters(channel_agents::events(rows, "channel roster")?, relay)?;
    let ids: Vec<_> = rosters.keys().copied().collect();
    let metadata =
        channel_agents::strong(client, json!({"kinds":[39000],"authors":[relay],"#d":ids})).await?;
    for row in metadata {
        let channel = channels::Channel::parse(&row)
            .ok_or_else(|| CliError::Other("invalid channel metadata".into()))?;
        let roster = rosters
            .remove(&channel.id)
            .flatten()
            .ok_or_else(|| CliError::Other("missing or ambiguous channel roster".into()))?;
        if channel.archived || !channels::SHARED_TYPES.contains(&channel.channel_type.as_str()) {
            continue;
        }
        match channel_agents::presence(Some(&roster), &owner) {
            channel_agents::Presence::Posting => {
                targets.insert(
                    channel.id,
                    Target {
                        id: channel.id,
                        name: channel.name,
                        roster,
                    },
                );
            }
            channel_agents::Presence::Unknown => {
                return Err(CliError::Other("owner membership could not be read".into()))
            }
            _ => {}
        }
    }
    if !rosters.is_empty() {
        return Err(CliError::Other(
            "channel metadata is incomplete; retry registration".into(),
        ));
    }
    Ok(targets)
}
