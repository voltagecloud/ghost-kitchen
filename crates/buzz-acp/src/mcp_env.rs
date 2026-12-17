//! Keeps MCP tool credentials off adapter command lines.
//!
//! Adapters may put `session/new` `mcpServers` on a runtime's command line:
//! claude-agent-acp hands them to Claude Code as an inline `--mcp-config`
//! JSON argument. Any process in a Sandbox can read another process's
//! command line through `ps` or `/proc/<pid>/cmdline`. So only the public
//! values in [`INLINE_ENV`] ride in `session/new`. The harness writes every
//! other value to a 0600 file in a private directory and passes only the
//! file's path in [`ENV_FILE_VAR`]. `buzz-dev-mcp` loads the file at startup.
//! Another MCP server must load the file itself, or run under an adapter whose
//! MCP children inherit the harness environment.

use crate::acp::{EnvVar, McpServer};
use std::path::Path;
use tempfile::TempDir;

/// Names the file that holds a server's remaining environment, as a JSON
/// array of `{"name", "value"}` objects. `buzz-dev-mcp` reads the same name.
pub(crate) const ENV_FILE_VAR: &str = "BUZZ_ACP_MCP_ENV_FILE";

/// Variables whose values are public. Everything else moves to the file:
/// fail closed, because operator-forwarded variables and inherited Git config
/// values can be credentials. `BUZZ_RELAY_URL` is the relay's public endpoint;
/// relay authentication uses the agent key, so the URL must not carry
/// credentials in its userinfo or query.
const INLINE_ENV: [&str; 6] = [
    "BUZZ_OUTPUT_FORMAT",
    "BUZZ_RELAY_URL",
    "BUZZ_ACP_DISPLAY_NAME",
    "BUZZ_GIT_IDENTITY",
    "GIT_TERMINAL_PROMPT",
    "PATH",
];

const TOOLS_BRIDGE: &str = "/run/buzz-tools/tools.sock";

#[cfg(unix)]
pub(crate) fn job_route(socket: String, bridge: Option<String>) -> EnvVar {
    if socket == "/run/buzz-job/private/events.sock" && bridge.as_deref() == Some(TOOLS_BRIDGE) {
        EnvVar {
            name: "BUZZ_TOOLS_SOCKET".into(),
            value: TOOLS_BRIDGE.into(),
        }
    } else {
        EnvVar {
            name: "BUZZ_JOB_EVENT_SOCKET".into(),
            value: socket,
        }
    }
}

/// MCP servers ready for `session/new`. Keep this alive until the adapter
/// pool has shut down: adapters respawn MCP servers, which read the files
/// again, and dropping it removes them.
pub(crate) struct McpEnvironment {
    _dir: TempDir,
    pub(crate) servers: Vec<McpServer>,
}

impl McpEnvironment {
    /// Move each server's non-public environment into its own private file.
    pub(crate) fn seal(mut servers: Vec<McpServer>) -> anyhow::Result<Self> {
        let dir = tempfile::Builder::new().prefix("buzz-acp-mcp-").tempdir()?;
        crate::git::set_owner_only(dir.path())?;
        for (index, server) in servers.iter_mut().enumerate() {
            let (inline, private): (Vec<_>, Vec<_>) = std::mem::take(&mut server.env)
                .into_iter()
                .partition(|var| {
                    // The connector selects its role before reading this file.
                    // The Pod's fixed bridge path is public. Keep any other
                    // operator value sealed, including the private job socket.
                    INLINE_ENV.contains(&var.name.as_str())
                        || (var.name == "BUZZ_TOOLS_SOCKET" && var.value == TOOLS_BRIDGE)
                });
            server.env = inline;
            if !private.is_empty() {
                let path = dir.path().join(format!("env-{index}.json"));
                write_env_file(&path, &private)?;
                server.env.push(EnvVar {
                    name: ENV_FILE_VAR.into(),
                    value: path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("MCP env file path is not UTF-8"))?
                        .to_owned(),
                });
            }
        }
        Ok(Self { _dir: dir, servers })
    }
}

fn write_env_file(path: &Path, env: &[EnvVar]) -> anyhow::Result<()> {
    let json = zeroize::Zeroizing::new(serde_json::to_vec(env)?);
    crate::git::write_keyfile_atomic(path, &json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(name: &str, value: &str) -> EnvVar {
        EnvVar {
            name: name.into(),
            value: value.into(),
        }
    }

    fn server(env: Vec<EnvVar>) -> McpServer {
        McpServer {
            name: "buzz-dev-mcp".into(),
            command: "buzz-dev-mcp".into(),
            args: vec![],
            env,
        }
    }

    fn file_env(path: &str) -> Vec<(String, String)> {
        let entries: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        entries
            .iter()
            .map(|entry| {
                (
                    entry["name"].as_str().unwrap().to_owned(),
                    entry["value"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn only_public_values_stay_inline_and_the_rest_reach_a_private_file() {
        let sealed = McpEnvironment::seal(vec![server(vec![
            var("BUZZ_RELAY_URL", "wss://relay.test"),
            var("BUZZ_PRIVATE_KEY", "synthetic-private-key"),
            var("BUZZ_AUTH_TAG", "synthetic-auth-tag"),
            var("GIT_CONFIG_VALUE_0", "synthetic-git-header"),
            var("UNCLASSIFIED_FORWARDED", "synthetic-forwarded"),
            var("PATH", "/bin"),
        ])])
        .unwrap();
        let env = &sealed.servers[0].env;
        let names: Vec<_> = env.iter().map(|var| var.name.as_str()).collect();
        assert_eq!(names, ["BUZZ_RELAY_URL", "PATH", ENV_FILE_VAR]);
        let wire = serde_json::to_string(&sealed.servers).unwrap();
        assert!(!wire.contains("synthetic-"), "{wire}");

        let path = env[2].value.clone();
        assert_eq!(
            file_env(&path),
            [
                ("BUZZ_PRIVATE_KEY".into(), "synthetic-private-key".into()),
                ("BUZZ_AUTH_TAG".into(), "synthetic-auth-tag".into()),
                ("GIT_CONFIG_VALUE_0".into(), "synthetic-git-header".into()),
                (
                    "UNCLASSIFIED_FORWARDED".into(),
                    "synthetic-forwarded".into()
                ),
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(Path::new(&path)), 0o600);
            assert_eq!(mode(Path::new(&path).parent().unwrap()), 0o700);
        }
        drop(sealed);
        assert!(!Path::new(&path).exists(), "dropping removes the file");
    }

    #[test]
    fn only_the_fixed_bridge_route_survives_an_adapter_clearing_its_environment() {
        let sealed = McpEnvironment::seal(vec![
            server(vec![
                var("BUZZ_TOOLS_SOCKET", "/run/buzz-tools/tools.sock"),
                var("BUZZ_JOB_EVENT_SOCKET", "/run/buzz-job/private/events.sock"),
                var("BUZZ_PRIVATE_KEY", "synthetic-private-key"),
            ]),
            server(vec![var("BUZZ_TOOLS_SOCKET", "/private/other.sock")]),
        ])
        .unwrap();
        assert_eq!(sealed.servers[0].env[0].name, "BUZZ_TOOLS_SOCKET");
        assert_eq!(sealed.servers[0].env[0].value, "/run/buzz-tools/tools.sock");
        assert_eq!(sealed.servers[1].env[0].name, ENV_FILE_VAR);
        let wire = serde_json::to_string(&sealed.servers).unwrap();
        for secret in [
            "/private/other.sock",
            "BUZZ_JOB_EVENT_SOCKET",
            "synthetic-private-key",
        ] {
            assert!(!wire.contains(secret));
        }
    }

    #[test]
    fn a_server_with_only_public_values_gets_no_file() {
        let sealed =
            McpEnvironment::seal(vec![server(vec![var("BUZZ_OUTPUT_FORMAT", "agent")])]).unwrap();
        let names: Vec<_> = sealed.servers[0]
            .env
            .iter()
            .map(|var| var.name.as_str())
            .collect();
        assert_eq!(names, ["BUZZ_OUTPUT_FORMAT"]);
    }
}
