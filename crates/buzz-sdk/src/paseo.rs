//! Typed event builders for Paseo delegated channel/workspace actions and
//! pending sharing choices.
//!
//! Re-exports the canonical wire types from [`buzz_core::paseo`] and pairs them
//! with validated [`nostr::EventBuilder`] constructors so clients never assemble
//! raw JSON content strings or tag arrays by hand.

use buzz_core::kind::{
    KIND_AGENT_SHARING_CHOICE, KIND_PASEO_DELEGATED_CHANNEL_ACTION, KIND_PASEO_WORKSPACE_APPROVAL,
};
pub use buzz_core::paseo::{
    AgentSharingChoicePayload, DelegatedChannelAction, DelegatedChannelActionRequest,
    DelegatedChannelCreate, DelegatedMemberActionPayload, DelegatedMemberChangeKind,
    SharingChoiceAgainst, SharingChoiceValue, WorkspaceApprovalPayload, DELEGATED_OWNER_TAG,
    SHARING_CHOICE_VERSION,
};
use nostr::{EventBuilder, Kind, Tag};
use uuid::Uuid;

use crate::SdkError;

/// Build a kind 40719 ([`KIND_PASEO_WORKSPACE_APPROVAL`]) workspace approval event.
pub fn build_workspace_approval(
    payload: &WorkspaceApprovalPayload,
) -> Result<EventBuilder, SdkError> {
    let content =
        serde_json::to_string(payload).map_err(|e| SdkError::InvalidInput(e.to_string()))?;
    Ok(EventBuilder::new(
        Kind::Custom(KIND_PASEO_WORKSPACE_APPROVAL as u16),
        content,
    ))
}

/// Build a kind 40720 ([`KIND_PASEO_DELEGATED_CHANNEL_ACTION`]) event.
///
/// - For [`DelegatedChannelAction::Create`], no outer tags are attached (the
///   signed child records live inside the JSON content).
/// - For [`DelegatedChannelAction::Member`], attaches the required `h` channel
///   tag and a fresh UUIDv4 `nonce` tag so repeated identical changes within
///   one second remain distinct events.
pub fn build_delegated_channel_action(
    request: &DelegatedChannelActionRequest,
) -> Result<EventBuilder, SdkError> {
    build_delegated_channel_action_with_nonce(request, Uuid::new_v4())
}

/// Like [`build_delegated_channel_action`], with an explicit `nonce` for
/// deterministic testing of [`DelegatedChannelAction::Member`] events.
pub fn build_delegated_channel_action_with_nonce(
    request: &DelegatedChannelActionRequest,
    nonce: Uuid,
) -> Result<EventBuilder, SdkError> {
    let content =
        serde_json::to_string(request).map_err(|e| SdkError::InvalidInput(e.to_string()))?;
    let builder = EventBuilder::new(
        Kind::Custom(KIND_PASEO_DELEGATED_CHANNEL_ACTION as u16),
        content,
    );
    match &request.action {
        DelegatedChannelAction::Create(_) => Ok(builder),
        DelegatedChannelAction::Member(member) => {
            let h_tag = Tag::parse(["h", &member.channel.to_string()])
                .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
            let nonce_tag = Tag::parse(["nonce", &nonce.to_string()])
                .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
            Ok(builder.tags([h_tag, nonce_tag]))
        }
    }
}

/// Build a kind 30183 ([`KIND_AGENT_SHARING_CHOICE`]) pending sharing choice event.
///
/// Attaches the required `d`, `h`, and `p` scope tags matching the payload.
pub fn build_sharing_choice(payload: &AgentSharingChoicePayload) -> Result<EventBuilder, SdkError> {
    let content =
        serde_json::to_string(payload).map_err(|e| SdkError::InvalidInput(e.to_string()))?;
    let tags = [
        ["d".to_owned(), payload.coordinate()],
        ["h".to_owned(), payload.channel.to_string()],
        ["p".to_owned(), payload.owner.to_hex()],
    ]
    .into_iter()
    .map(Tag::parse)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| SdkError::InvalidTag(e.to_string()))?;
    Ok(EventBuilder::new(Kind::Custom(KIND_AGENT_SHARING_CHOICE as u16), content).tags(tags))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    #[test]
    fn builders_emit_expected_kinds_tags_and_round_trippable_payloads() {
        let owner = Keys::generate();
        let gateway = Keys::generate();
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();

        // 1. Workspace approval (kind 40719)
        let project = EventBuilder::new(Kind::Custom(30621), "")
            .sign_with_keys(&owner)
            .unwrap();
        let approval_payload = WorkspaceApprovalPayload {
            project,
            gateway: gateway.public_key(),
            teammate: None,
            channel_create: None,
            agents: Some(vec![agent]),
        };
        let approval_event = build_workspace_approval(&approval_payload)
            .unwrap()
            .sign_with_keys(&owner)
            .unwrap();
        assert_eq!(
            approval_event.kind.as_u16() as u32,
            KIND_PASEO_WORKSPACE_APPROVAL
        );
        assert_eq!(
            serde_json::from_str::<WorkspaceApprovalPayload>(&approval_event.content).unwrap(),
            approval_payload
        );

        // 2. Delegated member change (kind 40720)
        let nonce = Uuid::new_v4();
        let member_req = DelegatedChannelActionRequest::member(
            owner.public_key(),
            DelegatedMemberActionPayload {
                channel,
                pubkey: agent,
                change: DelegatedMemberChangeKind::Add,
            },
        );
        let member_event = build_delegated_channel_action_with_nonce(&member_req, nonce)
            .unwrap()
            .sign_with_keys(&gateway)
            .unwrap();
        assert_eq!(
            member_event.kind.as_u16() as u32,
            KIND_PASEO_DELEGATED_CHANNEL_ACTION
        );
        assert_eq!(member_event.tags.len(), 2);
        assert!(member_event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["h", &channel.to_string()]));
        assert!(member_event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["nonce", &nonce.to_string()]));
        assert_eq!(
            serde_json::from_str::<DelegatedChannelActionRequest>(&member_event.content).unwrap(),
            member_req
        );

        // 3. Pending sharing choice (kind 30183)
        let choice_payload = AgentSharingChoicePayload::private(
            agent,
            channel,
            owner.public_key(),
            SharingChoiceAgainst::None,
        );
        let choice_event = build_sharing_choice(&choice_payload)
            .unwrap()
            .sign_with_keys(&gateway)
            .unwrap();
        assert_eq!(choice_event.kind.as_u16() as u32, KIND_AGENT_SHARING_CHOICE);
        assert_eq!(
            choice_event.tags.identifier(),
            Some(choice_payload.coordinate().as_str())
        );
        assert!(choice_event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["h", &channel.to_string()]));
        assert!(choice_event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["p", &owner.public_key().to_hex()]));
        assert_eq!(
            serde_json::from_str::<AgentSharingChoicePayload>(&choice_event.content).unwrap(),
            choice_payload
        );
    }
}
