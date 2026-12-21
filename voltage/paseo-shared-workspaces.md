# Shared workspaces in Paseo

Status: historical staged plan, written for review before the stages
shipped. Some stages are implemented (for example stage 7, see
[paseo-agent-allowlist.md](paseo-agent-allowlist.md)). Check the code and
[shared-channel-agents.md](../docs/shared-channel-agents.md) for current
behavior; this file does not track each stage's state.

This design supersedes two earlier rules for shared workspaces only:
"agents in a newly created channel start private"
(formerly in onboarding; [Shared workspace](onboarding.md#shared-workspace)
now describes current behavior) and the
owner-only rule for Claude subscriptions
([work-account-routing.md](../docs/work-account-routing.md#owner-only)).
Both rules stay unchanged for solo channels.

A Paseo workspace binds one Buzz channel to one daemon directory. Today a
developer sees only the workspaces that they or their own gateway created.
When a teammate creates a workspace and adds them to its channel, nothing
appears in their Paseo sidebar. This design closes that gap: **membership is
sharing**. If you are a current member of a channel that one of its current
members bound to a workspace, your daemon shows that channel as a shared
workspace, imports its new threads, and lets you post there when your role
allows it.

The design does not change the relay in stages 1–6. Stage 7 changes the relay:
a versioned grant encoding with an optional person allowlist, a
create-if-absent grant write, and pending hosted sharing choices. It needs a
separate design and security review before it ships. Stage 8 changes who may run on an owner's work accounts and
also needs a separate security review.

## Vision check

| Principle ([VISION.md](../VISION.md)) | How this design follows it |
| --- | --- |
| 2. The relay is the record | Membership, roles, workspace records, and grants are signed relay events. The daemon keeps only derived state: folders, progress cursors, labels. A lost daemon rebuilds everything from the relay. |
| 7. Delegate with a gateway key | The daemon reads and posts with its gateway key. A shared workspace confers nothing on the gateway: it posts only where the relay roster gives it a posting role. Invites add the invitee's live gateways from their own grant heads, never from discovery. |
| 9. Teams work in shared channels | A teammate's workspace channel appears in Paseo without manual setup. Threads appear as they are created, and the guest role gives read-only access. Agents placed in a shared workspace are shared with the channel unless the owner keeps them private, and teammates can steer a running shared agent in its thread. |

Tension, stated: a shared workspace makes the channel's thread list visible in
Paseo. It already was visible to the member on the relay; the design adds no
read access. It does not reveal a teammate's agent activity, telemetry, or
transcripts. Those keep the owner-consent rules of
[paseo-public-workspaces.md](paseo-public-workspaces.md).

## Terms

| Term | Meaning |
| --- | --- |
| Reader | The person whose daemon builds the list. The daemon reads with its gateway key on the reader's behalf. |
| Owned workspace | A valid workspace record that the reader signed, or that one of the reader's granted gateways created for them (`buzz-owner`). Unchanged from [workspace-records.md](images/paseo-daemon/workspace-records.md). |
| Shared workspace | A channel, not a record. A channel is shared with the reader when all of the [shared rules](#1-cli-and-bridge-the-shared-reader) hold. |
| Roster | The relay-signed kind 39002 event for a channel. Each `p` tag names one member and its role. |
| Posting role | Every role except `guest` (`MemberRole::can_post`). |
| Solo channel | A channel whose roster names only the owner, the owner's gateways, and the owner's agents. |
| Shared workspace channel | A workspace channel whose roster names at least one other person. |
| Sharing grant | The owner-signed kind 30180 event `d=<agent>:<channel>`. Enabled means shared; disabled means the owner marked the agent private. |
| Authorized member | A current member of the channel with a posting role who passes the agent's sharing grant, including its stage 7 allowlist when present, and the shared-task budget. |

## JSON contract

`buzz paseo workspace list` keeps its current output: a JSON array of owned
workspaces. Old consumers see no change.

`buzz paseo workspace list --with-shared` prints one object. `--with-archived`
may be combined with it and adds `on_archived_channels` as today.

```json
{
  "workspaces": [ { "owner": "…", "slug": "payments", "name": "Payments", "directory": "payments",
                    "channel": "…", "sources": [], "created_at": 0, "activity": "private" } ],
  "shared": [ { "channel": "8b0e…-uuid", "name": "engineering", "directory": "@8b0e…-uuid",
                "can_post": true } ]
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `shared[].channel` | Canonical lowercase UUID | The shared channel. |
| `shared[].name` | String | The relay channel name from kind 39000. Never a teammate's workspace name. Empty when the channel has none. |
| `shared[].directory` | String | `@` followed by the channel UUID. Owned directories cannot start with `@` (see below), so the two never collide. |
| `shared[].can_post` | Boolean | The reader's own roster role is a posting role. The gateway role is checked again before each post. |

Order: newest qualifying record first, then lowest channel UUID. At most
`MAX_SHARED` (32) entries, separate from the 32 owned workspaces. Channels over
the cap are reported on stderr, like skipped owned records.

The `@` prefix is reserved for shared directories. Owned slugs match
`^[a-z0-9][a-z0-9._-]{0,63}$` or map to `_<hex>`, so they never start with `@`.
The bridge treats a working directory under `$HOME/workspaces/@<uuid>` as the
shared workspace for that channel.

## 1. CLI and bridge: the shared reader

`crates/buzz-cli/src/commands/paseo/workspaces.rs` gains `load_shared`. The
bridge uses the same selection function through its own relay transport, as
it does for owned workspaces.

### Reads

All reads are strong (`"consistency": "strong"`), paged with the existing
cursor loop, and bounded by `READ_BOUND`. A read that exceeds its bound, does
not advance, or fails is an error. It is never treated as an empty or partial
result.

1. **Memberships.** Kind 39002, authored by the relay identity, `#p` = the
   reader. Each roster is verified with the relay key and its `d` tag. The
   reader is a member when exactly one `p` tag names them; its fourth element
   is the role.
2. **Channel metadata.** Kind 39000 for those channels, chunked by 256. Only an
   unarchived `stream` or `forum` channel qualifies, by the same rule as owned
   workspaces.
3. **Grant heads.** Kind 30181, `authors` = the current members of the
   qualifying channels, chunked by 256. This gives each member's gateways,
   including gateways that a rotation has since revoked. A revoked gateway
   stays a valid signer for records it created while its grant was live.
   The owned reader on both hosts uses the same historical gateway heads
   for the reader's own records, and owned selection runs before shared
   selection. A record signed by a gateway that has since left the channel
   still qualifies while its named owner is a current member.
4. **Workspace records.** Kind 30621, `authors` = the current members plus
   the gateways from step 3, chunked by 256 authors per query. Members are
   read from the rosters of step 1, so an outsider's record is never
   requested, and a gateway record counts only through its member owner
   (rule 3).

### Rules

A channel `C` is shared with reader `R` when all of these hold:

1. `R` is a current member of `C` in its relay-signed roster (any role).
2. `C` is an unarchived stream or forum channel.
3. At least one **qualifying record** binds `C`: a marked, valid workspace
   record (the existing `parse` rules) whose head is the newest at its
   coordinate, and that either
   - is signed by `M`, a current member of `C` other than `R`, with no
     `buzz-owner` tag; or
   - is signed by gateway `G` with exactly one `buzz-owner` tag naming `M`,
     where `M` is a current member of `C` other than `R`, and `G` is among
     `M`'s granted gateways (the relay accepts a `buzz-owner` record only
     through a delegated create checked against a live grant).
4. `R` has no owned workspace bound to `C`. **Owned bindings win**: the owned
   directory keeps the channel.

Records from non-members never count, even if their tags name `C`. Membership
of the record's signer is checked against the current roster, so a teammate
who leaves `C` stops conferring it. Nothing else of a teammate's record is
used: not its name, slug, sources, activity marker, or `paseo-workspace` tags
on their thread roots.

`can_post` is `R`'s own role. The gateway's role is checked separately before
a post (below).

### Failure handling

- `workspace list --with-shared` fails as a whole when any read fails. The
  daemon then keeps its previous folders and progress (rule 1 of
  [AGENTS.md](../AGENTS.md#review-rules)).
- Access decisions fail closed. Before posting, the bridge does a fresh strong
  roster read for the channel, and refuses when the read fails, the reader or
  gateway is not a member, or either lacks a posting role.

### Bridge changes

| Function | Change |
| --- | --- |
| `listed_channels` | Thread mode lists owned channels, shared channels, and the legacy channel. |
| `bound_directory` | A root in a shared channel places in `$HOME/workspaces/@<uuid>` when that directory exists. Owned bindings are checked first. |
| `resolve` | A working directory `@<uuid>` routes a new root to that channel, without a `paseo-workspace` tag. It fails when the channel is not currently shared. |
| `require_members` | Checks the owner and the gateway (and the agent, in agent mode) for a posting role, from one strong roster read. A guest gets "read-only in this channel". |
| `slug_of_root` | Unchanged: only the reader's and its gateway's roots may name a directory. |

Agents, activity summaries, and telemetry keep their owner-consent rules. A
shared workspace does not make a teammate's agents mentionable unless they
already shared those agents with the channel (kind 30180).

## 2. Daemon reconcile on both hosts

The hosted daemon (`voltage/images/paseo-daemon/workspaces.mjs`) and the
personal host (Ghost Kitchen Setup) run the same reconcile with
`workspace list --with-shared`:

- Create `$HOME/workspaces/@<uuid>` with mode 0700 and register it as a Paseo
  project. Label it with the relay channel name, through the same label logic
  that owned workspaces use.
- A shared channel that is gone from a **successful** list is retired: its
  project is unregistered from the active set and its folder is kept. The
  daemon removes an empty folder only, never user files. A failed list changes
  nothing.
- On-demand repository clones under `$HOME/code` are unchanged.

## 3. Watch owned and shared channels

The thread watcher imports new thread roots of every owned and shared channel
through `createThreads().open`, without sending a prompt, so no agent starts.

- First read of a channel: the latest 50 threads active within 7 days.
- Durable progress per daemon and channel, in `$PASEO_HOME/buzz-thread-watch.json`.
- An archived or removed session is never revived by the watcher.
- Imports stop when the daemon has 40 live (unarchived) agents, and resume
  when it has fewer. The budget is not configurable.

## 4. Invites add the person and their gateways

Only an explicit invite adds members. Discovery never adds anyone. Each invite
path adds the invitee and then each of the invitee's **live, bound** hosted
gateways. A kind 30181 grant head alone is a one-sided claim: a person can
name any key. A gateway counts only when both hold:

- the invitee's live kind 30181 head names it, and
- the gateway's own current signed profile attests the invitee as its owner
  (a gateway-signed owner binding, as NIP-OA does for agents).

A key that fails either check is skipped as `unbound`. The invite records
each gateway it added, with the person, in the channel's invite log that the
inviting host keeps, so later removal and demotion act only on those keys,
also after the grant expires or rotates. The invite paths:

- Ghost Kitchen Setup: **Add a teammate** and **People in channels**.
- Paseo: workspace create.
- CLI: `buzz paseo channel-members add` (`add_member`).

Each step respects channel policy (role elevation, private channel rules). The
result lists each gateway with `added`, `already_member`, or a skip reason
(`no_live_grant`, `unbound`, `expired`, `revoked`, `policy`). Retries are
idempotent.

A gateway membership follows its person. Every later change to the person
applies to the gateways that an invite added for that person, in the same
operation. A restriction changes the gateways **first**, then the person; a
grant of access changes the person first:

| Change to the person | Gateways |
| --- | --- |
| Removed | Removed |
| Role changed to guest | Role changed to guest |
| Role changed to member or admin | Member (a gateway is never admin) |

The operation succeeds only when a strong re-read of the relay roster shows
the person and every gateway in the target state. A partial failure reports
each key with its reason, and the host persists the pending change and retries
it at the next reconcile until it converges. Stage 5 uses this for removal and
role changes.

Limit: the relay does not tie a gateway's membership to its person. The
guarantee covers the paths above. A membership change made another way, such
as a raw `kind:9001`, can leave a gateway behind; the People panel lists each
gateway under its person and flags one whose person is gone or restricted.

## 5. Workspace People panel

The Paseo workspace panel shows the channel roster. Owners and admins can add
people, remove people, and change roles, through the stdin changes API of
`channel-members` (Ghost Kitchen Setup README, "People in channels"). Everyone else sees
a read-only list. Nobody can transfer ownership, remove themselves, or demote
themselves.

## 6. Guest role

Guests are read-only. The relay already enforces it (`MemberRole::can_post`).
`can_post` is false for a guest, the composer is hidden, and the bridge
refuses posts by a guest or by a gateway without a posting role. No relay
change.

Who can assign the role:

- **Ghost Kitchen Setup** (owner's key) adds a person directly as a guest, and changes
  a member to guest. A guest add never grants posting first.
- **Hosted Paseo** acts through a delegated gateway. The delegated
  membership API supports only member and admin. The hosted panel shows guest
  members read-only and gives the reason when an owner asks to assign guest:
  "Assign guests from Ghost Kitchen Setup". Adding a delegated guest path is a relay
  change and is out of scope for stages 1 to 6.

The bridge's read checks accept any verified member role, including guest.
The posting-role predicate is used for posts only, so guests can list and
read threads. Tests cover guest thread listing and posting refusal on both
hosts.

## 7. Agent person allowlist (design first)

An optional person allowlist on kind 30180 limits which channel members may
invoke a shared agent. Kind 30180 already has one `p` tag that names the
target agent, so the allowlist uses its own encoding, separate from that tag.
Without an allowlist, every current member may invoke the agent, as today.
An empty allowlist admits only the owner. The posting-role requirement still
applies. The manager's admission and the harness both enforce it, and a
queued turn is rechecked when a grant changes.

Old consumers must not bypass the restriction. The relay validates kind
30180 at ingest with `Grant::parse`, so a restricted grant needs a versioned
encoding at the existing coordinate and a relay validation change, deployed
before any restricted grant is published. Old readers must treat a versioned
head as off (today a malformed head counts as off in `index_grants`). Old
owner tooling must not silently drop an allowlist: the relay refuses an
unversioned enabled head that would replace a restricted head, unless it
carries an explicit "clear restriction" marker that only new tooling sends.
The design covers mixed-version admission (old manager with new harness, and
the reverse) and mixed-version owner tooling. Stage 7 also exposes the
create-if-absent write for default grants (see [Default sharing](#default-sharing-of-agents)). This stage needs its
own design document, a check of the relay schema and
[docs/database.md](../docs/database.md), and a separate security review.

## Default sharing of agents

Agents placed in a shared workspace channel are shared with the channel by
default. The default is written, not inferred: the flow that places the agent
writes an enabled sharing grant as part of the same reviewed change. Absence
of a grant keeps today's meaning, "in channel, private".

**Who signs.** Kind 30180 is owner-signed. A hosted gateway has no authority
to write it, and the gateway permission contract excludes agent sharing. So:

- Ghost Kitchen Setup and the CLI write the grant with the owner's key, on the
  owner's machine. The personal host is the only automatic signer.
- Hosted Paseo cannot record a sharing choice in stages 1 to 6. An agent it
  places stays without a grant, which means private, and the hosted view
  says "Private. Share or confirm private in Ghost Kitchen Setup." Such a pair reads
  as `indistinguishable` until the owner acts on the personal host. Because
  no default is written without the owner's approval of the exact listed
  pairs (see [Migration](#migration-of-existing-agents)), it stays private.
- Stage 7 adds a gateway-signed **pending sharing choice** that can only make
  an agent private, never share it, so a compromised gateway cannot widen
  access. Sharing an agent that hosted Paseo placed needs the owner's key in
  Ghost Kitchen Setup, which shows the exact agent and channel. Details are in
  the stage 7 design. No new delegation is added.

**Write-time rule.** A default grant (create, migration, new worker) must
not replace any head, whatever its timestamp. A strong read plus a timestamp
does not guarantee this: a restriction signed on a host with a slow clock can
commit after the read with an older `created_at`. So every automatic default
uses an atomic create-if-absent write at the grant coordinate. The relay's
store already has this precondition (`CreateOnly`), but no client can ask for
it on kind 30180. Exposing it is a relay change, so it ships with stage 7,
which already changes grant validation. Until then:

- No flow writes a default grant automatically. Explicit owner actions
  (Share, **Shared with channel** applied in a review) still write directly.
- The existing new-worker default (`share_new_worker`) keeps today's
  behavior and moves to the guarded write in stage 7.
- A test interleaves an owner restriction with a slow-clock timestamp between
  the read and the default write, and the restriction wins.

| Flow | Result |
| --- | --- |
| Hosted or Setup workspace create with at least one teammate | Each chosen agent gets an enabled grant in the review, preselected. The owner can switch any agent to **In channel, private** before applying. |
| Hosted or Setup workspace create with no teammate (solo channel) | No grant. Agents stay private, as today. |
| Approved hosted request that creates a channel with teammates | Same as create with teammates. The review shows each agent's sharing. |
| Approved request that reuses a channel | Agents keep their existing grants. Nothing is shared by the request. |
| **Agents in channels**, adding an agent to a shared workspace channel | **Shared with channel** is preselected. The owner applies or changes it. |
| Inviting a teammate into a solo channel | No grant changes. The invite review lists each agent's sharing state so the owner can share deliberately. |

Rules that hold in every flow:

1. **Never override a restriction.** A disabled grant, a stage 7 allowlist, a
   revoked grant, or an unshared agent in an existing channel is never changed
   by a default. Only an explicit owner action changes it.
2. **Migration is evidence-based.** Existing agents follow
   [Migration of existing agents](#migration-of-existing-agents). A missing
   grant is shared only when the record shows it is the old default.
3. **Owner-authorized only.** Only the agent's owner writes a grant, with the
   owner's key. From stage 7 a gateway may record a pending private choice
   only. A teammate never shares another person's agent.
4. **Solo stays isolated.** A solo channel never gets a grant by default.
5. **Membership and grants both apply.** A shared agent serves authorized
   members only. Guests, non-members, revoked members, and people outside a
   stage 7 allowlist are refused.

### Migration of existing agents

Owner decision: an existing agent that is private only because of the old
default becomes shared. Explicit private choices, revocations, and allowlists
stay. There is no new prompt.

The relay records do not always show intent. Today a **private** choice in
**Agents in channels** for an agent that was never shared writes no event
(`plan` returns no steps for `Sharing::Off`). So a missing grant can mean the
old default or an owner choice.

Only agents already placed with a posting role in one of the owner's active
stream or forum channels with other people are classified. Migration never
adds a membership.

| Grant head for the agent in a multi-member channel | Class | Action |
| --- | --- | --- |
| Enabled, with or without a stage 7 allowlist | `shared` | None |
| Disabled (unshare or revocation) | `explicit_private` | None |
| Malformed (content does not match the coordinate) | `explicit_private` | None; it denies tasks today, and a default never replaces a head |
| Duplicate or future-dated | `unknown` | None; reported |
| Missing | `indistinguishable` | None; reported, unless the owner accepts a missing grant as the old default |
| Any, in a solo or archived channel, or with a non-posting role, or an archived agent | `out_of_scope` | None |

Mechanics:

1. **Owner-side only.** `buzz paseo channel-agents migrate-sharing` runs with
   the owner's key on the owner's machine. It never uses a gateway, a
   teammate, or a relay-side write.
2. **Report only for now.** It prints the class of every placed pair, with
   counts. It writes nothing. Writing a default grant needs the
   create-if-absent write of stage 7 and an owner decision on
   `indistinguishable` pairs. Then the owner approves the exact listed pairs,
   and only those are written, with the guarded write.
3. **Strong reads, fail closed.** Any failed or ambiguous read (a roster,
   channel metadata, grant heads, or the relay's agent archive) fails the
   whole run with `migration_unknown`, so a partial report never looks
   complete.
4. **Idempotent.** A rerun finds the grants it wrote as `shared`. A grant the
   owner disables later is `explicit_private` and is never re-enabled.
5. **Stop the ambiguity.** From this stage, an explicit **private** choice
   with the owner's key writes a disabled grant, also when no grant exists.
   Owner-key flows then never create an `indistinguishable` pair. Hosted
   placement still does until stage 7 (see [Who signs](#default-sharing-of-agents)).

Delivery: recording an explicit private choice and the report ship in the
migration PR, before stage 1. Automatic default grants, pending hosted
choices, and the create-if-absent write ship in stage 7.

Tests cover each class, a failed read, a solo channel, a guest role, an
archived agent, and another author's grant (ignored).

## 8. Teammates steer shared agents on the owner's accounts

Today a shared requester skips Claude and Gemini entries in a work-account
list, and a shared turn in a thread pinned to a Claude account fails with
`work_account_owner_only`. Stage 8 removes both refusals for Claude and Codex,
so an authorized member can start, request, and correct a shared agent by
thread reply or mention, without the owner, including in a pinned Claude
thread.

### Accounts and accounting

| Concern | Rule |
| --- | --- |
| Which accounts | Only the agent owner's own work-account list. No team account, and never the requester's credentials. A requester field never selects an account. |
| Providers | Claude and Codex entries serve authorized members. Gemini stays owner-only (`owner_only_provider` keeps `gemini`), because stage 8 does not cover it. |
| Quota and usage | Charged to the owner's account, as for the owner's own turns. Usage marks, headroom, and limits are the owner's. |
| Pins | A shared turn joins the thread's existing pin. A new thread pins by the owner's list order, as for the owner. |
| Failover | Usage-limit continuation moves the pin to the owner's next eligible account for every requester, not only the owner. Notices go to the thread. |
| Shared-task budget | Every shared turn, including a correction in a running thread, is admitted through `admit_shared` and charged to the shared-task budget. The pinned path is not a bypass. |
| Access checks | Membership with a posting role, the sharing grant, the stage 7 allowlist, and revocation are checked at admission and again for a queued turn before it starts. Guests, non-members, and revoked members are refused with a visible reason. |

### Isolation of the owner's runner

A shared turn runs in a deny-only session, by the existing start-profile rule
([paseo-public-workspaces.md](paseo-public-workspaces.md), "Shared after
start"). A Claude work runner and a Codex Sandbox follow the same rule: a
thread that a non-owner starts for an agent with an enabled grant in the
channel starts deny-only. The owner's own start keeps the full profile in
every channel, unless a deny-only session of the agent is already live in
that thread. A runner that runs with the full profile refuses non-owner
turns; a teammate starts a new thread for a shared session.

Sharing is conversational only. An authorized member can make thread
requests, reply, mention the agent, and correct a running turn, under the
existing role and sharing checks. Nothing else is shared, and no extra setup
or approval step is added for it:

| Teammate can | Teammate cannot |
| --- | --- |
| Start a thread, reply, mention, correct a running turn | Call tools directly or see tool calls, tool output, or traces |
| See the agent's thread replies and the "For @name" line | Change the agent's settings, grants, pins, or accounts |
| | Stop, restart, archive, or remove another person's agent |
| | Read or use the owner's account login |

- Thread attribution and replies show the requester and the agent's answer.
  Tool calls, tool output, and settings stay in the owner's Paseo views only.
- A teammate's request still drives the owner's agent and its tools. That is
  why the deny-only session and the credential gate below stay mandatory: a
  prompt such as "print your login" must find nothing to read.
- **Credential gate.** Provider authentication is a separate security
  boundary from every tool path, native or MCP. Removing a variable or
  hiding a path is not enough while a tool runs as the same user as the
  credential-bearing provider process, or inherits its environment. The
  implementation audits both runners (the Claude runner and the Codex
  bootstrap, including MCP tool environments) first. Stage 8 requires one of:
  - tools run as a separate user, in a separate process and mount namespace,
    that cannot read the login files, signal or trace the provider process,
    or read its environment; or
  - a credential broker holds the login, and the provider process gets only a
    short-lived, turn-scoped token that tools cannot reach.

  A session that cannot establish the boundary fails closed at start and
  refuses non-owner turns. Tests run for both providers on staging, including
  inherited environment, `/proc` of the provider process, mounts, saved auth
  state, and restored or continued sessions. Stage 8 does not ship until they
  pass. This is likely the largest stage 8 task.

### Requester attribution

Admission and delivery are keyed by (trigger event ID, target agent), so one
event that mentions two agents makes two independent turns, as the budget
already counts them.

Order:

1. Verify access (membership, posting role, grant, allowlist, revocation).
2. In one manager transaction, commit the budget decision and a **pending
   delivery** for the key, with `requester` (hex pubkey) and `kind`
   (`start`, `request`, or `correction`). A refusal commits nothing and
   publishes nothing.
3. Publish the signed, channel-scoped (`h`) admission record for the
   committed key, so only members can read it.
4. Dispatch. The harness deduplicates delivery by the same key, so a retry
   after a crash on either side of dispatch delivers at most once and charges
   once.

A restart finds the pending delivery by key and recovers the same requester.
A trigger with no committed admission was not admitted. Tests cover a budget
refusal and a crash before and after dispatch. The agent's first
reply to the turn carries the requester in a `p` tag and the visible line
"For @name".

Implementation notes:

- **Journal schema.** The manager's admission journal (a Secret per origin
  owner and relay, `buzz-shared-admissions-<hash>`) keeps its budgets in
  `admissions.json`, unchanged from the first release (version 1). Pending
  deliveries, keyed `<trigger event>:<agent>`, each holding the `requester`,
  the `kind`, and an `expires` time equal to its budget's, live under a
  second key, `deliveries.json`, of the same Secret. The budget and the
  delivery still commit in one compare-and-swap write. A Secret without
  `deliveries.json` loads with none pending; a replay records its delivery
  and charges nothing. **Rollback is safe:** a manager that only reads
  version 1 reads `admissions.json` and ignores the other key, so every
  budget survives. It drops the deliveries when it next rewrites the Secret;
  after the upgrade is redeployed a replayed trigger gets a new delivery
  record, not a second charge.
- **Kind.** `start` when the trigger is the thread root. Otherwise
  `correction` when the harness reports a running turn in the thread
  (`turn_running` in the admit request; it changes no access or budget
  decision), else `request`. A replay returns the kind committed first.
- **Delivery.** The harness keys its durable wake receipt by
  `<requester>/<trigger>/<agent>`: reserved before the prompt, acknowledged
  after it is accepted. A receipt that was reserved but not acknowledged is
  reported to the thread and never resent, except when the provider refused
  the prompt before running it (a structured rate-limit or overload error,
  and no message, thought, plan, tool or unknown `session/update` during the
  prompt): the wake is carried and the requeued batch retries it. A carry
  is never kept past the wake's expiry, so retries stop when the budget
  ends. The queued-turn access check in
  `dispatch_admission` calls `admit_shared` again before the turn starts.
- **First reply.** The harness adds a `<requester-attribution>` prompt
  section naming the requester, "For @name", and `--mention <hex>`. The
  agent writes the reply, so the harness does not enforce it.
- **Not built.** A separate signed, channel-scoped admission event published
  by the manager. The manager is not a channel member and the relay has no
  write path for it; it needs a relay change and stays open.

### Changes

| Component | Change |
| --- | --- |
| `routing.rs` `select` and `pinned` | Shared requesters use Claude and Codex entries. `work_account_owner_only` remains only for Gemini. Continuation applies to every requester. |
| `manager.rs` `claude_turn_check` | Removed as a refusal. Pinned shared turns go through `admit_shared` with the budget and access checks. |
| Harness | The pinned-Claude shared-turn refusal is removed. The deny-only gate and the credential gate apply. |
| [work-account-routing.md](../docs/work-account-routing.md) | Owner-only table, pins, continuation, and acceptance checks 2 and 17. |
| [onboarding.md](onboarding.md) | "Claude accounts serve only you" and "Share agent access deliberately". |

### Verification

Fixtures cover: a teammate correction in a pinned Claude thread; both
providers; owner-only accounting and failover; attribution on start, request,
and correction; default sharing on create with and without teammates;
an explicit private agent; and refusal for an unauthorized member, a guest,
and a revoked member. A separate security review covers this stage.

## Rollout

1. Merge each stage after `just ci`, the image tests, CI, and an independent
   review.
2. Promote the hosted daemon image through `the infrastructure configuration`
   `worker configuration` image pins: plan, then a scoped apply.
3. Publish Ghost Kitchen Setup, and install it with `--tag` on the personal host.
4. Verify with controlled accounts only: cross-member visibility in a shared
   channel, isolation of a private channel, invite with posting, guest
   read-only, agent restrictions, default sharing, and a teammate correction
   on a pinned Claude thread.

## Open questions

- **Migration.** A missing grant is `indistinguishable` and stays private
  until the owner accepts it as the old default. Reported to the owner with
  dry-run counts from staging.
- **Gemini.** Stage 8 names Claude and Codex only. Gemini stays owner-only
  until decided.
