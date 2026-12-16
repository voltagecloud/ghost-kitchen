//! Crash-safe at-most-once reservations for signed peer completions.
//!
//! ACP does not provide an idempotency key for session/prompt. Once a
//! reservation has committed, recovery cannot distinguish a stopped sender
//! from an accepted prompt whose acknowledgement was lost. Keep the receipt
//! in both cases and leave a traceable ambiguity instead of repeating a wake.
//!
//! The same store, in its own file, holds the deny-only gate's handoff-return
//! claims (`claim_return`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

use super::Error;

/// Bound on unexpired receipts across all senders. The per-sender bound
/// keeps one sender from reaching it.
pub(super) const MAX_RECEIPTS: usize = 4096;
/// Bound on unexpired receipts and queued admissions from one sender. A
/// sender that reaches it is refused at ingress, so its completions cannot
/// fill the shared bound and starve other senders or the owner's events.
pub(super) const MAX_RECEIPTS_PER_SENDER: usize = 256;
const MAX_BYTES: u64 = 1024 * 1024;

/// The sender part of a `sender/request/parent` wake key.
pub(super) fn sender(key: &str) -> &str {
    key.split_once('/').map_or(key, |(sender, _)| sender)
}

/// Unexpired keys in `keys` from the same sender as `key`.
pub(super) fn same_sender<'a, V>(
    keys: &'a BTreeMap<String, V>,
    key: &str,
) -> impl Iterator<Item = &'a String> {
    let prefix = format!("{}/", sender(key));
    keys.range(prefix.clone()..)
        .map(|(key, _)| key)
        .take_while(move |key| key.starts_with(&prefix))
}

/// The receipt state for one wake key.
pub(super) struct Lookup {
    /// `None` when no receipt exists, otherwise whether it was acknowledged.
    pub(super) acknowledged: Option<bool>,
    /// Unexpired receipt keys from the same sender, including `key` itself.
    pub(super) sender_keys: BTreeSet<String>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct Receipt {
    expires: u64,
    acknowledged: bool,
    /// For a handoff-return claim, the token of the attempt that took it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claim: Option<String>,
}

/// How a store write that did not complete ended.
pub(crate) enum Unwritten<T> {
    /// Nothing was published: every reader still sees the earlier state.
    Unpublished,
    /// The new state replaced the file, so every process reads it, but the
    /// directory sync after the rename failed.
    Unsynced(T),
}

/// Sync `directory` so a rename into it is durable.
pub(crate) fn sync_directory(directory: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

/// One locked read-modify-write of the store at `path`. `clock` is read
/// after the lock is held; `update` gets the receipts, whether the file
/// existed, and that time. The rename is the commit point: a failure before
/// it publishes nothing, and a failure after it is [`Unwritten::Unsynced`].
fn transact<T>(
    path: &Path,
    clock: impl FnOnce() -> u64,
    sync: fn(&Path) -> std::io::Result<()>,
    update: impl FnOnce(&mut BTreeMap<String, Receipt>, bool, u64) -> Result<(T, bool), Error>,
) -> Result<T, Unwritten<T>> {
    let directory = path.parent().ok_or(Unwritten::Unpublished)?;
    std::fs::create_dir_all(directory).map_err(|_| Unwritten::Unpublished)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|_| Unwritten::Unpublished)?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|_| Unwritten::Unpublished)?;
    let now = clock();
    let mut recorded = BTreeMap::new();
    let mut migrated = false;
    let mut existed = false;
    match File::open(path) {
        Ok(file) => {
            existed = true;
            let mut raw = Vec::new();
            file.take(MAX_BYTES + 1)
                .read_to_end(&mut raw)
                .map_err(|_| Unwritten::Unpublished)?;
            if raw.len() as u64 > MAX_BYTES {
                return Err(Unwritten::Unpublished);
            }
            recorded = match serde_json::from_slice(&raw) {
                Ok(receipts) => receipts,
                Err(_) => {
                    let legacy: BTreeSet<String> =
                        serde_json::from_slice(&raw).map_err(|_| Unwritten::Unpublished)?;
                    migrated = true;
                    legacy
                        .into_iter()
                        .map(|key| {
                            (
                                key,
                                Receipt {
                                    expires: now.saturating_add(
                                        buzz_sdk::sharing::budget::LIFETIME_SECONDS + 60,
                                    ),
                                    acknowledged: false,
                                    claim: None,
                                },
                            )
                        })
                        .collect()
                }
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Unwritten::Unpublished),
    }
    let before = recorded.len();
    recorded.retain(|_, receipt| now < receipt.expires);
    let pruned = before != recorded.len();
    let (result, changed) =
        update(&mut recorded, existed, now).map_err(|_| Unwritten::Unpublished)?;
    if recorded.len() > MAX_RECEIPTS {
        return Err(Unwritten::Unpublished);
    }
    if migrated || pruned || changed {
        let mut file =
            tempfile::NamedTempFile::new_in(directory).map_err(|_| Unwritten::Unpublished)?;
        serde_json::to_writer(&mut file, &recorded).map_err(|_| Unwritten::Unpublished)?;
        file.flush().map_err(|_| Unwritten::Unpublished)?;
        file.as_file()
            .sync_all()
            .map_err(|_| Unwritten::Unpublished)?;
        file.persist(path).map_err(|_| Unwritten::Unpublished)?;
        if sync(directory).is_err() {
            return Err(Unwritten::Unsynced(result));
        }
    }
    Ok(result)
}

/// The wake receipts' read-modify-write: any failure is an error, as before.
fn with_receipts<T>(
    path: &Path,
    now: u64,
    update: impl FnOnce(&mut BTreeMap<String, Receipt>) -> Result<(T, bool), Error>,
) -> Result<T, Error> {
    transact(
        path,
        || now,
        sync_directory,
        |recorded, _, _| update(recorded),
    )
    .map_err(|_| Error)
}

/// The key that records since when a handoff-return store is complete.
const SINCE: &str = "!since";
/// The prefix of the key that records a restore this store has adopted.
const RESTORED: &str = "!restored:";

/// The outcome of a handoff-return claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReturnClaim {
    /// This call claimed the handoff: dispatch the return.
    Claimed,
    /// The handoff was already claimed.
    Duplicate,
    /// The handoff expired by the time the store was locked.
    Expired,
    /// The handoff predates this store, or was sent in the second it was
    /// created, so an earlier, lost store may have claimed it.
    Unknown,
}

/// When the store does not exist yet, create it and record that it is
/// complete only from now: an earlier store may be lost.
fn mark_since(recorded: &mut BTreeMap<String, Receipt>, existed: bool, now: u64) -> bool {
    if existed {
        return false;
    }
    restart_since(recorded, now);
    true
}

/// Record that the store is complete only from `now`, keeping its claims.
fn restart_since(recorded: &mut BTreeMap<String, Receipt>, now: u64) {
    recorded.insert(
        SINCE.to_owned(),
        Receipt {
            expires: now.saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS),
            acknowledged: false,
            claim: None,
        },
    );
}

/// Open the handoff-return store at `path` when a harness starts. A missing
/// store starts complete from now, so a handoff sent before then is
/// [`ReturnClaim::Unknown`] rather than admitted twice. `restored` names the
/// checkpoint this workspace was restored from. A snapshot may predate claims
/// that a lost session made, so the first start after each restore keeps the
/// snapshot's claims but is complete only from now; a later start from the
/// same restore (its key already recorded) changes nothing.
pub(crate) fn open_returns(
    path: &Path,
    restored: Option<&str>,
    clock: impl FnOnce() -> u64,
    sync: fn(&Path) -> std::io::Result<()>,
) -> Result<(), Error> {
    match transact(path, clock, sync, |recorded, existed, now| {
        let mut changed = mark_since(recorded, existed, now);
        if let Some(key) = restored {
            let key = format!("{RESTORED}{key}");
            if !recorded.contains_key(&key) {
                restart_since(recorded, now);
                recorded.insert(
                    key,
                    Receipt {
                        expires: now.saturating_add(buzz_sdk::sharing::budget::LIFETIME_SECONDS),
                        acknowledged: false,
                        claim: None,
                    },
                );
                changed = true;
            }
        }
        Ok(((), changed))
    }) {
        Ok(()) | Err(Unwritten::Unsynced(())) => Ok(()),
        Err(Unwritten::Unpublished) => Err(Error),
    }
}

/// Claim the one return to the handoff `handoff`, sent at `sent` and expiring
/// at `expires`, for the attempt `token`, in one locked transaction that reads
/// `clock` under the lock. Any failure, including a directory sync that fails
/// after the claim was renamed into place, is `Err`: the caller then asks
/// [`claim_holder`] whether `token` holds the claim.
pub(crate) fn claim_return(
    path: &Path,
    handoff: &str,
    token: &str,
    sent: u64,
    expires: u64,
    clock: impl FnOnce() -> u64,
    sync: fn(&Path) -> std::io::Result<()>,
) -> Result<ReturnClaim, Error> {
    transact(path, clock, sync, |recorded, existed, now| {
        let marked = mark_since(recorded, existed, now);
        if now >= expires {
            return Ok((ReturnClaim::Expired, marked));
        }
        let since = recorded.get(SINCE).map_or(0, |since| {
            since
                .expires
                .saturating_sub(buzz_sdk::sharing::budget::LIFETIME_SECONDS)
        });
        // A recorded claim settles it, even for a handoff from before the
        // store's boundary.
        if recorded.contains_key(handoff) {
            return Ok((ReturnClaim::Duplicate, marked));
        }
        // The boundary second itself is incomplete: an earlier store, or a
        // session lost after the restored snapshot, may have claimed a handoff
        // sent in it.
        if since > 0 && sent <= since {
            return Ok((ReturnClaim::Unknown, marked));
        }
        recorded.insert(
            handoff.to_owned(),
            Receipt {
                expires,
                acknowledged: false,
                claim: Some(token.to_owned()),
            },
        );
        Ok((ReturnClaim::Claimed, true))
    })
    .map_err(|_| Error)
}

/// The token of the attempt that holds the claim on `handoff`, if any.
pub(crate) fn claim_holder(
    path: &Path,
    handoff: &str,
    clock: impl FnOnce() -> u64,
    sync: fn(&Path) -> std::io::Result<()>,
) -> Result<Option<String>, Error> {
    match transact(path, clock, sync, |recorded, _, _| {
        Ok((recorded.get(handoff).and_then(|r| r.claim.clone()), false))
    }) {
        Ok(holder) | Err(Unwritten::Unsynced(holder)) => Ok(holder),
        Err(Unwritten::Unpublished) => Err(Error),
    }
}

pub(super) fn reserve(path: &Path, wakes: &[(String, u64)], now: u64) -> Result<bool, Error> {
    with_receipts(path, now, |recorded| {
        if wakes
            .iter()
            .any(|(key, expires)| *expires <= now || recorded.contains_key(key))
        {
            return Ok((false, false));
        }
        for (key, expires) in wakes {
            recorded.insert(
                key.clone(),
                Receipt {
                    expires: *expires,
                    acknowledged: false,
                    claim: None,
                },
            );
        }
        Ok((true, !wakes.is_empty()))
    })
}

pub(super) fn lookup(path: &Path, key: &str, now: u64) -> Result<Lookup, Error> {
    with_receipts(path, now, |recorded| {
        Ok((
            Lookup {
                acknowledged: recorded.get(key).map(|v| v.acknowledged),
                sender_keys: same_sender(recorded, key).cloned().collect(),
            },
            false,
        ))
    })
}

pub(super) fn acknowledge(path: &Path, keys: &[String], now: u64) -> Result<(), Error> {
    with_receipts(path, now, |recorded| {
        for key in keys {
            if let Some(receipt) = recorded.get_mut(key) {
                receipt.acknowledged = true;
            }
        }
        Ok(((), !keys.is_empty()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_and_ambiguous_dispatch_do_not_reserve_a_second_wake() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts.json");
        let first = String::from("first");
        let second = String::from("second");
        assert!(reserve(&path, &[(first.clone(), 10)], 1).unwrap());
        assert!(!reserve(&path, &[(first, 10), (second.clone(), 10)], 2).unwrap());
        assert_eq!(lookup(&path, &second, 2).unwrap().acknowledged, None);
        assert!(reserve(&path, &[(second.clone(), 10)], 2).unwrap());
        assert_eq!(lookup(&path, &second, 3).unwrap().acknowledged, Some(false));
        acknowledge(&path, std::slice::from_ref(&second), 3).unwrap();
        assert_eq!(lookup(&path, &second, 4).unwrap().acknowledged, Some(true));
        assert!(!reserve(&path, &[(second.clone(), 10)], 4).unwrap());
        assert_eq!(lookup(&path, &second, 10).unwrap().acknowledged, None);
        assert!(!reserve(&path, &[(second, 10)], 10).unwrap());
    }

    #[test]
    fn lookup_lists_only_the_same_senders_unexpired_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts.json");
        let wakes = [
            ("alice/r/1".to_owned(), 10),
            ("alice/r/2".to_owned(), 5),
            ("alicex/r/1".to_owned(), 10),
            ("bob/r/1".to_owned(), 10),
        ];
        assert!(reserve(&path, &wakes, 1).unwrap());
        let found = lookup(&path, "alice/r/3", 6).unwrap();
        assert_eq!(found.acknowledged, None);
        assert_eq!(
            found.sender_keys.into_iter().collect::<Vec<_>>(),
            ["alice/r/1"]
        );
    }

    #[test]
    fn damaged_state_never_reopens_admission() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts.json");
        std::fs::write(&path, b"incomplete").unwrap();
        assert!(reserve(&path, &[("event".into(), 10)], 1).is_err());
    }
}
