//! Pure planning: one classified session plus its checkpoint evidence becomes
//! at most one action.
//!
//! The action vocabulary is deliberately closed. There is no variant that sets
//! `operatingMode: Running` or creates a Sandbox, and [`Action::Delete`] is
//! produced only for an expired tombstone, so the reconciler cannot resurrect
//! a session or discard a live one (property-tested below).

use buzz_backend_kubernetes::lifecycle::{
    EndedReason, Ignored, State, CHECKPOINT_MISSING, CHECKPOINT_SOURCE_INHERITED,
    CHECKPOINT_SOURCE_LISTED, CHECKPOINT_SOURCE_QUARANTINE, CHECKPOINT_SOURCE_RECEIPT,
    CHECKPOINT_UNCONFIGURED, MISSING_CHECKPOINT_HOLD_SECS,
};
use chrono::{DateTime, Duration, Utc};

use crate::evidence::CheckpointObject;

/// What is known about a session's checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    /// Receipt and S3 listing agree on this object.
    Verified(CheckpointObject),
    /// The session was launched without checkpoint-on-stop.
    Unconfigured,
    /// No receipt, or the receipt and S3 disagree.
    Missing,
    /// The final verified save failed, and the harness stored the final
    /// workspace without the secret scan under the session's quarantine
    /// prefix. S3 lists this newest archive there. It is durable, so a
    /// Completed session records it at once instead of holding a workspace
    /// that only lives on the Pod's node.
    Quarantined(CheckpointObject),
    /// No verified receipt (none observed, or a failed final save), but S3
    /// lists this newest object in the session's own prefix. Not attested
    /// by the harness and possibly an older turn checkpoint, so a Completed
    /// session still holds before recording it.
    Listed(CheckpointObject),
    /// Missing, but the session was recovered from this (still present) object,
    /// which the tombstone carries forward.
    Inherited(CheckpointObject),
    /// S3 could not be asked; decide on a later pass.
    Unavailable,
}

impl Evidence {
    /// Tombstone `checkpoint`, `checkpoint-source`, and `checkpoint-bytes`
    /// values; `None` while undecidable. Only a key has a source and size.
    fn annotation(&self) -> Option<(String, Option<&'static str>, Option<u64>)> {
        match self {
            Self::Verified(obj) => {
                Some((obj.key.clone(), Some(CHECKPOINT_SOURCE_RECEIPT), obj.bytes))
            }
            Self::Quarantined(obj) => Some((
                obj.key.clone(),
                Some(CHECKPOINT_SOURCE_QUARANTINE),
                obj.bytes,
            )),
            Self::Listed(obj) => Some((obj.key.clone(), Some(CHECKPOINT_SOURCE_LISTED), obj.bytes)),
            Self::Inherited(obj) => Some((
                obj.key.clone(),
                Some(CHECKPOINT_SOURCE_INHERITED),
                obj.bytes,
            )),
            Self::Unconfigured => Some((CHECKPOINT_UNCONFIGURED.into(), None, None)),
            Self::Missing => Some((CHECKPOINT_MISSING.into(), None, None)),
            Self::Unavailable => None,
        }
    }

    /// Whether this evidence confirms a durable checkpoint object in S3.
    pub fn has_confirmed_checkpoint(&self) -> bool {
        matches!(
            self,
            Self::Verified(_) | Self::Quarantined(_) | Self::Listed(_) | Self::Inherited(_)
        )
    }
}

/// The single action for one session on one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing to do.
    None,
    /// Leave it alone and say why (Event).
    Ignore(Ignored),
    /// Completed without a durable copy of its final workspace: hold until
    /// `until` (Event + metric).
    Hold { until: DateTime<Utc> },
    /// One CAS merge patch: Suspended + lifecycle annotations.
    Tombstone {
        reason: EndedReason,
        checkpoint: String,
        /// `checkpoint-source`, set only when `checkpoint` is a key.
        source: Option<&'static str>,
        /// Confirmed archive size in bytes from S3 `ListObjectsV2`, when known.
        checkpoint_bytes: Option<u64>,
    },
    /// Delete an Ended tombstone past retention (uid + resourceVersion
    /// preconditions).
    Delete,
}

fn tombstone(reason: EndedReason, evidence: &Evidence) -> Action {
    match evidence.annotation() {
        Some((checkpoint, source, checkpoint_bytes)) => Action::Tombstone {
            reason,
            checkpoint,
            source,
            checkpoint_bytes,
        },
        None => Action::None,
    }
}

/// Does planning `state` depend on checkpoint evidence? Only states that
/// tombstone do; everything else is decided without asking S3.
pub fn needs_evidence(state: &State) -> bool {
    matches!(
        state,
        State::Binding { abandoned: true }
            | State::BindingIncomplete { expired: true }
            | State::Ending { .. }
            | State::Completed { .. }
            | State::Failed { .. }
            | State::Replaced
            | State::Lost { confirmed: true }
    )
}

/// Plan one session. `hold_since` is the first apiserver time at which this
/// reaper saw the session Completed. The kubelet's `finishedAt` is not used:
/// the node clock writes it, and every timer uses the apiserver clock. The
/// caller keeps `hold_since` in memory, so a reaper restart starts the hold
/// again. That only delays the tombstone; it never shortens the hold.
pub fn plan(
    state: &State,
    evidence: &Evidence,
    now: DateTime<Utc>,
    hold_since: DateTime<Utc>,
) -> Action {
    match state {
        State::Ignored(why) => Action::Ignore(*why),
        State::Binding { abandoned: true } => tombstone(EndedReason::BindAbandoned, evidence),
        State::BindingIncomplete { expired: true } => {
            tombstone(EndedReason::BindingFailed, evidence)
        }
        State::Ending { reason } => tombstone(*reason, evidence),
        State::Failed { .. } => match evidence {
            // A non-zero exit that still produced a verified receipt or
            // quarantine archive (e.g., failed final save on spot reclaim)
            // tombstones as `completed` so its workspace recovery path stays
            // identical.
            Evidence::Verified(_) | Evidence::Quarantined(_) => {
                tombstone(EndedReason::Completed, evidence)
            }
            // If this generation already saved an earlier turn checkpoint
            // (`Listed`), hold for 24h to preserve unsaved workspace changes
            // after a failed final save before tombstoning as `completed`.
            Evidence::Listed(_) => {
                let until = hold_since + Duration::seconds(MISSING_CHECKPOINT_HOLD_SECS);
                if now >= until {
                    tombstone(EndedReason::Completed, evidence)
                } else {
                    Action::Hold { until }
                }
            }
            // Early crash with no checkpoint saved by this generation
            // (`Missing`, `Inherited`, `Unconfigured`): tombstone immediately
            // as `failed` instead of entering the 24-hour hold.
            Evidence::Missing
            | Evidence::Inherited(_)
            | Evidence::Unconfigured
            | Evidence::Unavailable => tombstone(EndedReason::Failed, evidence),
        },
        State::Replaced => tombstone(EndedReason::Replaced, evidence),
        State::Lost { confirmed: true } => tombstone(EndedReason::Lost, evidence),
        State::Completed { .. } => match evidence {
            Evidence::Missing | Evidence::Listed(_) | Evidence::Inherited(_) => {
                let until = hold_since + Duration::seconds(MISSING_CHECKPOINT_HOLD_SECS);
                if now >= until {
                    tombstone(EndedReason::Completed, evidence)
                } else {
                    Action::Hold { until }
                }
            }
            // A quarantine archive is a durable copy of the final workspace,
            // so nothing is gained by holding the Pod. `Unavailable` plans
            // nothing (see `tombstone`).
            Evidence::Verified(_)
            | Evidence::Quarantined(_)
            | Evidence::Unconfigured
            | Evidence::Unavailable => tombstone(EndedReason::Completed, evidence),
        },
        State::Ended { expired: true } => Action::Delete,
        State::Binding { abandoned: false }
        | State::BindingIncomplete { expired: false }
        | State::Active
        | State::Draining
        | State::Lost { confirmed: false }
        | State::Ended { expired: false } => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }

    fn key() -> Evidence {
        Evidence::Verified(CheckpointObject::new("dev/g/x.tar.gz", Some(2048)))
    }

    #[test]
    fn every_terminal_state_tombstones_with_its_reason() {
        let cases = [
            (
                State::Binding { abandoned: true },
                EndedReason::BindAbandoned,
            ),
            (
                State::BindingIncomplete { expired: true },
                EndedReason::BindingFailed,
            ),
            (State::Replaced, EndedReason::Replaced),
            (State::Lost { confirmed: true }, EndedReason::Lost),
            (
                State::Ending {
                    reason: EndedReason::Stopped,
                },
                EndedReason::Stopped,
            ),
        ];
        for (state, reason) in cases {
            assert_eq!(
                plan(&state, &Evidence::Missing, t(0), t(0)),
                Action::Tombstone {
                    reason,
                    checkpoint: CHECKPOINT_MISSING.into(),
                    source: None,
                    checkpoint_bytes: None,
                },
                "{state:?}"
            );
            assert_eq!(
                plan(&state, &key(), t(0), t(0)),
                Action::Tombstone {
                    reason,
                    checkpoint: "dev/g/x.tar.gz".into(),
                    source: Some(CHECKPOINT_SOURCE_RECEIPT),
                    checkpoint_bytes: Some(2048),
                }
            );
            assert_eq!(
                plan(&state, &Evidence::Unavailable, t(0), t(0)),
                Action::None
            );
        }
    }

    #[test]
    fn failed_pod_tombstones_as_failed_without_archive_and_completed_with_quarantine() {
        let failed = State::Failed {
            exit_code: Some(1),
            finished_at: Some(t(5)),
            reason: Some("Error".into()),
        };
        assert_eq!(
            plan(&failed, &Evidence::Missing, t(5), t(5)),
            Action::Tombstone {
                reason: EndedReason::Failed,
                checkpoint: CHECKPOINT_MISSING.into(),
                source: None,
                checkpoint_bytes: None,
            }
        );
        assert_eq!(
            plan(
                &failed,
                &Evidence::Quarantined(CheckpointObject::new(
                    "dev/g/quarantine/q.tar.gz",
                    Some(99)
                )),
                t(5),
                t(5),
            ),
            Action::Tombstone {
                reason: EndedReason::Completed,
                checkpoint: "dev/g/quarantine/q.tar.gz".into(),
                source: Some(CHECKPOINT_SOURCE_QUARANTINE),
                checkpoint_bytes: Some(99),
            }
        );
        assert_eq!(
            plan(
                &failed,
                &Evidence::Listed(CheckpointObject::new("dev/g/turn1.tar.gz", Some(512))),
                t(5),
                t(5),
            ),
            Action::Hold {
                until: t(5 + MISSING_CHECKPOINT_HOLD_SECS),
            }
        );
        assert_eq!(
            plan(&failed, &Evidence::Unavailable, t(5), t(5)),
            Action::None
        );
    }

    #[test]
    fn completed_with_a_checkpoint_or_none_configured_tombstones_now() {
        let completed = State::Completed {
            finished_at: Some(t(0)),
            message: None,
        };
        assert_eq!(
            plan(&completed, &key(), t(1), t(1)),
            Action::Tombstone {
                reason: EndedReason::Completed,
                checkpoint: "dev/g/x.tar.gz".into(),
                source: Some(CHECKPOINT_SOURCE_RECEIPT),
                checkpoint_bytes: Some(2048),
            }
        );
        // A failed final save that left a quarantine archive does not hold:
        // the archive is the durable copy of the final workspace, while the
        // Pod's emptyDir dies with a spot interruption or a scale-down.
        assert_eq!(
            plan(
                &completed,
                &Evidence::Quarantined(CheckpointObject::new(
                    "dev/g/quarantine/x.tar.gz",
                    Some(8192)
                )),
                t(1),
                t(1)
            ),
            Action::Tombstone {
                reason: EndedReason::Completed,
                checkpoint: "dev/g/quarantine/x.tar.gz".into(),
                source: Some(CHECKPOINT_SOURCE_QUARANTINE),
                checkpoint_bytes: Some(8192),
            }
        );
        assert_eq!(
            plan(&completed, &Evidence::Unconfigured, t(1), t(1)),
            Action::Tombstone {
                reason: EndedReason::Completed,
                checkpoint: CHECKPOINT_UNCONFIGURED.into(),
                source: None,
                checkpoint_bytes: None,
            }
        );
        assert_eq!(
            plan(&completed, &Evidence::Unavailable, t(1), t(1)),
            Action::None
        );
    }

    /// The hold runs from the reaper's first (apiserver-time) observation,
    /// never from the node-written `finishedAt`, however early that claims.
    #[test]
    fn completed_without_a_checkpoint_holds_for_24_hours_from_first_observation() {
        let until = t(5 + MISSING_CHECKPOINT_HOLD_SECS);
        for finished_at in [None, Some(t(-100_000)), Some(t(0))] {
            let completed = State::Completed {
                finished_at,
                message: None,
            };
            assert_eq!(
                plan(
                    &completed,
                    &Evidence::Missing,
                    until - Duration::seconds(1),
                    t(5)
                ),
                Action::Hold { until },
                "{finished_at:?}"
            );
            assert_eq!(
                plan(&completed, &Evidence::Missing, until, t(5)),
                Action::Tombstone {
                    reason: EndedReason::Completed,
                    checkpoint: CHECKPOINT_MISSING.into(),
                    source: None,
                    checkpoint_bytes: None,
                }
            );
        }
    }

    /// A recovered session that saved nothing of its own, or a session whose
    /// key only a listing found, still holds, then records that key instead
    /// of `missing`. A session whose Pod is gone records it at once.
    #[test]
    fn completed_with_an_unattested_checkpoint_holds_then_carries_it_forward() {
        let completed = State::Completed {
            finished_at: Some(t(0)),
            message: None,
        };
        let until = t(MISSING_CHECKPOINT_HOLD_SECS);
        for (evidence, source) in [
            (
                Evidence::Inherited(CheckpointObject::new("dev/g/x.tar.gz", Some(4096))),
                CHECKPOINT_SOURCE_INHERITED,
            ),
            (
                Evidence::Listed(CheckpointObject::new("dev/g/x.tar.gz", Some(4096))),
                CHECKPOINT_SOURCE_LISTED,
            ),
        ] {
            assert_eq!(
                plan(&completed, &evidence, t(1), t(0)),
                Action::Hold { until }
            );
            assert_eq!(
                plan(&completed, &evidence, until, t(0)),
                Action::Tombstone {
                    reason: EndedReason::Completed,
                    checkpoint: "dev/g/x.tar.gz".into(),
                    source: Some(source),
                    checkpoint_bytes: Some(4096),
                }
            );
            assert_eq!(
                plan(&State::Lost { confirmed: true }, &evidence, t(0), t(0)),
                Action::Tombstone {
                    reason: EndedReason::Lost,
                    checkpoint: "dev/g/x.tar.gz".into(),
                    source: Some(source),
                    checkpoint_bytes: Some(4096),
                }
            );
        }
    }

    #[test]
    fn ended_tombstones_are_deleted_only_once_expired() {
        assert_eq!(
            plan(
                &State::Ended { expired: true },
                &Evidence::Missing,
                t(0),
                t(0)
            ),
            Action::Delete
        );
        assert_eq!(
            plan(&State::Ended { expired: false }, &key(), t(0), t(0)),
            Action::None
        );
    }

    fn any_state() -> impl Strategy<Value = State> {
        let reason = prop_oneof![
            Just(EndedReason::Stopped),
            Just(EndedReason::Completed),
            Just(EndedReason::Failed),
            Just(EndedReason::Replaced),
            Just(EndedReason::Lost),
            Just(EndedReason::BindingFailed),
            Just(EndedReason::BindAbandoned),
        ];
        let ignored = prop_oneof![
            Just(Ignored::Unmarked),
            Just(Ignored::ForeignOwner),
            Just(Ignored::ForeignPod),
            Just(Ignored::NotRunning),
            Just(Ignored::Inconsistent),
        ];
        prop_oneof![
            ignored.prop_map(State::Ignored),
            any::<bool>().prop_map(|abandoned| State::Binding { abandoned }),
            any::<bool>().prop_map(|expired| State::BindingIncomplete { expired }),
            Just(State::Active),
            Just(State::Draining),
            reason.prop_map(|reason| State::Ending { reason }),
            (proptest::option::of(0i64..200_000)).prop_map(|at| State::Completed {
                finished_at: at.map(t),
                message: None,
            }),
            (proptest::option::of(1i32..255)).prop_map(|code| State::Failed {
                exit_code: code,
                finished_at: Some(t(1)),
                reason: Some("Error".into()),
            }),
            Just(State::Replaced),
            any::<bool>().prop_map(|confirmed| State::Lost { confirmed }),
            any::<bool>().prop_map(|expired| State::Ended { expired }),
        ]
    }

    fn any_evidence() -> impl Strategy<Value = Evidence> {
        let obj = || {
            ("[a-z]{1,8}", proptest::option::of(0u64..1_000_000))
                .prop_map(|(key, bytes)| CheckpointObject { key, bytes })
        };
        prop_oneof![
            obj().prop_map(Evidence::Verified),
            obj().prop_map(Evidence::Quarantined),
            obj().prop_map(Evidence::Inherited),
            obj().prop_map(Evidence::Listed),
            Just(Evidence::Unconfigured),
            Just(Evidence::Missing),
            Just(Evidence::Unavailable),
        ]
    }

    proptest! {
        /// Never resurrect, never discard a live session: deletion only for
        /// an expired tombstone, nothing at all for live or ignored sessions,
        /// and tombstones always carry a decided checkpoint value. Only a
        /// verified receipt is recorded as one, and only a key has a source.
        #[test]
        fn no_plan_resurrects_or_deletes_a_live_session(
            state in any_state(),
            evidence in any_evidence(),
            now in 0i64..400_000,
            since in 0i64..400_000,
        ) {
            let action = plan(&state, &evidence, t(now), t(since));
            if action == Action::Delete {
                prop_assert_eq!(&state, &State::Ended { expired: true });
            }
            if matches!(state, State::Active | State::Draining | State::Ended { .. })
                || matches!(state, State::Ignored(_))
            {
                prop_assert!(matches!(action, Action::None | Action::Delete | Action::Ignore(_)));
            }
            if let Action::Tombstone { checkpoint, source, .. } = &action {
                prop_assert!(!checkpoint.is_empty());
                prop_assert_ne!(&evidence, &Evidence::Unavailable);
                prop_assert_eq!(
                    *source == Some(CHECKPOINT_SOURCE_RECEIPT),
                    matches!(evidence, Evidence::Verified(_))
                );
                prop_assert_eq!(
                    *source == Some(CHECKPOINT_SOURCE_QUARANTINE),
                    matches!(evidence, Evidence::Quarantined(_))
                );
                prop_assert_eq!(
                    source.is_some(),
                    matches!(
                        evidence,
                        Evidence::Verified(_)
                            | Evidence::Quarantined(_)
                            | Evidence::Listed(_)
                            | Evidence::Inherited(_)
                    )
                );
            }
            // States decided without evidence really ignore it, so the
            // reconciler may skip the S3 probe for them.
            if !needs_evidence(&state) {
                prop_assert_eq!(&action, &plan(&state, &Evidence::Missing, t(now), t(since)));
            }
        }
    }
}
