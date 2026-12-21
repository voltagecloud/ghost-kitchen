# Ghost Kitchen architecture overview

This page shows how the parts of Ghost Kitchen fit together and how work
moves between them. Read it first, then follow its links for the detailed
contracts. It describes `main`; where a guide and the code disagree, the
code is authoritative.

- Product direction: [VISION.md](../VISION.md)
- Relay internals: [ARCHITECTURE.md](../ARCHITECTURE.md)
- Provider and lifecycle contract (draft spec): [remote-agents.md](remote-agents.md)
- Operating the agent stack: [voltage/remote-agents.md](../voltage/remote-agents.md)

## Components

```mermaid
flowchart TB
    subgraph Developer["Developer devices"]
        app["Paseo client"]
        cli["ghost-kitchen CLI"]
    end

    subgraph Hosted["Hosted per developer"]
        daemon["Paseo daemon<br/>gateway key"]
        orderup["Order Up controller<br/>optional"]
    end

    prelay["Paseo relay<br/>encrypted frames"]
    relay["Ghost Kitchen relay<br/>signed events, membership"]

    subgraph Control["Sandbox control"]
        manager["Sandbox manager<br/>buzz-sandbox-reaper serve"]
        reaper["Reaper<br/>buzz-sandbox-reaper reconcile"]
    end

    sandbox["Thread Sandbox<br/>buzz-acp and model adapter"]
    store[("Checkpoint storage")]
    git["Git host"]

    app <--> prelay <--> daemon
    daemon -->|signed messages| relay
    cli -->|signed events| relay
    relay -->|mentions, control requests| manager
    orderup -.->|direct job start and stop| manager
    manager -->|start, reuse, recover| sandbox
    reaper -->|tombstone ended sessions| sandbox
    sandbox <-->|thread events, replies| relay
    sandbox -.->|job telemetry| orderup
    sandbox -->|checkpoint| store
    reaper -->|verify checkpoint| store
    sandbox -->|branch and draft PR| git
```

| Component | Responsibility | Code |
| --- | --- | --- |
| Ghost Kitchen relay | Stores signed events, enforces channel membership and the community boundary, and fans events out. It never starts a Sandbox. | [`crates/buzz-relay`](../crates/buzz-relay) |
| Paseo relay | Carries encrypted frames between a paired device and its daemon. It stores no channel events. | [paseo-relay.md](paseo-relay.md) |
| Paseo daemon | Posts and reads for its owner with a revocable [gateway key](agent-gateway-key.md). It holds no repository write credential. | [`crates/buzz-cli/src/commands/paseo`](../crates/buzz-cli/src/commands/paseo), [`acp_bridge`](../crates/buzz-cli/src/commands/acp_bridge), [paseo-daemon image](../voltage/images/paseo-daemon/README.md) |
| Sandbox manager | Verifies requests against its developer configuration, chooses routing and accounts, and starts, reuses, recovers, or stops thread Sandboxes. | [`serve.rs`](../crates/buzz-sandbox-reaper/src/serve.rs), [`manager.rs`](../crates/buzz-sandbox-reaper/src/manager.rs), [`mentions.rs`](../crates/buzz-sandbox-reaper/src/mentions.rs), [`direct_jobs.rs`](../crates/buzz-sandbox-reaper/src/direct_jobs.rs) |
| Kubernetes provider | Renders the Sandbox and Pod, binds one live session to a thread, and runs checkpoint recovery. The manager runs it in-process. | [`crates/buzz-backend-kubernetes`](../crates/buzz-backend-kubernetes) (`provider.rs`, `sandbox_start.rs`, `sandbox_recovery.rs`, `lifecycle.rs`) |
| Reaper | Classifies Sandboxes on each pass, writes tombstones for ended sessions, and verifies checkpoint evidence. It never starts a session. | [`reconcile.rs`](../crates/buzz-sandbox-reaper/src/reconcile.rs), [Sandbox lifecycle](remote-agents.md#sandbox-lifecycle) |
| Harness (`buzz-acp`) | Runs in the Sandbox. Subscribes to its thread, admits events, drives Claude Code, Codex, or `buzz-agent`, posts replies, and saves checkpoints. | [`crates/buzz-acp`](../crates/buzz-acp) (`lib.rs`, `relay.rs`, `checkpoint.rs`, `sharing.rs`, `job_events.rs`) |
| Order Up (optional) | Dispatches scoped jobs, records job telemetry, and runs verification and review. Its source lives outside this repository. | [order-up.md](order-up.md), [Order Up alongside Paseo](../voltage/images/paseo-daemon/order-up.md) |

## Three ways work reaches a Sandbox

Every Sandbox belongs to one owner, one agent, and one `(channel, thread
root)` pair. What differs is who asks for it and which checks apply.

| | Interactive (owner) | Shared thread | Order Up direct job |
| --- | --- | --- | --- |
| Trigger | Signed channel message that mentions the agent, from the owner or the owner's live gateway | Mention from another current channel member, or a handoff from another agent | `POST /v1/jobs/start` with a bearer token |
| Entry point | Manager mention listener ([server-mention-launch.md](server-mention-launch.md)), or an encrypted `deploy` control request (with `provider_config.sandbox.recovery` to recover) | Same listener and harness, plus manager admission | Manager direct-jobs listener ([order-up.md](order-up.md#direct-ghost-kitchen-and-order-up-job-flow)) |
| Authorization | Configured owner, registered agent, channel membership, owner's kind 30177 runtime listing | Owner's sharing grant for the channel; the manager admits each shared task and owns its budget ([shared-channel-agents.md](shared-channel-agents.md)) | Token file plus configured developer; optional NIP-OA `auth_tag` and owner checks |
| Isolation | Provider defaults (`tool_isolation` and `enable_subagents` are off by default) | The owner's Sandbox and tools; sharing does not create a per-requester Sandbox | `tool_isolation: true` and `enable_subagents: false` forced before and after routing |
| Ended-thread behavior | An eligible owner or live gateway mention restores the last checkpoint; otherwise one reply says why ([Ended threads](#ended-threads-and-recovery)) | Gets a reply; never recovers a session | A direct start is an ordinary deploy and never requests recovery |
| Results | Agent replies in the thread | Agent replies in the thread; handoffs return to the delegator | Thread replies, draft PR from `job-git.py`, job telemetry to Order Up |

Mention launch is off unless the manager runs with `--mention-launch`
(`BUZZ_SANDBOX_MENTION_LAUNCH`), and the direct job listener is off unless
`--jobs-listen` is set ([`serve.rs`](../crates/buzz-sandbox-reaper/src/serve.rs)).
A mention in a thread that already has a live direct-job Sandbox reuses it
rather than starting a second one (test
`mention_launch_recognizes_live_direct_job_sandbox_without_config_differs` in
[`direct_jobs.rs`](../crates/buzz-sandbox-reaper/src/direct_jobs.rs)).
Swarms add concurrent workers through the same manager; see
[swarm-routing.md](swarm-routing.md).

## A Paseo prompt, end to end

This traces an owner's prompt through worker pickup, result delivery,
auto-stop, and recovery.

```mermaid
sequenceDiagram
    autonumber
    actor Dev as Developer
    participant Paseo as Paseo client and daemon
    participant Relay as Ghost Kitchen relay
    participant Mgr as Sandbox manager
    participant SB as Thread Sandbox (buzz-acp)
    participant Store as Checkpoint storage

    Dev->>Paseo: Prompt in a thread
    Paseo->>Relay: Signed message that mentions the agent
    Relay->>Mgr: Deliver to the agent-authenticated listener
    Mgr->>Mgr: Verify owner, registration, listing, channel
    Mgr->>SB: Start, or reuse the thread's live session
    SB->>Relay: Subscribe to the thread from the replay floor
    Relay->>SB: The prompt
    SB->>SB: Admit the event and run a model turn
    SB->>Relay: Reply in the same thread
    Relay->>Paseo: Reply appears in the thread
    Note over SB,Store: Background checkpoints after completed turns
    SB->>Store: Final checkpoint on inactivity or stop
    Note over Mgr,SB: The reaper tombstones the ended session
    Dev->>Paseo: Later mention in the same thread
    Paseo->>Relay: Signed mention
    Relay->>Mgr: Deliver
    Mgr->>SB: Recover a new session from the last checkpoint
    SB->>Relay: The recovered session answers the mention
```

1. **Pickup.** The manager saves each trigger in a per-registration inbox
   Secret under a lease before it deploys, so a launch interrupted by a
   manager restart converges to one Sandbox. Limits and failure replies are in
   [server-mention-launch.md](server-mention-launch.md#durability-and-limits).
2. **Turns.** The harness subscribes to its thread starting at the replay
   floor that the manager passes as `BUZZ_ACP_REPLAY_FLOOR`
   ([`config.rs`](../crates/buzz-acp/src/config.rs)). Replies in the thread
   reuse the session; a new root message selects a new session.
3. **Auto-stop.** The provider's `inactivity_seconds` defaults to 7200 and
   feeds `BUZZ_ACP_EXIT_AFTER_INACTIVITY`. The provider rejects `0` in this
   version ([`config.rs`](../crates/buzz-backend-kubernetes/src/config.rs)).
4. **Checkpoint.** The harness saves the workspace after completed turns and
   once more after its adapters stop, then writes the checkpoint key to the
   Pod's termination message ([`checkpoint.rs`](../crates/buzz-acp/src/checkpoint.rs)).
5. **Recovery.** Only an explicit request starts a session for an ended
   thread. [Ended threads and recovery](#ended-threads-and-recovery) lists
   the requests and what each does when the checkpoint is missing or the
   mention is too close to the end.

## Ended threads and recovery

Three different paths can start a session for a thread whose session has
ended. They differ in who triggers them and what they do when no checkpoint
exists.

| Path | Trigger | Restores | No checkpoint |
| --- | --- | --- | --- |
| Mention recovery | A mention signed by the owner or a live owner-delegated gateway | The tombstone's checkpoint, only if the session ended before the mention (see the guard below) | One durable reply; no session starts |
| Client recovery | An encrypted `deploy` control request from the owner's client with `provider_config.sandbox.recovery` | `{"mode":"checkpoint"}`, or `{"mode":"fresh"}` for an empty workspace ([`remote-agents.md`](remote-agents.md#sandbox-lifecycle)) | `checkpoint` is refused with `no_checkpoint`; `fresh` is accepted |
| Account continuation | The manager finds a hosted work-account runner Pod (Claude, Codex, or Gemini) that stopped on `usage_limit` or `out_of_credits`; no user action | The stopped session's own tombstone, on the next eligible account | Falls back to a fresh workspace, rebuilt from the thread's relay events |

Shared-task mentions and scheduled workflow prompts never trigger mention or
client recovery; they get a reply.

### Mention recovery outcomes

```mermaid
flowchart TD
    m["Mention in a thread whose session ended"] --> who{"Signed by the owner<br/>or a live gateway?"}
    who -- no --> reply1["Reply only; no session"]
    who -- yes --> guard{"Session ended more than<br/>60 s before the mention?"}
    guard -- no --> refuse["session_ended: reply only<br/>next mention recovers"]
    guard -- yes --> cp{"Tombstone has<br/>a checkpoint?"}
    cp -- no --> reply2["One durable reply:<br/>ended without a saved checkpoint"]
    cp -- yes --> ok["Recover the checkpoint<br/>and answer the mention"]
```

- **60-second guard.** Recovery restores a tombstone only if it ended before
  the mention's `created_at` minus `MAX_CLOCK_LEAD_SECS` (60), the clock skew
  that admission allows. A mention newer than the end by less than that, or
  older than the end, is refused with `session_ended`, and the tombstone stays.
  A retry of an already-recovered mention reuses the recovered session, and a
  retry after the user stops that session is refused
  ([`mobile_launch.rs`](../crates/buzz-sandbox-reaper/src/mobile_launch.rs),
  test `a_mention_never_recovers_a_session_that_ended_after_it` in
  [`ended.rs`](../crates/buzz-sandbox-reaper/src/mentions/tests/ended.rs)).
- **Missing checkpoint.** The reply begins "This thread's agent session ended
  without a saved checkpoint". It is saved in the inbox outbox, so a lost
  relay acknowledgement still publishes it exactly once. Mention recovery
  never starts a fresh workspace (test
  `ended_thread_without_a_checkpoint_posts_one_durable_reply`).
- **Racing recovery.** If a desktop recovery wins first, the mention's retry
  reuses its replacement without a reply (test
  `a_mention_that_loses_to_a_desktop_recovery_reuses_its_replacement`).

### Account continuation is not a mention

When a hosted work-account runner (Claude, Codex, or Gemini) stops on its account's limit,
[`continuation.rs`](../crates/buzz-sandbox-reaper/src/continuation.rs) acts
without any mention. It marks the account exhausted for the owner's workers,
moves the thread's pin to the next eligible account, posts one notice, waits
for the stopped session's own tombstone, and recovers it. It tries
`checkpoint` first and falls back to `fresh` on `no_checkpoint`. The
recovery is bound to the stopped session: if another path restarted the
thread first, nothing launches and no second notice is posted. With no
eligible account the notice gives the earliest reset and nothing launches.
Retries run every 10 seconds and stop after 10 minutes with an "I could not
continue" notice. Details are in
[work-account-routing.md](work-account-routing.md#usage-limit-during-a-thread).

## Sandbox lifecycle

The reaper's classifier, simplified. The full table, timers, and checkpoint
rules are in [remote-agents.md](remote-agents.md#sandbox-lifecycle).

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Binding: provider creates Sandbox
    Binding --> Active: first Pod bound and running
    Binding --> Ended: no binding after 1200s
    Active --> Draining: stop requested
    Draining --> Ended: Pod gone, reason stopped
    Active --> Ended: completed, replaced, or lost
    Ended --> Binding: explicit recovery creates a replacement
    Ended --> [*]: deleted 30 days after ended-at
```

`Ended` is a tombstone: the Sandbox is `Suspended` and carries
`sandbox.voltage.cloud/lifecycle=ended`, an ended reason, and a checkpoint
annotation. The provider refuses to reuse a session that is ending, ended,
or in an unknown state ([`sandbox.rs`](../crates/buzz-backend-kubernetes/src/sandbox.rs)),
using the shared classifier in [`lifecycle.rs`](../crates/buzz-backend-kubernetes/src/lifecycle.rs).

## Order Up direct jobs

```mermaid
sequenceDiagram
    autonumber
    participant OU as Order Up controller
    participant Mgr as Manager direct-jobs API
    participant K8s as Kubernetes provider
    participant SB as Job Sandbox
    participant Relay as Ghost Kitchen relay
    participant Git as Git host

    OU->>Mgr: POST /v1/jobs/start (bearer token)
    Mgr->>Mgr: Validate developer, agent, thread root, job_events
    Mgr->>K8s: Deploy with tool isolation forced on
    K8s->>SB: Sandbox, Pod, and optional 0400 ingest token Secret
    Mgr-->>OU: sandbox_name, namespace, pod_uid
    SB->>Relay: Work and reply in the bound thread
    SB->>Git: Signed branch and draft PR (job-git.py)
    alt ingest_url and ingest_token provided
        SB->>OU: POST /api/v1/job-events batches
    else owner and grant only
        SB->>Relay: Signed NIP-JE kind 24211 events
        Relay->>OU: Events to buzz-job-receiver serve
        OU->>Relay: Signed receipts that retire the events
    end
    OU->>Mgr: POST /v1/jobs/stop
```

The direct path bypasses `<!-- order-up-bind -->`, `Op::JobBind`,
`job-bind-*` Secrets, and mention launch. With HTTP ingest it also needs no
`buzz-job-receiver`. Grant-only jobs still do: `buzz-job-receiver issue`
creates the grant, and `buzz-job-receiver serve` records each NIP-JE event in
Order Up and publishes the signed receipt that lets `buzz-acp` retire it.
The bind path remains supported
([`job_binding.rs`](../crates/buzz-sandbox-reaper/src/job_binding.rs),
[`crates/buzz-job-receiver`](../crates/buzz-job-receiver)). How Order Up
creates the thread and posts its prompt is defined in the Order Up
repository, not here.

### Subagents and delegated workers are different things

`enable_subagents: false` is forced on every direct job. That option only
controls headless Kubernetes claims: a short-lived ServiceAccount token that
lets a Pod claim sub-agent Sandboxes
([`config.rs`](../crates/buzz-backend-kubernetes/src/config.rs)). A job runs
without it.

An eligible managed coder can still delegate. The manager gives a Pod the
scoped `buzz-swarm` tools when it is a direct or controller-bound job (or an
owner-started account-routed thread), has a thread root, and is not a swarm
worker, private worker, or deny-only session
([`swarm/coder.rs`](../crates/buzz-sandbox-reaper/src/swarm/coder.rs)).
Each delegated worker runs in its own Sandbox and its own thread of the same
channel. The manager forces `tool_isolation: true` and
`enable_subagents: false` on it, so workers cannot delegate further.

```mermaid
flowchart LR
    parent["Parent coder<br/>owns checkout and result"] -->|spawn with a brief| worker["Worker thread<br/>isolated tools, own checkout"]
    worker -->|reply in its thread| parent
    parent -->|integrate| git["Branch and draft PR"]
    parent -->|report| ou["Order Up result"]
```

The parent remains responsible for its checkout, for integrating any worker
output, and for reporting to Order Up. Workers receive only the brief and
follow-ups, never the job journal, ingest token, or checkout. See
[Delegation from a coder](swarm-routing.md#delegation-from-a-coder).

### Job telemetry is chosen at start, not on failure

Job telemetry exists only for job launches. `buzz-acp` starts it only when
the launch sets `BUZZ_JOB_EVENT_SOCKET`, and then refuses to start without a
bound developer session
([`job_events.rs`](../crates/buzz-acp/src/job_events.rs)). Interactive and
shared sessions send none.

| `job_events` in the start request | Transport | Code |
| --- | --- | --- |
| `ingest_url` and `ingest_token` | HTTP batches to Order Up, bearer token read from `/run/buzz-job-ingest/token` | `Producer::from_launch`, `deliver_http` |
| `owner` and `grant` | Signed NIP-JE events through the relay | `Producer::deliver` |
| Both pairs | HTTP only; the grant is still validated | `deliver` returns after `deliver_http` |
| Neither, or half of a pair | Rejected with `400 job_bind_invalid` or `invalid_ingest_config` | `handle_start` in [`direct_jobs.rs`](../crates/buzz-sandbox-reaper/src/direct_jobs.rs) |

The relay path is a configured alternative, not an automatic fallback. When
HTTP delivery fails, `buzz-acp` keeps the unacknowledged observations and
retries HTTP with exponential backoff until the session expires; it does not
switch to the relay. The HTTP client has a timeout and does not follow
redirects.

## Not covered here

- Order Up's own scheduling, verification, and review logic.
- Hosted deployment values. The relay chart's defaults are in
  [`deploy/charts/buzz/values.yaml`](../deploy/charts/buzz/values.yaml);
  manager and Paseo deployment live in a separate deployment repository.
- Real-cluster behavior. The links above point to unit and in-memory
  Kubernetes tests; [deploy/local/k3d-e2e](../deploy/local/k3d-e2e/README.md)
  is the local end-to-end check.
