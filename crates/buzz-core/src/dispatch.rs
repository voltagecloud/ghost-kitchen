//! Signed control commands. Bodies never enter the general event index.
use crate::coordinate::{CheckCoordinate, DispatchCoordinate, DispatchVerb};
use crate::kind::KIND_DISPATCH_CONTROL;
use nostr::{EventBuilder, EventId, Kind, PublicKey, Tag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// One operator-enrolled controller and target.
pub struct DispatchScope {
    /// Relay community selected by the authenticated host.
    pub community: Uuid,
    /// Unique controller installation ID.
    pub destination: Uuid,
    /// Human signer of the intent and approval.
    pub owner_key: PublicKey,
    /// Dedicated controller gateway signer.
    pub gateway: PublicKey,
    /// Membership-gated channel.
    pub channel: Uuid,
    /// Controller owner name.
    pub owner: String,
    /// Registry target ID.
    pub target: String,
    /// Exact repository slug.
    pub repository: String,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
/// Owner mutations and gateway queries are disjoint.
pub enum DispatchAction {
    /// Explicit approval by the author of the persisted intent.
    Reserve {
        /// Start of the current signed delegation, in Unix seconds.
        grant_created: u64,
        /// Exact signed delegation head.
        grant_id: EventId,
        /// Explicit independent permission for this intent's result.
        result_read: bool,
    },
    /// Withdraw execution permanently for this intent.
    RevokeDispatch,
    /// Withdraw result access independently.
    RevokeRead,
    /// Check current membership and delegation.
    Channel,
    /// Discover a pending approval on this destination.
    Pending,
    /// Consume the original callback once.
    Take,
    /// Find a reservation without creating it.
    Original,
    /// Check admission or execution.
    Dispatch,
    /// Check result lookup.
    Lookup,
    /// Bind the decision to the run resolved by OrderUp for this intent.
    ReadRun(Uuid),
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
/// Payload bound to the authenticated POST.
pub struct DispatchRequest {
    /// Must exactly match an enrolled scope.
    pub scope: DispatchScope,
    /// Signed thread root.
    pub root: EventId,
    /// Original signed event ID.
    pub handoff_id: EventId,
    /// Fresh per decision.
    pub nonce: Uuid,
    /// Pinned relay receipt for follow-up decisions.
    pub delivery_id: Option<Uuid>,
    /// Only the authenticated owner can reserve or revoke.
    pub action: DispatchAction,
}

/// Existing relay message shapes. Reject mixed replies instead of choosing
/// whichever variant happens to deserialize first.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum DispatchResult {
    /// Nothing pending, or a committed withdrawal.
    Empty,
    /// Membership check.
    Channel {
        /// Whether the gateway can access the channel.
        allowed: bool,
    },
    /// A candidate for the single-use take.
    Pending {
        /// Signed intent.
        handoff_id: EventId,
        /// Signed thread root.
        root: EventId,
    },
    /// Time-limited evidence of a reservation or permission.
    Receipt {
        /// Durable reservation identity.
        delivery_id: Uuid,
        /// Unix seconds.
        expires: u64,
    },
}

impl DispatchRequest {
    /// Check the reply against the action before forwarding a relay decision.
    pub fn accepts(&self, result: &DispatchResult) -> bool {
        use DispatchAction::*;
        match self.action {
            RevokeDispatch | RevokeRead => matches!(result, DispatchResult::Empty),
            Pending => matches!(
                result,
                DispatchResult::Pending { .. } | DispatchResult::Empty
            ),
            Channel => matches!(result, DispatchResult::Channel { allowed: true }),
            Reserve { .. } | Take | Original | Dispatch | Lookup | ReadRun(_) => {
                matches!(result, DispatchResult::Receipt { delivery_id, .. }
                    if !delivery_id.is_nil() && self.delivery_id.is_none_or(|id| id == *delivery_id))
            }
        }
    }

    /// Immutable coordinates. Withdrawals are terminal and independent.
    pub fn coordinate(&self) -> String {
        use DispatchAction::*;
        let verb = match self.action {
            Reserve { .. } => DispatchVerb::Approve,
            RevokeDispatch => DispatchVerb::Stop,
            RevokeRead => DispatchVerb::Hide,
            Take => DispatchVerb::Take,
            _ => return CheckCoordinate::new(self.nonce).render(),
        };
        DispatchCoordinate::request(verb, &self.handoff_id).render()
    }

    /// Keep approval bytes deterministic for comparison with its stored ID.
    pub fn builder(&self) -> serde_json::Result<EventBuilder> {
        Ok(EventBuilder::new(
            Kind::Custom(KIND_DISPATCH_CONTROL as u16),
            serde_json::to_string(self)?,
        )
        .tag(Tag::identifier(self.coordinate())))
    }

    /// Recompute the exact signed event ID without retaining private content.
    pub fn commitment(&self, signer: PublicKey, at: nostr::Timestamp) -> Option<EventId> {
        self.builder().ok()?.custom_created_at(at).build(signer).id
    }
}

/// Distinct operation so legacy controllers cannot enqueue a trackerless fallback.
pub const LIFIC_TASK: &str = "order-up.enqueue.lific.v1";

/// Operation in a signed Order Up intent. Only string tags are valid.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum TaskOperation {
    /// Ordinary task without a tracker binding.
    Enqueue,
    /// Requires the signed Lific reference and enrolled destination.
    Lific,
}

impl TryFrom<String> for TaskOperation {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "order-up.enqueue.v1" => Ok(Self::Enqueue),
            LIFIC_TASK => Ok(Self::Lific),
            _ => Err("unknown Order Up task operation"),
        }
    }
}

/// Shared by relay admission and CLI thread evidence checks. Decoding alone
/// does not establish the signer, thread, or enrollment.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchTask {
    /// Signed operation version.
    pub operation: TaskOperation,
    /// Destination channel.
    pub channel: Uuid,
    /// Original thread.
    pub root: EventId,
    /// Controller owner.
    pub owner: String,
    /// Registry target.
    pub target: String,
    /// Repository slug.
    pub repository: String,
    /// Short task description.
    pub title: String,
    /// Work and optional signed tracker reference.
    pub instructions: String,
}

/// Canonical signed destination and snapshot. The relay never contacts this URL.
pub fn lific_reference(instructions: &str) -> Option<(&str, i64, i64, i64)> {
    let (header, work) = instructions.split_once('\n')?;
    let mut fields = header.strip_prefix("Lific issue: ")?.split(' ');
    let origin = fields.next()?;
    let url = url::Url::parse(origin).ok()?;
    if url.scheme() != "https"
        || url.origin().ascii_serialization() != origin
        || url.as_str() != format!("{origin}/")
        || work.trim().is_empty()
    {
        return None;
    }
    let mut number = || {
        let text = fields.next()?;
        let value: i64 = text.parse().ok()?;
        (value > 0 && value.to_string() == text).then_some(value)
    };
    let binding = (origin, number()?, number()?, number()?);
    fields.next().is_none().then_some(binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reservation() -> (nostr::Keys, DispatchRequest) {
        let key = nostr::Keys::generate();
        let request = DispatchRequest {
            scope: DispatchScope {
                community: Uuid::new_v4(),
                destination: Uuid::new_v4(),
                owner_key: key.public_key(),
                gateway: nostr::Keys::generate().public_key(),
                channel: Uuid::new_v4(),
                owner: "test".into(),
                target: "test".into(),
                repository: "example/test".into(),
            },
            root: EventId::from_byte_array([1; 32]),
            handoff_id: EventId::from_byte_array([2; 32]),
            nonce: Uuid::nil(),
            delivery_id: None,
            action: DispatchAction::Reserve {
                grant_created: 123,
                grant_id: EventId::from_byte_array([3; 32]),
                result_read: true,
            },
        };
        (key, request)
    }

    #[test]
    fn dispatch_results_preserve_legacy_shapes_and_reject_mixed_evidence() {
        use serde_json::json;
        let (_, mut request) = reservation();
        let id = Uuid::new_v4();
        let receipt = json!({"delivery_id":id, "expires":123});
        let pointer = json!({"handoff_id":request.handoff_id, "root":request.root});
        for wire in [
            json!(null),
            json!({"allowed":true}),
            receipt.clone(),
            pointer.clone(),
        ] {
            let result: DispatchResult = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(result).unwrap(), wire);
        }
        for bad in [
            json!({"allowed":true, "delivery_id":id, "expires":123}),
            json!({"delivery_id":id}),
            json!({"expires":123}),
            json!({"allowed":"true"}),
        ] {
            assert!(serde_json::from_value::<DispatchResult>(bad).is_err());
        }
        let receipt = serde_json::from_value(receipt).unwrap();
        request.action = DispatchAction::Pending;
        assert!(request.accepts(&DispatchResult::Empty));
        assert!(request.accepts(&serde_json::from_value(pointer).unwrap()));
        assert!(!request.accepts(&receipt));
        request.action = DispatchAction::Take;
        assert!(!request.accepts(&DispatchResult::Empty));
        assert!(request.accepts(&receipt));
        request.action = DispatchAction::Lookup;
        request.delivery_id = Some(Uuid::new_v4());
        assert!(!request.accepts(&receipt));
        request.delivery_id = Some(id);
        assert!(request.accepts(&receipt));
    }

    #[test]
    fn dispatch_builder_preserves_coordinate_wire_values() {
        use DispatchAction::*;

        let (key, mut request) = reservation();
        let handoff = "02".repeat(32);
        for (action, coordinate) in [
            (request.action, format!("approve:{handoff}")),
            (RevokeDispatch, format!("stop:{handoff}")),
            (RevokeRead, format!("hide:{handoff}")),
            (Take, format!("take:{handoff}")),
            (Channel, "check:00000000-0000-0000-0000-000000000000".into()),
        ] {
            request.action = action;
            let event = request.builder().unwrap().sign_with_keys(&key).unwrap();
            let expected = Tag::identifier(coordinate);
            assert!(event.tags.iter().any(|tag| tag == &expected));
        }
    }

    #[test]
    fn approval_commits_to_destination_and_read_bit() {
        let (key, mut request) = reservation();
        let event = request.builder().unwrap().sign_with_keys(&key).unwrap();
        let check = |r: &DispatchRequest| r.commitment(key.public_key(), event.created_at);
        assert_eq!(check(&request), Some(event.id));
        let dest = request.scope.destination;
        request.scope.destination = Uuid::new_v4();
        assert_ne!(check(&request), Some(event.id));
        request.scope.destination = dest;
        request.action = DispatchAction::Reserve {
            grant_created: 123,
            grant_id: EventId::from_byte_array([3; 32]),
            result_read: false,
        };
        assert_ne!(check(&request), Some(event.id));
    }
}
