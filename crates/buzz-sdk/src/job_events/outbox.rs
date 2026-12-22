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
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nostr::hashes::{sha256::Hash as Sha256Hash, Hash, HashEngine};
use nostr::{Event, EventId, Keys, PublicKey, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    build_message, open_ack, Body, JobAck, JobEventError, Role, ScopeGrant, ScopeIds, Validated,
};

/// Most unacknowledged messages one outbox holds; `enqueue` refuses beyond it.
pub const MAX_PENDING: usize = 1024;
/// Largest on-disk journal snapshot [`Outbox::open`] will read (16 MiB).
pub const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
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

static NEXT_OUTBOX_ID: AtomicU64 = AtomicU64::new(1);

fn next_outbox_id() -> u64 {
    NEXT_OUTBOX_ID.fetch_add(1, Ordering::Relaxed)
}

/// Resolve any file symlink chain so atomic writes update the target file
/// rather than clobbering a symlink alias.
fn resolve_journal_path(path: &Path) -> Result<PathBuf, OutboxError> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Ok(canonical);
    }
    let mut current = path.to_path_buf();
    let mut hops = 0usize;
    loop {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return Err(OutboxError::Corrupt(
                        "too many levels of symbolic links for outbox journal".into(),
                    ));
                }
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current.parent().unwrap_or(Path::new("")).join(link)
                };
            }
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    if let Ok(canonical) = fs::canonicalize(&current) {
        return Ok(canonical);
    }
    if let (Some(parent), Some(file_name)) = (current.parent(), current.file_name()) {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canonical_dir) = fs::canonicalize(dir) {
            return Ok(canonical_dir.join(file_name));
        }
    }
    Ok(current)
}

fn write_atomic(target: &Path, tmp: &Path, bytes: &[u8]) -> Result<(), OutboxError> {
    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(tmp)?;
            // Explicitly tighten permissions even if process umask is 0o002
            // (tool-isolation mode) or an existing tmp file had broader bits.
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
            f
        }
        #[cfg(not(unix))]
        {
            File::create(tmp)?
        }
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, target)?;
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

struct HashEngineWriter<E>(E);

impl<E: HashEngine> Write for HashEngineWriter<E> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.input(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn body_digest(body: &Body) -> Result<[u8; 32], OutboxError> {
    let mut writer = HashEngineWriter(Sha256Hash::engine());
    serde_json::to_writer(&mut writer, body).map_err(|e| OutboxError::Corrupt(e.to_string()))?;
    Ok(Sha256Hash::from_engine(writer.0).to_byte_array())
}

#[derive(Serialize)]
struct JournalSnapshot<P: Serialize> {
    next_seq: u64,
    pending: P,
}

#[derive(Serialize)]
struct EntryView<'a> {
    seq: u64,
    project: &'a str,
    body: &'a Body,
    attempts: u32,
    next_attempt_at: u64,
}

struct ChainedEntries<'a>(&'a [Entry], &'a [Entry]);

impl Serialize for ChainedEntries<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len() + self.1.len()))?;
        for entry in self.0 {
            seq.serialize_element(entry)?;
        }
        for entry in self.1 {
            seq.serialize_element(entry)?;
        }
        seq.end()
    }
}

struct FilteredEntries<'a, F>(&'a [Entry], usize, F);

impl<F: Fn(&Entry) -> bool> Serialize for FilteredEntries<'_, F> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.1))?;
        for entry in self.0 {
            if (self.2)(entry) {
                seq.serialize_element(entry)?;
            }
        }
        seq.end()
    }
}

struct UpdatedEntries<'a> {
    entries: &'a [Entry],
    /// Sorted by entry index: `(idx, attempts, next_attempt_at)`.
    updates: &'a [(usize, u32, u64)],
}

impl Serialize for UpdatedEntries<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.entries.len()))?;
        let mut cursor = 0usize;
        for (idx, entry) in self.entries.iter().enumerate() {
            if let Some(&(u_idx, attempts, next_attempt_at)) = self.updates.get(cursor) {
                if u_idx == idx {
                    cursor += 1;
                    seq.serialize_element(&EntryView {
                        seq: entry.seq,
                        project: &entry.project,
                        body: &entry.body,
                        attempts,
                        next_attempt_at,
                    })?;
                    continue;
                }
            }
            seq.serialize_element(entry)?;
        }
        seq.end()
    }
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

/// One built, signed outbox transmission awaiting a matching owner receipt.
///
/// Binds the pending journal `(seq, project)`, expected `owner`, and exact
/// signed `event.id` transmission ID. A caller cannot retire the outbox entry
/// until [`confirm`](Self::confirm) verifies a signed, encrypted owner
/// acknowledgement naming this exact transmission ID, sequence, and project.
///
/// ```compile_fail
/// use buzz_sdk::job_events::outbox::{Outbox, PendingTransmission};
/// fn premature_retire(outbox: &mut Outbox, tx: PendingTransmission) {
///     let _ = outbox.retire(tx);
/// }
/// ```
#[derive(Debug)]
pub struct PendingTransmission {
    outbox_id: u64,
    seq: u64,
    project: String,
    body_digest: [u8; 32],
    owner: PublicKey,
    event: Event,
}

impl PendingTransmission {
    /// Pending journal sequence number bound to this transmission.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Project identifier bound to this transmission.
    pub fn project(&self) -> &str {
        &self.project
    }

    /// Expected owner public key authorized to acknowledge this transmission.
    pub fn owner(&self) -> PublicKey {
        self.owner
    }

    /// Exact Nostr event ID of this transmission attempt.
    pub fn transmission_id(&self) -> EventId {
        self.event.id
    }

    /// Signed Nostr event ready to publish to the relay.
    pub fn event(&self) -> &Event {
        &self.event
    }

    /// Verify a signed, encrypted owner acknowledgement against this pending
    /// transmission.
    ///
    /// Consumes `self` and returns [`ConfirmedRetirement`] only when
    /// `ack_event` decrypts and authenticates under `self.owner()`, names this
    /// exact [`transmission_id`](Self::transmission_id) in its `e` tag, and
    /// carries the matching `seq` and `project`. On mismatch or forgery,
    /// returns `(self, err)` intact so the caller can ignore stray traffic and
    /// keep waiting for the genuine receipt.
    pub fn confirm(
        self,
        producer: &Keys,
        ack_event: &Event,
        now: u64,
    ) -> Result<ConfirmedRetirement, Box<(Self, JobEventError)>> {
        let (validated, ack) = match open_ack(producer, &self.owner, ack_event, now) {
            Ok(opened) => opened,
            Err(err) => return Err(Box::new((self, err))),
        };
        if validated.role != Role::Owner
            || validated.ack_of != Some(self.event.id)
            || validated.project != self.project
            || ack.seq != self.seq
            || ack.scope.project != self.project
        {
            return Err(Box::new((self, JobEventError::NotBound)));
        }
        Ok(ConfirmedRetirement {
            outbox_id: self.outbox_id,
            seq: self.seq,
            project: self.project,
            body_digest: self.body_digest,
            transmission_id: self.event.id,
            ack,
        })
    }
}

/// Proof that an owner signed and encrypted a receipt matching one specific
/// [`PendingTransmission`].
///
/// Consumed by value in [`Outbox::retire`] so each confirmed receipt retires
/// its pending outbox entry at most once, and only on the issuing [`Outbox`]
/// handle whose entry payload matches. Because receipts are in-memory typestate
/// tokens, a reopened [`Outbox`] replays still-pending entries via
/// [`Outbox::due_transmissions`] (deduplicated by `seq` on the owner) and
/// retires them with receipts bound to the reopened handle.
///
/// ```compile_fail
/// use buzz_sdk::job_events::outbox::{ConfirmedRetirement, Outbox};
/// fn double_retire(outbox: &mut Outbox, confirmed: ConfirmedRetirement) {
///     let _ = outbox.retire(confirmed);
///     let _ = outbox.retire(confirmed);
/// }
/// ```
#[derive(Debug)]
pub struct ConfirmedRetirement {
    outbox_id: u64,
    seq: u64,
    project: String,
    body_digest: [u8; 32],
    transmission_id: EventId,
    ack: JobAck,
}

impl ConfirmedRetirement {
    /// Sequence number confirmed for retirement.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Project identifier confirmed for retirement.
    pub fn project(&self) -> &str {
        &self.project
    }

    /// Transmission event ID the owner's signed receipt answered.
    pub fn transmission_id(&self) -> EventId {
        self.transmission_id
    }

    /// Verified owner acknowledgement payload.
    pub fn ack(&self) -> &JobAck {
        &self.ack
    }
}

/// What one [`Outbox::due_transmissions`] pass produced.
#[derive(Debug, Default)]
pub struct DueTransmissions {
    /// Linearly tracked transmissions for the caller to publish and confirm.
    pub transmissions: Vec<PendingTransmission>,
    /// Entries this grant cannot build, with the reason. They stay pending, so
    /// a corrected grant can still send them, and they carry the same backoff
    /// as a live entry so they never hot-loop.
    pub unbuildable: Vec<(u64, JobEventError)>,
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
    outbox_id: u64,
    journal: Journal,
}

impl Outbox {
    /// Open (or create) the journal at `path`. A corrupt journal is an error.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, OutboxError> {
        let path = resolve_journal_path(&path.into())?;
        let journal = match File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_JOURNAL_BYTES {
                    return Err(OutboxError::Corrupt(format!(
                        "outbox journal exceeds {MAX_JOURNAL_BYTES} bytes"
                    )));
                }
                serde_json::from_slice(&bytes).map_err(|e| OutboxError::Corrupt(e.to_string()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Journal::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path,
            outbox_id: next_outbox_id(),
            journal,
        })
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
        let mut next_seq = first;
        let mut added = Vec::with_capacity(bodies.len());
        for body in bodies {
            body.validate()?;
            let seq = next_seq;
            next_seq = seq.checked_add(1).ok_or(OutboxError::Full)?;
            added.push(Entry {
                seq,
                project: project.to_owned(),
                body,
                attempts: 0,
                next_attempt_at: 0,
            });
        }
        self.persist_snapshot(next_seq, ChainedEntries(&self.journal.pending, &added))?;
        self.journal.next_seq = next_seq;
        self.journal.pending.extend(added);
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
        let keep = |e: &Entry| !(e.project == project && seqs.contains(&e.seq));
        let kept = self.journal.pending.iter().filter(|e| keep(e)).count();
        let removed = self.journal.pending.len() - kept;
        if removed > 0 {
            self.persist_snapshot(
                self.journal.next_seq,
                FilteredEntries(&self.journal.pending, kept, keep),
            )?;
            self.journal.pending.retain(keep);
        }
        Ok(removed)
    }

    /// Rebuild every message due at `now` as a fresh signed
    /// [`PendingTransmission`] bound to its sequence, project, owner, and event
    /// ID, recording the attempt (with backoff) in one atomic persist.
    ///
    /// A condition that defeats the whole replay — a grant that expired, or a
    /// grant belonging to another producer — refuses the pass and leaves every
    /// entry pending, because a new grant fixes all of them at once.
    ///
    /// A condition that defeats one entry does **not** refuse the pass: it is
    /// reported in [`DueTransmissions::unbuildable`] and the rest are still
    /// sent.
    pub fn due_transmissions(
        &mut self,
        producer: &Keys,
        grant: &ScopeGrant,
        now: u64,
    ) -> Result<DueTransmissions, OutboxError> {
        if producer.public_key() != grant.producer {
            return Err(JobEventError::NotBound.into());
        }
        grant.check_live(now)?;
        let mut due = DueTransmissions::default();
        let mut updates: Vec<(usize, u32, u64)> = Vec::new();
        for (idx, entry) in self.journal.pending.iter().enumerate() {
            if entry.next_attempt_at > now {
                continue;
            }
            let digest = body_digest(&entry.body)?;
            let built = build_message(
                producer,
                grant,
                &entry.project,
                entry.seq,
                entry.body.clone(),
                Timestamp::from(now),
            );
            let attempts = entry.attempts.saturating_add(1);
            let delay = BACKOFF_BASE_SECS
                .saturating_mul(1u64 << attempts.min(16))
                .min(BACKOFF_MAX_SECS);
            let next_attempt_at = now.saturating_add(delay);
            updates.push((idx, attempts, next_attempt_at));
            match built {
                Ok(event) => due.transmissions.push(PendingTransmission {
                    outbox_id: self.outbox_id,
                    body_digest: digest,
                    seq: entry.seq,
                    project: entry.project.clone(),
                    owner: grant.owner,
                    event,
                }),
                Err(e) => due.unbuildable.push((entry.seq, e)),
            }
        }
        if !updates.is_empty() {
            self.persist_snapshot(
                self.journal.next_seq,
                UpdatedEntries {
                    entries: &self.journal.pending,
                    updates: &updates,
                },
            )?;
            for (idx, attempts, next_attempt_at) in updates {
                let entry = &mut self.journal.pending[idx];
                entry.attempts = attempts;
                entry.next_attempt_at = next_attempt_at;
            }
        }
        Ok(due)
    }

    /// Rebuild every message due at `now` as a fresh signed event and record
    /// the attempt (with backoff) in one atomic persist, before returning the
    /// events for the caller to publish.
    ///
    /// Prefer [`due_transmissions`](Self::due_transmissions) with
    /// [`PendingTransmission::confirm`] and [`retire`](Self::retire) for
    /// compile-time receipt binding.
    pub fn due_events(
        &mut self,
        producer: &Keys,
        grant: &ScopeGrant,
        now: u64,
    ) -> Result<Due, OutboxError> {
        let due = self.due_transmissions(producer, grant, now)?;
        Ok(Due {
            events: due
                .transmissions
                .into_iter()
                .map(|tx| (tx.seq, tx.event))
                .collect(),
            unbuildable: due.unbuildable,
        })
    }

    /// Durably retire the pending outbox entry proved by `confirmed`.
    ///
    /// Consumes [`ConfirmedRetirement`] by value so a single receipt cannot be
    /// applied twice. Verifies that the receipt belongs to this [`Outbox`]
    /// handle (rejecting receipts from independent journals, recreated files,
    /// or replaced handles), that the pending entry was actually transmitted
    /// (`attempts >= 1`), and that its payload digest matches. Returns whether
    /// a matching entry was still pending.
    pub fn retire(&mut self, confirmed: ConfirmedRetirement) -> Result<bool, OutboxError> {
        if self.outbox_id != confirmed.outbox_id {
            return Err(JobEventError::NotBound.into());
        }
        if let Some(entry) = self
            .journal
            .pending
            .iter()
            .find(|e| e.seq == confirmed.seq && e.project == confirmed.project)
        {
            if entry.attempts == 0 || body_digest(&entry.body)? != confirmed.body_digest {
                return Err(JobEventError::NotBound.into());
            }
        }
        self.remove_pending(confirmed.seq, &confirmed.project)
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
        self.remove_pending(ack.seq, &ack.scope.project)
    }

    fn remove_pending(&mut self, seq: u64, project: &str) -> Result<bool, OutboxError> {
        let keep = |e: &Entry| !(e.seq == seq && e.project == project);
        let kept = self.journal.pending.iter().filter(|e| keep(e)).count();
        let removed = kept != self.journal.pending.len();
        if removed {
            self.persist_snapshot(
                self.journal.next_seq,
                FilteredEntries(&self.journal.pending, kept, keep),
            )?;
            self.journal.pending.retain(keep);
        }
        Ok(removed)
    }

    /// Serialize and write a borrowing journal snapshot atomically without
    /// cloning `self.journal.pending`. Callers mutate in-memory state only
    /// after this returns `Ok(())`.
    fn persist_snapshot<P: Serialize>(&self, next_seq: u64, pending: P) -> Result<(), OutboxError> {
        let snapshot = JournalSnapshot { next_seq, pending };
        let bytes =
            serde_json::to_vec(&snapshot).map_err(|e| OutboxError::Corrupt(e.to_string()))?;
        let tmp = self.path.with_extension("tmp");
        write_atomic(&self.path, &tmp, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_body_digest_matches_buffered_sha256() {
        let body = Body::WorkSplit(super::super::WorkSplit {
            observed_ms: 100,
            managed_ms: 250,
            idle_ms: 50,
        });
        let streamed = body_digest(&body).expect("streaming digest");
        let buffered = Sha256Hash::hash(&serde_json::to_vec(&body).unwrap()).to_byte_array();
        assert_eq!(streamed, buffered);
    }

    #[test]
    fn outbox_open_rejects_oversized_journal() {
        let dir = std::env::temp_dir().join(format!("buzz-outbox-oversized-{}", next_outbox_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.json");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_JOURNAL_BYTES + 1).unwrap();
        let err = Outbox::open(&path).unwrap_err();
        assert!(
            matches!(err, OutboxError::Corrupt(ref msg) if msg.contains("exceeds")),
            "expected Corrupt size error, got: {err:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
