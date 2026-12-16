//! Owner-wide exhaustion marks (`docs/work-account-routing.md` §Account
//! limit errors). A runner that stops on a usage limit or exhausted credits
//! marks its account for every worker of the owner until the reported reset,
//! or for [`DEFAULT_MARK_SECS`] without one. Selection skips a marked account
//! until the mark expires.
//!
//! One manager-owned Secret per owner holds the marks and the stopped runner
//! Pods already handled, so one write both marks the account and claims the
//! continuation: a second observation of the same Pod changes nothing.
use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, PostParams};
use nostr::PublicKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::work_accounts::hex;

/// Label on every marks Secret.
const MARKS_LABEL: &str = "buzz.voltage.cloud/work-marks";
const MARKS_KEY: &str = "marks.json";
/// A mark without a reported reset lasts 15 minutes.
pub(crate) const DEFAULT_MARK_SECS: u64 = 15 * 60;
/// The longest mark a stop record can set: one weekly window and a day.
pub(crate) const MAX_MARK_SECS: u64 = 8 * 24 * 60 * 60;
/// Marks kept per owner. Expired marks are dropped first.
const MAX_MARKS: usize = 64;
/// Handled runner Pods remembered per owner, newest last.
const MAX_HANDLED: usize = 64;
/// Attempts of one marks write against concurrent writers.
const WRITE_ATTEMPTS: usize = 4;

/// One exhausted account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mark {
    /// `usage_limit` or `out_of_credits`.
    pub(crate) limit: String,
    /// Unix seconds when the mark ends.
    pub(crate) until: u64,
}

/// An owner's marks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Marks {
    #[serde(default)]
    pub(crate) marks: BTreeMap<String, Mark>,
    /// UIDs of stopped runner Pods whose continuation was claimed.
    #[serde(default)]
    pub(crate) handled: Vec<String>,
}

impl Marks {
    /// `Some(reset)` while `account` is marked at `now`.
    pub(crate) fn exhausted(&self, account: &str, now: u64) -> Option<Option<u64>> {
        self.marks
            .get(account)
            .filter(|mark| mark.until > now)
            .map(|mark| Some(mark.until))
    }

    /// Mark `account` and claim `pod`. `false` when `pod` was already
    /// handled: nothing changes. A longer existing mark is kept.
    fn claim(&mut self, account: &str, mark: Mark, pod: &str, now: u64) -> bool {
        if self.handled.iter().any(|handled| handled == pod) {
            return false;
        }
        self.marks.retain(|_, mark| mark.until > now);
        let keep = self
            .marks
            .get(account)
            .is_some_and(|current| current.until >= mark.until);
        if !keep {
            self.marks.insert(account.to_owned(), mark);
        }
        while self.marks.len() > MAX_MARKS {
            let earliest = self
                .marks
                .iter()
                .min_by_key(|(_, mark)| mark.until)
                .map(|(account, _)| account.clone());
            match earliest {
                Some(account) => self.marks.remove(&account),
                None => break,
            };
        }
        self.handled.push(pod.to_owned());
        let excess = self.handled.len().saturating_sub(MAX_HANDLED);
        self.handled.drain(..excess);
        true
    }
}

/// The marks Secret's name for one owner.
fn marks_name(owner: PublicKey) -> String {
    let hash = Sha256::digest(format!("work-marks\n{owner}"));
    format!("buzz-work-marks-{}", hex(&hash[..20]))
}

fn parse(secret: &Secret) -> Option<Marks> {
    let labelled = secret
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(MARKS_LABEL))
        .map(String::as_str)
        == Some("v1");
    let data = secret.data.as_ref()?.get(MARKS_KEY)?;
    labelled
        .then(|| serde_json::from_slice(&data.0).ok())
        .flatten()
}

/// The owner's marks. None stored is no mark; an unreadable store fails, so
/// selection never ignores a mark it cannot read.
pub(crate) async fn load(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
) -> Result<Marks, ()> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    match api.get_opt(&marks_name(owner)).await.map_err(|_| ())? {
        None => Ok(Marks::default()),
        Some(secret) => parse(&secret).ok_or(()),
    }
}

/// Mark `account` exhausted and claim the stopped runner `pod` in one write.
/// `Ok(false)` when `pod` was already handled.
pub(crate) async fn claim(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    account: &str,
    mark: Mark,
    pod: &str,
    now: u64,
) -> Result<bool, ()> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = marks_name(owner);
    for _ in 0..WRITE_ATTEMPTS {
        let current = api.get_opt(&name).await.map_err(|_| ())?;
        let mut marks = match &current {
            None => Marks::default(),
            Some(secret) => parse(secret).ok_or(())?,
        };
        if !marks.claim(account, mark.clone(), pod, now) {
            return Ok(false);
        }
        let text = serde_json::to_string(&marks).map_err(|_| ())?;
        let mut secret = Secret {
            string_data: Some(BTreeMap::from([(MARKS_KEY.into(), text)])),
            type_: Some("Opaque".into()),
            ..Default::default()
        };
        secret.metadata.name = Some(name.clone());
        secret.metadata.namespace = Some(namespace.into());
        secret.metadata.labels = Some(BTreeMap::from([(MARKS_LABEL.into(), "v1".into())]));
        let written = match current {
            None => api.create(&PostParams::default(), &secret).await,
            Some(current) => {
                // Replace only the version read: a concurrent write retries.
                secret.metadata.resource_version = current.metadata.resource_version;
                api.replace(&name, &PostParams::default(), &secret).await
            }
        };
        match written {
            Ok(_) => return Ok(true),
            Err(kube::Error::Api(error)) if error.code == 409 => continue,
            Err(_) => return Err(()),
        }
    }
    Err(())
}

/// When a mark from a stop record ends: the reported reset, bounded to
/// [`MAX_MARK_SECS`], or [`DEFAULT_MARK_SECS`] without a usable one.
pub(crate) fn until(resets_at: Option<i64>, now: u64) -> u64 {
    let latest = now + MAX_MARK_SECS;
    match resets_at.and_then(|reset| u64::try_from(reset).ok()) {
        Some(reset) if reset > now => reset.min(latest),
        _ => now + DEFAULT_MARK_SECS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(until: u64) -> Mark {
        Mark {
            limit: "usage_limit".into(),
            until,
        }
    }

    /// A mark holds until its end, then the account is selectable again.
    #[test]
    fn a_mark_expires_at_its_end() {
        let mut marks = Marks::default();
        assert!(marks.claim("wa_a", mark(200), "pod-1", 100));
        assert_eq!(marks.exhausted("wa_a", 199), Some(Some(200)));
        assert_eq!(marks.exhausted("wa_a", 200), None);
        assert_eq!(marks.exhausted("wa_b", 150), None);
    }

    /// One stopped Pod is claimed once; a longer mark is not shortened; old
    /// marks and handled Pods stay bounded.
    #[test]
    fn a_pod_is_claimed_once_and_the_marks_stay_bounded() {
        let mut marks = Marks::default();
        assert!(marks.claim("wa_a", mark(500), "pod-1", 100));
        assert!(!marks.claim("wa_a", mark(900), "pod-1", 100));
        assert!(marks.claim("wa_a", mark(300), "pod-2", 100));
        assert_eq!(marks.exhausted("wa_a", 400), Some(Some(500)));
        // An expired mark is dropped on the next claim.
        assert!(marks.claim("wa_b", mark(1_000), "pod-3", 600));
        assert!(!marks.marks.contains_key("wa_a"));
        for n in 0..(MAX_HANDLED + MAX_MARKS + 5) {
            assert!(marks.claim(&format!("wa_{n}"), mark(10_000), &format!("p{n}"), 600));
        }
        assert_eq!(marks.handled.len(), MAX_HANDLED);
        assert_eq!(marks.marks.len(), MAX_MARKS);
    }

    #[test]
    fn a_mark_ends_at_the_bounded_reset_or_after_fifteen_minutes() {
        assert_eq!(until(Some(1_000), 100), 1_000);
        assert_eq!(until(None, 100), 100 + DEFAULT_MARK_SECS);
        assert_eq!(until(Some(50), 100), 100 + DEFAULT_MARK_SECS);
        assert_eq!(until(Some(i64::MAX), 100), 100 + MAX_MARK_SECS);
        assert_eq!(until(Some(-5), 100), 100 + DEFAULT_MARK_SECS);
    }
}
