//! Owner-side delivery of private job events. The controller supplies the
//! active grant and durable storage. Only a committed observation earns a reply.

use nostr::{Event, Keys, PublicKey, Timestamp};

use super::{build_ack, open_message, Body, JobEventError, JobMessage, ScopeGrant, ScopeIds};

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
    let opened = OpenedDelivery::open(owner, event, now)?;
    let committed = opened
        .commit(issued, async |observation: &Observation| {
            persist(observation).await.map(|record| (record, ()))
        })
        .await?;
    let (ack, ()) = committed.acknowledge()?;
    Ok(ack)
}

/// An authenticated transmission awaiting the controller's grant and storage receipt.
/// Its scope can be used to look up the independently issued grant.
///
/// ```compile_fail
/// use buzz_sdk::job_events::owner::OpenedDelivery;
/// fn premature(delivery: OpenedDelivery<'_>) { delivery.acknowledge(); }
/// ```
pub struct OpenedDelivery<'a> {
    owner: &'a Keys,
    event: &'a Event,
    now: u64,
    grant: ScopeGrant,
    message: JobMessage,
}

impl<'a> OpenedDelivery<'a> {
    /// Authenticate and decrypt once, retaining the exact transmission for the reply.
    pub fn open(owner: &'a Keys, event: &'a Event, now: u64) -> Result<Self, JobEventError> {
        let (validated, message) = open_message(owner, event, now)?;
        Ok(Self {
            owner,
            event,
            now,
            grant: validated.grant,
            message,
        })
    }

    /// Scope to use when recovering the active grant from the owner's store.
    pub fn scope(&self) -> &ScopeIds {
        &self.message.scope
    }

    /// Producer sequence number, also used for diagnostics when storage fails.
    pub fn seq(&self) -> u64 {
        self.message.seq
    }

    /// Match the active grant before calling storage. As in [`receive`], return
    /// the durable row, accompanied by any storage metadata needed by the caller.
    pub async fn commit<T, E>(
        self,
        issued: &ScopeGrant,
        persist: impl AsyncFnOnce(&Observation) -> Result<(Observation, T), E>,
    ) -> Result<CommittedDelivery<'a, T>, ReceiveError<E>> {
        if &self.grant != issued {
            return Err(JobEventError::NotBound.into());
        }
        let observation = Observation {
            id: ObservationId {
                owner: issued.owner,
                producer: issued.producer,
                scope: self.message.scope.clone(),
                seq: self.message.seq,
            },
            body: self.message.body.clone(),
        };
        let (record, receipt) = persist(&observation).await.map_err(ReceiveError::Storage)?;
        if record != observation {
            return Err(ReceiveError::Conflict);
        }
        Ok(CommittedDelivery {
            delivery: self,
            receipt,
        })
    }
}

/// A matching, durable observation with its storage result.
pub struct CommittedDelivery<'a, T> {
    delivery: OpenedDelivery<'a>,
    receipt: T,
}

impl<T> CommittedDelivery<'_, T> {
    /// Sign a fresh acknowledgement for this transmission and return its storage result.
    pub fn acknowledge(self) -> Result<(Event, T), JobEventError> {
        let d = self.delivery;
        let ack = build_ack(
            d.owner,
            &d.grant,
            d.event,
            &d.message,
            Timestamp::from(d.now),
        )?;
        Ok((ack, self.receipt))
    }
}
