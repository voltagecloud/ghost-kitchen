//! What a failed thread-session start asks the user for, and the bounded
//! set of failures a host offers recovery for. Ports of the desktop's
//! `remoteAgentSession.ts` and `remoteSessionRecoveryPrompts.ts`.

use std::collections::VecDeque;
use std::fmt;

use crate::{SessionError, SessionScope};

/// The explicit action a thread-session error asks the user for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryKind {
    /// The session ended; offer to recover it (from a checkpoint or fresh).
    Recover,
    /// A live session is in the way; offer to end it first.
    EndFirst,
    /// The session is still ending; wait for it to end.
    Ending,
}

/// Typed provider refusal code parsed once from [`SessionError::code`].
/// Unknown codes from newer providers map to [`Self::Unknown`] rather than
/// falling back to English phrase matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryCode {
    /// A live session already exists for this thread (`session_active`).
    SessionActive,
    /// The live session was launched with different settings (`config_differs`).
    ConfigDiffers,
    /// The session is still draining (`session_ending`).
    SessionEnding,
    /// The session ended (`session_ended`).
    SessionEnded,
    /// The bound Pod exited (`pod_ended`).
    PodEnded,
    /// The bound Pod was replaced (`pod_replaced`).
    PodReplaced,
    /// The session is not running (`session_not_running`).
    SessionNotRunning,
    /// Initial credential binding expired (`binding_expired`).
    BindingExpired,
    /// A prior recovery was interrupted (`recovery_interrupted`).
    RecoveryInterrupted,
    /// No verified checkpoint is available (`no_checkpoint`).
    NoCheckpoint,
    /// No ended session exists to recover (`no_ended_session`).
    NoEndedSession,
    /// Any other non-empty refusal code from a newer provider.
    Unknown(String),
}

impl RecoveryCode {
    /// Parse a non-empty provider refusal code string. Returns `None` for an
    /// empty string so there is no empty-string sentinel.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw {
            "session_active" => Self::SessionActive,
            "config_differs" => Self::ConfigDiffers,
            "session_ending" => Self::SessionEnding,
            "session_ended" => Self::SessionEnded,
            "pod_ended" => Self::PodEnded,
            "pod_replaced" => Self::PodReplaced,
            "session_not_running" => Self::SessionNotRunning,
            "binding_expired" => Self::BindingExpired,
            "recovery_interrupted" => Self::RecoveryInterrupted,
            "no_checkpoint" => Self::NoCheckpoint,
            "no_ended_session" => Self::NoEndedSession,
            other => Self::Unknown(other.to_owned()),
        })
    }

    /// Exact wire code spelling, preserving the provider's string for
    /// [`Self::Unknown`].
    pub fn as_str(&self) -> &str {
        match self {
            Self::SessionActive => "session_active",
            Self::ConfigDiffers => "config_differs",
            Self::SessionEnding => "session_ending",
            Self::SessionEnded => "session_ended",
            Self::PodEnded => "pod_ended",
            Self::PodReplaced => "pod_replaced",
            Self::SessionNotRunning => "session_not_running",
            Self::BindingExpired => "binding_expired",
            Self::RecoveryInterrupted => "recovery_interrupted",
            Self::NoCheckpoint => "no_checkpoint",
            Self::NoEndedSession => "no_ended_session",
            Self::Unknown(raw) => raw.as_str(),
        }
    }
}

impl fmt::Display for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The action `error` asks for, if any. The provider's refusal code decides;
/// [`legacy_recovery_kind_from_message`] applies only when there is no code,
/// for providers that predate refusal codes.
pub fn recovery_kind(error: &SessionError) -> Option<RecoveryKind> {
    if let Some(raw_code) = &error.code {
        return match RecoveryCode::parse(raw_code) {
            Some(RecoveryCode::SessionActive | RecoveryCode::ConfigDiffers) => {
                Some(RecoveryKind::EndFirst)
            }
            Some(RecoveryCode::SessionEnding) => Some(RecoveryKind::Ending),
            Some(
                RecoveryCode::SessionEnded
                | RecoveryCode::PodEnded
                | RecoveryCode::PodReplaced
                | RecoveryCode::SessionNotRunning
                | RecoveryCode::BindingExpired
                | RecoveryCode::RecoveryInterrupted
                | RecoveryCode::NoCheckpoint
                | RecoveryCode::NoEndedSession,
            ) => Some(RecoveryKind::Recover),
            Some(RecoveryCode::Unknown(_)) | None => None,
        };
    }
    legacy_recovery_kind_from_message(&error.message)
}

/// Legacy English-phrase decoder used only when a pre-code provider omitted
/// `error.code`.
fn legacy_recovery_kind_from_message(message: &str) -> Option<RecoveryKind> {
    let message = message.to_lowercase();
    if message.contains("end it first") || message.contains("end the session") {
        return Some(RecoveryKind::EndFirst);
    }
    if message.contains("session is ending") || message.contains("session is still ending") {
        return Some(RecoveryKind::Ending);
    }
    [
        "explicit recovery is required",
        "recover it explicitly once it has ended",
        "session ended",
        "start fresh instead",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
    .then_some(RecoveryKind::Recover)
}

/// Whether recovery may offer the checkpoint: not when the provider said
/// there is no verified checkpoint or no ended session to restore.
pub fn offers_checkpoint(error: &SessionError) -> bool {
    if let Some(raw_code) = &error.code {
        return !matches!(
            RecoveryCode::parse(raw_code),
            Some(RecoveryCode::NoCheckpoint | RecoveryCode::NoEndedSession)
        );
    }
    legacy_offers_checkpoint_from_message(&error.message)
}

/// Legacy English-phrase decoder for checkpoint availability on pre-code
/// providers.
fn legacy_offers_checkpoint_from_message(message: &str) -> bool {
    let message = message.to_lowercase();
    !(message.contains("no verified checkpoint") || message.contains("no ended session exists"))
}

/// The most failed starts a [`RecoveryPrompts`] keeps: one per
/// (tenant, agent, thread), oldest dropped first.
pub const MAX_RECOVERY_PROMPTS: usize = 32;

/// A thread-session start that failed with a lifecycle error. The thread
/// offers the explicit recovery actions for it. Only the failure is kept:
/// the user's recovery choice is sent with one action and never stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryPrompt {
    pub agent_pubkey: String,
    pub agent_name: String,
    pub session: SessionScope,
    /// Tenant scope of the failed start; the recovery action asserts it.
    pub expected_relay_url: String,
    pub expected_signer_pubkey: String,
    pub error: SessionError,
}

impl RecoveryPrompt {
    /// The identity this prompt is stored and cleared under.
    pub fn key(&self) -> RecoveryPromptKey {
        RecoveryPromptKey::new(
            &self.expected_relay_url,
            &self.expected_signer_pubkey,
            &self.agent_pubkey,
            &self.session,
        )
    }
}

/// Identity of a prompt: the tenant, the agent, and the thread. Relay and
/// pubkeys are normalized, so a later start's scope matches its failure.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RecoveryPromptKey {
    relay_url: String,
    signer_pubkey: String,
    agent_pubkey: String,
    session: SessionScope,
}

impl RecoveryPromptKey {
    /// The key for a failed start of `agent_pubkey` in `session`, under the
    /// tenant the start captured.
    pub fn new(
        expected_relay_url: &str,
        expected_signer_pubkey: &str,
        agent_pubkey: &str,
        session: &SessionScope,
    ) -> Self {
        let pubkey = |key: &str| key.trim().to_lowercase();
        Self {
            relay_url: expected_relay_url.trim().to_string(),
            signer_pubkey: pubkey(expected_signer_pubkey),
            agent_pubkey: pubkey(agent_pubkey),
            session: session.clone(),
        }
    }
}

/// Failed thread-session starts awaiting an explicit recovery choice.
/// Newest last; bounded to [`MAX_RECOVERY_PROMPTS`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryPrompts {
    prompts: VecDeque<RecoveryPrompt>,
}

impl RecoveryPrompts {
    /// Record a failed start, replacing any prompt with the same key. The
    /// oldest prompt is dropped once the bound is reached.
    pub fn record(&mut self, prompt: RecoveryPrompt) {
        let key = prompt.key();
        self.prompts.retain(|existing| existing.key() != key);
        if self.prompts.len() == MAX_RECOVERY_PROMPTS {
            self.prompts.pop_front();
        }
        self.prompts.push_back(prompt);
    }

    /// Drop the prompt for `key` after its session started, recovered, or
    /// was dismissed. Returns whether a prompt was dropped.
    pub fn clear(&mut self, key: &RecoveryPromptKey) -> bool {
        let before = self.prompts.len();
        self.prompts.retain(|existing| existing.key() != *key);
        self.prompts.len() != before
    }

    /// The prompts for one thread, oldest first.
    pub fn for_thread<'a>(
        &'a self,
        session: &'a SessionScope,
    ) -> impl Iterator<Item = &'a RecoveryPrompt> + 'a {
        self.prompts
            .iter()
            .filter(move |prompt| prompt.session == *session)
    }

    /// Every prompt, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &RecoveryPrompt> {
        self.prompts.iter()
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
