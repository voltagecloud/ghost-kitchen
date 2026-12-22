use super::*;

use buzz_core::channel::MemberRole;
use buzz_core::kind::KIND_PROJECT;
use buzz_sdk::gateway::Delegation;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;

use crate::channel::{ChannelType, ChannelVisibility};
use crate::test_support::{database_url, ScratchDb};

struct Fixture {
    db: Db,
    community: CommunityId,
    owner: Keys,
    gateway: PublicKey,
    teammate: PublicKey,
    time: u64,
    _database: ScratchDb,
}

impl Fixture {
    async fn new() -> Self {
        let (pool, database): (PgPool, _) =
            ScratchDb::migrated(&database_url(), "paseo_approval").await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("paseo-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .unwrap();
        let owner = Keys::generate();
        let gateway = Keys::generate().public_key();
        let teammate = Keys::generate().public_key();
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')",
        )
        .bind(community.as_uuid())
        .bind(teammate.to_hex())
        .execute(&pool)
        .await
        .unwrap();
        let db = Db::from_pool(pool);
        let time = Timestamp::now().as_secs();
        let grant = Delegation::grant(gateway, time + 600, time - 1)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap();
        db.replace_parameterized_event(community, &grant, &gateway.to_hex(), None)
            .await
            .unwrap();
        Self {
            db,
            community,
            owner,
            gateway,
            teammate,
            time,
            _database: database,
        }
    }

    fn project(&self, slug: &str, channel: Option<Uuid>) -> Event {
        let mut tags = vec![Tag::identifier(slug)];
        if let Some(channel) = channel {
            tags.push(Tag::parse(["buzz-paseo", "workspace"]).unwrap());
            tags.push(Tag::parse(["buzz-channel", &channel.to_string()]).unwrap());
        }
        EventBuilder::new(Kind::Custom(KIND_PROJECT as u16), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(self.time))
            .sign_with_keys(&self.owner)
            .unwrap()
    }

    async fn create(
        &self,
        slug: &str,
        project: &Event,
        channel: Uuid,
    ) -> Result<HostedWorkspaceCommit> {
        self.create_named(slug, project, channel, slug).await
    }

    async fn create_named(
        &self,
        slug: &str,
        project: &Event,
        channel: Uuid,
        name: &str,
    ) -> Result<HostedWorkspaceCommit> {
        self.create_with_teammate(slug, project, channel, name, Some(self.teammate))
            .await
    }

    async fn create_with_teammate(
        &self,
        slug: &str,
        project: &Event,
        channel: Uuid,
        name: &str,
        teammate: Option<PublicKey>,
    ) -> Result<HostedWorkspaceCommit> {
        self.create_selecting(slug, project, channel, name, teammate, None)
            .await
    }

    async fn create_selecting(
        &self,
        slug: &str,
        project: &Event,
        channel: Uuid,
        name: &str,
        teammate: Option<PublicKey>,
        agents: Option<&[PublicKey]>,
    ) -> Result<HostedWorkspaceCommit> {
        let owner = self.owner.public_key().to_bytes();
        let initial = teammate.into_iter().chain([self.gateway]);
        let members: Vec<_> = initial.clone().map(|key| key.to_bytes().to_vec()).collect();
        let event = buzz_sdk::build_create_channel(
            channel,
            name,
            Some(buzz_sdk::Visibility::Private),
            Some(buzz_sdk::ChannelKind::Stream),
            None,
            None,
            false,
        )
        .unwrap()
        .tags(initial.map(Tag::public_key))
        .custom_created_at(Timestamp::from(self.time))
        .sign_with_keys(&self.owner)
        .unwrap();
        let settings = NewChannel {
            name,
            channel_type: ChannelType::Stream,
            visibility: ChannelVisibility::Private,
            description: None,
            created_by: &owner,
            ttl_seconds: None,
            labels: &[],
            unlisted: false,
            members: &members,
        };
        self.db
            .approve_hosted_workspace(
                self.community,
                HostedWorkspaceApproval {
                    project,
                    signer: HostedSigner::Owner,
                    slug,
                    channel,
                    gateway: self.gateway,
                    teammate,
                    new_channel: Some((&event, settings)),
                    agents,
                },
            )
            .await
    }

    async fn reuse(
        &self,
        slug: &str,
        project: &Event,
        channel: Uuid,
        teammate: Option<PublicKey>,
    ) -> Result<HostedWorkspaceCommit> {
        self.db
            .approve_hosted_workspace(
                self.community,
                HostedWorkspaceApproval {
                    project,
                    signer: HostedSigner::Owner,
                    slug,
                    channel,
                    gateway: self.gateway,
                    teammate,
                    new_channel: None,
                    agents: None,
                },
            )
            .await
    }

    async fn commit_after_blocked_write(&self, mut writer: AdmittedTx) {
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.conn())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                       WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                )
                .bind(holder)
                .fetch_one(&self.db.pool)
                .await
                .unwrap();
                if blocked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("approval waits for the conflicting write");
        writer.commit().await.unwrap();
    }

    async fn add_owned_agents(&self, agents: &[PublicKey]) {
        let owner = self.owner.public_key().to_bytes();
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(self.community.as_uuid())
            .bind(owner.as_slice())
            .execute(&self.db.pool)
            .await
            .unwrap();
        for agent in agents {
            sqlx::query(
                "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
            )
            .bind(self.community.as_uuid())
            .bind(agent.to_bytes().as_slice())
            .bind(owner.as_slice())
            .execute(&self.db.pool)
            .await
            .unwrap();
        }
    }

    async fn absent(&self, channel: Uuid) {
        assert!(matches!(
            self.db.get_channel(self.community, channel).await,
            Err(DbError::ChannelNotFound(_))
        ));
        assert!(
            crate::channel::get_members(&self.db.pool, self.community, channel)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_checks_revocation_at_commit_boundary() {
    let f = Fixture::new().await;
    let channel = Uuid::new_v4();
    let project = f.project("revoked", Some(channel));
    let revocation = Delegation::revoke(f.gateway, f.time)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    let mut revoke_tx =
        f.db.begin_event_write_transaction(f.community)
            .await
            .unwrap();
    f.db.replace_parameterized_event_in_transaction(
        &mut revoke_tx,
        &revocation,
        &f.gateway.to_hex(),
        None,
        ParameterizedReplacePrecondition::Unconditional,
    )
    .await
    .unwrap();

    let (approval, ()) = tokio::join!(
        f.create("revoked", &project, channel),
        f.commit_after_blocked_write(revoke_tx),
    );
    assert!(
        matches!(approval, Err(DbError::AccessDenied(reason)) if reason.contains("no active delegation"))
    );
    f.absent(channel).await;
    assert!(f
        .db
        .get_event_by_id_for_event_write(f.community, project.id.as_bytes())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_waits_for_community_removal_and_leaves_no_invitation() {
    let f = Fixture::new().await;
    let slug = "removed-teammate";
    let channel = Uuid::new_v4();
    let project = f.project(slug, Some(channel));
    let mut removal =
        f.db.begin_event_write_transaction(f.community)
            .await
            .unwrap();
    assert!(crate::relay_members::delete_member_with_acceptances(
        &mut removal,
        &f.teammate.to_hex(),
        None,
    )
    .await
    .unwrap());
    crate::relay_members::write_nip43_membership_snapshot(&mut removal, &Keys::generate())
        .await
        .unwrap();

    let (approval, ()) = tokio::join!(
        f.create(slug, &project, channel),
        f.commit_after_blocked_write(removal),
    );
    assert!(matches!(approval, Err(DbError::AccessDenied(reason))
        if reason.contains("approved teammate is not a community member")));
    f.absent(channel).await;
    assert!(f
        .db
        .get_event_by_id_for_event_write(f.community, project.id.as_bytes())
        .await
        .unwrap()
        .is_none());

    f.create_with_teammate(slug, &project, channel, slug, None)
        .await
        .unwrap();
    let members = f.db.get_members(f.community, channel).await.unwrap();
    assert_eq!(members.len(), 2);
    assert!(members
        .iter()
        .all(|member| member.pubkey != f.teammate.to_bytes()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_and_archived_project_heads_refuse_approval_before_channel_write() {
    let f = Fixture::new().await;
    for (slug, head_channel) in [("ordinary", None), ("archived", Some(Uuid::new_v4()))] {
        if let Some(archived) = head_channel {
            let initial = f.project("archived-channel", Some(archived));
            f.create("archived-channel", &initial, archived)
                .await
                .unwrap();
            f.db.archive_channel(f.community, archived).await.unwrap();
        }
        let existing = f.project(slug, head_channel);
        f.db.replace_parameterized_event(f.community, &existing, slug, None)
            .await
            .unwrap();
        let proposed_channel = Uuid::new_v4();
        let proposed = f.project(slug, Some(proposed_channel));
        assert!(matches!(f.create(slug, &proposed, proposed_channel).await,
            Err(DbError::AccessDenied(reason)) if reason.contains("slug already exists")));
        f.absent(proposed_channel).await;
        assert!(f
            .db
            .get_event_by_id_for_event_write(f.community, existing.id.as_bytes())
            .await
            .unwrap()
            .is_some());
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn competing_approvals_and_replayed_commit_leave_one_channel_and_roster() {
    let f = Fixture::new().await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let a = f.project("competing", Some(first));
    let b = f.project("competing", Some(second));
    let (a_result, b_result) = tokio::join!(
        f.create("competing", &a, first),
        f.create("competing", &b, second)
    );
    let (winning_project, winner, loser) = match (a_result, b_result) {
        (Ok(_), Err(DbError::AccessDenied(_))) => (&a, first, second),
        (Err(DbError::AccessDenied(_)), Ok(_)) => (&b, second, first),
        _ => panic!("exactly one approval must win"),
    };
    f.absent(loser).await;
    let replay = f
        .create("competing", winning_project, winner)
        .await
        .unwrap();
    assert!(replay.project.is_none() && replay.channel.is_none());
    let roster = crate::channel::get_members(&f.db.pool, f.community, winner)
        .await
        .unwrap();
    assert_eq!(roster.len(), 3);
    assert!(roster
        .iter()
        .any(|record| record.pubkey == f.teammate.to_bytes()));
    assert!(roster
        .iter()
        .any(|record| record.pubkey == f.gateway.to_bytes()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_collision_rolls_back_the_reserved_project() {
    let f = Fixture::new().await;
    let channel = Uuid::new_v4();
    let first = f.project("first", Some(channel));
    f.create("first", &first, channel).await.unwrap();
    let rejected = f.project("second", Some(channel));
    assert!(matches!(f.create("second", &rejected, channel).await,
        Err(DbError::AccessDenied(reason)) if reason.contains("channel already exists")));
    assert!(f
        .db
        .get_event_by_id_for_event_write(f.community, rejected.id.as_bytes())
        .await
        .unwrap()
        .is_none());
    let roster = f.db.get_members(f.community, channel).await.unwrap();
    assert_eq!(roster.len(), 3);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_live_exact_project_and_channel_create_confirm_replay() {
    let f = Fixture::new().await;
    let channel = Uuid::new_v4();
    let project = f.project("replay", Some(channel));
    f.create("replay", &project, channel).await.unwrap();
    assert!(matches!(
        f.create_named("replay", &project, channel, "other name").await,
        Err(DbError::AccessDenied(reason)) if reason.contains("another approval"),
    ));
    assert!(f
        .db
        .soft_delete_event_and_update_thread(f.community, project.id.as_bytes(), None, None)
        .await
        .unwrap());
    assert!(matches!(f.create("replay", &project, channel).await,
        Err(DbError::AccessDenied(reason)) if reason.contains("slug already exists"),
    ));
    assert_eq!(
        f.db.get_members(f.community, channel).await.unwrap().len(),
        3
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn replay_waits_for_id_deletion_of_either_record() {
    let f = Fixture::new().await;
    for slug in ["project-delete", "channel-event-delete"] {
        let channel = Uuid::new_v4();
        let project = f.project(slug, Some(channel));
        let created = f.create(slug, &project, channel).await.unwrap();
        let id = if slug == "project-delete" {
            project.id
        } else {
            created.channel.unwrap().event.id
        };
        let mut deletion =
            f.db.begin_event_write_transaction(f.community)
                .await
                .unwrap();
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(f.community.as_uuid())
            .bind(id.as_bytes().as_slice())
            .execute(deletion.conn())
            .await
            .unwrap();
        let (replay, ()) = tokio::join!(
            f.create(slug, &project, channel),
            f.commit_after_blocked_write(deletion)
        );
        assert!(
            matches!(replay, Err(DbError::AccessDenied(_))),
            "{slug} must invalidate replay"
        );
        assert_eq!(
            f.db.get_members(f.community, channel).await.unwrap().len(),
            3
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_owner_approval_enrolls_only_the_approved_agents() {
    let f = Fixture::new().await;
    let owner = f.owner.public_key();
    sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
        .bind(f.community.as_uuid())
        .bind(owner.to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    let (chosen, other, unwilling) = (
        Keys::generate().public_key(),
        Keys::generate().public_key(),
        Keys::generate().public_key(),
    );
    for (agent, policy) in [(chosen, "anyone"), (other, "anyone"), (unwilling, "nobody")] {
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, agent_owner_pubkey, channel_add_policy)
             VALUES ($1, $2, $3, $4::channel_add_policy)",
        )
        .bind(f.community.as_uuid())
        .bind(agent.to_bytes().as_slice())
        .bind(owner.to_bytes().as_slice())
        .bind(policy)
        .execute(&f.db.pool)
        .await
        .unwrap();
    }

    // One of two agents, with the teammate: only the approved agent joins.
    // An approved agent that refuses additions is skipped, not an error.
    let channel = Uuid::new_v4();
    let project = f.project("team", Some(channel));
    let approved = [chosen, unwilling];
    let commit = f
        .create_selecting(
            "team",
            &project,
            channel,
            "team",
            Some(f.teammate),
            Some(&approved),
        )
        .await
        .unwrap();
    assert_eq!(commit.agents, [chosen.to_bytes().to_vec()]);
    let members: Vec<Vec<u8>> = crate::channel::get_members(&f.db.pool, f.community, channel)
        .await
        .unwrap()
        .into_iter()
        .map(|member| member.pubkey)
        .collect();
    assert!(members.contains(&chosen.to_bytes().to_vec()));
    assert!(
        !members.contains(&other.to_bytes().to_vec()),
        "an unapproved agent stays out"
    );
    assert!(!members.contains(&unwilling.to_bytes().to_vec()));
    // The same request again returns the committed result and enrolls nobody.
    let replay = f
        .create_selecting(
            "team",
            &project,
            channel,
            "team",
            Some(f.teammate),
            Some(&approved),
        )
        .await
        .unwrap();
    assert!(replay.project.is_none() && replay.agents.is_empty());

    // Solo with an explicit empty list: no agent joins.
    let solo = Uuid::new_v4();
    let project = f.project("solo", Some(solo));
    let commit = f
        .create_selecting("solo", &project, solo, "solo", None, Some(&[]))
        .await
        .unwrap();
    assert!(commit.agents.is_empty());

    // A key the owner does not own refuses the whole approval.
    let refused = Uuid::new_v4();
    let project = f.project("refused", Some(refused));
    let result = f
        .create_selecting(
            "refused",
            &project,
            refused,
            "refused",
            None,
            Some(&[chosen, f.teammate]),
        )
        .await;
    assert!(
        matches!(result, Err(DbError::AccessDenied(_))),
        "{result:?}"
    );
    assert!(f.db.get_channel(f.community, refused).await.is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn hosted_approval_enrolls_only_eligible_owned_agents_with_optional_teammate() {
    let f = Fixture::new().await;
    let owner = f.owner.public_key();
    let foreign_owner = Keys::generate().public_key();
    for key in [owner, foreign_owner] {
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(f.community.as_uuid())
            .bind(key.to_bytes().as_slice())
            .execute(&f.db.pool)
            .await
            .unwrap();
    }
    let active = Keys::generate().public_key();
    let archived = Keys::generate().public_key();
    let refused = Keys::generate().public_key();
    let deactivated = Keys::generate().public_key();
    let foreign = Keys::generate().public_key();
    for (agent, agent_owner, policy, inactive) in [
        (active, owner, "owner_only", false),
        (archived, owner, "owner_only", false),
        (refused, owner, "nobody", false),
        (deactivated, owner, "anyone", true),
        (foreign, foreign_owner, "anyone", false),
    ] {
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, agent_owner_pubkey, channel_add_policy, deactivated_at)
             VALUES ($1, $2, $3, $4::channel_add_policy, CASE WHEN $5 THEN now() END)",
        )
        .bind(f.community.as_uuid())
        .bind(agent.to_bytes().as_slice())
        .bind(agent_owner.to_bytes().as_slice())
        .bind(policy)
        .bind(inactive)
        .execute(&f.db.pool)
        .await
        .unwrap();
    }
    f.db.archive(
        f.community,
        &archived.to_hex(),
        "owner",
        &owner.to_hex(),
        None,
        None,
        "fixture",
    )
    .await
    .unwrap();

    for (slug, teammate) in [("solo", None), ("together", Some(f.teammate))] {
        let channel = Uuid::new_v4();
        let project = f.project(slug, Some(channel));
        let commit = f
            .create_with_teammate(slug, &project, channel, slug, teammate)
            .await
            .unwrap();
        assert_eq!(commit.agents, [active.to_bytes().to_vec()]);
        let replay = f
            .create_with_teammate(slug, &project, channel, slug, teammate)
            .await
            .unwrap();
        assert!(replay.project.is_none());
        assert!(replay.agents.is_empty());
        let members = f.db.get_members(f.community, channel).await.unwrap();
        assert_eq!(members.len(), 3 + usize::from(teammate.is_some()));
        assert!(members
            .iter()
            .any(|m| m.pubkey == active.to_bytes() && m.role == MemberRole::Member));
        assert_eq!(
            members.iter().any(|m| m.pubkey == f.teammate.to_bytes()),
            teammate.is_some()
        );
        let grants: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2")
                .bind(f.community.as_uuid())
                .bind(buzz_core::kind::KIND_AGENT_CHANNEL_GRANT as i32)
                .fetch_one(&f.db.pool)
                .await
                .unwrap();
        assert_eq!(
            grants, 0,
            "membership alone must not create a sharing grant"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reuse_checks_the_human_roster_and_preserves_roles_and_sharing() {
    use crate::channel::MemberRole;
    use buzz_sdk::sharing::Grant;

    let f = Fixture::new().await;
    let owner = f.owner.public_key().to_bytes();
    let agent = Keys::generate().public_key();
    f.add_owned_agents(&[agent]).await;
    for (name, teammate) in [("reuse-solo", None), ("reuse-team", Some(f.teammate))] {
        let channel =
            f.db.create_channel(
                f.community,
                name,
                ChannelType::Forum,
                ChannelVisibility::Private,
                Some("Retain the description"),
                &owner,
                None,
            )
            .await
            .unwrap()
            .id;
        if let Some(person) = teammate {
            f.db.add_member(
                f.community,
                channel,
                &person.to_bytes(),
                MemberRole::Admin,
                Some(&owner),
            )
            .await
            .unwrap();
        }
        // Private workspace enrollment keeps a previously explicit sharing choice.
        let shared = Grant::builder(agent, channel, true)
            .unwrap()
            .sign_with_keys(&f.owner)
            .unwrap();
        f.db.replace_parameterized_event(
            f.community,
            &shared,
            &Grant::coordinate(agent, channel),
            None,
        )
        .await
        .unwrap();
        let project = f.project(name, Some(channel));
        let wrong = if teammate.is_some() {
            None
        } else {
            Some(f.teammate)
        };
        assert!(matches!(f.reuse(name, &project, channel, wrong).await,
            Err(DbError::AccessDenied(reason)) if reason.contains("approved human roster")));
        assert!(!f
            .db
            .get_members(f.community, channel)
            .await
            .unwrap()
            .iter()
            .any(|m| m.pubkey == agent.to_bytes()));
        let commit = f.reuse(name, &project, channel, teammate).await.unwrap();
        assert_eq!(commit.agents, [agent.to_bytes().to_vec()]);
        assert!(f
            .reuse(name, &project, channel, teammate)
            .await
            .unwrap()
            .project
            .is_none());
        if let Some(person) = teammate {
            assert!(f
                .db
                .get_members(f.community, channel)
                .await
                .unwrap()
                .iter()
                .any(|m| m.pubkey == person.to_bytes() && m.role == MemberRole::Admin));
        }
        let settings = f.db.get_channel(f.community, channel).await.unwrap();
        assert_eq!(
            settings.description.as_deref(),
            Some("Retain the description")
        );
        assert_eq!(settings.channel_type, ChannelType::Forum);
        let grant =
            f.db.get_event_by_id_for_event_write(f.community, shared.id.as_bytes())
                .await
                .unwrap();
        assert!(
            grant.is_some(),
            "the original enabled grant remains current"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_skips_agent_when_concurrent_archive_commits_first() {
    let f = Fixture::new().await;
    let archived = Keys::generate().public_key();
    let active = Keys::generate().public_key();
    f.add_owned_agents(&[archived, active]).await;

    let mut archive =
        f.db.begin_event_write_transaction(f.community)
            .await
            .unwrap();
    assert!(crate::archived_identities::archive_on(
        &mut archive,
        &archived.to_hex(),
        "owner",
        &f.owner.public_key().to_hex(),
        None,
        None,
        "fixture",
    )
    .await
    .unwrap());

    let slug = "concurrent-archive";
    let channel = Uuid::new_v4();
    let project = f.project(slug, Some(channel));
    let (approval, ()) = tokio::join!(
        f.create_with_teammate(slug, &project, channel, slug, None),
        f.commit_after_blocked_write(archive),
    );

    let approval = approval.unwrap();
    assert!(approval.project.is_some() && approval.channel.is_some());
    assert_eq!(approval.agents, [active.to_bytes().to_vec()]);
    let members = f.db.get_members(f.community, channel).await.unwrap();
    assert!(members
        .iter()
        .any(|member| member.pubkey == active.to_bytes()));
    assert!(members
        .iter()
        .all(|member| member.pubkey != archived.to_bytes()));
}
