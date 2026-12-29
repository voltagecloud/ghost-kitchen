use buzz_core::channel::MemberRole;
use buzz_sdk::gateway::Permission;
use nostr::{PublicKey, Timestamp};
use uuid::Uuid;

use super::paseo::{active_role, denied, lock_grant};
use crate::channel_members::{get_channel_tx, lock_channel_for_member_put};
use crate::{Db, Result};

impl Db {
    /// Check delegated channel access. Use the same writer and lock
    /// order as delegated changes. No roster or grant leaves the transaction.
    pub async fn authorize_delegated_channel_access(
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
            return Err(denied("delegated channel access unavailable"));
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
            return Err(denied("delegated channel access unavailable"));
        }
        tx.commit().await?;
        Ok(())
    }
}
