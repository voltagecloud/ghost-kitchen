//! Owner-signed discovery, reading and conditional editing of existing agent
//! registrations. Every action asks the Sandbox manager, never a local
//! journal, so agents created in Buzz Desktop are found on a clean host.
use super::*;
use buzz_session_control::agent_settings::{
    is_revision, AgentConfigRequest, AgentListResponse, AgentSummaryResponse, ApplyRequest,
    ListRequest, ReadRequest, Recovery, Settings, Stored,
};
use serde::Serialize;

/// Longest display name passed to the plugin, matching the manager's label.
const MAX_NAME_CHARS: usize = 64;

/// Typed action for `buzz paseo registered-settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentConfigAction {
    /// List registrations on this relay (takes no `--agent`).
    List,
    /// Read one registered agent's editable settings.
    Show(PublicKey),
    /// Conditionally apply updated settings to one registered agent.
    Apply(PublicKey),
}

impl AgentConfigAction {
    /// Parse the CLI action and optional `--agent` into a valid typed action.
    pub(super) fn parse(action: &str, agent: Option<PublicKey>) -> Result<Self, CliError> {
        match (action, agent) {
            ("list", None) => Ok(Self::List),
            ("show", Some(agent)) => Ok(Self::Show(agent)),
            ("apply", Some(agent)) => Ok(Self::Apply(agent)),
            _ => Err(CliError::Usage(
                "registered-settings list takes no --agent; show and apply require one".into(),
            )),
        }
    }
}

#[derive(Serialize)]
struct ProjectedAgent {
    agent: String,
    name: String,
}

#[derive(Serialize)]
struct ProjectedList {
    agents: Vec<ProjectedAgent>,
    truncated: bool,
}

#[derive(Serialize)]
struct ProjectedSummary {
    agent: PublicKey,
    revision: String,
    settings: Stored,
    recovery: Option<Recovery>,
}

/// Run one action and print its projected JSON result.
pub(super) async fn run(manager: &Manager, action: AgentConfigAction) -> Result<(), CliError> {
    let output = execute(manager, action, || read_stdin(MAX_SETUP_INPUT_BYTES)).await?;
    println!("{output}");
    Ok(())
}

/// One manager call. Its response is projected again, so unknown manager
/// fields never reach the plugin.
async fn execute(
    manager: &Manager,
    action: AgentConfigAction,
    input: impl FnOnce() -> Result<Zeroizing<String>, CliError>,
) -> Result<Value, CliError> {
    let relay = manager.relay().to_owned();
    match action {
        AgentConfigAction::List => {
            let request = AgentConfigRequest::List(ListRequest { relay });
            let response = manager.call_typed_agent_config(&request).await?;
            let list = decode_list(response)?;
            let projected = ProjectedList {
                agents: list
                    .agents
                    .into_iter()
                    .map(|entry| {
                        let agent = entry.agent.to_hex();
                        let name = display_name(&entry.name, &agent);
                        ProjectedAgent { agent, name }
                    })
                    .collect(),
                truncated: list.truncated,
            };
            serde_json::to_value(projected).map_err(|_| unavailable())
        }
        AgentConfigAction::Show(agent) => {
            let request = AgentConfigRequest::Read(ReadRequest { agent, relay });
            let response = manager.call_typed_agent_config(&request).await?;
            project_summary(response, agent)
        }
        AgentConfigAction::Apply(agent) => {
            let request = apply_request(&input()?, agent, relay)?;
            let response = manager.call_typed_agent_config(&request).await?;
            project_summary(response, agent)
        }
    }
}

fn invalid_input() -> CliError {
    CliError::Usage("invalid registered agent settings".into())
}

/// The manager's typed apply request for the owner's `{revision, settings}` input.
fn apply_request(
    input: &str,
    agent: PublicKey,
    relay: String,
) -> Result<AgentConfigRequest, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ApplyInput {
        revision: String,
        settings: Settings,
    }
    let apply: ApplyInput = serde_json::from_str(input).map_err(|_| invalid_input())?;
    let request = ApplyRequest {
        agent,
        relay,
        revision: apply.revision,
        settings: apply.settings,
    };
    if !is_revision(&request.revision) || !request.valid() {
        return Err(invalid_input());
    }
    Ok(AgentConfigRequest::Apply(request))
}

/// One registration's revision and settings, for exactly `agent`. Stored
/// instructions that cannot travel arrive as null with a `recovery` state;
/// they are passed on as such, never as empty text.
fn project_summary(response: Value, agent: PublicKey) -> Result<Value, CliError> {
    let summary: AgentSummaryResponse =
        serde_json::from_value(response).map_err(|_| unavailable())?;
    if !summary.valid_for(agent) {
        return Err(unavailable());
    }
    serde_json::to_value(ProjectedSummary {
        agent,
        revision: summary.revision,
        settings: summary.settings,
        recovery: summary.recovery,
    })
    .map_err(|_| unavailable())
}

/// Decode and bound-check a manager `list` response.
fn decode_list(response: Value) -> Result<AgentListResponse, CliError> {
    let list: AgentListResponse = serde_json::from_value(response).map_err(|_| unavailable())?;
    if !list.valid() {
        return Err(unavailable());
    }
    Ok(list)
}

/// The owner's registered agent keys on this relay, and whether the manager
/// has more registrations than it listed.
pub(super) async fn registered(manager: &Manager) -> Result<(Vec<PublicKey>, bool), CliError> {
    let request = AgentConfigRequest::List(ListRequest {
        relay: manager.relay().to_owned(),
    });
    let response = manager.call_typed_agent_config(&request).await?;
    let list = decode_list(response)?;
    let keys = list.agents.into_iter().map(|entry| entry.agent).collect();
    Ok((keys, list.truncated))
}

/// `name` without control or invisible format characters, which could make
/// one entry read as another, or a name from the key.
fn display_name(name: &str, agent: &str) -> String {
    let name: String = name
        .chars()
        .filter(|ch| !ch.is_control() && !speakers::invisible(*ch))
        .take(MAX_NAME_CHARS)
        .collect();
    match name.trim() {
        "" => format!("Agent {}", &agent[..8]),
        name => name.to_owned(),
    }
}

#[cfg(test)]
#[path = "registered_settings_tests.rs"]
mod tests;
