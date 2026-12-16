//! Whether an owner currently delegates to a hosted gateway key.
//!
//! A managed daemon key acts as its owner only when two records agree: the
//! daemon Secret binding and the owner's live kind 30181 delegation
//! (`docs/agent-gateway-key.md`, "Shared tasks and handoffs"), so revocation
//! and expiry apply to hosted account operations as they do to launches.
//! The delegation is read the way shared tasks read it: a strong relay read
//! with one of the owner's registered agent identities, then
//! [`buzz_sdk::gateway::lookup`]. Only the manager's own relay counts: the
//! gateway's requests arrive there, and a grant is per relay.

use std::future::Future;
use std::pin::Pin;

use k8s_openapi::api::core::v1::Secret;
use kube::{api::ListParams, Api};
use nostr::{PublicKey, Timestamp};

use crate::mentions::Identity;
use crate::mobile_launch::{Registration, DATA_KEY, SELECTOR};

/// Registrations read per page, and pages read, while looking for an
/// identity to read with.
const PAGE: u32 = 32;
const MAX_PAGES: usize = 8;

/// Why the delegation could not be decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unknown {
    /// The relay or the registrations could not be read. Retryable.
    Unavailable,
    /// The owner has no registered agent to read the relay with.
    NoIdentity,
}

type Pending<'a> = Pin<Box<dyn Future<Output = Result<bool, Unknown>> + Send + 'a>>;

/// Reads an owner's live delegations.
pub(crate) trait Delegations: Send + Sync {
    /// Whether `owner` has a live delegation to `gateway` on `relay` now.
    fn live<'a>(
        &'a self,
        client: &'a kube::Client,
        namespace: &'a str,
        relay: &'a str,
        owner: PublicKey,
        gateway: PublicKey,
    ) -> Pending<'a>;
}

/// [`Delegations`] from the relay.
pub(crate) struct RelayDelegations;

impl Delegations for RelayDelegations {
    fn live<'a>(
        &'a self,
        client: &'a kube::Client,
        namespace: &'a str,
        relay: &'a str,
        owner: PublicKey,
        gateway: PublicKey,
    ) -> Pending<'a> {
        Box::pin(async move {
            let identity = identity(client, namespace, relay, owner).await?;
            delegated(
                |filter| crate::shared_tasks::query(&identity, filter),
                owner,
                gateway,
                Timestamp::now().as_secs(),
            )
            .await
        })
    }
}

/// Whether `owner`'s heads, read through `query`, hold a live delegation to
/// `gateway` at `now`: the shared verifier, [`buzz_sdk::gateway::lookup`].
pub(crate) async fn delegated<F, Fut>(
    query: F,
    owner: PublicKey,
    gateway: PublicKey,
    now: u64,
) -> Result<bool, Unknown>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: Future<Output = Result<Vec<nostr::Event>, ()>>,
{
    let live = buzz_sdk::gateway::lookup(query, owner, &[owner], now)
        .await
        .map_err(|()| Unknown::Unavailable)?;
    Ok(live.iter().any(|live| live.gateway() == gateway))
}

/// One of the owner's registered agent identities on `relay`, the
/// manager's own. A registration for any other relay is never used.
pub(crate) async fn identity(
    client: &kube::Client,
    namespace: &str,
    relay: &str,
    owner: PublicKey,
) -> Result<Identity, Unknown> {
    let relay = crate::mobile_launch::relay_endpoint(relay).map_err(|_| Unknown::Unavailable)?;
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut params = ListParams::default().labels(SELECTOR).limit(PAGE);
        if let Some(token) = &token {
            params = params.continue_token(token);
        }
        let page = api.list(&params).await.map_err(|_| Unknown::Unavailable)?;
        let found = page.items.into_iter().find_map(|secret| {
            let saved: Registration = secret
                .data
                .as_ref()
                .and_then(|data| data.get(DATA_KEY))
                .and_then(|raw| serde_json::from_slice(&raw.0).ok())?;
            if saved.owner != owner || saved.relay != relay {
                return None;
            }
            Identity::read(secret, namespace, owner, &relay).ok()
        });
        if let Some(identity) = found {
            return Ok(identity);
        }
        token = page.metadata.continue_.filter(|token| !token.is_empty());
        if token.is_none() {
            return Err(Unknown::NoIdentity);
        }
    }
    Err(Unknown::NoIdentity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_sdk::gateway::Delegation;
    use nostr::{Event, Keys};

    const NOW: u64 = 1_800_000_000;

    fn head(owner: &Keys, builder: nostr::EventBuilder, at: u64) -> Event {
        builder
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(owner)
            .unwrap()
    }

    /// The relay answers `heads` for kind 30181 and no profiles.
    async fn ask(heads: Vec<Event>, owner: &Keys, gateway: PublicKey) -> Result<bool, Unknown> {
        delegated(
            |filter: serde_json::Value| {
                let heads = heads.clone();
                async move {
                    Ok(if filter["kinds"][0] == 0 {
                        Vec::new()
                    } else {
                        heads
                    })
                }
            },
            owner.public_key(),
            gateway,
            NOW,
        )
        .await
    }

    /// The live grant authorizes; a newer revocation, an expired grant, a
    /// grant to another key, or none at all do not; an unreadable relay is
    /// undecided.
    #[tokio::test]
    async fn only_a_live_grant_to_this_gateway_authorizes() {
        let owner = Keys::generate();
        let gateway = Keys::generate().public_key();
        let grant = |created: u64, expires: u64| {
            head(
                &owner,
                Delegation::grant(gateway, expires, created).unwrap(),
                created,
            )
        };
        assert_eq!(
            ask(vec![grant(NOW - 60, NOW + 86_400)], &owner, gateway).await,
            Ok(true)
        );
        let revoked = head(
            &owner,
            Delegation::revoke(gateway, NOW - 30).unwrap(),
            NOW - 30,
        );
        assert_eq!(
            ask(
                vec![grant(NOW - 60, NOW + 86_400), revoked],
                &owner,
                gateway
            )
            .await,
            Ok(false),
            "a revoked grant authorized"
        );
        assert_eq!(
            ask(vec![grant(NOW - 86_400, NOW - 60)], &owner, gateway).await,
            Ok(false),
            "an expired grant authorized"
        );
        let other = Keys::generate().public_key();
        assert_eq!(
            ask(
                vec![head(
                    &owner,
                    Delegation::grant(other, NOW + 86_400, NOW - 60).unwrap(),
                    NOW - 60
                )],
                &owner,
                gateway
            )
            .await,
            Ok(false)
        );
        // A grant signed by someone other than the owner never counts.
        let stranger = Keys::generate();
        assert_eq!(
            ask(
                vec![head(
                    &stranger,
                    Delegation::grant(gateway, NOW + 86_400, NOW - 60).unwrap(),
                    NOW - 60
                )],
                &owner,
                gateway
            )
            .await,
            Ok(false)
        );
        assert_eq!(ask(Vec::new(), &owner, gateway).await, Ok(false));
        let failing = delegated(
            |_: serde_json::Value| async { Err::<Vec<Event>, ()>(()) },
            owner.public_key(),
            gateway,
            NOW,
        )
        .await;
        assert_eq!(failing, Err(Unknown::Unavailable));
    }
}
