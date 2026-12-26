//! Owner-key workspace writes and the daemon's validated JSON listing.
use buzz_core::kind::KIND_PROJECT;
use buzz_sdk::paseo::{
    build_delegated_channel_action, build_workspace_approval, DelegatedChannelActionRequest,
    DelegatedChannelCreate, WorkspaceApprovalPayload,
};
use nostr::{Event, EventBuilder, PublicKey, Tag, Timestamp};
use serde_json::{json, Value};
use uuid::Uuid;

use super::workspaces;
use crate::{client::BuzzClient, commands::parse_write_response, error::CliError};

/// Activity visibility of a workspace.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    /// Public: channel members read your agents' progress summaries.
    Channel,
    /// Private: only you and your gateways see your agents' activity.
    Private,
}

#[derive(clap::Subcommand)]
pub(crate) enum WorkspaceCmd {
    /// Create a workspace; metadata is readable by the whole community.
    Create {
        /// Workspace directory on the hosted daemon; derived from --name when omitted.
        /// Explicit values use lowercase letters, digits, dots, underscores, hyphens.
        #[arg(long, required_unless_present = "name")]
        slug: Option<String>,
        /// Display name, stored verbatim and shown as the hosted daemon's Paseo label; also supplies the default slug.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        channel: Uuid,
        /// GitHub URL for prompt context; repeatable. Sources are not materialized locally.
        #[arg(long)]
        source: Vec<String>,
        /// Optional NIP-34 member coordinate, or your repository ID.
        #[arg(long)]
        repo: Vec<String>,
        #[arg(long)]
        listed: bool,
        /// Also check this agent's membership; repeatable.
        #[arg(long)]
        agent: Vec<PublicKey>,
        /// Prepare only this live gateway instead of all delegated gateways.
        #[arg(long)]
        gateway: Option<PublicKey>,
    },
    /// Approve a hosted request with one guarded relay write.
    Approve {
        #[arg(long)]
        name: String,
        #[arg(long)]
        channel: Uuid,
        #[arg(long)]
        gateway: PublicKey,
        #[arg(long)]
        teammate: Option<PublicKey>,
        #[arg(long)]
        created_at: u64,
        #[arg(long)]
        new_channel: Option<String>,
        #[arg(long, requires = "new_channel")]
        description: Option<String>,
        /// Reconcile the exact workspace an older setup journal may have written.
        #[arg(long, conflicts_with = "new_channel")]
        reconcile_legacy: bool,
        /// Enroll only these of your agents (comma-separated hex keys).
        /// `--agents` with no value enrolls none. Omitted, every eligible
        /// agent joins, as before. Keep the list across retries.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        agents: Option<Vec<PublicKey>>,
    },
    /// Create a private channel and its workspace with this gateway key,
    /// under the owner's grant with the channel-create permission. The
    /// workspace name is read from stdin. Retry with the same --request and
    /// --created-at: the relay returns the committed result.
    CreateForOwner {
        /// Owner whose grant permits the create.
        #[arg(long)]
        owner: PublicKey,
        /// Request ID, which becomes the channel ID.
        #[arg(long)]
        request: Uuid,
        /// Signing time of the request's records, fixed across retries.
        #[arg(long)]
        created_at: u64,
        /// Enroll only these agents of the owner (comma-separated hex keys).
        /// `--agents` with no value enrolls none. Omitted, the relay enrolls
        /// every eligible agent, as before. Keep the list across retries.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        agents: Option<Vec<PublicKey>>,
    },
    /// Print the owner's agents that a create for the owner can select, as
    /// {"agents":[{"pubkey","name"}],"excluded":[…],"warnings":[…]}.
    OwnerAgents {
        /// Owner whose agents to list.
        #[arg(long)]
        owner: PublicKey,
    },
    /// List verified, active agents of this owner with posting membership
    /// in the exact owned or shared workspace. A failed roster read is never an empty list.
    Workers {
        #[arg(long)]
        owner: PublicKey,
        #[arg(long)]
        directory: String,
    },
    /// Read the configured owner's current role from the signed channel roster.
    ViewerRole {
        #[arg(long)]
        owner: PublicKey,
        #[arg(long)]
        channel: Uuid,
    },
    /// Print validated workspaces and directory names as JSON.
    List {
        /// Workspace signer, required when reading through a daemon gateway.
        #[arg(long)]
        owner: Option<PublicKey>,
        /// Print {"workspaces":[…],"on_archived_channels":[…]}: also the
        /// workspaces the daemon skips only because their channel is
        /// archived, with each channel's name, newest first.
        #[arg(long)]
        with_archived: bool,
        /// Print {"workspaces":[…],"shared":[{channel,name,directory,can_post}]}:
        /// also the channels teammates bound to a workspace that you belong to.
        #[arg(long)]
        with_shared: bool,
    },
    /// Prepare the gateway and an optional agent to post in an existing workspace.
    Prepare {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        channel: Uuid,
        #[arg(long)]
        gateway: PublicKey,
        #[arg(long)]
        agent: Option<PublicKey>,
        /// Initialize sharing when the owner asks for it during workspace setup.
        #[arg(long, requires = "agent")]
        share_agent: bool,
    },
    /// Update a marked workspace, preserving members and unknown tags.
    Update {
        #[arg(long)]
        slug: String,
        /// New display name; the hosted daemon shows it as the Paseo label. The slug stays.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        channel: Option<Uuid>,
        /// Replace all sources; repeatable.
        #[arg(long, conflicts_with = "clear_sources")]
        source: Vec<String>,
        #[arg(long)]
        clear_sources: bool,
        #[arg(long, conflicts_with = "unlisted")]
        listed: bool,
        #[arg(long)]
        unlisted: bool,
        /// `channel` shares progress summaries of your agents with the
        /// channel's members (a public workspace); `private` removes it.
        #[arg(long, value_enum)]
        activity: Option<Activity>,
    },
    /// Print whether each owner is a public owner in the channel: every
    /// workspace record of theirs bound to it carries the public marker.
    /// A failed read is an error, never public.
    Activity {
        #[arg(long)]
        channel: Uuid,
        /// Owner to check; repeatable.
        #[arg(long, required = true)]
        owner: Vec<PublicKey>,
    },
    /// Delete only an owner-signed marked workspace; keep channel memberships.
    Delete {
        #[arg(long)]
        slug: String,
    },
}

fn shared_json(shared: &super::shared_workspaces::SharedSelection) -> Value {
    Value::Array(
        shared
            .shared
            .iter()
            .map(super::shared_workspaces::SharedChannel::to_json)
            .collect(),
    )
}

pub(super) async fn dispatch(command: WorkspaceCmd, client: &BuzzClient) -> Result<(), CliError> {
    println!("{}", execute(command, client).await?);
    Ok(())
}

async fn execute(command: WorkspaceCmd, client: &BuzzClient) -> Result<Value, CliError> {
    if let WorkspaceCmd::Workers { owner, directory } = command {
        return workspace_workers(client, owner, &directory).await;
    }
    if let WorkspaceCmd::ViewerRole { owner, channel } = command {
        let role = super::workspace_membership::roster_role(client, channel, owner).await?;
        return Ok(json!({"role":role.map(|r| r.as_str())}));
    }
    if let WorkspaceCmd::List {
        owner,
        with_archived,
        with_shared,
    } = command
    {
        let reader = owner.unwrap_or(client.keys().public_key());
        let mut selection = workspaces::load(client, reader).await?;
        let shared = if with_shared {
            let owned = selection.workspaces.iter().map(|w| w.channel).collect();
            Some(super::shared_workspaces::load_shared(client, reader, &owned).await?)
        } else {
            None
        };
        for skipped in selection.skipped {
            eprintln!("workspace {:?}: {}", skipped.slug, skipped.reason);
        }
        if with_archived {
            // The same bound as the daemon's own list keeps the output small.
            selection
                .on_archived_channels
                .truncate(workspaces::MAX_WORKSPACES);
            let mut out = json!({
                "workspaces": selection.workspaces,
                "on_archived_channels": selection.on_archived_channels,
            });
            if let Some(shared) = &shared {
                out["shared"] = shared_json(shared);
            }
            return Ok(out);
        }
        if let Some(shared) = &shared {
            return Ok(json!({
                "workspaces": selection.workspaces,
                "shared": shared_json(shared),
            }));
        }
        return serde_json::to_value(selection.workspaces)
            .map_err(|e| CliError::Other(e.to_string()));
    }
    if let WorkspaceCmd::Activity { channel, owner } = command {
        let mut owners = Vec::new();
        for owner in owner {
            let public = workspaces::public_owner(client, owner, channel).await?;
            owners.push(json!({"owner": owner.to_hex(), "public": public}));
        }
        return Ok(json!({"channel": channel, "owners": owners}));
    }
    if let WorkspaceCmd::OwnerAgents { owner } = command {
        return super::delegated::owner_agents(client, owner).await;
    }
    if client.auth_tag_owner_hex().is_some() {
        return Err(CliError::Auth(
            "workspace writes require the owner's direct signing key".into(),
        ));
    }
    match command {
        WorkspaceCmd::Create {
            slug,
            name,
            channel,
            source,
            repo,
            listed,
            agent,
            gateway,
        } => {
            let derived = slug.is_none();
            let slug = match slug {
                Some(slug) => slug,
                None => derive_slug(name.as_deref().unwrap_or_default())?,
            };
            if workspaces::directory_name(&slug) != slug {
                return Err(CliError::Usage(
                    "workspace slug must match ^[a-z0-9][a-z0-9._-]{0,63}$ (for example payments-review); it is displayed unchanged in Paseo".into(),
                ));
            }
            let tags = create_tags(
                client.keys().public_key(),
                &slug,
                name.as_deref(),
                channel,
                &source,
                &repo,
                listed,
            )?;
            let builder = build("", tags.clone())?;
            let candidate = client.sign_event(builder)?;
            validate_candidate(client, &candidate).await?;
            let head = fetch_head(client, &slug).await?;
            if let Some(head) = &head {
                if derived {
                    return Err(CliError::Conflict(format!(
                        "derived workspace slug {slug:?} already exists for this owner; choose an explicit --slug"
                    )));
                }
                require_marker(head)?;
                if head.tags != candidate.tags || head.content != candidate.content {
                    return Err(CliError::Conflict(format!("workspace {slug:?} already exists with different metadata; use workspace update")));
                }
            }
            eprintln!("Warning: workspace metadata (name, channel UUID, and source repository names) is community-readable, even when unlisted.");
            let warnings = if let Some(gateway) = gateway {
                super::workspace_membership::ensure_gateway(client, channel, gateway).await?;
                for key in &agent {
                    super::workspace_membership::ensure_agent(client, channel, *key).await?;
                }
                Vec::new()
            } else {
                super::workspace_membership::ensure(client, channel, &agent).await?
            };
            let expected_id = head.as_ref().map_or(candidate.id, |head| head.id);
            let mut response = if let Some(head) = head {
                json!({"event_id":head.id,"accepted":true,"unchanged":true})
            } else {
                publish(client, candidate.clone()).await?
            };
            verify_head(client, &slug, expected_id).await?;
            response["slug"] = json!(slug);
            response["message"] = json!(format!(
                "{slug} is the workspace directory; the hosted daemon shows the workspace name as its Paseo label"
            ));
            response["warnings"] = json!(warnings);
            if crate::links::is_linkable_dtag(&slug) {
                response["link"] = json!(crate::links::project_link(
                    &client.keys().public_key().to_hex(),
                    &slug
                ));
            }
            Ok(response)
        }
        WorkspaceCmd::Approve {
            name,
            channel,
            gateway,
            teammate,
            created_at,
            new_channel,
            description,
            reconcile_legacy,
            agents,
        } => {
            let slug = derive_slug(&name)?;
            let owner = client.keys().public_key();
            let tags = create_tags(owner, &slug, Some(&name), channel, &[], &[], false)?;
            let candidate = client
                .sign_event(build("", tags)?.custom_created_at(Timestamp::from(created_at)))?;
            let project = match fetch_head(client, &slug).await? {
                None => candidate,
                Some(head)
                    if head.id == candidate.id
                        || (reconcile_legacy
                            && head.tags == candidate.tags
                            && head.content == candidate.content) =>
                {
                    head
                }
                Some(_) => {
                    return Err(CliError::Conflict(
                        "the requested workspace slug already exists".into(),
                    ))
                }
            };
            let channel_create = new_channel
                .as_ref()
                .map(|name| {
                    let builder = buzz_sdk::build_create_channel(
                        channel,
                        name,
                        Some(buzz_sdk::Visibility::Private),
                        Some(buzz_sdk::ChannelKind::Stream),
                        description.as_deref(),
                        None,
                        false,
                    )
                    .map_err(|error| CliError::Usage(error.to_string()))?;
                    client.sign_event(
                        builder
                            .tags(teammate.into_iter().chain([gateway]).map(Tag::public_key))
                            .custom_created_at(Timestamp::from(created_at)),
                    )
                })
                .transpose()?;
            let approval = WorkspaceApprovalPayload {
                project,
                gateway,
                teammate,
                channel_create,
                agents: agents.clone(),
            };
            let command = build_workspace_approval(&approval)
                .map_err(|error| CliError::Other(error.to_string()))?;
            publish(client, client.sign_event(command)?).await?;
            // The roster read back, so a skipped agent is never shown as joined.
            let report = match &agents {
                None => Value::Null,
                Some(agents) => match super::delegated::joined(client, channel, agents).await {
                    Some((joined, missing)) => json!({"joined": joined, "not_joined": missing}),
                    None => Value::Null,
                },
            };
            Ok(json!({"accepted":true,"slug":slug,"agents":report}))
        }
        WorkspaceCmd::Prepare {
            slug,
            channel,
            gateway,
            agent,
            share_agent,
        } => {
            let owner = client.keys().public_key();
            let workspace = workspaces::load(client, owner)
                .await?
                .workspaces
                .into_iter()
                .find(|workspace| workspace.slug == slug && workspace.channel == channel)
                .ok_or_else(|| CliError::NotFound("no active workspace with that slug".into()))?;
            super::workspace_membership::ensure_gateway(client, workspace.channel, gateway).await?;
            let mut shared = false;
            if let Some(agent) = agent {
                super::workspace_membership::ensure_agent(client, workspace.channel, agent).await?;
                if share_agent {
                    shared =
                        super::channel_agents::share_new_worker(client, channel, agent).await?;
                }
            }
            Ok(
                json!({"slug": slug, "channel": workspace.channel, "directory": workspace.directory, "shared": shared}),
            )
        }
        WorkspaceCmd::Update {
            slug,
            name,
            channel,
            source,
            clear_sources,
            listed,
            unlisted,
            activity,
        } => {
            if name.is_none()
                && channel.is_none()
                && source.is_empty()
                && !clear_sources
                && !listed
                && !unlisted
                && activity.is_none()
            {
                return Err(CliError::Usage(
                    "workspace update requires at least one change".into(),
                ));
            }
            let head = require_head(client, &slug).await?;
            let tags = update_tags(
                &head,
                name.as_deref(),
                channel,
                &source,
                clear_sources,
                listed,
                unlisted,
                activity,
            )?;
            let candidate = client.sign_event(
                build(&head.content, tags)?.custom_created_at(next_timestamp(&head)?),
            )?;
            validate_candidate(client, &candidate).await?;
            let warnings = if let Some(channel) = channel {
                super::workspace_membership::ensure(client, channel, &[]).await?
            } else {
                Vec::new()
            };
            let mut response = publish(client, candidate.clone()).await?;
            verify_head(client, &slug, candidate.id).await?;
            response["warnings"] = json!(warnings);
            Ok(response)
        }
        WorkspaceCmd::Delete { slug } => {
            let head = require_head(client, &slug).await?;
            let builder = buzz_sdk::build_delete_addressable(
                KIND_PROJECT,
                &client.keys().public_key().to_hex(),
                &slug,
            )
            .map_err(|e| CliError::Usage(e.to_string()))?
            .custom_created_at(next_timestamp(&head)?);
            let response = publish(client, client.sign_event(builder)?).await?;
            if fetch_head(client, &slug).await?.is_some() {
                return Err(CliError::Conflict(
                    "workspace survived deletion; reread and retry".into(),
                ));
            }
            Ok(response)
        }
        WorkspaceCmd::CreateForOwner {
            owner,
            request,
            created_at,
            agents,
        } => {
            let input = super::read_stdin(512)?;
            let name = input.trim();
            let gateway = client.keys().public_key();
            if owner == gateway || name.chars().count() > 64 {
                return Err(CliError::Usage(
                    "Provide a workspace name of 1 to 64 characters and a separate owner key."
                        .into(),
                ));
            }
            let slug = derive_slug(name)?;
            let created_at = Timestamp::from(created_at);
            let owner_tag = tag(&[super::delegated::OWNER_TAG, &owner.to_hex()])?;
            let mut tags = create_tags(owner, &slug, Some(name), request, &[], &[], false)?;
            tags.push(owner_tag.clone());
            let project = client.sign_event(build("", tags)?.custom_created_at(created_at))?;
            let channel_create = buzz_sdk::build_create_channel(
                request,
                name,
                Some(buzz_sdk::Visibility::Private),
                Some(buzz_sdk::ChannelKind::Stream),
                None,
                None,
                false,
            )
            .map_err(|error| CliError::Usage(error.to_string()))?;
            let channel_create =
                client.sign_event(channel_create.tag(owner_tag).custom_created_at(created_at))?;
            let create_request = DelegatedChannelActionRequest::create(
                owner,
                DelegatedChannelCreate {
                    project: Box::new(project),
                    channel_create: Box::new(channel_create),
                    agents: agents.clone(),
                },
            );
            let command = build_delegated_channel_action(&create_request)
                .map_err(|error| CliError::Other(error.to_string()))?;
            publish(client, client.sign_event(command)?).await?;
            // Report who joined from the relay's roster, so a skipped agent
            // (archived, deactivated, or refusing adds) is never shown as joined.
            let report = match &agents {
                None => Value::Null,
                Some(agents) => match super::delegated::joined(client, request, agents).await {
                    Some((joined, missing)) => json!({"joined": joined, "not_joined": missing}),
                    None => Value::Null,
                },
            };
            Ok(json!({
                "accepted": true,
                "slug": slug,
                "channel": request,
                "directory": workspaces::directory_name(&slug),
                "agents": report,
            }))
        }
        WorkspaceCmd::ViewerRole { .. }
        | WorkspaceCmd::Workers { .. }
        | WorkspaceCmd::List { .. }
        | WorkspaceCmd::Activity { .. }
        | WorkspaceCmd::OwnerAgents { .. } => {
            Err(CliError::Other("read already dispatched".into()))
        }
    }
}

async fn worker_channel(
    client: &BuzzClient,
    owner: PublicKey,
    directory: &str,
) -> Result<Uuid, CliError> {
    let selection = workspaces::load(client, owner).await?;
    if let Some(channel) = super::shared_workspaces::channel_of_directory(directory) {
        let owned = selection.workspaces.iter().map(|w| w.channel).collect();
        let shared = super::shared_workspaces::load_shared(client, owner, &owned).await?;
        return shared
            .shared
            .into_iter()
            .find(|w| w.channel == channel && w.can_post)
            .map(|w| w.channel)
            .ok_or_else(|| CliError::Auth("shared workspace access is unverified".into()));
    }
    let mut matches = selection
        .workspaces
        .iter()
        .filter(|w| w.directory == directory);
    let (Some(workspace), None) = (matches.next(), matches.next()) else {
        return Err(CliError::Usage(
            "expected one active owner workspace".into(),
        ));
    };
    Ok(workspace.channel)
}

async fn workspace_workers(
    client: &BuzzClient,
    owner: PublicKey,
    directory: &str,
) -> Result<Value, CliError> {
    let channel = worker_channel(client, owner, directory).await?;
    let mut excluded = Vec::new();
    let owned =
        super::channel_agents::owned(client, owner, Timestamp::now().as_secs(), &mut excluded)
            .await?;
    let archived = crate::commands::agents::fetch_archived_snapshot_with(client, true).await?;
    // Discovery can be stale by now. Authorize both parties from the same
    // strongly consistent, relay-signed roster after the other reads.
    let members = super::delegated::read_members(client, channel)
        .await
        .ok_or_else(|| CliError::Other("workspace roster is unverified".into()))?;
    let can_post = |key| members.iter().any(|(k, role)| *k == key && role.can_post());
    if !can_post(owner) {
        return Err(CliError::Auth(
            "workspace posting access is unverified".into(),
        ));
    }
    let agents: Vec<_> = owned
        .agents
        .iter()
        .filter(|agent| can_post(agent.pubkey) && !archived.contains(&agent.pubkey.to_hex()))
        .map(|agent| json!({"pubkey": agent.pubkey, "name": agent.name}))
        .collect();
    Ok(json!({"directory": directory, "channel": channel, "agents": agents}))
}

// Only ASCII letters are case-folded: Unicode names must not transliterate into ASCII.
fn derive_slug(name: &str) -> Result<String, CliError> {
    let mut slug = String::new();
    let mut separator = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(c.to_ascii_lowercase());
            separator = false;
            if slug.len() >= 64 {
                slug.truncate(64);
                break;
            }
        } else {
            separator = true;
        }
    }
    let slug = slug.trim_end_matches('-').to_owned();
    if slug.is_empty() || workspaces::directory_name(&slug) != slug {
        return Err(CliError::Usage(
            "name cannot produce a readable workspace slug; provide an explicit --slug (for example payments-review)".into(),
        ));
    }
    Ok(slug)
}

fn tag(parts: &[&str]) -> Result<Tag, CliError> {
    Tag::parse(parts.iter().copied()).map_err(|e| CliError::Usage(e.to_string()))
}
fn build(content: &str, tags: Vec<Tag>) -> Result<EventBuilder, CliError> {
    buzz_sdk::build_project_with_tags(content, tags).map_err(|e| CliError::Usage(e.to_string()))
}
fn source_tags(sources: &[String]) -> Result<Vec<Tag>, CliError> {
    if sources.len() > 16 {
        return Err(CliError::Usage("at most 16 sources per workspace".into()));
    }
    sources
        .iter()
        .map(|source| {
            workspaces::validate_source(source).map_err(CliError::Usage)?;
            tag(&["buzz-source", source])
        })
        .collect()
}
#[allow(clippy::too_many_arguments)]
fn create_tags(
    owner: PublicKey,
    slug: &str,
    name: Option<&str>,
    channel: Uuid,
    sources: &[String],
    repos: &[String],
    listed: bool,
) -> Result<Vec<Tag>, CliError> {
    let mut tags = vec![
        tag(&["d", slug])?,
        tag(&["buzz-paseo", "workspace"])?,
        tag(&["buzz-channel", &channel.to_string()])?,
        tag(&[
            "buzz-visibility",
            if listed { "listed" } else { "unlisted" },
        ])?,
    ];
    if let Some(name) = name {
        tags.push(tag(&["name", name])?);
    }
    tags.extend(source_tags(sources)?);
    for repo in repos {
        let coord = if repo.contains(':') {
            repo.clone()
        } else {
            format!("30617:{}:{repo}", owner.to_hex())
        };
        buzz_sdk::ProjectMemberCoord::parse_full(&coord)
            .map_err(|e| CliError::Usage(e.to_string()))?;
        tags.push(tag(&["a", &coord])?);
    }
    Ok(tags)
}
#[allow(clippy::too_many_arguments)]
fn update_tags(
    head: &Event,
    name: Option<&str>,
    channel: Option<Uuid>,
    sources: &[String],
    clear_sources: bool,
    listed: bool,
    unlisted: bool,
    activity: Option<Activity>,
) -> Result<Vec<Tag>, CliError> {
    require_marker(head)?;
    let mut tags: Vec<_> = head
        .tags
        .iter()
        .filter(|t| match t.as_slice().first().map(String::as_str) {
            Some("auth") => false,
            Some("name") => name.is_none(),
            Some("buzz-channel") => channel.is_none(),
            Some("buzz-source") => sources.is_empty() && !clear_sources,
            Some("buzz-visibility") => !listed && !unlisted,
            Some(buzz_sdk::workspace_activity::ACTIVITY_TAG) => activity.is_none(),
            _ => true,
        })
        .cloned()
        .collect();
    if let Some(name) = name {
        tags.push(tag(&["name", name])?);
    }
    if let Some(channel) = channel {
        tags.push(tag(&["buzz-channel", &channel.to_string()])?);
    }
    tags.extend(source_tags(sources)?);
    if listed || unlisted {
        tags.push(tag(&[
            "buzz-visibility",
            if listed { "listed" } else { "unlisted" },
        ])?);
    }
    if activity == Some(Activity::Channel) {
        tags.push(tag(&[
            buzz_sdk::workspace_activity::ACTIVITY_TAG,
            buzz_sdk::workspace_activity::ACTIVITY_CHANNEL,
        ])?);
    }
    Ok(tags)
}
fn require_marker(head: &Event) -> Result<(), CliError> {
    if !workspaces::marked(head) {
        return Err(CliError::Usage(
            "project is not a marked Paseo workspace".into(),
        ));
    }
    Ok(())
}
fn next_timestamp(head: &Event) -> Result<Timestamp, CliError> {
    let next = head
        .created_at
        .as_secs()
        .checked_add(1)
        .ok_or_else(|| CliError::Conflict("workspace timestamp cannot advance".into()))?;
    Ok(Timestamp::from(next.max(Timestamp::now().as_secs())))
}
async fn fetch_head(client: &BuzzClient, slug: &str) -> Result<Option<Event>, CliError> {
    if slug.is_empty() || slug.len() > buzz_sdk::PROJECT_D_MAX_LEN {
        return Err(CliError::Usage("invalid workspace slug length".into()));
    }
    let raw=client.query(&json!({"consistency":"strong","kinds":[KIND_PROJECT],"authors":[client.keys().public_key()],"#d":[slug],"limit":1})).await?;
    let mut events: Vec<Event> = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid project head: {e}")))?;
    if events.len() > 1 {
        return Err(CliError::Other("multiple project heads returned".into()));
    }
    if let Some(head) = events.first() {
        if head.pubkey != client.keys().public_key()
            || head.kind.as_u16() as u32 != KIND_PROJECT
            || head.verify().is_err()
            || head.tags.identifier() != Some(slug)
        {
            return Err(CliError::Other("unrelated or invalid project head".into()));
        }
    }
    Ok(events.pop())
}
async fn require_head(client: &BuzzClient, slug: &str) -> Result<Event, CliError> {
    let head = fetch_head(client, slug)
        .await?
        .ok_or_else(|| CliError::NotFound(format!("workspace {slug:?} not found")))?;
    require_marker(&head)?;
    Ok(head)
}
async fn validate_candidate(client: &BuzzClient, candidate: &Event) -> Result<(), CliError> {
    let channel = candidate
        .tags
        .iter()
        .find_map(|t| match t.as_slice() {
            [k, v, ..] if k == "buzz-channel" => Some(v),
            _ => None,
        })
        .ok_or_else(|| CliError::Usage("workspace needs a channel".into()))?;
    let channel = Uuid::parse_str(channel)
        .map_err(|_| CliError::Usage("invalid workspace channel UUID".into()))?
        .to_string();
    let metadata = client
        .query_all_bounded(
            json!({"consistency":"strong","kinds":[39000],"#d":[channel]}),
            2,
        )
        .await?;
    let selection = workspaces::select(
        client.keys().public_key(),
        std::slice::from_ref(candidate),
        &metadata,
    );
    if selection.workspaces.len() != 1 {
        return Err(CliError::Usage(
            selection
                .skipped
                .first()
                .map(|s| s.reason.clone())
                .unwrap_or("invalid workspace".into()),
        ));
    }
    Ok(())
}
async fn publish(client: &BuzzClient, event: Event) -> Result<Value, CliError> {
    let raw = client.submit_event(event).await?;
    serde_json::from_str(&parse_write_response(
        &raw,
        "workspace changed concurrently; retry",
    )?)
    .map_err(|e| CliError::Other(e.to_string()))
}
async fn verify_head(client: &BuzzClient, slug: &str, id: nostr::EventId) -> Result<(), CliError> {
    let head = fetch_head(client, slug).await?;
    if !head.is_some_and(|head| head.id == id) {
        return Err(CliError::Conflict(
            "workspace changed concurrently; reread and retry".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "workspace_commands_tests.rs"]
mod tests;
