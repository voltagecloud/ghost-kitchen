//! Atomic hosted workspace approval, including the owner grant and project coordinate.
//!
//! The owner approves a hosted request with records it signed itself, or a
//! gateway creates a private channel and workspace with records it signed,
//! under its owner's live grant carrying [`Permission::ChannelCreate`].

use std::collections::HashSet;

use buzz_core::kind::KIND_AGENT_GATEWAY_DELEGATION;
use buzz_core::{CommunityId, StoredEvent};
use buzz_sdk::gateway::{self, Permission};
use nostr::{Event, PublicKey, Timestamp};
use uuid::Uuid;

use crate::archived_identities::lock_archive_state;
use crate::channel_members::{lock_channel_for_member_put, put_members_on, MemberPut};
use crate::replaceable::{
    gateway_coordinate_rows, lock_parameterized_coordinate, ParameterizedReplacePrecondition,
    ParameterizedReplaceStatus, GATEWAY_HEAD_LIMIT,
};
use crate::{AdmittedTx, Db, DbError, Result};

use super::{create_channel_with_event_in_transaction, ChannelCreate, NewChannel};

mod dispatch;
mod members;
pub(super) use members::active_role;
pub use members::{DelegatedMemberAction, DelegatedMemberChange, DelegatedMemberOutcome};

/// Who signed the records of a hosted workspace write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedSigner {
    /// The owner signed the project and channel records and the approval.
    Owner,
    /// The gateway signed them for `owner`, which this write must check
    /// against the owner's live grant.
    Gateway {
        /// Owner whose grant and channel authority the write uses.
        owner: PublicKey,
    },
}

/// Validated, directly owner-signed inputs to a hosted approval.
pub struct HostedWorkspaceApproval<'a> {
    /// Workspace project to claim, signed by `signer`.
    pub project: &'a Event,
    /// Who signed the project and channel records.
    pub signer: HostedSigner,
    /// Exact project address identifier.
    pub slug: &'a str,
    /// Workspace channel shared by both records.
    pub channel: Uuid,
    /// Gateway whose current delegation authorizes this approval.
    pub gateway: PublicKey,
    /// Optional teammate authorized by this approval.
    pub teammate: Option<PublicKey>,
    /// Optional initial channel and its create event. A gateway-signed
    /// write must create its channel.
    pub new_channel: Option<(&'a Event, NewChannel<'a>)>,
    /// The owner's agents to enroll. `None` enrolls every eligible agent
    /// (older owner approvals and gateway requests); `Some` enrolls only
    /// these, and every one must be an agent the owner owns.
    pub agents: Option<&'a [PublicKey]>,
}

/// Durable records available for dispatch after commit.
#[derive(Debug)]
pub struct HostedWorkspaceCommit {
    /// Project event when this operation claimed the slug.
    pub project: Option<StoredEvent>,
    /// Channel create event when this operation created the channel.
    pub channel: Option<StoredEvent>,
    /// Agent memberships to invalidate after commit.
    pub agents: Vec<Vec<u8>>,
}

pub(super) fn denied(reason: &str) -> DbError {
    DbError::AccessDenied(reason.into())
}

/// Lock the owner's grant coordinate for `key` through commit and return
/// its live head, so a revocation either commits first or waits for this write.
pub(super) async fn lock_grant(
    tx: &mut AdmittedTx,
    owner: PublicKey,
    key: PublicKey,
) -> Result<gateway::Live> {
    let owner_bytes = owner.to_bytes();
    let coordinate = key.to_hex();
    // Use the same coordinate lock as grant publication, renewal and revocation.
    lock_parameterized_coordinate(
        tx,
        KIND_AGENT_GATEWAY_DELEGATION as i32,
        &owner_bytes,
        &coordinate,
    )
    .await?;
    let rows = gateway_coordinate_rows(tx, &owner_bytes, &coordinate).await?;
    if rows.len() == GATEWAY_HEAD_LIMIT {
        return Err(denied("the gateway has no active delegation"));
    }
    let mut heads = Vec::with_capacity(rows.len());
    for row in rows {
        let stored = crate::event::row_to_stored_event(row)?
            .filter(|stored| stored.channel_id.is_none())
            .ok_or_else(|| denied("the gateway has no active delegation"))?;
        heads.push(stored.event);
    }
    gateway::live_heads(owner, &heads, Timestamp::now().as_secs())
        .into_iter()
        .find(|head| head.gateway() == key)
        .ok_or_else(|| denied("the gateway has no active delegation"))
}

/// Refuse unless the live grant delegates `permission`.
pub(super) fn require_permission(live: &gateway::Live, permission: Permission) -> Result<()> {
    if live.permissions().contains(permission) {
        Ok(())
    } else {
        Err(denied(&format!(
            "the gateway grant does not include the {} permission",
            permission.as_str()
        )))
    }
}

/// Whether `key` is one of the owner's live gateways. Owner-scoped reads
/// only: a head another author signed never makes a key a gateway here.
pub(super) async fn is_owner_gateway(
    tx: &mut AdmittedTx,
    owner: PublicKey,
    key: PublicKey,
) -> Result<bool> {
    let rows = gateway_coordinate_rows(tx, &owner.to_bytes(), &key.to_hex()).await?;
    let mut heads = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(stored) = crate::event::row_to_stored_event(row)? {
            heads.push(stored.event);
        }
    }
    Ok(
        gateway::live_heads(owner, &heads, Timestamp::now().as_secs())
            .iter()
            .any(|head| head.gateway() == key),
    )
}

async fn check_roster(
    tx: &mut AdmittedTx,
    channel: Uuid,
    owner: PublicKey,
    gateway: PublicKey,
    teammate: Option<PublicKey>,
) -> Result<bool> {
    let community = tx.community();
    let owner = owner.to_bytes();
    let teammate = teammate.map(|key| key.to_bytes());
    let gateway = gateway.to_bytes();
    let (eligible, gateway_posts): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (
            SELECT 1 FROM channels
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL AND archived_at IS NULL
               AND visibility = 'private' AND channel_type IN ('stream', 'forum')
         ) AND EXISTS (
            SELECT 1 FROM channel_members WHERE community_id = $1 AND channel_id = $2
              AND removed_at IS NULL AND pubkey = $3 AND role = 'owner'
         ) AND ($4::bytea IS NULL OR EXISTS (
            SELECT 1 FROM channel_members WHERE community_id = $1 AND channel_id = $2
              AND removed_at IS NULL AND pubkey = $4
         )) AND NOT EXISTS (
            SELECT 1 FROM channel_members m
             WHERE m.community_id = $1 AND m.channel_id = $2 AND m.removed_at IS NULL
               AND m.pubkey NOT IN ($3, $5) AND m.pubkey IS DISTINCT FROM $4
               AND NOT EXISTS (
                   SELECT 1 FROM users u WHERE u.community_id = m.community_id
                     AND u.pubkey = m.pubkey AND u.agent_owner_pubkey IS NOT NULL
               )
         ), EXISTS (
            SELECT 1 FROM channel_members WHERE community_id = $1 AND channel_id = $2
              AND removed_at IS NULL AND pubkey = $5 AND role <> 'guest'
         )",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(owner.as_slice())
    .bind(teammate.as_ref().map(<[u8; 32]>::as_slice))
    .bind(gateway.as_slice())
    .fetch_one(tx.conn())
    .await?;
    if !eligible {
        return Err(denied(
            "the private channel must match the approved human roster",
        ));
    }
    Ok(gateway_posts)
}

/// Most agents one delegated create may select.
pub const MAX_SELECTED_AGENTS: usize = 64;

// Add posting membership through the usual member write without touching
// sharing grants or existing posting roles. Ownership and the add policy are
// authoritative user state, while NIP-IA archive state is community-local.
// `selected` limits the enrollment to those agents; each must be one the
// owner owns, so a create never adds anyone else as an agent.
async fn enroll_owned_agents(
    tx: &mut AdmittedTx,
    channel: Uuid,
    owner: PublicKey,
    selected: Option<&[PublicKey]>,
) -> Result<Vec<Vec<u8>>> {
    let owner = owner.to_bytes();
    let selected: Option<Vec<Vec<u8>>> =
        selected.map(|keys| keys.iter().map(|key| key.to_bytes().to_vec()).collect());
    if let Some(keys) = &selected {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let distinct: HashSet<&Vec<u8>> = keys.iter().collect();
        if distinct.len() != keys.len() || keys.len() > MAX_SELECTED_AGENTS {
            return Err(denied(&format!(
                "select each agent at most once, and at most {MAX_SELECTED_AGENTS} agents"
            )));
        }
        let owned: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM users
             WHERE community_id = $1 AND agent_owner_pubkey = $2 AND pubkey <> $2
               AND pubkey = ANY($3)",
        )
        .bind(tx.community().as_uuid())
        .bind(owner.as_slice())
        .bind(keys)
        .fetch_one(tx.conn())
        .await?;
        if usize::try_from(owned).ok() != Some(keys.len()) {
            return Err(denied("a selected agent is not one of the owner's agents"));
        }
    }
    let candidates: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT u.pubkey FROM users u
         WHERE u.community_id = $1 AND u.agent_owner_pubkey = $2
           AND u.pubkey <> $2 AND u.deactivated_at IS NULL AND u.channel_add_policy <> 'nobody'
           AND ($4::bytea[] IS NULL OR u.pubkey = ANY($4))
           AND NOT EXISTS (
               SELECT 1 FROM channel_members m
                WHERE m.community_id = u.community_id AND m.channel_id = $3
                  AND m.pubkey = u.pubkey AND m.removed_at IS NULL AND m.role <> 'guest'
           )
         ORDER BY u.pubkey FOR SHARE OF u",
    )
    .bind(tx.community().as_uuid())
    .bind(owner.as_slice())
    .bind(channel)
    .bind(selected.as_deref())
    .fetch_all(tx.conn())
    .await?;
    if candidates.is_empty() {
        return Ok(candidates);
    }

    // Approval already holds the grant, optional teammate, slug and channel
    // locks. Archive writers take only their identity lock under community
    // admission. Approvals lock identities in the same pubkey order.
    let keys: Vec<_> = candidates.iter().map(hex::encode).collect();
    for key in &keys {
        lock_archive_state(tx, key).await?;
    }
    // Use a fresh statement snapshot after any competing archive commits.
    let archived: Vec<String> = sqlx::query_scalar(
        "SELECT pubkey FROM archived_identities WHERE community_id = $1 AND pubkey = ANY($2)",
    )
    .bind(tx.community().as_uuid())
    .bind(&keys)
    .fetch_all(tx.conn())
    .await?;
    let archived: HashSet<_> = archived.into_iter().collect();
    let agents: Vec<_> = candidates
        .into_iter()
        .zip(keys)
        .filter_map(|(agent, key)| (!archived.contains(&key)).then_some(agent))
        .collect();

    if !agents.is_empty() {
        let targets: Vec<_> = agents
            .iter()
            .map(|pubkey| MemberPut {
                pubkey,
                requested: Some(crate::channel::MemberRole::Member),
            })
            .collect();
        for outcome in put_members_on(tx, channel, &targets, Some(&owner)).await? {
            outcome?;
        }
    }
    Ok(agents)
}

// Explicit ID deletion can bypass the address replacement lock. Lock the
// precise live event through commit before confirming an ambiguous write.
pub(super) async fn lock_live_event(
    tx: &mut AdmittedTx,
    id: nostr::EventId,
    channel: Option<Uuid>,
) -> Result<bool> {
    Ok(sqlx::query(
        "SELECT 1 FROM events WHERE community_id = $1 AND id = $2
         AND channel_id IS NOT DISTINCT FROM $3 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(tx.community().as_uuid())
    .bind(id.as_bytes().as_slice())
    .bind(channel)
    .fetch_optional(tx.conn())
    .await?
    .is_some())
}

// Readers place a gateway-signed workspace beside the owner's own; one slug
// names one directory, so the owner's coordinate must stay free.
async fn owner_project_exists(tx: &mut AdmittedTx, owner: PublicKey, slug: &str) -> Result<bool> {
    lock_parameterized_coordinate(
        tx,
        buzz_core::kind::KIND_PROJECT as i32,
        &owner.to_bytes(),
        slug,
    )
    .await?;
    Ok(sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3
         AND d_tag = $4 AND deleted_at IS NULL LIMIT 1",
    )
    .bind(tx.community().as_uuid())
    .bind(buzz_core::kind::KIND_PROJECT as i32)
    .bind(owner.to_bytes().as_slice())
    .bind(slug)
    .fetch_optional(tx.conn())
    .await?
    .is_some())
}

impl Db {
    /// Commit the project and all initial channel changes under one grant and
    /// one project-coordinate claim. Any refusal rolls all of them back.
    pub async fn approve_hosted_workspace(
        &self,
        community: CommunityId,
        approval: HostedWorkspaceApproval<'_>,
    ) -> Result<HostedWorkspaceCommit> {
        let HostedWorkspaceApproval {
            project,
            signer,
            slug,
            channel,
            gateway,
            teammate,
            new_channel,
            agents: selected_agents,
        } = approval;
        let owner = match signer {
            HostedSigner::Owner => project.pubkey,
            HostedSigner::Gateway { owner } => {
                if project.pubkey != gateway || teammate.is_some() || new_channel.is_none() {
                    return Err(denied(
                        "a gateway may only create a new private channel and its workspace",
                    ));
                }
                owner
            }
        };
        let mut tx = self.begin_event_write_transaction(community).await?;
        let live = lock_grant(&mut tx, owner, gateway).await?;
        if signer != HostedSigner::Owner {
            require_permission(&live, Permission::ChannelCreate)?;
        }
        let expires_at = live.expires_at();
        if let Some(teammate) = teammate {
            if !crate::relay_members::lock_active_relay_member(&mut tx, &teammate.to_hex()).await? {
                return Err(denied("the approved teammate is not a community member"));
            }
        }
        let reserved = self
            .replace_parameterized_event_in_transaction(
                &mut tx,
                project,
                slug,
                None,
                ParameterizedReplacePrecondition::CreateOnly,
            )
            .await?;
        let mut stored_channel = None;
        let mut agents = Vec::new();
        match reserved.status {
            ParameterizedReplaceStatus::Duplicate => {
                if !lock_live_event(&mut tx, project.id, None).await? {
                    return Err(denied(
                        "the approved workspace project is no longer current",
                    ));
                }
                lock_channel_for_member_put(&mut tx, channel).await?;
                if let Some((event, _)) = new_channel {
                    if !lock_live_event(&mut tx, event.id, Some(channel)).await? {
                        return Err(denied("another approval created the workspace channel"));
                    }
                }
                // A gateway replay of the same request returns its result even
                // after members changed through later delegated requests.
                if signer == HostedSigner::Owner
                    && !check_roster(&mut tx, channel, owner, gateway, teammate).await?
                {
                    return Err(denied("the approved workspace no longer has its gateway"));
                }
            }
            ParameterizedReplaceStatus::Inserted => {
                if signer != HostedSigner::Owner
                    && owner_project_exists(&mut tx, owner, slug).await?
                {
                    return Err(denied("the requested workspace slug already exists"));
                }
                if let Some((event, settings)) = new_channel {
                    match create_channel_with_event_in_transaction(
                        &mut tx, channel, settings, event,
                    )
                    .await?
                    {
                        ChannelCreate::Created(event) => stored_channel = Some(*event),
                        ChannelCreate::Exists { .. } => {
                            return Err(denied("the requested channel already exists"))
                        }
                    }
                } else {
                    lock_channel_for_member_put(&mut tx, channel).await?;
                    if !check_roster(&mut tx, channel, owner, gateway, teammate).await? {
                        let gateway_bytes = gateway.to_bytes();
                        let owner_bytes = owner.to_bytes();
                        let result = put_members_on(
                            &mut tx,
                            channel,
                            &[MemberPut {
                                pubkey: &gateway_bytes,
                                requested: Some(crate::channel::MemberRole::Member),
                            }],
                            Some(&owner_bytes),
                        )
                        .await?;
                        for outcome in result {
                            outcome?;
                        }
                    }
                }
                agents = enroll_owned_agents(&mut tx, channel, owner, selected_agents).await?;
            }
            _ => return Err(denied("the requested workspace slug already exists")),
        }
        // Recheck time after waiting for the project and channel locks.
        if expires_at <= Timestamp::now().as_secs() {
            return Err(denied("the gateway has no active delegation"));
        }
        tx.commit().await?;
        Ok(HostedWorkspaceCommit {
            project: (reserved.status == ParameterizedReplaceStatus::Inserted)
                .then_some(reserved.event),
            channel: stored_channel,
            agents,
        })
    }
}

#[cfg(test)]
mod postgres_tests;
