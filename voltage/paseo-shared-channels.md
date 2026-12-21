# Buzz shared channels in Paseo

Status: phases 1–4 are on `main`: the channel activity plugin (#237), the thread-mode provider and **Open as session** (#238, #239, #259), the inbox with read markers and local notification turns (#261, #262, #270), and the handoff, thread-status, and badge work that followed (#268, #269, #271, #272). Phase 5 speaker labels are built (see [Speaker labels](#speaker-labels)). Phone delivery remains open.
Phase 6, public workspaces, is a design for review: [Public workspaces](paseo-public-workspaces.md).

Developers who use Paseo as their Buzz front end lose the shared channel.
In a Buzz channel, several developers and their agents work on one problem together.
Each person sees the other people's threads and can join them with more information.
Paseo shows each developer a private one-to-one view of their own agents.
This design returns the shared channel to Paseo with a daemon plugin.
It changes no stock Paseo code and no Buzz relay code.

## Goals

1. Show the live activity of each workspace channel: who works on which thread, with which agents.
2. Let a developer join any channel thread as a Paseo session and reply in it.
3. Let a developer mention any person or shared agent from Paseo, including a teammate's agent.
4. Collect the threads that mention the developer or the developer's agents in one inbox.
5. Notify the developer's phone about inbox items only. Channel activity stays silent.

Goal 5 keeps notifications at zero by default: people opt in to noise, not out.
The inbox is the Home Feed for Paseo users.

## Current behavior

| Area | Behavior on `main` | Source |
| --- | --- | --- |
| Paseo session | One session is one Buzz thread with one of the owner's agents. `session/new` always mentions `--agent`. | `crates/buzz-cli/src/commands/acp_bridge/mod.rs` |
| Other participants | The bridge shows other people's thread messages as `[Name] text` chunks, only in an open session. | `acp_bridge/bridge.rs` `on_thread_message` |
| Session discovery | `session/list` finds threads that mention or are authored by `--agent`. Threads without that agent never appear. | `acp_bridge/history.rs` `mention_filter` |
| Channel posting | Each session posts its thread root in its workspace channel (#216). Channel members see it. | `acp_bridge/workspaces.rs` |
| Agent sharing | Channel members can mention a shared agent; agents hand work to each other (#110–#131). | `crates/buzz-acp/src/sharing*` |
| Gateway authority | A live delegated gateway acts as its owner, including for teammates' shared agents. | `docs/agent-gateway-key.md` |
| Mentions feed | `buzz feed get --types mentions` reads mentions of the signing key. In the daemon, that key is the gateway, not the owner. | `crates/buzz-cli/src/commands/feed.rs` |

## What a channel member can see

The plugin shows only events that the relay already gives to a channel member.

| Signal | Kind | Visible to channel members | Use |
| --- | --- | --- | --- |
| Thread message | 9 | Yes | Thread list, latest message, participants |
| Typing indicator | 20002 | Yes. Agents send it during a turn (`buzz-acp/src/relay.rs` `build_typing_event`). | "Working" state per thread |
| Agent presence | 20003 | Yes | Online agents |
| Observer telemetry | 24200 | No. Encrypted to the owner. | Not used for teammates |
| Session transcript | 44201 | No. Encrypted to the owner and the owner's gateways. | Not used for teammates |

A teammate's tool calls and transcripts stay private.
A change to that rule needs a separate opt-in sharing decision.
Phase 6 proposes that decision: an owner can make a workspace public, and members then read agent-signed progress summaries. Telemetry and transcripts stay owner-only. See [Public workspaces](paseo-public-workspaces.md).

## Architecture

```mermaid
flowchart LR
  subgraph Client[Paseo desktop or mobile app]
    UI[buzz-channels client half:\nBuzz mentions sidebar row and screen,\nworkspace row status, thread view]
  end
  subgraph Daemon[Personal daemon, namespace buzz-paseo]
    Server[buzz-channels server half]
    CLI[buzz CLI as the gateway]
    Bridge[buzz acp-bridge\nagent mode and thread mode]
  end
  Relay[(Buzz relay)]
  UI <-->|plugin RPC and subscriptions\nover the Paseo relay| Server
  Server -->|spawns| CLI
  Server -->|paseo import| Bridge
  CLI <-->|NIP-42 WebSocket and HTTP| Relay
  Bridge <-->|NIP-42 WebSocket| Relay
```

The daemon compiles the plugin's `index.client.tsx` and sends the bundle to each connected app.
The server half runs in the daemon and uses the gateway key through the `buzz` CLI.
The client half never holds a Buzz key.

## Components

### Daemon compatibility

The daemon image pins Paseo 0.21.6.
The `buzz-channels`, `buzz-profile`, and `buzz-recorder` manifests declare a daemon range of `>=0.16.2 <0.22.0` (`requirements.paseo`).
A Paseo app checks a plugin's range against its own version before it runs the plugin's client bundle.
It uses `requirements.app` when the manifest sets it, and `requirements.paseo` otherwise.
`buzz-channels` sets `requirements.app` to `>=0.16.2` and `buzz-setup` sets it to `>=0.19.0`.
This lets apps update independently while the daemon stays pinned.
Apps older than 0.19.0 ignore `requirements.app` and still check `requirements.paseo`, which is why its lower bound stays at 0.16.2.
Daemons older than 0.19.0 reject the `app` key, so `buzz-channels` needs a 0.19.0 or later daemon.
`buzz-profile` and `buzz-recorder` have no client bundle, so apps do not check them.
Test each new Paseo app minor version with the plugin component tests. Check the daemon range separately when upgrading the image.
The recorder still uses the open/turn hooks and paginated timeline API.
The channels plugin still uses `server.handle`, `context.push`, `client.subscribe`, sidebar items, screens, and workspace row badges.
Phase 3 plans to use `addComposerItem` for mentions and `addSidebarView` for channel navigation.
The bridge providers retain `extends: "acp"` with their existing command, environment, and tool restrictions.

The activity annotation patch accommodates the schema comments added to upstream MCP registration.
It still rejects an absent or ambiguous registration target.
The image contract test checks the live MCP tool list and requires the three plugins to run.
Deployment verification against paired clients remains a separate gate.

### `buzz-channels` plugin

The plugin lives in `voltage/images/paseo-daemon/channels/`.
The entrypoint enables it like `buzz-recorder` and `buzz-profile`.

Server half:

- Reads `buzz paseo workspace list --owner <owner>` to map each Paseo workspace directory to a channel.
- Reads channel activity and owner mentions with the `buzz` CLI.
- Serves the subscriptions `channels.activity` and `inbox.items`.
- Serves the RPCs `inbox.markRead`, `thread.open`, and `channel.members`.
- Opens a thread as a session on the thread-mode bridge provider. See [Open as session and the channel panel](#open-as-session-and-the-channel-panel).

Client half:

- Adds a sidebar row "Buzz" with the unread inbox count.
- Adds a workspace row badge with active threads and a working indicator.
- Adds an inbox screen. Each row offers **Reply**, **Open as session**, **Hand to my assistant**, and **Mark read**.

The phase 1 channel panel, the **Buzz channels** screen and sidebar rows, and Dismiss were removed on 2026-12-13 ([Public workspaces, Finding threads](paseo-public-workspaces.md#finding-threads)). The panel notes below record the phase 1 design. The plugin as built is described in [the daemon README](images/paseo-daemon/README.md#channel-activity-plugin).

### CLI additions

| Command | Purpose |
| --- | --- |
| `buzz paseo activity --owner <owner> [--watch]` | Emits thread activity for the gateway's workspace channels as JSON lines. Reuses the bridge's reconnect and overlap rules. |
| `buzz paseo inbox --owner <owner> [--watch]` | Emits threads that mention the owner or the owner's agents, grouped by thread. |
| `buzz paseo inbox read <thread> --owner <owner>` | Records a read marker on the relay. |
| `buzz paseo speakers --channel <uuid> [--owner <owner>] --event <id>…` | Returns the verified author, NIP-OA agent attestation, thread root, and whether the owner or this key wrote each message, for speaker labels. |

The daemon has no persistent volume.
Read markers are replaceable app-data events signed by the gateway, so the relay stays the record.

### Thread-mode bridge provider

`buzz acp-bridge --threads --owner <owner>` runs without `--agent`.

- A session is any thread in a workspace channel.
- `session/load` replays the full thread and labels each person and agent.
- A follow-up with no explicit recipients mentions the original worker when the owner or gateway addressed just that worker at the root, it replied, and nobody else has participated or been addressed. The bridge checks signed history, current posting membership and the worker’s owner attestation. Other plain messages post without waking a worker and show a reminder to @mention one.
- `session/new` posts a new thread root in the workspace channel with no agent mention.

The existing agent mode stays unchanged.

As built:

- The daemon registers the provider as `buzz-threads` (**Buzz threads**) when it has an owner.
- `@Name` must match exactly one channel member. Any other name fails the prompt and posts nothing.
- A turn stays open only while the agents its message mentions are answering. A message to people ends the turn at once.
- A reply or a typing indicator from a mentioned agent keeps the turn open. Ten minutes of silence ends it with a note; a later reply still arrives.
- Paseo can notify a paired phone when a thread-mode agent finishes and the user enables agent-finished notifications.
- The plugin's **Open as session** opens a thread. Paseo's **Import session → Show all** still works.
- Startup restore skips this provider, so a new pod does not import every channel thread.

Not verified yet, because both need a deployed daemon image and a paired client:

- That the relay delivers typing indicators on the bridge's channel subscription. Without them, a turn ends 10 minutes after the last reply of a mentioned agent.
- That a finished thread-mode turn notifies a paired phone.

Not built yet:

- The bridge does not stream the developer's own agent's tool calls in thread mode. Use that agent's provider for a streamed turn.
- Paseo attention for a mention of the developer that arrives outside a turn needs phase 4.

### Open as session and the channel panel

As built:

- The RPC `thread.open` takes `{channel, root}` and returns `{agentId, imported}`. The client opens the session with `navigation.openAgent({agentId})`.
- The plugin API of Paseo 0.16.2 has no agent import. `paseo.agents` offers only `list`, `ref`, `create`, and `subscribe`. The server half therefore runs `paseo import --json --provider buzz-threads --cwd ~/workspaces/<directory> -- <root>`. The daemon receives the same import request, and the bridge's `session/load` replays the thread with each author labelled.
- The plugin process is a fork of the daemon. The `paseo` CLI reaches the daemon through the inherited `PASEO_HOME`.
- `thread.open` checks the root with `buzz messages thread`. The root must be a kind 9 thread root in the requested channel, by the NIP-10 rule of `buzz_core::nip10`: only a `reply` marker makes a reply. The workspace is the one that the root names (`paseo-workspace` tag), or else the newest workspace bound to the channel.
- Before it imports, `thread.open` searches `paseo.agents.list` for a `buzz-threads` session of the thread. A session matches by the root id, or by the `buzz-acp:<id>` alias of a root that the owner or the gateway started. A live session is returned (`imported: false`). An archived session is imported again at its recorded cwd, because the daemon revives an archived session only at that cwd.
- Only `buzz-threads` sessions count. A thread that the developer started on an agent provider (for example `brokkr`) gets a second session on `buzz-threads`. This is intended: the two providers give different views of the thread, so it is not a duplicate import.
- Two requests for one thread share one import, and two member reads of one channel share one read. At most 4 requests run CLI helpers at once and 16 wait; more fail with "retry". RPC handlers get no cancellation from Paseo, so a request runs until its helpers finish. Plugin shutdown stops running helpers and fails waiting requests.
- When an import fails and another client imported the thread meanwhile, `thread.open` returns that session.
- `thread.open` records the channel in the agent metadata key `buzz-channels.channel`. If that write fails, the RPC fails, and a retry writes it again. A `buzz-threads` session started in a workspace without `thread.open` has no recorded channel, so its composer shows no mention control until the thread is opened once from its workspace row status or **Buzz mentions**. An `agent.create.before` hook could record the channel at creation, but its only source is the activity snapshot. That snapshot polls only while an app is subscribed, and it keeps its last channels after a failed poll. After `buzz paseo workspace update --channel`, the hook could record the old channel. The plugin has no such hook.
- Each channel summary carries its workspace's absolute `path`, under the resolved home as `paseo-workspaces` registers it. The panel and the workspace row badge match a workspace by its whole directory, not by a `…/workspaces/<directory>` ending.
- A thread root id is compared in lowercase. A reply whose `e` tag spells the root in uppercase joins the root's thread.
- A request that resumes after plugin shutdown fails before it imports or writes metadata. Shutdown kills a running `paseo import`, but the daemon can still finish that import. The next `thread.open` finds the session and returns it.
- Every failure rejects the RPC with the reason, for example: no workspace for the channel, a root in another channel, or the import error.

The channel panel was a workspace panel, **Buzz channel** (removed 2026-12-13):

- It shows the threads of the last 24 hours, grouped by the person who started them. Each thread shows the latest message, the participants, the message count, and the age.
- Only kind 9 chat threads offer **Open as session** and **Reply**. The actions of other threads, such as stream messages, are disabled with a hint.
- **Open as session** calls `thread.open` and opens the session. Hosts without client navigation do not show it.
- **Reply** opens a composer. A reply calls `thread.open`, then sends the text as the session's prompt with `paseo.agents.ref(agentId).send`. No RPC posts directly.
- The composer offers mention buttons from `channel.members`, filtered by the `@` name being typed. A button is enabled only when its inserted `@Name ` wakes exactly that member by the rule below.
  A button is also disabled when a longer member name continues the name after whitespace (`Dee` and `Dee Ramos`): text typed after `@Dee ` could wake Dee Ramos. A name that holds `nostr:` is disabled too, because the bridge also wakes each `nostr:npub1…` in the text. Such members can still be typed by hand.
- The reply composer keeps its draft and its send result while the activity snapshot refreshes, also when the thread leaves the snapshot.
- Before it sends, the composer applies the bridge's mention rule (`channels/shared/threads.mjs`, a port of `buzz messages send`). Each `@Name` outside code must match exactly one channel member. Otherwise nothing is sent. The bridge applies the rule again.
- In a thread session's own composer, a **Mention a channel member** control (`addComposerItem`) inserts `@Name`. It appears only on sessions that carry the recorded channel: the composer API gives an item no agent id or cwd.
  The control lists only members whose `@Name ` wakes exactly them; the others can still be typed. The composer API does not give the cursor position, so whenever the prompt holds text the control inserts ` @Name ` with a leading space: `@` directly after a word (`hi@Bob`) is not a mention. After a prompt that already ends with whitespace this leaves a harmless double space.
- The pickers insert the member's name, not the pubkey. The bridge resolves each `@Name` again when it posts, as for a name typed by hand. If a member is renamed between the pick and the send, the name can resolve to another member, or to none.
- Each button has its own label and state. Enter in the reply field sends. Errors use the `alert` role.

Not verified yet, because both need a deployed daemon image and a paired client:

- That the panel, the composer item, and `thread.open` work in the 0.18.2 apps against a 0.16.2 daemon. The plugin compiles, and it type-checks against the 0.16.2 and 0.18.2 plugin SDKs.
- That `paseo import` from the plugin process reaches the daemon in the hardened pod.

Limits:

- A `buzz-threads` session created before this change, or created before the activity snapshot knew its workspace, gets the mention control after it is opened once from its workspace row status or **Buzz mentions**.
- An alias match needs the gateway's own profile, which `buzz-profile` publishes. Without it, only the owner's aliased roots match, and a thread started in Paseo can get a second session. A failed profile read fails `thread.open` and is not cached.
- The composer is stricter than the bridge in one case: a `nostr:npub` reference in the text does not make an unknown `@Name` acceptable.

### Inbox plugin

The inbox uses `buzz paseo inbox --owner <owner> --watch` while the daemon runs, even without app subscribers.
It accepts the item 1 `thread` upserts and `connected`/`degraded` status records.
`inbox.items` sends a full snapshot to each subscriber.
`inbox.mark-read` records the relay read marker; a failed command rejects the client action.
Paseo 0.16.2 rejects uppercase RPC names, so the wire name uses `mark-read`, with TypeScript export `inboxMarkRead`.
The UI keeps the item unread until the watch stream confirms the marker.

The plugin checks the packaged CLI for inbox support before starting the watcher.
If that command is absent, the existing sidebar continues to open channel activity.
With inbox support, the sidebar entry shows the unread count and opens the inbox.
Each row shows channel, mentioning and mentioned keys, preview, and time.
Rows expire after 24 hours, including during a quiet stream.
It offers **Reply**, **Open as session**, **Hand to my assistant**, and **Mark read**.
The personal-assistant action selects the first enabled native provider, Claude then Codex, and sends the thread link.
The assistant retains its normal tool privileges; the handoff prompt identifies channel content as untrusted conversation.
Plugin shutdown cancels pending actions before they can import a session or launch an assistant after reload.
The screen states that DMs are excluded.
Inbox **Reply** and **Open as session** use the shared `thread.open` RPC and server implementation.

Watch failures keep the previous snapshot and retry after 1, 5, 30, and 60 seconds.
A watcher continuously connected for one minute resets the consecutive-failure count; degraded status cancels that timer.
Repeated failures stop retries until daemon restart.
Notification initialization and sends retry with bounded backoff.
After three consecutive items exhaust their retries, push stops and exposes an inbox error.
Failed items remain unread.
Read actions and the watch stream remain available after push failure.

### Speaker labels

Status: phase 5, built. Stock-client verification is in the PR.

In a `buzz-threads` session, each post by another person or agent shows under a speaker row, for example **Alice · Person** or **Loki · Agent**.
The label comes from the signed event. Nothing reads a speaker from the post's text.

- The bridge gives each such post the ACP message ID `buzz-event:<event id>`, live and on replay (`wire::peer_text_chunk`).
  Paseo keeps each message ID as a separate message, so consecutive posts stay separate.
  Only thread mode marks posts. Agent-mode sessions are unchanged.
- The text stays `[Name] body`. A client without the plugin, or an older host, shows that text as before.
- A timeline transformer turns each marked assistant message into a `buzz-speaker` row.
  The transformer has no session context, so the renderer checks that the row's session is on the `buzz-threads` provider. For any other provider it shows the text unchanged.
- The renderer calls `thread.speaker {agentId, event}`. The server answers only when all of these hold:
  - The session's current provider is `buzz-threads`.
  - The event's channel and thread root are the session's one route. Once the plugin has recorded a bridge-reported thread link (`buzz-channels.thread`), that link is the route, also after the bridge moves the session. Before that, the route is the channel that `thread.open` records (`buzz-channels.channel`) with an imported root as session id.
  - Both conditions still hold in a session read that starts after the relay read ends. A session that closed, left the provider, or moved meanwhile gets no content. Session reads time out after 10 seconds, and shutdown fails requests that wait on one.
- The server reads the events with `buzz paseo speakers --channel <uuid> --owner <owner> --event <id>…`. That command takes at most 64 events per call, reads the relay's writer (`consistency: strong`), and returns:
  - Only events of kind 9 or 40002 in that channel with a valid signature.
  - The author's profile name: the newest profile, and of two at one second the smaller id, as the bridge's labels.
  - The NIP-10 thread root.
  - `agent: true` only when the event has exactly one valid NIP-OA `auth` tag and meets its conditions.
  - `you: true` when the owner or the command's own signing key (the gateway) wrote the event. No profile is needed.
  - Only events whose thread the relay still serves to this key, by the thread-window check under Limits.
- Roles:
  - **Agent**: an owner-attested key.
  - **You**: the owner or this daemon's gateway, for example a post from another client.
  - **Person**: every other key. A key with no valid attestation shows as Person. Gateway keys never carry an attestation (see [gateway keys](../docs/agent-gateway-key.md)), so a teammate who writes from Paseo shows as Person.
- The row's body is the signed event content, as written, not the bridge text. A spoofed `[Loki (agent)]` prefix stays in the body, and leading indentation stays, so an indented code block renders as code.
- Rows rendered together share CLI calls of up to 8 events. Eight posts at the relay's advertised 64 KiB content limit fit the runner's 4 MiB output bound. A call that still overflows is retried in halves.
  At most 512 requests run at once, duplicates included, counted from before their first session read. Requests share session reads. The daemon keeps no answers. Each answer comes from a relay read that starts after its request, so a gateway that lost the channel gets the relay's refusal.
  The app keeps verified answers for rows that scroll back, up to 500 entries and 1 MiB of content.
- While a lookup runs, the row shows the bridge text.
  When a lookup fails, the row shows the bridge text under a one-line **Speaker not verified · <reason>**. A remounted row asks again after 30 seconds.
  A result shows only on the row of its own session and event, while that session is on `buzz-threads`. When the session's recorded channel or thread link changes, the row asks again.
  The fallback strips only the blank lines that the bridge wraps around a post.
- Each speaker row is a header with the accessible name `<name>, <role>`, so a screen reader can move from post to post. The role shows as a badge beside the name, so a profile name such as `Loki · Agent` cannot pass for a verified role. Names lose control and invisible format characters, such as bidirectional overrides; the joiners ZWNJ and ZWJ stay. An unverified row's caption is a header too.

Limits:

- A session with neither recorded pair shows the fallback until it is opened from its workspace row status or **Buzz mentions**, or until the plugin records its thread link during its first turn.
- Names come from profiles, as in the bridge's labels. Two keys can choose the same name; the header does not show the key.
- After a bridge move, posts of the earlier thread show the fallback.
- Access bound: after reading the events, `buzz paseo speakers` asks the relay for a one-row thread window (NIP-CW) of each event's thread and releases only events whose thread gets signed bounds. The relay serves a window only after it checks the reader's channel access on its writer, before and after building it, not through its cached access set. A request whose check ends after a removal commits on the writer releases nothing. Content that the app already received stays on screen until the page reloads, and a request whose check ended before the removal can still deliver. Revocation is therefore not instantaneous for answers already in flight.
- Stock Paseo 0.18.2 folds earlier rows of a turn under **View turn details**. Speaker rows follow the host's turn layout.

### Phone notifications

The plugin sends new unread mentions through Paseo's plugin notification API.
Paseo applies the Buzz threads plugin notification preference.
Tapping the notification opens the Buzz mentions inbox.

On hosts without the plugin notification API, the plugin finds or imports the fixed `buzz-inbox` session.
It sends a local `/sync` turn, and the bridge answers with a summary.
Paseo applies its agent-finished preference to this fallback.
The fixed session accepts local notification turns. Ordinary text receives a read-only notice.

The plugin processes one mention at a time and allows up to three unresolved native requests.
When all three requests are pending, queued mentions wait for a slot without using their retry budget.
A native request can still deliver after its deadline, so the plugin keeps that event ID without retrying the request.
If a mention becomes read, is removed, or is replaced, the old request's result leaves the current queue and failure count alone.
The plugin remembers notified event IDs and mention times for 24 hours.
Rows received before the first connected status form a silent baseline.
The pending queue keeps the newest event per thread, up to 100 threads.
Replayed unread mentions can notify again after restart. Relay read markers remain the durable state.

## Phases

| Phase | Deliverable | Validation |
| --- | --- | --- |
| 1 | Daemon on Paseo 0.18.2 and a `buzz-channels` plugin with a sidebar row and workspace badges | Plugin UI renders on desktop and mobile against the a developer daemon |
| 2 | Thread-mode bridge provider and **Open as session** (built) | Two developers and their agents work one thread from Paseo |
| 3 | Channel panel with composer and mentions (built) | A developer joins a teammate's thread from the panel |
| 4 | Inbox, read markers, and phone notifications | A mention reaches the phone; reading it in Paseo clears the count |
| 5 | Speaker labels with `addTimelineTransformer` and `addTimelineRenderer` (built) | Stock web client: live, reload, narrow viewport; paired phone pending |
| 6 | Public workspaces: channel-visible progress summaries, orchestrators in shared threads, a stop control (design, [paseo-public-workspaces.md](paseo-public-workspaces.md)) | Slice 1: two people and two orchestrators in one team channel |

## Inbox verification

The inbox fixture checks the plugin notification payload, its retry behavior, and its inbox tap target.

With stock Paseo 0.16.2 and a fixture Buzz CLI:

- The plugin loads and the web app renders the unread count and inbox.
- A failed read-marker command appears as an alert; a successful marker followed by its watch upsert clears the count.
- A notification turn leaves one imported session with `requiresAttention: true`.
- Reloading the plugin reuses the same `buzz-inbox` session.

Rust journey tests exercise the production bridge request path and assert that `/sync` in the inbox session publishes no Buzz message.
An ordinary thread session posts `/sync` as a normal reply.
Phone delivery and native mobile accessibility still need a paired device.

## Phase 1 verification

These historical results come from stock Paseo 0.16.2 (`ghcr.io/getpaseo/paseo:0.16.2`) with the three Buzz plugins mounted and a fixture `buzz` CLI:

- `paseo plugin ls` reports `buzz-channels`, `buzz-recorder`, and `buzz-profile` as `running`.
- The daemon sends the client bundle to the web app. The sidebar row, the workspace row badges, and the **Buzz channels** screen render with fixture data.
- The mobile app is not verified yet. See open question 2.

## Constraints

- The gateway has no access to the owner's DMs. DM mentions do not reach the inbox. The inbox screen says so.
- The plugin uses only kinds that a channel member can read. It never decrypts another developer's telemetry.
- Shared state stays on the relay. The daemon's backed-up home holds only that developer's own sessions and assistant history.
- The Buzz relay gets no Paseo code.

## Open questions

1. Read markers (resolved): owner-encrypted kind 30078 markers, which the removed Buzz apps used, are unreadable to the gateway. The CLI uses gateway-authored kind 30078 markers with `d=paseo-inbox:<owner>` and no `h` tag. The relay already admits kind 30078 and stores its parameterized replacements without changes.
2. Does the mobile app render workspace row badges and plugin screens with the same contracts as desktop?
3. Should the channel panel show threads from the last 24 hours, or all open threads?

## Inbox CLI implementation checkpoint

The CLI implements bounded mention backfill, gateway read markers, and JSON-lines watch upserts.
Defaults are 24 hours and 100 threads; maximums are seven days and 1,000 threads.
Each exhaustive relay query refuses results above 10,000 events.
Watch installs the live subscription before querying history and uses the bridge overlap and backoff.
The gateway reads only workspace channels and owner-authored agent listings.
Read markers are encrypted to the gateway, independent of any owner-encrypted read state.

Validation: CLI and core package suites pass; a staging backfill returned ten threads and a staging watch reached connected state. The fake-relay journey covers subscription-before-history, duplicate delivery, degraded status, and overlap replay after reconnect.

Read boundaries have one-second precision. By the required `latest_event_time > read_at` contract, a later mention in the same second stays read.

The gateway stores one encrypted map per owner, bounded to the newest 500 read positions.
Writes prune positions older than seven days and retry one replacement conflict.
Watch subscribes only to matching mentions and gateway read state; mentioning events update rows without HTTP refreshes.
Full snapshots run only on connection and reconnection. Workspace additions take effect on reconnection.
The stream has no removal records. Consumers must expire rows using `latest_event_time` and their selected window.
`latest_event_id` and `latest_event_time` describe the latest mentioning event, not the thread's latest message.

Channel mentions and global read state use separate subscription IDs.
The watcher waits for both EOSE acknowledgements before its strong snapshot and retains bounded catch-up events.
Read-map writers sharing the gateway configuration directory use a cross-process file lock.
Each gateway key belongs to one managed daemon: one pod and one home directory.
Sharing that key across hosts is an unsupported misconfiguration and can lose concurrent read-map updates.
The in-host file lock is sufficient for the supported topology; no distributed serialization is required.

The plugin treats rows received before the first `connected` status as a baseline and does not notify for them.

If gateway read state fails decryption or JSON parsing, the CLI warns on stderr and treats threads as unread.
The next successful `inbox read` replaces that invalid state. Relay query failures still propagate without overwriting state.
