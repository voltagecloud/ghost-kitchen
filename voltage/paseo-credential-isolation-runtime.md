# Tool-container runtime for provider credential isolation

Status: implemented behind `pod_options.tool_isolation` (off by default). The
stage 8 gate stays closed: this change provides the mechanism and a self-check,
and no code reads the self-check result to open the gate. Parent:
[paseo-credential-isolation.md](paseo-credential-isolation.md) (audit and
required boundary, criteria 1 to 6, on PR #426). Owner decision: separate tool
containers (option B), reusing `via` and the ChatGPT broker unchanged.

## Shape

```
Pod (shareProcessNamespace: false)
├─ agent container   UID 10001   model login, buzz-acp, adapter, connector, shell shim
│    mounts: workspace, tools-socket, provider-only ~/.codex and ~/.claude,
│            Claude account volume, sub-agent token (when enabled)
└─ tools container   UID 10002   buzz-tools-bridge → MCP server, shells, file tools
     mounts: workspace, tools-socket        env: HOME PATH LANG BUZZ_TOOLS_SOCKET
     no envFrom Secret, no account volume, no token, no op-token or via.toml
```

The two containers share only the `workspace` emptyDir and a 1 MiB in-memory
`tools-socket` emptyDir. The pod `fsGroup` (10001) gives both containers group
access to the workspace; the bridge and the entrypoint set `umask 002` so files
stay group-writable both ways.

The tools container starts `buzz-tools-bridge` as PID 1. The bridge registers
for SIGTERM before binding its socket. On Pod termination it stops serving
and exits, and interrupted shell calls report failure. The tools container
has its own PID namespace, so its remaining processes exit with PID 1.
The agent retains its full checkpoint grace period. Existing Pods keep
the bridge in their pinned image until replacement.

## Pieces

| Piece | Where | Role |
| --- | --- | --- |
| Pod builder | `crates/buzz-backend-kubernetes/src/pod.rs` (`tools_container`), `config.rs` | Adds the tools container, volumes, and provider env when the option is on. The create intent changes only when the option is set. Rejected with `gemini_account`. |
| Bridge server | `crates/buzz-dev-mcp/src/bridge.rs`, personality `buzz-tools-bridge` | Listens on the socket (mode 0660, 32 connections). Reads one JSON header, then starts the stdio MCP server (`mcp`) or `bash argv` (`exec`) with an environment built from allow-lists. `exec` output is framed and capped at 64 MiB; the process group is killed when the client goes away. |
| Connector | same crate, `buzz-dev-mcp` with `BUZZ_TOOLS_SOCKET` set | The MCP command the harness already starts. It proxies stdio to the bridge and never falls back to local tools. Because the name is unchanged, deny-only sessions keep it (`BUZZ_MCP_SERVERS` in `buzz-acp` needs no edit). |
| Shell shim | `buzz-tools-shell` | A `bash`-compatible command for `CLAUDE_CODE_SHELL`. |
| Self-check | `isolation.rs`, personalities `buzz-tools-selfcheck` and `buzz-tools-probe` | See below. |
| Image | `buzz-agent/Dockerfile`, `entrypoint.sh`, `tool-isolation.py`, `profile.py` | Personality symlinks, Claude deny rules, Codex config, `umask`. |

Environment policy (both sides; unit-tested in `bridge/tests.rs`). The tools
child starts from an empty environment and gets: `HOME PATH LANG LANGUAGE TZ TERM LC_*`
from the tools container; `BUZZ_WORKSPACE`; a fixed list of non-model client
variables (`BUZZ_RELAY_URL`, `BUZZ_PRIVATE_KEY`, `BUZZ_AUTH_TAG`,
`BUZZ_OUTPUT_FORMAT`, `BUZZ_ACP_DISPLAY_NAME`, `GIT_AUTHOR_*`, `GIT_COMMITTER_*`);
and names an operator lists in `BUZZ_TOOLS_ENV_ALLOW`. Any name that contains
`TOKEN`, `SECRET`, `PASSWORD`, `API_KEY`, `REFRESH`, `CREDENTIAL`, `OPENAI`,
`ANTHROPIC`, `CODEX`, `CLAUDE`, `GEMINI`, `CHATGPT`, `VIA_` or `OP_SERVICE` is
refused even when listed. The connector reads the harness env file
(`BUZZ_ACP_MCP_ENV_FILE`) itself and sends only allow-listed names, so the
file's model credentials stay in the provider. The pod sets
`BUZZ_ACP_MCP_FORWARD_ENV=BUZZ_TOOLS_SOCKET` on the provider container, which
wins over the per-attempt Secret.

## Provider adapters

**Claude Code.** `tool-isolation.py` runs at container start and writes user
deny rules for `Read Write Edit MultiEdit Glob Grep NotebookEdit NotebookRead`
and, by default, `Bash BashOutput KillShell`. The in-process tools run inside
the provider, where `/proc/self/environ` and the account volume are readable,
so they are off; work goes through the MCP `shell`, `read_file` and `str_replace`
tools served from the tools container. `CLAUDE_CODE_SHELL` points at
`buzz-tools-shell`. Native Bash stays denied until an operator sets
`BUZZ_TOOLS_CLAUDE_BASH=shim` after verifying the pinned Claude Code honours
the shim (see gaps).

**Codex.** `profile.py` writes `[features] shell_tool=false, unified_exec=false,
apply_patch_freeform=false` and `[shell_environment_policy] inherit="none"` into
`config.toml` when `BUZZ_TOOLS_SOCKET` is set. Evidence: all three feature names
are present in the `@openai/codex` 0.169.0 binary installed in the Sandbox, and
`review.py` already uses `shell_tool` and `unified_exec`.

**Checked against the pinned Codex 0.177.4** (`codex features list` with an
empty `CODEX_HOME` and no credentials): `shell_tool=false` takes effect.
`unified_exec=false` does not: its effective state stays `true`, also after
`codex features disable unified_exec`. `apply_patch_freeform` is listed as
removed, so the built-in `apply_patch` cannot be turned off with it. **Codex
is therefore unsupported with tool isolation on the pinned version.** It must
stay refused for teammate turns on owner accounts until a Codex release can
turn off its own exec and patch tools, verified the same way.
Codex's MCP servers come from the ACP `session/new`
request, so its tools reach the bridge through the connector.

## Self-check

`buzz-tools-selfcheck` runs in the provider container. It asks the bridge to
run `buzz-tools-probe` as the tools UID. The probe tries: its environment,
`/proc/*/environ` and `cmdline`, `/proc/<pid>/mem` and `ptrace` on every
other-UID process, the known login paths (`$CODEX_HOME/auth.json`,
`$CLAUDE_CONFIG_DIR/.credentials.json`, `~/.claude`, the account volume,
`BUZZ_ISOLATION_LOGIN_PATHS`), and the socket with no valid header. It returns
SHA-256 hashes of every token it could read, never a secret. The provider
compares them with hashes of its own credential-named variables and login
files. `credential_isolation` is `true` only if the probe ran; the tools UID
is neither the provider's nor root; the PID namespaces differ; there is a
non-empty secret set to compare; and every route read nothing. Any error,
timeout or missing bridge gives `false`. Output is one JSON line
`{"credential_isolation": bool, "failures": [...]}`; exit status is 1 on
`false`. Nothing consumes it yet: wiring it into the runner's capability
report and the routing gate belongs to #428.

## Tests

| What | Command |
| --- | --- |
| Pod spec: distinct UID, no credential env or mounts in tools, no shared PID namespace, provider-only mounts | `cargo test -p buzz-backend-kubernetes --lib pod::` |
| Bridge: env allow-list, no credential passthrough, header rejection, cwd confinement, output framing | `cargo test -p buzz-dev-mcp --lib bridge` |
| Self-check verdict: every open route fails closed | `cargo test -p buzz-dev-mcp --lib isolation` |
| Hostile tool, fake Claude and Codex shared turns, control, restored session, self-check fail-closed | `cargo test -p buzz-dev-mcp --test isolation_e2e` |
| Claude deny rules, Codex config | `python3 -I voltage/images/buzz-agent/test-tool-isolation.py` |

Run the end-to-end suite as an unprivileged Linux user with `python3` on
`PATH`. Clear the inherited `BUZZ_*` variables before running the Rust tests.

The end-to-end test runs the real bridge binary, connector and MCP `shell`
tool. Synthetic Claude and Codex turns use login and process fixtures inside
each run's temporary directory. The bridge routes exercise `env`, `printenv`,
login file reads and base64, synthetic process environment, command line,
memory and ptrace data, and a forward list that asks for the marker. A restored
session restarts the bridge and repeats the checks. The direct-tool control
inherits the provider environment and finds the marker on every modeled route
with readable fixtures.

## What this does not prove

- **Container separation requires runtime verification.** CI models
  provider-only access with file permissions. The self-check test supplies the
  tools process's UID and PID namespace and expects a fail-closed verdict in
  the shared namespace. The passing verdict is covered by a pure-function
  test.
- **Staging is not exercised.** The staging verification in the audit
  (real shared turn on both providers, restored session, failover) is still
  required before any runner reports `credential_isolation: true`.
- **The shell shim is not verified with a real Claude Code.** Claude Code
  wraps commands with a snapshot and a cwd file in the provider's temp
  directory; the tools container cannot write there. Hence native Bash is denied by default.
- **Codex is unsupported** (above): the pinned 0.177.4 keeps `unified_exec`
  and `apply_patch` on.
- **Claude Code 2.1.325, checked:** with the deny rules and no credentials,
  the `init` tool list no longer contains Read, Write, Edit, Glob, Grep or
  Bash. `EnterWorktree` and `ExitWorktree` remained; they run git in the
  provider, so they are denied too.

## Known residual routes (decisions needed)

1. **Workspace-controlled provider configuration.** The workspace is shared
   and writable by tools. Claude Code reads project settings (`.claude/settings.json`:
   hooks, `apiKeyHelper`, `.mcp.json`) and Codex reads project config from the
   working directory, and both run in the provider container. A tool could
   plant one and get code execution in the provider. The private `~/.claude`
   and `~/.codex` mounts, the provider-only `HOME` (`/home/agent-provider`,
   an emptyDir the tools container does not mount), `GIT_CONFIG_GLOBAL`,
   `GIT_CONFIG_NOSYSTEM` and `CLAUDE_CONFIG_DIR` close the user-level paths:
   `~/.gitconfig`, `~/.claude.json` and the user settings. The pod also sets
   `GIT_CONFIG_COUNT` entries (command-line scope, so they beat a planted
   `.git/config`) that disable `core.fsmonitor`, hooks, credential helpers,
   `core.sshCommand`, pager, editor, askpass and `ext::` remotes for git run
   by the provider. These eight keys are not a complete list of git
   execution routes. The workspace `.git/config` is writable by tools, so a
   tool can add a `filter.<name>.clean` or `.smudge` driver, a
   `diff.<name>.textconv` driver, `core.gitProxy` or a `!`-prefixed alias,
   plus a matching `.gitattributes` line. The provider then runs that command
   on its next `git status`, `git diff` or `git checkout`. This route is open.
   The other project-level paths are open too: `.claude/settings.json`,
   `.mcp.json` and Codex project config in the workspace. Closing them needs the adapter to load user settings only or
   managed settings that disable project hooks and `apiKeyHelper`. Closing
   the git route needs provider git to ignore repository config (for example
   running git only in the tools container) or a verified deny list for
   every command-running key. Until then the gate must stay closed.
2. **Provider-side network and non-file tools.** `WebFetch`, `WebSearch` and
   sub-agent tools still run in the provider. They read no local file but
   share its network.
3. **Refresh token in the pod.** The provider container still holds the
   Codex refresh token in its private `~/.codex`. Criterion 5 (the broker
   gives the pod a turn-scoped token only) needs a broker change and is out of scope.
4. **Sidecar health.** Pod status follows the `agent` container. If the tools
   container exits, tool calls fail closed, but the Pod is not restarted for it.
5. **Cost and image.** The tools container uses the agent image and the same
   resource requests and limits, doubling the Pod's reservation. A slimmer tools
   image and its own limits are a follow-up. UID 10002 has no passwd entry in the image.
6. **Provider `PATH`.** `CLAUDE_CODE_SHELL` and the connector run from
   `/usr/local/bin`; a tool can overwrite shared-workspace scripts that the
   provider might execute (for example Git hooks run by the harness). The
   harness's Git setup should keep hooks out of the workspace.
