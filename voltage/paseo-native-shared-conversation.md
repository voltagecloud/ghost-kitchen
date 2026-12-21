# Native shared conversation in Paseo: design proposal

Status: historical proposal, written as a prototype for review. When it was
written nothing here was deployed; this file does not track later work. Taylor approved
requiring client upgrades, so this design targets stock Paseo 0.21 and later
on phone and desktop, with no legacy fallback and no separate channels UI.

It refines Decision 8 and Decision 9 of
[paseo-public-workspaces.md](paseo-public-workspaces.md). It changes no
authorization, no event kind and no relay code.

## Goal

Two people, Taylor and Graham, work in one Buzz thread with their own
agents. Each opens the thread as an ordinary Paseo chat session in their
normal workspace. The conversation fills the screen. One compact
**In this thread** pill next to the composer says the thread's state at a
glance. Tapping it opens the roster: who is here, what the agents do, which
question waits and who owes the answer. Anyone who may post can pause every
agent in the thread from the roster.

## What a member sees

| Part | Rendering | Source | Status |
| --- | --- | --- | --- |
| Session | A `buzz-threads` session in the member's own workspace, opened from the workspace row or **Buzz mentions** | `thread.open` | Working (merged) |
| Person messages | Bubbles in the person's stable color, name and **Person** above | `_buzz/thread_item` | Working where the plugin owns the provider |
| Agent replies | Markdown, owner-color left border, "Graham's agent" chip | `_buzz/thread_item` | Same |
| Own agents' tool calls | Structured sessions can show native collapsible tool rows after one name chip per run. Only the owner sees them. | Gateway-addressed `24200` frames | Same |
| Teammate's agents | A progress row only when the owner made the workspace public; otherwise a **Private** row before each reply | `buzz-progress`, owner's `30621` marker | Same |
| **In this thread** pill | One composer pill with an icon and a short label. Desktop: the roster opens in a popover. Phone: it opens in a bottom sheet. | `addComposerPillItem` (0.21), activity snapshot, `thread.state`, Buzz mentions, `channel.members` | **New in this branch** |

### The pill

The pill is bound to the exact Buzz thread (channel and root) of the
session in that tab. A tab that is not a Buzz thread session has no pill.
Two tabs of the same thread share one state, so a Pause sent from one shows
in the other. The pill stays next to the composer when the member scrolls
up or the keyboard is open, so the status never scrolls away.

Paseo cuts a pill label after about 14 characters. The label is one word or
count. The accessible label and tooltip say the whole status, for example
"In this thread: Tyr asks you; Graham asks you". The most urgent status
wins:

| Order | Label | When |
| --- | --- | --- |
| 1 | `Pausing…` / `Resuming…` | The viewer's control was sent and no later read shows it yet |
| 2 | `Not confirmed` | The control failed, or no read confirmed it by the deadline |
| 3 | `Unavailable` | A quiet thread could not be read; the roster says why |
| 4 | `Loading…` | A quiet thread is being read on its own |
| 5 | `Not updating` | The snapshot is stale or older than 3 minutes |
| 6 | `Paused` | The thread shows a pause; the title says who paused it |
| 7 | `2 for you` | Questions the viewer owes |
| 8 | `1 waiting` | Questions other owners owe |
| 9 | `3 working` | Agents working |
| 10 | `4 people` | Nothing above applies |

### The roster (popover or bottom sheet)

```text
4 people · 3 agents  [Meeting]
Tyr waiting on you · Loki waiting on Graham · 1 private
[Pause all]
┃ Graham asks you · from your mention                       [Reply]
┃ @Taylor I'd ship behind the flag, but it's your call.
┃ Tyr asks you                                              [Reply]
┃ Loki is waiting on Graham
● You     Tyr · waiting on a decision · summary 10m ago
          Your agent shares progress summaries with teammates.
● Graham  Loki · waiting on a decision · summary just now
● Morgan  Scout · private. Morgan keeps activity private. Only replies are shared.
● Priya (guest, reads only)
Updated just now
```

This example shows Taylor's roster after opening the thread from Buzz mentions.

- **Counts and activity** come first. Activity lists who waits on whom,
  then live work, then quiet states as counts. A `working` summary older
  than 10 minutes reads `unknown`. In a paused thread it reads `paused`.
- **Pause control** comes next, so it is never below a long roster. It is
  the only place where Pause and Resume are.
- **Questions**: the pill counts all questions the viewer owes. The scrollable roster
  lists every question, with the viewer’s first. Members can **Reply** to their
  own questions. Guests can only read them. Reply closes the roster, selects the asker by pubkey, inserts a unique name or an explicit NIP-19 reference in that tab's
  composer and focuses it. Other owners' questions say "Loki is waiting on
  Graham". They never say "you" and never reach the viewer's inbox.
- **People** come next: the viewer, then owners by their most urgent agent,
  then other members, then guests and unverified owners. Each row says what
  the viewer may see of that agent.
- **Freshness** comes last: "Updated just now", "Not updating: last update
  10m ago", or how a quiet thread was read.
- Colors only repeat who a person is. Every line is text, and each button
  has one accessible label.

### Questions and who owes the answer

| Source | Who owes | Rule |
| --- | --- | --- |
| A fresh `needs-you` summary | The agent's NIP-OA owner | Decision 2 reader rules; only public owners' summaries count |
| An unread Buzz mention of the viewer in this thread | The viewer | `inbox.items[].owner_mention` only. The mention's author is the asker |

An agent that asks in both ways is one question.

### Tapping a mention returns to the question

1. The member taps **Open thread** or **Reply** on a Buzz mentions card.
2. The inbox records the mention's event as the question in focus, then opens
   the session (existing `thread.open` and `navigation.openAgent`).
3. The pill of that tab counts the question, and the roster shows it first,
   marked **from your mention**, even after it is read, with **Reply**.

Paseo 0.21.3 cannot scroll a session to a timeline item, so the roster brings
the question to the member instead (gap G4 below).

### Pause all, Resume and their states

Pause all and Resume are only in the roster. The plugin's existing
`thread.control` RPC sends them, so authorization and the bridge's real
pause semantics do not change. The pill never says a control took effect
before a read of the thread shows it.

1. After a control, the server reads the relay again at once
   (`refreshSoon`), not at the next 60 s refresh.
2. A thread that the snapshot holds is checked on each snapshot. A thread
   that the snapshot does not hold, such as one quiet for more than 7 days,
   is read on its own with `thread.state` after 1.5 s, 8 s and 25 s.
   Active threads still pending get direct checks after 25 and 50 seconds.
   Direct reads also cover snapshots missing the root or part of its history.
3. Only a read taken after the send counts (`verifyControl`). Pending ends
   by 60 s in one of the states below. It never stays pending.

| State | Pill | Roster shows | Rule kept |
| --- | --- | --- | --- |
| Idle | Status as above | **Pause all** | Any member who may post |
| Confirm | Unchanged | "Pause every agent in this thread?" Pausing cancels running turns. **Pause all agents now** and **Cancel** | Confirmation required |
| Sending | `Pausing…` | "Sending the pause…" with no button | |
| Pending | `Pausing…` | "Pause sent. Checking the thread…" with no button | Only a later read's `paused` counts |
| Verified | `Paused` | **Paused by you** and **Resume** | |
| Not confirmed | `Not confirmed` | "The thread does not show the pause. Agents may still be running; try again." | 60 s elapsed since acceptance on the local monotonic clock |
| Unavailable | `Not confirmed` | "Pause sent, but this thread's state can't be read here (reason). Check the thread before you rely on it." | No guessed state |
| Failed | `Not confirmed` | The RPC error, and the button again | |
| Paused by another member | `Paused` | **Paused by Graham** and **Resume** | |
| Resume cooldown | `Paused` | "Paused by you. You can resume again in 40 s." Resume disabled. | A member's Resume counts once a minute |
| Guest | Status only | "Guests can't pause or resume; a member can." No buttons and no Reply. | Guests cannot post |
| Stale | `Not updating` | "Not updating: last update 10m ago" | Snapshot `status: stale` or older than 3 minutes |

The roster states what Resume really does. Only agents whose session is
still running continue, and they get held results first. Requests refused
during the pause are not replayed. An agent whose session ended needs its
owner to mention it.

### A thread quiet for more than 7 days

The activity snapshot holds threads active in the last 7 days. For an older
thread, the pill shows `Loading…` and calls `thread.state`. That RPC reads
that one thread with `buzz messages thread --limit 500` and computes the same
summary as the snapshot. It returns `available: false` with a reason, never
a guessed state, when one of these is true:

- the read fails;
- the root event is not readable;
- the membership lookup cannot establish who may issue controls, or
- the page is full, so a newer control could be missing.

The roster then says "This thread's state can't be read here: reason", and a
Pause sent there ends as **unavailable**, not pending.

### Guest and private boundaries

- A guest reads the thread. The pill shows the state, and the roster gives
  no Pause, Resume or Reply, and says so. Each open reads the channel roster
  again through `channel.role`. This starts an independent signed roster read
  without waiting for profile lookups or applying the 1,000-member mention
  limit. The viewer must have posting rights in the snapshot and a verified
  non-guest role in the roster before the actions appear. A missing role
  keeps actions hidden. The bridge and relay still enforce posting rights.
- A private owner's agent shows **private** with the reason
  "owner keeps activity private", never a live state. Its replies show; its
  tool calls and progress never do.
- A public owner's agent shows progress summaries, labelled **summary** with
  their age. Its tool calls, prompts and transcripts stay owner-only.
- Sharing copy follows each agent's evidence, including for its owner.
  Private agents share no progress summaries. Unknown state makes no
  sharing claim. The roster never promises tool rows. They require a
  structured session with owner telemetry. The default provider uses text.

## Mock versus working

| Behavior | In the prototype |
| --- | --- |
| Pill, roster, status model, mention focus, Reply into the composer, pause states and their deadline | Real plugin code. Unit tests, and component tests against stock 0.19.1, 0.20.3 and 0.21.3 packages. |
| `thread.state` for a quiet thread, `refreshSoon` after a control | Real plugin server code, on fake CLI reads |
| Paseo shell, timeline, composer, pills, popover and bottom sheet, themes, phone and desktop layouts | Stock Paseo 0.21.3 daemon and web UI |
| `thread.open` from Buzz mentions, the 0.21 persistence handle | Real plugin server code against the real 0.21.3 daemon |
| Bridge items, CLI reads, Buzz mentions, `channel.members`, `thread.control` | Synthetic fixtures served by a fake `buzz` CLI. No relay. |
| Agents working, pausing, resuming | Fixture states. No harness or Sandbox runs. A control reaches the fake relay's reads after 20 s. |
| Soft keyboard on phone | Simulated by shrinking the viewport by 300 px |

The harness and how to run it: [prototype/README.md](images/paseo-daemon/prototype/README.md).

## Verified on Paseo 0.21.3

| Check | Result |
| --- | --- |
| The plugin loads with the current manifest | **No.** `Plugin "buzz-channels" requires Paseo >=0.16.2 <0.20.0. Your daemon is 0.21.3.` The harness serves a widened copy of the manifest. |
| `thread.open` imports a thread session when the plugin owns `buzz-threads` | **No on `main`:** `import failed: Failed to import agent: Invalid plugin provider persistence handle`. **Yes on this branch:** imports use `plugin:{"version":1,"data":{"sessionId":…}}`, and lookups read the id back from the handle's metadata. |
| The plugin's `buzz-threads` provider registers, and sessions ask for structured items | Yes |
| Person bubbles, Markdown agent replies (code, lists, tables, quotes), summary, Private, control and tool rows | Yes, phone and desktop, light and dark |
| `addComposerPillItem`, its popover on desktop and its bottom sheet on phone | Yes |
| The pill stays visible when scrolled up and with the keyboard open | Yes |
| The pill shows only on a Buzz thread tab, and follows the tab's thread when switching tabs | Yes |
| `useComposers({ agentId })`, `insertText` and `focus` for Reply | Yes |
| Buzz mentions → **Open thread** → the roster shows that question first | Yes |
| Pause all: confirm, pending, verified as paused | Yes, with the fake relay, on desktop and phone |
| Resume of a quiet thread read with `thread.state` | Revised phone and desktop walks stayed pending through 10 s of a simulated 20 s delay and cleared on the later read |
| Guest: state shown, no Pause, Resume or Reply | Yes |
| Crowded roster: 7 people, 7 agents | Yes. The pause control and the questions come first, and the people follow. The stills do not show scrolling to the last rows of the sheet. |
| A fresh browser runs the plugin | Only after the user answers **Allow plugin in this app?** once |
| The session tab title | Blank until the first prompt |
| `session/load` for a plugin provider | Carries an `mcpServers` entry for Paseo's own MCP endpoint with a bearer token. The bridge selects only session ID, working directory and the thread-items capability from this request. |

## API gaps and the smallest changes

| # | Gap | Effect today | Smallest change |
| --- | --- | --- | --- |
| G1 | Rich rendering is opt-in. The image leaves `BUZZ_PASEO_PLUGIN_PROVIDERS` unset, so `config.json` keeps the full `extends: "acp"` entry and sessions show `[Name] text` chunks. | Members see labelled text, not bubbles | Make the plugin own `buzz-threads` by default. Remove the `extends` entry and the text-chunk fallback. Do this only after the rich-row tests below exist. The daemon flag is unchanged in this branch. |
| G2 | The manifest accepts daemons >=0.16.2 and <0.20.0 and apps >=0.16.2 and <0.22.0 | A 0.21.3 daemon refuses the plugin. The 0.21.3 app supports the pill with the stock 0.19.1 daemon | Keep the current manifest for this pairing. Evaluate daemon compatibility separately before upgrading the image. |
| G3 | `thread.open` passes a bare session id | Fails on 0.21 when the plugin owns the provider | **Done on this branch** (`importId`, `sessionIdOf` in `channels/shared/threads.mjs`), gated on the plugin owning the provider. Remove the gate with G1. |
| G4 | No API to open a session at a timeline item or scroll to it | Tapping a mention cannot jump to the message | Upstream: `navigation.openAgent({ agentId, itemId })`. Until then the roster shows the question first. |
| G5 | A pill label is cut after about 14 characters | The pill cannot say "Tyr asks you" in full | None needed: the label is a count, and the accessible title says the whole status |
| G6 | No speaker metadata on native rows (U2) | Own tool rows need a plugin chip row before each run | Upstream U2 |
| G7 | The snapshot has no **ended** agent state | An agent whose session ended while paused shows `unknown` after 10 minutes, not "Ended: owner must mention it" | Map the harness's `Ended while paused` notice to an `ended` state in `threadAgents` |
| G8 | Participant roles are not in the snapshot | The roster calls `channel.members` on open to check the viewer and mark guests | Add `role` to snapshot participants |
| G9 | The session title stays blank until the first prompt | An unlabeled tab | Set the session title from the thread root when `thread.open` imports it |
| G10 | `thread.state` reads at most 500 events | A quiet thread with more messages shows **Unavailable** | A relay query for the latest control event of one thread |

## Findings from the walkthrough

| # | Finding | Effect | Smallest change |
| --- | --- | --- | --- |
| F1 | Early reads during relay lag previously produced a warning | A member could retry a working control | Fixed. Disagreement and unavailable reads stay pending until the 60 s deadline. |
| F2 | The phone bottom sheet does not close on Escape | None for touch users. The walk taps the backdrop instead. | None |

## Revised prototype checks

An independent Codex quality review of `f4df4c580` found these in the
prototype code. The revision addresses them in the pill with regression coverage in `test-channel-agents.mjs`, `test-thread-status.mjs` and `test-thread-view-client.mjs`.

| # | Problem | Fix |
| --- | --- | --- |
| R1 | The 7-day snapshot can hold a thread through a new message but miss its older stop, so the pill offers **Pause all** on a paused thread | Track whether the snapshot has the thread's full control history. Read the thread on its own when it does not, and show the pause as unknown if that read cannot tell. |
| R2 | Verification compares the client's send time with the daemon's refresh time. A refresh that read the relay before the control but finished after it can verify falsely. Clock skew can reject valid reads. | `thread.control` returns a daemon marker. Only reads that began after it count. The deadline uses the client's monotonic clock. |
| R3 | When the member lookup fails, `thread.state` reports `paused: null` as available, so a Resume can verify while a stop is still active | Report the pause as unavailable when control authors cannot be checked |
| R4 | A quiet thread's first read is cached for the plugin's lifetime, so a failure or another member's later Resume is never seen | Read again on reopen and reconnect, with a freshness window while visible |
| R5 | Teardown clears the store but leaves timers and RPCs running into a reloaded plugin | Scope the store and timers to each contribution and cancel them at teardown |
| R6 | A mention addressed only to the viewer's agent, without `owner_mention`, becomes a question the viewer owes | Use `owner_mention` only for personal questions |
| R7 | Reply inserts a display name. Duplicate or missing names give an ambiguous or unusable mention. | Insert the mention by pubkey with the existing `mentionOptions` helpers |

A feed UUID and increasing sequence identify the start of each read and
the acceptance of a control. A joined read keeps its original marker.
The pill ignores other feed generations and reads begun before acceptance.
Visible incomplete threads refresh every 30 s and on a new snapshot or reopen.
Each thread retains its most recent complete snapshot marker. When a
later snapshot is incomplete, the pill waits for another direct read and
discards older cached responses and late completions. Feed generations
have separate sequence numbers.

A Resume requires the preceding 59 seconds of control history. The pill
uses a direct read if a verified human Resume after the latest Stop could
change the result and the snapshot misses that interval. A regression
places the root, Stop and Resume at 5, 10 and 20 seconds after the
seven-day cutoff. The snapshot reports unknown and the full read shows
the thread resumed. If the same person also sent a Resume at second 7,
that earlier attempt already rules out the one at second 20. The Stop
remains known even when one attempt used a bound gateway.

The activity reader uses `buzz channels members --channel <UUID>` for
posting rights and for read-only roster fallback. Local CLI parsing
accepted the named option and rejected a positional UUID without contacting
the relay. Seven initial checks failed before the corrections. Four more
regressions covered late profile results, large rosters, independent role
reads and cooldown boundaries. Two more cover a delayed guest profile
after promotion and a second Resume by the same principal. All 111
focused tests passed afterward. The synthetic demotion
walk on phone and desktop checked member actions on active and paused
threads, then reopened each roster with a guest role and found no posting
actions. This exercises a fixture role change only.
Teardown cancels timers and discards late completions. Paseo's RPC API has
no abort handle for calls already dispatched.

The revised Firefox walks used 390×844 and 1280×800 viewports, synthetic
fixtures, a 0.21.3 daemon with the harness manifest and the bundled 0.21.3
web app. Both exercised Reply, quiet Resume with lag, and Pause through
confirmation. Guest controls were absent. A separate smoke test served
0.21.3 web assets with the 0.19.1 daemon's injected host bootstrap and
original manifest. Thread import, the pill and roster worked. This covers
web layouts only.

With that same stock daemon and app pairing, Firefox checks on both
viewports verified sharing copy for Taylor and Morgan as owners and
teammates. The fake bridge recorded plain loads with the provider flag
unset and structured loads in the opt-in run. The plain replay is a text
fixture. These walks check roster copy, not real agent telemetry.
Expired or malformed sharing reads suppress summaries and show unknown.
The activity feed keeps verified askers beyond the 16-agent roster preview
within its existing event and verification limits. A server test puts the
viewer’s only question in position 17. Component tests exercise 9 and 16 questions, including the last Reply's
resolved key and read-only guest behavior.

The Docker image contract could not start in this
sandbox because Docker was unavailable.

The fake ACP test injects a synthetic authorization value on load, follows
with a prompt, and checks stdout, stderr and the call log. No agent runs.
Static inspection of `acp_bridge/history.rs::on_history_load` found no path
forwarding MCP headers to an agent. Live agent traffic was outside this test.

Earlier harness issues fixed after review included the following.

The fake bridge logged raw ACP parameters, including Paseo's MCP bearer
token in `session/load`, and `start.mjs` removed `HARNESS_WORK` without
checking that it owned it.

## Rich-row tests needed before rich rendering is the default

The renderers have component tests for each row kind. These paths have no
test yet. Each can show plain `[Name] text` chunks, duplicate rows, or rows
without a speaker, and each needs a test before G1:

| Path | Risk | Test to add |
| --- | --- | --- |
| Import (`thread.open` of an existing thread) | The replayed history arrives as text chunks, or before the session has its channel and root metadata, so the route check renders nothing | Import a thread with persons, agents, summaries and a control. Expect one rich row per item, in order. |
| Reload (app restart or a new browser) | Paseo restores the timeline from its own store. Structured items that the plugin did not persist come back as text or vanish. | Reload a session after rich items. Expect the same rows, and no second copy when the bridge replays. |
| Sessions that existed before the upgrade | Sessions created under the `extends: "acp"` entry have a different provider and persistence handle | Open a pre-upgrade session on the new image. Expect it to load, and its new items to render rich, or a clear note that it is a legacy session. |
| First posts before the metadata arrives | The first `_buzz/thread_item` can arrive before the channel and root metadata patch, so the renderer's route check drops it | Deliver an item before the metadata patch. Expect it to render once the metadata arrives, not to be lost. |

## Next steps

1. Design review of the pill and roster with the screenshots.
2. Obtain independent review of the revised prototype.
3. Add the rich-row tests above.
4. Evaluate G1 with the image contract test and consider G2 separately.
5. G7, G8, G9 and G10 in the plugin and the snapshot reader.
6. Propose G4 and G6 (U2) upstream.
