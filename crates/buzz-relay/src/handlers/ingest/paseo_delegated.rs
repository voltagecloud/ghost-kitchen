//! Gateway-signed requests that act for the owner under a permission on the
//! owner's live gateway grant (`docs/hosted-channel-management.md`).
//!
//! The relay checks the grant, the permission and the owner's current channel
//! role inside the commit transaction. The gateway signs every stored record,
//! so the relay keeps proof of who acted, and the request names the owner.

use std::sync::Arc;

use buzz_core::kind::{
    event_kind_u32, KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION,
    KIND_NIP29_CREATE_GROUP, KIND_PROJECT,
};
use buzz_core::tenant::TenantContext;
use buzz_db::channel::{
    ChannelType, ChannelVisibility, DelegatedMemberAction, DelegatedMemberChange,
    DelegatedMemberOutcome, HostedSigner, HostedWorkspaceApproval, NewChannel, MAX_SELECTED_AGENTS,
};
use nostr::{Event, PublicKey};
use serde::Deserialize;
use tracing::warn;
use uuid::Uuid;

use super::{
    invalid, map_db_error, private_channel, publish_workspace, singleton, validate_signed_record,
    workspace_project,
};
use crate::handlers::event::dispatch_persistent_event;
use crate::handlers::ingest::IngestError;
use crate::handlers::side_effects;
use crate::state::AppState;

/// Tag naming the owner on every gateway-signed record a request creates.
pub(crate) const OWNER_TAG: &str = "buzz-owner";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    owner: PublicKey,
    action: Action,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
enum Action {
    /// A new private channel and its workspace. The channel UUID is the
    /// request ID; the gateway keeps both events to retry exactly.
    Create {
        project: Box<Event>,
        channel_create: Box<Event>,
        /// The owner's agents to enroll. Absent enrolls every eligible
        /// agent, as older gateways expect; present enrolls only these.
        /// `null` is malformed, never "absent".
        #[serde(default, deserialize_with = "present_list")]
        agents: Option<Vec<PublicKey>>,
    },
    /// One person's membership in one channel.
    Member {
        channel: Uuid,
        pubkey: PublicKey,
        change: Change,
    },
}

/// Refuse a selection longer than the relay enrolls in one write.
pub(super) fn bounded_selection(agents: Option<&[PublicKey]>) -> Result<(), IngestError> {
    if agents.is_some_and(|agents| agents.len() > MAX_SELECTED_AGENTS) {
        return Err(invalid(&format!(
            "a selection names at most {MAX_SELECTED_AGENTS} agents"
        )));
    }
    Ok(())
}

/// A field that, when present, must be a list: `null` fails to parse.
pub(super) fn present_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<PublicKey>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Change {
    Add,
    Remove,
    Promote,
    Demote,
}

impl From<Change> for DelegatedMemberChange {
    fn from(change: Change) -> Self {
        match change {
            Change::Add => Self::Add,
            Change::Remove => Self::Remove,
            Change::Promote => Self::Promote,
            Change::Demote => Self::Demote,
        }
    }
}

fn has_tag(event: &Event, name: &str) -> bool {
    event
        .tags
        .iter()
        .any(|tag| tag.as_slice().first().is_some_and(|first| first == name))
}

/// Handle one request; `Ok(true)` when it repeated a committed one.
pub(crate) async fn handle(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    command: &Event,
) -> Result<bool, IngestError> {
    let gateway = command.pubkey;
    let content = command.content.clone();
    let request = tokio::task::spawn_blocking(move || {
        let request: Request = serde_json::from_str(&content)
            .map_err(|_| invalid("malformed delegated channel request"))?;
        if let Action::Create {
            project,
            channel_create,
            agents,
        } = &request.action
        {
            bounded_selection(agents.as_deref())?;
            validate_signed_record(project, gateway, KIND_PROJECT)?;
            validate_signed_record(channel_create, gateway, KIND_NIP29_CREATE_GROUP)?;
        }
        Ok::<_, IngestError>(request)
    })
    .await
    .map_err(|_| IngestError::Internal("error: delegated request verification failed".into()))??;
    let owner = request.owner;
    if owner == gateway || has_tag(command, "auth") {
        return Err(invalid(
            "a delegated request needs a separate owner and a gateway that is not an agent",
        ));
    }
    // A key the relay records as an agent never acts as a gateway.
    if state
        .db
        .get_agent_channel_policies(tenant.community(), &[gateway.to_bytes().to_vec()])
        .await
        .map_err(map_db_error)?
        .values()
        .any(|(_, agent_owner)| agent_owner.is_some())
    {
        return Err(invalid("an agent cannot act as a gateway"));
    }
    match request.action {
        Action::Create {
            project,
            channel_create,
            agents,
        } => {
            if command.tags.iter().next().is_some() {
                return Err(invalid("a delegated create carries its records in content"));
            }
            create(
                tenant,
                state,
                owner,
                gateway,
                &project,
                &channel_create,
                agents.as_deref(),
            )
            .await?;
            Ok(false)
        }
        Action::Member {
            channel,
            pubkey,
            change,
        } => {
            // The stored request is scoped to its channel like any channel
            // event. The nonce makes each intended change a distinct event,
            // so a later identical change is never mistaken for a replay.
            if singleton(command, "h").and_then(|id| id.parse::<Uuid>().ok()) != Some(channel)
                || singleton(command, "nonce").is_none_or(str::is_empty)
                || command.tags.len() != 2
            {
                return Err(invalid(
                    "a membership request carries exactly its channel h tag and a nonce",
                ));
            }
            member(
                tenant,
                state,
                owner,
                command,
                channel,
                pubkey,
                change.into(),
            )
            .await
        }
    }
}

fn owner_tagged(event: &Event, owner: PublicKey) -> bool {
    singleton(event, OWNER_TAG) == Some(owner.to_hex().as_str())
}

async fn create(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    owner: PublicKey,
    gateway: PublicKey,
    project: &Event,
    channel_create: &Event,
    agents: Option<&[PublicKey]>,
) -> Result<(), IngestError> {
    let (slug, channel) = workspace_project(project, &[OWNER_TAG])?;
    let (name, description) = private_channel(channel_create, channel, &[OWNER_TAG])?;
    if !owner_tagged(project, owner)
        || !owner_tagged(channel_create, owner)
        || has_tag(channel_create, "p")
    {
        return Err(invalid(
            "delegated records name their owner once and add no other members",
        ));
    }
    let owner_bytes = owner.to_bytes();
    let members = [gateway.to_bytes().to_vec()];
    let written = state
        .db
        .approve_hosted_workspace(
            tenant.community(),
            HostedWorkspaceApproval {
                project,
                signer: HostedSigner::Gateway { owner },
                slug,
                channel,
                gateway,
                teammate: None,
                new_channel: Some((
                    channel_create,
                    NewChannel {
                        name,
                        channel_type: ChannelType::Stream,
                        visibility: ChannelVisibility::Private,
                        description,
                        created_by: &owner_bytes,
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
        .map_err(map_db_error)?;
    publish_workspace(tenant, state, owner, gateway, None, channel, written).await
}

async fn member(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    owner: PublicKey,
    request: &Event,
    channel: Uuid,
    target: PublicKey,
    change: DelegatedMemberChange,
) -> Result<bool, IngestError> {
    let outcome = state
        .db
        .apply_delegated_member_change(
            tenant.community(),
            DelegatedMemberAction {
                owner,
                request,
                channel,
                target,
                change,
            },
        )
        .await
        .map_err(map_db_error)?;
    let target_bytes = target.to_bytes();
    let actor = request.pubkey.to_bytes();
    let duplicate = match outcome {
        DelegatedMemberOutcome::Duplicate => true,
        DelegatedMemberOutcome::Applied { stored, changed } => {
            if changed {
                announce(tenant, state, channel, &target_bytes, &actor, change).await;
            }
            dispatch_persistent_event(
                tenant,
                state,
                &stored,
                event_kind_u32(&stored.event),
                &request.pubkey.to_hex(),
                None,
            )
            .await;
            false
        }
    };
    // Every outcome, a replay included, repairs the current roster event.
    side_effects::emit_group_discovery_events(tenant, state, channel)
        .await
        .map_err(|error| {
            warn!(%channel, %error, "delegated member discovery emission failed");
            IngestError::Internal("error: channel roster update incomplete; retry".into())
        })?;
    Ok(duplicate)
}

/// The live effects of a committed change, as the matching kind:9000 or
/// kind:9001 has them, with the gateway as the recorded actor.
async fn announce(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel: Uuid,
    target: &[u8],
    actor: &[u8],
    change: DelegatedMemberChange,
) {
    state.invalidate_membership(tenant, channel, target);
    let (message, notification) = if change == DelegatedMemberChange::Remove {
        side_effects::evict_live_channel_subscriptions(tenant, state, channel, target).await;
        side_effects::disable_departed_member_workflows(tenant, state, channel, target).await;
        ("member_removed", KIND_MEMBER_REMOVED_NOTIFICATION)
    } else {
        ("member_joined", KIND_MEMBER_ADDED_NOTIFICATION)
    };
    // The change and its stored request already committed. Like kind:9000,
    // a lost notice is logged; the roster below is the authoritative record.
    if let Err(error) = side_effects::emit_system_message(
        tenant,
        state,
        channel,
        serde_json::json!({
            "type": message,
            "actor": hex::encode(actor),
            "target": hex::encode(target),
        }),
        chrono::Utc::now(),
    )
    .await
    {
        warn!(%channel, %error, "delegated member system message failed");
    }
    if let Err(error) = side_effects::emit_membership_notification(
        tenant,
        state,
        channel,
        target,
        actor,
        notification,
    )
    .await
    {
        warn!(%channel, %error, "delegated membership notification failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents_of(content: &str) -> Result<Option<Vec<PublicKey>>, serde_json::Error> {
        let request: Request = serde_json::from_str(content)?;
        match request.action {
            Action::Create { agents, .. } => Ok(agents),
            Action::Member { .. } => panic!("not a create"),
        }
    }

    #[test]
    fn a_create_agent_list_is_absent_empty_or_a_list_never_null() {
        let owner = nostr::Keys::generate();
        let gateway = nostr::Keys::generate();
        let record = |kind: u16| {
            nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
                .sign_with_keys(&gateway)
                .unwrap()
        };
        let create = |agents: &str| {
            format!(
                r#"{{"owner":"{}","action":{{"create":{{"project":{},"channel_create":{}{agents}}}}}}}"#,
                owner.public_key().to_hex(),
                serde_json::to_string(&record(30621)).unwrap(),
                serde_json::to_string(&record(9007)).unwrap(),
            )
        };
        assert_eq!(agents_of(&create("")).unwrap(), None);
        assert_eq!(agents_of(&create(r#","agents":[]"#)).unwrap(), Some(vec![]));
        let agent = owner.public_key();
        assert_eq!(
            agents_of(&create(&format!(r#","agents":["{}"]"#, agent.to_hex()))).unwrap(),
            Some(vec![agent])
        );
        assert!(
            agents_of(&create(r#","agents":null"#)).is_err(),
            "null never means enroll every agent"
        );
    }
}
