//! Signed control commands. Bodies never enter the general event index.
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

impl DispatchRequest {
    /// Immutable coordinates. Withdrawals are terminal and independent.
    pub fn coordinate(&self) -> String {
        use DispatchAction::*;
        let verb = match self.action {
            Reserve { .. } => "approve",
            RevokeDispatch => "stop",
            RevokeRead => "hide",
            Take => "take",
            _ => return format!("check:{}", self.nonce),
        };
        format!("{verb}:{}", self.handoff_id)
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
    #[test]
    fn approval_commits_to_destination_and_read_bit() {
        let key = nostr::Keys::generate();
        let mut request = DispatchRequest {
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
