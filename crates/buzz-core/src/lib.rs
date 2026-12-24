#![deny(unsafe_code)]
#![warn(missing_docs)]
//! `buzz-core` — zero-I/O foundation types for the Buzz relay.
//!
//! Provides [`StoredEvent`], filter matching, kind constants, and event
//! verification. All other Buzz crates depend on this one.

/// NIP-AM: Agent Turn Metric — payload type and encrypt/decrypt helpers.
pub mod agent_turn_metric;
/// Channel and membership enums shared across crates.
pub mod channel;
/// Typed NIP-33 `d` tag coordinates: one parser and renderer per shape.
pub mod coordinate;
/// Private event-based dispatch permissions.
pub mod dispatch;
/// Personal NIP-AE memory dreaming scheduled workflow YAML builder.
pub mod dream_workflow;
/// NIP-AE Agent Engrams — slug grammar, conversation key, d-tag derivation,
/// body parse/serialize, envelope build/validate, head selection.
pub mod engram;
/// Relay-side error types.
pub mod error;
/// Relay-side event wrapper with verification tracking.
pub mod event;
/// NIP-01 subscription filter matching.
pub mod filter;
/// Git permission types — ref patterns, protection rules, policy evaluation.
pub mod git_perms;
/// NIP-IG integration event tags (`ext-*`) shared by publishers and consumers.
pub mod integration;
/// Shared invite-link contract constants.
pub mod invite;
/// Buzz kind number registry — custom event type constants.
pub mod kind;
/// Network utilities — SSRF-safe IP classification.
pub mod network;
/// NIP-10 thread-marker parsing — shared `root`/`reply` marker resolver.
pub mod nip10;
/// NIP-11 relay information document and capability descriptors.
pub mod nip11;
/// Agent observer frame helpers.
pub mod observer;
/// NIP-AB device pairing — crypto primitives, message types, and errors.
pub mod pairing;
/// Shared Paseo delegated channel/workspace actions and pending sharing choices.
pub mod paseo;
/// Scheduled workflow YAML builder binding NIP-SM playbooks to per-user prefs.
pub mod playbook_workflow;
/// Presence status types shared across crates.
pub mod presence;
/// NIP-PMA owner-encrypted private managed-agent wire codec.
pub mod private_managed_agent;
/// Fail-closed proactivity policy and offer ledger (`mem/proactivity`).
pub mod proactivity;
/// Canonical relay runtime identities.
pub mod relay;
/// Typed NIP-01 relay refusal reasons shared by relay producers and clients.
pub mod relay_refusal;
/// NIP-SM Shared Agent Memory — slug grammar, ACL scope validation, explicitness
/// precedence, cascading withdrawal, and repeat-correction primitives.
pub mod shared_memory;
/// NIP-SM Shared Memory Learner & Consolidation engine — trust-scope isolation,
/// chatter filtering, distillation, cascading withdrawal reconciliation,
/// repeat-correction rewrite/relocation, nightly consolidation, and scheduled
/// workflow YAML builders.
pub mod shared_memory_learner;
pub mod tag;
/// Owner-published, channel-scoped coarse team status contract.
pub mod team_status;
/// Tenant identity — the server-resolved community key carried on scoped paths.
pub mod tenant;
/// NIP-CW thread-mode normalized newest-first window contract.
pub mod thread_window;
/// Schnorr signature and event ID verification.
pub mod verification;
/// Typed HTTP `/events` write acknowledgement contract.
pub mod write_ack;

pub use error::VerificationError;
pub use event::StoredEvent;
pub use nostr::{Event, EventId, Filter, Keys, Kind, PublicKey};
pub use presence::PresenceStatus;
pub use relay_refusal::{
    AuthRequiredRefusal, OtherRelayRefusal, RateLimitReason, RateLimitedRefusal, RelayRefusal,
    RestrictedReason, RestrictedRefusal,
};
pub use tenant::{normalize_host, CommunityId, TenantContext};
pub use verification::verify_event;
pub use write_ack::{DuplicateAck, RelayWriteAck, WriteAckMessage, WriteAckResponse};

#[cfg(any(test, feature = "test-utils"))]
/// Test helper utilities for creating events and stored events.
pub mod test_helpers {
    use crate::StoredEvent;
    use chrono::Utc;
    use nostr::{EventBuilder, Keys, Kind};

    /// Create a signed test event with the given kind and random keys.
    pub fn make_event(kind: Kind) -> nostr::Event {
        let keys = Keys::generate();
        EventBuilder::new(kind, "test")
            .tags([])
            .sign_with_keys(&keys)
            .expect("sign")
    }

    /// Create a signed test event with the given keys and kind.
    pub fn make_event_with_keys(keys: &Keys, kind: Kind) -> nostr::Event {
        EventBuilder::new(kind, "test")
            .tags([])
            .sign_with_keys(keys)
            .expect("sign")
    }

    /// Create a [`StoredEvent`] wrapper around a test event.
    pub fn make_stored_event(kind: Kind, channel_id: Option<uuid::Uuid>) -> StoredEvent {
        StoredEvent::with_received_at(make_event(kind), Utc::now(), channel_id, true)
    }
}

/// NIP-AR channel artifact envelope and limits.
pub mod artifact;
/// NIP-AR sync filter parsing and limits.
pub mod artifact_sync;
