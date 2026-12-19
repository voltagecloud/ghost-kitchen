//! Fail-closed proactivity policy and offer ledger stored in encrypted NIP-AE `mem/proactivity`.
//!
//! Protects human attention by enforcing strict, pure, I/O-free rules before an
//! agent sends any unsolicited proactive offer:
//! - Working hours MUST be explicitly configured with a valid IANA timezone and
//!   allowed ISO-8601 weekdays (`1` = Monday .. `7` = Sunday).
//! - Declined topics are permanently suppressed until explicitly reopened.
//! - At most one offer may be sent per `min_offer_interval_secs` (default 24h).
//! - If the most recent offer is still `Pending` (unanswered), no further offers
//!   are allowed during `unanswered_cooldown_secs` (default 7 days).
//! - Missing, unconfigured, invalid, or corrupt state always fails closed (denies).

use std::collections::BTreeSet;

use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Canonical NIP-AE slug storing the JSON proactivity state document.
pub const PROACTIVITY_SLUG: &str = "mem/proactivity";

/// Current JSON schema version for [`ProactivityState`].
pub const PROACTIVITY_VERSION: u32 = 1;

/// Default minimum interval between any two proactive offers (24 hours).
pub const DEFAULT_MIN_OFFER_INTERVAL_SECS: u64 = 24 * 3600;

/// Default cooldown when the most recent proactive offer is unanswered (7 days).
pub const DEFAULT_UNANSWERED_COOLDOWN_SECS: u64 = 7 * 24 * 3600;

/// Maximum number of historical offers retained in [`ProactivityState::offers`].
pub const MAX_RETAINED_OFFERS: usize = 64;

/// Maximum allowed character length for a proactive offer summary.
pub const MAX_SUMMARY_CHARS: usize = 280;

/// Default working days (Monday through Friday, ISO-8601 `1..=5`).
pub const DEFAULT_WORKING_DAYS: [u8; 5] = [1, 2, 3, 4, 5];

/// Errors returned by proactivity validation and serialization helpers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProactivityError {
    /// Topic slug failed `^[a-z0-9][a-z0-9_-]{0,63}$`.
    #[error("invalid proactivity topic: {0}")]
    InvalidTopic(String),
    /// Offer summary was empty, oversized, or contained control characters.
    #[error("invalid proactivity summary: {0}")]
    InvalidSummary(String),
    /// Working hours or IANA timezone configuration was invalid.
    #[error("invalid working hours: {0}")]
    InvalidWorkingHours(String),
    /// Interval or cooldown value was invalid.
    #[error("invalid interval configuration: {0}")]
    InvalidInterval(String),
    /// Stored `mem/proactivity` JSON was malformed, wrong version, or invalid.
    #[error("corrupt proactivity state: {0}")]
    CorruptState(String),
    /// `record_offer` was attempted when `can_offer` denied the offer.
    #[error("proactive offer denied ({reason}): {message}")]
    OfferDenied {
        /// Machine-readable denial reason.
        reason: DenyReason,
        /// Human-readable denial explanation.
        message: String,
    },
}

/// Validate a proactivity topic slug (`^[a-z0-9][a-z0-9_-]{0,63}$`).
pub fn validate_topic(topic: &str) -> Result<(), ProactivityError> {
    if topic.is_empty() || topic.len() > 64 {
        return Err(ProactivityError::InvalidTopic(
            "topic must be 1..=64 ASCII bytes matching ^[a-z0-9][a-z0-9_-]{0,63}$".into(),
        ));
    }
    let bytes = topic.as_bytes();
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(ProactivityError::InvalidTopic(format!(
            "topic {topic:?} must start with [a-z0-9]"
        )));
    }
    if !bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    {
        return Err(ProactivityError::InvalidTopic(format!(
            "topic {topic:?} may contain only [a-z0-9_-]"
        )));
    }
    Ok(())
}

/// Validate a proactive offer summary (non-empty, `<= 280` chars, no control characters).
pub fn validate_summary(summary: &str) -> Result<String, ProactivityError> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(ProactivityError::InvalidSummary(
            "summary must not be empty".into(),
        ));
    }
    if trimmed.chars().count() > MAX_SUMMARY_CHARS {
        return Err(ProactivityError::InvalidSummary(format!(
            "summary exceeds {MAX_SUMMARY_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ProactivityError::InvalidSummary(
            "summary must not contain control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Parse a comma-separated list of ISO-8601 weekdays (`1` = Mon .. `7` = Sun).
pub fn parse_working_days_csv(raw: &str) -> Result<Vec<u8>, ProactivityError> {
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "empty day entry in --days {raw:?}"
            )));
        }
        let day: u8 = token.parse().map_err(|_| {
            ProactivityError::InvalidWorkingHours(format!(
                "invalid weekday {token:?}; expected integers 1 (Mon) through 7 (Sun)"
            ))
        })?;
        if !(1..=7).contains(&day) {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "weekday {day} out of range; expected 1 (Mon) through 7 (Sun)"
            )));
        }
        set.insert(day);
    }
    if set.is_empty() {
        return Err(ProactivityError::InvalidWorkingHours(
            "days must include at least one weekday (1..=7)".into(),
        ));
    }
    Ok(set.into_iter().collect())
}

/// Local working-hours window evaluated in an IANA timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingHours {
    /// IANA timezone name (e.g. `"America/New_York"`, `"UTC"`).
    pub tz: String,
    /// Inclusive local start hour (`0..=23`).
    pub start_hour: u8,
    /// Exclusive local end hour (`1..=24`, must satisfy `start_hour < end_hour`).
    pub end_hour: u8,
    /// Allowed ISO-8601 weekdays (`1` = Monday .. `7` = Sunday), sorted and deduplicated.
    pub days: Vec<u8>,
}

impl WorkingHours {
    /// Construct and validate a [`WorkingHours`] window.
    pub fn new(
        tz: impl Into<String>,
        start_hour: u8,
        end_hour: u8,
        days: Vec<u8>,
    ) -> Result<Self, ProactivityError> {
        let mut deduped = BTreeSet::new();
        for d in days {
            if !(1..=7).contains(&d) {
                return Err(ProactivityError::InvalidWorkingHours(format!(
                    "weekday {d} out of range 1..=7"
                )));
            }
            deduped.insert(d);
        }
        let wh = Self {
            tz: tz.into().trim().to_string(),
            start_hour,
            end_hour,
            days: deduped.into_iter().collect(),
        };
        wh.validate()?;
        Ok(wh)
    }

    /// Validate IANA timezone, hour bounds, and weekday list fail-closed.
    pub fn validate(&self) -> Result<TimeZone, ProactivityError> {
        let tz = TimeZone::get(&self.tz).map_err(|_| {
            ProactivityError::InvalidWorkingHours(format!("invalid IANA timezone {:?}", self.tz))
        })?;
        // Require canonical IANA casing/name so typos or loose aliases fail closed.
        if tz.iana_name() != Some(self.tz.as_str()) {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "invalid IANA timezone {:?}",
                self.tz
            )));
        }
        if self.start_hour > 23 {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "start_hour {} must be in 0..=23",
                self.start_hour
            )));
        }
        if !(1..=24).contains(&self.end_hour) {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "end_hour {} must be in 1..=24",
                self.end_hour
            )));
        }
        if self.start_hour >= self.end_hour {
            return Err(ProactivityError::InvalidWorkingHours(format!(
                "start_hour ({}) must be strictly less than end_hour ({})",
                self.start_hour, self.end_hour
            )));
        }
        if self.days.is_empty() || self.days.iter().any(|d| !(1..=7).contains(d)) {
            return Err(ProactivityError::InvalidWorkingHours(
                "days must be non-empty and contain only ISO-8601 weekdays 1..=7".into(),
            ));
        }
        Ok(tz)
    }

    /// Return whether `now_unix` falls inside this working-hours window.
    ///
    /// Fails closed (`Err`) if the timezone or working-hours bounds are invalid.
    pub fn is_active(&self, now_unix: u64) -> Result<bool, ProactivityError> {
        let tz = self.validate()?;
        let now_i64 = i64::try_from(now_unix).map_err(|_| {
            ProactivityError::InvalidWorkingHours("timestamp exceeds i64 range".into())
        })?;
        let ts = Timestamp::from_second(now_i64).map_err(|_| {
            ProactivityError::InvalidWorkingHours("timestamp out of UTC range".into())
        })?;
        let local = ts.to_zoned(tz);
        let weekday = local.weekday().to_monday_one_offset() as u8;
        let hour = local.hour() as u8;
        Ok(self.days.contains(&weekday) && hour >= self.start_hour && hour < self.end_hour)
    }
}

/// Lifecycle status of a recorded proactive offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferStatus {
    /// Sent and awaiting user response.
    Pending,
    /// User accepted or engaged positively with the offer.
    Accepted,
    /// User declined the offer; topic is suppressed until reopened.
    Declined,
}

/// Resolution outcome for `buzz mem proactivity resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferResolution {
    /// Mark topic offers accepted.
    Accepted,
    /// Mark topic offers declined and suppress future offers for this topic.
    Declined,
}

impl From<OfferResolution> for OfferStatus {
    fn from(value: OfferResolution) -> Self {
        match value {
            OfferResolution::Accepted => Self::Accepted,
            OfferResolution::Declined => Self::Declined,
        }
    }
}

/// One recorded proactive offer in the bounded ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactivityOffer {
    /// Topic slug for this offer.
    pub topic: String,
    /// Short summary of what was offered.
    pub summary: String,
    /// Unix timestamp (seconds) when the offer was recorded.
    pub offered_at: u64,
    /// Current status of the offer.
    pub status: OfferStatus,
    /// Unix timestamp (seconds) when the offer was resolved, if resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<u64>,
}

/// Machine-readable reason why a proactive offer was denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenyReason {
    /// `mem/proactivity` is absent or `working_hours` is not configured.
    NotConfigured,
    /// Stored `mem/proactivity` JSON is malformed or violates schema invariants.
    CorruptState,
    /// Requested topic slug failed validation.
    InvalidTopic,
    /// Configured IANA timezone or working-hours range is invalid.
    InvalidWorkingHours,
    /// Current local time is outside configured working days or hours.
    OutsideWorkingHours,
    /// Topic is in `declined_topics` and must be explicitly reopened first.
    TopicDeclined,
    /// Another offer was sent within `min_offer_interval_secs` (default 24h).
    RateLimited,
    /// The most recent offer is still `Pending` within `unanswered_cooldown_secs` (default 7d).
    UnansweredCooldown,
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::NotConfigured => "not_configured",
            Self::CorruptState => "corrupt_state",
            Self::InvalidTopic => "invalid_topic",
            Self::InvalidWorkingHours => "invalid_working_hours",
            Self::OutsideWorkingHours => "outside_working_hours",
            Self::TopicDeclined => "topic_declined",
            Self::RateLimited => "rate_limited",
            Self::UnansweredCooldown => "unanswered_cooldown",
        };
        f.write_str(s)
    }
}

/// Structured result of evaluating whether a proactive offer may be sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferDecision {
    /// `true` only when every policy gate passed.
    pub allowed: bool,
    /// Evaluated topic slug.
    pub topic: String,
    /// Machine-readable denial reason when `allowed == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DenyReason>,
    /// Human-readable explanation.
    pub message: String,
    /// Earliest Unix timestamp (seconds) when a cooldown/rate-limit gate clears, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_unix: Option<u64>,
}

impl OfferDecision {
    /// Construct an allow decision.
    pub fn allow(topic: impl Into<String>) -> Self {
        let topic = topic.into();
        Self {
            allowed: true,
            message: format!("proactive offer allowed for topic `{topic}`"),
            topic,
            reason: None,
            retry_after_unix: None,
        }
    }

    /// Construct a fail-closed deny decision.
    pub fn deny(
        topic: impl Into<String>,
        reason: DenyReason,
        message: impl Into<String>,
        retry_after_unix: Option<u64>,
    ) -> Self {
        Self {
            allowed: false,
            topic: topic.into(),
            reason: Some(reason),
            message: message.into(),
            retry_after_unix,
        }
    }
}

/// Encrypted NIP-AE `mem/proactivity` document (schema version 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProactivityState {
    /// Schema version (must equal [`PROACTIVITY_VERSION`]).
    pub version: u32,
    /// Configured local working hours; `None` always denies proactive offers.
    #[serde(default)]
    pub working_hours: Option<WorkingHours>,
    /// Minimum interval in seconds between any two proactive offers (default 24h).
    #[serde(default = "default_min_offer_interval_secs")]
    pub min_offer_interval_secs: u64,
    /// Cooldown in seconds when the latest offer is still `Pending` (default 7d).
    #[serde(default = "default_unanswered_cooldown_secs")]
    pub unanswered_cooldown_secs: u64,
    /// Topics explicitly declined by the user.
    #[serde(default)]
    pub declined_topics: BTreeSet<String>,
    /// Bounded history of recorded proactive offers (newest last, capped at 64).
    #[serde(default)]
    pub offers: Vec<ProactivityOffer>,
}

const fn default_min_offer_interval_secs() -> u64 {
    DEFAULT_MIN_OFFER_INTERVAL_SECS
}

const fn default_unanswered_cooldown_secs() -> u64 {
    DEFAULT_UNANSWERED_COOLDOWN_SECS
}

impl Default for ProactivityState {
    fn default() -> Self {
        Self::new()
    }
}

impl ProactivityState {
    /// Create a new unconfigured version-1 proactivity state (fail-closed until configured).
    pub fn new() -> Self {
        Self {
            version: PROACTIVITY_VERSION,
            working_hours: None,
            min_offer_interval_secs: DEFAULT_MIN_OFFER_INTERVAL_SECS,
            unanswered_cooldown_secs: DEFAULT_UNANSWERED_COOLDOWN_SECS,
            declined_topics: BTreeSet::new(),
            offers: Vec::new(),
        }
    }

    /// Parse and strictly validate a `mem/proactivity` JSON string.
    pub fn from_json(raw: &str) -> Result<Self, ProactivityError> {
        let state: Self = serde_json::from_str(raw)
            .map_err(|e| ProactivityError::CorruptState(format!("invalid JSON: {e}")))?;
        state.validate()?;
        Ok(state)
    }

    /// Serialize to compact JSON after validating invariants.
    pub fn to_json(&self) -> Result<String, ProactivityError> {
        self.validate()?;
        serde_json::to_string(self)
            .map_err(|e| ProactivityError::CorruptState(format!("serialize failed: {e}")))
    }

    /// Validate schema version, intervals, working hours, topics, and retention bounds.
    pub fn validate(&self) -> Result<(), ProactivityError> {
        if self.version != PROACTIVITY_VERSION {
            return Err(ProactivityError::CorruptState(format!(
                "unsupported version {} (expected {PROACTIVITY_VERSION})",
                self.version
            )));
        }
        if self.min_offer_interval_secs == 0 {
            return Err(ProactivityError::CorruptState(
                "min_offer_interval_secs must be > 0".into(),
            ));
        }
        if self.unanswered_cooldown_secs == 0 {
            return Err(ProactivityError::CorruptState(
                "unanswered_cooldown_secs must be > 0".into(),
            ));
        }
        if let Some(wh) = &self.working_hours {
            wh.validate()
                .map_err(|e| ProactivityError::CorruptState(e.to_string()))?;
        }
        for topic in &self.declined_topics {
            validate_topic(topic).map_err(|e| ProactivityError::CorruptState(e.to_string()))?;
        }
        if self.offers.len() > MAX_RETAINED_OFFERS {
            return Err(ProactivityError::CorruptState(format!(
                "offers length {} exceeds max retained {MAX_RETAINED_OFFERS}",
                self.offers.len()
            )));
        }
        for offer in &self.offers {
            validate_topic(&offer.topic)
                .map_err(|e| ProactivityError::CorruptState(e.to_string()))?;
        }
        Ok(())
    }

    /// Configure working hours and optional interval overrides while preserving
    /// declined topics and offer history.
    pub fn configure(
        &mut self,
        working_hours: WorkingHours,
        min_interval_hours: Option<u64>,
        unanswered_cooldown_days: Option<u64>,
    ) -> Result<(), ProactivityError> {
        working_hours.validate()?;
        if let Some(hours) = min_interval_hours {
            if !(1..=720).contains(&hours) {
                return Err(ProactivityError::InvalidInterval(
                    "min_interval_hours must be between 1 and 720".into(),
                ));
            }
            self.min_offer_interval_secs = hours * 3600;
        }
        if let Some(days) = unanswered_cooldown_days {
            if !(1..=365).contains(&days) {
                return Err(ProactivityError::InvalidInterval(
                    "unanswered_cooldown_days must be between 1 and 365".into(),
                ));
            }
            self.unanswered_cooldown_secs = days * 24 * 3600;
        }
        self.working_hours = Some(working_hours);
        Ok(())
    }

    /// Return the most recent offer by `(offered_at, insertion_index)`.
    pub fn latest_offer(&self) -> Option<&ProactivityOffer> {
        self.offers
            .iter()
            .enumerate()
            .max_by_key(|(idx, offer)| (offer.offered_at, *idx))
            .map(|(_, offer)| offer)
    }

    /// Evaluate all fail-closed proactivity rules for `topic` at `now_unix`.
    pub fn can_offer(&self, topic: &str, now_unix: u64) -> OfferDecision {
        if let Err(e) = validate_topic(topic) {
            return OfferDecision::deny(topic, DenyReason::InvalidTopic, e.to_string(), None);
        }

        if let Err(e) = self.validate() {
            return OfferDecision::deny(topic, DenyReason::CorruptState, e.to_string(), None);
        }

        let Some(wh) = &self.working_hours else {
            return OfferDecision::deny(
                topic,
                DenyReason::NotConfigured,
                "working hours are not configured; run `buzz mem proactivity configure` first",
                None,
            );
        };

        match wh.is_active(now_unix) {
            Ok(true) => {}
            Ok(false) => {
                return OfferDecision::deny(
                    topic,
                    DenyReason::OutsideWorkingHours,
                    format!(
                        "current time is outside configured working hours ({}: {:02}:00-{:02}:00, days {:?})",
                        wh.tz, wh.start_hour, wh.end_hour, wh.days
                    ),
                    None,
                );
            }
            Err(e) => {
                return OfferDecision::deny(
                    topic,
                    DenyReason::InvalidWorkingHours,
                    e.to_string(),
                    None,
                );
            }
        }

        if self.declined_topics.contains(topic) {
            return OfferDecision::deny(
                topic,
                DenyReason::TopicDeclined,
                format!("topic `{topic}` was declined; run `reopen` before offering again"),
                None,
            );
        }

        // Check global minimum interval across ALL retained offers (default 24h).
        if let Some(newest_ts) = self.offers.iter().map(|o| o.offered_at).max() {
            let elapsed = now_unix.saturating_sub(newest_ts);
            if now_unix <= newest_ts || elapsed < self.min_offer_interval_secs {
                let retry_after = newest_ts.saturating_add(self.min_offer_interval_secs);
                return OfferDecision::deny(
                    topic,
                    DenyReason::RateLimited,
                    format!(
                        "another proactive offer was sent within the last {}s (retry after unix {retry_after})",
                        self.min_offer_interval_secs
                    ),
                    Some(retry_after),
                );
            }
        }

        // Check unanswered cooldown on the most recent offer (default 7d).
        if let Some(latest) = self.latest_offer() {
            if latest.status == OfferStatus::Pending {
                let elapsed = now_unix.saturating_sub(latest.offered_at);
                if now_unix <= latest.offered_at || elapsed < self.unanswered_cooldown_secs {
                    let retry_after = latest
                        .offered_at
                        .saturating_add(self.unanswered_cooldown_secs);
                    return OfferDecision::deny(
                        topic,
                        DenyReason::UnansweredCooldown,
                        format!(
                            "most recent proactive offer (`{}`) is still pending within {}s cooldown (retry after unix {retry_after})",
                            latest.topic, self.unanswered_cooldown_secs
                        ),
                        Some(retry_after),
                    );
                }
            }
        }

        OfferDecision::allow(topic)
    }

    /// Gate on [`Self::can_offer`], then append a `Pending` offer and prune to [`MAX_RETAINED_OFFERS`].
    pub fn record_offer(
        &mut self,
        topic: &str,
        summary: &str,
        now_unix: u64,
    ) -> Result<ProactivityOffer, ProactivityError> {
        validate_topic(topic)?;
        let clean_summary = validate_summary(summary)?;

        let decision = self.can_offer(topic, now_unix);
        if !decision.allowed {
            return Err(ProactivityError::OfferDenied {
                reason: decision.reason.unwrap_or(DenyReason::CorruptState),
                message: decision.message,
            });
        }

        let offer = ProactivityOffer {
            topic: topic.to_string(),
            summary: clean_summary,
            offered_at: now_unix,
            status: OfferStatus::Pending,
            resolved_at: None,
        };
        self.offers.push(offer.clone());
        if self.offers.len() > MAX_RETAINED_OFFERS {
            let excess = self.offers.len() - MAX_RETAINED_OFFERS;
            self.offers.drain(0..excess);
        }
        Ok(offer)
    }

    /// Resolve pending offers for `topic` as accepted or declined and update `declined_topics`.
    ///
    /// Returns the number of pending offers updated. Even if zero pending offers
    /// matched, `Declined` still adds `topic` to `declined_topics` (preemptive opt-out).
    pub fn resolve_topic(
        &mut self,
        topic: &str,
        resolution: OfferResolution,
        now_unix: u64,
    ) -> Result<usize, ProactivityError> {
        validate_topic(topic)?;
        let mut updated = 0usize;
        let new_status: OfferStatus = resolution.into();
        for offer in &mut self.offers {
            if offer.topic == topic && offer.status == OfferStatus::Pending {
                offer.status = new_status;
                offer.resolved_at = Some(now_unix);
                updated += 1;
            }
        }
        match resolution {
            OfferResolution::Declined => {
                self.declined_topics.insert(topic.to_string());
            }
            OfferResolution::Accepted => {
                self.declined_topics.remove(topic);
            }
        }
        Ok(updated)
    }

    /// Remove `topic` from `declined_topics`, returning `true` if it was previously declined.
    pub fn reopen_topic(&mut self, topic: &str) -> Result<bool, ProactivityError> {
        validate_topic(topic)?;
        Ok(self.declined_topics.remove(topic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(rfc3339: &str) -> u64 {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp() as u64
    }

    fn configured_ny_state() -> ProactivityState {
        let mut state = ProactivityState::new();
        let wh = WorkingHours::new("America/New_York", 9, 17, vec![1, 2, 3, 4, 5]).unwrap();
        state.configure(wh, None, None).unwrap();
        state
    }

    #[test]
    fn unconfigured_state_denies_fail_closed() {
        let state = ProactivityState::new();
        let now = unix("2026-06-10T15:00:00Z"); // Wed 11:00 EDT
        let decision = state.can_offer("weekly-sync", now);
        assert!(!decision.allowed);
        assert_eq!(decision.reason, Some(DenyReason::NotConfigured));
    }

    #[test]
    fn working_hours_respects_iana_tz_dst_and_weekdays() {
        let state = configured_ny_state();

        // Summer (EDT = UTC-4): Wed 2026-06-10
        // 12:59 UTC = 08:59 EDT -> outside
        let d = state.can_offer("goal-a", unix("2026-06-10T12:59:59Z"));
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::OutsideWorkingHours));

        // 13:00 UTC = 09:00 EDT -> inside
        assert!(
            state
                .can_offer("goal-a", unix("2026-06-10T13:00:00Z"))
                .allowed
        );

        // 20:59 UTC = 16:59 EDT -> inside
        assert!(
            state
                .can_offer("goal-a", unix("2026-06-10T20:59:59Z"))
                .allowed
        );

        // 21:00 UTC = 17:00 EDT -> outside (end_hour exclusive)
        let d = state.can_offer("goal-a", unix("2026-06-10T21:00:00Z"));
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::OutsideWorkingHours));

        // Winter (EST = UTC-5): Wed 2026-01-14
        // 13:30 UTC = 08:30 EST -> outside
        assert!(
            !state
                .can_offer("goal-a", unix("2026-01-14T13:30:00Z"))
                .allowed
        );
        // 14:00 UTC = 09:00 EST -> inside
        assert!(
            state
                .can_offer("goal-a", unix("2026-01-14T14:00:00Z"))
                .allowed
        );

        // Weekend: Sat 2026-06-13 15:00 UTC = 11:00 EDT -> outside (day 6)
        let d = state.can_offer("goal-a", unix("2026-06-13T15:00:00Z"));
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::OutsideWorkingHours));
    }

    #[test]
    fn enforces_24h_cap_even_when_previous_offer_accepted() {
        let mut state = configured_ny_state();
        let t0 = unix("2026-06-08T15:00:00Z"); // Mon 11:00 EDT
        state
            .record_offer("goal-a", "Check in on goal A", t0)
            .unwrap();
        state
            .resolve_topic("goal-a", OfferResolution::Accepted, t0 + 60)
            .unwrap();

        // 23h59m59s later (Tue 10:59:59 EDT) -> still rate-limited
        let t_too_soon = t0 + DEFAULT_MIN_OFFER_INTERVAL_SECS - 1;
        let d = state.can_offer("goal-b", t_too_soon);
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::RateLimited));
        assert_eq!(
            d.retry_after_unix,
            Some(t0 + DEFAULT_MIN_OFFER_INTERVAL_SECS)
        );

        // Exactly 24h later (Tue 11:00 EDT) -> allowed
        let t_ok = t0 + DEFAULT_MIN_OFFER_INTERVAL_SECS;
        assert!(state.can_offer("goal-b", t_ok).allowed);
    }

    #[test]
    fn enforces_7d_unanswered_cooldown_when_latest_offer_pending() {
        let mut state = configured_ny_state();
        let t0 = unix("2026-06-08T15:00:00Z"); // Mon 11:00 EDT
        state.record_offer("goal-a", "Offer A", t0).unwrap();

        // 2 days later (Wed 11:00 EDT): past 24h cap, blocked by 7d unanswered cooldown
        let t_2d = t0 + 2 * 24 * 3600;
        let d = state.can_offer("goal-b", t_2d);
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::UnansweredCooldown));
        assert_eq!(
            d.retry_after_unix,
            Some(t0 + DEFAULT_UNANSWERED_COOLDOWN_SECS)
        );

        // Exactly 7 days later (Mon 2026-06-15 11:00 EDT): allowed
        let t_7d = t0 + DEFAULT_UNANSWERED_COOLDOWN_SECS;
        assert!(state.can_offer("goal-b", t_7d).allowed);
    }

    #[test]
    fn declined_topic_stays_blocked_until_reopened() {
        let mut state = configured_ny_state();
        let t0 = unix("2026-06-08T15:00:00Z");
        state
            .record_offer("ci-cleanup", "Offer CI cleanup", t0)
            .unwrap();
        let resolved = state
            .resolve_topic("ci-cleanup", OfferResolution::Declined, t0 + 120)
            .unwrap();
        assert_eq!(resolved, 1);
        assert!(state.declined_topics.contains("ci-cleanup"));

        // 10 days later (Thu 2026-06-18 11:00 EDT): still denied for declined topic, allowed for others
        let t_10d = t0 + 10 * 24 * 3600;
        let d = state.can_offer("ci-cleanup", t_10d);
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::TopicDeclined));
        assert!(state.can_offer("other-topic", t_10d).allowed);

        // Reopen restores eligibility
        assert!(state.reopen_topic("ci-cleanup").unwrap());
        assert!(!state.reopen_topic("ci-cleanup").unwrap());
        assert!(state.can_offer("ci-cleanup", t_10d).allowed);
    }

    #[test]
    fn trims_offer_history_at_64_entries() {
        let mut state = configured_ny_state();
        state.working_hours =
            Some(WorkingHours::new("UTC", 0, 24, vec![1, 2, 3, 4, 5, 6, 7]).unwrap());
        let mut t = unix("2026-01-01T12:00:00Z");
        for i in 0..70 {
            let topic = format!("topic-{i}");
            state
                .record_offer(&topic, &format!("Summary {i}"), t)
                .unwrap();
            state
                .resolve_topic(&topic, OfferResolution::Accepted, t + 10)
                .unwrap();
            t += DEFAULT_MIN_OFFER_INTERVAL_SECS;
        }
        assert_eq!(state.offers.len(), MAX_RETAINED_OFFERS);
        assert_eq!(state.offers.first().unwrap().topic, "topic-6");
        assert_eq!(state.offers.last().unwrap().topic, "topic-69");
    }

    #[test]
    fn corrupt_or_invalid_json_fails_closed() {
        for bad in [
            "",
            "{not json",
            r#"{"version": 2}"#,
            r#"{"version": 1, "unknown": true}"#,
            r#"{"version": 1, "working_hours": {"tz": "Mars/Olympus", "start_hour": 9, "end_hour": 17, "days": [1]}}"#,
            r#"{"version": 1, "working_hours": {"tz": "UTC", "start_hour": 17, "end_hour": 9, "days": [1]}}"#,
            r#"{"version": 1, "working_hours": {"tz": "UTC", "start_hour": 9, "end_hour": 17, "days": []}}"#,
            r#"{"version": 1, "min_offer_interval_secs": 0}"#,
            r#"{"version": 1, "declined_topics": ["INVALID TOPIC"]}"#,
        ] {
            assert!(
                ProactivityState::from_json(bad).is_err(),
                "corrupt payload {bad:?} must fail closed"
            );
        }
    }

    #[test]
    fn invalid_tz_in_struct_fails_closed_in_can_offer() {
        let mut state = configured_ny_state();
        state.working_hours.as_mut().unwrap().tz = "Not/A_Zone".into();
        let d = state.can_offer("goal-a", unix("2026-06-10T15:00:00Z"));
        assert!(!d.allowed);
        assert_eq!(d.reason, Some(DenyReason::CorruptState));
    }

    #[test]
    fn json_roundtrip_preserves_state() {
        let mut state = configured_ny_state();
        let t0 = unix("2026-06-08T15:00:00Z");
        state.record_offer("goal-a", "Ping on goal A", t0).unwrap();
        let raw = state.to_json().unwrap();
        let parsed = ProactivityState::from_json(&raw).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn parses_working_days_csv_and_rejects_invalid() {
        assert_eq!(parse_working_days_csv("5,1,3,1").unwrap(), vec![1, 3, 5]);
        assert!(parse_working_days_csv("").is_err());
        assert!(parse_working_days_csv("0,1").is_err());
        assert!(parse_working_days_csv("1,8").is_err());
        assert!(parse_working_days_csv("mon").is_err());
    }
}
