//! Shared wire contracts for Paseo delegated channel/workspace actions and
//! pending sharing choices.
//!
//! Covers three event payloads shared between `buzz-cli` (builders) and
//! `buzz-relay` (ingest parsers):
//! - [`crate::kind::KIND_PASEO_WORKSPACE_APPROVAL`] (kind 40719):
//!   [`WorkspaceApprovalPayload`]
//! - [`crate::kind::KIND_PASEO_DELEGATED_CHANNEL_ACTION`] (kind 40720):
//!   [`DelegatedChannelActionRequest`] / [`DelegatedChannelAction`]
//! - [`crate::kind::KIND_AGENT_SHARING_CHOICE`] (kind 30183):
//!   [`AgentSharingChoicePayload`]

use std::fmt;

use nostr::{Event, EventId, PublicKey};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Tag naming the delegating owner on every gateway-signed record created by a
/// delegated workspace/channel action.
pub const DELEGATED_OWNER_TAG: &str = "buzz-owner";

/// A field that, when present in JSON, must be a list: explicit `null` fails
/// deserialization so callers cannot accidentally confuse `null` with "absent
/// (enroll every eligible agent)".
fn deserialize_present_list<'de, D>(deserializer: D) -> Result<Option<Vec<PublicKey>>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::deserialize(deserializer).map(Some)
}

/// Wire payload for [`crate::kind::KIND_PASEO_WORKSPACE_APPROVAL`] (kind 40719).
///
/// Sent by an owner's direct signing key to approve a hosted workspace request
/// atomically without publishing its private roster in a public project event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceApprovalPayload {
    /// Owner-signed kind 30621 Paseo workspace project event.
    pub project: Event,
    /// Hosted gateway public key authorized for this workspace.
    pub gateway: PublicKey,
    /// Optional teammate public key added to the workspace channel.
    pub teammate: Option<PublicKey>,
    /// Optional owner-signed kind 9007 private channel creation event.
    pub channel_create: Option<Event>,
    /// Optional explicit agent enrollment list. Absent enrolls every eligible
    /// agent; explicit `null` is rejected as malformed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_list"
    )]
    pub agents: Option<Vec<PublicKey>>,
}

/// Wire payload for [`crate::kind::KIND_PASEO_DELEGATED_CHANNEL_ACTION`] (kind 40720).
///
/// Sent by a delegated hosted gateway acting on behalf of `owner` under the
/// owner's live gateway grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedChannelActionRequest {
    /// Owner public key on whose behalf the gateway is acting.
    pub owner: PublicKey,
    /// Requested delegated operation.
    pub action: DelegatedChannelAction,
}

impl DelegatedChannelActionRequest {
    /// Build a delegated channel-and-workspace create request.
    pub fn create(owner: PublicKey, create: DelegatedChannelCreate) -> Self {
        Self {
            owner,
            action: DelegatedChannelAction::Create(create),
        }
    }

    /// Build a delegated single-member channel membership change request.
    pub fn member(owner: PublicKey, member: DelegatedMemberActionPayload) -> Self {
        Self {
            owner,
            action: DelegatedChannelAction::Member(member),
        }
    }
}

/// Wrapped enum of delegated channel actions carried inside
/// [`DelegatedChannelActionRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum DelegatedChannelAction {
    /// Create a private channel and its workspace for the owner.
    Create(DelegatedChannelCreate),
    /// Modify one person's membership or role in a channel.
    Member(DelegatedMemberActionPayload),
}

/// Concrete payload for [`DelegatedChannelAction::Create`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedChannelCreate {
    /// Gateway-signed kind 30621 workspace project event.
    pub project: Box<Event>,
    /// Gateway-signed kind 9007 private channel creation event.
    pub channel_create: Box<Event>,
    /// Optional explicit agent enrollment list. Absent enrolls every eligible
    /// agent; explicit `null` is rejected as malformed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_list"
    )]
    pub agents: Option<Vec<PublicKey>>,
}

/// Concrete payload for [`DelegatedChannelAction::Member`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedMemberActionPayload {
    /// Target channel UUID.
    pub channel: Uuid,
    /// Target member public key.
    pub pubkey: PublicKey,
    /// Membership mutation to perform.
    pub change: DelegatedMemberChangeKind,
}

/// Membership change verb for [`DelegatedMemberActionPayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegatedMemberChangeKind {
    /// Add the member to the channel.
    Add,
    /// Remove the member from the channel.
    Remove,
    /// Promote the member to admin.
    Promote,
    /// Demote the member from admin.
    Demote,
}

impl DelegatedMemberChangeKind {
    /// Canonical lowercase wire string for this membership change.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Promote => "promote",
            Self::Demote => "demote",
        }
    }
}

/// Wire schema version for [`AgentSharingChoicePayload`].
pub const SHARING_CHOICE_VERSION: u32 = 1;

/// Desired sharing restriction recorded in a kind 30183 pending choice.
///
/// A gateway has no sharing authority and may only restrict access, so
/// [`SharingChoiceValue::Private`] is the only valid wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharingChoiceValue {
    /// Keep the agent private in the channel.
    Private,
}

/// The kind 30180 grant head that a kind 30183 pending choice was evaluated against.
///
/// Encodes on the wire as `"none"` when no grant head existed, or as a
/// 64-character lowercase hex Nostr event ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharingChoiceAgainst {
    /// No grant head existed when the choice was recorded.
    None,
    /// The specific grant head event ID observed when recording the choice.
    Head(EventId),
}

impl SharingChoiceAgainst {
    /// Wire sentinel when no prior grant head existed.
    pub const NONE_STR: &'static str = "none";

    /// Construct from an optional observed grant head [`EventId`].
    pub fn from_head(head: Option<EventId>) -> Self {
        match head {
            Some(id) => Self::Head(id),
            None => Self::None,
        }
    }
}

impl fmt::Display for SharingChoiceAgainst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str(Self::NONE_STR),
            Self::Head(id) => f.write_str(&id.to_hex()),
        }
    }
}

impl Serialize for SharingChoiceAgainst {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::None => serializer.serialize_str(Self::NONE_STR),
            Self::Head(id) => serializer.serialize_str(&id.to_hex()),
        }
    }
}

impl<'de> Deserialize<'de> for SharingChoiceAgainst {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if raw == Self::NONE_STR {
            return Ok(Self::None);
        }
        if raw.len() == 64 {
            if let Ok(id) = EventId::from_hex(&raw) {
                return Ok(Self::Head(id));
            }
        }
        Err(de::Error::custom(
            "against must be a 64-character hex grant event id or none",
        ))
    }
}

/// Wire payload for [`crate::kind::KIND_AGENT_SHARING_CHOICE`] (kind 30183).
///
/// Written by a hosted Paseo gateway to record that an agent it placed should
/// stay private until the owner's personal host applies the matching grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSharingChoicePayload {
    /// Wire schema version (currently [`SHARING_CHOICE_VERSION`]).
    pub version: u32,
    /// Agent public key being restricted.
    pub agent: PublicKey,
    /// Channel UUID where the restriction applies.
    pub channel: Uuid,
    /// Human owner public key.
    pub owner: PublicKey,
    /// Restriction choice (`"private"` only).
    pub choice: SharingChoiceValue,
    /// Grant head event ID observed when creating the choice, or `"none"`.
    pub against: SharingChoiceAgainst,
}

impl AgentSharingChoicePayload {
    /// Build a version 1 private pending sharing choice.
    pub fn private(
        agent: PublicKey,
        channel: Uuid,
        owner: PublicKey,
        against: SharingChoiceAgainst,
    ) -> Self {
        Self {
            version: SHARING_CHOICE_VERSION,
            agent,
            channel,
            owner,
            choice: SharingChoiceValue::Private,
            against,
        }
    }

    /// Canonical `d` tag coordinate (`"{agent}:{channel}"`) for this choice.
    pub fn coordinate(&self) -> String {
        format!("{}:{}", self.agent.to_hex(), self.channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind};
    use serde_json::json;

    fn signed_event(keys: &Keys, kind: u16) -> Event {
        EventBuilder::new(Kind::Custom(kind), "")
            .sign_with_keys(keys)
            .expect("sign")
    }

    #[test]
    fn workspace_approval_round_trips_and_rejects_null_agents() {
        let owner = Keys::generate();
        let gateway = Keys::generate().public_key();
        let teammate = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let project = signed_event(&owner, 30621);
        let channel_create = signed_event(&owner, 9007);

        let without_agents = WorkspaceApprovalPayload {
            project: project.clone(),
            gateway,
            teammate: None,
            channel_create: None,
            agents: None,
        };
        let value = serde_json::to_value(&without_agents).expect("serialize");
        assert!(
            value.get("agents").is_none(),
            "absent agents must be omitted on wire"
        );
        assert!(
            value.as_object().unwrap().contains_key("teammate") && value["teammate"].is_null(),
            "teammate: None serializes as null"
        );
        assert_eq!(
            serde_json::from_value::<WorkspaceApprovalPayload>(value).expect("round-trip"),
            without_agents
        );

        let with_agents = WorkspaceApprovalPayload {
            project: project.clone(),
            gateway,
            teammate: Some(teammate),
            channel_create: Some(channel_create),
            agents: Some(vec![agent]),
        };
        let json_str = serde_json::to_string(&with_agents).expect("serialize");
        assert_eq!(
            serde_json::from_str::<WorkspaceApprovalPayload>(&json_str).expect("round-trip"),
            with_agents
        );

        let null_agents = json!({
            "project": project,
            "gateway": gateway,
            "teammate": null,
            "channel_create": null,
            "agents": null,
        });
        assert!(
            serde_json::from_value::<WorkspaceApprovalPayload>(null_agents).is_err(),
            "explicit agents: null must fail"
        );
    }

    #[test]
    fn delegated_channel_action_create_and_member_round_trip() {
        let owner = Keys::generate().public_key();
        let gateway = Keys::generate();
        let person = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let project = signed_event(&gateway, 30621);
        let channel_create = signed_event(&gateway, 9007);

        let create_req = DelegatedChannelActionRequest::create(
            owner,
            DelegatedChannelCreate {
                project: Box::new(project.clone()),
                channel_create: Box::new(channel_create.clone()),
                agents: None,
            },
        );
        let create_val = serde_json::to_value(&create_req).expect("serialize create");
        assert_eq!(create_val["owner"], json!(owner));
        assert!(create_val["action"]["create"].get("agents").is_none());
        assert_eq!(
            serde_json::from_value::<DelegatedChannelActionRequest>(create_val)
                .expect("round-trip create"),
            create_req
        );

        let null_agents = json!({
            "owner": owner,
            "action": {
                "create": {
                    "project": project,
                    "channel_create": channel_create,
                    "agents": null,
                }
            }
        });
        assert!(serde_json::from_value::<DelegatedChannelActionRequest>(null_agents).is_err());

        for (change, wire) in [
            (DelegatedMemberChangeKind::Add, "add"),
            (DelegatedMemberChangeKind::Remove, "remove"),
            (DelegatedMemberChangeKind::Promote, "promote"),
            (DelegatedMemberChangeKind::Demote, "demote"),
        ] {
            let req = DelegatedChannelActionRequest::member(
                owner,
                DelegatedMemberActionPayload {
                    channel,
                    pubkey: person,
                    change,
                },
            );
            let val = serde_json::to_value(&req).expect("serialize member");
            assert_eq!(
                val,
                json!({
                    "owner": owner,
                    "action": {
                        "member": {
                            "channel": channel,
                            "pubkey": person,
                            "change": wire,
                        }
                    }
                })
            );
            assert_eq!(
                serde_json::from_value::<DelegatedChannelActionRequest>(val)
                    .expect("round-trip member"),
                req
            );
        }
    }

    #[test]
    fn agent_sharing_choice_round_trips_and_rejects_invalid_values() {
        let agent = Keys::generate().public_key();
        let owner = Keys::generate().public_key();
        let channel = Uuid::new_v4();

        let payload =
            AgentSharingChoicePayload::private(agent, channel, owner, SharingChoiceAgainst::None);
        let val = serde_json::to_value(&payload).expect("serialize");
        assert_eq!(
            val,
            json!({
                "version": 1,
                "agent": agent,
                "channel": channel,
                "owner": owner,
                "choice": "private",
                "against": "none",
            })
        );
        assert_eq!(
            serde_json::from_value::<AgentSharingChoicePayload>(val).expect("round-trip none"),
            payload
        );

        let head_event = signed_event(&Keys::generate(), 30180);
        let against_head = AgentSharingChoicePayload::private(
            agent,
            channel,
            owner,
            SharingChoiceAgainst::Head(head_event.id),
        );
        let val = serde_json::to_value(&against_head).expect("serialize head");
        assert_eq!(val["against"], json!(head_event.id.to_hex()));
        assert_eq!(
            serde_json::from_value::<AgentSharingChoicePayload>(val).expect("round-trip head"),
            against_head
        );

        let shared_choice = json!({
            "version": 1,
            "agent": agent,
            "channel": channel,
            "owner": owner,
            "choice": "shared",
            "against": "none",
        });
        assert!(
            serde_json::from_value::<AgentSharingChoicePayload>(shared_choice).is_err(),
            "non-private choice must fail"
        );

        let bad_against = json!({
            "version": 1,
            "agent": agent,
            "channel": channel,
            "owner": owner,
            "choice": "private",
            "against": "not-an-event-id",
        });
        assert!(
            serde_json::from_value::<AgentSharingChoicePayload>(bad_against).is_err(),
            "malformed against must fail"
        );
    }
}
