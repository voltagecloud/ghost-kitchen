//! Typed NIP-01 relay refusal reasons (`rate-limited:`, `auth-required:`, `restricted:`).
//!
//! Shared between `buzz-relay` (producer of `OK`, `CLOSED`, `NOTICE`, and HTTP
//! bridge refusal strings) and relay clients (`buzz-acp`) so both sides format
//! and parse the exact same wire strings through one canonical codec.

use std::borrow::Cow;
use std::fmt;

/// Specific `rate-limited:` refusal reasons emitted by the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitReason {
    /// Principal quota exceeded with an explicit retry delay in seconds.
    QuotaExceeded {
        /// Seconds until the quota window resets.
        retry_in_secs: u64,
    },
    /// Shared admission limiter is temporarily unavailable.
    SharedAdmissionUnavailable,
    /// Too many concurrent requests in flight on one connection.
    TooManyConcurrentRequests,
    /// Unrecognized `rate-limited:` detail, optionally carrying a parsed retry hint.
    Other {
        /// Detail text after `rate-limited:` (trimmed).
        detail: String,
        /// Parsed `retry in {N}s` hint, if present.
        retry_in_secs: Option<u64>,
    },
}

/// Payload for a `rate-limited:` refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitedRefusal {
    /// Structured rate-limit reason and optional retry hint.
    pub reason: RateLimitReason,
}

impl RateLimitedRefusal {
    /// Seconds to wait before retrying, if the relay advertised a `retry in {N}s` hint.
    pub fn retry_in_secs(&self) -> Option<u64> {
        match &self.reason {
            RateLimitReason::QuotaExceeded { retry_in_secs } => Some(*retry_in_secs),
            RateLimitReason::SharedAdmissionUnavailable
            | RateLimitReason::TooManyConcurrentRequests => None,
            RateLimitReason::Other { retry_in_secs, .. } => *retry_in_secs,
        }
    }
}

/// Payload for an `auth-required:` refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequiredRefusal {
    /// Detail text after `auth-required:` (trimmed).
    pub detail: String,
}

/// Specific `restricted:` refusal reasons shared between relay and clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestrictedReason {
    /// Caller is not a member of the addressed channel (`restricted: not a channel member`).
    NotChannelMember,
    /// Caller's access to the addressed channel was revoked (`restricted: channel access revoked`).
    ChannelAccessRevoked,
    /// Caller's auth grant lacks required scope (`restricted: insufficient scope`).
    InsufficientScope,
    /// Unrecognized suffix after `restricted:`, including original whitespace.
    Other(String),
}

/// Payload for a `restricted:` refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestrictedRefusal {
    /// Structured restriction reason.
    pub reason: RestrictedReason,
}

impl RestrictedRefusal {
    /// Whether this refusal denies access to a single channel (so a client can
    /// drop just that channel subscription and keep the WebSocket open).
    pub fn is_channel_access_denied(&self) -> bool {
        matches!(
            self.reason,
            RestrictedReason::NotChannelMember | RestrictedReason::ChannelAccessRevoked
        )
    }
}

/// Payload for a refusal that does not carry `rate-limited:`, `auth-required:`,
/// or `restricted:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherRelayRefusal {
    /// Raw message text from the relay.
    pub raw: String,
}

/// Typed classification of a NIP-01 relay refusal message (`OK`, `CLOSED`, `NOTICE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayRefusal {
    /// `rate-limited: ...`
    RateLimited(RateLimitedRefusal),
    /// `auth-required: ...`
    AuthRequired(AuthRequiredRefusal),
    /// `restricted: ...`
    Restricted(RestrictedRefusal),
    /// Any other refusal text (e.g., `invalid:`, `error:`, or unprefixed text).
    Other(OtherRelayRefusal),
}

impl RelayRefusal {
    /// Canonical wire spelling for [`Self::not_channel_member`].
    pub const NOT_CHANNEL_MEMBER_WIRE: &'static str = "restricted: not a channel member";
    const CHANNEL_ACCESS_REVOKED_WIRE: &'static str = "restricted: channel access revoked";
    const INSUFFICIENT_SCOPE_WIRE: &'static str = "restricted: insufficient scope";
    const SHARED_ADMISSION_UNAVAILABLE_WIRE: &'static str =
        "rate-limited: shared admission unavailable";
    const TOO_MANY_CONCURRENT_REQUESTS_WIRE: &'static str =
        "rate-limited: too many concurrent requests";

    /// `restricted: not a channel member`
    pub fn not_channel_member() -> Self {
        Self::Restricted(RestrictedRefusal {
            reason: RestrictedReason::NotChannelMember,
        })
    }

    /// `restricted: channel access revoked`
    pub fn channel_access_revoked() -> Self {
        Self::Restricted(RestrictedRefusal {
            reason: RestrictedReason::ChannelAccessRevoked,
        })
    }

    /// `restricted: insufficient scope`
    pub fn insufficient_scope() -> Self {
        Self::Restricted(RestrictedRefusal {
            reason: RestrictedReason::InsufficientScope,
        })
    }

    /// `auth-required: not authenticated`
    pub fn not_authenticated() -> Self {
        Self::AuthRequired(AuthRequiredRefusal {
            detail: "not authenticated".to_owned(),
        })
    }

    /// `rate-limited: quota exceeded; retry in {retry_in_secs}s`
    pub fn quota_exceeded(retry_in_secs: u64) -> Self {
        Self::RateLimited(RateLimitedRefusal {
            reason: RateLimitReason::QuotaExceeded { retry_in_secs },
        })
    }

    /// `rate-limited: shared admission unavailable`
    pub fn shared_admission_unavailable() -> Self {
        Self::RateLimited(RateLimitedRefusal {
            reason: RateLimitReason::SharedAdmissionUnavailable,
        })
    }

    /// `rate-limited: too many concurrent requests`
    pub fn too_many_concurrent_requests() -> Self {
        Self::RateLimited(RateLimitedRefusal {
            reason: RateLimitReason::TooManyConcurrentRequests,
        })
    }

    /// Format this refusal into its exact NIP-01 wire string.
    pub fn to_wire(&self) -> Cow<'static, str> {
        match self {
            Self::RateLimited(rl) => match &rl.reason {
                RateLimitReason::QuotaExceeded { retry_in_secs } => Cow::Owned(format!(
                    "rate-limited: quota exceeded; retry in {retry_in_secs}s"
                )),
                RateLimitReason::SharedAdmissionUnavailable => {
                    Cow::Borrowed(Self::SHARED_ADMISSION_UNAVAILABLE_WIRE)
                }
                RateLimitReason::TooManyConcurrentRequests => {
                    Cow::Borrowed(Self::TOO_MANY_CONCURRENT_REQUESTS_WIRE)
                }
                RateLimitReason::Other { detail, .. } => {
                    if detail.is_empty() {
                        Cow::Borrowed("rate-limited:")
                    } else {
                        Cow::Owned(format!("rate-limited: {detail}"))
                    }
                }
            },
            Self::AuthRequired(auth) => {
                if auth.detail.is_empty() {
                    Cow::Borrowed("auth-required:")
                } else {
                    Cow::Owned(format!("auth-required: {}", auth.detail))
                }
            }
            Self::Restricted(restricted) => match &restricted.reason {
                RestrictedReason::NotChannelMember => Cow::Borrowed(Self::NOT_CHANNEL_MEMBER_WIRE),
                RestrictedReason::ChannelAccessRevoked => {
                    Cow::Borrowed(Self::CHANNEL_ACCESS_REVOKED_WIRE)
                }
                RestrictedReason::InsufficientScope => Cow::Borrowed(Self::INSUFFICIENT_SCOPE_WIRE),
                RestrictedReason::Other(suffix) => Cow::Owned(format!("restricted:{suffix}")),
            },
            Self::Other(other) => Cow::Owned(other.raw.clone()),
        }
    }

    /// Parse a NIP-01 relay refusal message once into a typed [`RelayRefusal`].
    pub fn parse(raw: &str) -> Self {
        if let Some(rest) = raw.strip_prefix("rate-limited:") {
            let detail = rest.trim();
            let reason = if let Some(secs) = detail
                .strip_prefix("quota exceeded; retry in ")
                .and_then(|s| s.strip_suffix('s'))
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u64>().ok())
            {
                RateLimitReason::QuotaExceeded {
                    retry_in_secs: secs,
                }
            } else if detail == "shared admission unavailable" {
                RateLimitReason::SharedAdmissionUnavailable
            } else if detail == "too many concurrent requests" {
                RateLimitReason::TooManyConcurrentRequests
            } else {
                RateLimitReason::Other {
                    detail: detail.to_owned(),
                    retry_in_secs: parse_retry_hint(detail),
                }
            };
            return Self::RateLimited(RateLimitedRefusal { reason });
        }

        if let Some(rest) = raw.strip_prefix("auth-required:") {
            return Self::AuthRequired(AuthRequiredRefusal {
                detail: rest.trim().to_owned(),
            });
        }

        if let Some(rest) = raw.strip_prefix("restricted:") {
            // Only the relay's exact CLOSED reasons authorize dropping a channel.
            let reason = match raw {
                Self::NOT_CHANNEL_MEMBER_WIRE => RestrictedReason::NotChannelMember,
                Self::CHANNEL_ACCESS_REVOKED_WIRE => RestrictedReason::ChannelAccessRevoked,
                Self::INSUFFICIENT_SCOPE_WIRE => RestrictedReason::InsufficientScope,
                _ => RestrictedReason::Other(rest.to_owned()),
            };
            return Self::Restricted(RestrictedRefusal { reason });
        }

        Self::Other(OtherRelayRefusal {
            raw: raw.to_owned(),
        })
    }

    /// Whether this refusal is an exact per-channel access denial
    /// (`restricted: not a channel member` or `restricted: channel access revoked`).
    pub fn is_channel_access_denied(&self) -> bool {
        matches!(self, Self::Restricted(restricted) if restricted.is_channel_access_denied())
    }

    /// Seconds to wait before retrying when this is a `rate-limited:` refusal
    /// carrying a `retry in {N}s` hint.
    pub fn rate_limit_retry_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited(rl) => rl.retry_in_secs(),
            _ => None,
        }
    }

    /// Whether receiving this refusal on a `CLOSED` frame (after per-channel
    /// access denials and rate limits have been handled) requires reconnecting
    /// and re-authenticating the WebSocket.
    pub fn requires_reconnect_on_closed(&self) -> bool {
        match self {
            Self::AuthRequired(_) | Self::Restricted(_) => true,
            Self::RateLimited(_) => false,
            Self::Other(other) => {
                other.raw.starts_with("auth-required")
                    || other.raw.starts_with("restricted")
                    || other.raw.contains("auth")
            }
        }
    }

    /// Whether receiving this refusal on an `OK(false)` frame indicates an
    /// authentication rejection requiring reconnect.
    pub fn is_auth_rejection_on_ok(&self) -> bool {
        match self {
            Self::AuthRequired(_) => true,
            Self::Other(other) => other.raw.starts_with("auth"),
            Self::RateLimited(_) | Self::Restricted(_) => false,
        }
    }
}

impl fmt::Display for RelayRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

fn parse_retry_hint(msg: &str) -> Option<u64> {
    let after = msg.split("retry in ").nth(1)?;
    let len = after.bytes().take_while(u8::is_ascii_digit).count();
    after[..len].parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_round_trip_for_canonical_relay_refusals() {
        let cases = [
            (
                RelayRefusal::not_channel_member(),
                "restricted: not a channel member",
                true,
                None,
            ),
            (
                RelayRefusal::channel_access_revoked(),
                "restricted: channel access revoked",
                true,
                None,
            ),
            (
                RelayRefusal::insufficient_scope(),
                "restricted: insufficient scope",
                false,
                None,
            ),
            (
                RelayRefusal::not_authenticated(),
                "auth-required: not authenticated",
                false,
                None,
            ),
            (
                RelayRefusal::quota_exceeded(12),
                "rate-limited: quota exceeded; retry in 12s",
                false,
                Some(12),
            ),
            (
                RelayRefusal::quota_exceeded(0),
                "rate-limited: quota exceeded; retry in 0s",
                false,
                Some(0),
            ),
            (
                RelayRefusal::shared_admission_unavailable(),
                "rate-limited: shared admission unavailable",
                false,
                None,
            ),
            (
                RelayRefusal::too_many_concurrent_requests(),
                "rate-limited: too many concurrent requests",
                false,
                None,
            ),
        ];

        for (refusal, expected_wire, channel_denied, retry_secs) in cases {
            assert_eq!(refusal.to_wire(), expected_wire);
            let parsed = RelayRefusal::parse(expected_wire);
            assert_eq!(parsed, refusal);
            assert_eq!(parsed.is_channel_access_denied(), channel_denied);
            assert_eq!(parsed.rate_limit_retry_secs(), retry_secs);
        }
    }

    #[test]
    fn noncanonical_restrictions_never_drop_a_channel() {
        for raw in [
            "restricted:not a channel member",
            "restricted:  not a channel member",
            "restricted: channel access revoked ",
            "restricted: channel access revoked elsewhere",
        ] {
            let parsed = RelayRefusal::parse(raw);
            assert!(!parsed.is_channel_access_denied());
            assert!(parsed.requires_reconnect_on_closed());
            assert_eq!(parsed.to_wire(), raw);
        }
    }

    #[test]
    fn generic_rate_limit_hint_and_unclassified_messages() {
        let parsed = RelayRefusal::parse("rate-limited: retry in 5s");
        assert_eq!(parsed.rate_limit_retry_secs(), Some(5));
        assert!(!parsed.requires_reconnect_on_closed());

        let unknown_restricted = RelayRefusal::parse("restricted: not a channel member (extra)");
        assert!(!unknown_restricted.is_channel_access_denied());
        assert!(unknown_restricted.requires_reconnect_on_closed());

        let legacy_auth = RelayRefusal::parse("auth-required");
        assert!(legacy_auth.requires_reconnect_on_closed());
        assert!(legacy_auth.is_auth_rejection_on_ok());

        let plain = RelayRefusal::parse("not a rate limit message");
        assert_eq!(plain.rate_limit_retry_secs(), None);
        assert!(!plain.is_channel_access_denied());
        assert!(!plain.requires_reconnect_on_closed());
        assert!(!plain.is_auth_rejection_on_ok());
    }
}
