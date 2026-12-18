//! Durable per-attempt grant issuance and recovery store.
//!
//! Each attempt occupies one deterministic `0700` slot directory under a
//! controller-private `0700` root. `issued.json` is written and verified
//! exclusively by [`buzz_sdk::job_events::issuance`]. A companion `binding.json`
//! holds the trusted expected [`issuance::Binding`] so the receiver can recover
//! a stored attempt without taking launch routing or accounting fields from the
//! relay or worker.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use buzz_sdk::job_events::{issuance, ScopeIds};
use nostr::{Keys, PublicKey};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const BINDING_FILE: &str = "binding.json";
const MAX_BINDING_BYTES: u64 = 8192;

/// Controller-private directory holding one `0700` slot per issued attempt.
#[derive(Debug, Clone)]
pub struct GrantStore {
    root: PathBuf,
}

impl GrantStore {
    /// Open an existing `0700` state directory, or create it with `0700`
    /// permissions if missing. Refuses symlinks and non-private permissions.
    pub fn open_or_create(root: impl Into<PathBuf>) -> Result<Self, issuance::Error> {
        let root = root.into();
        match root.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&root)?;
                if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
                    let _ = File::open(parent).and_then(|f| f.sync_all());
                }
            }
            Err(err) => return Err(err.into()),
        }
        check_private_dir(&root)?;
        Ok(Self { root })
    }

    /// Open an existing `0700` state directory without creating it.
    pub fn open_existing(root: impl Into<PathBuf>) -> Result<Self, issuance::Error> {
        let root = root.into();
        check_private_dir(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Deterministic slot directory name for `(controller, producer, scope)`.
    pub fn slot_id(
        owner: PublicKey,
        producer: PublicKey,
        scope: &ScopeIds,
    ) -> Result<String, issuance::Error> {
        let bytes = serde_json::to_vec(&(
            "ghost-kitchen:job-slot:v1",
            owner.to_hex(),
            producer.to_hex(),
            scope,
        ))
        .map_err(|_| issuance::Error::Invalid)?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    /// Path to the deterministic slot directory for `(owner, producer, scope)`.
    pub fn slot_dir(
        &self,
        owner: PublicKey,
        producer: PublicKey,
        scope: &ScopeIds,
    ) -> Result<PathBuf, issuance::Error> {
        Ok(self.root.join(Self::slot_id(owner, producer, scope)?))
    }

    /// Issue once and persist both `issued.json` (signed by `owner`) and
    /// `binding.json` before dispatch. Re-issuing an identical live binding
    /// recovers the exact original grant and time anchor; a conflicting
    /// binding fails closed with [`issuance::Error::Mismatch`].
    pub fn issue(
        &self,
        owner: &Keys,
        binding: &issuance::Binding,
        now: u64,
        lifetime_secs: u64,
    ) -> Result<(String, issuance::Issued), issuance::Error> {
        check_private_dir(&self.root)?;
        let slot_id = Self::slot_id(owner.public_key(), binding.producer, &binding.scope)?;
        let slot_dir = self.root.join(&slot_id);
        match DirBuilder::new().mode(0o700).create(&slot_dir) {
            Ok(()) => {
                File::open(&self.root)?.sync_all()?;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                check_private_dir(&slot_dir)?;
            }
            Err(err) => return Err(err.into()),
        }

        let issued = issuance::issue(&slot_dir, owner, binding, now, lifetime_secs)?;
        persist_binding_once(&slot_dir, binding)?;
        File::open(&slot_dir)?.sync_all()?;
        Ok((slot_id, issued))
    }

    /// Recover a previously issued, live grant for an incoming observation.
    ///
    /// Missing, corrupt, mismatched, expired, or non-private state always fails
    /// closed without repairing or replacing any file.
    pub fn recover_for_scope(
        &self,
        owner: PublicKey,
        producer: PublicKey,
        scope: &ScopeIds,
        now: u64,
    ) -> Result<issuance::Issued, issuance::Error> {
        let root_uid = check_private_dir(&self.root)?;
        let slot_dir = self.slot_dir(owner, producer, scope)?;
        let slot_uid = check_private_dir(&slot_dir)?;
        if slot_uid != root_uid {
            return Err(issuance::Error::Permissions);
        }
        let binding = read_binding(&slot_dir, slot_uid)?;
        if binding.producer != producer || binding.scope != *scope {
            return Err(issuance::Error::Mismatch);
        }
        issuance::recover(&slot_dir, owner, &binding, now)
    }
}

fn check_private_dir(dir: &Path) -> Result<u32, issuance::Error> {
    let meta = dir.symlink_metadata()?;
    // Kubernetes fsGroup volumes propagate the setgid bit (0o2000) onto
    // subdirectories while keeping group/other permissions 0 (0o2700). Reject
    // any group/other access, setuid (0o4000), or sticky (0o1000) bits.
    if !meta.is_dir() || meta.mode() & 0o5777 != 0o700 {
        return Err(issuance::Error::Permissions);
    }
    Ok(meta.uid())
}

fn read_binding(slot_dir: &Path, expected_uid: u32) -> Result<issuance::Binding, issuance::Error> {
    let path = slot_dir.join(BINDING_FILE);
    let lmeta = path.symlink_metadata()?;
    if !lmeta.is_file() || lmeta.uid() != expected_uid || lmeta.mode() & 0o7777 != 0o600 {
        return Err(issuance::Error::Permissions);
    }
    let file = File::open(&path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file()
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
        || fmeta.uid() != expected_uid
        || fmeta.mode() & 0o7777 != 0o600
    {
        return Err(issuance::Error::Permissions);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BINDING_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BINDING_BYTES {
        return Err(issuance::Error::Corrupt);
    }
    serde_json::from_slice(&bytes).map_err(|_| issuance::Error::Corrupt)
}

fn persist_binding_once(
    slot_dir: &Path,
    binding: &issuance::Binding,
) -> Result<(), issuance::Error> {
    let uid = check_private_dir(slot_dir)?;
    let path = slot_dir.join(BINDING_FILE);
    if path.symlink_metadata().is_ok() {
        let existing = read_binding(slot_dir, uid)?;
        if existing != *binding {
            return Err(issuance::Error::Mismatch);
        }
        return Ok(());
    }
    let bytes = serde_json::to_vec(binding).map_err(|_| issuance::Error::Invalid)?;
    let tmp = slot_dir.join(format!(".binding-{}.tmp", Uuid::new_v4()));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let fmeta = file.metadata()?;
        if fmeta.uid() != uid || fmeta.mode() & 0o7777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "binding temp file permissions",
            ));
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    let link_res = fs::hard_link(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let existing = read_binding(slot_dir, uid)?;
            if existing != *binding {
                return Err(issuance::Error::Mismatch);
            }
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn check_private_dir_accepts_fsgroup_setgid_02700_and_rejects_group_or_world_bits() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("slot");
        fs::create_dir(&dir).unwrap();

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_private_dir(&dir).is_ok());

        // Kubernetes fsGroup volumes propagate setgid (0o2700) on subdirs.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o2700)).unwrap();
        assert!(check_private_dir(&dir).is_ok());

        for bad in [0o750, 0o770, 0o705, 0o2750, 0o1700] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(bad)).unwrap();
            assert!(
                matches!(check_private_dir(&dir), Err(issuance::Error::Permissions)),
                "mode {bad:o} should be refused"
            );
        }
    }
}
