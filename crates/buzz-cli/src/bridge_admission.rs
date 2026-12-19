//! One kernel-held lease per starting or running ACP bridge. The files are
//! permanent: unlinking a locked inode would create a second admission pool.
use crate::error::CliError;
use fs2::FileExt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Default bridge lease count. High enough that host memory, not a fixed
/// software cap, bounds concurrent bridges. `BUZZ_MAX_BRIDGES` overrides it;
/// the Paseo daemon reads the same variable (`bridge-capacity.mjs`).
const DEFAULT_LIMIT: usize = 10_000;

fn limit() -> usize {
    std::env::var("BUZZ_MAX_BRIDGES")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_LIMIT)
}

fn directory() -> Result<PathBuf, CliError> {
    dirs::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".buzz-bridge-slots"))
        .ok_or_else(|| {
            CliError::Other("bridge admission requires an absolute home directory".into())
        })
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
    }
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("not an admission file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("unexpected admission file link"));
        }
    }
    Ok(file)
}

// Serialize short scans so a capacity probe never steals the final slot.
// Never hold the gate while running a bridge or waiting for capacity.
fn gate(dir: &Path) -> io::Result<File> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => {}
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists && dir.symlink_metadata()?.is_dir() => {}
        Err(err) => return Err(err),
    }
    let file = open(&dir.join("gate"))?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
}

fn slot(dir: &Path, index: usize) -> io::Result<Option<File>> {
    let file = open(&dir.join(index.to_string()))?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

fn acquire(dir: &Path, limit: usize) -> io::Result<Option<File>> {
    let mut gate = gate(dir)?;
    for i in 0..limit {
        if let Some(lease) = slot(dir, i)? {
            return Ok(Some(lease));
        }
    }
    // Paseo can hide the cause of a failed import. Remember contention even
    // if a slot frees before the watcher rechecks. No session identifiers.
    gate.write_all(Uuid::new_v4().as_bytes())?;
    Ok(None)
}

fn snapshot(dir: &Path, limit: usize) -> io::Result<(usize, Uuid)> {
    let mut gate = gate(dir)?;
    let mut generation = [0; 16];
    if gate.metadata()?.len() != 0 {
        gate.read_exact(&mut generation)?;
    }
    // Slot files are created lazily from index 0 upward, so a missing file
    // is a free slot: never create thousands of files just to count them.
    let mut free = 0;
    for i in 0..limit {
        match dir.join(i.to_string()).symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => free += 1,
            Err(err) => return Err(err),
            Ok(_) => free += usize::from(slot(dir, i)?.is_some()),
        }
    }
    Ok((free, Uuid::from_bytes(generation)))
}

fn unavailable(err: io::Error) -> CliError {
    CliError::Other(format!(
        "cannot verify local bridge capacity: {}",
        err.kind()
    ))
}

pub(crate) fn admit() -> Result<File, CliError> {
    let limit = limit();
    acquire(&directory()?, limit)
        .map_err(unavailable)?
        .ok_or_else(|| {
            CliError::Other(format!(
                "all {limit} Buzz bridges are in use; retry when a bridge exits"
            ))
        })
}

pub(crate) fn report() -> Result<(), CliError> {
    let limit = limit();
    let (free, contention) = snapshot(&directory()?, limit).map_err(unavailable)?;
    println!(
        "{}",
        serde_json::json!({"limit": limit, "free": free, "contention": contention})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    const LIMIT: usize = 40;

    #[test]
    fn final_slot_is_atomic_and_closed_history_does_not_reserve_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        let leases: Vec<_> = (0..39)
            .map(|_| acquire(dir, LIMIT).unwrap().unwrap())
            .collect();
        let (free, generation) = snapshot(dir, LIMIT).unwrap();
        assert_eq!(free, 1);
        let barrier = Arc::new(Barrier::new(8));
        let winners = std::thread::scope(|scope| {
            let contenders: Vec<_> = (0..8)
                .map(|_| {
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        acquire(dir, LIMIT).unwrap()
                    })
                })
                .collect();
            contenders
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(snapshot(dir, LIMIT).unwrap().0, 0);
        drop(winners);
        let (free, later) = snapshot(dir, LIMIT).unwrap();
        assert_eq!(free, 1);
        assert_ne!(later, generation);
        drop(leases);
        assert_eq!(snapshot(dir, LIMIT).unwrap().0, LIMIT);
    }

    #[test]
    fn default_limit_is_high_and_missing_slots_count_free_without_creating_files() {
        const _: () = assert!(DEFAULT_LIMIT >= 10_000);
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        let _held: Vec<_> = (0..3)
            .map(|_| acquire(dir, DEFAULT_LIMIT).unwrap().unwrap())
            .collect();
        assert_eq!(snapshot(dir, DEFAULT_LIMIT).unwrap().0, DEFAULT_LIMIT - 3);
        // Only the three leases and the gate exist on disk.
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 4);
    }

    #[test]
    fn lock_io_errors_fail_closed() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        std::fs::create_dir(dir.join("0")).unwrap();
        assert!(acquire(dir, LIMIT).is_err());
        assert!(snapshot(dir, LIMIT).is_err());
    }
}
