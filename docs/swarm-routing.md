# Routing-layer swarms

Routing-layer swarms let a developer, script, hosted Paseo Personal Assistant, or managed coder
fan out multiple concurrent Sandboxes — including **duplicate instances of the
same registered persona** (for example `brokkr-1`, `brokkr-2`, `brokkr-3`) —
directly from the Ghost Kitchen request routing layer (`buzz-sandbox-reaper`).

Ordinary mentions and single-agent `create_agent` calls stay single-agent by
default to save tokens. Swarms are always on in `buzz-sandbox-reaper` (no
feature flag is required) and run whenever explicitly requested via `buzz swarm`,
the Paseo Personal Assistant's `swarm_create` / `swarm_add` tools, or the coder's `buzz-swarm` MCP server.

## How it works

1. Each worker reuses an existing registered persona template
   (`buzz-mobile-launch-*` Secret) and its existing Nostr identity.
   `buzz-relay` requires no changes.
2. The caller (owner, live delegated Paseo gateway or managed coder) publishes one
   signed root message per worker in the target channel, addressing the persona's
   `p` tag and carrying `["buzz-swarm", "<swarm_id>", "<roster_name>"]`.
3. The caller sends an encrypted `kind: 24210` `Op::Swarm` (`create` or
   `add_workers`) envelope to the Sandbox Manager (`BUZZ_SANDBOX_MANAGER_PUBKEY`
   or relay NIP-11 `sandbox_manager`). Managed coders use the scoped
   `Op::Delegate` envelope described below.
4. `buzz-sandbox-reaper` persists CAS-protected swarm state in a namespaced
   Secret (`buzz-swarm-<swarm_id>`), reserves per-owner capacity atomically via
   `buzz-swarm-owner-<owner_prefix>`, ignores root `buzz-swarm` triggers in the
   single-slot mention inbox, and fans out workers concurrently through the
   shared managed launch path (`deny_only`, `job_binding`, `routing::route_launch`,
   and `buzz-backend-kubernetes`).
5. Each duplicate persona receives its own deterministic `Sandbox` keyed by
   `(agent_pubkey, channel_id, worker_thread_root)`, its own
   `BUZZ_ACP_BOUND_SESSION`, its own work-account pin, and post-fingerprint
   `BUZZ_SWARM_ID` / `BUZZ_SWARM_WORKER` / `BUZZ_SWARM_PARENT_THREAD` env vars.
6. Because `BUZZ_SWARM_*` is copied from Sandbox annotations after fingerprint
   computation, follow-up human or PA mentions in any worker thread reuse or
   checkpoint-recover that Sandbox without fingerprint divergence.
7. Launch claims record a unique `claim_id` and `180s` lease so competing ticks
   cannot double-launch and manager restarts reconcile stranded `Launching`
   workers against the deterministic Sandbox before retrying. Cancellation
   persists durable `stop_requested` intent before calling `stop_named`, fences
   late launch completion, and retries until confirmed stopped.
8. When workers exit (or if a running Sandbox is confirmed deleted or replaced
   with a different Pod UID), the Swarm Coordinator reconciles their state,
   reads worker summaries directly from each worker's thread on the relay,
   backfills queued workers (retrying gracefully on `work_account_busy` or
   transient quota pressure), and persists signed fan-in events before sending
   so retries replay the exact same Nostr event ID.
9. `buzz swarm list` / `Op::Swarm(List)` replies are cursor-paginated
   (`--cursor <created_at>:<swarm_id>`, `--limit 1..=50`, 48 KB response cap)
   so long swarm histories stay within the 65,535-byte session-control reply
   envelope.
10. When a hosted Paseo Personal Assistant starts or expands a swarm via
    `swarm_create` / `swarm_add`, `buzz-channels` (`swarm-watch.mjs`) records
    the originating PA session and polls for the coordinator's signed fan-in
    summary (and terminal worker states), waking that PA thread automatically
    when the swarm finishes.

## Runnable k3d example

Run [deploy/local/k3d-e2e/handoffs/README.md](../deploy/local/k3d-e2e/handoffs/README.md)
(`bash deploy/local/k3d-e2e/handoffs/run-handoffs.sh`) to watch lead-coder
`buzz-swarm` delegation (`T1`–`T5`) and PA-initiated `swarm_create` +
`swarm-watch.mjs` fan-in wakeups (`T6`) execute live on a disposable `k3d`
cluster.

## Dynamic expansion and multiple swarms

Swarms are keyed by their own fresh `swarm_id` UUID, never 1:1 by
`parent_thread_root` or Paseo conversation:

- **Append workers on the fly:** `buzz swarm add` (`Op::Swarm(AddWorkers)`)
  appends new duplicate or mixed persona workers to an active swarm while
  earlier workers are still running, continuing auto-numbered roster names
  (`brokkr-3`, `brokkr-4`, ...).
- **Concurrent swarms per conversation:** A Paseo PA conversation or channel
  thread can launch multiple independent swarms concurrently; the scheduler
  distributes launch slots fairly round-robin across active swarms.

## Delegation from a coder

A direct Order Up job, a controller-bound job, or an owner-started account-routed
thread can use the provider-side `buzz-swarm` MCP server. The parent stays
responsible for integration and the Order Up result. Each delegated worker gets
a separate thread in the same channel, its own account selection and isolated
tools. It does not inherit the job journal, ingest token or checkout. Put only
channel-safe information in briefs and follow-ups.

| Tool | Example arguments | Result |
| --- | --- | --- |
| `personas` | `{}` | Remote persona names and public keys, including your own key under `self` |
| `connector_access` | `{}` | Supported apps verified together on eligible Codex accounts. Only available to an opted-in interactive parent. See [questions about tools](work-account-routing.md#questions-about-tools). |
| `spawn` | `{"title":"Parser checks","tasks":[{"persona":"Tyr","role":"verifier","owned_paths":["crates/parser"],"brief":"Review the parser at revision abc123 and report issues."}]}` | Swarm ID, roster names and worker links |
| `add` | `{"swarm_id":"<id>","tasks":[{"persona":"Brokkr","role":"builder","owned_paths":["crates/retry"],"brief":"Fix retry edge case at abc123 and push."}]}` | Updated swarm with appended workers |
| `status` | `{"swarm_id":"<id>"}` | State of each worker |
| `message` | `{"swarm_id":"<id>","worker":"tyr-1","message":"Check empty input too."}` | Relay receipt for the running worker |
| `status` | `{"swarm_id":"<id>","worker":"tyr-1"}` | Recent signed replies from that worker thread |
| `cancel` | `{"swarm_id":"<id>","worker":"tyr-1"}` | Stop one worker, or omit `worker` to stop the whole swarm |

Before calling `spawn`, inspect read-only and keep the task single-agent unless deliverables separate cleanly into disjoint paths. Start minimal and use `add` later rather than over-spawning upfront. Each task accepts optional `role` (`builder`, `verifier`, or `research`) and repository-relative `owned_paths`. Active `builder` (or unspecified-role) workers in the same swarm cannot claim overlapping `owned_paths`; read-only `verifier` and `research` workers may overlap builder paths. The manager propagates `BUZZ_SWARM_ROLE` and `BUZZ_SWARM_OWNED_PATHS` post-fingerprint into each worker's `<swarm-worker>` prompt section.

A delegated worker gets only the `reply` tool. It takes `{"message":"<answer or blocker>"}` and posts a signed response in that worker's thread.
The worker shell does not receive the persona signing key.

Use the returned roster names. Repeat a persona in a batch for independent
workers. Check status after an uncertain launch before repeating a task.
Workers can queue while accounts are busy. Delegated workers can replay their assigned thread from the approved brief for up to 24 hours. A relay receipt only confirms posting.

The manager provisions an ephemeral signing key in the parent Pod's immutable
launch Secret. The harness seals it for the MCP process. An agent-attested
`Op::Delegate` request carries a second signature from this key. The manager
checks the active Pod, owner, agent, relay, channel and thread before dispatch.
The Pod can manage only swarms created with its key. It cannot enumerate owner
swarms. The worker accepts the exact approved root and follow-ups signed by
both the parent persona and that Pod, even for duplicate personas. Worker Pods,
private workers, deny-only sessions and DMs receive no delegation tool.
Owner and gateway control remains available after the parent Pod exits.

Deploy matching manager and agent images and start a fresh session. Existing
Pods retain their original tools. The separate `enable_subagents` option
controls headless Kubernetes claims and stays off for jobs and routed accounts.

For the eligibility rules, why `enable_subagents=false` does not block this, and the parent's integration duties, see the [recovery and worker delegation guide](recovery-and-worker-delegation.md#delegating-to-workers-from-a-coder).

## CLI examples

```sh
# Start a swarm with two duplicate Brokkr workers and one Tyr reviewer
buzz swarm run \
  --channel <channel-uuid> \
  --parent <parent-thread-root-hex> \
  --title "Parallel crate fixes" \
  --concurrency 3 \
  --persona Brokkr --task "Fix parser edge cases in crate A and open a PR" \
  --persona Brokkr --task "Fix retry logic in crate B and open a PR" \
  --persona Tyr --task "Audit auth boundaries across both crates"

# Fire off another duplicate Brokkr worker into the running swarm
buzz swarm add \
  --swarm-id <swarm-uuid> \
  --persona Brokkr --task "Add regression tests in crate C"

# Inspect or cancel
buzz swarm status --swarm-id <swarm-uuid>
buzz swarm list --channel <channel-uuid> --active
buzz swarm cancel --swarm-id <swarm-uuid> --worker brokkr-2
```

## Security and limits

- **Authorization:** `Op::Swarm` is owner-level and allowed via `gateway_may`
  for the owner's enrolled hosted Paseo gateway once live delegation is
  confirmed (`Work::Gateway`). Every worker trigger must be signed by `owner`
  or the verified calling gateway.
- **Exclusions:** Operator-enrolled `private_workers` and cross-owner shared
  agents are refused.
- **Built-in defaults (optionally tunable via `swarm_limits` in
  `sandbox-manager-config`'s `config.json`):**
  - `max_workers_per_swarm`: `32` (`16` per `Create`/`AddWorkers` batch)
  - `max_active_swarms_per_owner`: `64`
  - `max_concurrency`: `12` (default requested concurrency: `6`)
  - `global_launch_permits`: `12`
  - `default_worker_inactivity_secs`: `300` (clamped to `120..=3600`)
- Terminal swarm Secrets are pruned automatically after 7 days.

## Troubleshooting

| Code / Observation | Action |
|---|---|
| `launch_not_registered` | Start the persona once (`buzz paseo import-team` or single deploy) before using it in a swarm. |
| `private_worker_denied` | Pilot private workers are confined to their DM and cannot run in swarms. |
| `swarm_already_finished` | The target swarm already reached a terminal state; start a new swarm with `buzz swarm run` / `swarm_create`. |
| Worker stays `queued` with `work_account_busy` | All ready accounts for that provider are currently occupied; the scheduler retries automatically with backoff and backfills as slots free up. |
| Manager pubkey not found | Set `BUZZ_SANDBOX_MANAGER_PUBKEY` (or `--manager`); do not use `BUZZ_MANAGER_PUBKEY`, which names the optional manager agent persona. |

## Same-thread handoffs

The provider's `handoff` tool sends an ordinary shared task. It creates no
swarm or worker thread. See [shared channel agents](shared-channel-agents.md).
The final `buzz-handoff-session` tag carries a canonical signed event over
the persona event ID before appending that tag. A domain prefix separates
this proof from swarm control. Its timestamp matches the task and expires
after five minutes. The manager rechecks the sender's active Sandbox,
immutable Pod launch Secret, key, manager, relay, channel and thread. Job
and swarm worker sessions cannot supply this authority.

Only a verified owner request through same-owner agents qualifies. Normal
membership, current ownership, gateway, origin, parent and budget checks
still apply at launch and dispatch. The receiving agent uses its own enrolled
profile. A restricted thread cannot be upgraded. Other restricted threads of
the sender may coexist. A recorded return remains a separate operation.
Roll out the manager before the agent image, then start fresh routed threads.
Existing immutable launches cannot be given a signing key in place.
