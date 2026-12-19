# Routing-layer swarms

Routing-layer swarms let a developer, script, or hosted Paseo Personal Assistant
fan out multiple concurrent Sandboxes — including **duplicate instances of the
same registered persona** (for example `brokkr-1`, `brokkr-2`, `brokkr-3`) —
directly from the Ghost Kitchen request routing layer (`buzz-sandbox-reaper`).

Ordinary mentions and single-agent `create_agent` calls stay single-agent by
default to save tokens. Swarms are always on in `buzz-sandbox-reaper` (no
feature flag is required) and run whenever explicitly requested via `buzz swarm`
or the Paseo Personal Assistant's `swarm_create` / `swarm_add` tools.

## How it works

1. Each worker reuses an existing registered persona template
   (`buzz-mobile-launch-*` Secret). No new Nostr keys are minted and
   `buzz-relay` requires no changes.
2. The caller (owner key or live delegated Paseo gateway key) publishes one
   signed root message per worker in the target channel, addressing the persona's
   `p` tag and carrying `["buzz-swarm", "<swarm_id>", "<roster_name>"]`.
3. The caller sends an encrypted `kind: 24210` `Op::Swarm` (`create` or
   `add_workers`) envelope to the Sandbox Manager (`BUZZ_SANDBOX_MANAGER_PUBKEY`
   or relay NIP-11 `sandbox_manager`).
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
