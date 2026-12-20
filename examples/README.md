# Examples

This directory contains runnable examples and reference packs for building on
Ghost Kitchen (Buzz), Paseo, and Order Up.

## Personal Assistant handoffs and team coordination on k3d

[Run the full PA-driven handoffs and team-coordination suite](../deploy/local/k3d-e2e/handoffs/README.md)
to see how the real stack wires together end to end on a disposable `k3d`
cluster. It exercises coding runs, read-only PR reviews (`kind="review"`),
early pod crash recovery, worker question escalation, direct PA delegation,
lead-coder team swarms (`buzz-dev-mcp --swarm`), and PA-initiated routing-layer
swarms (`swarm_create` + `swarm-watch.mjs`).

```mermaid
flowchart LR
    PA["Paseo PA (paseo-daemon :6767 + buzz-channels)"]
    OU["order-up-server (:8741 PA API, :8742 ingest)"]
    MGR["buzz-sandbox-reaper (serve :9191 + swarm + reconcile + pod_failure_watch)"]
    RELAY["buzz-relay (TLS WS + Postgres + Redis)"]
    SBX["Isolated Sandbox Pods (agent UID 10001 + tools UID 10002)"]

    PA <-->|"enqueue, reply_question, wakeups (PASEO_HOST)"| OU
    PA <-->|"direct mentions, swarm_create, delegated/swarm-watch wakeups"| RELAY
    OU -->|"POST /v1/jobs/start and /stop"| MGR
    MGR -->|"Sandbox + buzz-job-ingest / buzz-swarm Secrets"| SBX
    MGR <-->|"Op::Swarm, Op::Delegate, pod failure notices"| RELAY
    SBX -->|"Job telemetry POST :8742"| OU
    SBX <-->|"Signed replies + buzz-dev-mcp --swarm"| RELAY
```

| Connection | How it is wired in the real stack |
| --- | --- |
| PA -> Order Up | `paseo-daemon` and `order-up-server` share Pod loopback (`ORDER_UP_SERVER_API=http://127.0.0.1:8741`, `ORDER_UP_JOB_BIND_URL=http://127.0.0.1:8741/api/v1/job-events/bind-thread`). |
| Order Up -> PA wakeups | `order-up-server` unsets `PASEO_HOME` and connects to `PASEO_HOST=127.0.0.1:6767` using `PASEO_PASSWORD` so run completions, questions, and failures wake the originating PA thread. |
| Order Up -> Sandboxes | `order-up-server` calls `buzz-sandbox-reaper serve` (`POST /v1/jobs/start` and `/stop` on `:9191`) with a Bearer token; `reaper` stamps `sandbox.voltage.cloud/job-session-id` for fast crash detection. |
| Direct PA delegation & swarms | `paseo-daemon` sets `BUZZ_SANDBOX_MANAGER_PUBKEY` and runs `delegated-watch.mjs` plus `swarm-watch.mjs` to wake the originating PA thread when delegated workers or routing-layer swarms finish. |
| Lead coder -> teammates | Managed Sandboxes run `buzz-dev-mcp --swarm` (parent) and `--swarm-reply` (workers) over `Op::Delegate` while keeping each worker's checkout, tools container, and credentials isolated. |

See [deploy/local/k3d-e2e/handoffs/README.md](../deploy/local/k3d-e2e/handoffs/README.md)
for the complete architecture, Kubernetes annotations, all 10 scenarios, and
run commands.

## Order Up observation demo on k3d

[Start the minimal k3d observation demo](../deploy/local/k3d-e2e/README.md)
to run two short `buzz-heavy` commands through one remote agent and inspect
admission, runner outcomes, and time spent in Order Up Health.

## `meadow-core/`

A persona-pack example for Buzz agents. See
[`meadow-core/README.md`](meadow-core/README.md).
