//! Owner-signed discovery, reading and conditional editing of existing agent
//! registrations. Every action asks the Sandbox manager, never a local
//! journal, so agents created in Buzz Desktop are found on a clean host.
use super::*;
use buzz_session_control::agent_settings::{Recovery, Settings, Stored};

/// Most registrations one list carries, matching the manager's bound.
const MAX_AGENTS: usize = 64;
/// Longest display name passed to the plugin, matching the manager's label.
const MAX_NAME_CHARS: usize = 64;
/// Longest Kubernetes resource version accepted as a revision.
const MAX_REVISION_BYTES: usize = 256;

/// Run one action and print its projected JSON result.
pub(super) async fn run(
    manager: &Manager,
    agent: Option<PublicKey>,
    action: &str,
) -> Result<(), CliError> {
    let output = execute(manager, agent, action, || read_stdin(MAX_SETUP_INPUT_BYTES)).await?;
    println!("{output}");
    Ok(())
}

/// One manager call. Its response is projected again, so unknown manager
/// fields never reach the plugin.
async fn execute(
    manager: &Manager,
    agent: Option<PublicKey>,
    action: &str,
    input: impl FnOnce() -> Result<Zeroizing<String>, CliError>,
) -> Result<Value, CliError> {
    let relay = manager.relay().to_owned();
    match (action, agent) {
        ("list", None) => listed(
            &manager
                .call(
                    Op::AgentConfig,
                    json!({"action": "list", "relay": relay}),
                    PROFILE_BUDGET,
                )
                .await?,
        ),
        ("show", Some(agent)) => summary(
            &manager
                .call(
                    Op::AgentConfig,
                    json!({"action": "read", "agent": agent, "relay": relay}),
                    PROFILE_BUDGET,
                )
                .await?,
            agent,
        ),
        ("apply", Some(agent)) => {
            let payload = apply_request(&input()?, agent, &relay)?;
            summary(
                &manager
                    .call(Op::AgentConfig, payload, PROFILE_BUDGET)
                    .await?,
                agent,
            )
        }
        _ => Err(CliError::Usage(
            "registered-settings list takes no --agent; show and apply require one".into(),
        )),
    }
}

fn invalid_input() -> CliError {
    CliError::Usage("invalid registered agent settings".into())
}

/// The manager's apply payload for the owner's `{revision, settings}` input.
fn apply_request(input: &str, agent: PublicKey, relay: &str) -> Result<Value, CliError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Apply {
        revision: String,
        settings: Settings,
    }
    let apply: Apply = serde_json::from_str(input).map_err(|_| invalid_input())?;
    if !apply.settings.valid()
        || apply.revision.is_empty()
        || apply.revision.len() > MAX_REVISION_BYTES
    {
        return Err(invalid_input());
    }
    Ok(json!({
        "action": "apply",
        "agent": agent,
        "relay": relay,
        "revision": apply.revision,
        "settings": apply.settings,
    }))
}

/// One registration's revision and settings, for exactly `agent`. Stored
/// instructions that cannot travel arrive as null with a `recovery` state;
/// they are passed on as such, never as empty text.
fn summary(response: &Value, agent: PublicKey) -> Result<Value, CliError> {
    let settings: Stored =
        serde_json::from_value(response["settings"].clone()).map_err(|_| unavailable())?;
    let recovery: Option<Recovery> =
        serde_json::from_value(response["recovery"].clone()).map_err(|_| unavailable())?;
    let revision = response["revision"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= MAX_REVISION_BYTES)
        .ok_or_else(unavailable)?;
    if !settings.valid(recovery.as_ref()) || response["agent"] != json!(agent) {
        return Err(unavailable());
    }
    Ok(json!({"agent": agent, "revision": revision, "settings": settings, "recovery": recovery}))
}

/// The owner's registrations, by key and a display-safe name.
fn listed(response: &Value) -> Result<Value, CliError> {
    let truncated = response["truncated"].as_bool().ok_or_else(unavailable)?;
    let agents = response["agents"]
        .as_array()
        .filter(|agents| agents.len() <= MAX_AGENTS)
        .ok_or_else(unavailable)?
        .iter()
        .map(|entry| {
            let agent = entry["agent"]
                .as_str()
                .and_then(|hex| PublicKey::from_hex(hex).ok())
                .ok_or_else(unavailable)?
                .to_hex();
            let name = entry["name"].as_str().ok_or_else(unavailable)?;
            Ok(json!({"agent": agent, "name": display_name(name, &agent)}))
        })
        .collect::<Result<Vec<Value>, CliError>>()?;
    Ok(json!({"agents": agents, "truncated": truncated}))
}

/// The owner's registered agent keys on this relay, and whether the manager
/// has more registrations than it listed.
pub(super) async fn registered(manager: &Manager) -> Result<(Vec<PublicKey>, bool), CliError> {
    let listed = execute(manager, None, "list", || Ok(Zeroizing::new(String::new()))).await?;
    let keys = listed["agents"]
        .as_array()
        .ok_or_else(unavailable)?
        .iter()
        .map(|entry| {
            entry["agent"]
                .as_str()
                .and_then(|hex| PublicKey::from_hex(hex).ok())
                .ok_or_else(unavailable)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((keys, listed["truncated"].as_bool().ok_or_else(unavailable)?))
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
