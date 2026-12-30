//! Delegated create and membership changes against a real Postgres.

use buzz_core::dispatch::DispatchResult;
use buzz_core::kind::{KIND_PASEO_DELEGATED_CHANNEL_ACTION, KIND_PROJECT};
use buzz_sdk::gateway::{Delegation, Permission, Permissions};
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;

use super::*;
use crate::channel::{
    ChannelType, ChannelVisibility, HostedSigner, HostedWorkspaceApproval, HostedWorkspaceCommit,
    NewChannel,
};
use crate::replaceable::ParameterizedReplacePrecondition;
use crate::test_support::{database_url, ScratchDb};
use buzz_core::CommunityId;

struct Fixture {
    db: Db,
    community: CommunityId,
    owner: Keys,
    gateway: Keys,
    time: u64,
    grants: std::sync::atomic::AtomicU64,
    _database: ScratchDb,
}

fn all() -> Permissions {
    Permission::ALL.into_iter().collect()
}

impl Fixture {
    async fn new(permissions: Permissions) -> Self {
        let (pool, database): (PgPool, _) =
            ScratchDb::migrated(&database_url(), "paseo_delegated").await;
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("delegated-{}.test", community.as_uuid()))
            .execute(&pool)
            .await
            .unwrap();
        let fixture = Self {
            db: Db::from_pool(pool),
            community,
            owner: Keys::generate(),
            gateway: Keys::generate(),
            time: Timestamp::now().as_secs(),
            grants: std::sync::atomic::AtomicU64::new(0),
            _database: database,
        };
        fixture.grant(permissions).await;
        fixture
    }

    /// Publish a newer grant head with `permissions`.
    async fn grant(&self, permissions: Permissions) {
        let step = self
            .grants
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let created_at = self.time - 30 + step;
        let grant = Delegation::grant_with(
            self.gateway.public_key(),
            created_at + 600,
            created_at,
            permissions,
        )
        .unwrap()
        .sign_with_keys(&self.owner)
        .unwrap();
        self.db
            .replace_parameterized_event(
                self.community,
                &grant,
                &self.gateway.public_key().to_hex(),
                None,
            )
            .await
            .unwrap();
    }

    async fn person(&self, policy: &str) -> PublicKey {
        let key = Keys::generate().public_key();
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')",
        )
        .bind(self.community.as_uuid())
        .bind(key.to_hex())
        .execute(&self.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, channel_add_policy)
             VALUES ($1, $2, $3::channel_add_policy)",
        )
        .bind(self.community.as_uuid())
        .bind(key.to_bytes().as_slice())
        .bind(policy)
        .execute(&self.db.pool)
        .await
        .unwrap();
        key
    }

    fn signed(&self, kind: u16, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(self.time))
            .sign_with_keys(&self.gateway)
            .unwrap()
    }

    fn owner_tag(&self) -> Tag {
        Tag::parse(["buzz-owner", &self.owner.public_key().to_hex()]).unwrap()
    }

    fn project(&self, slug: &str, channel: Uuid) -> Event {
        self.signed(
            KIND_PROJECT as u16,
            vec![
                Tag::identifier(slug),
                Tag::parse(["buzz-paseo", "workspace"]).unwrap(),
                Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
                self.owner_tag(),
            ],
        )
    }

    fn channel_create(&self, channel: Uuid, name: &str) -> Event {
        let builder = buzz_sdk::build_create_channel(
            channel,
            name,
            Some(buzz_sdk::Visibility::Private),
            Some(buzz_sdk::ChannelKind::Stream),
            None,
            None,
            false,
        )
        .unwrap()
        .tag(self.owner_tag())
        .custom_created_at(Timestamp::from(self.time));
        builder.sign_with_keys(&self.gateway).unwrap()
    }

    async fn create(&self, slug: &str, channel: Uuid) -> Result<HostedWorkspaceCommit> {
        let project = self.project(slug, channel);
        let create = self.channel_create(channel, slug);
        self.create_events(slug, channel, &project, &create).await
    }

    async fn create_events(
        &self,
        slug: &str,
        channel: Uuid,
        project: &Event,
        create: &Event,
    ) -> Result<HostedWorkspaceCommit> {
        self.create_selecting(slug, channel, project, create, None)
            .await
    }

    async fn create_selecting(
        &self,
        slug: &str,
        channel: Uuid,
        project: &Event,
        create: &Event,
        agents: Option<&[PublicKey]>,
    ) -> Result<HostedWorkspaceCommit> {
        let owner = self.owner.public_key().to_bytes();
        let members = [self.gateway.public_key().to_bytes().to_vec()];
        self.db
            .approve_hosted_workspace(
                self.community,
                HostedWorkspaceApproval {
                    project,
                    signer: HostedSigner::Gateway {
                        owner: self.owner.public_key(),
                    },
                    slug,
                    channel,
                    gateway: self.gateway.public_key(),
                    teammate: None,
                    new_channel: Some((
                        create,
                        NewChannel {
                            name: slug,
                            channel_type: ChannelType::Stream,
                            visibility: ChannelVisibility::Private,
                            description: None,
                            created_by: &owner,
                            ttl_seconds: None,
                            labels: &[],
                            unlisted: false,
                            members: &members,
                        },
                    )),
                    agents,
                },
            )
            .await
    }

    fn request(&self, channel: Uuid, nonce: &str) -> Event {
        self.signed(
            KIND_PASEO_DELEGATED_CHANNEL_ACTION as u16,
            vec![
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["nonce", nonce]).unwrap(),
            ],
        )
    }

    async fn change(
        &self,
        channel: Uuid,
        target: PublicKey,
        change: DelegatedMemberChange,
        nonce: &str,
    ) -> Result<DelegatedMemberOutcome> {
        let request = self.request(channel, nonce);
        self.change_with(&request, channel, target, change).await
    }

    async fn change_with(
        &self,
        request: &Event,
        channel: Uuid,
        target: PublicKey,
        change: DelegatedMemberChange,
    ) -> Result<DelegatedMemberOutcome> {
        self.db
            .apply_delegated_member_change(
                self.community,
                DelegatedMemberAction {
                    owner: self.owner.public_key(),
                    request,
                    channel,
                    target,
                    change,
                },
            )
            .await
    }

    async fn role(&self, channel: Uuid, key: PublicKey) -> Option<String> {
        crate::channel::get_members(&self.db.pool, self.community, channel)
            .await
            .unwrap()
            .into_iter()
            .find(|member| member.pubkey == key.to_bytes())
            .map(|member| member.role.as_str().to_owned())
    }

    async fn set_role(&self, channel: Uuid, key: PublicKey, role: &str) {
        sqlx::query(
            "UPDATE channel_members SET role = $4::member_role
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(key.to_bytes().as_slice())
        .bind(role)
        .execute(&self.db.pool)
        .await
        .unwrap();
    }

    /// Record the owner and `agents` as the owner's agents, as minting does.
    async fn own_agents(&self, agents: &[PublicKey]) {
        let owner = self.owner.public_key().to_bytes();
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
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

    async fn workspace(&self) -> Uuid {
        let channel = Uuid::new_v4();
        self.create("team", channel).await.unwrap();
        channel
    }
}

fn refused(result: Result<impl std::fmt::Debug>, reason: &str) {
    match result {
        Err(DbError::AccessDenied(text)) => assert!(text.contains(reason), "{text}"),
        other => panic!("expected refusal {reason:?}, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn gateway_creates_a_private_channel_and_workspace_only_with_the_grant() {
    let f = Fixture::new(Permissions::NONE.with(Permission::ChannelMembers)).await;
    let channel = Uuid::new_v4();
    refused(f.create("team", channel).await, "channel-create permission");
    assert!(f.db.get_channel(f.community, channel).await.is_err());

    f.grant(Permissions::NONE.with(Permission::ChannelCreate))
        .await;
    let commit = f.create("team", channel).await.unwrap();
    let project = commit.project.unwrap();
    assert_eq!(project.event.pubkey, f.gateway.public_key());
    assert_eq!(
        commit.channel.unwrap().event.pubkey,
        f.gateway.public_key(),
        "the stored create records the gateway as signer"
    );
    let stored = f.db.get_channel(f.community, channel).await.unwrap();
    assert_eq!(stored.visibility, ChannelVisibility::Private);
    assert_eq!(stored.created_by, f.owner.public_key().to_bytes());
    assert_eq!(
        f.role(channel, f.owner.public_key()).await.as_deref(),
        Some("owner")
    );
    assert_eq!(
        f.role(channel, f.gateway.public_key()).await.as_deref(),
        Some("member")
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_create_that_selects_agents_enrolls_only_those() {
    let f = Fixture::new(Permissions::NONE.with(Permission::ChannelCreate)).await;
    let (chosen, other) = (Keys::generate().public_key(), Keys::generate().public_key());
    f.own_agents(&[chosen, other]).await;

    // One of two agents selected: only that one joins.
    let channel = Uuid::new_v4();
    let (project, create) = (
        f.project("team", channel),
        f.channel_create(channel, "team"),
    );
    let commit = f
        .create_selecting("team", channel, &project, &create, Some(&[chosen]))
        .await
        .unwrap();
    assert_eq!(commit.agents, [chosen.to_bytes().to_vec()]);
    assert_eq!(f.role(channel, chosen).await.as_deref(), Some("member"));
    assert_eq!(
        f.role(channel, other).await,
        None,
        "an unselected agent stays out"
    );
    // An exact retry returns the committed result and enrolls nobody else.
    let replay = f
        .create_selecting("team", channel, &project, &create, Some(&[chosen, other]))
        .await
        .unwrap();
    assert!(replay.project.is_none() && replay.agents.is_empty());
    assert_eq!(f.role(channel, other).await, None);

    // An empty selection enrolls no agent; no selection keeps enrolling all.
    let solo = Uuid::new_v4();
    let (project, create) = (f.project("solo", solo), f.channel_create(solo, "solo"));
    let commit = f
        .create_selecting("solo", solo, &project, &create, Some(&[]))
        .await
        .unwrap();
    assert!(commit.agents.is_empty());
    assert_eq!(f.role(solo, chosen).await, None);
    let legacy = Uuid::new_v4();
    let commit = f.create("legacy", legacy).await.unwrap();
    assert_eq!(
        commit.agents.len(),
        2,
        "an older request enrolls every eligible agent"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_create_never_enrolls_a_key_the_owner_does_not_own() {
    let f = Fixture::new(Permissions::NONE.with(Permission::ChannelCreate)).await;
    let agent = Keys::generate().public_key();
    f.own_agents(&[agent]).await;
    let person = f.person("anyone").await;
    for (n, selection) in [
        vec![agent, person],
        vec![agent, agent],
        vec![f.owner.public_key()],
        vec![f.gateway.public_key()],
    ]
    .into_iter()
    .enumerate()
    {
        let channel = Uuid::new_v4();
        let slug = format!("team-{n}");
        let (project, create) = (f.project(&slug, channel), f.channel_create(channel, &slug));
        let result = f
            .create_selecting(&slug, channel, &project, &create, Some(&selection))
            .await;
        assert!(
            matches!(result, Err(DbError::AccessDenied(_))),
            "{selection:?}: {result:?}"
        );
        assert!(
            f.db.get_channel(f.community, channel).await.is_err(),
            "a refused create writes nothing"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn create_replays_return_the_same_result_and_other_requests_conflict() {
    let f = Fixture::new(all()).await;
    let channel = Uuid::new_v4();
    let project = f.project("team", channel);
    let create = f.channel_create(channel, "team");
    f.create_events("team", channel, &project, &create)
        .await
        .unwrap();
    // A member added afterwards does not turn a lost-reply retry into a failure.
    let person = f.person("anyone").await;
    f.change(channel, person, DelegatedMemberChange::Add, "a")
        .await
        .unwrap();
    let replay = f
        .create_events("team", channel, &project, &create)
        .await
        .unwrap();
    assert!(replay.project.is_none() && replay.channel.is_none());

    // The same request ID with another name, and another request for the same slug.
    refused(f.create("other", channel).await, "already exists");
    refused(f.create("team", Uuid::new_v4()).await, "already exists");
    assert!(f.db.get_channel(f.community, channel).await.is_ok());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn gateway_cannot_take_a_slug_the_owner_already_uses() {
    let f = Fixture::new(all()).await;
    let owned = EventBuilder::new(Kind::Custom(KIND_PROJECT as u16), "")
        .tags([Tag::identifier("team")])
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.replace_parameterized_event(f.community, &owned, "team", None)
        .await
        .unwrap();
    let channel = Uuid::new_v4();
    refused(f.create("team", channel).await, "already exists");
    assert!(f.db.get_channel(f.community, channel).await.is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_permission_adds_and_removes_regular_members_only() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("anyone").await;

    let added = f
        .change(channel, person, DelegatedMemberChange::Add, "1")
        .await
        .unwrap();
    assert!(matches!(
        added,
        DelegatedMemberOutcome::Applied { changed: true, .. }
    ));
    assert_eq!(f.role(channel, person).await.as_deref(), Some("member"));
    let invited_by: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT invited_by FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(person.to_bytes().as_slice())
    .fetch_one(&f.db.pool)
    .await
    .unwrap();
    assert_eq!(invited_by, Some(f.gateway.public_key().to_bytes().to_vec()));

    // A second request for the same state stores the request and changes nothing.
    let again = f
        .change(channel, person, DelegatedMemberChange::Add, "2")
        .await
        .unwrap();
    assert!(matches!(
        again,
        DelegatedMemberOutcome::Applied { changed: false, .. }
    ));

    f.change(channel, person, DelegatedMemberChange::Promote, "3")
        .await
        .unwrap();
    refused(
        f.change(channel, person, DelegatedMemberChange::Remove, "4")
            .await,
        "demote the admin",
    );
    assert_eq!(f.role(channel, person).await.as_deref(), Some("admin"));
    f.change(channel, person, DelegatedMemberChange::Demote, "5")
        .await
        .unwrap();
    f.change(channel, person, DelegatedMemberChange::Remove, "6")
        .await
        .unwrap();
    assert_eq!(f.role(channel, person).await, None);
    let removed_by: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT removed_by FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(person.to_bytes().as_slice())
    .fetch_one(&f.db.pool)
    .await
    .unwrap();
    assert_eq!(removed_by, Some(f.gateway.public_key().to_bytes().to_vec()));

    let guest = f.person("anyone").await;
    f.change(channel, guest, DelegatedMemberChange::Add, "7")
        .await
        .unwrap();
    f.set_role(channel, guest, "guest").await;
    refused(
        f.change(channel, guest, DelegatedMemberChange::Remove, "8")
            .await,
        "current role",
    );
    refused(
        f.change(channel, guest, DelegatedMemberChange::Add, "9")
            .await,
        "another role",
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_change_needs_its_own_permission() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("anyone").await;
    f.grant(Permissions::NONE.with(Permission::ChannelAdmins))
        .await;
    refused(
        f.change(channel, person, DelegatedMemberChange::Add, "1")
            .await,
        "channel-members permission",
    );
    f.grant(Permissions::NONE.with(Permission::ChannelMembers))
        .await;
    f.change(channel, person, DelegatedMemberChange::Add, "2")
        .await
        .unwrap();
    refused(
        f.change(channel, person, DelegatedMemberChange::Promote, "3")
            .await,
        "channel-admins permission",
    );
    let revocation = Delegation::revoke(f.gateway.public_key(), f.time)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.replace_parameterized_event(
        f.community,
        &revocation,
        &f.gateway.public_key().to_hex(),
        None,
    )
    .await
    .unwrap();
    refused(
        f.change(channel, person, DelegatedMemberChange::Remove, "4")
            .await,
        "no active delegation",
    );
    assert_eq!(f.role(channel, person).await.as_deref(), Some("member"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn changes_stay_within_the_owners_current_channel_role() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("anyone").await;
    let other = f.person("anyone").await;
    f.change(channel, person, DelegatedMemberChange::Add, "1")
        .await
        .unwrap();
    // Another owner keeps the channel; the delegating owner becomes a member.
    f.change(channel, other, DelegatedMemberChange::Add, "2")
        .await
        .unwrap();
    f.set_role(channel, other, "owner").await;
    f.set_role(channel, f.owner.public_key(), "member").await;
    refused(
        f.change(channel, person, DelegatedMemberChange::Remove, "3")
            .await,
        "owner's current channel role",
    );
    refused(
        f.change(channel, person, DelegatedMemberChange::Promote, "4")
            .await,
        "owner's current channel role",
    );
    refused(
        f.change(channel, other, DelegatedMemberChange::Demote, "5")
            .await,
        "owner's current channel role",
    );
    let newcomer = f.person("anyone").await;
    f.change(channel, newcomer, DelegatedMemberChange::Add, "6")
        .await
        .unwrap();

    // An owner who left grants nothing in the channel.
    sqlx::query(
        "UPDATE channel_members SET removed_at = now()
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(f.owner.public_key().to_bytes().as_slice())
    .execute(&f.db.pool)
    .await
    .unwrap();
    let late = f.person("anyone").await;
    refused(
        f.change(channel, late, DelegatedMemberChange::Add, "7")
            .await,
        "owner's current channel role",
    );

    // Owners never change here, even when the owner could.
    f.set_role(channel, f.owner.public_key(), "owner").await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = NULL
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(channel)
    .bind(f.owner.public_key().to_bytes().as_slice())
    .execute(&f.db.pool)
    .await
    .unwrap();
    refused(
        f.change(channel, other, DelegatedMemberChange::Demote, "8")
            .await,
        "channel owners do not change here",
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_gateways_agents_and_unwilling_people_are_refused() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    refused(
        f.change(
            channel,
            f.owner.public_key(),
            DelegatedMemberChange::Remove,
            "1",
        )
        .await,
        "its owner's or its own",
    );
    refused(
        f.change(
            channel,
            f.gateway.public_key(),
            DelegatedMemberChange::Remove,
            "2",
        )
        .await,
        "its owner's or its own",
    );

    let agent = Keys::generate().public_key();
    sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
        .bind(f.community.as_uuid())
        .bind(f.owner.public_key().to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)")
        .bind(f.community.as_uuid())
        .bind(agent.to_bytes().as_slice())
        .bind(f.owner.public_key().to_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .unwrap();
    refused(
        f.change(channel, agent, DelegatedMemberChange::Add, "3")
            .await,
        "agent sharing",
    );

    let second = f.person("anyone").await;
    let grant = Delegation::grant(second, f.time + 600, f.time - 5)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.replace_parameterized_event(f.community, &grant, &second.to_hex(), None)
        .await
        .unwrap();
    refused(
        f.change(channel, second, DelegatedMemberChange::Add, "4")
            .await,
        "managed in Ghost Kitchen Setup",
    );

    for (policy, nonce) in [("nobody", "5"), ("owner_only", "6")] {
        let person = f.person(policy).await;
        refused(
            f.change(channel, person, DelegatedMemberChange::Add, nonce)
                .await,
            &format!("policy:{policy}"),
        );
    }
    let outsider = Keys::generate().public_key();
    refused(
        f.change(channel, outsider, DelegatedMemberChange::Add, "7")
            .await,
        "not a community member",
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_exact_retry_after_a_lost_reply_is_a_duplicate_even_after_later_changes() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("anyone").await;
    let request = f.request(channel, "add");
    f.change_with(&request, channel, person, DelegatedMemberChange::Add)
        .await
        .unwrap();
    f.change(channel, person, DelegatedMemberChange::Remove, "remove")
        .await
        .unwrap();
    let retry = f
        .change_with(&request, channel, person, DelegatedMemberChange::Add)
        .await
        .unwrap();
    assert!(matches!(retry, DelegatedMemberOutcome::Duplicate));
    assert_eq!(
        f.role(channel, person).await,
        None,
        "a replay never re-adds"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_change_writes_nothing_and_archived_channels_refuse() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("nobody").await;
    let request = f.request(channel, "refused");
    refused(
        f.change_with(&request, channel, person, DelegatedMemberChange::Add)
            .await,
        "policy:nobody",
    );
    assert!(f
        .db
        .get_event_by_id(f.community, request.id.as_bytes())
        .await
        .unwrap()
        .is_none());

    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(channel)
        .execute(&f.db.pool)
        .await
        .unwrap();
    let person = f.person("anyone").await;
    refused(
        f.change(channel, person, DelegatedMemberChange::Add, "x")
            .await,
        "archived",
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn revocation_racing_a_change_is_decided_at_commit() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let person = f.person("anyone").await;
    let revocation = Delegation::revoke(f.gateway.public_key(), f.time)
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    let mut revoke =
        f.db.begin_event_write_transaction(f.community)
            .await
            .unwrap();
    f.db.replace_parameterized_event_in_transaction(
        &mut revoke,
        &revocation,
        &f.gateway.public_key().to_hex(),
        None,
        ParameterizedReplacePrecondition::Unconditional,
    )
    .await
    .unwrap();
    let change = f.change(channel, person, DelegatedMemberChange::Add, "race");
    let access = f.db.authorize_delegated_channel_access(
        f.community,
        f.owner.public_key(),
        f.gateway.public_key(),
        channel,
    );
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(revoke.conn())
        .await
        .unwrap();
    let commit = async {
        // Both the write and delegated channel access must wait for this grant lock.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT count(*) >= 2 FROM pg_stat_activity
                   WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_one(&f.db.pool)
            .await
            .unwrap()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both decisions wait for the revocation");
        revoke.commit().await.unwrap();
    };
    let (result, decision, ()) = tokio::join!(change, access, commit);
    refused(decision, "no active delegation");
    refused(result, "no active delegation");
    assert_eq!(f.role(channel, person).await, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dispatch_take_survives_reply_loss_and_grant_turnover() {
    use buzz_core::dispatch::{DispatchAction::*, DispatchRequest, DispatchScope};
    use serde_json::json;
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    for signer in [&f.owner, &f.gateway] {
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
            .bind(f.community.as_uuid())
            .bind(signer.public_key().to_hex())
            .execute(&f.db.pool)
            .await
            .unwrap();
    }
    let root = nostr::EventId::from_byte_array([1; 32]);
    let task = json!({"operation":"order-up.enqueue.v1","channel":channel,"root":root,"owner":"operator","target":"demo","repository":"example/demo","title":"Task","instructions":"Lific issue: legacy free text"});
    let intent = EventBuilder::new(Kind::Custom(9), task.to_string())
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap(),
        ])
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.insert_event(f.community, &intent, Some(channel))
        .await
        .unwrap();
    let created = f.time - 29;
    let grant = |ttl| {
        Delegation::grant_with(f.gateway.public_key(), created + ttl, created, all())
            .unwrap()
            .sign_with_keys(&f.owner)
            .unwrap()
    };
    let (a, b) = (grant(600), grant(601));
    let (initial, replacement) = if a.id > b.id { (a, b) } else { (b, a) };
    f.db.replace_parameterized_event(
        f.community,
        &initial,
        &f.gateway.public_key().to_hex(),
        None,
    )
    .await
    .unwrap();
    let mut request = DispatchRequest {
        scope: DispatchScope {
            community: *f.community.as_uuid(),
            destination: Uuid::new_v4(),
            channel,
            gateway: f.gateway.public_key(),
            owner_key: f.owner.public_key(),
            owner: "operator".into(),
            target: "demo".into(),
            repository: "example/demo".into(),
        },
        root,
        handoff_id: intent.id,
        nonce: Uuid::nil(),
        delivery_id: None,
        action: Reserve {
            grant_created: created,
            grant_id: initial.id,
            result_read: false,
        },
    };
    let signed = |r: &DispatchRequest, k: &Keys| r.builder().unwrap().sign_with_keys(k).unwrap();
    let mut other = request.clone();
    other.scope.destination = Uuid::new_v4();
    other.action = RevokeDispatch;
    other.nonce = Uuid::new_v4();
    f.db.dispatch_control(f.community, &signed(&other, &f.owner), &other)
        .await
        .unwrap();
    other.scope = request.scope.clone();
    other.root = nostr::EventId::from_byte_array([8; 32]);
    f.db.dispatch_control(f.community, &signed(&other, &f.owner), &other)
        .await
        .unwrap();
    other.root = root;
    other.handoff_id = nostr::EventId::from_byte_array([9; 32]);
    f.db.dispatch_control(f.community, &signed(&other, &f.owner), &other)
        .await
        .unwrap();
    for marker in ["root", "reply"] {
        let ambiguous = EventBuilder::new(Kind::Custom(9), task.to_string())
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["e", &"ab".repeat(32), "", marker]).unwrap(),
                Tag::parse(["e", &root.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&f.owner)
            .unwrap();
        f.db.insert_event(f.community, &ambiguous, Some(channel))
            .await
            .unwrap();
        let mut invalid = request.clone();
        invalid.handoff_id = ambiguous.id;
        assert!(f
            .db
            .dispatch_control(f.community, &signed(&invalid, &f.owner), &invalid)
            .await
            .is_err());
    }
    f.db.dispatch_control(f.community, &signed(&request, &f.owner), &request)
        .await
        .unwrap();
    let mut pending = request.clone();
    pending.action = Pending;
    pending.nonce = Uuid::new_v4();
    pending.root = nostr::EventId::from_byte_array([0; 32]);
    pending.handoff_id = pending.root;
    let pointer =
        f.db.dispatch_control(f.community, &signed(&pending, &f.gateway), &pending)
            .await
            .unwrap();
    assert_eq!(
        pointer,
        DispatchResult::Pending {
            root,
            handoff_id: intent.id
        }
    );
    request.action = Take;
    request.nonce = Uuid::new_v4();
    let claim = signed(&request, &f.gateway);
    other.scope.destination = Uuid::new_v4();
    let unrelated: super::super::dispatch::LificEnrollment = serde_json::from_value(json!({
        "scope":other.scope,"origin":"https://pilot.example.test","project":7
    }))
    .unwrap();
    f.db.dispatch_scoped(f.community, &claim, &request, false, Some(&unrelated))
        .await
        .unwrap();
    assert!(f
        .db
        .dispatch_control(f.community, &claim, &request)
        .await
        .is_err());
    request.action = Original;
    let original =
        f.db.dispatch_control(f.community, &signed(&request, &f.gateway), &request)
            .await
            .unwrap();
    let DispatchResult::Receipt { delivery_id, .. } = original else {
        panic!("expected original receipt")
    };
    request.delivery_id = Some(delivery_id);
    request.action = Lookup;
    assert!(f
        .db
        .dispatch_control(f.community, &signed(&request, &f.gateway), &request)
        .await
        .is_err());
    request.action = Dispatch;
    f.db.dispatch_control(f.community, &signed(&request, &f.gateway), &request)
        .await
        .unwrap();
    // A second approved intent on the same thread can be withdrawn before take.
    let second = EventBuilder::new(Kind::Custom(9), task.to_string())
        .tags(intent.tags.iter().cloned())
        .tag(Tag::identifier("second"))
        .sign_with_keys(&f.owner)
        .unwrap();
    f.db.insert_event(f.community, &second, Some(channel))
        .await
        .unwrap();
    let mut reserved = request.clone();
    reserved.action = Reserve {
        grant_created: created,
        grant_id: initial.id,
        result_read: false,
    };
    reserved.delivery_id = None;
    reserved.handoff_id = second.id;
    reserved.nonce = Uuid::nil();
    f.db.dispatch_control(f.community, &signed(&reserved, &f.owner), &reserved)
        .await
        .unwrap();
    let pointer =
        f.db.dispatch_control(f.community, &signed(&pending, &f.gateway), &pending)
            .await
            .unwrap();
    assert_eq!(
        pointer,
        DispatchResult::Pending {
            root,
            handoff_id: second.id
        }
    );
    reserved.action = RevokeDispatch;
    reserved.nonce = Uuid::new_v4();
    f.db.dispatch_control(f.community, &signed(&reserved, &f.owner), &reserved)
        .await
        .unwrap();
    assert_eq!(
        f.db.dispatch_control(f.community, &signed(&pending, &f.gateway), &pending)
            .await
            .unwrap(),
        DispatchResult::Empty
    );
    reserved.action = Take;
    assert!(f
        .db
        .dispatch_control(f.community, &signed(&reserved, &f.gateway), &reserved)
        .await
        .is_err());
    // Lower event ID wins an equal timestamp under NIP-01.

    f.db.replace_parameterized_event(
        f.community,
        &replacement,
        &f.gateway.public_key().to_hex(),
        None,
    )
    .await
    .unwrap();
    assert!(f
        .db
        .dispatch_control(f.community, &signed(&request, &f.gateway), &request)
        .await
        .is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dispatch_lific_two_controller_destinations_one_take() {
    lific_competition(false).await;
    lific_competition(true).await;
}

async fn lific_competition(hosted: bool) {
    use super::super::dispatch::LificEnrollment;
    fn pin(req: &buzz_core::dispatch::DispatchRequest, project: i64) -> LificEnrollment {
        serde_json::from_value(serde_json::json!({"scope":req.scope,"origin":"https://pilot.example.test","project":project})).unwrap()
    }
    use buzz_core::dispatch::{DispatchAction::*, DispatchRequest, DispatchScope, LIFIC_TASK};
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    for signer in [&f.owner, &f.gateway] {
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
            .bind(f.community.as_uuid())
            .bind(signer.public_key().to_hex())
            .execute(&f.db.pool)
            .await
            .unwrap();
    }
    let created = f.time - 30;
    let grant = Delegation::grant_with(f.gateway.public_key(), created + 600, created, all())
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
    let destination = Uuid::new_v4();
    let mut requests = vec![];
    for index in [1, 2] {
        let root = nostr::EventId::from_byte_array([index; 32]);
        let task = serde_json::json!({"operation":LIFIC_TASK,"channel":channel,"root":root,
            "owner":"operator","target":"ghost-kitchen","repository":"voltagecloud/ghost-kitchen","title":"Task",
            "instructions":format!("Lific issue: https://pilot.example.test 7 123 42\nWork {index}")});
        let intent = EventBuilder::new(Kind::Custom(9), task.to_string())
            .tags([
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["e", &root.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&f.owner)
            .unwrap();
        f.db.insert_event(f.community, &intent, Some(channel))
            .await
            .unwrap();
        let mut req = DispatchRequest {
            scope: DispatchScope {
                community: *f.community.as_uuid(),
                destination: if hosted { destination } else { Uuid::new_v4() },
                channel,
                gateway: f.gateway.public_key(),
                owner_key: f.owner.public_key(),
                owner: "operator".into(),
                target: "ghost-kitchen".into(),
                repository: "voltagecloud/ghost-kitchen".into(),
            },
            root,
            handoff_id: intent.id,
            nonce: Uuid::nil(),
            delivery_id: None,
            action: Reserve {
                grant_created: created,
                grant_id: grant.id,
                result_read: false,
            },
        };
        let approval = req.builder().unwrap().sign_with_keys(&f.owner).unwrap();
        assert!(f
            .db
            .dispatch_control(f.community, &approval, &req)
            .await
            .is_err());
        if hosted {
            assert!(f
                .db
                .dispatch_scoped(f.community, &approval, &req, false, Some(&pin(&req, 8)))
                .await
                .is_err());
            for _ in 0..2 {
                f.db.dispatch_scoped(f.community, &approval, &req, false, Some(&pin(&req, 7)))
                    .await
                    .unwrap();
            }
        } else {
            f.db.fixture_dispatch(f.community, &approval, &req)
                .await
                .unwrap();
        }
        req.action = Take;
        req.nonce = Uuid::new_v4();
        let take = req.builder().unwrap().sign_with_keys(&f.gateway).unwrap();
        assert!(f
            .db
            .dispatch_control(f.community, &take, &req)
            .await
            .is_err());
        requests.push(req);
    }
    let enrollment = &pin(&requests[0], 7);
    let call = |req: DispatchRequest| {
        let db = &f.db;
        let signed = req.builder().unwrap().sign_with_keys(&f.gateway).unwrap();
        async move {
            if hosted {
                db.dispatch_scoped(f.community, &signed, &req, false, Some(enrollment))
                    .await
            } else {
                db.fixture_dispatch(f.community, &signed, &req).await
            }
        }
    };
    let mut waiting = requests[0].clone();
    waiting.action = Pending;
    waiting.root = nostr::EventId::from_byte_array([0; 32]);
    waiting.handoff_id = waiting.root;
    assert!(matches!(
        call(waiting.clone()).await.unwrap(),
        DispatchResult::Pending { .. }
    ));
    let signed = waiting
        .builder()
        .unwrap()
        .sign_with_keys(&f.gateway)
        .unwrap();
    assert_eq!(
        f.db.dispatch_scoped(f.community, &signed, &waiting, false, None)
            .await
            .unwrap(),
        DispatchResult::Empty
    );
    assert_eq!(
        f.db.dispatch_scoped(
            f.community,
            &signed,
            &waiting,
            false,
            Some(&pin(&waiting, 8))
        )
        .await
        .unwrap(),
        DispatchResult::Empty
    );
    if hosted {
        use super::super::dispatch::pending_page;
        let mut tx =
            f.db.begin_event_write_transaction(f.community)
                .await
                .unwrap();
        let page = pending_page(&mut tx, &waiting, (0, ""), 1).await.unwrap();
        let (id, at, _, root, _) = &page[0];
        let tag = format!("approve:{id}:{root}");
        // Simulate disappearance between pages inside a rolled-back test transaction.
        let removed = sqlx::query(
            "DELETE FROM parameterized_event_watermarks WHERE community_id=$1 AND d_tag=$2",
        )
        .bind(f.community.as_uuid())
        .bind(&tag)
        .execute(tx.conn())
        .await
        .unwrap();
        assert_eq!(removed.rows_affected(), 1);
        let next = pending_page(&mut tx, &waiting, (*at, &tag), 1)
            .await
            .unwrap();
        assert_ne!(next[0].0, *id);
    }
    let (left, right) = tokio::join!(call(requests[0].clone()), call(requests[1].clone()));
    assert_ne!(left.is_ok(), right.is_ok());
    assert_eq!(call(waiting).await.unwrap(), DispatchResult::Empty);
    let index = usize::from(right.is_ok());
    let mut winner = requests[index].clone();
    let mut loser = requests[1 - index].clone();
    loser.action = Original;
    assert!(call(loser).await.is_err());
    // Simulate losing the take reply and recovering from the durable receipt.
    for request in requests {
        assert!(call(request).await.is_err());
    }
    winner.action = Original;
    let receipt = call(winner.clone()).await.unwrap();
    winner.action = Dispatch;
    let DispatchResult::Receipt { delivery_id, .. } = receipt else {
        panic!("expected original receipt")
    };
    winner.delivery_id = Some(delivery_id);
    assert!(call(winner.clone()).await.is_ok());
    let mut other = winner.clone();
    other.scope.destination = Uuid::new_v4();
    assert!(call(other).await.is_err());
    f.grant(all()).await;
    assert!(call(winner).await.is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delegated_channel_access_requires_both_posting_roles_and_a_live_grant_on_this_channel() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let other = Uuid::new_v4();
    f.create("other", other).await.unwrap();
    let owner = f.owner.public_key();
    let gateway = f.gateway.public_key();
    let check = |id| {
        f.db.authorize_delegated_channel_access(f.community, owner, gateway, id)
    };
    check(channel).await.unwrap();
    for (key, role) in [(owner, "owner"), (gateway, "member")] {
        f.set_role(channel, key, "guest").await;
        refused(check(channel).await, "unavailable");
        check(other).await.unwrap();
        f.set_role(channel, key, role).await;
    }
    f.db.archive_channel(f.community, channel).await.unwrap();
    refused(check(channel).await, "unavailable");
    check(other).await.unwrap();
    f.grant(Permissions::NONE.with(Permission::ChannelCreate))
        .await;
    refused(check(other).await, "unavailable");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delegated_channel_access_rechecks_expiry_revocation_and_renewal() {
    let f = Fixture::new(all()).await;
    let channel = f.workspace().await;
    let gateway = f.gateway.public_key();
    let check = || {
        f.db.authorize_delegated_channel_access(f.community, f.owner.public_key(), gateway, channel)
    };
    check().await.unwrap();
    // Each signed replacement is newer than the previous head. No wall-clock sleeps.
    for (offset, active) in [(20, false), (19, true), (18, false), (17, true)] {
        let at = f.time - offset;
        let builder = match offset {
            20 => Delegation::grant_with(gateway, f.time - 1, at, all()),
            18 => Delegation::revoke(gateway, at),
            _ => Delegation::grant_with(gateway, at + 600, at, all()),
        };
        let event = builder.unwrap().sign_with_keys(&f.owner).unwrap();
        f.db.replace_parameterized_event(f.community, &event, &gateway.to_hex(), None)
            .await
            .unwrap();
        if active {
            check().await.unwrap();
        } else {
            refused(check().await, "no active delegation");
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delegated_channel_access_follows_removal_bot_owner_and_promotion() {
    let f = &Fixture::new(all()).await;
    let channel = f.workspace().await;
    let owner = f.owner.public_key();
    let gateway = f.gateway.public_key();
    let check = || {
        f.db.authorize_delegated_channel_access(f.community, owner, gateway, channel)
    };
    let removed = move |key: PublicKey, gone: bool| async move {
        sqlx::query(
            "UPDATE channel_members SET removed_at = CASE WHEN $4 THEN now() END
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(f.community.as_uuid())
        .bind(channel)
        .bind(key.to_bytes().as_slice())
        .bind(gone)
        .execute(&f.db.pool)
        .await
        .unwrap();
    };
    check().await.unwrap();
    // Leaving the channel refuses the next read; rejoining allows it again.
    for key in [owner, gateway] {
        removed(key, true).await;
        refused(check().await, "unavailable");
        removed(key, false).await;
        check().await.unwrap();
    }
    // An owner whose seat is a bot role reads nothing through a gateway.
    f.set_role(channel, owner, "bot").await;
    refused(check().await, "unavailable");
    // Any posting human role allows the read, including a promoted gateway.
    for (owner_role, gateway_role) in [("member", "member"), ("admin", "admin"), ("owner", "bot")] {
        f.set_role(channel, owner, owner_role).await;
        f.set_role(channel, gateway, gateway_role).await;
        check().await.unwrap();
    }
}
