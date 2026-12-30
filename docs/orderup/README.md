# OrderUp handoff proposal

OrderUp stays off. Run `node --test docs/orderup/reference.test.mjs` from the
repository root. The [assignee](decision.json), [waiting peer](peer-waiting.json),
[child bindings](child-join.json) and [model](reference.test.mjs)
are synthetic. They use no service, daemon or credentials.

Ported from the reviewed legacy Buzz repository. Numbers such as #443, #447,
#451, #452 and #458 refer to that repository's pull requests, not to
`voltagecloud/ghost-kitchen`.

**The feed is inactive until Order Up changes.** Nothing publishes a grant
file, so every read returns null and the Board shows no linked runs or review
evidence. The [upstream contract](#order-uplinked-readv1) below says what is
missing.

## Compatibility

At Buzz `9aaaca9d02`, [tools.mjs](../../voltage/images/paseo-daemon/tools.mjs)
forwards JSON to both intake endpoints and maps `cancel_run` and `retry_run`
to RPC by run UUID. Source comparison with OrderUp `d9955f3` follows.
No live service was exercised.

* **Intake.** [POST /api/v1/runs](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/api.rs#L881-L915)
  calls [enqueue_run](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-controller/src/controller.rs#L4842-L4931)
  with target_id, title and instructions for a new queued run.
  [attach_session](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-controller/src/controller.rs#L5283-L5526)
  at POST /api/v1/runs/attach also requires a Paseo agent_id UUID and provider.
  It adopts existing work but creates a new coding run and session record.
  Neither operation opens a Buzz thread or looks up an existing run by intent.
* **Replay.** Both generate fresh run and synthetic issue IDs. The optional
  identifier and fingerprint provide no replay receipt. The [open issue index](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-db/migrations/0001_baseline.up.sql#L499)
  guards issue_id and [insert conflicts](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-db/src/controller_store.rs#L812-L859)
  return errors. The [recent list](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/api.rs#L2090-L2118)
  is bounded and filtered by stage. Without durable intent lookup, a lost
  response to either POST requires manual reconciliation. Never resend.
* **Readback.** Use [GET /api/v1/runs/{id}](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/router.rs#L147-L148)
  for a known ID. The [plugin run](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/plugin/shared/contracts.ts#L24-L40)
  includes stage, attempt, updated, summary, cancel and an optional PR URL.
  The [run logbook](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/pages/order.rs#L525) lives at
  `/runs/{id}`. Require trusted origin and viewer authorization before linking.
  Project safe status separately. Neither timestamps nor attempts supply a
  monotonic snapshot revision. Never surface raw logs or infer a decision from stage.
* **Mutations.** The [plugin](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/plugin/client/inbox.tsx#L830-L856) uses
  [cancel and retry RPCs](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-controller/src/controller.rs#L2493-L2529).
  [Storage](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-db/src/controller_store.rs#L1082-L1165)
  sets a stop flag for eligible active runs, excluding publication stages and
  pr_open. Acknowledgement does not confirm cancellation. Retry requeues the
  **same run ID** and increments attempt for failed, needs_you or interrupted
  runs subject to feedback, attempt, profile and task checks. It clears
  head, tree, agent_id and the cancel flag. Both controls need keyed command readback.
* **Decisions.** [Offer acceptance or decline](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/api.rs#L675-L706)
  concerns an order version. [Station records](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-server/src/api.rs#L598-L629)
  concern an order. [Plugin answers](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/plugin/server/decision-chat.ts#L84)
  resolve [tracker waits](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-controller/src/controller/decision_chat.rs#L218-L248)
  by issue, wait, agent and request hash. None supplies a Buzz assignee's
  run decision or a run Resume operation. Keep status and authorized open
  only. The remaining contract and fixtures are proposals.

Keep the [v1 plugin row](../../voltage/images/paseo-daemon/channels/server/handoffs.mjs)
unchanged (`buzz-handoff:<childId>`, kind `buzz-handoff`, version 1, data
`{childId,label,title}`). Its authenticated child card and waiting metadata
still work alone.

### Joining two handoffs on one root

Proposal, not built: at delegation or verified attachment the daemon would
persist a private binding from the authenticated child to the signed intent, in
the store named under [Smallest upstream change](#smallest-upstream-change).
Scope that binding table to the viewer, parent timeline, channel and canonical
root. Within that scope look up v1 data.childId, then fetch the current viewer projection by the
bound handoffId. The child ID is local and never defines the shared intent.
Recompute on either arrival and permission changes. Leave v1 alone for
missing, ambiguous or mismatched bindings. Never guess from title, root
alone, position or arrival time.

In [the fixture](child-join.json), child-a maps to [the waiting
decision](decision.json) and child-b to secondSnapshot. Both cards have
the same title and appear in reverse binding order.

Plain ACP and rich rows (#452) may coexist. Preserve retained handles and rows
on provider changes. Render a safe summary and Buzz thread link as fallback.
Ignore unknown snapshot versions and never infer commands from timeline text.

## Snapshot schema

| Field | Meaning |
| --- | --- |
| version | Integer 1 for this separate projection |
| handoffId | Lowercase 64-hex signed Buzz intent event ID, persisted before dispatch and reused across taps and transport retries |
| channel, root | Membership-gated channel UUID and canonical root event ID (64 lowercase hex), immutable. Link as `buzz://message?channel=<channel>&id=<root>` |
| runId, runLink | Nullable UUID until bound, then immutable. Optional nullable HTTPS link from a trusted origin bound to that run, returned only after checking viewer access and checked again on open |
| revision | Positive safe integer increasing per handoff. Apply only newer authoritative full snapshots. Refetch on conflicting equal revisions or binding mismatch |
| state | pending, running, waiting, succeeded, failed or cancelled. Terminal states are final within an attempt. Lost contact is a local stale indicator over the last confirmed state |
| goal, step, updatedAt | Channel-safe plain strings for goal and current step, plus RFC 3339 confirmation time. Time never orders updates |
| blocker, outcome | Nullable safe summaries for a block or terminal result |
| decision | Null or an unresolved run-scoped opaque id and assignee Buzz pubkey (64 lowercase hex), visible only to the authorized assignee |
| decision.question | Optional sanitized plain text for the authorized assignee only while waiting |
| allowedActions | Viewer-specific subset of status, open, cancel, retry. Empty on denial. Hints only |

Accept a question only from the dedicated, upstream-sanitized decision field.
Omit blank, multiline, control-bearing, markup-tagged or overlong values
(maximum 280 UTF-16 units). Render literally without linkification or Markdown.
Never reconstruct it from the public step, logs or other text. Missing text
leaves status and authorized open unchanged. On resolution or access loss
discard private decision content immediately, including cached card details.
The model uses operator permission as the synthetic run grant.

Use the authenticated Buzz owner pubkey behind a live grant as viewer. Refresh
permissions even at unchanged revision and clear revoked views. Only share
sanitized fields as signed relay records. Keep restricted projections private,
including decision details and links. Never copy logs, prompts, raw errors,
tokens or private text into rows, alerts or summaries.

## Ownership and recovery

* The proposed trusted coordinator persists one signed intent per user request
  and atomically reserves its ID before any enqueue. Attach adopts existing
  work without enqueue. Reject a second intent for an already bound run.
  The execution service must durably enforce uniqueness
  by intent and support lookup by that key. On timeout or crash, read back
  the original binding. Until confirmed, show pending and reconcile only.
  If lookup is unavailable require operator reconciliation. Never restart on
  disconnect, missing evidence, import, attach, reconnect or replay.
* Each viewer's daemon serializes [thread open](../../voltage/images/paseo-daemon/channels/server/threads.mjs)
  by viewer/channel/root. Import and attach converge on the same buzz-threads
  record across devices. Match root or verified owner/gateway buzz-acp alias
  through native and plugin handles. Rescan retained records after uncertainty,
  revive archived matches, count creation before metadata writes (#447) and
  respect record and process admission (#451). Defer on contention. Multiple
  handoffs share that session without sharing run identity.
* Before either [delegated watch](../../voltage/images/paseo-daemon/channels/server/delegated-watch.mjs)
  (#443) or the linked card alerts, correlate verified prompt evidence with
  the decision. Both use one durable coordinator inbox entry keyed by
  (runId, decision.id, recipient pubkey). Hold ambiguous matches. Preserve
  unrelated question/lost/ended alerts and evidence-based recovery. A newer
  confirmed snapshot closes the old entry on all clients, including offline
  clients on refresh. Retain deduplication history through replay.

## Actions

The coordinator checks current membership, grant, run permissions, capability,
run binding, state and expected revision at execution. Require explicit Cancel
confirmation while running. Bind the confirmation ID to the viewer, command
key, handoff, run and revision. A copied confirmation cannot authorize a new
key. The model uses a synthetic counter for IDs.

Retry requires a fresh explicit command key after failure. Keep the handoff,
run, child card and viewer thread. Never enqueue or attach again. Track the
upstream attempt internally, independently of the card revision. Only verified
run readback at a newer revision can advance to a higher attempt, even if the
viewer missed the previous terminal update. Clear the old decision and resolve
its alert. Retire resolved decision IDs for the run and suppress reused IDs
without discarding fresh status. Ignore older
attempts even at higher revisions. Bind pending commands to their original
attempt and ignore late confirmations. A higher attempt alone cannot confirm
a user command. Retry stays disabled pending a matching keyed receipt.
The model simulates readback only and treats the fixtures as attempt one.

Never map Resume to Retry. For Resume and decisions offer only status or an
authorized link. Buzz thread pause/resume controls agent participation separately.

Atomically record the first submission under a unique command key with immutable
(viewer, handoffId, runId, action, expectedRevision, confirmation ID) and result
{key, status, revision}. Persist rejection even when access is denied. A rejected
key stays rejected after permission returns. Cancel requires a fresh confirmation
and a new key. Reject conflicting reuse without replacing the original result.

Recheck access before returning any stored result. A denial on replay hides
the result and leaves it intact. Return detached values so retained responses
cannot change after revocation or modify stored results. Serialize by target
and coalesce independently confirmed requests for the same viewer, handoff,
run, action and revision only while pending. Double taps with different keys resolve to the first pending
command’s canonical key, including after confirmation. Only pending commands
can accept readback. Rejected and confirmed results are final.
A transport acknowledgement leaves pending. Only authoritative readback
confirms the effect and advances the snapshot. Reconcile uncertain commands
by key without repeating the effect. Keep controls disabled until these
upstream guarantees are verified.

The model uses shared in-memory tables as stand-ins for durable transactions
and trusted inputs for authenticated events. It exercises Cancel as the
mutation example. It cannot establish persistence, concurrent service behavior
or availability of any upstream capability.

## Hosted linked read

The Buzz channels server exports `linkedRuns` (`thread.linked-runs`). Send
`{parentId, channel, root, generation}` on mount, activity refresh, reconnect
and immediately before open. Use the current permission generation and discard
late responses by request order. Replace the entire GoalRead even on equal revisions. Clear on
null, error, stale activity, route change or permission loss. Convert
`binding.openOrigin` into the native callback only while the matching snapshot
allows open. After rechecking viewer, route, epoch, binding, attempt, revision and
origin, open only the freshly returned canonical link. Never persist the URL.

Each activity event carries `linkedRunSource`, true while the daemon can read a
grant file. When it is false the app sends no `thread.linked-runs` call and
clears what it holds. It reads again on the first event that says true.

Hosted prerequisites (new configuration, disabled by default):

* No publisher exists today. A trusted publisher would atomically replace the file in a private directory mounted
  read-only (avoid single-file mounts and Kubernetes subPath) at
  `/etc/paseo-buzz/order-up/linked-runs.json` for the daemon owner. Use
  `{version: 1, viewer, expiresAt, links}` with a Buzz hex pubkey, short expiry
  in Unix milliseconds and up to 64 links (8 per thread). Remove grants
  immediately on revocation. Each link supplies `parentId, channel, root, childId,
  handoffId, runId, attempt, revision, stage, updated, goal, open`, plus the
  optional fields under [Decision, blocker and outcome](#decision-blocker-and-outcome). See the
  [synthetic publisher](../../voltage/images/paseo-daemon/test-linked-runs.mjs).
  `ORDER_UP_LINKED_RUNS_FILE` moves the path, for example for the harness.
  The publisher verifies child association and viewer access, sanitizes goal,
  enforces unique identities and durably advances revision across attempts.
  Rebind parentId on session replacement without changing handoff identity.
  Neither a thread row nor the local controller establishes these grants.
* Before and after the native fetch, `buzz paseo linked-read` asks the
  authenticated relay for a fresh `POST /channels/delegated-access` decision.
  The relay locks the active delegation and requested channel in one writer
  transaction, checks existing channel-members or channel-admins permission,
  both posting roles and an unarchived stream or forum. The CLI verifies the
  gateway, owner, channel and unique request ID. Missing support, denial or
  stale replies hide the card. There is no roster fallback. Keep publishing
  disabled pending review. Do not widen a grant to enable this read.
* Configure `ORDER_UP_SERVER_API=http://127.0.0.1:8741` and the existing
  `ORDER_UP_API_TOKEN` if required. Each read checks the native
  [RunDetail.run](https://github.com/tee8z/order-up/blob/d9955f370a9761213b8774d0c394ffc5269fad0a/crates/order-up-core/src/delivery.rs#L173)
  id, attempt, stage and exact updated string. Unknown stages and mismatches
  drop the row until a fresh projection arrives. No dispatch or mutations.
  Only owners, admins and members with live post access qualify.
* Set `ORDER_UP_AUTHENTICATED_LOGBOOK_ORIGIN` only for an HTTPS origin
  enforcing viewer authentication and per-run authorization on every
  `/runs/{id}` request. This is an operator attestation. Buzz cannot infer
  authentication from HTTPS. Without it or an explicit boolean open grant,
  reads return status only. No controller token travels to the client.

### Decision, blocker and outcome

The native run carries no decision, so each of these comes only from the
publisher's link, already sanitized upstream, and each is a separate grant.
Omit a field to withhold it. Invalid values become null; the daemon never
fills them from the stage, summary or logs.

| Link field | Returned when |
| --- | --- |
| `blocker` | Plain line (at most 280 UTF-16 units, no markup, controls or line breaks) while the run is waiting |
| `outcome` | Same rules, while the run is succeeded, failed or cancelled |
| `decision: {id, assignee, question?}` | The run is waiting and `assignee` is the daemon owner. `id` matches `[A-Za-z0-9._:-]{1,128}` and is unique per run. A question that fails the line rules is dropped and the decision stays |
| `prUrl` | A `https://github.com/<owner>/<repo>/pull/<n>` link with no query, fragment or credentials. Otherwise null |
| `review: {state, merged, assignee, action, head, requestId}` | See [Review evidence](#review-evidence) |

The binding then carries `decisionId`. The publisher issues a new decision
`id` for a new attempt and removes the decision on resolution at a newer
revision. A reused `id` never alerts again.

### Run state

`waiting` means the run needs an answer. An open pull request is not waiting.

| Order Up stage | State |
| --- | --- |
| queued, claiming | pending |
| coding, preparing, packaging, verification_queued, checking, review_queued, reviewing, publish_queued, publishing, publication_retry | running |
| ready | running; waiting only with a decision assigned to the viewer |
| needs_you, publication_attention | waiting |
| pr_open, done, merged | succeeded |
| failed, interrupted | failed |
| cancelled, closed | cancelled |

The Board puts `waiting` under Needs you only when the decision is the viewer's.

### Review evidence

The binding carries `prUrl` and `review`, which the Board's Ready to check
rules consume (ghost-kitchen #255). Both come from the publisher's link, which
must verify them against the pull request. `review` is returned only when:

* `assignee` is the daemon owner and `action` is `review` or `merge`;
* `prUrl` is valid, `head` is a full commit SHA and `requestId` matches
  `[A-Za-z0-9._:-]{1,128}`;
* `state: "open"`, `merged: false` and the run is at `pr_open`; or `state:
  "closed"` and the run is at `pr_open`, `done`, `merged` (`merged` requires
  `merged: true`) or `closed` (`closed` requires `merged: false`).

Anything else is null. Null never means that a review is needed. A new review
request or head needs a new `requestId` or `head` and a higher `revision`.

## order-up.linked-read.v1

Proposed read for Order Up. It does not exist: the only lookup exposed today is
`lific_status`, for the Lific pilot. [Fixtures](linked-read.v1.json) are
synthetic, and `voltage/images/paseo-daemon/test-linked-contract.mjs` runs them
through the daemon producer.

Request, one handoff per call, over Order Up's authenticated loopback RPC:

```json
{"version": 1, "handoffId": "<64 hex>", "root": "<64 hex>", "channel": "<uuid>", "viewer": "<64 hex>"}
```

Order Up applies its relay `lookup` and `read_run` permits for that exact
viewer on every call. It never lists runs, matches text or accepts a run ID.

Response:

| Field | Rule |
| --- | --- |
| `version` | 1. Readers ignore other versions |
| `status` | `bound` or `unavailable`. Unknown, denied, revoked and unbound handoffs all answer `{version, status: "unavailable", handoffId}` |
| `handoffId`, `root`, `channel`, `viewer` | Echo the request |
| `run.runId` | UUID, immutable for the handoff |
| `run.attempt` | Positive integer. Must increase whenever a run leaves `pr_open`, `done`, `merged`, `closed`, `failed`, `interrupted` or `cancelled` for further work; the client drops a finished attempt that restarts |
| `run.revision` | Positive integer, durable, increasing on every change to any field, including access and review evidence. Order Up has no such counter today |
| `run.stage`, `run.updated` | Exactly as `GET /api/v1/runs/{id}` returns them |
| `open` | Boolean. `true` only when this viewer may open `/runs/{runId}` in the authenticated logbook, decided by Order Up on this call from its per-run permits. A `bound` answer alone does not imply it. The publisher copies it to the grant link's `open` and writes `false` for anything but `true` |
| `goal` | Sanitized plain line, 1 to 280 UTF-16 units |
| `blocker`, `outcome` | Sanitized plain line or null |
| `decision` | Null or `{id, assignee, question?}` |
| `prUrl`, `review` | Null or as under [Review evidence](#review-evidence) |

### Smallest upstream change

These are proposed requirements. None of the per-handoff read, the revision
counter, the handoff association store or the grant publisher exists today. The
current attempt field alone does not guarantee a new attempt when work resumes
on an open PR.

1. Order Up must extend the `lific_status` lookup in
   `BuzzIntake::relay_delivery` to serve the authenticated
   `order-up.linked-read.v1` request above for one `order-up.enqueue.v1`
   handoff. Check the viewer, channel and root against that signed handoff
   before returning the authorized projection, including `open`.
2. Persist a monotonic revision **per handoff** with the projection. Advance
   it on every change, including revocation, renewal, decisions, the `open`
   permission and PR review evidence. Never reset it across retries, restarts
   or attempts. When work resumes from `pr_open` (even on the same PR and run),
   increment `attempt` before exposing resumed work. Return the new attempt in
   both the projection and the native run detail. A revision bump alone cannot
   reopen an attempt.
3. **Proposed, does not exist today:** the Buzz channels plugin's server
   (`voltage/images/paseo-daemon/channels/server/`) owns a durable association
   store at `$PASEO_HOME/buzz-handoff-links/links.json`. Its contents are
   `{version: 1, viewer, links: [{handoffId, channel, root, parentId, childId}]}`,
   with one entry per `handoffId`, replaced atomically (temporary file, sync,
   rename) and readable only by its owner. `parentId` is
   `agent.parentAgentId` and `childId` is `agent.id`. The daemon's
   [creation hook](../../voltage/images/paseo-daemon/channels/server/handoffs.mjs)
   sees those two local IDs today, but stores no association, and its parent
   timeline card has no signed handoff ID. No daemon code submits
   `order-up.enqueue.v1` today either. The step that will submit it must pass
   the signed event ID to the plugin, which records the entry before dispatch
   and rewrites `parentId` on session replacement. Never infer a match from a
   shared thread.
4. **Proposed, does not exist today:** a trusted Order Up publisher runs beside
   the daemon with a read-only mount of the `buzz-handoff-links` directory. It
   reads `links.json`, requires `viewer` to be the daemon's owner, and sends
   each entry's `handoffId`, `channel` and `root` to the linked read. Agents in
   the daemon may be able to write under `$PASEO_HOME`, so an entry is only a
   placement hint and never grants access: only Order Up's answer does. The
   publisher drops duplicate or conflicting entries, joins `parentId` and
   `childId` onto a `bound` answer and atomically replaces that viewer's
   short-lived `linked-runs.json` as described under
   [Hosted linked read](#hosted-linked-read). It removes revoked links
   immediately. A missing or unreadable `links.json` publishes no links. Until
   the store, publisher and mounts exist, leave the feed disabled. A missing
   grant file requires no polling and produces no error.

### Runs from a private assistant chat

A run started from a private chat with no channel thread has no `channel`,
`root` or signed handoff. It gets `unavailable`, no grant link and no Board
card. It stays visible in Order Up itself. Showing it on the Board would need a
separate owner-scoped contract; do not invent a channel or root for it.

## Rollout order

1. Relay: adds `POST /channels/delegated-access`. No migration.
2. CLI: adds `buzz paseo linked-read`.
3. Daemon image, carrying that CLI and the plugin. Still inert.
4. Not built yet: the Order Up read, the daemon's handoff association store and
   the publisher. Only then add the mounts and `ORDER_UP_*` settings.

### Decision notices

`server/linked-decisions.mjs` sends one Paseo notification per
(runId, decision id, owner) when the read above returns the owner's decision.
It re-reads each route the grant names with a decision, every minute, after
the first app or RPC connects with the local API configured and the grant
file present. Removal stops the timer on its next tick. After the file
returns, the next app subscription or RPC that attaches the notifier
restarts it. It refreshes the activity feed for that pass
only when no app keeps it live. The title is "Your decision" and the body is
the goal. The question never appears in a push. Sent keys persist in
`$PASEO_HOME/buzz-linked-decisions.json`, so reconnects, restarts, failed
reads and revocation do not resend. Tapping the notice opens the parent
session and highlights the decision while it is still current. Paseo cannot
withdraw a sent notification: resolution, a newer attempt or lost access
clears the highlight and the pill. Resolution, a newer attempt or removal of
the grant ends the open entry. While that entry is open
the #443 watcher holds its owner push for a question from the same child.
No shared evidence ties a thread question to the decision, so the push is
deferred, not dropped: once the decision resolves, a question still open gets
its one push and an answered one gets none, across restarts. The Buzz thread
decides "answered": a decision resolved in OrderUp without a thread reply
still leaves the question open. A failed linked read keeps the entry open
while the grant still names the decision; removing the grant ends it. The assistant
still receives every worker notice, and lost and ended alerts push as before. Paseo shows an earlier #443
push separately because no shared evidence links the two.
