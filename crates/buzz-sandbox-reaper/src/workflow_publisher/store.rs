//! Durable atomic state store for single-use replay protection, per-proposal
//! publication journaling, and sanitized append-only audit logging.
//!
//! Uses `O_CREAT | O_EXCL` (`create_new(true)`) + `fsync` + atomic rename so
//! duplicate publication is prevented across concurrency, retries, and restarts.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::contract::{is_lower_hex, is_valid_proposal_id, sanitize_error_text, ErrorCode};

/// Durable lifecycle state of one workflow proposal publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    InProgress,
    PushPending,
    BranchPushed,
    Published,
    SignFailed,
    PushFailedClean,
    PushUncertain,
    PrFailed,
    PrUncertain,
}

/// Durable journal record persisted per `proposal_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal_id: String,
    pub event_id: String,
    pub repository: String,
    pub base_ref: String,
    pub base: String,
    pub branch: String,
    pub status: ProposalStatus,
    pub pushed_head: Option<String>,
    pub pr_url: Option<String>,
    pub updated_at: u64,
}

/// Sanitized append-only audit log entry (never contains credentials or patch data).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp: u64,
    pub outcome: String,
    pub error_code: Option<ErrorCode>,
    pub proposal_id: Option<String>,
    pub event_id: Option<String>,
    pub repository: Option<String>,
    pub branch: Option<String>,
    pub pushed_head: Option<String>,
    pub detail: String,
}

/// Durable replay marker persisted per signed kind-24212 event ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplayMarker {
    event_id: String,
    proposal_id: String,
    expires: u64,
    consumed_at: u64,
}

/// Store refusal errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("approval event has already been consumed")]
    ReplayAlreadyConsumed,
    #[error("proposal already exists in durable journal")]
    ProposalExists(Box<ProposalRecord>),
    #[error("invalid state identifier")]
    InvalidIdentifier,
    #[error("durable state store I/O error")]
    Io,
}

/// Filesystem-backed atomic durable state store (`0700` directories, `0600` files).
#[derive(Debug, Clone)]
pub struct StateStore {
    replays_dir: PathBuf,
    proposals_dir: PathBuf,
    audit_path: PathBuf,
}

impl StateStore {
    /// Initialize (or reopen) the durable state directory with `0700` permissions.
    pub fn open(root: PathBuf) -> Result<Self> {
        let replays_dir = root.join("replays");
        let proposals_dir = root.join("proposals");
        let audit_path = root.join("audit.jsonl");

        for dir in [&root, &replays_dir, &proposals_dir] {
            fs::create_dir_all(dir)
                .with_context(|| format!("create state dir {}", dir.display()))?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("chmod 0700 {}", dir.display()))?;
        }
        Ok(Self {
            replays_dir,
            proposals_dir,
            audit_path,
        })
    }

    fn proposal_path(&self, proposal_id: &str) -> Result<PathBuf, StoreError> {
        if !is_valid_proposal_id(proposal_id) {
            return Err(StoreError::InvalidIdentifier);
        }
        Ok(self.proposals_dir.join(format!("{proposal_id}.json")))
    }

    fn replay_path(&self, event_id: &str) -> Result<PathBuf, StoreError> {
        if !is_lower_hex(event_id, 64) {
            return Err(StoreError::InvalidIdentifier);
        }
        Ok(self.replays_dir.join(format!("{event_id}.json")))
    }

    /// Atomically claim a `proposal_id` via temp-file write + `fsync` +
    /// `persist_noclobber` (`link(2)`) before signing/pushing so concurrent
    /// callers never observe a 0-byte or partially written JSON file.
    ///
    /// If already claimed (concurrent request, replay, or prior restart), returns
    /// the existing durable [`ProposalRecord`] so callers can report exact
    /// recoverable state without blind retries.
    pub fn claim_proposal(&self, record: &ProposalRecord) -> Result<(), StoreError> {
        let path = self.proposal_path(&record.proposal_id)?;
        let bytes = serde_json::to_vec(record).map_err(|_| StoreError::Io)?;
        let mut tmp = NamedTempFile::new_in(&self.proposals_dir).map_err(|_| StoreError::Io)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError::Io)?;
        tmp.write_all(&bytes).map_err(|_| StoreError::Io)?;
        tmp.as_file().sync_all().map_err(|_| StoreError::Io)?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
                let existing = self
                    .read_proposal(&record.proposal_id)?
                    .ok_or(StoreError::Io)?;
                Err(StoreError::ProposalExists(Box::new(existing)))
            }
            Err(_) => Err(StoreError::Io),
        }
    }

    /// Release a freshly claimed `InProgress` proposal ONLY when replay
    /// consumption failed before any signing or push occurred.
    pub fn release_unstarted_proposal(&self, proposal_id: &str) {
        if let Ok(path) = self.proposal_path(proposal_id) {
            let _ = fs::remove_file(path);
        }
    }

    /// Atomically update an existing proposal journal record (temp file + fsync + rename).
    pub fn update_proposal(&self, record: &ProposalRecord) -> Result<(), StoreError> {
        let path = self.proposal_path(&record.proposal_id)?;
        let bytes = serde_json::to_vec(record).map_err(|_| StoreError::Io)?;
        let mut tmp = NamedTempFile::new_in(&self.proposals_dir).map_err(|_| StoreError::Io)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError::Io)?;
        tmp.write_all(&bytes).map_err(|_| StoreError::Io)?;
        tmp.as_file().sync_all().map_err(|_| StoreError::Io)?;
        tmp.persist(&path).map_err(|_| StoreError::Io)?;
        Ok(())
    }

    /// Read a durable proposal journal record if present.
    pub fn read_proposal(&self, proposal_id: &str) -> Result<Option<ProposalRecord>, StoreError> {
        let path = self.proposal_path(proposal_id)?;
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError::Io),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(StoreError::Io),
        }
    }

    /// Atomically consume a signed event ID once via temp-file write + `fsync` +
    /// `persist_noclobber` (`link(2)`).
    pub fn consume_replay_once(
        &self,
        event_id: &str,
        proposal_id: &str,
        expires: u64,
        now: u64,
    ) -> Result<(), StoreError> {
        let path = self.replay_path(event_id)?;
        let marker = ReplayMarker {
            event_id: event_id.to_owned(),
            proposal_id: proposal_id.to_owned(),
            expires,
            consumed_at: now,
        };
        let bytes = serde_json::to_vec(&marker).map_err(|_| StoreError::Io)?;
        let mut tmp = NamedTempFile::new_in(&self.replays_dir).map_err(|_| StoreError::Io)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| StoreError::Io)?;
        tmp.write_all(&bytes).map_err(|_| StoreError::Io)?;
        tmp.as_file().sync_all().map_err(|_| StoreError::Io)?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
                Err(StoreError::ReplayAlreadyConsumed)
            }
            Err(_) => Err(StoreError::Io),
        }
    }

    /// Append a sanitized JSONL audit record (`0600`, `fsync`).
    pub fn append_audit(&self, mut entry: AuditEntry, secrets: &[&str]) -> Result<(), StoreError> {
        entry.detail = sanitize_error_text(&entry.detail, secrets);
        let mut line = serde_json::to_string(&entry).map_err(|_| StoreError::Io)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.audit_path)
            .map_err(|_| StoreError::Io)?;
        file.write_all(line.as_bytes())
            .map_err(|_| StoreError::Io)?;
        file.sync_all().map_err(|_| StoreError::Io)?;
        Ok(())
    }

    /// Read all audit entries (primarily for tests and operator inspection).
    #[cfg(test)]
    pub fn read_audit_entries(&self) -> Result<Vec<AuditEntry>> {
        if !self.audit_path.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.audit_path)?;
        let mut out = Vec::new();
        for line in raw.lines() {
            if !line.trim().is_empty() {
                out.push(serde_json::from_str(line)?);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn claim_proposal_concurrent_writers_never_observe_partial_json() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(StateStore::open(tmp.path().to_path_buf()).unwrap());
        let threads_per_round = 12;

        for round in 0..24u32 {
            let proposal_id = format!("wfp-{round:032x}");
            let record = ProposalRecord {
                proposal_id: proposal_id.clone(),
                event_id: "a".repeat(64),
                repository: "voltagecloud/ghost-kitchen".into(),
                base_ref: "main".into(),
                base: "1".repeat(40),
                branch: "order-up/pa-d37c716d-d37c716d".into(),
                status: ProposalStatus::InProgress,
                pushed_head: None,
                pr_url: None,
                updated_at: 1_800_000_100,
            };
            let barrier = Arc::new(Barrier::new(threads_per_round));
            let mut handles = Vec::with_capacity(threads_per_round);

            for _ in 0..threads_per_round {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                let record = record.clone();
                handles.push(thread::spawn(move || {
                    barrier.wait();
                    store.claim_proposal(&record)
                }));
            }

            let mut claimed = 0usize;
            let mut existed = 0usize;
            for h in handles {
                match h.join().unwrap() {
                    Ok(()) => claimed += 1,
                    Err(StoreError::ProposalExists(existing)) => {
                        assert_eq!(*existing, record);
                        existed += 1;
                    }
                    Err(other) => {
                        panic!("unexpected error under concurrent claim_proposal: {other:?}")
                    }
                }
            }
            assert_eq!(claimed, 1, "round {round} must have exactly one winner");
            assert_eq!(
                existed,
                threads_per_round - 1,
                "round {round} losers must all observe complete ProposalExists"
            );
        }
    }
}
