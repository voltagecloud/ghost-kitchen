//! Keep only the requested services and fixed reasons. Thread notices must
//! never relay provider output, account identifiers, or other installed apps.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{App, Apps};
use crate::routing::Refusal;

// Ordered by the strongest evidence observed across eligible accounts.
// Only a single account's Ready entries can authorize a launch.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    NotReported,
    Disabled,
    NoCallableTool,
    Ready,
}

pub(crate) type Catalog = BTreeMap<App, State>;
pub(crate) type Probe = Result<Catalog, ProbeError>;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProbeError {
    Login,
    Server,
    Refresh,
    InvalidReply,
    Timeout,
    RoutingChanged,
}

impl ProbeError {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Login => "the routed Codex sign-in was unavailable",
            Self::Server => "the Codex app server could not complete the check",
            Self::Refresh => "Codex failed to refresh installed tools",
            Self::InvalidReply => "Codex returned an incomplete or invalid tool inventory",
            Self::Timeout => "the Codex tool check timed out",
            Self::RoutingChanged => "the routing configuration changed during the check",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Check {
    NoAccount(Apps),
    Unverified(Apps, ProbeError),
    Checked(Catalog),
}

fn names(apps: impl IntoIterator<Item = App>) -> String {
    apps.into_iter()
        .map(|app| app.label())
        .collect::<Vec<_>>()
        .join(", ")
}

impl Check {
    fn refusal(&self) -> Refusal {
        match self {
            Self::Unverified(..) => Refusal::Inventory,
            _ => Refusal::MissingApps,
        }
    }

    pub(crate) fn reply(&self, namespace: &str) -> Value {
        let mut reply = self.refusal().reply(None);
        reply["connector_check"] = json!(self);
        tracing::warn!(
            namespace,
            code = reply["code"].as_str(),
            check = %reply["connector_check"],
            "connector routing refused launch"
        );
        reply["error"] = self.message().into();
        reply
    }

    fn message(&self) -> String {
        match self {
            Self::NoAccount(apps) => format!(
                "No eligible Codex account was available to check {}. Check Work accounts in Ghost Kitchen Setup.",
                names(apps.iter().copied())
            ),
            Self::Unverified(apps, cause) => {
                let why = cause.reason();
                format!("I couldn't verify {} because {why}.", names(apps.iter().copied()))
            }
            Self::Checked(states) => {
                let mut reasons = Vec::new();
                for (app, state) in states {
                    let name = app.label();
                    reasons.push(match state {
                        State::NotReported => format!("Codex didn't report {name} in the installed tools for the checked accounts."),
                        State::Disabled => format!("Codex reported {name} as disabled."),
                        State::NoCallableTool => format!("Codex reported {name} as enabled but exposed no callable tool."),
                        State::Ready => continue,
                    });
                }
                if reasons.is_empty() {
                    return format!(
                        "The checked accounts offer {} separately. No single account has all the requested tools. Split the task by app.",
                        names(states.keys().copied())
                    );
                }
                reasons.join(" ")
            }
        }
    }
}

// Reconstruct from closed enums even when the response carries an error string.
pub(crate) fn notice(reply: &Value) -> Option<String> {
    let check: Check = serde_json::from_value(reply.get("connector_check")?.clone()).ok()?;
    (reply["code"] == check.refusal().parts().0).then(|| check.message())
}
