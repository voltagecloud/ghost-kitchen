//! Durable single-project grants for a controller that owns a job attempt.
//!
//! Use a dedicated, persistent, controller-only directory per attempt. Sync
//! its parent after provisioning and keep it until delivery completes. Never
//! take its path or the expected binding from a producer or relay message.
//! Keep the signing key outside this directory. The filesystem must support
//! hard links and directory sync. Call from a blocking thread. On restart
//! use [`recover`] and check the entire recovered grant against the validated
//! event before recording an observation or issuing a receipt.

use super::{ScopeGrant, ScopeIds, MAX_GRANT_LIFETIME_SECS};
use nostr::hashes::{sha256::Hash as Sha256Hash, Hash};
use nostr::secp256k1::{schnorr::Signature, Message};
use nostr::{EventId, Keys, PublicKey, Url, SECP256K1};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use uuid::Uuid;

const RECORD: &str = "issued.json";
const LIMIT: u64 = 8192;

/// Trusted inputs from the controller and authenticated launch. Only the
/// producer key and NIP-JE scope belong in the wire grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Public key of the reporting harness.
    pub producer: PublicKey,
    /// Developer who authorized the chat session.
    pub chat_owner: PublicKey,
    /// Exact WebSocket endpoint without embedded credentials.
    pub relay: String,
    /// Developer namespace authenticated by the manager.
    pub namespace: String,
    /// Channel that contains the bound thread.
    pub channel_id: Uuid,
    /// First event of the bound thread.
    pub thread_root: EventId,
    /// Controller-side repository name in owner/repository form.
    pub repository: String,
    /// Numeric run attempt for accounting, distinct from the opaque scope ID.
    pub attempt_number: u32,
    /// Controller-minted identifiers for a single project.
    pub scope: ScopeIds,
}

/// Verified issuance. Reuse the same time anchor when recording a duplicate.
pub struct Issued {
    /// Authenticated launch and accounting fields.
    pub binding: Binding,
    /// Exact capability to deliver to the producer.
    pub grant: ScopeGrant,
    /// Original issuance time in Unix seconds.
    pub issued_at: u64,
}

/// Errors never include a grant, launch identifier or raw record.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Refused input before signing.
    #[error("invalid job launch binding or lifetime")]
    Invalid,
    /// The slot already belongs to a different binding.
    #[error("job grant does not match the expected attempt")]
    Mismatch,
    /// The controller must authorize a fresh launch.
    #[error("job grant is no longer valid")]
    Expired,
    /// The winning issuer sampled a later clock. Retry recovery with fresh time.
    #[error("job grant is not valid yet")]
    NotYetValid,
    /// The record could not be authenticated.
    #[error("invalid stored job grant")]
    Corrupt,
    /// The record or directory is accessible to other users.
    #[error("job grant storage must be private")]
    Permissions,
    /// The filesystem could not complete the operation.
    #[error("job grant storage unavailable")]
    Storage(#[from] io::Error),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    binding: Binding,
    issued_at: u64,
    tag: Vec<String>,
    signature: String,
}

impl Binding {
    fn validate(&self, owner: PublicKey) -> Result<(), Error> {
        self.scope.validate().map_err(|_| Error::Invalid)?;
        let relay = Url::parse(&self.relay).map_err(|_| Error::Invalid)?;
        if self.producer == owner
            || self.chat_owner == owner
            || self.producer == self.chat_owner
            || self.producer.xonly().is_err()
            || self.chat_owner.xonly().is_err()
            || self.channel_id.is_nil()
            || self.attempt_number == 0
            || !matches!(relay.scheme(), "ws" | "wss")
            || relay.host_str().is_none()
            || !relay.username().is_empty()
            || relay.password().is_some()
            || relay.query().is_some()
            || relay.fragment().is_some()
            || self.relay.len() > 2048
            || self.relay.chars().any(char::is_whitespace)
            || self.namespace.is_empty()
            || self.namespace.len() > 63
            || self.namespace.starts_with('-')
            || self.namespace.ends_with('-')
            || !self
                .namespace
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || self.repository.len() > 256
            || self.repository.split('/').count() != 2
            || !self.repository.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            })
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl Record {
    // The wire signature does not cover local routing and accounting data.
    fn message(&self) -> Result<Message, Error> {
        let bytes = serde_json::to_vec(&(
            "ghost-kitchen:job-issuance:v1",
            &self.binding,
            self.issued_at,
            &self.tag,
        ))
        .map_err(|_| Error::Corrupt)?;
        Ok(Message::from_digest(
            Sha256Hash::hash(&bytes).to_byte_array(),
        ))
    }

    fn verify(self, owner: PublicKey, expected: &Binding, now: u64) -> Result<Issued, Error> {
        let signature = self
            .signature
            .parse::<Signature>()
            .map_err(|_| Error::Corrupt)?;
        SECP256K1
            .verify_schnorr(
                &signature,
                &self.message()?,
                &owner.xonly().map_err(|_| Error::Invalid)?,
            )
            .map_err(|_| Error::Corrupt)?;
        if self.binding != *expected {
            return Err(Error::Mismatch);
        }
        let grant =
            ScopeGrant::from_tag(&self.tag, &self.binding.producer).map_err(|_| Error::Corrupt)?;
        if grant.owner != owner
            || grant.projects.len() != 1
            || grant.ids_for(&expected.scope.project).as_ref() != Some(&expected.scope)
            || grant.expires_at <= self.issued_at
            || grant.expires_at - self.issued_at > MAX_GRANT_LIFETIME_SECS
        {
            return Err(Error::Corrupt);
        }
        if self.issued_at > now {
            return Err(Error::NotYetValid);
        }
        grant.check_live(now).map_err(|_| Error::Expired)?;
        Ok(Issued {
            binding: self.binding,
            grant,
            issued_at: self.issued_at,
        })
    }
}

fn check_directory(dir: &Path) -> Result<u32, Error> {
    let metadata = dir.symlink_metadata()?;
    if !metadata.is_dir() || metadata.mode() & 0o777 != 0o700 {
        return Err(Error::Permissions);
    }
    Ok(metadata.uid())
}

/// Open a previously issued attempt. Missing or invalid state never grants
/// permission to mint a replacement. The receiver needs only the public key.
pub fn recover(
    dir: &Path,
    owner: PublicKey,
    expected: &Binding,
    now: u64,
) -> Result<Issued, Error> {
    expected.validate(owner)?;
    let uid = check_directory(dir)?;
    let path = dir.join(RECORD);
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(Error::Permissions);
    }
    let mut bytes = Vec::new();
    File::open(&path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(Error::Corrupt);
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| Error::Corrupt)?;
    let issued = record.verify(owner, expected, now)?;
    // Another issuer may have just installed the link and not yet synced it.
    File::open(dir)?.sync_all()?;
    Ok(issued)
}

/// Issue once before dispatch. Concurrent issuers recover the winning bytes.
/// A retry with the same binding keeps the original expiry and time anchor.
/// A different binding or expired grant requires a new attempt directory.
pub fn issue(
    dir: &Path,
    owner: &Keys,
    binding: &Binding,
    now: u64,
    lifetime: u64,
) -> Result<Issued, Error> {
    if !(1..=MAX_GRANT_LIFETIME_SECS).contains(&lifetime) {
        return Err(Error::Invalid);
    }
    let expires_at = now.checked_add(lifetime).ok_or(Error::Invalid)?;
    let uid = check_directory(dir)?;
    binding.validate(owner.public_key())?;
    let path = dir.join(RECORD);
    if path.try_exists()? {
        return recover(dir, owner.public_key(), binding, now);
    }
    let scope = &binding.scope;
    let grant = ScopeGrant::sign(
        owner,
        &binding.producer,
        (&scope.kitchen, &scope.run, &scope.session, &scope.attempt),
        &[&scope.project],
        expires_at,
    )
    .map_err(|_| Error::Invalid)?;
    let mut record = Record {
        binding: binding.clone(),
        issued_at: now,
        tag: grant.to_tag().map_err(|_| Error::Invalid)?.to_vec(),
        signature: String::new(),
    };
    record.signature = owner.sign_schnorr(&record.message()?).to_string();
    let bytes = serde_json::to_vec(&record).map_err(|_| Error::Invalid)?;
    if bytes.len() as u64 > LIMIT {
        return Err(Error::Invalid);
    }

    let temp = dir.join(format!(".issue-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let install = (|| {
        if file.metadata()?.uid() != uid {
            return Err(Error::Permissions);
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Never replace a grant another launcher already handed to a worker.
        match fs::hard_link(&temp, &path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(Error::Storage(e)),
        }
    })();
    fs::remove_file(&temp)?;
    install?;
    recover(dir, owner.public_key(), binding, now)
}

#[cfg(test)]
mod tests;
