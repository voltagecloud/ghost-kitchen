//! Bounded local cache for immutable Git pack/index pairs.
//!
//! Object storage remains the durable source of truth. Cache entries are
//! content-addressed by the verified pack digest and stay owned by their unique
//! per-generation `TempDir` from staging through publication and eviction.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tempfile::Builder;

use super::hydrate::{get_verified_limited, install_or_generate_idx, HydrateError};
use super::store::GitStore;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const STALE_SESSION_AGE: Duration = Duration::from_secs(10 * 60);

/// Owns the unique per-generation [`tempfile::TempDir`] inside the process-local
/// cache session. Explicit async removal avoids blocking Tokio workers on
/// eviction, while cancelled or abandoned drops still clean up the unique
/// directory without ever racing another generation of the same digest.
#[derive(Debug)]
struct OwnedPackDir {
    dir: Option<tempfile::TempDir>,
}

impl OwnedPackDir {
    fn from_tempdir(dir: tempfile::TempDir) -> Self {
        Self { dir: Some(dir) }
    }

    async fn remove_async(&mut self) {
        if let Some(dir) = self.dir.take() {
            let path = dir.keep();
            let _ = tokio::fs::remove_dir_all(&path).await;
        }
    }
}

impl Drop for OwnedPackDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let path = dir.keep();
                handle.spawn(async move {
                    let _ = tokio::fs::remove_dir_all(&path).await;
                });
            }
        }
    }
}

#[derive(Debug)]
struct CachedPack {
    pack_path: PathBuf,
    idx_path: PathBuf,
    pack_bytes: u64,
    total_bytes: u64,
    bypass: bool,
    /// Owns the unique `TempDir` for both cached generations and over-capacity
    /// bypasses so cancellation, eviction, and repopulation never orphan or
    /// race directories.
    dir: OwnedPackDir,
}

#[cfg(test)]
impl CachedPack {
    async fn from_tempdir(dir: tempfile::TempDir, digest: &str) -> Option<Self> {
        let pack_path = dir.path().join(format!("pack-{digest}.pack"));
        let idx_path = dir.path().join(format!("pack-{digest}.idx"));
        let pack_bytes = regular_file_len(&pack_path).await?;
        let idx_bytes = regular_file_len(&idx_path).await?;
        Some(Self {
            pack_path,
            idx_path,
            pack_bytes,
            total_bytes: pack_bytes.saturating_add(idx_bytes),
            bypass: false,
            dir: OwnedPackDir::from_tempdir(dir),
        })
    }
}

struct CacheRecord {
    entry: Arc<CachedPack>,
    last_used: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CacheRecord>,
    total_bytes: u64,
    tick: u64,
}

/// Process-local, byte-bounded cache of immutable pack/index pairs.
pub struct GitPackCache {
    _session_dir: tempfile::TempDir,
    heartbeat_task: Option<tokio::task::JoinHandle<()>>,
    root: PathBuf,
    max_bytes: u64,
    population_semaphore: tokio::sync::Semaphore,
    state: Mutex<CacheState>,
    flights: DashMap<String, Arc<PopulationFlight>>,
}

struct PopulationFlight {
    lock: tokio::sync::Mutex<()>,
    participants: AtomicUsize,
}

struct FlightParticipant<'a> {
    cache: &'a GitPackCache,
    digest: &'a str,
    flight: Arc<PopulationFlight>,
}

struct PopulationPermit<'a> {
    _permit: tokio::sync::SemaphorePermit<'a>,
}

impl Drop for PopulationPermit<'_> {
    fn drop(&mut self) {
        metrics::gauge!("buzz_git_pack_cache_populations_active").decrement(1.0);
    }
}

impl Drop for FlightParticipant<'_> {
    fn drop(&mut self) {
        if self.flight.participants.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.cache.remove_flight(self.digest, &self.flight);
        }
    }
}

impl GitPackCache {
    /// Create an isolated process-lifetime cache beneath `cache_parent`.
    pub fn new(
        cache_parent: &Path,
        max_bytes: u64,
        max_concurrent_populations: usize,
    ) -> Result<Self, String> {
        if max_concurrent_populations == 0 {
            return Err("git pack cache population concurrency must be positive".to_string());
        }
        std::fs::create_dir_all(cache_parent)
            .map_err(|error| format!("create git pack cache {cache_parent:?}: {error}"))?;
        if std::fs::symlink_metadata(cache_parent)
            .map_err(|error| format!("stat git pack cache {cache_parent:?}: {error}"))?
            .file_type()
            .is_symlink()
        {
            return Err(format!(
                "git pack cache path must not be a symlink: {cache_parent:?}"
            ));
        }
        cleanup_stale_sessions(cache_parent);
        let session_dir = Builder::new()
            .prefix("session-")
            .tempdir_in(cache_parent)
            .map_err(|error| format!("create git pack cache session: {error}"))?;
        let root = session_dir.path().to_path_buf();
        let heartbeat_path = root.join(".heartbeat");
        std::fs::write(&heartbeat_path, b"")
            .map_err(|error| format!("create git pack cache heartbeat: {error}"))?;
        let heartbeat_task = tokio::runtime::Handle::try_current().ok().map(|runtime| {
            runtime.spawn(async move {
                let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if tokio::fs::write(&heartbeat_path, b"").await.is_err() {
                        break;
                    }
                }
            })
        });
        let cache = Self {
            _session_dir: session_dir,
            heartbeat_task,
            root,
            max_bytes,
            population_semaphore: tokio::sync::Semaphore::new(max_concurrent_populations),
            state: Mutex::new(CacheState::default()),
            flights: DashMap::new(),
        };
        emit_size_metrics(&CacheState::default());
        Ok(cache)
    }

    /// Materialize one verified pack/index pair into a request workspace.
    ///
    /// Concurrent misses for the same digest share one population flight.
    pub async fn materialize_pack(
        &self,
        store: &GitStore,
        object_key: &str,
        digest: &str,
        destination: &Path,
        max_pack_bytes: u64,
    ) -> Result<u64, HydrateError> {
        validate_digest(digest)?;
        if let Some(entry) = self.lookup(digest) {
            metrics::counter!("buzz_git_pack_cache_lookups_total", "result" => "hit").increment(1);
            let pack_bytes = entry.pack_bytes;
            if let Ok(()) = install_entry(&entry, digest, destination).await {
                drop(entry);
                self.prune().await;
                return Ok(pack_bytes);
            }
            drop(entry);
            self.invalidate(digest).await;
        }

        let (flight, joined) = match self.flights.entry(digest.to_string()) {
            Entry::Occupied(entry) => {
                entry.get().participants.fetch_add(1, Ordering::Relaxed);
                (Arc::clone(entry.get()), true)
            }
            Entry::Vacant(entry) => {
                let flight = Arc::new(PopulationFlight {
                    lock: tokio::sync::Mutex::new(()),
                    participants: AtomicUsize::new(1),
                });
                entry.insert(Arc::clone(&flight));
                (flight, false)
            }
        };
        metrics::counter!(
            "buzz_git_pack_cache_lookups_total",
            "result" => if joined { "coalesced" } else { "miss" }
        )
        .increment(1);

        let flight_participant = FlightParticipant {
            cache: self,
            digest,
            flight: Arc::clone(&flight),
        };
        let guard = flight.lock.lock().await;
        let result = if let Some(entry) = self.lookup(digest) {
            install_entry(&entry, digest, destination)
                .await
                .map(|()| entry.pack_bytes)
        } else {
            let started_at = Instant::now();
            let populated = self
                .populate(store, object_key, digest, max_pack_bytes)
                .await;
            let outcome = match &populated {
                Ok(entry) if entry.bypass => "bypass",
                Ok(_) => "success",
                Err(_) => "error",
            };
            metrics::histogram!(
                "buzz_git_pack_cache_populate_seconds",
                "outcome" => outcome
            )
            .record(started_at.elapsed().as_secs_f64());
            match populated {
                Ok(entry) => install_entry(&entry, digest, destination)
                    .await
                    .map(|()| entry.pack_bytes),
                Err(error) => Err(error),
            }
        };
        drop(guard);
        drop(flight_participant);
        self.prune().await;
        result
    }

    fn lookup(&self, digest: &str) -> Option<Arc<CachedPack>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let next_tick = state.tick.saturating_add(1);
        state.tick = next_tick;
        let record = state.entries.get_mut(digest)?;
        record.last_used = next_tick;
        Some(Arc::clone(&record.entry))
    }

    async fn populate(
        &self,
        store: &GitStore,
        object_key: &str,
        digest: &str,
        max_pack_bytes: u64,
    ) -> Result<Arc<CachedPack>, HydrateError> {
        self.populate_with_publish_hook(store, object_key, digest, max_pack_bytes, || async {})
            .await
    }

    async fn populate_with_publish_hook<F, Fut>(
        &self,
        store: &GitStore,
        object_key: &str,
        digest: &str,
        max_pack_bytes: u64,
        before_publish: F,
    ) -> Result<Arc<CachedPack>, HydrateError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        let wait_started_at = Instant::now();
        let permit = self
            .population_semaphore
            .acquire()
            .await
            .map_err(|_| HydrateError::Hydrate("pack cache population closed".to_string()))?;
        metrics::histogram!("buzz_git_pack_cache_population_wait_seconds")
            .record(wait_started_at.elapsed().as_secs_f64());
        metrics::gauge!("buzz_git_pack_cache_populations_active").increment(1.0);
        let _population_permit = PopulationPermit { _permit: permit };
        let shard = self.root.join(&digest[..2]);
        tokio::fs::create_dir_all(&shard)
            .await
            .map_err(|error| HydrateError::Hydrate(format!("create pack cache shard: {error}")))?;
        let shard_for_temp = shard.clone();
        let prefix = format!("{digest}-");
        let staging = tokio::task::spawn_blocking(move || {
            Builder::new().prefix(&prefix).tempdir_in(&shard_for_temp)
        })
        .await
        .map_err(|error| HydrateError::Hydrate(format!("create pack cache staging task: {error}")))?
        .map_err(|error| {
            HydrateError::Hydrate(format!("create pack cache staging directory: {error}"))
        })?;
        let pack_path = staging.path().join(format!("pack-{digest}.pack"));
        let bytes = get_verified_limited(store, object_key, digest, max_pack_bytes).await?;
        let pack_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        tokio::fs::write(&pack_path, &bytes)
            .await
            .map_err(|error| HydrateError::Hydrate(format!("write cached pack: {error}")))?;
        drop(bytes);
        install_or_generate_idx(store, staging.path(), digest, &pack_path, max_pack_bytes).await?;
        let idx_path = pack_path.with_extension("idx");
        let idx_bytes = tokio::fs::metadata(&idx_path)
            .await
            .map_err(|error| HydrateError::Hydrate(format!("stat cached idx: {error}")))?
            .len();

        // Allow tests to cancel right at the publication boundary while
        // `staging` still owns the directory on disk.
        before_publish().await;

        // Synchronous publication with zero await points: ownership of the
        // unique staging `TempDir` transfers atomically into `CachedPack` (and
        // into the cache map when within budget), so cancellation at any point
        // can never orphan a directory or skip cache accounting.
        let total_bytes = pack_bytes.saturating_add(idx_bytes);
        if self.max_bytes == 0 || total_bytes > self.max_bytes {
            metrics::counter!("buzz_git_pack_cache_bypasses_total").increment(1);
            return Ok(Arc::new(CachedPack {
                pack_path,
                idx_path,
                pack_bytes,
                total_bytes,
                bypass: true,
                dir: OwnedPackDir::from_tempdir(staging),
            }));
        }

        let entry = Arc::new(CachedPack {
            pack_path,
            idx_path,
            pack_bytes,
            total_bytes,
            bypass: false,
            dir: OwnedPackDir::from_tempdir(staging),
        });
        self.insert(digest.to_string(), Arc::clone(&entry));
        Ok(entry)
    }

    fn insert(&self, digest: String, entry: Arc<CachedPack>) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.tick = state.tick.saturating_add(1);
        let last_used = state.tick;
        if let Some(previous) = state.entries.remove(&digest) {
            state.total_bytes = state.total_bytes.saturating_sub(previous.entry.total_bytes);
        }
        state.total_bytes = state.total_bytes.saturating_add(entry.total_bytes);
        state
            .entries
            .insert(digest, CacheRecord { entry, last_used });
        emit_size_metrics(&state);
    }

    async fn invalidate(&self, digest: &str) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let removed = state.entries.remove(digest);
            if let Some(record) = &removed {
                state.total_bytes = state.total_bytes.saturating_sub(record.entry.total_bytes);
            }
            emit_size_metrics(&state);
            removed
        };
        if let Some(record) = removed {
            if let Ok(mut entry) = Arc::try_unwrap(record.entry) {
                entry.dir.remove_async().await;
            }
        }
    }

    async fn prune(&self) {
        let mut removed = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            while state.total_bytes > self.max_bytes {
                let candidate = state
                    .entries
                    .iter()
                    .filter(|(_, record)| Arc::strong_count(&record.entry) == 1)
                    .min_by_key(|(_, record)| record.last_used)
                    .map(|(digest, _)| digest.clone());
                let Some(digest) = candidate else {
                    break;
                };
                if let Some(record) = state.entries.remove(&digest) {
                    state.total_bytes = state.total_bytes.saturating_sub(record.entry.total_bytes);
                    removed.push(record.entry);
                    metrics::counter!("buzz_git_pack_cache_evictions_total").increment(1);
                }
            }
            emit_size_metrics(&state);
        }
        for entry in removed {
            if let Ok(mut entry) = Arc::try_unwrap(entry) {
                entry.dir.remove_async().await;
            }
        }
    }

    fn remove_flight(&self, digest: &str, flight: &Arc<PopulationFlight>) {
        if let Entry::Occupied(entry) = self.flights.entry(digest.to_string()) {
            if Arc::ptr_eq(entry.get(), flight) && flight.participants.load(Ordering::Acquire) == 0
            {
                entry.remove();
            }
        }
    }

    #[cfg(test)]
    fn flight(&self, digest: &str) -> (Arc<PopulationFlight>, bool) {
        match self.flights.entry(digest.to_string()) {
            Entry::Occupied(entry) => {
                entry.get().participants.fetch_add(1, Ordering::Relaxed);
                (Arc::clone(entry.get()), true)
            }
            Entry::Vacant(entry) => {
                let flight = Arc::new(PopulationFlight {
                    lock: tokio::sync::Mutex::new(()),
                    participants: AtomicUsize::new(1),
                });
                entry.insert(Arc::clone(&flight));
                (flight, false)
            }
        }
    }
}

impl Drop for GitPackCache {
    fn drop(&mut self) {
        if let Some(task) = self.heartbeat_task.take() {
            task.abort();
        }
    }
}

async fn install_entry(
    entry: &CachedPack,
    digest: &str,
    destination: &Path,
) -> Result<(), HydrateError> {
    let destination_pack = destination.join(format!("pack-{digest}.pack"));
    let destination_idx = destination.join(format!("pack-{digest}.idx"));
    if tokio::fs::hard_link(&entry.pack_path, &destination_pack)
        .await
        .is_ok()
        && tokio::fs::hard_link(&entry.idx_path, &destination_idx)
            .await
            .is_ok()
    {
        return Ok(());
    }

    let _ = tokio::fs::remove_file(&destination_pack).await;
    let _ = tokio::fs::remove_file(&destination_idx).await;
    tokio::fs::copy(&entry.pack_path, &destination_pack)
        .await
        .map_err(|error| HydrateError::Hydrate(format!("copy cached pack: {error}")))?;
    if let Err(error) = tokio::fs::copy(&entry.idx_path, &destination_idx).await {
        let _ = tokio::fs::remove_file(&destination_pack).await;
        return Err(HydrateError::Hydrate(format!("copy cached idx: {error}")));
    }
    metrics::counter!("buzz_git_pack_cache_copy_fallbacks_total").increment(1);
    Ok(())
}

fn validate_digest(digest: &str) -> Result<(), HydrateError> {
    if digest.len() == 64
        && digest
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        Ok(())
    } else {
        Err(HydrateError::Hydrate(
            "pack cache digest is malformed".to_string(),
        ))
    }
}

#[cfg(test)]
async fn regular_file_len(path: &Path) -> Option<u64> {
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    metadata.file_type().is_file().then_some(metadata.len())
}

fn emit_size_metrics(state: &CacheState) {
    metrics::gauge!("buzz_git_pack_cache_bytes").set(state.total_bytes as f64);
    metrics::gauge!("buzz_git_pack_cache_entries").set(state.entries.len() as f64);
}

fn cleanup_stale_sessions(cache_parent: &Path) {
    cleanup_sessions_older_than(cache_parent, STALE_SESSION_AGE);
}

fn cleanup_sessions_older_than(cache_parent: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(cache_parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("session-")
            || !entry.file_type().is_ok_and(|file_type| file_type.is_dir())
        {
            continue;
        }
        let heartbeat = entry.path().join(".heartbeat");
        let modified = std::fs::symlink_metadata(&heartbeat)
            .or_else(|_| entry.metadata())
            .and_then(|metadata| metadata.modified());
        let stale = modified
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > max_age);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(character: char) -> String {
        std::iter::repeat_n(character, 64).collect()
    }

    fn write_entry(
        root: &Path,
        digest: &str,
        pack_bytes: usize,
        idx_bytes: usize,
    ) -> tempfile::TempDir {
        let shard = root.join(&digest[..2]);
        std::fs::create_dir_all(&shard).expect("shard");
        let dir = Builder::new()
            .prefix(&format!("{digest}-"))
            .tempdir_in(&shard)
            .expect("entry dir");
        std::fs::write(
            dir.path().join(format!("pack-{digest}.pack")),
            vec![1; pack_bytes],
        )
        .expect("pack");
        std::fs::write(
            dir.path().join(format!("pack-{digest}.idx")),
            vec![2; idx_bytes],
        )
        .expect("idx");
        dir
    }

    #[tokio::test]
    async fn entries_are_bounded_by_total_bytes() {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 8, 2).expect("cache");
        let first = digest('a');
        let second = digest('b');
        let first_dir = write_entry(&cache.root, &first, 6, 2);
        let second_dir = write_entry(&cache.root, &second, 6, 2);
        cache.insert(
            first.clone(),
            Arc::new(
                CachedPack::from_tempdir(first_dir, &first)
                    .await
                    .expect("first entry"),
            ),
        );
        cache.insert(
            second.clone(),
            Arc::new(
                CachedPack::from_tempdir(second_dir, &second)
                    .await
                    .expect("second entry"),
            ),
        );
        cache.prune().await;

        let state = cache.state.lock().expect("state");
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.total_bytes, 8);
    }

    #[test]
    fn cache_sessions_are_process_isolated() {
        let parent = tempfile::TempDir::new().expect("parent");
        let first = GitPackCache::new(parent.path(), 8, 2).expect("first");
        let second = GitPackCache::new(parent.path(), 8, 2).expect("second");

        assert_ne!(first.root, second.root);
        assert!(first.root.starts_with(parent.path()));
        assert!(second.root.starts_with(parent.path()));
    }

    #[test]
    fn abandoned_sessions_are_removed_after_grace_period() {
        let parent = tempfile::TempDir::new().expect("parent");
        let abandoned = parent.path().join("session-abandoned");
        std::fs::create_dir(&abandoned).expect("abandoned");
        std::fs::write(abandoned.join(".heartbeat"), b"").expect("heartbeat");
        std::thread::sleep(Duration::from_millis(2));

        cleanup_sessions_older_than(parent.path(), Duration::ZERO);

        assert!(!abandoned.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cache_parent_must_not_be_a_symlink() {
        let parent = tempfile::TempDir::new().expect("parent");
        let target = parent.path().join("target");
        let link = parent.path().join("link");
        std::fs::create_dir(&target).expect("target");
        std::os::unix::fs::symlink(&target, &link).expect("link");

        assert!(GitPackCache::new(&link, 8, 2).is_err());
    }

    #[test]
    fn cache_digest_cannot_escape_cache_root() {
        for digest in ["../pack", "/absolute", "g", &"a".repeat(63)] {
            assert!(validate_digest(digest).is_err(), "{digest:?}");
        }
        assert!(validate_digest(&"a".repeat(64)).is_ok());
    }

    #[tokio::test]
    async fn concurrent_digest_requests_share_one_flight() {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 1024, 2).expect("cache");
        let digest = digest('c');
        let (leader, joined) = cache.flight(&digest);
        assert!(!joined);
        let leader_participant = FlightParticipant {
            cache: &cache,
            digest: &digest,
            flight: Arc::clone(&leader),
        };
        let leader_guard = leader.lock.lock().await;

        let (waiter, joined) = cache.flight(&digest);
        assert!(joined);
        assert!(Arc::ptr_eq(&leader, &waiter));
        let waiter_participant = FlightParticipant {
            cache: &cache,
            digest: &digest,
            flight: Arc::clone(&waiter),
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), waiter.lock.lock())
                .await
                .is_err()
        );

        drop(leader_guard);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter.lock.lock())
                .await
                .is_ok()
        );
        drop(waiter_participant);
        assert!(cache.flights.contains_key(&digest));
        drop(leader_participant);
        assert!(!cache.flights.contains_key(&digest));
    }

    #[tokio::test]
    async fn cancelled_waiter_keeps_active_flight_registered() {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 1024, 2).expect("cache");
        let digest = digest('e');
        let (leader, _) = cache.flight(&digest);
        let leader_participant = FlightParticipant {
            cache: &cache,
            digest: &digest,
            flight: Arc::clone(&leader),
        };
        let leader_guard = leader.lock.lock().await;
        let (waiter, joined) = cache.flight(&digest);
        assert!(joined);
        let waiter_participant = FlightParticipant {
            cache: &cache,
            digest: &digest,
            flight: waiter,
        };

        drop(waiter_participant);
        assert!(cache.flights.contains_key(&digest));

        drop(leader_guard);
        drop(leader_participant);
        assert!(!cache.flights.contains_key(&digest));
    }

    #[tokio::test]
    async fn cached_pair_is_linked_into_request_workspace() {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 1024, 2).expect("cache");
        let digest = digest('d');
        let source = write_entry(&cache.root, &digest, 3, 2);
        let source_path = source.path().to_path_buf();
        cache.insert(
            digest.clone(),
            Arc::new(
                CachedPack::from_tempdir(source, &digest)
                    .await
                    .expect("entry"),
            ),
        );
        let entry = cache.lookup(&digest).expect("entry");
        let destination = tempfile::TempDir::new().expect("destination");

        install_entry(&entry, &digest, destination.path())
            .await
            .expect("install");

        assert_eq!(
            std::fs::read(destination.path().join(format!("pack-{digest}.pack")))
                .expect("installed pack"),
            vec![1; 3]
        );
        assert!(source_path.is_dir());
    }

    #[tokio::test]
    async fn interleaved_eviction_and_repopulation_uses_distinct_generation_dirs() {
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 16, 2).expect("cache");
        let digest = digest('f');
        let shard = cache.root.join(&digest[..2]);
        std::fs::create_dir_all(&shard).unwrap();

        // Publish generation 1 and hold a live reader handle to it.
        let gen1 = Builder::new()
            .prefix(&format!("{digest}-"))
            .tempdir_in(&shard)
            .unwrap();
        let gen1_path = gen1.path().to_path_buf();
        std::fs::write(gen1_path.join(format!("pack-{digest}.pack")), vec![1; 6]).unwrap();
        std::fs::write(gen1_path.join(format!("pack-{digest}.idx")), vec![2; 2]).unwrap();
        cache.insert(
            digest.clone(),
            Arc::new(CachedPack::from_tempdir(gen1, &digest).await.unwrap()),
        );
        let live_reader = cache.lookup(&digest).unwrap();

        // Invalidate gen 1 while live_reader still holds it, then repopulate gen 2.
        cache.invalidate(&digest).await;
        assert!(
            gen1_path.is_dir(),
            "live reader must keep gen1 files intact"
        );

        let gen2 = Builder::new()
            .prefix(&format!("{digest}-"))
            .tempdir_in(&shard)
            .unwrap();
        let gen2_path = gen2.path().to_path_buf();
        std::fs::write(gen2_path.join(format!("pack-{digest}.pack")), vec![9; 6]).unwrap();
        std::fs::write(gen2_path.join(format!("pack-{digest}.idx")), vec![8; 2]).unwrap();
        cache.insert(
            digest.clone(),
            Arc::new(CachedPack::from_tempdir(gen2, &digest).await.unwrap()),
        );

        // Dropping the old reader cleans up gen 1 without touching gen 2.
        drop(live_reader);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !gen1_path.exists(),
            "dropped old generation dir should clean up"
        );
        assert!(gen2_path.is_dir(), "new generation dir must remain intact");
        assert_eq!(
            std::fs::read(gen2_path.join(format!("pack-{digest}.pack"))).unwrap(),
            vec![9; 6]
        );
    }

    #[tokio::test]
    async fn cancellation_at_publication_boundary_cleans_up_staging_tempdir() {
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Valid empty Git v2 packfile (header + SHA-1 checksum).
        const EMPTY_PACK: [u8; 32] = [
            0x50, 0x41, 0x43, 0x4b, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x02, 0x9d,
            0x08, 0x82, 0x3b, 0xd8, 0xa8, 0xea, 0xb5, 0x10, 0xad, 0x6a, 0xc7, 0x5c, 0x82, 0x3c,
            0xfd, 0x3e, 0xd3, 0x1e,
        ];
        let digest = hex::encode(Sha256::digest(EMPTY_PACK));
        let object_key = format!("packs/{digest}");

        // Minimal local S3 endpoint serving the pack and returning 404 for the idx
        // so `install_or_generate_idx` runs real `git index-pack` inside `staging`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.contains("/packs/") {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        EMPTY_PACK.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&EMPTY_PACK).await;
                } else {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
                let _ = sock.shutdown().await;
            }
        });

        let store = GitStore::new(
            &format!("http://{addr}"),
            "test-ak",
            "test-sk",
            "test-bucket",
            "us-east-1",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .unwrap();
        let scratch = tempfile::TempDir::new().expect("scratch");
        let cache = GitPackCache::new(scratch.path(), 64 * 1024, 2).expect("cache");
        let shard = cache.root.join(&digest[..2]);

        let (at_boundary_tx, at_boundary_rx) = tokio::sync::oneshot::channel::<()>();
        {
            let fut = cache.populate_with_publish_hook(
                &store,
                &object_key,
                &digest,
                64 * 1024,
                move || async move {
                    let _ = at_boundary_tx.send(());
                    std::future::pending::<()>().await;
                },
            );
            tokio::pin!(fut);
            tokio::select! {
                res = &mut fut => panic!("populate should pause at publication boundary, got {res:?}"),
                _ = at_boundary_rx => {
                    // Confirm staging directory with pack + idx exists right before cancellation.
                    let count = std::fs::read_dir(&shard).unwrap().count();
                    assert_eq!(count, 1, "staging dir should exist at publication boundary");
                }
            }
            // Dropping `fut` cancels right at the publication boundary.
        }
        server.abort();

        assert_eq!(
            std::fs::read_dir(&shard).unwrap().count(),
            0,
            "cancelling at publication boundary must leave zero orphaned generation directories"
        );
        let state = cache.state.lock().unwrap();
        assert!(state.entries.is_empty());
        assert_eq!(state.total_bytes, 0);
    }
}
