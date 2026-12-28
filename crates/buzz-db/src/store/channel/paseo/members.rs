//! One delegated channel-membership change, decided and committed under the
//! owner's grant, the channel membership lock, and the owner's current role.
//!
//! The gateway signs the request; the relay stores it in the channel in the
//! same transaction as the change. The stored request records who signed and
//! makes an exact retry a no-op. Only people change here: never the owner,
//! the gateway, another of the owner's gateways, or an agent.

use buzz_core::{
    channel::{ChannelType, MemberRole},
    StoredEvent,
};
use buzz_sdk::gateway::Permission;
use nostr::{Event, PublicKey, Timestamp};
use uuid::Uuid;

use crate::channel_members::{
    get_active_role_tx, get_channel_tx, lock_channel_for_member_put, put_members_on, MemberPut,
};
use crate::{AdmittedTx, Db, DbError, Result};

use super::{denied, is_owner_gateway, lock_grant, lock_live_event, require_permission};

/// The transitions a gateway may request. Each names exactly one prior and
/// one resulting role, so ownership, guests and bots never change here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegatedMemberChange {
    /// Absent to member. Needs [`Permission::ChannelMembers`].
    Add,
    /// Member to absent. Needs [`Permission::ChannelMembers`]; an admin must
    /// be demoted first.
    Remove,
    /// Member to admin. Needs [`Permission::ChannelAdmins`].
    Promote,
    /// Admin to member. Needs [`Permission::ChannelAdmins`].
    Demote,
}

impl DelegatedMemberChange {
    fn permission(self) -> Permission {
        match self {
            Self::Add | Self::Remove => Permission::ChannelMembers,
            Self::Promote | Self::Demote => Permission::ChannelAdmins,
        }
    }

    /// The (prior, resulting) roles, `None` meaning absent.
    fn transition(self) -> (Option<MemberRole>, Option<MemberRole>) {
        match self {
            Self::Add => (None, Some(MemberRole::Member)),
            Self::Remove => (Some(MemberRole::Member), None),
            Self::Promote => (Some(MemberRole::Member), Some(MemberRole::Admin)),
            Self::Demote => (Some(MemberRole::Admin), Some(MemberRole::Member)),
        }
    }

    /// Whether the owner's current role covers this change: posting members
    /// may add people as members; removal and role changes need an owner or
    /// admin, as for the owner's own kind:9000 and kind:9001.
    fn owner_may(self, owner_role: MemberRole) -> bool {
        match self {
            Self::Add => owner_role.can_post(),
            Self::Remove | Self::Promote | Self::Demote => owner_role.is_elevated(),
        }
    }
}

/// A validated, gateway-signed membership request.
pub struct DelegatedMemberAction<'a> {
    /// Owner whose grant and channel role authorize the change.
    pub owner: PublicKey,
    /// The request, signed by the gateway and scoped to `channel`.
    pub request: &'a Event,
    /// Channel to change.
    pub channel: Uuid,
    /// Person to change.
    pub target: PublicKey,
    /// Requested transition.
    pub change: DelegatedMemberChange,
}

/// What a committed request did.
#[derive(Debug)]
pub enum DelegatedMemberOutcome {
    /// The request was stored now. `changed` is false when the person already
    /// held the resulting role, so nothing else was written.
    Applied {
        /// The stored request.
        stored: Box<StoredEvent>,
        /// Whether the membership changed.
        changed: bool,
    },
    /// The same signed request was already committed; nothing was written.
    Duplicate,
}

fn parse_role(role: Option<String>) -> Result<Option<MemberRole>> {
    role.map(|role| {
        role.parse()
            .map_err(|_| DbError::InvalidData(format!("invalid role in database: {role}")))
    })
    .transpose()
}

pub(super) async fn active_role(
    tx: &mut AdmittedTx,
    channel: Uuid,
    key: &PublicKey,
) -> Result<Option<MemberRole>> {
    let community = tx.community();
    parse_role(get_active_role_tx(tx.conn(), community, channel, &key.to_bytes()).await?)
}

/// Refuse keys this path never changes, and a person whose own channel-add
/// policy refuses additions by others. `users` rows are created on first
/// sight, so a person without one keeps the default `anyone`.
async fn check_target(
    tx: &mut AdmittedTx,
    action: &DelegatedMemberAction<'_>,
    gateway: PublicKey,
) -> Result<()> {
    let target = action.target;
    if target == action.owner || target == gateway {
        return Err(denied(
            "a gateway cannot change its owner's or its own membership",
        ));
    }
    let user: Option<(Option<Vec<u8>>, String)> = sqlx::query_as(
        "SELECT agent_owner_pubkey, channel_add_policy::text FROM users
         WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
    )
    .bind(tx.community().as_uuid())
    .bind(target.to_bytes().as_slice())
    .fetch_optional(tx.conn())
    .await?;
    if user.as_ref().is_some_and(|(owner, _)| owner.is_some()) {
        return Err(denied(
            "agents join channels through agent sharing, not member management",
        ));
    }
    if is_owner_gateway(tx, action.owner, target).await? {
        return Err(denied("gateways are managed in Ghost Kitchen Setup"));
    }
    if action.change == DelegatedMemberChange::Add {
        match user.as_ref().map(|(_, policy)| policy.as_str()) {
            None | Some("anyone") => {}
            Some("nobody") => {
                return Err(denied(
                    "policy:nobody — this person has disabled additions by others",
                ))
            }
            Some(_) => {
                return Err(denied(
                    "policy:owner_only — this person has disabled additions by others",
                ))
            }
        }
        if !crate::relay_members::lock_active_relay_member(tx, &target.to_hex()).await? {
            return Err(denied("the person is not a community member"));
        }
    }
    Ok(())
}

impl Db {
    /// One decision for a hosted linked read. Use the same writer and lock
    /// order as delegated changes. No roster or grant leaves the transaction.
    pub async fn authorize_linked_read(
        &self,
        community: buzz_core::CommunityId,
        owner: PublicKey,
        gateway: PublicKey,
        channel: Uuid,
    ) -> Result<()> {
        let mut tx = self.begin_event_write_transaction(community).await?;
        let live = lock_grant(&mut tx, owner, gateway).await?;
        let permissions = live.permissions();
        if owner == gateway
            || !(permissions.contains(Permission::ChannelMembers)
                || permissions.contains(Permission::ChannelAdmins))
        {
            return Err(denied("linked read unavailable"));
        }
        lock_channel_for_member_put(&mut tx, channel).await?;
        let record = get_channel_tx(tx.conn(), community, channel).await?;
        if record.archived_at.is_some()
            || !matches!(record.channel_type.as_str(), "stream" | "forum")
            || !active_role(&mut tx, channel, &owner).await?.is_some_and(|role| role.can_post() && role != MemberRole::Bot)
            || !active_role(&mut tx, channel, &gateway).await?.is_some_and(|role| role.can_post())
            // Time can advance while waiting for the membership lock.
            || live.expires_at() <= Timestamp::now().as_secs()
        {
            return Err(denied("linked read unavailable"));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Apply one gateway-requested membership change and store the request,
    /// or refuse it whole. Every check reads state locked through commit: the
    /// owner's grant coordinate, then the channel membership lock.
    pub async fn apply_delegated_member_change(
        &self,
        community: buzz_core::CommunityId,
        action: DelegatedMemberAction<'_>,
    ) -> Result<DelegatedMemberOutcome> {
        let gateway = action.request.pubkey;
        let mut tx = self.begin_event_write_transaction(community).await?;
        let live = lock_grant(&mut tx, action.owner, gateway).await?;
        require_permission(&live, action.change.permission())?;
        lock_channel_for_member_put(&mut tx, action.channel).await?;
        // A replay of a committed request returns before any check that
        // later changes could now fail.
        if lock_live_event(&mut tx, action.request.id, Some(action.channel)).await? {
            return Ok(DelegatedMemberOutcome::Duplicate);
        }

        let channel = get_channel_tx(tx.conn(), community, action.channel).await?;
        if channel.archived_at.is_some() {
            return Err(denied("channel is archived"));
        }
        if !matches!(
            channel.channel_type,
            ChannelType::Stream | ChannelType::Forum
        ) {
            return Err(denied(
                "only stream and forum channels have delegated member management",
            ));
        }
        if !active_role(&mut tx, action.channel, &gateway)
            .await?
            .is_some_and(|role| role.can_post())
        {
            return Err(denied("the gateway is not a posting member of the channel"));
        }
        let owner_role = active_role(&mut tx, action.channel, &action.owner).await?;
        if !owner_role.is_some_and(|role| action.change.owner_may(role)) {
            return Err(denied(
                "the owner's current channel role does not allow this change",
            ));
        }
        check_target(&mut tx, &action, gateway).await?;

        let current = active_role(&mut tx, action.channel, &action.target).await?;
        let (from, to) = action.change.transition();
        let changed = if current == to {
            false
        } else if current == from {
            let target = action.target.to_bytes();
            match to {
                Some(role) => {
                    // A new member records the gateway as inviter and is
                    // decided with its posting role; a role change is decided
                    // with the owner's elevated role, as the owner's own
                    // kind:9000 would be.
                    let actor = match action.change {
                        DelegatedMemberChange::Add => gateway.to_bytes(),
                        _ => action.owner.to_bytes(),
                    };
                    let put = MemberPut {
                        pubkey: &target,
                        requested: Some(role),
                    };
                    for outcome in
                        put_members_on(&mut tx, action.channel, &[put], Some(&actor)).await?
                    {
                        outcome?;
                    }
                }
                None => {
                    sqlx::query(
                        "UPDATE channel_members SET removed_at = clock_timestamp(),
                         sync_modified_at = clock_timestamp(), removed_by = $4
                         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3
                           AND removed_at IS NULL",
                    )
                    .bind(community.as_uuid())
                    .bind(action.channel)
                    .bind(target.as_slice())
                    .bind(gateway.to_bytes().as_slice())
                    .execute(tx.conn())
                    .await?;
                }
            }
            true
        } else {
            return Err(denied(match (action.change, current) {
                (DelegatedMemberChange::Remove, Some(MemberRole::Admin)) => {
                    "demote the admin to a member before removing them"
                }
                (_, Some(MemberRole::Owner)) => "channel owners do not change here",
                (_, None) => "the person is not a member of the channel",
                (DelegatedMemberChange::Add, Some(_)) => {
                    "the person is already in the channel with another role"
                }
                _ => "the person's current role does not allow this change",
            }));
        };

        let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
            &mut tx,
            action.request,
            Some(action.channel),
            None,
        )
        .await?;
        if !inserted {
            return Ok(DelegatedMemberOutcome::Duplicate);
        }
        // Recheck time after waiting for the grant and channel locks.
        if live.expires_at() <= Timestamp::now().as_secs() {
            return Err(denied("the gateway has no active delegation"));
        }
        tx.commit().await?;
        Ok(DelegatedMemberOutcome::Applied {
            stored: Box::new(stored),
            changed,
        })
    }
}

#[cfg(test)]
#[path = "members_postgres_tests.rs"]
mod postgres_tests;
