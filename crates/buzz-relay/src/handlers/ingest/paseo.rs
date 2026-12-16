//! The owner approves a hosted request without putting its private roster in a public project event.
//!
//! [`delegated`] lets a gateway do part of that alone under a permission on
//! its owner's grant: create a private channel and its workspace, or change
//! one person's channel membership.

use buzz_db::channel::{
    ChannelType, ChannelVisibility, HostedSigner, HostedWorkspaceApproval, NewChannel,
};
use nostr::{Event, PublicKey, Timestamp};
use serde::Deserialize;

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    project: Event,
    gateway: PublicKey,
    teammate: Option<PublicKey>,
    channel_create: Option<Event>,
    /// The owner's agents to enroll, as the owner approved them. Absent
    /// enrolls every eligible agent, as older owner clients expect; `null`
    /// is malformed.
    #[serde(default, deserialize_with = "delegated::present_list")]
    agents: Option<Vec<PublicKey>>,
}

fn invalid(reason: &str) -> IngestError {
    IngestError::Rejected(format!("invalid: {reason}"))
}

fn singleton<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    let mut values = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().is_some_and(|key| key == name));
    let value = values.next()?.as_slice();
    match value {
        [_, value] if values.next().is_none() => Some(value),
        _ => None,
    }
}

#[path = "paseo_delegated.rs"]
pub(super) mod delegated;

fn validate_owner_event(event: &Event, owner: PublicKey, kind: u32) -> Result<(), IngestError> {
    validate_signed_record(event, owner, kind)
}

/// A record embedded in a hosted request: `signer`'s own, of `kind`, not
/// future-dated, carrying no NIP-OA attestation, with a valid signature.
fn validate_signed_record(event: &Event, signer: PublicKey, kind: u32) -> Result<(), IngestError> {
    if event.pubkey != signer
        || event_kind_u32(event) != kind
        || event.created_at.as_secs() > Timestamp::now().as_secs().saturating_add(60)
        || event
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().is_some_and(|name| name == "auth"))
    {
        return Err(invalid(
            "hosted records must be signed directly by the requesting owner or gateway",
        ));
    }
    verify_event(event).map_err(|error| invalid(&error.to_string()))
}

pub(super) async fn approve(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    command: &Event,
) -> Result<(), IngestError> {
    let owner = command.pubkey;
    let content = command.content.clone();
    let approval = tokio::task::spawn_blocking(move || {
        let approval: Approval = serde_json::from_str(&content)
            .map_err(|_| invalid("malformed hosted workspace approval"))?;
        delegated::bounded_selection(approval.agents.as_deref())?;
        validate_owner_event(&approval.project, owner, KIND_PROJECT)?;
        if let Some(event) = &approval.channel_create {
            validate_owner_event(event, owner, KIND_NIP29_CREATE_GROUP)?;
        }
        Ok::<_, IngestError>(approval)
    })
    .await
    .map_err(|_| IngestError::Internal("error: hosted approval verification failed".into()))??;
    let Approval {
        project,
        gateway,
        teammate,
        channel_create,
        agents,
    } = approval;
    if owner == gateway
        || teammate.is_some_and(|person| person == owner || person == gateway)
        || command
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().is_some_and(|name| name == "auth"))
    {
        return Err(invalid(
            "approval requires a direct owner and a separate gateway and optional teammate",
        ));
    }
    let (slug, channel) = workspace_project(&project, &[])?;

    let members: Vec<_> = teammate
        .into_iter()
        .chain([gateway])
        .map(|key| key.to_bytes().to_vec())
        .collect();
    let policies = state
        .db
        .get_agent_channel_policies(tenant.community(), &members)
        .await
        .map_err(map_db_error)?;
    if policies
        .values()
        .any(|(_, agent_owner)| agent_owner.is_some())
    {
        return Err(invalid(
            "approval requires a person and a separate hosted gateway",
        ));
    }
    let owner_bytes = owner.to_bytes();
    let new_channel = if let Some(event) = &channel_create {
        let (name, description) = private_channel(event, channel, &[])?;
        let declared_members = crate::handlers::side_effects::initial_members(event)
            .map_err(|error| invalid(&error.to_string()))?;
        if declared_members.len() != members.len()
            || members
                .iter()
                .any(|member| !declared_members.contains(member))
        {
            return Err(invalid("invalid initial private channel settings"));
        }
        crate::handlers::side_effects::validate_admin_event(
            tenant,
            KIND_NIP29_CREATE_GROUP,
            event,
            state,
        )
        .await
        .map_err(|error| invalid(&error.to_string()))?;
        Some((
            event,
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
        ))
    } else {
        if let Some((policy, owner)) = policies.get(gateway.to_bytes().as_slice()) {
            crate::handlers::channel_authz::decide_channel_add_policy(
                policy,
                owner.as_deref(),
                &owner_bytes,
            )
            .map_err(|error| invalid(&error.to_string()))?;
        }
        None
    };
    let written = state
        .db
        .approve_hosted_workspace(
            tenant.community(),
            HostedWorkspaceApproval {
                project: &project,
                signer: HostedSigner::Owner,
                slug,
                channel,
                gateway,
                teammate,
                new_channel,
                agents: agents.as_deref(),
            },
        )
        .await
        .map_err(map_db_error)?;
    publish_workspace(tenant, state, owner, gateway, teammate, channel, written).await
}

/// The slug and channel of an unlisted Paseo workspace project that carries
/// only the workspace tags and `extra` tag names.
fn workspace_project<'a>(
    project: &'a Event,
    extra: &[&str],
) -> Result<(&'a str, Uuid), IngestError> {
    validate_project_envelope(project).map_err(|error| invalid(&error.to_string()))?;
    let slug = project
        .tags
        .identifier()
        .ok_or_else(|| invalid("missing workspace slug"))?;
    if slug.is_empty()
        || slug.len() > 64
        || !slug.as_bytes()[0].is_ascii_alphanumeric()
        || !slug.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
        || singleton(project, "buzz-paseo") != Some("workspace")
        || singleton(project, "buzz-visibility") != Some("unlisted")
        || !project.content.is_empty()
        || project.tags.iter().any(|tag| {
            let name = tag
                .as_slice()
                .first()
                .map(String::as_str)
                .unwrap_or_default();
            !matches!(
                name,
                "d" | "buzz-paseo" | "buzz-channel" | "buzz-visibility" | "name" | "buzz-source"
            ) && !extra.contains(&name)
        })
    {
        return Err(invalid("expected an unlisted Paseo workspace project"));
    }
    let channel = singleton(project, "buzz-channel")
        .and_then(|id| id.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| invalid("invalid workspace channel ID"))?;
    Ok((slug, channel))
}

/// The name and description of a create event for a new private stream
/// channel `channel` that carries only channel tags and `extra` tag names.
fn private_channel<'a>(
    event: &'a Event,
    channel: Uuid,
    extra: &[&str],
) -> Result<(&'a str, Option<&'a str>), IngestError> {
    let name = singleton(event, "name")
        .filter(|name| buzz_core::channel::channel_name_error(name).is_none())
        .ok_or_else(|| invalid("invalid private channel name"))?;
    if singleton(event, "visibility") != Some("private")
        || singleton(event, "channel_type") != Some("stream")
        || singleton(event, "h").and_then(|id| id.parse::<Uuid>().ok()) != Some(channel)
        || !event.content.is_empty()
        || event.tags.iter().any(|tag| {
            let name = tag
                .as_slice()
                .first()
                .map(String::as_str)
                .unwrap_or_default();
            !matches!(
                name,
                "h" | "name" | "visibility" | "channel_type" | "about" | "p"
            ) && !extra.contains(&name)
        })
    {
        return Err(invalid("invalid initial private channel settings"));
    }
    Ok((name, singleton(event, "about")))
}

/// Make a committed workspace visible: membership caches, the stored
/// records, and the channel's discovery events. Replays repeat this, so a
/// failure here asks the client to retry instead of orphaning anything.
async fn publish_workspace(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    owner: PublicKey,
    gateway: PublicKey,
    teammate: Option<PublicKey>,
    channel: Uuid,
    written: buzz_db::channel::HostedWorkspaceCommit,
) -> Result<(), IngestError> {
    for key in [owner, gateway].into_iter().chain(teammate) {
        state.invalidate_membership(tenant, channel, &key.to_bytes());
    }
    for key in written.agents {
        state.invalidate_membership(tenant, channel, &key);
    }
    for stored in [written.channel, written.project].into_iter().flatten() {
        dispatch_persistent_event(
            tenant,
            state,
            &stored,
            event_kind_u32(&stored.event),
            &stored.event.pubkey.to_hex(),
            None,
        )
        .await;
    }
    crate::handlers::side_effects::emit_group_discovery_events(tenant, state, channel)
        .await
        .map_err(|error| {
            warn!(%channel, %error, "hosted workspace discovery emission failed");
            IngestError::Internal("error: hosted workspace discovery incomplete; retry".into())
        })?;
    Ok(())
}

fn map_db_error(error: buzz_db::DbError) -> IngestError {
    match error {
        buzz_db::DbError::AccessDenied(reason) => {
            IngestError::Rejected(format!("restricted: {reason}"))
        }
        buzz_db::DbError::ChannelNameTaken(_) => invalid(&error.to_string()),
        _ => IngestError::Internal(format!(
            "error: hosted workspace write failed: {}",
            error.kind()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents_of(extra: &str) -> Result<Option<Vec<PublicKey>>, serde_json::Error> {
        let owner = nostr::Keys::generate();
        let project = nostr::EventBuilder::new(nostr::Kind::Custom(30621), "")
            .sign_with_keys(&owner)
            .unwrap();
        let content = format!(
            r#"{{"project":{},"gateway":"{}","teammate":null,"channel_create":null{extra}}}"#,
            serde_json::to_string(&project).unwrap(),
            nostr::Keys::generate().public_key().to_hex(),
        );
        serde_json::from_str::<Approval>(&content).map(|approval| approval.agents)
    }

    #[test]
    fn an_approval_agent_list_is_absent_empty_or_a_bounded_list_never_null() {
        assert_eq!(
            agents_of("").unwrap(),
            None,
            "older owner clients send no list"
        );
        assert_eq!(agents_of(r#","agents":[]"#).unwrap(), Some(vec![]));
        assert!(
            agents_of(r#","agents":null"#).is_err(),
            "null never means every agent"
        );
        let many: Vec<PublicKey> = (0..=buzz_db::channel::MAX_SELECTED_AGENTS)
            .map(|_| nostr::Keys::generate().public_key())
            .collect();
        assert!(delegated::bounded_selection(Some(&many)).is_err());
        assert!(delegated::bounded_selection(Some(&many[1..])).is_ok());
        assert!(delegated::bounded_selection(None).is_ok());
    }
}
