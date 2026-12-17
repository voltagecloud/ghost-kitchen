//! Owner-side delivery of private job events. The controller supplies the
//! active grant and durable storage. Only a committed observation earns a reply.

use nostr::{Event, Keys, PublicKey, Timestamp};

use super::{build_ack, open_message, Body, JobEventError, ScopeGrant, ScopeIds};

/// Stable storage key across retransmissions and grant renewals.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObservationId {
    /// Controller that owns this kitchen.
    pub owner: PublicKey,
    /// Producer authorized for this attempt.
    pub producer: PublicKey,
    /// Kitchen, run, session, attempt and project.
    pub scope: ScopeIds,
    /// Producer sequence number.
    pub seq: u64,
}

/// The immutable record an owner stores for one producer observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// Unique key for the record.
    pub id: ObservationId,
    /// Original telemetry, compared on every replay.
    pub body: Body,
}

/// Why the controller cannot acknowledge this transmission.
#[derive(Debug, thiserror::Error)]
pub enum ReceiveError<E> {
    /// Authentication, authorization, decoding or reply construction failed.
    #[error(transparent)]
    Event(#[from] JobEventError),
    /// The store could not confirm a durable record.
    #[error("could not persist job observation")]
    Storage(E),
    /// The committed record has a different identity or body.
    #[error("conflicting job observation")]
    Conflict,
}

/// Open a producer transmission at `now` (Unix seconds), persist its
/// observation and return a signed, encrypted acknowledgement for this event.
///
/// Supply the exact active grant from the controller's issuance records.
/// Never take it from the incoming event. On renewal, pass the newly issued
/// grant. Its expiry and signature do not change the observation's identity.
///
/// `persist` must atomically insert by [`ObservationId`] or read the existing
/// record without overwriting it. Return the committed record in either case,
/// and an error if the commit is uncertain. A lost reply or a failed signing
/// attempt is recoverable when the producer retries the same observation.
pub async fn receive<E>(
    owner: &Keys,
    issued: &ScopeGrant,
    event: &Event,
    now: u64,
    persist: impl AsyncFnOnce(&Observation) -> Result<Observation, E>,
) -> Result<Event, ReceiveError<E>> {
    let (validated, message) = open_message(owner, event, now)?;
    if &validated.grant != issued {
        return Err(JobEventError::NotBound.into());
    }
    let observation = Observation {
        id: ObservationId {
            owner: issued.owner,
            producer: issued.producer,
            scope: message.scope.clone(),
            seq: message.seq,
        },
        body: message.body.clone(),
    };
    let committed = persist(&observation).await.map_err(ReceiveError::Storage)?;
    if committed != observation {
        return Err(ReceiveError::Conflict);
    }
    Ok(build_ack(
        owner,
        issued,
        event,
        &message,
        Timestamp::from(now),
    )?)
}
