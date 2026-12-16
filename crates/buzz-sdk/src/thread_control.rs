//! Thread stop and resume controls (Decision 5 of
//! `voltage/paseo-public-workspaces.md`).
//!
//! A control is a kind `9` direct reply to the thread root with one
//! structured tag:
//!
//! ```text
//! ["buzz-thread-control", "1", "stop" | "resume"]
//! ```
//!
//! Only controls from humans count, each as the person it speaks for
//! ([`crate::sharing::human::human_principal`]: a live gateway counts as its
//! owner). [`paused_by`] decides the state from them:
//!
//! - A stop always takes effect; the newest stop pauses the thread. A stop
//!   and a resume with the same `created_at` resolve to stop.
//! - After that stop, the first resume that counts resumes the thread. Each
//!   person can resume at most once per [`RESUME_INTERVAL_SECS`] per thread:
//!   a resume does not count when the same person sent another resume less
//!   than that interval before it, whether or not that one counted.
//!
//! The state depends only on controls from [`RESUME_INTERVAL_SECS`] before
//! the newest stop onward, so every reader that has those agrees. A reader
//! that has less passes the second from which it has every control; a
//! resume it cannot prove counts does not count, so it shows paused. This
//! module only parses and decides, so the harness and every reader apply one
//! rule. The Paseo panels mirror it in `channels/shared/progress.mjs`
//! (`parseControl`, `pauseOf`); both run `thread_control_vectors.json`.

use std::cmp::Ordering;

use nostr::{Event, EventId, Kind, PublicKey};
use uuid::Uuid;

use crate::progress::{THREAD_CONTROL_TAG, VERSION};

/// What a control asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Pause every agent in the thread.
    Stop,
    /// Let the thread's agents work again.
    Resume,
}

impl Action {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Resume => "resume",
        }
    }
}

/// A well-formed control. Its author is not yet judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    /// The control event.
    pub id: EventId,
    /// The signer, before gateway resolution.
    pub author: PublicKey,
    /// The channel of the thread.
    pub channel: Uuid,
    /// The thread root.
    pub root: EventId,
    /// Stop or resume.
    pub action: Action,
    /// The control's `created_at`, unix seconds.
    pub created_at: u64,
}

impl Control {
    /// The order in which controls decide: the newest wins; at the same
    /// second a stop beats a resume; then the lower event id wins, as the
    /// panels' `pauseOf` orders them. `Greater` means `self` decides over
    /// `other`.
    pub fn decides_over(&self, other: &Control) -> Ordering {
        self.created_at
            .cmp(&other.created_at)
            .then_with(|| (self.action == Action::Stop).cmp(&(other.action == Action::Stop)))
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// Parse a control: kind `9`, exactly one canonical `h` tag, exactly one `e`
/// tag marked `reply` or `root` (a direct reply to the thread root), exactly
/// one control tag with version `1` and `stop` or `resume`, and a valid
/// signature. Anything else is `None`, and readers ignore it.
pub fn parse(event: &Event) -> Option<Control> {
    let mut tags = tags_named(event, THREAD_CONTROL_TAG);
    let tag = tags.next()?;
    if tags.next().is_some() || tag.len() != 3 || tag[1] != VERSION {
        return None;
    }
    let action = match tag[2].as_str() {
        "stop" => Action::Stop,
        "resume" => Action::Resume,
        _ => return None,
    };
    if event.kind != Kind::Custom(9) {
        return None;
    }
    let channel = match tags_named(event, "h").collect::<Vec<_>>().as_slice() {
        [h] if h.len() >= 2 => Uuid::parse_str(&h[1])
            .ok()
            .filter(|c| c.to_string() == h[1])?,
        _ => return None,
    };
    let root = match tags_named(event, "e").collect::<Vec<_>>().as_slice() {
        [e] if matches!(e.get(3).map(String::as_str), Some("reply" | "root")) => {
            EventId::from_hex(e.get(1)?).ok()?
        }
        _ => return None,
    };
    event.verify().ok()?;
    Some(Control {
        id: event.id,
        author: event.pubkey,
        channel,
        root,
        action,
        created_at: event.created_at.as_secs(),
    })
}

/// Each person can resume a thread at most once in this many seconds.
pub const RESUME_INTERVAL_SECS: u64 = 60;

/// The stop that pauses the thread, or `None` when it is not paused.
///
/// `controls` are the thread's controls from humans, each with the person it
/// counts as (`P`, compared by equality); their order does not matter.
/// `complete_from` is the second from which the caller has every control of
/// the thread (`0`: all of them). See the module docs for the rule.
pub fn paused_by<P: PartialEq>(
    controls: &[(Control, P)],
    complete_from: u64,
) -> Option<&(Control, P)> {
    let stop = controls
        .iter()
        .filter(|(c, _)| c.action == Action::Stop)
        .max_by(|a, b| a.0.decides_over(&b.0))?;
    let resumed = controls.iter().any(|(resume, person)| {
        resume.action == Action::Resume
            && resume.decides_over(&stop.0).is_gt()
            && resume_counts(controls, resume, person, complete_from)
    });
    (!resumed).then_some(stop)
}

/// Whether `resume` by `person` counts: the reader has every control from
/// [`RESUME_INTERVAL_SECS`] before it, and `person` sent no other resume
/// that orders before it in that interval.
fn resume_counts<P: PartialEq>(
    controls: &[(Control, P)],
    resume: &Control,
    person: &P,
    complete_from: u64,
) -> bool {
    // The interval holds the seconds after `created_at - RESUME_INTERVAL_SECS`.
    let earliest = resume.created_at.saturating_sub(RESUME_INTERVAL_SECS - 1);
    complete_from <= earliest
        && !controls.iter().any(|(other, who)| {
            who == person
                && other.action == Action::Resume
                && other.created_at >= earliest
                && resume.decides_over(other).is_gt()
        })
}

fn tags_named<'a>(event: &'a Event, name: &'a str) -> impl Iterator<Item = &'a [String]> + 'a {
    event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(move |t| t.first().map(String::as_str) == Some(name))
}

#[cfg(test)]
#[path = "thread_control_tests.rs"]
mod tests;
