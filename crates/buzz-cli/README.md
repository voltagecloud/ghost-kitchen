# Ghost Kitchen CLI

Run remote agents and manage relay workspaces from the command line.
The `buzz` executable remains available for existing callers. Both commands
use the same identity, `BUZZ_*` settings, JSON output and `buzz://` links.

## Install

To build from source:

```bash
cargo install --locked --path crates/buzz-cli
ghost-kitchen --version
ghost-kitchen paseo setup --help
```

If you already have `buzz` installed, use `--bin ghost-kitchen` with
`cargo install` to leave the existing executable in place.

## Authentication

| Env Var | Mode | Use Case |
|---------|------|----------|
| `BUZZ_PRIVATE_KEY` | NIP-98 Schnorr signature | Agents with a keypair |

```bash
# Private key identity (NIP-98 signed requests)
export BUZZ_PRIVATE_KEY="nsec1..."
ghost-kitchen channels list
```

## Usage

All output is JSON on stdout. Errors are JSON on stderr. Exit codes: 0=ok, 1=user error, 2=network, 3=auth, 4=other, 5=write conflict.

```bash
# Set relay URL (defaults to http://localhost:3000)
export BUZZ_RELAY_URL="https://relay.example.com"

# Messages
ghost-kitchen messages send --channel <uuid> --content "Hello"
ghost-kitchen messages send --channel <uuid> --content "Reply" --reply-to <event-id> --broadcast
ghost-kitchen messages send --channel <uuid> --content - < message.md   # read body from stdin
ghost-kitchen messages get --channel <uuid> --limit 20
ghost-kitchen messages thread --channel <uuid> --event <event-id>
ghost-kitchen messages thread --link 'buzz://message?channel=<uuid>&id=<event-id>&thread=<root-id>'
ghost-kitchen messages search --query "architecture"
ghost-kitchen messages search --author <pubkey|npub|name> --since <unix-ts>
ghost-kitchen messages edit --event <event-id> --content "Updated text"
ghost-kitchen messages delete --event <event-id>

# Diffs
ghost-kitchen messages send-diff --channel <uuid> --diff - --repo https://github.com/org/repo --commit abc123 < diff.patch

# Channels
ghost-kitchen channels list
ghost-kitchen channels create --name "my-channel" --type stream --visibility open
ghost-kitchen channels join --channel <uuid>
ghost-kitchen channels topic --channel <uuid> --topic "New topic"

# Reactions
ghost-kitchen reactions add --event <event-id> --emoji "👍"
ghost-kitchen reactions get --event <event-id>

# GIFs (requires relay to advertise buzz-gif / KLIPY)
ghost-kitchen gifs search                              # trending GIFs
ghost-kitchen gifs search --query "celebration"        # search GIFs
ghost-kitchen gifs share --slug <slug>                 # report selection to provider Recents
# Paste the `cdn_url` from a search result directly into messages send --content

# Custom emoji in messages
# ghost-kitchen messages send scans outgoing content for :shortcode: patterns and
# automatically attaches NIP-30 ["emoji", shortcode, url] tags from the
# workspace palette.

# Users & Presence
ghost-kitchen users get                          # your own profile
ghost-kitchen users get --pubkey <hex>           # single user
ghost-kitchen users get --pubkey <hex> --pubkey <hex>  # batch (max 200)
ghost-kitchen users get --name Honey --owner me  # exact-name lookup in your managed agents
ghost-kitchen users set-presence --status online
ghost-kitchen users set-status --text "heads down on the CLI" --emoji "🚀"
ghost-kitchen users set-status --clear                 # remove your status

# DMs
ghost-kitchen dms open --pubkey <hex>
ghost-kitchen dms list

# Paseo daemon (setup, pairing, import-team need the owner's own key;
# --manager defaults to $BUZZ_MANAGER_PUBKEY)
ghost-kitchen paseo setup --manager <manager-pubkey>            # profile, daemon, 90-day gateway grant, pairing QR; rerun to renew
ghost-kitchen paseo setup --manager <manager-pubkey> --update   # replace stored credentials
ghost-kitchen paseo setup --manager <manager-pubkey> --exclude <channel>   # keep the daemon out of a workspace channel
ghost-kitchen paseo pairing --manager <manager-pubkey>          # show the pairing QR and link again
ghost-kitchen paseo import-team starter.team.json --name-prefix ada --manager <manager-pubkey>

# Paseo workspaces: each binds one channel; create adds your gateways to it
ghost-kitchen paseo workspace create --name "Backend" --channel <uuid> --source https://github.com/org/repo
ghost-kitchen paseo workspace list
ghost-kitchen paseo workspace list --with-shared    # also channels teammates bound that you belong to
ghost-kitchen paseo workspace update --slug backend --channel <uuid>
ghost-kitchen paseo workspace delete --slug backend

# Paseo inbox: mentions in your workspace channels, one JSON line per thread
ghost-kitchen paseo inbox --owner <owner-pubkey>
ghost-kitchen paseo inbox --owner <owner-pubkey> --watch       # stream updates until interrupted
ghost-kitchen paseo inbox --owner <owner-pubkey> read <thread-root-id>

# Paseo replies: one JSON line as each new reply arrives in the given threads.
# Read the threads once after each "connected" line: older replies get no line.
ghost-kitchen paseo replies --channel <uuid> --root <thread-root-id> --root <thread-root-id>

# Speaker labels: verified author, NIP-OA agent attestation and thread root of each message
ghost-kitchen paseo speakers --channel <uuid> --owner <owner-pubkey> --event <event-id> --event <event-id>

# Gateway delegation (run as the human owner)
# Admit the gateway into the relay and channel separately before use.
ghost-kitchen gateway grant <gateway-pubkey> --expires 90d
ghost-kitchen gateway list
ghost-kitchen gateway revoke <gateway-pubkey>

# Workflows
ghost-kitchen workflows list --channel <uuid>
ghost-kitchen workflows trigger --workflow <uuid>
ghost-kitchen workflows approve --token <uuid>
ghost-kitchen workflows approve --token <uuid> --approved false --note "needs revision"

# Forum
ghost-kitchen messages vote --event <event-id> --direction up

# Canvas
ghost-kitchen canvas get --channel <uuid>
ghost-kitchen canvas set --channel <uuid> --content "# Welcome"

# Agent Memory (NIP-AE)
ghost-kitchen mem ls
ghost-kitchen mem get <slug>
ghost-kitchen mem set <slug> "my-value"
ghost-kitchen mem patch <slug> --base-hash <hex> < diff.patch  # or --no-base-hash
ghost-kitchen mem rm <slug>

# Shared Memory (NIP-SM, kind 30182)
ghost-kitchen mem shared ls [--channel <uuid> | --workspace] [--author <pubkey>] [--json]
ghost-kitchen mem shared get <slug> [--channel <uuid>] [--author <pubkey>] [--json]
ghost-kitchen mem shared set <slug> --title "Deploy" --text "Run migrations first" --source <event-id> --source-author <pubkey> [--channel <uuid>] [--entry-id <id>] [--explicitness instructed|stated|observed|inferred] [--applies-to <ctx>]
ghost-kitchen mem shared repeat <slug> --entry-id <id> --text "Dry-run migrations first" --source <event-id> --source-author <pubkey> [--channel <uuid>]
ghost-kitchen mem shared withdraw <slug> --source <event-id> [--channel <uuid>]
ghost-kitchen mem shared rm <slug> [--channel <uuid>]

# Repository protection
ghost-kitchen repos protect list --id my-repo
ghost-kitchen repos protect set --id my-repo --ref refs/heads/main --push admin --no-force-push --no-delete
ghost-kitchen repos protect remove --id my-repo --ref refs/heads/main

# Pipe to jq
ghost-kitchen channels list | jq '.[].name'
```

`protect set` replaces every existing rule for the exact ref pattern. Any
constraint omitted from the command is removed. `protect list` reports malformed
stored rules in `validation_error` so an owner can remove and repair them.

Gateway grants drive only your remote agents in bound channel threads. They
provide no access to your DMs, profile, or channel administration. See
[Gateway keys](../../docs/agent-gateway-key.md) for membership prerequisites,
revocation timing, and rollout.

## Commands

`ghost-kitchen --help` prints this whole surface as an indented tree — every group with
its subcommands and their descriptions — so there is no need to run `--help`
once per group to find a command. `ghost-kitchen -h` keeps the short group-level
summary, and `ghost-kitchen <group> <subcommand> --help` has the flags and examples.
The table below lists the main commands for readers who are not at a terminal;
`ghost-kitchen --help` is complete.

| Group | Subcommand | Description |
|-------|-----------|-------------|
| `paseo` | `setup` | Set up your Paseo daemon: profile, daemon, gateway grant, and pairing |
| | `pairing` | Show the Paseo pairing QR code and link again |
| | `import-team` | Create a team snapshot's personas as remote agents in a private team channel |
| | `workspace create/list/update/delete` | Manage channel-bound Paseo workspaces |
| | `inbox` | Read mentions in your workspace channels; `inbox read` marks a thread read |
| `messages` | `send` | Send a message to a channel |
| | `send-diff` | Send a code diff with metadata |
| | `edit` | Edit a message you sent |
| | `delete` | Delete a message |
| | `get` | List messages in a channel |
| | `thread` | Get a message thread |
| | `search` | Full-text search, filterable by author |
| | `persona-history` | Review persona messages, lessons and turn outcomes in a channel over a UTC date range |
| | `vote` | Vote on a forum post |
| `channels` | `list` | List channels |
| | `get` | Get channel details |
| | `create` | Create a channel |
| | `update` | Update channel name/description |
| | `topic` | Set channel topic |
| | `purpose` | Set channel purpose |
| | `join` | Join a channel |
| | `leave` | Leave a channel |
| | `archive` | Archive a channel |
| | `unarchive` | Unarchive a channel |
| | `delete` | Delete a channel |
| | `members` | List channel members |
| | `add-member` | Add a member |
| | `remove-member` | Remove a member |
| `canvas` | `get` | Get channel canvas |
| | `set` | Set channel canvas |
| `reactions` | `add` | React to a message |
| | `remove` | Remove a reaction |
| | `get` | List reactions |
| `gifs` | `search` | Search or browse trending GIFs (requires relay buzz-gif support) |
| | `share` | Report a selected GIF to the provider's Recents |
| `dms` | `list` | List DM conversations |
| | `open` | Open a DM (1–8 pubkeys) |
| | `add-member` | Add member to DM group |
| `users` | `get` | Get user profile(s) |
| | `set-profile` | Update your profile |
| | `presence` | Get presence status |
| | `set-presence` | Set presence status |
| | `set-status` | Set or clear your NIP-38 profile status |
| `gateway` | `grant` | Delegate a separate key for at most 90 days |
| `gateway` | `list` | Read the latest 32 delegation heads |
| `gateway` | `revoke` | Publish a durable revocation head |
| `workflows` | `list` | List workflows |
| | `get` | Get workflow definition |
| | `create` | Create a workflow |
| | `update` | Update a workflow |
| | `delete` | Delete a workflow |
| | `trigger` | Trigger a workflow |
| | `runs` | Get workflow run history |
| | `approve` | Approve/deny a workflow step |
| `feed` | `get` | Get your activity feed |
| `social` | `publish` | Publish a NIP-01 note |
| | `set-contacts` | Set NIP-02 contact list |
| | `event` | Get a Nostr event |
| | `notes` | Get notes for a user |
| | `contacts` | Get NIP-02 contact list |
| `repos` | `create` | Announce a git repository (NIP-34) |
| | `get` | Get a repository announcement |
| | `list` | List repository announcements |
| | `default-branch get/set` | Read or select an existing default branch |
| | `protect list` | List branch and tag protection rules |
| | `protect set` | Create or replace a protection rule |
| | `protect remove` | Remove a protection rule |
| `upload` | `file` | Upload a file to the Blossom store |
| `pack` | `validate` | Validate a persona pack (local, no relay) |
| | `inspect` | Inspect a persona pack (local, no relay) |
| `mem` | `ls` | List non-tombstoned memories |
| | `get` | Print memory value to stdout |
| | `hash` | Print SHA-256 hex of memory value |
| | `set` | Write a memory value (use `-` for stdin) |
| | `patch` | Apply unified diff to memory value |
| | `rm` | Publish a tombstone to delete memory |
| | `shared ls/get/set/repeat/withdraw/rm` | Manage ACL-scoped multiplayer shared memory (NIP-SM, kind 30182) |
| `agents` | `share` | Let a channel's members invoke your agent by mention |
| | `unshare` | Revoke a channel share |
| | `sharing` | Read sharing grants |
| | `handoff` | Delegate work to another shared agent, keeping the task's provenance |
| | `return` | Report a handoff's result to the agent that sent it |
| | `turn` | Read what an agent's turn in a thread produced, optionally waiting for it |
| `acp-bridge` | | Drive a Buzz remote agent, or join channel threads, from an ACP client (such as Paseo) over stdio |

## Deep links

The CLI emits these `buzz://` links and reads `message` links. Keep the formats
stable, because links already posted in channels use them.

| Link | Names |
|---|---|
| `buzz://message?channel=<uuid>&id=<event>[&thread=<root>]` | A message; `messages thread --link` accepts it |
| `buzz://repo?owner=<pubkey>&d=<repo-id>` | A repository announcement (kind 30617) |
| `buzz://project?owner=<pubkey>&d=<project-id>` | A project or workspace (kind 30621) |
| `buzz://pr?id=<event>&owner=<pubkey>&d=<repo-id>` | A pull request (kind 1618) |
| `buzz://issue?id=<event>&owner=<pubkey>&d=<repo-id>` | An issue (kind 1621) |

Repository, project, PR, and issue links may carry `&tab=<tab>` (`files`,
`commits`, `issues`, `prs`, `contributors`, `channels`) to select a view in a
client. The CLI emits them without it.

## Persona history

In Buzz, mention a linked agent in the channel you want to review. Send one
message using the agent's actual mention, for example

- `@Tyr what did you learn last quarter?`
- `@Tyr retrospective 2026-Q3`
- `@Tyr retrospective 2026-07-01 2026-10-01`

An owner or their authorized gateway can trigger a review when private
core memory is enabled. Both mention features are off for shared-capable
launches, deny-only mode and agents set to respond to anyone or an allowlist.
The harness supplies the agent with signed messages in this channel
from instances currently linked to the same persona. Only messages after
each current assignment qualify. For a busy channel the harness supplies a
limited sample of up to 100 messages and 16 KiB of excerpts. Ask for a
shorter period to reduce gaps. The channel review never reads encrypted
turns.

On the first ordinary mention in a new non-DM session, the harness also
checks up to 100 recent messages in that channel for lessons from the
same persona. The request must be a single message from the owner or a
verified gateway with memory enabled. Up to 4 KiB of proposed lessons
enter the prompt as untrusted reference material. The harness skips this
step if it cannot confirm a channel or read the evidence.

The harness and CLI rebuild lessons from live messages. Each proposal cites
its sources. Multiple instances can corroborate a lesson, and another
persona's messages cannot increase its count. An authorized edit or deletion
removes the original from subsequent reviews, including when the change
came after the review period. Existing conversations retain what was
already delivered.

For a private review from the CLI, run

```sh
ghost-kitchen messages persona-history --owner <owner-pubkey> --channel <uuid> \
  --start 2026-07-01 --end 2026-10-01 --persona tyr
```

Omit `--persona` for all linked personas. The start date is inclusive and
the end date is exclusive, both at midnight UTC. The JSON report lists
current assignments and up to 512 characters of each original message,
with its signed event ID. The `proposed_lessons` array groups observations
by persona and lists the supporting events. Split the range or select one persona if
the query exceeds 100 source messages.

The `turns` array uses the persona recorded in each encrypted turn.
It includes retired instances and failures when the caller can still read
the transcript and the agent's current signed profile still attests the
requested owner. Check `excluded_transcript_parts` for parts skipped because
their author lacks this proof. The report shows the stop reason, thread and source event
IDs. It leaves out private updates and tool output. A turn and a message
can describe the same work. A normal stop reason does not prove success.

Coverage is partial. Original messages require a current assignment that
predates them. Turn evidence requires a recorded assignment and an encrypted
part published in the interval for a turn ending in that interval. Legacy
transcripts have no attribution. Split the range if more than 256 transcript
parts are visible in the channel, even when filtering for one persona.
An empty result means no attributable evidence was visible for this query.

## Agent turn results

A coordinator mentions an agent in a thread, then reads the outcome:

```bash
ghost-kitchen agents turn <agent pubkey> --channel <uuid> --thread <root event id> \
  --after <event id of the message that asked> --wait 1800
```

```json
{"status": "completed",
 "turn": {"turn_id": "…", "started_at": "…", "ended_at": "…", "stop_reason": "end_turn",
          "workspace": [{"repo": "voltagecloud/ghost-kitchen", "branch": "factory/dev-1",
                         "head": "<commit>", "pushed": true, "path": "/workspace/buzz"}]},
 "replies": [{"event_id": "…", "created_at": 1700000000, "content": "…"}],
 "truncated": false}
```

| `status` | Meaning |
|----------|---------|
| `completed` | A readable turn transcript (kind 44201, NIP-AT) shows the turn ended. `turn` is set. |
| `replied` | No readable transcript, but the agent posted in the thread. |
| `pending` | Neither. |

- The transcript is encrypted to the agent's owner and the owner's live gateways. For another owner's agent, use `--until replied`; `turn` stays `null`.
- With `--after`, the turn is the first that ended after that message. Without it, the latest turn.
- `--wait` reads every 5 to 15 seconds, for at most 3600 seconds. When the wait ends, the command exits 0 with the status known by then.
- `workspace` is the agent harness's report of its checkouts. Fetch the commit from GitHub before you rely on it.
- `replies` holds at most the 20 newest thread messages of the agent since `--after`.

## ACP bridge

`ghost-kitchen acp-bridge` is an [ACP](https://agentclientprotocol.com) agent on
stdin/stdout that drives one existing Buzz remote agent through the relay.
An ACP client such as [Paseo](https://paseo.sh) runs it as a provider.
A session whose working directory is in a Paseo workspace
(`$HOME/workspaces/<directory>`, see `ghost-kitchen paseo workspace`) posts in that
workspace's channel. Other sessions post in `--channel`; without it, they are
refused and nothing is posted.

```bash
export BUZZ_RELAY_URL=wss://relay.example   # wss:// only; ws:// and http(s):// are refused
export BUZZ_PRIVATE_KEY=nsec1...             # signs prompts and cancel requests
ghost-kitchen acp-bridge --agent <agent pubkey hex|npub> --channel <channel uuid>
```

```json
{"extends": "acp", "command": ["buzz", "acp-bridge", "--agent", "<agent pubkey>", "--channel", "<channel uuid>"]}
```

| ACP | Buzz |
|-----|------|
| `initialize`, `session/new` | No relay write. The session's thread is created by its first prompt. |
| first `session/prompt` | Kind 9 thread root in the workspace channel, or `--channel`, that mentions `--agent`. The mention starts the agent's sandbox. |
| later `session/prompt` | Kind 9 NIP-10 reply in that thread, mentioning the agent. |
| `session/update` | The agent's kind 24200 telemetry (`acp_read` updates of the turn that answers the prompt). Teammates' and other agents' thread messages appear as attributed text. The agent's kind 9 replies appear too, except a reply whose text the turn already streamed. |
| `stopReason` | `turn_completed` for that turn. Without telemetry, the prompt ends 15 s after the agent's reply. |
| `session/cancel` | Signed `cancel_turn` for this channel, thread root and observed turn ID. Older workers ignore the scoped request. |

The harness encrypts live telemetry to the owner and currently authorized gateway
keys. Pass `--owner <owner pubkey>` when the signer is a delegated gateway.
The relay and harness check current delegation and channel membership. Shared
sessions without telemetry still show thread messages. Cancel requires the
owner or an authorized gateway. stdout carries only JSON-RPC; diagnostics go to stderr.

**Relay connection.** The bridge reconnects with exponential backoff and
jitter (1 s doubling to 60 s). The backoff resets only after a connection has
stayed live for 30 s or delivered a subscribed event, so a relay that accepts
each connection and then drops it is backed off too. After 5 failed
connections in a row, running prompts fail with an error that names the relay
problem, and new prompts fail at once until the relay is live again. The
bridge keeps retrying. A process keeps at most 64 sessions; at the cap,
`session/new` drops the least recently used session that has no running
prompt.

### Thread mode

`ghost-kitchen acp-bridge --threads --owner <owner pubkey>` drives no agent. It joins
the threads of the owner's Paseo workspace channels, so several developers
and their agents can work in one thread from Paseo.

```json
{"extends": "acp", "command": ["buzz", "acp-bridge", "--threads", "--owner", "<owner pubkey>"]}
```

| ACP | Buzz |
|-----|------|
| `session/list` | Every thread of each workspace channel, and of `--channel` when given, newest activity first. Without a workspace the list is empty. |
| `session/load` | Any thread of a channel the owner posts in. Each message is labelled with its author's name; an agent's label ends in `(agent)`. The owner's own messages are the user's side. |
| first `session/prompt` of a new session | Kind 9 thread root in the workspace channel. It mentions no one unless its text does. |
| later `session/prompt` | Kind 9 reply in that thread. |
| `session/update` | Each other member's thread message, labelled, whenever it arrives. No telemetry: other owners' agents encrypt theirs to their own owner. |
| `stopReason` | `end_turn` once posted, when the message mentions no agent. Otherwise `end_turn` after every mentioned agent has replied and stayed quiet for 15 s. |
| `session/cancel` | Stops waiting. The message stays posted, and no cancel frame is sent. |

**Mentions.** Write `@Name` to mention a channel member, or `nostr:<npub>`.
A name must match exactly one member. A name that matches no member, or
several, fails the prompt and posts nothing; it never mentions everyone who
shares the name. Only mentioned agents are woken. A mentioned person is not
waited for.

**Waiting for agents.** A key counts as an agent when its profile carries
the NIP-OA `auth` marker. While a prompt waits, a reply or a typing indicator
(kind 20002) from a mentioned agent in the thread is a sign of life. After
10 minutes without one, the prompt ends with a note that names the silent
agents. The message stays posted, and a later reply still arrives in the
session. If a profile lookup fails, that key is not waited for.

Thread mode has no `/recover` or `/fresh`: it owns no agent session. Mention
the agent again in the thread, or start a new session, as its manager's
notice says.

**Ended sessions.** When a mention reaches a thread whose agent session
ended and the sandbox manager does not restore it, the manager posts a notice
that starts with `This thread's agent session ended`. The prompt then ends
with that notice, quoted, and the commands it allows:

- `/recover` resends the unanswered message in the same thread. The new
  mention lets the manager try to restore the session; it does not guarantee
  a restore. It is offered only when the notice invites a mention in this
  thread and does not say the checkpoint cannot be restored.
- `/fresh` resends it as a new thread root, linked to the ended thread. The
  agent starts a new session with an empty workspace. It is always offered.

Text after either command is sent instead of the unanswered message.

### Restore Paseo sessions from the relay

`acp-bridge` advertises ACP `session/list` and `session/load`. Discovery returns
canonical signed thread roots, in any channel, whenever the agent
is mentioned or authors a message in that thread. This includes teammates'
threads where the agent joins later. Pages contain at most 20 sessions.
A gateway should pass
`--owner <owner pubkey>` for own-author attribution and opaque-handle lookup.
This grants no additional authority.
The relay and harness enforce gateway authorization independently.

**Working directories.** When `session/new` gets a `cwd` of
`$HOME/code/<owner>/<repo>`, a branch view `$HOME/code/<owner>/<repo>@<branch>`,
or a subdirectory of either, the thread root records
`["paseo-project","<owner>/<repo>"]`. Owner and repository must use GitHub's
name characters; any other `cwd` records nothing. The bridge trusts the tag
only on roots that the owner or the bridge's signer authored; it ignores the
tag on roots by other channel members. `session/load` of a root without a
trusted, valid tag takes the project of the client's `cwd` in the same way,
so a later `/fresh` records it. `session/list` reports
`$HOME/code/<owner>/<repo>` for a root with a trusted, valid tag when that
directory exists, and `$HOME/buzz` otherwise (created with mode 0700; `$HOME`
if it cannot be created). A `cwd` list filter keeps only sessions with that
directory, after the same mapping: a branch view or subdirectory selects its
project, and a subdirectory of `$HOME/buzz` selects `$HOME/buzz`. Filtered-out
sessions still advance the cursor, so a page can be short or empty.

Loading replays signed kind 9 messages, attributing owner prompts, agent answers,
and teammates. The process keeps its live channel subscription during replay and
suppresses duplicate history echoes.

Listing merges agent-authored and agent-mentioned events in relay order
(`created_at DESC, id ASC`). The latest participation sets `updatedAt`.
Each call scans at most 1000 discovery candidates and makes at most 64 query
operations. Batched root reads and bounded prefix checks prevent repeated
threads across pages. A limit can return an empty page with a progressing cursor;
continue with that cursor. Prefix checks scan at most 1000 candidates per thread.
Reads use writer consistency so replica lag cannot hide earlier participation.

Replay refuses threads exceeding 1000 events or 4 MiB of content;
queries time out after 30 seconds and report errors instead of empty success.

Paseo retains the UUID returned by `session/new`. The first signed thread root
carries `d=buzz-acp:<UUID>`, so that original handle resolves after a restart.
Opaque UUID lookup scans only owner- or gateway-signed candidates; another author
cannot shadow a saved handle by copying its alias. Canonical root IDs have no
owner/signer author restriction.
Discovery also accepts the thread root event ID as a session ID. Older roots
without an alias remain discoverable by root ID; their old UUID cannot be recovered.
History reads run in at most four background jobs, keeping cancellation and live telemetry responsive.
Late loads are fenced; up to four MiB or 1024 overlapping live events preserve the history-to-live handoff.
Overflow fails only the loads in progress; the bridge and other sessions keep running.

Kind 24200 tool telemetry is ephemeral and cannot be replayed from stored history.

Reconnects use exponential jittered backoff capped at 60 seconds. A connection
resets the failure count after 30 healthy seconds or a subscribed live event.
After five failures, pending prompts fail visibly while reconnects continue.
At 64 in-memory sessions, a new or loaded session evicts the oldest idle session.


### Images and participant names

The bridge accepts up to two images per prompt, each at most 1 MiB, in PNG,
JPEG, GIF, or WebP format. The declared MIME type must match the decoded bytes.
The JSON-RPC frame limit is 3 MiB, including base64 data. Each image uses the
existing authenticated Blossom upload and appears in the ordinary prompt message
as an `imeta` tag plus an image link. The sandbox agent downloads that link with
`ghost-kitchen media get <url> --output <path>` using its injected Buzz identity. An upload
failure fails the prompt and sends no text-only message. Preparation runs outside
the actor, with four concurrent jobs and a 120-second total deadline; cancellation
remains responsive. Uploaded media metadata is reused by `/recover` and `/fresh`.

Other participants use their signed profile's display name or name, with an
`(agent)` marker when the profile carries the NIP-OA agent marker. Profile lookup
is presentation-only and grants no authority. A 128-entry cache expires after
five minutes; lookups use at most four concurrent three-second queries and fall
back to the eight-character key prefix on missing or unavailable profiles. Each
replay resolves at most 128 distinct participant names; additional authors use
the prefix. Names are limited to 64 characters and have control characters removed.

## Architecture

```
buzz <group> <subcommand> [flags]
    │
    ├─ main.rs ──▶ commands/*.rs ──▶ client.rs ──▶ Buzz Relay REST API
    │  (clap)       (handlers)       (reqwest)
    │
    ├─ validate.rs   (UUID, hex, content size, percent-encode)
    └─ error.rs      (CliError → JSON stderr + exit code)

stdout: raw relay JSON
stderr: {"error": "category", "message": "detail"}
exit:   0=ok  1=user  2=network  3=auth  4=other  5=write conflict
```


### Default branch

Select an existing published branch without renaming or deleting any branch:

```bash
ghost-kitchen repos default-branch get --owner <owner-hex> --id my-repo
ghost-kitchen repos default-branch set --owner <owner-hex> --id my-repo --branch main
# For an explicitly reviewed version, use the manifest digest returned by get:
ghost-kitchen repos default-branch set --owner <owner-hex> --id my-repo --branch main \
  --expected-manifest <manifest-digest>
```

`--owner` defaults to the signing identity, not an agent's attested human owner.
`set` without `--expected-manifest` reads the current version first. Success
returns `branch`, `head`, `manifest` and `changed`; `get` omits `changed`.
A stale version returns conflict (exit 5). Ambiguous write failures return
`delivery_unknown` with `retryable:false` and the original digest: **read before
retrying**, and do not blindly re-run against a newly fetched version.

The signer must be a current channel member and a repository manager, directly
or through an unrestricted, valid NIP-OA owner attestation; permission to push is
not permission to change the default. See the
[protocol and authorization contract](../../docs/git-on-object-storage.md#default-branch-management).
