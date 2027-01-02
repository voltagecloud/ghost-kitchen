//! Model-account limits that a retry cannot repair.
//!
//! Both ACP adapters in the agent image report an exhausted model account as a
//! JSON-RPC internal error (`-32603`):
//!
//! - codex-acp sets `data.codexErrorInfo` to `usageLimitExceeded` and puts the
//!   provider's text ("Your workspace is out of credits. …") in
//!   `data.message`.
//! - claude-agent-acp sets `data.errorKind` to the Claude Agent SDK's
//!   assistant error (`billing_error`, `account_on_hold`) and appends the
//!   provider's text to `message` (`"Internal error: <text>"`).
//!
//! - `agy acp` (Antigravity CLI, the Gemini runtime) has no structured limit
//!   field. Its quota wording is matched as text: "You've reached your quota
//!   limit." and "You've reached your weekly quota limit. Resets <time>." for
//!   a spent plan quota, and "5-hour usage limit reached" for the rolling
//!   window. These strings come from the agy 1.5.29 binary; a live quota error
//!   has not been observed on the ACP wire yet.
//!
//! Older adapters send only the text, so a fixed set of provider phrases is
//! the fallback. Rate limits and overloads are transient and stay retryable:
//! a false positive drops a request that a retry would have served.

use crate::acp::AcpError;
use crate::pool::PromptOutcome;

/// A model account that cannot run another turn until someone acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountLimit {
    /// A subscription usage window is spent; `reset` is the provider's
    /// sanitized reset time, when it reported one.
    UsageLimit { reset: Option<String> },
    /// The account or workspace has no credits left.
    OutOfCredits,
    /// The provider has put the account on hold.
    AccountOnHold,
}

/// Provider phrases (after any `"Internal error: "` prefix) that mean the
/// account has no credits. Each is specific to billing, not to rate limits.
const OUT_OF_CREDITS_PREFIXES: &[&str] = &[
    "Your workspace is out of credits",
    "You hit your spend cap",
    "You're out of usage credits",
    "You're out of extra usage",
    "Your org is out of usage",
    "Credit balance is too low",
];

/// Longest provider reset text quoted back to the thread.
const MAX_RESET_LEN: usize = 64;

impl AccountLimit {
    /// Classify a failed turn from an adapter error or an agy quota notice.
    pub(crate) fn of(outcome: &PromptOutcome) -> Option<Self> {
        if let PromptOutcome::Error(AcpError::AgyQuotaNotice(text)) = outcome {
            return Self::from_text(text);
        }
        let PromptOutcome::Error(AcpError::AgentError {
            code: -32603,
            message,
            data,
        }) = outcome
        else {
            return None;
        };
        let data_str = |key: &str| {
            data.as_ref()
                .and_then(|data| data.get(key))
                .and_then(serde_json::Value::as_str)
        };
        if data_str("codexErrorInfo") == Some("usageLimitExceeded") {
            let text = data_str("message").unwrap_or_default();
            return Some(Self::from_text(text).unwrap_or(Self::UsageLimit { reset: None }));
        }
        match data_str("errorKind") {
            Some("billing_error") => return Some(Self::OutOfCredits),
            Some("account_on_hold") => return Some(Self::AccountOnHold),
            _ => {}
        }
        // The provider's own text, wherever the adapter put it: in
        // `data.message` without a structured code, or after the prefix.
        data_str("message")
            .and_then(Self::from_text)
            .or_else(|| Self::from_text(message.strip_prefix("Internal error: ")?))
            .or_else(|| Self::from_overage_notice(message))
    }

    // agy strips the warning frame before classification. RPC errors may
    // retain it. Require the entire notice to avoid matching quoted prose.
    fn from_overage_notice(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text
            .strip_prefix("⚠️ ")
            .or_else(|| text.strip_prefix("⚠ "))
            .unwrap_or(text);
        (text
            == "Your usage limit has been reached. Contact your administrator to enable overages.")
            .then_some(Self::UsageLimit { reset: None })
    }

    /// Match the provider's own wording, for adapters without structured data.
    pub(crate) fn from_text(text: &str) -> Option<Self> {
        if OUT_OF_CREDITS_PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            return Some(Self::OutOfCredits);
        }
        if let Some(limit) = Self::from_overage_notice(text).or_else(|| Self::from_agy_text(text)) {
            return Some(limit);
        }
        // Codex: "You've hit your 5-hour limit · resets 7:30pm (UTC)".
        // Claude: "You've hit your limit · resets 3pm (UTC)".
        let detail = text.strip_prefix("You've hit your ")?;
        let (limit, reset) = detail.split_once(" · resets ").unwrap_or((detail, ""));
        let known_limit = limit == "limit"
            || limit.strip_suffix(" limit").is_some_and(|name| {
                matches!(name, "weekly" | "usage")
                    || name
                        .strip_suffix("-hour")
                        .is_some_and(|hours| hours.parse::<u16>().is_ok_and(|hours| hours > 0))
            });
        known_limit.then(|| Self::UsageLimit {
            reset: sanitize_reset(reset),
        })
    }

    /// The reported reset as Unix seconds, when the provider's reset text is
    /// a plain UTC time: "3pm", "7:30pm (UTC)", or "Dec 14, 3pm (UTC)". A
    /// time without a date is the next such time after `now`. Any other
    /// zone or shape is `None`.
    pub(crate) fn resets_at(&self, now: i64) -> Option<i64> {
        let Self::UsageLimit { reset: Some(reset) } = self else {
            return None;
        };
        parse_reset(reset, now)
    }

    /// Antigravity CLI wording: a spent plan quota, with an optional named
    /// window and reset, or a spent rolling hour window.
    fn from_agy_text(text: &str) -> Option<Self> {
        if let Some(detail) = text.strip_prefix("You've reached your ") {
            let (limit, rest) = detail.split_once("quota limit.")?;
            let named = limit.is_empty()
                || limit.strip_suffix(' ').is_some_and(|name| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                });
            let reset = rest
                .trim()
                .strip_prefix("Resets ")
                .and_then(|reset| reset.strip_suffix('.'))
                .unwrap_or_default();
            return named.then(|| Self::UsageLimit {
                reset: sanitize_reset(reset),
            });
        }
        let (hours, rest) = text.split_once("-hour ")?;
        let window = matches!(
            rest.trim_end(),
            "usage limit reached" | "third-party usage limit reached"
        );
        (window && hours.parse::<u16>().is_ok_and(|hours| hours > 0))
            .then_some(Self::UsageLimit { reset: None })
    }

    /// Stable label for logs and activity records.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::UsageLimit { .. } => "usage_limit",
            Self::OutOfCredits => "out_of_credits",
            Self::AccountOnHold => "account_on_hold",
        }
    }

    /// The thread notice. The original request stays in the relay thread, so
    /// the requester can re-send it once the account can run again.
    pub(crate) fn notice(&self) -> String {
        match self {
            Self::UsageLimit { reset } => {
                let reset = reset
                    .as_deref()
                    .map(|reset| format!(" The reported reset is {reset}."))
                    .unwrap_or_default();
                format!(
                    "⚠️ I couldn't process the last request: this agent's model account \
                     reached its usage limit.{reset} Please re-send the request after the \
                     limit resets, or switch the agent to another account."
                )
            }
            Self::OutOfCredits => "⚠️ I couldn't process the last request: this agent's \
                model account is out of credits. Add credits or switch the agent to another \
                account, then re-send the request."
                .to_string(),
            Self::AccountOnHold => "⚠️ I couldn't process the last request: the provider \
                has put this agent's model account on hold. Resolve the hold or switch the \
                agent to another account, then re-send the request."
                .to_string(),
        }
    }
}

/// Parse a sanitized reset text in UTC; see [`AccountLimit::resets_at`].
fn parse_reset(reset: &str, now: i64) -> Option<i64> {
    use chrono::{Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
    let text = reset.trim();
    let text = match text.rsplit_once(" (") {
        Some((rest, zone)) => match zone.strip_suffix(')')? {
            "UTC" | "Etc/UTC" | "GMT" => rest,
            _ => return None,
        },
        None => text,
    };
    let (date, time) = match text.rsplit_once(", ").or_else(|| text.rsplit_once(" at ")) {
        Some((date, time)) => (Some(date.trim()), time.trim()),
        None => (None, text),
    };
    let lower = time.to_ascii_lowercase();
    let (clock, pm) = match (lower.strip_suffix("pm"), lower.strip_suffix("am")) {
        (Some(clock), _) => (clock.trim(), true),
        (_, Some(clock)) => (clock.trim(), false),
        _ => return None,
    };
    let (hour, minute) = match clock.split_once(':') {
        Some((hour, minute)) => (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?),
        None => (clock.parse::<u32>().ok()?, 0),
    };
    if !(1..=12).contains(&hour) || minute > 59 {
        return None;
    }
    let hour = hour % 12 + if pm { 12 } else { 0 };
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let now_at = Utc.timestamp_opt(now, 0).single()?;
    let at = match date {
        None => {
            let today = now_at.date_naive().and_time(time).and_utc();
            if today.timestamp() > now {
                today
            } else {
                today + Duration::days(1)
            }
        }
        Some(date) => {
            let (month, day) = date.split_once(' ')?;
            let month = MONTHS
                .iter()
                .position(|name| {
                    let month = month.to_ascii_lowercase();
                    month.len() >= 3 && name.starts_with(&month)
                })
                .and_then(|index| u32::try_from(index + 1).ok())?;
            let day = day.trim().parse::<u32>().ok()?;
            let on = |year| {
                NaiveDate::from_ymd_opt(year, month, day).map(|d| d.and_time(time).and_utc())
            };
            let this_year = on(now_at.year())?;
            // A date well in the past is next year's (a December reset read
            // in January's terms, or the reverse).
            if this_year.timestamp() < now - 24 * 60 * 60 {
                on(now_at.year() + 1)?
            } else {
                this_year
            }
        }
    };
    Some(at.timestamp())
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Keep a reset time only when it is short and plainly a time or date, so
/// provider text cannot inject markup or mentions into the thread notice.
fn sanitize_reset(reset: &str) -> Option<String> {
    let valid = !reset.is_empty()
        && reset.len() <= MAX_RESET_LEN
        && reset
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " :.,+-/()".contains(ch));
    valid.then(|| reset.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn error(message: &str, data: Option<serde_json::Value>) -> PromptOutcome {
        PromptOutcome::Error(AcpError::AgentError {
            code: -32603,
            message: message.into(),
            data,
        })
    }

    #[test]
    fn codex_usage_limit_data_is_classified_from_structured_field() {
        // Wire shape from codex-acp 2.1.1 when the ChatGPT workspace is empty.
        let outcome = error(
            "Internal error",
            Some(json!({
                "message": "Your workspace is out of credits. Add credits to continue.",
                "codexErrorInfo": "usageLimitExceeded",
            })),
        );
        assert_eq!(AccountLimit::of(&outcome), Some(AccountLimit::OutOfCredits));

        let window = error(
            "Internal error",
            Some(json!({
                "message": "You've hit your weekly limit · resets Dec 14, 9:00am (UTC)",
                "codexErrorInfo": "usageLimitExceeded",
            })),
        );
        assert_eq!(
            AccountLimit::of(&window),
            Some(AccountLimit::UsageLimit {
                reset: Some("Dec 14, 9:00am (UTC)".into())
            })
        );

        // Unknown wording still counts: the structured code is authoritative.
        let unknown = error(
            "Internal error",
            Some(json!({"codexErrorInfo": "usageLimitExceeded"})),
        );
        assert_eq!(
            AccountLimit::of(&unknown),
            Some(AccountLimit::UsageLimit { reset: None })
        );
    }

    /// The exact error a hosted Codex worker reported in staging when its
    /// ChatGPT workspace ran out of credits, in every shape an adapter can
    /// send it, and the Claude equivalents. Each is `out_of_credits`, which
    /// the manager reads from the stop record to mark the account and
    /// select another one for the next launch.
    /// Mutation: drop the `data.message` fallback → the unstructured
    /// `data` shape is retried instead of stopping.
    #[test]
    fn the_staging_out_of_credits_text_is_classified_in_every_wire_shape() {
        const TEXT: &str = "Your workspace is out of credits. Add credits to continue.";
        for (message, data) in [
            (
                "Internal error".to_owned(),
                Some(json!({"message": TEXT, "codexErrorInfo": "usageLimitExceeded"})),
            ),
            ("Internal error".to_owned(), Some(json!({"message": TEXT}))),
            (
                "Internal error".to_owned(),
                Some(json!({"message": TEXT, "codexErrorInfo": "other"})),
            ),
            (format!("Internal error: {TEXT}"), None),
            (
                "Internal error: Credit balance is too low".to_owned(),
                Some(json!({"errorKind": "billing_error"})),
            ),
            ("Internal error: You're out of extra usage".to_owned(), None),
            (
                "Internal error: Your org is out of usage credits".to_owned(),
                None,
            ),
        ] {
            let limit = AccountLimit::of(&error(&message, data.clone()));
            assert_eq!(
                limit,
                Some(AccountLimit::OutOfCredits),
                "{message} {data:?}"
            );
            assert_eq!(limit.unwrap().label(), "out_of_credits");
        }
    }

    #[test]
    fn overage_notice_requires_the_complete_provider_message() {
        const WARNING: &str =
            "⚠ Your usage limit has been reached. Contact your administrator to enable overages.";
        for outcome in [
            error(WARNING, None),
            error("Internal error", Some(json!({"message": WARNING}))),
            error(&format!("Internal error: {WARNING}"), None),
        ] {
            assert_eq!(
                AccountLimit::of(&outcome),
                Some(AccountLimit::UsageLimit { reset: None })
            );
        }
        for text in [
            format!("quoted: {WARNING}"),
            format!("'{WARNING}'"),
            format!("{WARNING} Example only."),
            "Your usage limit has been reached.".into(),
        ] {
            assert_eq!(
                AccountLimit::of(&error("Internal error", Some(json!({"message": text})))),
                None
            );
        }
    }

    #[test]
    fn claude_error_kinds_are_classified() {
        let billing = error(
            "Internal error: Credit balance is too low",
            Some(json!({"errorKind": "billing_error"})),
        );
        assert_eq!(AccountLimit::of(&billing), Some(AccountLimit::OutOfCredits));

        let hold = error(
            "Internal error",
            Some(json!({"errorKind": "account_on_hold"})),
        );
        assert_eq!(AccountLimit::of(&hold), Some(AccountLimit::AccountOnHold));

        let window = error(
            "Internal error: You've hit your limit · resets 3pm (UTC)",
            None,
        );
        assert_eq!(
            AccountLimit::of(&window),
            Some(AccountLimit::UsageLimit {
                reset: Some("3pm (UTC)".into())
            })
        );
    }

    #[test]
    fn agy_quota_wording_is_classified() {
        let spent = error("Internal error: You've reached your quota limit.", None);
        assert_eq!(
            AccountLimit::of(&spent),
            Some(AccountLimit::UsageLimit { reset: None })
        );
        let weekly = error(
            "Internal error: You've reached your weekly quota limit. Resets Dec 14, 9:00am (UTC).",
            None,
        );
        assert_eq!(
            AccountLimit::of(&weekly),
            Some(AccountLimit::UsageLimit {
                reset: Some("Dec 14, 9:00am (UTC)".into())
            })
        );
        for window in [
            "Internal error: 5-hour usage limit reached",
            "Internal error: 5-hour third-party usage limit reached",
        ] {
            assert_eq!(
                AccountLimit::of(&error(window, None)),
                Some(AccountLimit::UsageLimit { reset: None }),
                "{window}"
            );
        }
        // Unrelated or malformed wording stays retryable.
        for text in [
            "Internal error: You've reached your quota",
            "Internal error: You've reached your <b>x</b> quota limit.",
            "Internal error: 0-hour usage limit reached",
            "Internal error: 5-hour tool limit reached",
            "Internal error: image generation quota exceeded, try again later",
        ] {
            assert_eq!(AccountLimit::of(&error(text, None)), None, "{text}");
        }
    }

    #[test]
    fn transient_and_unrelated_errors_stay_retryable() {
        for (message, data) in [
            ("Internal error: rate limited", None),
            ("Internal error", Some(json!({"errorKind": "rate_limit"}))),
            ("Internal error", Some(json!({"errorKind": "overloaded"}))),
            (
                "Internal error",
                Some(json!({"codexErrorInfo": "serverOverloaded"})),
            ),
            ("Internal error: You've hit your tool limit", None),
            ("Internal error", None),
        ] {
            assert_eq!(AccountLimit::of(&error(message, data)), None, "{message}");
        }
        // Another code with billing wording is not an adapter turn failure.
        let other_code = PromptOutcome::Error(AcpError::AgentError {
            code: -32000,
            message: "Internal error: Credit balance is too low".into(),
            data: None,
        });
        assert_eq!(AccountLimit::of(&other_code), None);
    }

    #[test]
    fn notice_quotes_only_a_plain_reset_time() {
        let reset = |text: &str| {
            AccountLimit::of(&error(
                &format!("Internal error: You've hit your 5-hour limit · resets {text}"),
                None,
            ))
        };
        let notice = reset("7:30pm (UTC)").unwrap().notice();
        assert!(notice.contains("The reported reset is 7:30pm (UTC)."));
        assert!(notice.contains("re-send"));
        assert_eq!(
            reset("<@everyone> [link](x)"),
            Some(AccountLimit::UsageLimit { reset: None })
        );
        assert_eq!(
            reset(&"9".repeat(MAX_RESET_LEN + 1)),
            Some(AccountLimit::UsageLimit { reset: None })
        );
    }

    /// 2026-12-12T03:00:00Z.
    const NOW: i64 = 1_797_044_400;

    fn usage(reset: &str) -> AccountLimit {
        AccountLimit::UsageLimit {
            reset: sanitize_reset(reset),
        }
    }

    #[test]
    fn plain_utc_reset_times_parse_to_the_next_occurrence() {
        // Later today.
        assert_eq!(usage("3pm (UTC)").resets_at(NOW), Some(NOW + 12 * 3600));
        assert_eq!(usage("7:30pm").resets_at(NOW), Some(NOW + 16 * 3600 + 1800));
        // Already past today: tomorrow.
        assert_eq!(usage("2am (UTC)").resets_at(NOW), Some(NOW + 23 * 3600));
        assert_eq!(usage("12am (UTC)").resets_at(NOW), Some(NOW + 21 * 3600));
        // A dated reset.
        assert_eq!(
            usage("Dec 14, 3pm (UTC)").resets_at(NOW),
            Some(NOW + 2 * 86_400 + 12 * 3600)
        );
        assert_eq!(
            usage("Jan 2 at 9am (UTC)").resets_at(NOW),
            Some(1_798_880_400)
        );
    }

    #[test]
    fn other_zones_and_shapes_have_no_reset() {
        for reset in [
            "3pm (America/New_York)",
            "soon",
            "13pm",
            "3:75pm",
            "Smarch 4, 3pm",
        ] {
            assert_eq!(usage(reset).resets_at(NOW), None, "{reset}");
        }
        assert_eq!(
            AccountLimit::UsageLimit { reset: None }.resets_at(NOW),
            None
        );
        assert_eq!(AccountLimit::OutOfCredits.resets_at(NOW), None);
    }
}
