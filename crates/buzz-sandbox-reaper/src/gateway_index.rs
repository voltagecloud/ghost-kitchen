//! Which hosted Paseo gateway key belongs to which owner, for admission.
//!
//! An owner-level request from a key that is no configured owner can still
//! be an owner's enrolled hosted gateway ([`crate::manager::Work::Gateway`]).
//! Admission must refuse every other such key before the request takes a
//! replay or request-table slot, or anyone on the relay could fill the
//! table and keep every owner's request busy. Admission is synchronous, so
//! it reads this index; the index is rebuilt from the daemon Secrets in the
//! background. A job still confirms its key against the owner's own daemon
//! Secret before it runs, so a stale index never grants anything.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use buzz_sdk::sharing::policy::ManagedGateway;
use nostr::PublicKey;
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

/// How often the index is rebuilt without a reason.
pub(crate) const REFRESH: Duration = Duration::from_secs(30);
/// The shortest gap between two rebuilds, however often a miss asks.
pub(crate) const MIN_GAP: Duration = Duration::from_secs(5);

/// What the index says about a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The hosted gateway of exactly this owner.
    Owner(PublicKey),
    /// No owner's gateway, or more than one owner's.
    Unknown,
    /// Not built yet.
    Loading,
}

/// Gateway key to owner. Empty until the first rebuild.
pub(crate) struct GatewayIndex {
    owners: watch::Sender<Option<Arc<HashMap<PublicKey, PublicKey>>>>,
    wake: Notify,
}

impl Default for GatewayIndex {
    fn default() -> Self {
        Self::new(false)
    }
}

impl GatewayIndex {
    /// An index that is `loaded` empty (a manager without hosted daemons),
    /// or waits for its first rebuild.
    pub(crate) fn new(loaded: bool) -> Self {
        let (owners, _) = watch::channel(loaded.then(|| Arc::new(HashMap::new())));
        Self {
            owners,
            wake: Notify::new(),
        }
    }

    /// The owner whose hosted gateway `key` is. A miss asks for a rebuild,
    /// at most every [`MIN_GAP`], so a newly enrolled gateway is found soon.
    pub(crate) fn lookup(&self, key: &PublicKey) -> Lookup {
        let found = {
            let owners = self.owners.borrow();
            match owners.as_deref() {
                None => Lookup::Loading,
                Some(owners) => owners
                    .get(key)
                    .copied()
                    .map_or(Lookup::Unknown, Lookup::Owner),
            }
        };
        if !matches!(found, Lookup::Owner(_)) {
            self.wake.notify_one();
        }
        found
    }

    /// Drop `key`, which a job found no longer bound to its indexed owner.
    pub(crate) fn forget(&self, key: &PublicKey) {
        self.owners.send_if_modified(|owners| {
            let Some(current) = owners.as_mut() else {
                return false;
            };
            if !current.contains_key(key) {
                return false;
            }
            Arc::make_mut(current).remove(key);
            true
        });
        self.wake.notify_one();
    }

    /// Replace the index with `gateways`. A key bound to more than one
    /// owner is left out: it belongs to none of them.
    pub(crate) fn replace(&self, gateways: &[ManagedGateway]) {
        let mut owners: HashMap<PublicKey, Option<PublicKey>> = HashMap::new();
        for gateway in gateways {
            owners
                .entry(gateway.key)
                .and_modify(|owner| {
                    if *owner != Some(gateway.owner) {
                        *owner = None;
                    }
                })
                .or_insert(Some(gateway.owner));
        }
        let owners = owners
            .into_iter()
            .filter_map(|(key, owner)| owner.map(|owner| (key, owner)))
            .collect();
        self.owners.send_replace(Some(Arc::new(owners)));
    }
}

/// Rebuild the manager's index every [`REFRESH`], and after a miss, until
/// `stop`. A failed rebuild keeps the previous index.
pub(crate) async fn run(manager: Arc<crate::manager::Manager>, stop: CancellationToken) {
    loop {
        if let Err(error) = manager.refresh_gateways().await {
            let code = buzz_session_control::ManagerError::reply_code(&error)
                .map(|code| code.metric_label());
            tracing::warn!(code, "could not rebuild the gateway index");
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(MIN_GAP) => {}
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(REFRESH - MIN_GAP) => {}
            () = manager.gateways().wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn key(n: u8) -> PublicKey {
        Keys::parse(&format!("{n:02x}").repeat(32))
            .unwrap()
            .public_key()
    }

    #[test]
    fn a_key_belongs_to_one_owner_or_to_none() {
        let index = GatewayIndex::default();
        assert_eq!(index.lookup(&key(1)), Lookup::Loading);
        index.replace(&[
            ManagedGateway {
                owner: key(10),
                key: key(1),
            },
            ManagedGateway {
                owner: key(11),
                key: key(2),
            },
            ManagedGateway {
                owner: key(12),
                key: key(2),
            },
            ManagedGateway {
                owner: key(13),
                key: key(3),
            },
            ManagedGateway {
                owner: key(13),
                key: key(3),
            },
        ]);
        assert_eq!(index.lookup(&key(1)), Lookup::Owner(key(10)));
        assert_eq!(
            index.lookup(&key(2)),
            Lookup::Unknown,
            "a shared key has no owner"
        );
        assert_eq!(index.lookup(&key(3)), Lookup::Owner(key(13)));
        assert_eq!(index.lookup(&key(4)), Lookup::Unknown);
    }
}
