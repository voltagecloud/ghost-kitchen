//! Presentation-only profile lookup, bounded independently of prompt handling.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use nostr::{Event, PublicKey};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::bridge::BridgeRelay;

const CACHE_CAP: usize = 128;
const BATCH_CAP: usize = 32;
const TTL: Duration = Duration::from_secs(300);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// One cached profile: when it was read, its label, and whether the profile
/// carries the NIP-OA agent marker.
type Entry = (Instant, String, bool);

pub(super) struct Names {
    cache: Mutex<HashMap<PublicKey, Entry>>,
    queries: Semaphore,
}

impl Default for Names {
    fn default() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            queries: Semaphore::new(4),
        }
    }
}

pub(super) fn fallback(key: PublicKey) -> String {
    format!("{}…", &key.to_hex()[..8])
}

/// The label of a profile and whether it carries the NIP-OA agent marker.
fn profile(event: &Event) -> (String, bool) {
    let profile: Value = serde_json::from_str(&event.content).unwrap_or_default();
    let name = ["display_name", "name"]
        .into_iter()
        .filter_map(|field| profile[field].as_str())
        .map(|name| {
            name.chars()
                .filter(|ch| !ch.is_control() && *ch != '[' && *ch != ']')
                .take(64)
                .collect::<String>()
        })
        .find(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback(event.pubkey));
    // The NIP-OA profile marker is presentation here, never an authority grant.
    let agent = event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.len() == 4 && parts[0] == "auth"
    });
    if agent {
        (format!("{name} (agent)"), true)
    } else {
        (name, false)
    }
}

impl Names {
    /// Read an unexpired label without waiting for a lookup or the cache lock.
    pub(super) fn cached(&self, author: PublicKey) -> Option<String> {
        let cache = self.cache.try_lock().ok()?;
        cache
            .get(&author)
            .filter(|(inserted, _, _)| inserted.elapsed() < TTL)
            .map(|(_, name, _)| name.clone())
    }

    /// The keys among `keys` whose profile carries the NIP-OA agent marker.
    /// A key whose lookup fails or times out is left out, so a caller that
    /// waits for agents never waits for a key it could not classify.
    pub(super) async fn agents<R: BridgeRelay>(
        &self,
        relay: &R,
        keys: impl IntoIterator<Item = PublicKey>,
    ) -> Vec<PublicKey> {
        let keys: Vec<_> = keys.into_iter().collect();
        self.resolve(relay, keys.iter().copied()).await;
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let mut agents: Vec<_> = keys
            .into_iter()
            .filter(|key| cache.get(key).is_some_and(|(_, _, agent)| *agent))
            .collect();
        agents.sort_unstable();
        agents.dedup();
        agents
    }

    /// At most 128 authors are looked up per replay; other labels retain the
    /// key-prefix fallback. Cache misses never block the bridge actor.
    pub(super) async fn resolve<R: BridgeRelay>(
        &self,
        relay: &R,
        authors: impl IntoIterator<Item = PublicKey>,
    ) -> HashMap<PublicKey, String> {
        let authors: Vec<_> = authors
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .take(CACHE_CAP)
            .collect();
        let now = Instant::now();
        let mut labels = HashMap::new();
        {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache.retain(|_, (inserted, _, _)| now.duration_since(*inserted) < TTL);
            for author in &authors {
                if let Some((_, name, _)) = cache.get(author) {
                    labels.insert(*author, name.clone());
                }
            }
        }
        let missing: Vec<_> = authors
            .into_iter()
            .filter(|author| !labels.contains_key(author))
            .collect();
        for batch in missing.chunks(BATCH_CAP) {
            let lookup = async {
                let _permit = self.queries.acquire().await.ok()?;
                relay.query(json!({"kinds":[0],"authors":batch.iter().map(PublicKey::to_hex).collect::<Vec<_>>(),"limit":BATCH_CAP})).await.ok()
            };
            // A failed or timed-out lookup is not an answer: label this
            // replay with the key prefix, but cache nothing, so the next
            // message tries again.
            let Some(events) = tokio::time::timeout(LOOKUP_TIMEOUT, lookup)
                .await
                .ok()
                .flatten()
            else {
                for author in batch {
                    labels.insert(*author, fallback(*author));
                }
                continue;
            };
            let mut valid = events
                .into_iter()
                .take(BATCH_CAP)
                .filter(|event| {
                    event.kind.as_u16() == 0
                        && batch.contains(&event.pubkey)
                        && event.content.len() <= 64 * 1024
                        && event.verify().is_ok()
                })
                .collect::<Vec<_>>();
            valid.sort_by(|a, b| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            });
            let resolved: Vec<(PublicKey, String, bool)> = batch
                .iter()
                .map(|author| {
                    let (name, agent) = valid
                        .iter()
                        .find(|event| event.pubkey == *author)
                        .map(profile)
                        .unwrap_or_else(|| (fallback(*author), false));
                    (*author, name, agent)
                })
                .collect();
            {
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                for (author, name, agent) in resolved {
                    if !cache.contains_key(&author) && cache.len() >= CACHE_CAP {
                        if let Some(oldest) = cache
                            .iter()
                            .min_by_key(|(_, (inserted, _, _))| *inserted)
                            .map(|(key, _)| *key)
                        {
                            cache.remove(&oldest);
                        }
                    }
                    cache.insert(author, (now, name.clone(), agent));
                    labels.insert(author, name);
                }
            }
        }
        labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CliError;
    use nostr::{EventBuilder, Keys, Kind};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Relay {
        profiles: Vec<Event>,
        queries: AtomicUsize,
        failing: std::sync::atomic::AtomicBool,
    }
    impl BridgeRelay for Relay {
        async fn query(&self, filter: Value) -> Result<Vec<Event>, CliError> {
            self.queries.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(CliError::Other("relay unavailable".into()));
            }
            Ok(self
                .profiles
                .iter()
                .filter(|event| {
                    filter["authors"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(event.pubkey.to_hex()))
                })
                .cloned()
                .collect())
        }
        async fn prepare_prompt(
            &self,
            _: uuid::Uuid,
            _: String,
            _: Option<String>,
        ) -> Result<Event, CliError> {
            Err(CliError::Other("unused".into()))
        }
        async fn submit(&self, _: Event) -> Result<(), CliError> {
            Err(CliError::Other("unused".into()))
        }
        async fn publish_ephemeral(&self, _: Event) -> Result<(), CliError> {
            Err(CliError::Other("unused".into()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn profile_cache_expires_bounds_entries_and_rejects_forged_names() {
        let author = Keys::generate();
        let profile = EventBuilder::new(
            Kind::from(0),
            json!({"display_name":format!("[{}]\\n", "x".repeat(100))}).to_string(),
        )
        .sign_with_keys(&author)
        .unwrap();
        let forged_author = Keys::generate();
        let mut forged = EventBuilder::new(Kind::from(0), json!({"name":"forged"}).to_string())
            .sign_with_keys(&forged_author)
            .unwrap();
        forged.content = json!({"name":"injected forged name"}).to_string();
        let relay = Relay {
            profiles: vec![profile, forged],
            queries: AtomicUsize::new(0),
            failing: std::sync::atomic::AtomicBool::new(false),
        };
        let names = Names::default();
        for _ in 0..2 {
            let labels = names
                .resolve(&relay, [author.public_key(), forged_author.public_key()])
                .await;
            assert_eq!(labels[&author.public_key()], "x".repeat(64));
            assert_eq!(
                labels[&forged_author.public_key()],
                fallback(forged_author.public_key())
            );
        }
        assert_eq!(relay.queries.load(Ordering::SeqCst), 1);
        assert_eq!(names.cached(author.public_key()), Some("x".repeat(64)));
        {
            let _locked = names.cache.lock().unwrap();
            assert!(names.cached(author.public_key()).is_none());
        }
        tokio::time::advance(TTL + Duration::from_secs(1)).await;
        assert!(names.cached(author.public_key()).is_none());
        // A failed lookup labels with the key prefix but caches nothing, so
        // the next message asks again and gets the real name.
        relay.failing.store(true, Ordering::SeqCst);
        let labels = names.resolve(&relay, [author.public_key()]).await;
        assert_eq!(labels[&author.public_key()], fallback(author.public_key()));
        assert!(names.cached(author.public_key()).is_none());
        relay.failing.store(false, Ordering::SeqCst);
        names.resolve(&relay, [author.public_key()]).await;
        assert_eq!(relay.queries.load(Ordering::SeqCst), 3);
        assert_eq!(names.cached(author.public_key()), Some("x".repeat(64)));
        for _ in 0..2 {
            let authors = (0..CACHE_CAP)
                .map(|_| Keys::generate().public_key())
                .collect::<Vec<_>>();
            names.resolve(&relay, authors).await;
        }
        assert_eq!(names.cache.lock().unwrap().len(), CACHE_CAP);
    }

    #[tokio::test(start_paused = true)]
    async fn refreshing_existing_author_at_capacity_does_not_evict_unrelated_entry() {
        use std::sync::Arc;

        struct ConcurrentFillRelay {
            names: Arc<Names>,
            oldest: PublicKey,
            target: PublicKey,
            profile: Event,
        }

        impl BridgeRelay for ConcurrentFillRelay {
            async fn query(&self, _filter: Value) -> Result<Vec<Event>, CliError> {
                // Simulate a concurrent lookup populating the cache to exact
                // capacity (including both `oldest` and `target`) while this
                // query was in flight.
                let mut cache = self.names.cache.lock().unwrap();
                let base = Instant::now();
                cache.insert(self.oldest, (base, "Oldest".to_string(), false));
                cache.insert(
                    self.target,
                    (
                        base + Duration::from_secs(1),
                        "StaleTarget".to_string(),
                        false,
                    ),
                );
                for i in 2..CACHE_CAP {
                    cache.insert(
                        Keys::generate().public_key(),
                        (
                            base + Duration::from_secs(i as u64),
                            format!("user-{i}"),
                            false,
                        ),
                    );
                }
                Ok(vec![self.profile.clone()])
            }
            async fn prepare_prompt(
                &self,
                _: uuid::Uuid,
                _: String,
                _: Option<String>,
            ) -> Result<Event, CliError> {
                Err(CliError::Other("unused".into()))
            }
            async fn submit(&self, _: Event) -> Result<(), CliError> {
                Err(CliError::Other("unused".into()))
            }
            async fn publish_ephemeral(&self, _: Event) -> Result<(), CliError> {
                Err(CliError::Other("unused".into()))
            }
        }

        let target = Keys::generate();
        let target_profile =
            EventBuilder::new(Kind::from(0), json!({"display_name":"Target"}).to_string())
                .sign_with_keys(&target)
                .unwrap();
        let oldest = Keys::generate().public_key();
        let names = Arc::new(Names::default());
        let relay = ConcurrentFillRelay {
            names: Arc::clone(&names),
            oldest,
            target: target.public_key(),
            profile: target_profile,
        };
        let labels = names.resolve(&relay, [target.public_key()]).await;
        assert_eq!(labels[&target.public_key()], "Target");
        let cache = names.cache.lock().unwrap();
        assert_eq!(cache.len(), CACHE_CAP);
        assert!(
            cache.contains_key(&oldest),
            "refreshing an existing key at capacity must not evict an unrelated entry"
        );
        assert_eq!(
            cache.get(&target.public_key()).map(|(_, n, _)| n.as_str()),
            Some("Target")
        );
    }
}
