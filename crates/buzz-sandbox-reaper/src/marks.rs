//! Owner-wide exhaustion marks and the availability cache
//! (`docs/work-account-routing.md` §Account limit errors, §Availability
//! cache). A runner that stops on a usage limit or exhausted credits marks
//! its account for every worker of the owner until the reported reset, or,
//! without one, for [`OUT_OF_CREDITS_MARK_SECS`] (out of credits) or
//! [`DEFAULT_MARK_SECS`] (usage limit). A usage report
//! ([`crate::usage`]) can mark an account before any thread fails on it, and
//! clears a mark when it shows capacity. Selection skips a marked account
//! until the mark expires or a report clears it.
//!
//! One manager-owned Secret per owner holds the marks, the stopped runner
//! Pods already handled, and the last availability of each account, so one
//! write both marks the account and claims the continuation: a second
//! observation of the same Pod changes nothing. The availability is a second
//! key, so a manager without it still reads the marks.
use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, PostParams};
use nostr::PublicKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::work_accounts::hex;

/// Label on every marks Secret.
const MARKS_LABEL: &str = "buzz.voltage.cloud/work-marks";
const MARKS_KEY: &str = "marks.json";
/// The availability cache, beside the marks. Managers without it ignore it.
const AVAILABILITY_KEY: &str = "availability.json";
/// A usage-limit mark without a reported reset lasts 15 minutes.
pub(crate) const DEFAULT_MARK_SECS: u64 = 15 * 60;
/// An out-of-credits mark without a reported reset lasts 6 hours, or until a
/// usage report shows capacity. Credits come back only when someone buys
/// them, so a short mark costs one failed thread per expiry; 6 hours bounds
/// that to 4 a day for an account no report covers.
pub(crate) const OUT_OF_CREDITS_MARK_SECS: u64 = 6 * 60 * 60;
/// Why an account is marked unavailable in the marks store or availability cache.
///
/// Serializes as a snake_case string (`"usage_limit"`, `"out_of_credits"`,
/// `"needs_signin"`). Unknown non-empty strings from newer peers deserialize
/// into [`LimitKind::Unknown`] so stored marks stay readable across upgrades.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LimitKind {
    UsageLimit,
    OutOfCredits,
    NeedsSignIn,
    Unknown(String),
}

impl LimitKind {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw {
            "usage_limit" => Self::UsageLimit,
            "out_of_credits" => Self::OutOfCredits,
            "needs_signin" => Self::NeedsSignIn,
            other => Self::Unknown(other.to_owned()),
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::UsageLimit => "usage_limit",
            Self::OutOfCredits => "out_of_credits",
            Self::NeedsSignIn => "needs_signin",
            Self::Unknown(raw) => raw.as_str(),
        }
    }
}

impl std::fmt::Display for LimitKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for LimitKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LimitKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = LimitKind;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a non-empty limit kind string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                LimitKind::parse(value).ok_or_else(|| E::custom("limit kind must not be empty"))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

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
    /// `usage_limit`, `out_of_credits`, or `needs_signin`.
    pub(crate) limit: LimitKind,
    /// Unix seconds when the mark ends.
    pub(crate) until: u64,
}

/// What the manager last learned about an account's capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    /// A usage report showed capacity.
    Available,
    /// A failed thread or a usage report showed a limit.
    Exhausted,
    /// Upstream auth or refresh failed; the owner must sign in again.
    NeedsSignIn,
    /// No usable report: selectable, never treated as exhausted.
    Unknown,
}

/// One account's cached availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Availability {
    pub(crate) status: Status,
    /// `usage_limit`, `out_of_credits`, or `needs_signin` while unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) limit: Option<LimitKind>,
    /// The provider's reset, in Unix seconds, when one was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resets_at: Option<u64>,
    /// Unix seconds of the observation.
    pub(crate) checked_at: u64,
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
    /// The availability cache, stored under its own key.
    #[serde(skip)]
    pub(crate) availability: BTreeMap<String, Availability>,
}

impl Marks {
    /// `Some(reset)` while `account` is marked at `now`.
    pub(crate) fn exhausted(&self, account: &str, now: u64) -> Option<Option<u64>> {
        self.marks
            .get(account)
            .filter(|mark| mark.until > now)
            .map(|mark| Some(mark.until))
    }

    /// The account's availability at `now`: exhausted while a mark covers
    /// it, otherwise the last report, and unknown without one.
    pub(crate) fn status(&self, account: &str, now: u64) -> Status {
        if let Some(mark) = self.marks.get(account).filter(|mark| mark.until > now) {
            if mark.limit == LimitKind::NeedsSignIn {
                return Status::NeedsSignIn;
            }
            return Status::Exhausted;
        }
        match self.availability.get(account).map(|entry| entry.status) {
            Some(Status::Available) => Status::Available,
            Some(Status::NeedsSignIn) => Status::NeedsSignIn,
            _ => Status::Unknown,
        }
    }

    /// Mark `account` and claim `pod`. `false` when `pod` was already
    /// handled: nothing changes. A longer existing mark is kept. The cache
    /// records the failure at once, for every worker of the owner.
    fn claim(
        &mut self,
        account: &str,
        mark: Mark,
        resets_at: Option<u64>,
        pod: &str,
        now: u64,
    ) -> bool {
        if self.handled.iter().any(|handled| handled == pod) {
            return false;
        }
        self.observe(account, &mark.limit, resets_at, now);
        self.mark(account, mark, now);
        self.handled.push(pod.to_owned());
        let excess = self.handled.len().saturating_sub(MAX_HANDLED);
        self.handled.drain(..excess);
        true
    }

    /// Mark `account` until `mark.until`, keeping a longer mark.
    fn mark(&mut self, account: &str, mark: Mark, now: u64) {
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
    }

    /// Record an exhausted observation of `account`.
    fn observe(&mut self, account: &str, limit: &LimitKind, resets_at: Option<u64>, now: u64) {
        self.cache(
            account,
            Availability {
                status: Status::Exhausted,
                limit: Some(limit.clone()),
                resets_at,
                checked_at: now,
            },
        );
    }

    fn cache(&mut self, account: &str, entry: Availability) {
        self.availability.insert(account.to_owned(), entry);
        while self.availability.len() > MAX_MARKS {
            let oldest = self
                .availability
                .iter()
                .min_by_key(|(_, entry)| entry.checked_at)
                .map(|(account, _)| account.clone());
            match oldest {
                Some(account) => self.availability.remove(&account),
                None => break,
            };
        }
    }

    /// Apply one usage report read at `now`. Capacity clears the account's
    /// mark; a limit marks it as a failed thread would; an unknown report
    /// changes no mark and keeps a covering exhausted observation.
    pub(crate) fn apply(&mut self, report: &crate::usage::Report, now: u64) {
        use crate::usage::Reported;
        let account = report.account.as_str();
        // A report read before a newer observation, such as a thread that
        // failed while the report was in flight, changes nothing.
        if self
            .availability
            .get(account)
            .is_some_and(|entry| entry.checked_at > now)
        {
            return;
        }
        match &report.status {
            Reported::Available => {
                self.marks.remove(account);
                self.cache(
                    account,
                    Availability {
                        status: Status::Available,
                        limit: None,
                        resets_at: None,
                        checked_at: now,
                    },
                );
            }
            Reported::Exhausted { limit } => {
                let reset = report.resets_at.and_then(|reset| i64::try_from(reset).ok());
                let mark = Mark {
                    limit: limit.clone(),
                    until: until(limit, reset, now),
                };
                self.observe(account, limit, report.resets_at, now);
                self.mark(account, mark, now);
            }
            Reported::NeedsSignIn => {
                let mark = Mark {
                    limit: LimitKind::NeedsSignIn,
                    until: until(&LimitKind::NeedsSignIn, None, now),
                };
                self.cache(
                    account,
                    Availability {
                        status: Status::NeedsSignIn,
                        limit: Some(LimitKind::NeedsSignIn),
                        resets_at: None,
                        checked_at: now,
                    },
                );
                self.mark(account, mark, now);
            }
            Reported::Unknown => {
                if self.exhausted(account, now).is_none() {
                    self.cache(
                        account,
                        Availability {
                            status: Status::Unknown,
                            limit: None,
                            resets_at: None,
                            checked_at: now,
                        },
                    );
                }
            }
        }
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
    let data = secret.data.as_ref()?;
    let mut marks: Marks = labelled
        .then(|| serde_json::from_slice(&data.get(MARKS_KEY)?.0).ok())
        .flatten()?;
    // The cache is advisory: an unreadable one is empty, never a failure, so
    // selection still reads the marks.
    marks.availability = data
        .get(AVAILABILITY_KEY)
        .and_then(|cache| serde_json::from_slice(&cache.0).ok())
        .unwrap_or_default();
    Some(marks)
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
#[expect(
    clippy::too_many_arguments,
    reason = "the stop record's fields; one production caller"
)]
pub(crate) async fn claim(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    account: &str,
    mark: Mark,
    resets_at: Option<u64>,
    pod: &str,
    now: u64,
) -> Result<bool, ()> {
    update(client, namespace, owner, |marks| {
        marks.claim(account, mark.clone(), resets_at, pod, now)
    })
    .await
}

/// Apply usage `reports` for `owner` in one write.
pub(crate) async fn record(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    reports: &[crate::usage::Report],
    now: u64,
) -> Result<(), ()> {
    if reports.is_empty() {
        return Ok(());
    }
    update(client, namespace, owner, |marks| {
        let before = marks.clone();
        for report in reports {
            marks.apply(report, now);
        }
        *marks != before
    })
    .await
    .map(drop)
}

/// Clear a `needs_signin` mark/availability after a successful re-sign-in so
/// the renewed account is immediately routable without waiting for the next
/// usage poll.
pub(crate) async fn clear_needs_signin(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    account: &str,
) {
    let _ = update(client, namespace, owner, |marks| {
        let mut changed = false;
        if marks
            .marks
            .get(account)
            .is_some_and(|mark| mark.limit == LimitKind::NeedsSignIn)
        {
            marks.marks.remove(account);
            changed = true;
        }
        if marks
            .availability
            .get(account)
            .is_some_and(|entry| entry.status == Status::NeedsSignIn)
        {
            marks.availability.remove(account);
            changed = true;
        }
        changed
    })
    .await;
}

/// Read, change and write the owner's marks against concurrent writers.
/// `change` returns `false` to write nothing; that is `Ok(false)`.
async fn update(
    client: &kube::Client,
    namespace: &str,
    owner: PublicKey,
    mut change: impl FnMut(&mut Marks) -> bool,
) -> Result<bool, ()> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let name = marks_name(owner);
    for _ in 0..WRITE_ATTEMPTS {
        let current = api.get_opt(&name).await.map_err(|_| ())?;
        let mut marks = match &current {
            None => Marks::default(),
            Some(secret) => parse(secret).ok_or(())?,
        };
        if !change(&mut marks) {
            return Ok(false);
        }
        let text = serde_json::to_string(&marks).map_err(|_| ())?;
        let cache = serde_json::to_string(&marks.availability).map_err(|_| ())?;
        let mut secret = Secret {
            string_data: Some(BTreeMap::from([
                (MARKS_KEY.into(), text),
                (AVAILABILITY_KEY.into(), cache),
            ])),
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

/// When a mark ends: the reported reset, bounded to [`MAX_MARK_SECS`], or
/// without a usable one [`OUT_OF_CREDITS_MARK_SECS`] for `out_of_credits`
/// and [`DEFAULT_MARK_SECS`] for any other limit.
pub(crate) fn until(limit: &LimitKind, resets_at: Option<i64>, now: u64) -> u64 {
    let latest = now + MAX_MARK_SECS;
    match resets_at.and_then(|reset| u64::try_from(reset).ok()) {
        Some(reset) if reset > now => reset.min(latest),
        _ if *limit == LimitKind::OutOfCredits => now + OUT_OF_CREDITS_MARK_SECS,
        _ => now + DEFAULT_MARK_SECS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(until: u64) -> Mark {
        Mark {
            limit: LimitKind::UsageLimit,
            until,
        }
    }

    /// A mark holds until its end, then the account is selectable again.
    #[test]
    fn a_mark_expires_at_its_end() {
        let mut marks = Marks::default();
        assert!(marks.claim("wa_a", mark(200), None, "pod-1", 100));
        assert_eq!(marks.exhausted("wa_a", 199), Some(Some(200)));
        assert_eq!(marks.exhausted("wa_a", 200), None);
        assert_eq!(marks.exhausted("wa_b", 150), None);
    }

    /// One stopped Pod is claimed once; a longer mark is not shortened; old
    /// marks and handled Pods stay bounded.
    #[test]
    fn a_pod_is_claimed_once_and_the_marks_stay_bounded() {
        let mut marks = Marks::default();
        assert!(marks.claim("wa_a", mark(500), None, "pod-1", 100));
        assert!(!marks.claim("wa_a", mark(900), None, "pod-1", 100));
        assert!(marks.claim("wa_a", mark(300), None, "pod-2", 100));
        assert_eq!(marks.exhausted("wa_a", 400), Some(Some(500)));
        // An expired mark is dropped on the next claim.
        assert!(marks.claim("wa_b", mark(1_000), None, "pod-3", 600));
        assert!(!marks.marks.contains_key("wa_a"));
        for n in 0..(MAX_HANDLED + MAX_MARKS + 5) {
            assert!(marks.claim(
                &format!("wa_{n}"),
                mark(10_000),
                None,
                &format!("p{n}"),
                600
            ));
        }
        assert_eq!(marks.handled.len(), MAX_HANDLED);
        assert_eq!(marks.marks.len(), MAX_MARKS);
    }

    #[test]
    fn a_mark_ends_at_the_bounded_reset_or_after_its_limit_backoff() {
        let usage = LimitKind::UsageLimit;
        assert_eq!(until(&usage, Some(1_000), 100), 1_000);
        assert_eq!(until(&usage, None, 100), 100 + DEFAULT_MARK_SECS);
        assert_eq!(until(&usage, Some(50), 100), 100 + DEFAULT_MARK_SECS);
        assert_eq!(until(&usage, Some(i64::MAX), 100), 100 + MAX_MARK_SECS);
        assert_eq!(until(&usage, Some(-5), 100), 100 + DEFAULT_MARK_SECS);
        assert_eq!(until(&LimitKind::OutOfCredits, Some(1_000), 100), 1_000);
        assert_eq!(
            until(&LimitKind::OutOfCredits, None, 100),
            100 + OUT_OF_CREDITS_MARK_SECS
        );
    }

    fn report(status: crate::usage::Reported, resets_at: Option<u64>) -> crate::usage::Report {
        crate::usage::Report {
            account: "wa_a".into(),
            provider: "codex".into(),
            status,
            resets_at,
        }
    }

    fn out_of_credits() -> crate::usage::Reported {
        crate::usage::Reported::Exhausted {
            limit: LimitKind::OutOfCredits,
        }
    }

    /// An out-of-credits failure without a reset holds past the 15-minute
    /// usage-limit default and past an unknown report, until a report shows
    /// capacity. Mutation: give `out_of_credits` the 15-minute default →
    /// the account is selectable at minute 16.
    #[test]
    fn out_of_credits_holds_until_a_report_shows_capacity() {
        use crate::usage::Reported;
        let now = 1_000;
        let mut marks = Marks::default();
        let mark = Mark {
            limit: LimitKind::OutOfCredits,
            until: until(&LimitKind::OutOfCredits, None, now),
        };
        assert!(marks.claim("wa_a", mark, None, "pod-1", now));
        // The failure reaches the cache at once.
        assert_eq!(marks.status("wa_a", now), Status::Exhausted);
        assert_eq!(
            marks.availability["wa_a"].limit.as_ref(),
            Some(&LimitKind::OutOfCredits)
        );
        let later = now + 16 * 60;
        assert_eq!(marks.status("wa_a", later), Status::Exhausted);
        marks.apply(&report(Reported::Unknown, None), later);
        assert_eq!(marks.status("wa_a", later + 60 * 60), Status::Exhausted);
        assert_eq!(marks.availability["wa_a"].status, Status::Exhausted);
        marks.apply(&report(Reported::Available, None), later + 2 * 60 * 60);
        assert_eq!(marks.exhausted("wa_a", later + 2 * 60 * 60), None);
        assert_eq!(marks.status("wa_a", later + 2 * 60 * 60), Status::Available);
        // Without any report the backoff ends after 6 hours.
        let mut bare = Marks::default();
        let mark = Mark {
            limit: LimitKind::OutOfCredits,
            until: until(&LimitKind::OutOfCredits, None, now),
        };
        assert!(bare.claim("wa_a", mark, None, "pod-1", now));
        assert_eq!(
            bare.status("wa_a", now + OUT_OF_CREDITS_MARK_SECS - 1),
            Status::Exhausted
        );
        assert_eq!(
            bare.status("wa_a", now + OUT_OF_CREDITS_MARK_SECS),
            Status::Unknown
        );
    }

    /// A report marks an account without a failed thread, until its reset;
    /// an unknown report never marks; a report older than a failure that
    /// landed while it was in flight changes nothing.
    #[test]
    fn reports_mark_and_clear_but_unknown_never_marks() {
        use crate::usage::Reported;
        let mut marks = Marks::default();
        marks.apply(&report(Reported::Unknown, None), 100);
        assert_eq!(marks.status("wa_a", 100), Status::Unknown);
        assert_eq!(marks.exhausted("wa_a", 100), None);
        let limit = Reported::Exhausted {
            limit: LimitKind::UsageLimit,
        };
        marks.apply(&report(limit, Some(5_000)), 200);
        assert_eq!(marks.exhausted("wa_a", 4_999), Some(Some(5_000)));
        assert_eq!(marks.availability["wa_a"].resets_at, Some(5_000));
        marks.apply(&report(Reported::Available, None), 300);
        assert_eq!(marks.status("wa_a", 300), Status::Available);
        // A thread fails at 500; a report read at 400 cannot clear it.
        let mark = Mark {
            limit: LimitKind::OutOfCredits,
            until: until(&LimitKind::OutOfCredits, None, 500),
        };
        assert!(marks.claim("wa_a", mark, None, "pod-1", 500));
        marks.apply(&report(Reported::Available, None), 400);
        assert_eq!(marks.status("wa_a", 600), Status::Exhausted);
        marks.apply(&report(out_of_credits(), None), 700);
        assert_eq!(
            marks.exhausted("wa_a", 800),
            Some(Some(700 + OUT_OF_CREDITS_MARK_SECS))
        );
    }

    /// The cache rides beside the marks: a manager that only knows
    /// `marks.json` reads the marks, and an unreadable cache is empty.
    #[test]
    fn the_cache_is_a_separate_advisory_key() {
        let mut marks = Marks::default();
        let mark = mark(900);
        assert!(marks.claim("wa_a", mark, Some(900), "pod-1", 100));
        let text = serde_json::to_vec(&marks).unwrap();
        // The marks key keeps its old shape, which older managers parse
        // with `deny_unknown_fields`.
        let old: serde_json::Value = serde_json::from_slice(&text).unwrap();
        assert_eq!(
            old.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["handled", "marks"]
        );
        let secret = |cache: &[u8]| {
            let mut secret = Secret::default();
            secret.metadata.labels = Some(BTreeMap::from([(MARKS_LABEL.into(), "v1".into())]));
            secret.data = Some(BTreeMap::from([
                (MARKS_KEY.into(), k8s_openapi::ByteString(text.clone())),
                (
                    AVAILABILITY_KEY.into(),
                    k8s_openapi::ByteString(cache.to_vec()),
                ),
            ]));
            secret
        };
        let cache = serde_json::to_vec(&marks.availability).unwrap();
        assert_eq!(parse(&secret(&cache)), Some(marks.clone()));
        let unreadable = parse(&secret(b"{")).unwrap();
        assert!(unreadable.availability.is_empty());
        assert_eq!(unreadable.exhausted("wa_a", 500), Some(Some(900)));
    }

    #[test]
    fn needs_signin_marks_account_unavailable_until_available_clears_it() {
        use crate::usage::Reported;
        let mut marks = Marks::default();
        marks.apply(&report(Reported::NeedsSignIn, None), 100);
        assert!(marks.exhausted("wa_a", 150).is_some());
        assert_eq!(marks.status("wa_a", 150), Status::NeedsSignIn);
        marks.apply(&report(Reported::Available, None), 200);
        assert_eq!(marks.exhausted("wa_a", 200), None);
        assert_eq!(marks.status("wa_a", 200), Status::Available);
    }
}
