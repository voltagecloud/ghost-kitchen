//! The producer's durable outbox for scoped job events.
//!
//! The relay never stores kind 24211, so durability lives here: a message is
//! persisted before the caller may consider it queued, stays persisted until
//! the owner's acknowledgement arrives, and is rebuilt (fresh `created_at`,
//! same `seq`) on every replay, so the owner can deduplicate by `seq`.
//!
//! Every mutation rewrites one snapshot atomically (temp file, fsync, rename,
//! directory fsync), so a crash leaves the old or the new state, never a torn
//! one. A corrupt journal is an error, never an empty outbox.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use nostr::{Event, Keys, Timestamp};
use serde::{Deserialize, Serialize};

use super::{build_message, Body, JobAck, JobEventError, Role, ScopeGrant, ScopeIds, Validated};

/// Most unacknowledged messages one outbox holds; `enqueue` refuses beyond it.
pub const MAX_PENDING: usize = 1024;
/// First retry delay, doubled per attempt.
pub const BACKOFF_BASE_SECS: u64 = 2;
/// Longest retry delay.
pub const BACKOFF_MAX_SECS: u64 = 300;

/// Why an outbox operation failed. Every variant leaves the prior journal
/// intact.
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    /// The journal could not be read or written.
    #[error("outbox journal i/o: {0}")]
    Io(#[from] std::io::Error),
    /// The journal exists but does not parse; it is left untouched.
    #[error("outbox journal is corrupt: {0}")]
    Corrupt(String),
    /// The outbox already holds [`MAX_PENDING`] unacknowledged messages.
    #[error("outbox is full")]
    Full,
    /// Building the event failed, for example because the grant expired.
    #[error(transparent)]
    Event(#[from] JobEventError),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    seq: u64,
    project: String,
    body: Body,
    attempts: u32,
    next_attempt_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    next_seq: u64,
    pending: Vec<Entry>,
}

/// One pending outbox observation ready for direct HTTP ingest delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingObservation {
    /// Producer-chosen monotonic sequence number, stable across retries.
    pub seq: u64,
    /// Scope identifiers this observation belongs to.
    pub scope: ScopeIds,
    /// Validated telemetry body.
    pub body: Body,
}

/// What one [`Outbox::due_events`] pass produced.
#[derive(Debug, Default)]
pub struct Due {
    /// Rebuilt events for the caller to publish, with their sequence numbers.
    pub events: Vec<(u64, Event)>,
    /// Entries this grant cannot build, with the reason. They stay pending, so
    /// a corrected grant can still send them, and they carry the same backoff
    /// as a live entry so they never hot-loop. The caller must surface them:
    /// an entry here is stuck until the grant covers it again.
    pub unbuildable: Vec<(u64, JobEventError)>,
}

/// A durable, bounded outbox bound to one producer key and grant.
#[derive(Debug)]
pub struct Outbox {
    path: PathBuf,
    journal: Journal,
}

impl Outbox {
    /// Open (or create) the journal at `path`. A corrupt journal is an error.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, OutboxError> {
        let path = path.into();
        let journal = match fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| OutboxError::Corrupt(e.to_string()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Journal::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, journal })
    }

    /// Number of unacknowledged messages.
    pub fn pending(&self) -> usize {
        self.journal.pending.len()
    }

    /// Persist `body` for `project` and return its sequence number. The
    /// message is durable when this returns `Ok`; on `Err` nothing changed.
    ///
    /// `grant` must already cover `project`, and `body` must already be valid:
    /// an entry this producer cannot build is refused here, while refusing
    /// costs nothing, rather than persisting a message that every later replay
    /// would reject.
    pub fn enqueue(
        &mut self,
        grant: &ScopeGrant,
        project: &str,
        body: Body,
    ) -> Result<u64, OutboxError> {
        self.enqueue_batch(grant, project, vec![body])
    }

    /// Persist one nonempty observation batch in a single journal snapshot
    /// bound to `scope` (for direct HTTP ingest without a Nostr NIP-JE grant).
    pub fn enqueue_batch_for_scope(
        &mut self,
        scope: &ScopeIds,
        bodies: Vec<Body>,
    ) -> Result<u64, OutboxError> {
        scope.validate()?;
        self.enqueue_batch_checked(&scope.project, bodies)
    }

    /// Persist one nonempty observation batch in a single journal snapshot.
    /// Returns the first sequence. Every body still has its own sequence and
    /// requires its own owner acknowledgement.
    pub fn enqueue_batch(
        &mut self,
        grant: &ScopeGrant,
        project: &str,
        bodies: Vec<Body>,
    ) -> Result<u64, OutboxError> {
        if grant.ids_for(project).is_none() {
            return Err(JobEventError::Misplaced.into());
        }
        self.enqueue_batch_checked(project, bodies)
    }

    fn enqueue_batch_checked(
        &mut self,
        project: &str,
        bodies: Vec<Body>,
    ) -> Result<u64, OutboxError> {
        if bodies.is_empty() {
            return Err(JobEventError::MalformedPayload.into());
        }
        if bodies.len() > MAX_PENDING.saturating_sub(self.journal.pending.len()) {
            return Err(OutboxError::Full);
        }
        let first = self.journal.next_seq;
        let mut next = Journal {
            next_seq: first,
            pending: self.journal.pending.clone(),
        };
        for body in bodies {
            body.validate()?;
            let seq = next.next_seq;
            next.next_seq = seq.checked_add(1).ok_or(OutboxError::Full)?;
            next.pending.push(Entry {
                seq,
                project: project.to_owned(),
                body,
                attempts: 0,
                next_attempt_at: 0,
            });
        }
        self.commit(next)?;
        Ok(first)
    }

    /// Return all pending observations for `scope` in sequence order for direct
    /// HTTP delivery without mutating retry timestamps (caller manages HTTP
    /// backoff and shutdown drain).
    pub fn pending_observations(
        &self,
        scope: &ScopeIds,
    ) -> Result<Vec<PendingObservation>, OutboxError> {
        scope.validate()?;
        let mut out = Vec::with_capacity(self.journal.pending.len());
        for entry in &self.journal.pending {
            if entry.project != scope.project {
                return Err(JobEventError::Misplaced.into());
            }
            entry.body.validate()?;
            out.push(PendingObservation {
                seq: entry.seq,
                scope: scope.clone(),
                body: entry.body.clone(),
            });
        }
        Ok(out)
    }

    /// Drop pending entries for `project` whose sequence numbers were
    /// acknowledged by direct HTTP ingest (HTTP 2xx). Returns how many pending
    /// entries were removed.
    pub fn acknowledge_seqs(&mut self, project: &str, seqs: &[u64]) -> Result<usize, OutboxError> {
        if seqs.is_empty() {
            return Ok(0);
        }
        let mut next = Journal {
            next_seq: self.journal.next_seq,
            pending: self.journal.pending.clone(),
        };
        next.pending
            .retain(|e| !(e.project == project && seqs.contains(&e.seq)));
        let removed = self.journal.pending.len() - next.pending.len();
        if removed > 0 {
            self.commit(next)?;
        }
        Ok(removed)
    }

    /// Rebuild every message due at `now` as a fresh signed event and record
    /// the attempt (with backoff) in one atomic persist, before returning the
    /// events for the caller to publish.
    ///
    /// A condition that defeats the whole replay — a grant that expired, or a
    /// grant belonging to another producer — refuses the pass and leaves every
    /// entry pending, because a new grant fixes all of them at once.
    ///
    /// A condition that defeats one entry does **not** refuse the pass. One
    /// entry whose project the current grant no longer covers would otherwise
    /// abort every later entry too, wedging the outbox permanently with no way
    /// back; instead it is reported in [`Due::unbuildable`] and the rest are
    /// still sent.
    pub fn due_events(
        &mut self,
        producer: &Keys,
        grant: &ScopeGrant,
        now: u64,
    ) -> Result<Due, OutboxError> {
        if producer.public_key() != grant.producer {
            return Err(JobEventError::NotBound.into());
        }
        grant.check_live(now)?;
        let mut next = Journal {
            next_seq: self.journal.next_seq,
            pending: self.journal.pending.clone(),
        };
        let mut due = Due::default();
        for entry in next.pending.iter_mut().filter(|e| e.next_attempt_at <= now) {
            let built = build_message(
                producer,
                grant,
                &entry.project,
                entry.seq,
                entry.body.clone(),
                Timestamp::from(now),
            );
            entry.attempts = entry.attempts.saturating_add(1);
            let delay = BACKOFF_BASE_SECS
                .saturating_mul(1u64 << entry.attempts.min(16))
                .min(BACKOFF_MAX_SECS);
            entry.next_attempt_at = now.saturating_add(delay);
            match built {
                Ok(event) => due.events.push((entry.seq, event)),
                Err(e) => due.unbuildable.push((entry.seq, e)),
            }
        }
        if !due.events.is_empty() || !due.unbuildable.is_empty() {
            self.commit(next)?;
        }
        Ok(due)
    }

    /// Drop the message the owner acknowledged. Returns whether it was
    /// pending; a duplicate acknowledgement is a harmless `false`.
    ///
    /// `validated` is the proof that
    /// [`open_ack`](super::open_ack) authenticated this acknowledgement, and it
    /// must describe the same acknowledgement as `ack`. Taking it makes a
    /// hand-built [`JobAck`] — which anyone can deserialize — insufficient to
    /// delete a pending message.
    pub fn acknowledge(
        &mut self,
        validated: &Validated,
        ack: &JobAck,
    ) -> Result<bool, OutboxError> {
        if validated.role != Role::Owner
            || validated.ack_of.is_none()
            || validated.project != ack.scope.project
        {
            return Err(JobEventError::NotBound.into());
        }
        let mut next = Journal {
            next_seq: self.journal.next_seq,
            pending: self.journal.pending.clone(),
        };
        next.pending
            .retain(|e| !(e.seq == ack.seq && e.project == ack.scope.project));
        let removed = next.pending.len() != self.journal.pending.len();
        if removed {
            self.commit(next)?;
        }
        Ok(removed)
    }

    /// Write `next` as one atomic snapshot, then adopt it in memory.
    fn commit(&mut self, next: Journal) -> Result<(), OutboxError> {
        let bytes = serde_json::to_vec(&next).map_err(|e| OutboxError::Corrupt(e.to_string()))?;
        let tmp = self.path.with_extension("tmp");
        let mut file = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let f = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?;
                // Explicitly tighten permissions even if process umask is 0o002
                // (tool-isolation mode) or an existing tmp file had broader bits.
                f.set_permissions(fs::Permissions::from_mode(0o600))?;
                f
            }
            #[cfg(not(unix))]
            {
                File::create(&tmp)?
            }
        };
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)?;
        if let Some(dir) = Path::new(&self.path)
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
        {
            File::open(dir)?.sync_all()?;
        }
        self.journal = next;
        Ok(())
    }
}
