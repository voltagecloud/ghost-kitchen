use buzz_core::channel::{ChannelType, MemberRole};
use buzz_sdk::gateway::Permission;
use chrono::{DateTime, Utc};
use nostr::{PublicKey, Timestamp};
use sqlx::Row;
use uuid::Uuid;

use super::paseo::{active_role, denied, lock_grant};
use super::{decode_channel_type, decode_channel_visibility};
use crate::channel_members::lock_channel_for_member_put;
use crate::{Db, DbError, Result};

fn allows_delegated_channel_type(raw: &str) -> bool {
    matches!(
        decode_channel_type(raw),
        Ok(ChannelType::Stream | ChannelType::Forum)
    )
}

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
        let row = sqlx::query(
            "SELECT archived_at, channel_type::text AS channel_type, visibility::text AS visibility \
             FROM channels WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_optional(tx.conn())
        .await?
        .ok_or(DbError::ChannelNotFound(channel))?;
        let archived_at: Option<DateTime<Utc>> = row.try_get("archived_at")?;
        let channel_type: String = row.try_get("channel_type")?;
        let visibility: String = row.try_get("visibility")?;
        decode_channel_visibility(&visibility)?;
        if archived_at.is_some()
            || !allows_delegated_channel_type(&channel_type)
            || !active_role(&mut tx, channel, &owner)
                .await?
                .is_some_and(|role| role.can_post() && role != MemberRole::Bot)
            || !active_role(&mut tx, channel, &gateway)
                .await?
                .is_some_and(|role| role.can_post())
            // Time can advance while waiting for the membership lock.
            || live.expires_at() <= Timestamp::now().as_secs()
        {
            return Err(denied("delegated channel access unavailable"));
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegated_channel_type_allows_only_stream_and_forum() {
        assert!(allows_delegated_channel_type(ChannelType::Stream.as_str()));
        assert!(allows_delegated_channel_type(ChannelType::Forum.as_str()));
        for unsupported in [
            ChannelType::Dm.as_str(),
            ChannelType::Workflow.as_str(),
            ChannelType::System.as_str(),
        ] {
            assert!(
                !allows_delegated_channel_type(unsupported),
                "expected unsupported channel type {unsupported:?} to be denied"
            );
        }
        for invalid in [
            "",
            " ",
            "STREAM",
            "Forum",
            " stream",
            "stream ",
            "stream\n",
            "future_type",
            "unknown",
        ] {
            assert!(
                !allows_delegated_channel_type(invalid),
                "expected unknown or malformed channel type {invalid:?} to be denied"
            );
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn delegated_channel_access_allows_stream_and_forum_and_denies_other_and_unknown_types() {
        use buzz_core::CommunityId;
        use buzz_sdk::gateway::{Delegation, Permissions};
        use nostr::Keys;

        use crate::test_support::{database_url, ScratchDb};

        let (pool, _scratch) =
            ScratchDb::migrated(&database_url(), "delegated_channel_types").await;
        sqlx::query("ALTER TYPE channel_type ADD VALUE 'future_type'")
            .execute(&pool)
            .await
            .expect("add future channel type");
        sqlx::query("ALTER TYPE channel_visibility ADD VALUE 'future_visibility'")
            .execute(&pool)
            .await
            .expect("add future channel visibility");
        let db = Db::from_pool(pool.clone());
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("delegated-types-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .unwrap();

        let owner = Keys::generate();
        let gateway = Keys::generate();
        let now = Timestamp::now().as_secs();
        let permissions: Permissions = Permission::ALL.into_iter().collect();
        let grant = Delegation::grant_with(gateway.public_key(), now + 600, now, permissions)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap();
        db.replace_parameterized_event(community, &grant, &gateway.public_key().to_hex(), None)
            .await
            .unwrap();

        for (channel_type, allowed) in [
            ("stream", true),
            ("forum", true),
            ("dm", false),
            ("workflow", false),
            ("system", false),
            ("future_type", false),
        ] {
            let channel = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO channels (community_id, id, name, visibility, channel_type, created_by) \
                 VALUES ($1, $2, $3, 'open', $4::channel_type, $5)",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .bind(format!("ch-{channel_type}"))
            .bind(channel_type)
            .bind(owner.public_key().to_bytes().as_slice())
            .execute(&pool)
            .await
            .unwrap();
            for (pubkey, role) in [
                (owner.public_key(), "owner"),
                (gateway.public_key(), "member"),
            ] {
                sqlx::query(
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                     VALUES ($1, $2, $3, $4::member_role)",
                )
                .bind(community.as_uuid())
                .bind(channel)
                .bind(pubkey.to_bytes().as_slice())
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
            }

            let result = db
                .authorize_delegated_channel_access(
                    community,
                    owner.public_key(),
                    gateway.public_key(),
                    channel,
                )
                .await;
            if allowed {
                assert!(
                    result.is_ok(),
                    "expected {channel_type:?} to be allowed, got {result:?}"
                );
            } else {
                match result {
                    Err(DbError::AccessDenied(message)) => {
                        assert!(
                            message.contains("unavailable"),
                            "unexpected denial for {channel_type:?}: {message}"
                        );
                    }
                    other => panic!("expected AccessDenied for {channel_type:?}, got {other:?}"),
                }
            }
        }

        for (visibility, expected_ok) in [("private", true), ("future_visibility", false)] {
            let channel = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO channels (community_id, id, name, visibility, channel_type, created_by) \
                 VALUES ($1, $2, $3, $4::channel_visibility, 'stream'::channel_type, $5)",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .bind(format!("ch-vis-{visibility}"))
            .bind(visibility)
            .bind(owner.public_key().to_bytes().as_slice())
            .execute(&pool)
            .await
            .unwrap();
            for (pubkey, role) in [
                (owner.public_key(), "owner"),
                (gateway.public_key(), "member"),
            ] {
                sqlx::query(
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                     VALUES ($1, $2, $3, $4::member_role)",
                )
                .bind(community.as_uuid())
                .bind(channel)
                .bind(pubkey.to_bytes().as_slice())
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
            }

            let result = db
                .authorize_delegated_channel_access(
                    community,
                    owner.public_key(),
                    gateway.public_key(),
                    channel,
                )
                .await;
            if expected_ok {
                assert!(
                    result.is_ok(),
                    "expected visibility {visibility:?} to be allowed, got {result:?}"
                );
            } else {
                match result {
                    Err(DbError::InvalidData(message)) => {
                        assert!(
                            message.contains(visibility),
                            "unexpected InvalidData for {visibility:?}: {message}"
                        );
                    }
                    other => panic!("expected InvalidData for {visibility:?}, got {other:?}"),
                }
            }
        }
    }
}
