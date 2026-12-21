# Stage 7: agent person allowlist and guarded grant writes

Status: historical design record. Stage 7 has since been implemented: see
kind 30180 version 2 handling and its tests in
[`agent_grant_tests.rs`](../crates/buzz-relay/src/handlers/agent_grant_tests.rs),
[`agent_sharing_choice.rs`](../crates/buzz-relay/src/handlers/agent_sharing_choice.rs)
and [`grant_v2.rs`](../crates/buzz-cli/src/commands/grant_v2.rs). The code is
authoritative where it differs. Parent design:
[paseo-shared-workspaces.md](paseo-shared-workspaces.md), stage 7 and
[Default sharing of agents](paseo-shared-workspaces.md#default-sharing-of-agents).

Stage 7 is the first stage that changes the relay. It delivers four things:

1. An optional person allowlist on a sharing grant (kind 30180).
2. An atomic create-if-absent write for default grants.
3. Pending sharing choices that hosted Paseo records and the personal host
   signs.
4. Guest enforcement for posts signed by a person's gateway.

All three must fail closed on components that are older than this stage.

## Current schema (checked)

| Item | Where | Behavior today |
| --- | --- | --- |
| Grant content | `crates/buzz-sdk/src/sharing.rs` `Grant` | `{version, agent, channel, enabled}`, `#[serde(deny_unknown_fields)]`. `parse` rejects any `version != 1`. |
| Relay ingest | `crates/buzz-relay/src/handlers/agent_grant.rs` `validate` | Calls `Grant::parse`; a parse error rejects the write. Checks the agent's live owner. An enabled grant needs owner and agent membership and a non-DM channel. |
| Storage | generic parameterized-replaceable events | No grant table, so no migration is needed for the content change. `ParameterizedReplacePrecondition::CreateOnly` exists in `crates/buzz-db/src/store/replaceable.rs` but no client path selects it for kind 30180. |
| Admission | `crates/buzz-sdk/src/sharing/policy.rs:480` | A parse error denies the task: fails closed. |
| Deny-only classification, harness | `crates/buzz-acp/src/deny_only.rs:365` | `filter_map(Grant::parse(..).ok())`: an unparseable head is **dropped**, so the agent is classed as not shared and may start with the full profile. This fails **open** for a new version. |
| Deny-only classification, manager | `crates/buzz-sandbox-reaper/src/deny_only.rs:151` | `shared_in` returns an error on a parse failure, and `start_profile` turns an error into deny-only. Fails closed. |
| CLI | `channel_agents.rs` `index_grants` | A malformed head is `Sharing::Off`. |

`docs/database.md` needs no migration entry, because no table changes.

## 1. Grant version 2 with an allowlist

```json
{ "version": 2, "agent": "<hex>", "channel": "<uuid>", "enabled": true,
  "people": ["<hex>", "..."] }
```

- `people` absent: every current member with a posting role may invoke the
  agent, as with version 1.
- `people` present: only the owner and the listed keys, each still a current
  member with a posting role. An empty list admits only the owner.
- At most 64 keys, sorted and unique, each a canonical lowercase hex key.
  The owner and the agent are not listed. The relay rejects anything else.
- A version 2 head with `enabled: false` is a revocation, as today.

Version 1 stays valid. New tooling writes version 2 only when `people` is
present, so unrestricted grants stay readable by old readers.

### Old readers

| Old component | Sees a version 2 head as | Result |
| --- | --- | --- |
| Relay before stage 7 | malformed | Rejects the write. Clients must not write version 2 before the relay supports it (see Rollout). |
| Admission (`policy.rs`) | malformed | Denies the task. Fails closed. |
| CLI `index_grants` | `Off` | Shows private. The owner's own tooling must be upgraded before it edits a restricted agent (rule below). |
| Harness deny-only reader (`buzz-acp`) | dropped | **Fails open.** Fixed first, in step 1 of the rollout. |
| Manager deny-only reader (`buzz-sandbox-reaper`) | error, then deny-only | Fails closed. |

### Old owner tooling must not drop an allowlist

An old CLI that reads a restricted head as off writes a version 1 enabled
grant when the owner selects Share. That would silently remove the
allowlist. The relay therefore refuses a version 1 **enabled** head that would
replace a version 2 head with `people`. A version 1 **disabled** head is still
accepted, because a revocation must always work. To clear an allowlist, new
tooling writes version 2 without `people`.

The check reads the current head inside the same transaction and coordinate
lock as the write (the advisory lock that `replace_parameterized_event` takes
per coordinate). A check before the transaction could race a concurrent write
and is not allowed.

Two-step loss through an old CLI (Unshare writes a version 1 disabled head,
then Share writes a version 1 enabled head over it) is possible, because the
disabled head no longer carries `people`, and a replaced head is not kept. The
relay therefore keeps a durable record: a new table
`agent_grant_restrictions (community_id, owner, coordinate, restricted_at)`.

- Storing a version 2 head with `people` inserts the row, in the same
  transaction and coordinate lock as the write.
- Storing a version 2 head **without** `people` (enabled or disabled) deletes
  the row: only new tooling can clear a restriction.
- A version 1 **enabled** head is refused while the row exists. A version 1
  **disabled** head is always accepted and leaves the row in place.

Owners must upgrade to clear a restriction. The migration follows
[docs/database.md](../docs/database.md): a new additive table, no backfill
(no restricted head exists before this stage).

## 2. Create-if-absent grant writes

A default grant (workspace create, migration, new worker, pending choice with
`against: none`) carries the tag `["precondition", "absent"]`. The relay maps
it to `CreateOnly` for kind 30180: the write is accepted only if no head
exists at the owner's coordinate. Otherwise it is refused with
`conflict: sharing already set`. The tag is part of the signed event, so it
cannot be stripped in transit.

An old relay ignores the unknown tag and writes unconditionally. During a
rolling deploy, one replica may be new and another old, so one replica's
NIP-11 is not proof. The relay advertises `grant-create-only` in NIP-11
`supported_extensions` only when an operator flag (`BUZZ_GRANT_CREATE_ONLY=1`)
is set, and the flag is set in a second deploy after every replica runs the
new code. Clients write a default grant only when the feature is advertised.
Without it, no default grant is written.

Explicit owner actions (Share, Unshare, private) keep the current
unconditional write.

## 3. Pending sharing choices

A new addressable kind, **30183 sharing choice** (30182 is NIP-SM shared memory), signed by the owner's live
gateway:

```json
{ "version": 1, "agent": "<hex>", "channel": "<uuid>", "owner": "<hex>",
  "choice": "private", "against": "<grant event id>" | "none" }
```

`choice` must be `"private"`.

Tags: `d` = `<agent>:<channel>`, `h` = channel, `p` = owner.

The relay accepts it only when the signer is a live gateway of `owner`
(kind 30181 head), `owner` is the agent's verified owner, and both are
channel members. Only members can read it (`h`-scoped).

A gateway has no sharing authority today, and a choice must never widen
access, so a pending choice can only **restrict**:

- `choice` is always `private`. The relay refuses `shared`.
- A `shared` choice is not supported, because an agent with no grant may be
  private by an earlier owner choice that wrote nothing, and the owner decided
  that ambiguous agents stay private. Sharing needs the owner's key (Ghost Kitchen Setup
  or the CLI), which shows the exact agent and channel.
- A choice never re-enables a disabled head and never changes or removes a
  `people` allowlist.

So a compromised gateway can at most make an agent private. Hosted Paseo
shows "Share in Ghost Kitchen Setup" for an agent it placed.

A choice expires 24 hours after its `created_at`. The personal host ignores an
expired choice, and one older than any deletion of the grant head, so an old
`against: none` choice cannot be replayed after an owner deletes a head.

The personal host, at its reconcile:

1. Reads choices for the owner's channels.
2. Verifies the signer, owner, and agent again.
3. If `against` is an event ID, it requires that ID to be the current head,
   then writes a disabled head with the owner's key. If `against` is `none`,
   it writes the disabled head with `["precondition", "absent"]`.
4. On a mismatch or a `conflict`, it drops the choice and reports it as stale.
5. A choice is consumed once the grant head no longer matches its
   `against`: after the write, the head is the new grant, so the same choice
   never applies again. A retry after a crash finds either the old head (and
   writes once) or the new head (and does nothing). No separate marker is
   needed.

A hosted choice therefore never overrides a head that changed after the owner
looked at it.

## 4. Admission and revocation

- The manager's admission (`admit_shared`) and the harness both enforce
  `people`. A requester outside the list is refused with a visible reason.
- A queued turn is checked again when it starts. A grant change (disable,
  allowlist change) refuses turns from people it no longer admits.
- Stage 8 teammate turns use the same checks.

## 5. Guest enforcement on the gateway path

The relay's posting rule (`may_post` in `crates/buzz-relay/src/handlers/ingest.rs`)
checks only the signer's own role. A post signed by a person's Paseo gateway is
judged by the gateway's role, not the person's. Stages 4 and 6 move invited
gateways with their person, so the common path holds. Two gaps remain:

- A gateway that joined outside the invite paths keeps its own role when its
  person becomes a guest.
- In an open channel with `join_role = member`, a non-member gateway may post
  even though its person is a guest member.

Stage 7 closes both at the relay: a post signed by a key that is a live
gateway of an owner (kind 30181 head plus the gateway's `buzz-gateway`
profile tag) also requires that owner's posting role in the channel. An owner
who is a guest, or who is not a member of a channel where they could not post,
makes the gateway's post fail with `restricted: read-only in this channel`.
The check runs in the same write path as `may_post`.

Tests (relay Postgres and e2e): guest owner plus member gateway is refused;
guest owner plus non-member gateway in an open member-join channel is refused;
member owner plus member gateway posts; a revoked gateway falls back to its own
role.

## Rollout order

Each step deploys fully before the next starts.

1. **Harness deny-only reader fails closed.** `buzz-acp` treats a head whose
   version it does not understand as enabled (deny-only), as
   `buzz-sandbox-reaper` already does. Admission keeps denying it. No relay
   change yet.
2. **Readers understand version 2.** SDK `Grant` parses version 1 and 2.
   Admission and the harness enforce `people`.
3. **Relay.** Accepts version 2, enforces the allowlist rules, the
   version-1-over-restricted rule (in the write transaction),
   `["precondition", "absent"]`, and kind 30183.
4. **Relay flag.** After every replica runs step 3, a second deploy sets
   `BUZZ_GRANT_CREATE_ONLY=1`, and the relay advertises `grant-create-only`,
   `grant-v2` and `sharing-choice`. `grant-v2` means every replica enforces
   the restriction table, so a version 1 head cannot replace an allowlist on
   an old replica.
5. **Writers.** CLI and Setup write version 2 allowlists only when the relay
   advertises `grant-v2`, guarded defaults only with `grant-create-only`, and
   the hosted UI writes pending choices only with `sharing-choice`.

## Tests

- SDK: parse v1 and v2; reject bad `people` (unsorted, duplicate, owner,
  agent, over 64, non-hex).
- Relay (Postgres tests): v2 accepted; v1 enabled over a restricted v2
  refused; v1 disabled accepted; `precondition absent` on an existing head
  refused and on a vacant one accepted, including two concurrent writers;
  kind 30183 from a non-gateway or a revoked gateway refused; a `shared`
  choice refused; the restriction table survives a v1 disabled head and
  blocks a following v1 enabled head, and a v2 head without `people` clears
  it; a v1 enabled head after a v1 disabled head
  over a restricted v2 head refused; the v1-over-v2 check under two
  concurrent writers.
- Admission and harness: listed member admitted; unlisted member, guest,
  non-member, and revoked member refused; queued turn refused after an
  allowlist change.
- Mixed versions: an old deny-only reader with a v2 head (after step 1:
  deny-only); an old admission with a v2 head (denied); an old CLI cannot
  replace a restriction.
- Interleaving: an owner unshare between a default writer's read and write
  wins, regardless of timestamps.

## Security review

This document and the stage 7 implementation each need a separate security
review before merge. The review must cover the old-reader table above.
