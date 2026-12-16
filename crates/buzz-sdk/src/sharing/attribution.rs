//! Who asked for a shared turn, and how. The manager commits an
//! [`Attribution`] with the budget decision for one (trigger event, target
//! agent) key; the harness delivers it at most once under the same key.

use super::policy::Task;
use nostr::PublicKey;
use serde::{Deserialize, Serialize};

/// How a requester reached the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The trigger is the thread root.
    Start,
    /// A new mention or reply in a thread with no running turn.
    Request,
    /// A reply while a turn runs. Only the harness knows this.
    Correction,
}

impl Kind {
    /// Classify an admitted trigger. `turn_running` is the harness's report.
    pub fn classify(task: &Task, turn_running: bool) -> Self {
        if task.trigger == task.scope.root {
            Self::Start
        } else if turn_running {
            Self::Correction
        } else {
            Self::Request
        }
    }

    /// The wire and journal name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Request => "request",
            Self::Correction => "correction",
        }
    }
}

/// The requester of one admitted turn and how they asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Attribution {
    /// The actual signed requester, never the owner standing in for them.
    pub requester: PublicKey,
    /// How the requester reached the agent.
    pub kind: Kind,
}

/// The key admission and delivery share: (trigger event ID, target agent).
pub fn delivery_key(task: &Task) -> String {
    format!("{}:{}", task.trigger, task.agent)
}
