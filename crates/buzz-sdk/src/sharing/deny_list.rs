//! The manager's deny-only list: which of an owner's agents run deny-only.
//!
//! An agent that non-owners can wake runs in a deny-only Sandbox, but it still
//! holds its key and can sign a mention or a handoff to a sibling agent of the
//! same owner. Every receiver therefore refuses work from a sibling on this
//! list, in every channel and DM. See `voltage/paseo-public-workspaces.md`,
//! Decision 4 step 1.
//!
//! The Sandbox manager signs one global kind `30621` record per owner:
//!
//! ```text
//! d            = deny-only:<owner hex>
//! buzz-paseo   = deny-only
//! buzz-visibility = unlisted
//! buzz-agent   = <agent hex>, one tag per agent
//! ```
//!
//! Agents go in the unindexed `buzz-agent` tag, never `p`, so a `#p` query
//! across kinds does not reveal the list. Workspace readers select only
//! `["buzz-paseo", "workspace"]` records, so they ignore it.
//!
//! Readers ([`lookup`]) apply decision D10:
//!
//! - no record with the `d` tag from any author: the owner never had a
//!   deny-only agent, so siblings are admitted as before;
//! - a record exists: only the configured manager's record counts, and a
//!   reader without a manager key refuses;
//! - a failed read refuses.

use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};

use crate::kind::KIND_PROJECT;
use crate::SdkError;

/// Value of the `buzz-paseo` marker on a deny-only list.
pub const MARKER: &str = "deny-only";
/// Tag that names one deny-only agent.
pub const AGENT_TAG: &str = "buzz-agent";
/// Upper bound on agents in one list, well inside the relay's event size.
pub const MAX_AGENTS: usize = 256;

/// The list's `d` tag for `owner`.
pub fn d_tag(owner: &PublicKey) -> String {
    format!("{MARKER}:{}", owner.to_hex())
}

/// Build the manager's list for `owner`. `agents` are deduplicated and
/// sorted, so the same set always produces the same tags.
///
/// # Errors
///
/// Returns [`SdkError::InvalidInput`] when `agents` exceeds [`MAX_AGENTS`].
pub fn build(owner: &PublicKey, agents: &[PublicKey]) -> Result<EventBuilder, SdkError> {
    let mut agents: Vec<String> = agents.iter().map(PublicKey::to_hex).collect();
    agents.sort();
    agents.dedup();
    if agents.len() > MAX_AGENTS {
        return Err(SdkError::InvalidInput(format!(
            "deny-only list exceeds {MAX_AGENTS} agents"
        )));
    }
    let tag = |parts: &[&str]| {
        Tag::parse(parts.iter().copied()).map_err(|e| SdkError::InvalidInput(e.to_string()))
    };
    let mut tags = vec![
        tag(&["d", &d_tag(owner)])?,
        tag(&["buzz-paseo", MARKER])?,
        tag(&["buzz-visibility", "unlisted"])?,
    ];
    for agent in &agents {
        tags.push(tag(&[AGENT_TAG, agent])?);
    }
    Ok(EventBuilder::new(Kind::Custom(KIND_PROJECT as u16), "").tags(tags))
}

/// The agents a list names. Malformed `buzz-agent` tags are skipped; they can
/// only shorten a list the manager itself signed.
pub fn agents(event: &Event) -> Vec<PublicKey> {
    event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some(AGENT_TAG))
        .filter_map(|t| t.as_slice().get(1))
        .filter_map(|v| PublicKey::from_hex(v).ok())
        .collect()
}

/// Discovery filter: any author's record with the owner's `d` tag. Readers
/// must send it with `"consistency":"strong"`.
pub fn discovery_filter(owner: &PublicKey) -> serde_json::Value {
    serde_json::json!({
        "kinds": [KIND_PROJECT],
        "#d": [d_tag(owner)],
        "limit": 1,
    })
}

/// Filter for the manager's own record. Readers must send it with
/// `"consistency":"strong"`.
pub fn manager_filter(owner: &PublicKey, manager: &PublicKey) -> serde_json::Value {
    serde_json::json!({
        "kinds": [KIND_PROJECT],
        "authors": [manager.to_hex()],
        "#d": [d_tag(owner)],
        "limit": 1,
    })
}

/// Why a reader refuses a sibling under the deny-only list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The agent is on the manager's list.
    Listed,
    /// A list exists, but this reader has no manager key to check it.
    NoManagerKey,
    /// A list exists, but none signed by the configured manager.
    NoManagerList,
    /// The list could not be read.
    ReadFailed,
}

/// The reader's verdict on one sibling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The owner has no list from any author: admit as before.
    NoList,
    /// The manager's list exists and does not name the agent: admit.
    NotListed,
    /// Refuse the sibling.
    Refuse(Refusal),
}

impl Verdict {
    /// Whether the sibling may be admitted.
    pub fn admits(self) -> bool {
        matches!(self, Self::NoList | Self::NotListed)
    }
}

fn is_list(event: &Event, owner: &PublicKey) -> bool {
    let d = d_tag(owner);
    u32::from(event.kind.as_u16()) == KIND_PROJECT
        && event.tags.iter().any(|t| t.as_slice() == ["d", d.as_str()])
        && event.verify().is_ok()
}

/// Decide from two strong reads: `discovered` (the [`discovery_filter`]
/// result) and `managed` (the [`manager_filter`] result, or `None` when the
/// reader has no manager key). An `Err` in either is a failed read.
pub fn evaluate<E>(
    owner: &PublicKey,
    agent: &PublicKey,
    manager: Option<&PublicKey>,
    discovered: Result<&[Event], E>,
    managed: Option<Result<&[Event], E>>,
) -> Verdict {
    let Ok(discovered) = discovered else {
        return Verdict::Refuse(Refusal::ReadFailed);
    };
    if !discovered.iter().any(|e| is_list(e, owner)) {
        return Verdict::NoList;
    }
    let (Some(manager), Some(managed)) = (manager, managed) else {
        return Verdict::Refuse(Refusal::NoManagerKey);
    };
    let Ok(managed) = managed else {
        return Verdict::Refuse(Refusal::ReadFailed);
    };
    let newest = managed
        .iter()
        .filter(|e| e.pubkey == *manager && is_list(e, owner))
        .max_by_key(|e| (e.created_at, std::cmp::Reverse(e.id)));
    match newest {
        None => Verdict::Refuse(Refusal::NoManagerList),
        Some(list) if agents(list).contains(agent) => Verdict::Refuse(Refusal::Listed),
        Some(_) => Verdict::NotListed,
    }
}

/// Read and decide whether `agent`, a sibling of `owner`, may be admitted.
///
/// `query` must read the relay's writer (`"consistency":"strong"`), so a
/// lagging replica cannot hide an agent the manager just listed. Callers read
/// on every sibling admission, without a cache: a cached "not listed" would
/// miss an agent that has just started deny-only.
pub async fn lookup<F, Fut, E>(
    mut query: F,
    owner: &PublicKey,
    agent: &PublicKey,
    manager: Option<&PublicKey>,
) -> Verdict
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Event>, E>>,
{
    let discovered = query(discovery_filter(owner)).await;
    let discovered_ref = discovered.as_deref().map_err(|_| ());
    if matches!(discovered_ref, Ok(events) if !events.iter().any(|e| is_list(e, owner))) {
        return Verdict::NoList;
    }
    let managed = match manager {
        Some(manager) if discovered_ref.is_ok() => {
            Some(query(manager_filter(owner, manager)).await)
        }
        _ => None,
    };
    evaluate(
        owner,
        agent,
        manager,
        discovered_ref,
        managed.as_ref().map(|r| r.as_deref().map_err(|_| ())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{Keys, Timestamp};

    fn list(manager: &Keys, owner: &PublicKey, agents: &[PublicKey], at: u64) -> Event {
        build(owner, agents)
            .unwrap()
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(manager)
            .unwrap()
    }

    #[test]
    fn record_shape_is_exact() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let a = Keys::generate().public_key();
        let event = list(&manager, &owner, &[a, a], 1);
        let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert_eq!(
            tags,
            vec![
                vec!["d".to_string(), format!("deny-only:{}", owner.to_hex())],
                vec!["buzz-paseo".into(), "deny-only".into()],
                vec!["buzz-visibility".into(), "unlisted".into()],
                vec!["buzz-agent".into(), a.to_hex()],
            ]
        );
        // Never indexed: no single-letter agent tag.
        assert!(!event.tags.iter().any(|t| t.as_slice()[0] == "p"));
        assert_eq!(agents(&event), vec![a]);
    }

    #[test]
    fn cap_is_enforced() {
        let owner = Keys::generate().public_key();
        let many: Vec<_> = (0..=MAX_AGENTS)
            .map(|_| Keys::generate().public_key())
            .collect();
        assert!(build(&owner, &many).is_err());
    }

    fn verdict(
        discovered: Result<Vec<Event>, ()>,
        manager: Option<&Keys>,
        managed: Option<Result<Vec<Event>, ()>>,
        owner: &PublicKey,
        agent: &PublicKey,
    ) -> Verdict {
        let manager_key = manager.map(Keys::public_key);
        evaluate(
            owner,
            agent,
            manager_key.as_ref(),
            discovered.as_deref().map_err(|_| ()),
            managed.as_ref().map(|r| r.as_deref().map_err(|_| ())),
        )
    }

    #[test]
    fn no_record_admits_without_a_manager_key() {
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        assert_eq!(
            verdict(Ok(vec![]), None, None, &owner, &agent),
            Verdict::NoList
        );
        // Another owner's list does not count.
        let other = list(
            &Keys::generate(),
            &Keys::generate().public_key(),
            &[agent],
            1,
        );
        assert_eq!(
            verdict(Ok(vec![other]), None, None, &owner, &agent),
            Verdict::NoList
        );
    }

    #[test]
    fn a_record_requires_the_manager_key() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let record = list(&manager, &owner, &[], 1);
        assert_eq!(
            verdict(Ok(vec![record.clone()]), None, None, &owner, &agent),
            Verdict::Refuse(Refusal::NoManagerKey)
        );
        // A list signed only by another key refuses.
        let stranger = Keys::generate();
        let forged = list(&stranger, &owner, &[], 1);
        assert_eq!(
            verdict(
                Ok(vec![forged.clone()]),
                Some(&manager),
                Some(Ok(vec![forged])),
                &owner,
                &agent
            ),
            Verdict::Refuse(Refusal::NoManagerList)
        );
        assert_eq!(
            verdict(
                Ok(vec![record.clone()]),
                Some(&manager),
                Some(Ok(vec![record])),
                &owner,
                &agent
            ),
            Verdict::NotListed
        );
    }

    #[test]
    fn listed_agent_is_refused_and_newest_list_wins() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let old = list(&manager, &owner, &[], 1);
        let new = list(&manager, &owner, &[agent], 2);
        assert_eq!(
            verdict(
                Ok(vec![old.clone()]),
                Some(&manager),
                Some(Ok(vec![old.clone(), new.clone()])),
                &owner,
                &agent
            ),
            Verdict::Refuse(Refusal::Listed)
        );
        // Removal: a newer list without the agent admits again.
        let removed = list(&manager, &owner, &[], 3);
        assert_eq!(
            verdict(
                Ok(vec![old]),
                Some(&manager),
                Some(Ok(vec![new, removed])),
                &owner,
                &agent
            ),
            Verdict::NotListed
        );
    }

    #[test]
    fn failed_reads_refuse() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        assert_eq!(
            verdict(Err(()), Some(&manager), None, &owner, &agent),
            Verdict::Refuse(Refusal::ReadFailed)
        );
        let record = list(&manager, &owner, &[], 1);
        assert_eq!(
            verdict(
                Ok(vec![record]),
                Some(&manager),
                Some(Err(())),
                &owner,
                &agent
            ),
            Verdict::Refuse(Refusal::ReadFailed)
        );
    }

    #[test]
    fn a_tampered_record_is_not_a_list() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let mut record = list(&manager, &owner, &[], 1);
        // Break the signature by changing the content after signing.
        record.content = "x".into();
        assert_eq!(
            verdict(
                Ok(vec![]),
                Some(&manager),
                Some(Ok(vec![record])),
                &owner,
                &agent
            ),
            Verdict::NoList
        );
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut context = Context::from_waker(Waker::noop());
        let mut future = Box::pin(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("test query must not park"),
        }
    }

    #[test]
    fn lookup_reads_strong_filters_in_order() {
        let manager = Keys::generate();
        let owner = Keys::generate().public_key();
        let agent = Keys::generate().public_key();
        let record = list(&manager, &owner, &[agent], 1);
        let mut seen = Vec::new();
        let verdict = block_on(lookup(
            |filter| {
                seen.push(filter.clone());
                let record = record.clone();
                async move { Ok::<_, ()>(vec![record]) }
            },
            &owner,
            &agent,
            Some(&manager.public_key()),
        ));
        assert_eq!(verdict, Verdict::Refuse(Refusal::Listed));
        assert_eq!(seen.len(), 2);
        assert!(seen[0].get("authors").is_none());
        assert_eq!(seen[1]["authors"][0], manager.public_key().to_hex());
        // No record: one query, admitted.
        let mut count = 0;
        let verdict = block_on(lookup(
            |_| {
                count += 1;
                async { Ok::<Vec<Event>, ()>(vec![]) }
            },
            &owner,
            &agent,
            None,
        ));
        assert_eq!((verdict, count), (Verdict::NoList, 1));
    }
}
