//! INFO diagnostics for workflow prompts that name a watched agent, so a
//! missing wake can be traced from receipt to launch outcome.
//!
//! Every field is a fixed code, a small counter or a hashed correlation. No
//! event, channel or key ID, content, URL, payload or error text is logged.
//! Nothing here affects admission, delivery or launch.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use buzz_session_control::RefusalCode;
use nostr::hashes::{sha256, Hash};
use nostr::{Event, PublicKey};

use super::registry::Identity;

const REMEMBERED: usize = 256;
const WINDOW: Duration = Duration::from_secs(60);
const LINES_PER_WINDOW: u32 = 240;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Live,
    History,
}

/// Why the listener did not journal a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Skip {
    SwarmManaged,
    BeforeActivation,
    Oversized,
    InvalidOwnerConversation,
    NotDelegatedSharingDisabled,
    InvalidTaskScope,
}

impl Skip {
    fn code(self) -> &'static str {
        match self {
            Self::SwarmManaged => "swarm_managed",
            Self::BeforeActivation => "before_activation",
            Self::Oversized => "oversized",
            Self::InvalidOwnerConversation => "invalid_owner_conversation",
            Self::NotDelegatedSharingDisabled => "not_delegated_sharing_disabled",
            Self::InvalidTaskScope => "invalid_task_scope",
        }
    }
}

/// What happens to the journaled prompt after a launch attempt.
#[derive(Clone, Copy)]
pub(super) enum Next {
    Retry,
    AwaitRestore,
    GiveUp,
}

pub(super) enum Step<'a> {
    Received(Source),
    Skipped(Skip),
    Enqueued,
    AlreadyCompleted,
    EnqueueFailed,
    LaunchAttempt(u8),
    Accepted,
    /// The agent's listing is no longer remote: completed without a launch.
    NoLongerRemote,
    Refused(&'a RefusalCode, Next),
}

pub(super) struct Trace {
    correlation: String,
}

impl Trace {
    /// Only kind 9 prompts whose workflow tags name this agent are traced.
    /// This reads unverified tags and grants nothing; output is rate limited.
    pub fn of(identity: &Identity, event: &Event) -> Option<Self> {
        let agent = identity.keys.public_key();
        let hex = agent.to_hex();
        let has = |expected: [&str; 2]| event.tags.iter().any(|tag| tag.as_slice() == expected);
        (event.kind.as_u16() == 9
            && has(["buzz:workflow", "true"])
            && has(["buzz:workflow-mention", &hex]))
        .then(|| Self {
            correlation: correlation(agent, event),
        })
    }

    /// Whether to report this delivery. A live delivery is always reported;
    /// history replays each prompt on every reconnect, so only its first
    /// sighting by this process is.
    pub fn reports(&self, source: Source) -> bool {
        lock().first_sighting(&self.correlation) || source == Source::Live
    }

    pub fn record(&self, step: Step<'_>) {
        if !lock().budget(Instant::now()) {
            return;
        }
        let (stage, reason, next, attempt) = match step {
            Step::Received(Source::Live) => ("received", "live", "", 0),
            Step::Received(Source::History) => ("received", "history", "", 0),
            Step::Skipped(skip) => ("skipped", skip.code(), "", 0),
            Step::Enqueued => ("enqueued", "", "", 0),
            Step::AlreadyCompleted => ("deduplicated", "already_completed", "", 0),
            Step::EnqueueFailed => ("enqueue_failed", "", "", 0),
            Step::LaunchAttempt(attempt) => ("launch_attempt", "", "", attempt),
            Step::Accepted => ("outcome", "accepted", "", 0),
            Step::NoLongerRemote => ("outcome", "no_longer_remote", "", 0),
            Step::Refused(code, next) => (
                "outcome",
                code.metric_label(),
                match next {
                    Next::Retry => "retry",
                    Next::AwaitRestore => "await_restore",
                    Next::GiveUp => "give_up",
                },
                0,
            ),
        };
        tracing::info!(
            correlation = %self.correlation,
            stage,
            reason,
            next,
            attempt,
            "workflow mention trace"
        );
    }
}

/// The first 8 bytes of SHA-256 over a domain label, the agent key and the
/// event ID. An operator holding both can recompute it.
pub(super) fn correlation(agent: PublicKey, event: &Event) -> String {
    let mut input = b"buzz-mention-trace:v1".to_vec();
    input.extend_from_slice(&agent.to_bytes());
    input.extend_from_slice(event.id.as_bytes());
    let mut digest = sha256::Hash::hash(&input).to_string();
    digest.truncate(16);
    digest
}

struct Limits {
    seen: VecDeque<String>,
    window: Instant,
    lines: u32,
}

impl Limits {
    fn new(now: Instant) -> Self {
        Self {
            seen: VecDeque::new(),
            window: now,
            lines: 0,
        }
    }

    fn first_sighting(&mut self, correlation: &str) -> bool {
        if self.seen.iter().any(|seen| seen == correlation) {
            return false;
        }
        if self.seen.len() >= REMEMBERED {
            self.seen.pop_front();
        }
        self.seen.push_back(correlation.to_owned());
        true
    }

    fn budget(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window) >= WINDOW {
            self.window = now;
            self.lines = 0;
        }
        if self.lines >= LINES_PER_WINDOW {
            return false;
        }
        self.lines += 1;
        true
    }
}

fn lock() -> std::sync::MutexGuard<'static, Limits> {
    static LIMITS: LazyLock<Mutex<Limits>> =
        LazyLock::new(|| Mutex::new(Limits::new(Instant::now())));
    LIMITS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_and_line_rate_are_bounded() {
        let start = Instant::now();
        let mut limits = Limits::new(start);
        assert!(limits.first_sighting("first"));
        assert!(!limits.first_sighting("first"));
        for n in 0..REMEMBERED {
            assert!(limits.first_sighting(&n.to_string()));
        }
        assert_eq!(limits.seen.len(), REMEMBERED);
        for _ in 0..LINES_PER_WINDOW {
            assert!(limits.budget(start));
        }
        assert!(!limits.budget(start));
        assert!(limits.budget(start + WINDOW));
    }
}
