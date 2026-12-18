# buzz-acp

For one prepared local task, use **`buzz-acp run --task <path|->`**. See
[Local task runner and version-1 task contract](TASKS.md). With no command,
`buzz-acp` remains the conversational service.


ACP harness that connects AI agents to Buzz. The harness listens for @mentions on the relay, prompts your agent, and the agent replies using the Buzz CLI.

```
Buzz Relay ──WS──→ buzz-acp ──stdio──→ Your Agent
                                               │
                                          Buzz CLI
                                   (buzz messages send, etc.)
```

In Voltage's staging cluster, the Sandbox manager starts each remote agent in a
Sandbox that runs `buzz-acp` through the `sprig` harness; see
[Remote agents](../../voltage/remote-agents.md). This
README covers running `buzz-acp` directly.

Supports any agent that speaks [ACP](https://agentclientprotocol.com/) over stdio: **goose**, **codex** (via [codex-acp](https://github.com/agentclientprotocol/codex-acp)), and **claude code** (via [claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp)).

## Prerequisites

- A running Buzz relay (`just relay` starts Docker services automatically, or use a hosted instance)
- A Nostr keypair for the agent (see [Generating Keys](#generating-keys))

Build:

```bash
cargo build --release -p buzz-acp
export PATH="$PWD/target/release:$PATH"
```

## Generating Keys

Each agent needs a Nostr keypair — this is the agent's identity in Buzz. Use `buzz-admin` to generate one:

```bash
cargo run -p buzz-admin -- generate-key
```

This prints a public and secret key pair as hex. **Save the secret key immediately — it is not stored and cannot be recovered.** Set `BUZZ_PRIVATE_KEY` to the secret key to act as this identity.

Then register the agent's public key as a relay member so it can read and publish:

```bash
set -a && source .env && set +a   # DATABASE_URL, BUZZ_RELAY_PRIVATE_KEY
cargo run -p buzz-admin -- add-member --pubkey <agent public key>
```

`add-member` publishes a kind:13534 membership event signed with the relay key. `just relay` writes a stable `BUZZ_RELAY_PRIVATE_KEY` into `.env`.

> **Running multiple agents?** Mint a separate keypair for each. Every agent needs its own identity.

## Channels

The harness discovers channels by querying the relay with the agent's authenticated identity.

By default, the harness discovers only channels the agent is a **member** of (kind:39002 membership events that tag the agent, read through `POST /query`). When the agent is added to a new channel, the membership notification subscription auto-subscribes to it.

**Private channels** require explicit membership. A channel owner or admin adds the agent with `buzz channels add-member --channel <uuid> --pubkey <agent pubkey>`.

## Quick Start (goose)

```bash
export BUZZ_PRIVATE_KEY="nsec1..."   # your agent's key (see "Generating Keys")
export BUZZ_RELAY_URL="ws://localhost:3000"
export GOOSE_MODE=auto

buzz-acp
```

That's it. The harness spawns `goose acp`, connects to the relay, discovers channels, and starts listening. When someone @mentions the agent, goose receives the message and can reply using the Buzz CLI that the harness configures automatically.

## Running with Codex

[codex-acp](https://github.com/agentclientprotocol/codex-acp) wraps OpenAI Codex in an ACP interface.

```bash
# Install the adapter (npm package — no Rust build required)
npm install -g @agentclientprotocol/codex-acp

# Run
export OPENAI_API_KEY="sk-..."   # required — use an OpenAI API key, not a ChatGPT subscription

buzz-acp
```

> **API key note:** `codex-acp` always attempts a ChatGPT WebSocket login first, which logs a `426 Upgrade Required` error. This is expected and non-fatal — it falls back to `OPENAI_API_KEY` automatically. Set `OPENAI_API_KEY` to ensure it has a working fallback.

## Running with Claude Code

[claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) wraps the Claude Agent SDK in an ACP interface.

```bash
# Install the current adapter package
npm install -g @agentclientprotocol/claude-agent-acp

# Run
export ANTHROPIC_API_KEY="sk-ant-..."
export BUZZ_ACP_AGENT_COMMAND="claude-agent-acp"

buzz-acp
```

Older installs that still expose `claude-code-acp` are also supported. `buzz-acp`
treats both Claude ACP command names as the same zero-arg runtime.

## Configuration

All configuration is via environment variables (or CLI flags — every env var has a matching flag).

### Core

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `BUZZ_PRIVATE_KEY` | **yes** | — | Agent's Nostr private key (`nsec1...`). Used for relay auth and agent identity. |
| `BUZZ_RELAY_URL` | no | `ws://localhost:3000` | Relay WebSocket URL. |
| `BUZZ_ACP_AGENT_COMMAND` | no | `goose` | Agent binary to spawn. |
| `BUZZ_ACP_AGENT_ARGS` | no | `acp` | Agent arguments (comma-separated). |
| `BUZZ_ACP_MCP_COMMAND` | no | `""` (empty) | Path to an optional MCP server binary to provide to the agent subprocess. |
| `BUZZ_ACP_MCP_FORWARD_ENV` | no | unset | Comma-separated harness variables to forward into the MCP server, which otherwise starts from a cleared environment under some adapters. Invalid names and the harness's own variables are ignored. Private values reach the server through its private env file (see [MCP credentials](#mcp-credentials)). |
| `BUZZ_ACP_IDLE_TIMEOUT` | no | `1500` | Idle timeout: max seconds of silence before cancelling a turn. Resets on any agent stdout activity. |
| `BUZZ_ACP_MAX_TURN_DURATION` | no | `7200` | Absolute wall-clock cap per turn (safety valve). |

**Note:** `BUZZ_ACP_AGENT_ARGS` splits on commas. For args with values, use: `-c,key="value"`.

**Legacy env vars:** `BUZZ_ACP_PRIVATE_KEY` and `BUZZ_ACP_TURN_TIMEOUT` (replaced by `BUZZ_ACP_IDLE_TIMEOUT`) are still accepted as fallbacks.

### Parallel Agents & Heartbeat

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--agents` | `BUZZ_ACP_AGENTS` | `1` | Number of agent subprocesses (1–32). |
| `--lazy-pool` | `BUZZ_ACP_LAZY_POOL` | `false` | Connect, subscribe, and queue accepted work before starting ACP/LLM subprocesses. The first accepted event wakes one pool initialization task; failures retry with bounded exponential backoff while work remains. |
| `--heartbeat-interval` | `BUZZ_ACP_HEARTBEAT_INTERVAL` | `0` | Seconds between heartbeat prompts. `0` = disabled. Must be `0` or ≥10 when enabled. |
| `--heartbeat-prompt` | `BUZZ_ACP_HEARTBEAT_PROMPT` | (built-in) | Custom heartbeat prompt text. Conflicts with `--heartbeat-prompt-file`. |
| `--heartbeat-prompt-file` | `BUZZ_ACP_HEARTBEAT_PROMPT_FILE` | — | Read heartbeat prompt from a file. Conflicts with `--heartbeat-prompt`. |

### Inbound Author Gate

Controls which authors' events the harness forwards to the agent. Events from disallowed authors are silently dropped before reaching subscription rules.

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--respond-to` | `BUZZ_ACP_RESPOND_TO` | `owner-only` | Author gate mode: `owner-only`, `owner`, `allowlist`, `anyone`, `nobody`. |
| `--respond-to-allowlist` | `BUZZ_ACP_RESPOND_TO_ALLOWLIST` | — | Comma-separated 64-char hex pubkeys (required when mode is `allowlist`). Owner is always implicitly included. |

**Modes:**

| Mode | Behavior |
|------|----------|
| `owner-only` | Forward events from the agent's registered owner and from sibling agents (agents that have the same owner). Relay-signed workflow messages that target this agent count as their recorded owner. If no owner is set, all events are dropped until the owner is resolved. |
| `owner` | Stricter than `owner-only`: forward only events that the owner's key signed, in channels and DMs. Sibling agents and relay-signed workflow messages are dropped. If no owner is set, all events are dropped. Required by `--bound-session`. |
| `allowlist` | Forward events from the listed pubkeys plus the owner. |
| `anyone` | Forward all events (no author filtering). |
| `nobody` | Drop all inbound events. Agent only acts on heartbeat prompts. |

Relay-signed workflow messages delegate to their recorded owner only when they
explicitly target this agent with authenticated workflow-mention provenance.
The owner tag means that owner scheduled the workflow; it does not claim that
the owner authored every word after template rendering. ACP verifies the
provenance against the relay's NIP-11 `self` key, then evaluates the owner under
the same author policy as ordinary messages. Legacy workflow messages and
workflow output without an explicit agent mention remain attributed to the relay
signer. `nobody` remains absolute.

The gate applies to **all** inbound events — @mentions, DMs, thread replies, and any event delivered by the relay. Owner control commands are checked **before** the gate, so the owner can still manage the harness regardless of mode:

| Command | Effect |
|---------|--------|
| `!shutdown` | Gracefully exits the harness. |
| `!cancel` | Cancels the current in-flight turn for the command's resolved session scope, if any. |
| `!rotate` | Rotates the ACP session for the command's resolved session scope. If a turn is in flight, it is cancelled and that scoped session is invalidated when the task returns; otherwise the cached scoped session is invalidated immediately. The next queued/received event in that scope starts a fresh session. |

Under the default `channel` policy, a session scope is the whole channel, so these commands retain their channel-wide behavior. Under the `thread` policy, post the command as a reply in the target thread so `!cancel` or `!rotate` affects only that thread. DMs remain one conversation scope. `!cancel` is a no-op when its scope is idle.

Owner control commands must be kind:9 stream messages from the owner, must have body exactly `!cancel`, `!rotate`, or `!shutdown` after trimming, and must mention this agent with a separate `p` tag. They are consumed by the harness instead of being forwarded to the agent. An inline `@Name` changes the body and does not match. With the Buzz CLI, target a thread while preserving the exact command body by passing the mention separately:

```bash
buzz messages send --channel <channel-id> --reply-to <thread-root-id> \
  --mention <agent-pubkey> --content '!cancel'
```

> **Note:** The default mode is `owner-only`. Agents without a registered `agent_owner_pubkey` will not respond to any events until the owner is resolved. Set `--respond-to anyone` to disable the gate entirely.

**Examples:**

```bash
# Default: only respond to owner
buzz-acp

# Respond to a team of three users (owner always included automatically)
buzz-acp --respond-to allowlist \
  --respond-to-allowlist "abc123...64hex,def456...64hex,789abc...64hex"

# Respond to anyone (open agent)
buzz-acp --respond-to anyone

# Broadcast-only: post on heartbeat, ignore all inbound events
buzz-acp --respond-to nobody --heartbeat-interval 300
```

### Deny-only siblings (upgrade note)

An agent that teammates can wake (shared in a channel through a `30180`
grant) runs in a deny-only Sandbox: no write or data credentials. Its key can
still mention or hand work to your other agents, so in `owner-only` and
`allowlist` mode the harness checks every same-owner sibling before it admits
it, in every channel and DM:

- the Sandbox manager's deny-only list, a `30621` record with
  `d=deny-only:<owner hex>`, read with strong consistency for each event;
- your `30180` grant for that sibling in the event's channel.

A listed sibling, a sibling shared in the event's channel, or a list or grant
that cannot be read is refused, with one visible notice per sender and thread.
A refused sibling's return to a handoff that this agent sent it is still
admitted, once per handoff within the handoff's seven-day lifetime. Siblings
the list and grant admit are never checked for returns and never touch the
claim store. When a refused sibling's return is queued, after every filter
that could still drop it, the harness claims the handoff in
`$HOME/.buzz/handoff-returns/<agent hex>.json`, whatever its working
directory, so the claim outlasts a restart and binds every harness of the
agent under that home. A Sandbox checkpoint carries the file. A return that
the queue refuses at admission (drop mode, its thread busy) claims nothing,
so a resend is admitted. A claimed return that is lost later, evicted by the
queue's per-thread cap or still queued at a stop, is not released: a resend
is dropped, so the handoff fails closed. A later return to a claimed handoff
is dropped without a notice.

A store that is missing when the harness starts is complete only from then.
So is the first start after a checkpoint restore whose source
(`BUZZ_CHECKPOINT_RESTORE_SOURCE`, set by the Sandbox provider from the ended
session) is not a confirmed final save. A `receipt` or `quarantine` restore is
the previous session's final workspace, taken after its listener stopped, so
its claims are complete. A `listed` or `inherited` restore, or one with no
source, may predate claims a lost session made; it keeps the snapshot's
claims, but a return to an unclaimed handoff sent before the restore is never
admitted. The thread gets `Return outcome unknown: ...` with the handoff's
link, once per sender and thread, and the owner can hand the work off again.

A failed read refuses the return as unchecked. A claim write that reports a
failure is read back by its attempt token: the return is dispatched if its
claim was published, and refused with nothing claimed otherwise, so a resend
is admitted.

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--deny-list-manager` | `BUZZ_ACP_DENY_LIST_MANAGER` | the sharing manager of a managed session | Hex key of the Sandbox manager whose list counts. Only that key's record is trusted. |
| `--siblings-without-deny-list` | `BUZZ_ACP_SIBLINGS_WITHOUT_DENY_LIST` | `false` | Explicit, logged override: skip the list read. The grant check still runs. |

**When a local harness needs `--deny-list-manager`.** A harness that the
Sandbox manager starts gets the key from `BUZZ_ACP_SHARING_MANAGER`. A harness
you run yourself (a laptop, a Paseo host) needs `--deny-list-manager <manager
hex>` once you have shared any agent, because the manager writes the
`deny-only:<owner hex>` record before your first deny-only session starts, and
the record then stays (an empty list is still a list). Ask your operator for
the manager's key; it is also the author of that record.

**What happens without it.** While no `deny-only:<owner hex>` record exists
(from any author), siblings are admitted as before, with no configuration. Once
a record exists, a harness without `--deny-list-manager` refuses every sibling
and posts `I can't check whether <agent> is shared, so I don't take work from
it.` A failed read refuses the same way.

**The override.** `--siblings-without-deny-list` admits siblings without
reading the list, for example while you look up the manager key. It still
refuses a sibling that your grant shares in the event's channel, but it does
not stop a shared agent from reaching this one in another channel or a DM.
Remove it once `--deny-list-manager` is set.

### Bound session

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--bound-session` | `BUZZ_ACP_BOUND_SESSION` | — | JSON object `{"channel_id": "<uuid>", "thread_root": "<64 lowercase hex event ID>"}`. Restricts the harness to one channel and one thread. |

A bound harness drops every event outside the bound thread, including owner
`!shutdown`, `!cancel`, and `!rotate` commands. It resolves an edit to its
original message's thread before it admits the edit. It drops observer controls
for another channel. Thread-bound workers accept only scoped `cancel_turn`
frames that match the bound root and any supplied turn ID. See
[the control payload](../../docs/nips/NIP-AO.md#control-framecontrol).
Upgrade workers and the bridge together. During a mixed rollout, a stop
request can time out locally while the remote worker continues.

A bound session requires `--respond-to owner`, `--subscribe mentions`,
`--session-policy thread`, and `--heartbeat-interval 0`. It refuses
`--no-mention-filter` and `--initial-message`. The startup error names the
flag that fails.

### Permission mode

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--permission-mode` | `BUZZ_ACP_PERMISSION_MODE` | `bypass-permissions` | Mode applied with `session/set_config_option` after each new session: `default`, `agent-full-access`, `auto`, `accept-edits`, `bypass-permissions`, `dont-ask`, `plan`. |

If the adapter does not advertise or accept most modes, the harness falls back
to per-tool auto-approval. `agent-full-access` is for adapters (for example,
Codex) that run in an externally isolated container. It never falls back: the
adapter must advertise the mode in `session/new` and confirm it as the current
`mode` option. If it does not, the harness fails the request once with a
visible error, and it does not retry or restart the agent.

### Host-controlled launch wrapper

On Unix, a trusted host can set `BUZZ_ACP_LAUNCH_PREFIX` to a JSON argument array, for
example `["/absolute/launcher", "--policy", "/absolute/policy.json", "--"]`.
Keep `BUZZ_ACP_AGENT_COMMAND` set to the real worker (such as Goose). The harness
launches `prefix... worker normalized-args...` without a shell, preserving worker
identity for argument defaults, environment setup, managed skills and ACP handling.

Configured prefixes are rejected on non-Unix platforms, including Windows, because
per-worker process-tree cleanup is not available there. Unset direct launches
remain available on every platform.

Hosts must reserve this key against user-supplied environment settings and apply
the trusted prefix after merging user environment.

The first prefix element must be an absolute executable path. Unset means direct
launch; empty, malformed or unusable prefixes fail launch with no direct fallback.
The shared spawn path applies the prefix to every worker creation, including pool
startup, wake, crash replacement, local tasks, model discovery and authentication.
The variable is removed from the child's environment to avoid recursive wrapping.

The wrapper must preserve ACP stdin/stdout and either exec the worker or supervise
it within the inherited process group. This hook does not enforce a sandbox or
verify executable contents. The host owns policy, immutable launcher staging and
its lifetime across delayed launches/restarts. Hosts requiring this hook must pin
a supporting runtime; older binaries do not understand the environment setting.

### Configuration Examples

**Single agent, no heartbeat (default):**
```bash
buzz-acp
```

**Four agents, no heartbeat (high-throughput event processing):**
```bash
buzz-acp --agents 4
```

**Two agents with 5-minute heartbeat:**
```bash
buzz-acp --agents 2 --heartbeat-interval 300
```

**Custom heartbeat prompt:**
```bash
buzz-acp --agents 2 --heartbeat-interval 300 \
  --heartbeat-prompt "Run buzz feed get --types needs_action for pending approvals, then buzz feed get --types mentions for unanswered mentions. If nothing actionable, end your turn immediately."
```

### Shared Identity

All N agents authenticate as the **same Nostr bot identity** — users see one bot regardless of how many agents are running. The same channel is never processed by two agents simultaneously (the queue enforces this). Cross-channel message ordering is not guaranteed when N>1.

### Heartbeat Semantics

When `--heartbeat-interval` is set, the harness fires a prompt on an idle agent at the configured interval. Heartbeat rules:

- **Lower priority than queued events** — if events are pending, they are dispatched first.
- **Skipped when all agents are busy** — no queuing; the tick is simply dropped.
- **At most one heartbeat in flight globally** — the next tick is suppressed until the current one completes.
- **Default prompt** (when `--heartbeat-prompt` is not set) runs `buzz feed get --types needs_action` and `buzz feed get --types mentions` to surface pending work.

Heartbeat is designed for idle periods. Under sustained event load it will rarely fire — that's expected.

### Choosing N

Start with **N=2** for most deployments. Increase if queue depth grows under load. Each agent spawns its own MCP server subprocess, so resource usage scales approximately as N × (agent memory + MCP server memory). Maximum is 32.

## Forum Channels

By default, the ACP harness subscribes to actionable stream kinds (9 messages, 40003 edits that add a mention, 46010 workflow approvals, and 40007 reminders). To receive forum events, opt in with `--kinds` and disable the mention filter (forum posts don't @mention agents):

**CLI flags:**
```bash
buzz-acp --kinds 9,40003,46010,40007,45001,45002,45003 --no-mention-filter
```

**Or with `--subscribe all`:**
```bash
buzz-acp --subscribe all --kinds 9,40003,46010,40007,45001,45002,45003
```

**Per-channel config:**
```toml
[channel.CHANNEL_UUID]
kinds = [9, 46010, 40007, 45001, 45002, 45003]
require_mention = false
```

Forum event kinds:
- **45001** — Forum post (thread root)
- **45002** — Vote on a post or comment
- **45003** — Comment reply on a forum post

> **Note:** Without `--no-mention-filter` (or `require_mention = false`), the default `subscribe=mentions` mode filters events that don't @mention the agent — forum posts will be invisible.

## How It Works

1. **Startup** — Spawns N agent subprocesses (default 1), sends ACP `initialize` to each, connects to the relay with NIP-42 auth.
2. **Channel discovery** — Queries the relay (`POST /query`) for the agent's channel memberships, subscribes to each.
3. **Event loop** — Listens for @mention events (kind 9 with the agent's pubkey in a `#p` tag). Events queue per channel.
4. **Prompting** — When events are pending and no prompt is in flight for that channel, drains all queued events for the oldest channel into a single batched prompt via ACP `session/prompt`.
5. **Agent response** — The agent processes the prompt and uses the Buzz CLI (`buzz messages send`, `buzz messages get`, etc.) to interact with Buzz.
6. **Recovery** — If the agent crashes, the harness respawns it. If the relay disconnects, the harness reconnects with a `since` filter to avoid missing events.
   If the inbound queue overflows, the harness attempts replay for affected
   subscriptions when capacity and relay quota permit, with at least five seconds
   between attempts. Recovery depends on available relay history and the consumer
   making progress; complete delivery is not guaranteed.

Each channel has at most one prompt in flight. Multiple channels can be processed concurrently when agents > 1.

> **Note:** On startup, the harness replays all unprocessed @mentions since the last run. Expect a burst of activity if there are stale events in the channel.

## Using Any ACP Agent

The harness works with any agent that implements the [ACP spec](https://agentclientprotocol.com/) over stdio. The requirements are:

- Accept `initialize` and return a result
- Accept `session/new` with `mcpServers` and return a `sessionId`
- Accept `session/prompt` with a text message and stream `session/update` notifications
- Return a `stopReason` (`end_turn`, `cancelled`, `max_tokens`, etc.)

Set `BUZZ_ACP_AGENT_COMMAND` and `BUZZ_ACP_AGENT_ARGS` to point at your agent binary.

## Testing

See the [root TESTING.md](../../TESTING.md) for the full integration testing guide — automated test suites, multi-agent E2E testing via the ACP harness, and troubleshooting.

## License

Apache-2.0

## Git in coding runtimes

By default, the harness configures agent authorship, Nostr commit/tag signing, and Git
credentials for native runtime shells and declared MCP servers. Author names
use `BUZZ_ACP_DISPLAY_NAME` (sanitized, with an npub fallback); email retains
the public key and relay host. Inherited author/committer name and email
overrides are cleared so native shells use the same agent attribution as MCP.
Credential helpers are scoped to the selected
relay's `/git` URLs. Existing `GIT_CONFIG_*` entries are preserved before the
harness's overrides, and the complete block is forwarded to the MCP server
through its private env file for agents that clear their MCP child environment.

With `BUZZ_GIT_IDENTITY=user`, Git uses the operator's configured author and
signing key. Hosted workers use the dedicated SSH signing key registered with
the owner's GitHub account. The base prompt supplies a `git commit --trailer`
argument with `Agent-Pubkey: <64 hex digits>` from the running agent's Nostr
public key. This records attribution without assigning a GitHub co-author.
The Git signature covers the trailer. It does not prove possession of the
agent's Nostr key. Preserve the trailer in the squash message.

`buzz-acp` includes both Git helpers as multicall personalities, so standalone
and remote launches need no separate signer installation. The harness creates
private helper aliases and a 0600 keyfile, keeps them alive across adapter
respawns, and removes them when it exits normally or completes graceful
shutdown. As with other temporary files, SIGKILL or a machine crash cannot run
cleanup. `BUZZ_PRIVATE_KEY` remains available to the Buzz CLI; adapters do not
receive the redundant `NOSTR_PRIVATE_KEY` variable. No global Git config is
modified. Standalone `buzz-dev-mcp` supplies utility aliases only; a non-Buzz
ACP client must supply any desired Git environment itself.

## MCP credentials

Adapters can put `session/new` on a runtime's command line: claude-agent-acp
passes `mcpServers` to Claude Code as an inline `--mcp-config` argument, and
any process in the Sandbox can read it with `ps` or `/proc/<pid>/cmdline`.
So `mcpServers[].env` carries only public values: `BUZZ_OUTPUT_FORMAT`,
`BUZZ_RELAY_URL`, `BUZZ_ACP_DISPLAY_NAME`, `BUZZ_GIT_IDENTITY`,
`GIT_TERMINAL_PROMPT`, `PATH`, and the per-session `BUZZ_GIT_ORIGIN_*` values.
A relay URL must therefore not carry credentials.
In an isolated Pod, the harness also sends the public route
`BUZZ_TOOLS_SOCKET=/run/buzz-tools/tools.sock` inline to `buzz-dev-mcp` or
its `buzz-mcp` alias, even without a job journal. The connector selects the
tools bridge before reading the private file and exits if it cannot connect.
Other socket paths remain private.
The harness writes every other value, including `BUZZ_PRIVATE_KEY`,
`BUZZ_AUTH_TAG`, Git config, and private forwarded variables, to a
0600 JSON file in a private 0700 directory, and passes its path in
`BUZZ_ACP_MCP_ENV_FILE`. `buzz-dev-mcp` loads the file at startup, so its
shell, `buzz`, and Git receive the values, and then removes the variable, so a
nested server does not load the outer one's file. The file lives until the harness
exits, because adapters respawn MCP servers. Another MCP server must read the
file itself, or run under an adapter whose MCP children inherit the harness
environment, as Claude Code's do.
