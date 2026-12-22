# Recovery and worker delegation

This guide covers two questions that come up in hosted Sandbox threads:

1. [A thread's session ended. What brings it back?](#recovering-an-ended-thread)
2. [A coder wants help from other workers. What happens?](#delegating-to-workers-from-a-coder)

It is a map to the specs, not a replacement. The protocol is in
[remote-agents.md](remote-agents.md), mention launch in
[server-mention-launch.md](server-mention-launch.md), accounts in
[work-account-routing.md](work-account-routing.md), and swarms in
[swarm-routing.md](swarm-routing.md). Every rule below was checked against the
source and tests linked beside it, at the revision this page was written for.

## Recovering an ended thread

A session that ends (stopped, completed, replaced or lost) leaves a tombstone
Sandbox with an `ended-at` time and, usually, a checkpoint. The reaper never
starts a session. Only an explicit recovery deploy does, and three different
paths can send one.

| Path | Sent by | Mode | Source |
| --- | --- | --- | --- |
| Client action (desktop or Paseo **Start**, recover) | The owner's client | `checkpoint` or `fresh`, the client chooses | [remote-agents.md](remote-agents.md#sandbox-lifecycle) |
| Mention in the thread | The manager, for the owner or a live delegated gateway | `checkpoint` only | [`Start::recovery`](../crates/buzz-sandbox-reaper/src/mobile_launch.rs) |
| Usage-limit continuation | The manager, after a runner stops on an account limit | `checkpoint`, then `fresh` if there is no checkpoint | [`continuation.rs`](../crates/buzz-sandbox-reaper/src/continuation.rs) |

### Mention recovery

```mermaid
flowchart TD
    M["Mention in a thread whose session ended"] --> D["Ordinary deploy"]
    D -->|session live| R["Reuse it"]
    D -->|"refused: session_ended<br/>or recovery_interrupted"| W{"Signer"}
    W -->|"Owner, or gateway with a live<br/>delegation (checked now)"| E{"tombstone ended_at <<br/>mention created_at - 60s ?"}
    W -->|"Shared requester, or<br/>scheduled workflow prompt"| N1["Reply: session ended.<br/>Nothing recovers"]
    E -->|"no (later, equal, or no ended_at)"| N2["session_ended reply.<br/>Nothing recovers"]
    E -->|yes| C{"Verified checkpoint?"}
    C -->|no| N3["no_checkpoint reply:<br/>cannot be restored"]
    C -->|yes| OK["Restore checkpoint, start session.<br/>It answers the mention"]
```

The worker asks the provider for `{"mode":"checkpoint","ended_before":
<created_at - 60>}` ([`Start::recovery`](../crates/buzz-sandbox-reaper/src/mobile_launch.rs)).
The provider recovers only when the tombstone's `ended-at` is **strictly
earlier** than `ended_before`
([`sandbox.rs`](../crates/buzz-backend-kubernetes/src/sandbox.rs), the
`ended_before` check). In other words:

```text
recovers  <=>  ended_at < mention.created_at - 60s
```

- `ended_at` has one-second resolution (RFC 3339 truncated to seconds).
- **Equality is refused.** With a mention at `T`, a session that ended at
  `T-60` is not recovered. One that ended at `T-61` is.
- A tombstone with no readable `ended-at` is refused, because it cannot be
  proven older.
- The 60 seconds is the clock allowance. Admission accepts a `created_at` at
  most 60 seconds ahead of the manager's clock, so the bound can never be later
  than the mention's first admission. A retry therefore never undoes a stop that
  came later.

What the tests pin down
([`mentions/tests/ended.rs`](../crates/buzz-sandbox-reaper/src/mentions/tests/ended.rs)):

| Case | Outcome |
| --- | --- |
| Owner mention, session ended an hour ago, checkpoint saved | Recovered, no notice |
| Live delegated gateway mention | Recovered, no notice |
| Gateway whose delegation is revoked | Notice: not currently delegated |
| Scheduled workflow prompt from the gateway | Notice: session ended. Not recovered |
| Session still `ending` (saving its checkpoint) | Notice: still saving. Not recovered |
| Mention 30s after the end | `session_ended`. A later mention recovers |
| Retry after the recovered session was stopped again | `session_ended`. The stop stands |
| Interrupted recovery (tombstone deleted, no replacement) | Retry finishes it from the journal |
| Client recovery wins the race | Mention reuses the client's replacement |
| No checkpoint | One durable notice, published once, tombstone untouched |

Shared-task mentions (a requester admitted by a sharing grant) and scheduled
prompts get the ordinary `session_ended` reply and never recover a session
([`worker.rs`](../crates/buzz-sandbox-reaper/src/mentions/worker.rs) notice texts).

**Example.** The owner stops a thread's session at 10:00:00 and the checkpoint
is saved.

| Mention `created_at` | Result |
| --- | --- |
| 10:00:20 | Refused (`session_ended`): inside the 60s allowance |
| 10:01:00 | Refused: `ended_at` equals `created_at - 60s`, not earlier |
| 10:01:01 | Recovers from the checkpoint and answers |

**How to retry.** Wait at least a minute after the end, then have the owner (or
the owner's delegated gateway) mention the agent in the same thread again. A
`session_ending` notice means the checkpoint is still saving: wait, then
mention again. After `no_checkpoint`, the thread cannot be restored by a
mention. Start a new thread, or use a client's explicit fresh recovery.
`recovery_mode_conflict` after its retries means a client recovery is running:
mention again once it finishes. The manager makes three attempts per mention
and then posts one notice, so a later mention is a new request, not a
guarantee. Nothing in this path promises every later mention succeeds. An
exhausted retry, an unregistered agent, a lost delegation or a missing grant
each ends in a notice instead.

### Explicit client fresh versus checkpoint

A client sends `provider_config.sandbox.recovery` itself. See
[remote-agents.md](remote-agents.md#sandbox-lifecycle) for the full table.

| Request | Behavior |
| --- | --- |
| `{"mode":"checkpoint"}` | Restores the tombstone's checkpoint. `no_checkpoint` if none. `no_ended_session` if the thread has no Sandbox |
| `{"mode":"fresh"}` | Empty workspace. Also accepted when the thread has no Sandbox |
| Either, with `ended_before` | Also requires `ended_at < ended_before`. Mentions and continuations set it. A client may omit it |

A mention never asks for `fresh`. If a client's fresh recovery is interrupted,
a mention finishes it **as a checkpoint recovery**, because the journal records
the tombstone, not the requested mode. To discard the workspace, end that
session and recover it fresh again.

### Usage-limit continuation

A hosted runner that stops on `usage_limit` or `out_of_credits` is continued by
the manager without any mention
([`continuation.rs`](../crates/buzz-sandbox-reaper/src/continuation.rs),
[work-account-routing.md](work-account-routing.md#usage-limit-during-a-thread)).

```mermaid
sequenceDiagram
    participant P as Stopped runner Pod
    participant M as Manager (scan every 15s)
    participant A as Account list
    participant T as Thread
    P->>M: Stop record: usage_limit / out_of_credits
    M->>A: Mark account exhausted, claim the Pod (once per stop)
    M->>A: Resolve again: next eligible account
    alt an account is eligible
        M->>T: One notice, signed by the agent
        M->>P: Wait until this session's tombstone exists
        M->>T: Recover on the new account (checkpoint, else fresh)
    else none eligible
        M->>T: Notice with the earliest reset. Nothing launches
    end
```

How it differs from a mention recovery:

| | Mention recovery | Limit continuation |
| --- | --- | --- |
| Trigger | A signed mention | A stop record on the runner Pod |
| Signer check | Owner or live gateway | None. The manager acts for the owner's own pinned thread |
| Bound | `ended_at < created_at - 60s` | `ended_at < the stopped session's end + 1s`, so only that session |
| No checkpoint | Reply. Cannot restore | Falls back to `fresh` |
| Account | The thread's pinned account | The next eligible account, and the pin moves |
| Replay | From the mention | From the failed request, clamped to 24 hours back |

Eligibility:

- Only a Pod labelled with exactly one account (Claude, Gemini or Codex),
  stopped with `usage_limit` or `out_of_credits`. `account_on_hold` fails the
  thread and does not continue. A sign-in Pod never continues.
- A Claude stop is skipped when the manager has no Claude routing configured.
- A revoked, on-hold or not-enrolled entry in the list still stops the walk.
- The mark is per owner: it applies to every worker of the owner.

Races and limits:

- The claim is taken once per stopped Pod, so one stop continues at most once.
- If the owner's next mention (or a client) restarts the thread first, the
  continuation ends without a launch or a second notice.
- It waits up to 10 minutes (10s retries) for the stopped session's tombstone.
  Past that, it posts "could not continue" and the owner mentions again.
- A manager restart after the claim leaves the thread pinned to the new
  account and nothing launched. The owner's next mention continues it. If
  every account is exhausted, mention again after the reported reset.

## Delegating to workers from a coder

A managed coder can hand focused tasks to other Buzz personas through the
`buzz-swarm` MCP server. Tools and examples are in
[swarm-routing.md](swarm-routing.md#delegation-from-a-coder).

### Who can delegate

[`swarm::coder::enable`](../crates/buzz-sandbox-reaper/src/swarm/coder.rs) adds
the delegation key to a launch only when all of these hold:

- the launch is a thread (it has a `thread_root`) and is **not** itself a swarm
  worker;
- it is a direct Order Up job (`/v1/jobs/start`, which sets
  `BUZZ_JOB_EVENT_SCOPE`, see [`direct_jobs.rs`](../crates/buzz-sandbox-reaper/src/direct_jobs.rs)),
  a controller-bound job, or an owner-started, account-routed thread
  (`owner_routed`: `owner_started && delivery.is_some()` for launches, and
  `delivery.is_some()` for an agent deploy, in
  [`manager.rs`](../crates/buzz-sandbox-reaper/src/manager.rs)). `coder::enable`
  has no separate controller check: a controller-bound job qualifies through
  the `BUZZ_JOB_EVENT_SCOPE` env that job binding sets;
- it is not a private worker and not a deny-only session.

DMs and worker Pods never get the tool. A worker launch goes through
`configure_worker`, which forces `tool_isolation=true`, `enable_subagents=false`
and refuses a launch that carries a deny-only marker or another job's
`BUZZ_JOB_EVENT_SCOPE`.

### Why `enable_subagents=false` does not block this

There are two unrelated mechanisms.

| | `enable_subagents` (headless claims) | `buzz-swarm` delegation |
| --- | --- | --- |
| What it creates | SandboxClaim workers with no Buzz identity ([remote-agents.md](remote-agents.md#sub-agents)) | Separate threads for registered personas |
| How the parent authorizes | A projected ServiceAccount token that can create claims | An ephemeral key in the parent Pod's immutable launch Secret |
| Result path | The orchestrator reports it | A signed reply in the worker thread |
| Jobs and routed accounts | **Always off.** Enforced after route binding ([`enforce_job_pod_options`](../crates/buzz-sandbox-reaper/src/direct_jobs.rs)). Provider config also refuses it with a Claude, Gemini or Codex account ([`config.rs`](../crates/buzz-backend-kubernetes/src/config.rs)) | Available |

The ServiceAccount token that `enable_subagents` mounts would let tools create
claims that do not run on the routed account, and job isolation forbids it.
Delegation needs no such token. The parent calls the manager over the session
control channel with a request signed twice: by the persona and by the Pod's
own key.

### Flow and return path

```mermaid
sequenceDiagram
    participant J as Order Up / owner
    participant P as Parent thread (coder)
    participant M as Manager
    participant W as Worker thread (same channel)
    J->>P: Task in thread
    P->>M: buzz-swarm spawn (persona + Pod key signatures)
    M->>M: Check live Pod, owner, agent, relay, channel, thread
    M->>W: Launch with its own account, isolated tools
    W-->>P: reply tool: signed answer in the worker thread
    P->>M: status / message / cancel
    P->>P: Fetch branches, integrate, run checks
    P-->>J: One result and report
```

The manager's checks
([`handle`](../crates/buzz-sandbox-reaper/src/swarm/coder.rs)) require the
parent Sandbox to be active, bound to this agent, channel and thread, not a
swarm itself, with an immutable Secret whose key and manager match. A Pod can
act only on swarms it created, and a request for another channel, thread or
relay is denied (`delegation_denied`).

Worker limits (see [swarm-routing.md](swarm-routing.md#security-and-limits)):
`buzz-swarm spawn` and `buzz-swarm add` each accept 1 to 8 tasks (8,192 B per brief, 24,000 B total),
and `spawn` requests a default concurrency of 6. Each task may specify `role`
(`builder`, `verifier`, or `research`) and up to 32 repository-relative `owned_paths`;
active builders in the same swarm cannot claim overlapping paths (rejected with
`swarm_overlapping_paths`), while read-only verifiers and research workers may
overlap builder paths. At the protocol
layer (`Op::Swarm`), the hard cap is 16 workers per batch (not tunable), and
the built-in defaults are 32 workers per swarm and a `max_concurrency` of 12,
which a manager's `swarm_limits` can tune. Private workers and cross-owner
shared agents are refused. The worker shell holds no persona signing key
(the agent container seals it inside `buzz-swarm` MCP, and the worker has
only `reply`).

### Parent responsibility

- **Checkout.** The worker does not inherit the job checkout, journal or ingest
  token. Give a revision, repository and branch in the brief. Briefs are posted
  in a channel thread, so keep secrets and private data out.
- **Integration.** Workers push their own branches. The parent fetches,
  merges or cherry-picks, runs the checks, and owns the final result.
- **Reporting.** Only the parent reports the Order Up result. A worker's
  `reply` is a thread message and not a job result.
- **Uncertain launch.** Run `status` before repeating a task, because workers
  queue while accounts are busy.

**Example.**

```json
{"title": "Parser checks", "tasks": [
  {"persona": "Tyr", "brief": "Review the parser at revision abc123 and report issues."},
  {"persona": "Brokkr", "brief": "On branch fix/retry at abc123, add a regression test for empty input and push it."}
]}
```

The parent then calls `status` with the returned `swarm_id`, merges
`fix/retry` after the worker replies, and posts one result.

### Deployment note

Deploy matching manager and agent images and start a fresh session. Existing
Pods keep the tools they were launched with.
