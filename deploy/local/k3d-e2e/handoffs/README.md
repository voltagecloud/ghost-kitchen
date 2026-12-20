# Personal Assistant Handoffs and Team Coordination on k3d

Run the full Ghost Kitchen, Paseo Personal Assistant (PA), and Order Up handoff
stack on a disposable single-node `k3d` cluster. One command deploys real
processes across four Kubernetes namespaces and executes 10 PA-driven scenarios:
review-only PR handoffs, early pod crash recovery, full coding and independent
review, worker question escalation, direct PA delegation, lead-coder team
swarms, and PA-initiated routing-layer swarms.

Only the LLM CLI binaries (`fixture-pa-adapter.py`, `fixture-worker-adapter.py`)
and GitHub forge (`mock-forge.py`) use deterministic fixtures. The relay,
database, sandbox manager, reaper, pod-failure watcher, Paseo daemon,
`buzz-channels` watchers (`delegated-watch.mjs` and `swarm-watch.mjs`), Order Up
controller, `buzz-dev-mcp` (`--swarm` and `--swarm-reply`), and two-container
`agent`/`tools` Sandboxes are real processes.

## How the real stack is hooked up

```mermaid
flowchart LR
    PA["Paseo PA session (paseo-daemon :6767)"]
    CW["buzz-channels plugin (delegated-watch.mjs + swarm-watch.mjs)"]
    OU["order-up-server (:8741 loopback API, :8742 cluster ingest)"]
    MGR["buzz-sandbox-reaper serve (:9191 jobs API, swarm coordinator, pod_failure_watch)"]
    REC["buzz-sandbox-reaper reconcile (tombstone + checkpoint)"]
    RELAY["buzz-relay (:8080 TLS WS + Postgres + Redis)"]
    FORGE["mock-forge (:8443 Git + PR/CI API)"]

    subgraph SBX["agent-sandbox Pod (buzz-agent-staging-dev1)"]
        AGENT["agent (UID 10001): buzz-acp, buzz_gemini.py, job-git.py, buzz-dev-mcp --swarm"]
        TOOLS["tools sidecar (UID 10002): buzz-tools-bridge"]
    end

    PA -->|"order_up_enqueue_run / reply_question (loopback :8741)"| OU
    PA -->|"direct delegate / swarm_create (Op::Swarm, NIP-17/24210)"| RELAY
    OU -->|"POST /v1/jobs/start and /stop (Bearer token :9191)"| MGR
    OU -->|"PA wakeup + status cards (PASEO_HOST 127.0.0.1:6767)"| PA
    OU <-->|"Git + PR checks API"| FORGE
    MGR -->|"Creates Sandbox + buzz-job-ingest Secret"| SBX
    MGR <-->|"Op::Swarm / Op::Delegate / pod failure notices"| RELAY
    REC -->|"Watches Sandboxes, stamps tombstones"| SBX
    CW -->|"Polls delegated threads + swarm fan-in summaries"| RELAY
    CW -->|"Wakes originating PA thread"| PA
    AGENT <-->|"Tools Unix socket (/run/buzz-tools/tools.sock)"| TOOLS
    AGENT -->|"Job telemetry POST :8742 (/run/buzz-job-ingest/token)"| OU
    AGENT -->|"Signed replies + Op::Delegate"| RELAY
    AGENT -->|"Push branch + open draft PR"| FORGE
```

### Real wiring reference

| Namespace / Pod | Component | Key wiring and settings |
| --- | --- | --- |
| `buzz-paseo` / `paseo-order-up-e2e` (`paseo-daemon`) | Paseo daemon + `buzz-channels` + Order Up plugin | Serves PA on `127.0.0.1:6767` with `PASEO_PASSWORD`. Connects to `BUZZ_RELAY_URL` as `BUZZ_PASEO_OWNER` and addresses manager `BUZZ_SANDBOX_MANAGER_PUBKEY`. Sets `ORDER_UP_SERVER_API=http://127.0.0.1:8741`, `ORDER_UP_JOB_BIND_URL=http://127.0.0.1:8741/api/v1/job-events/bind-thread`, `ORDER_UP_ORIGIN_SECRET_FILE`, `BUZZ_ACP_STARTUP_WAIT_SECS=30`, and `BUZZ_PASEO_WATCH_INTERVAL_MS=2000`. |
| `buzz-paseo` / `paseo-order-up-e2e` (`order-up`) | `order-up-server --controller --runtime remote` | Listens on `127.0.0.1:8741` (PA plugin API) and `0.0.0.0:8742` (`POST /api/v1/job-events` ingest). Unsets `PASEO_HOME` and connects to `PASEO_HOST=127.0.0.1:6767` with `PASEO_PASSWORD` so wakeups reach the live PA thread without sharing `paseo-daemon` local state. Calls `sandbox_manager_url` (`http://buzz-sandbox-manager.buzz-sandbox-manager.svc.cluster.local:9191`) with `/var/run/secrets/jobs/token`. |
| `buzz-sandbox-manager` / `buzz-sandbox-manager` (`serve`, `reconcile`) | `buzz-sandbox-reaper` | Runs direct jobs API (`BUZZ_SANDBOX_JOBS_LISTEN=0.0.0.0:9191`, `BUZZ_SANDBOX_JOBS_TOKEN_FILE`), mention launch (`BUZZ_SANDBOX_MENTION_LAUNCH=true`), routing-layer swarm coordinator, `pod_failure_watch` (publishes fast sandbox-failure notices to the relay), and `reconcile` (fast-tombstones crashed Pods). |
| `buzz-relay` / `buzz-relay`, `mock-forge` | `buzz-relay`, Postgres 17, Redis 7, Moto S3/Secrets, `mock-forge` | TLS WebSocket relay advertising `BUZZ_SANDBOX_MANAGER_PUBKEY` in NIP-11. Seeded with one channel and six signed agent listings (`brokkr`, `tyr`, `sindri`, `alice`, `bob`, `charlie`). `mock-forge` serves bare Git over HTTPS plus GitHub REST endpoints and PR check suites. |
| `buzz-agent-staging-dev1` | Isolated `Sandbox` Pods (`agent` + `tools`) | Two-container restricted PSA Pods (`UID 10001` provider + `UID 10002` tools sidecar). Launch Secrets use `buzz-mobile-launch-<sha256>` (v1 and v2 schemas), work accounts use `buzz-work-accounts-<sha256>`, swarms use `buzz-swarm-<uuid>`, and direct jobs mount `buzz-job-ingest-<gen>` on `agent` only. |

### Kubernetes annotations verified on Sandboxes

| Annotation | Meaning |
| --- | --- |
| `sandbox.voltage.cloud/job-session-id` | Direct-job session ID stamped by `buzz-sandbox-reaper` and matched by `order-up-server` to detect crashed workers fast. |
| `sandbox.voltage.cloud/lifecycle` | Lifecycle state updated by `reconcile` (for example `ended`). |
| `sandbox.voltage.cloud/ended-reason` | Terminal reason recorded on fast tombstone (for example `failed`). |
| `sandbox.voltage.cloud/failure-notified` | Dedup marker stamped after `pod_failure_watch` publishes a failure notice to the relay. |
| `sandbox.voltage.cloud/swarm-id` | Swarm UUID shared across workers in a routing-layer or coder-delegated swarm. |
| `sandbox.voltage.cloud/swarm-worker` | Roster name assigned to a swarm worker (for example `bob-1`, `alice-2`). |

## Scenarios verified

`verify-handoffs.py` drives every scenario from a real PA thread and asserts
both Order Up state and live PA thread wakeups in `/home/paseo/pa-events.jsonl`:

| ID | Path tested | Verified outcome |
| --- | --- | --- |
| 1 | Review-only PR handoff (`kind="review"`, PR #111) | Completes with `stage=done`, no branch or commit SHA required, and wakes the PA thread with the verdict. |
| 2 | Early worker pod crash on kickoff (`SCENARIO:CRASH_ON_STARTUP`) | `reconcile` tombstones the crashed Sandbox, `pod_failure_watch` publishes the failure notice, Order Up fails fast (well under 60s), and wakes the PA thread. |
| 3 | Full coding, checks, and independent review (`SCENARIO:CODING_FULL`) | `brokkr` pushes a branch and opens a draft PR, checks pass on `mock-forge`, `tyr` approves independently, and Order Up wakes the PA thread. |
| 4 | Worker question escalation (`SCENARIO:CODING_QUESTION`) | `brokkr` asks a clarifying question, PA wakes and calls `order_up_reply_question`, and the run resumes to PR completion. |
| 5 | Direct PA delegation (`sindri` success + `tyr` crash) | `delegated-watch.mjs` wakes PA on `sindri` completion and fails `tyr` fast on early pod crash. |
| T1 + T5 | Direct PA -> `alice` -> `bob`, `charlie`, and duplicate `alice-2` | `alice` fans out via `buzz-dev-mcp --swarm`, sends a follow-up message, aggregates replies, and verifies `tools` container isolation. |
| T2 | Teammate crash during team coordination (`SCENARIO:TEAM_CRASH`) | Crashed `charlie` is marked `failed` fast while `bob` completes cleanly; `alice` reports both outcomes to PA. |
| T3 | Mid-coordination question escalation (`SCENARIO:TEAM_QUESTION`) | `bob` blocks on a question, `alice` escalates to PA, PA replies, `alice` forwards via `buzz-swarm` `message`, and `bob` resolves. |
| T4 | Order Up direct-job lead coder with team swarm (`SCENARIO:ORDER_UP_TEAM`) | Managed Order Up coder spawns `bob` and `charlie` via `buzz-swarm`, integrates their output into a draft PR, passes CI and review, and wakes PA. |
| T6 | PA-initiated `swarm_create` (`SCENARIO:SWARM_FAST_EXIT`) | PA creates a routing-layer swarm (`bob` + `charlie`) and ends its turn; `swarm-watch.mjs` wakes the PA thread with the fan-in summary. |

## Prerequisites and base images

Run from the repository root on Linux with:

- Local Docker daemon (`/var/run/docker.sock`) with BuildKit enabled
- `k3d` 5.8.3, `kubectl`, Bash, Python 3, `jq`, `curl`, `openssl`, `sha256sum`
- At least 6 GiB free memory for the single-node K3s cluster

Build the default base images once if they are not already present locally:

```bash
skills=$(mktemp -d)
sh voltage/images/buzz-agent/select-skills.sh --none "$skills"
docker build -f voltage/images/buzz-agent/Dockerfile \
  --build-context engineering-skills="$skills" -t buzz-agent:local .
docker build -f voltage/images/paseo-daemon/Dockerfile -t paseo-daemon:local .
rm -rf "$skills"
```

## Run the suite

```bash
bash deploy/local/k3d-e2e/handoffs/run-handoffs.sh
```

By default, [run-handoffs.sh](run-handoffs.sh) builds Ghost Kitchen binaries
from your working tree and builds `order-up-server` plus the Paseo plugin from
[voltage/images/paseo-daemon/order-up-source.env](../../../../voltage/images/paseo-daemon/order-up-source.env).

Require exit code `0` and confirm these markers in the output:

- `SCENARIO 1 PASS` through `SCENARIO 5 PASS`
- `SCENARIO T1+T5 PASS` through `SCENARIO T6 PASS`
- `K8S SANDBOX STATE OK`
- `SUCCESS: Full PA-driven Ghost Kitchen + Order Up k3d handoff suite passed!`

### Optional environment overrides

| Variable | Default | Purpose |
| --- | --- | --- |
| `ORDER_UP_SRC` | unset (uses `order-up-source.env`) | Path to a local `order-up` checkout containing `Cargo.toml` to test uncommitted Order Up changes. |
| `AGENT_BASE_IMAGE` | `buzz-agent:local` | Local base image tag for `gk-agent`. |
| `PASEO_BASE_IMAGE` | `paseo-daemon:local` | Local base image tag for `gk-paseo`. |
| `KEEP_CLUSTER` | `0` | Set to `1` to retain the cluster, registry, and temporary kubeconfig after exit. |
| `K3D_BIN` / `KUBECTL_BIN` | resolved from `PATH` | Explicit binary paths when not on `PATH`. |

## Inspect a retained cluster

Run with `KEEP_CLUSTER=1` and export the `cluster`, `registry`, `KUBECONFIG`,
and `images` values printed on exit:

```bash
KEEP_CLUSTER=1 bash deploy/local/k3d-e2e/handoffs/run-handoffs.sh
```

Inspect Order Up runs, PA wakeup events, and Kubernetes Sandboxes:

```bash
# Order Up summary and recent runs
kubectl --kubeconfig "$KUBECONFIG" --context "k3d-$cluster" \
  -n buzz-paseo exec paseo-order-up-e2e -c paseo-daemon -- \
  curl -sS http://127.0.0.1:8741/api/v1/summary | jq .

# PA thread wakeup log recorded by fixture-pa-adapter
kubectl --kubeconfig "$KUBECONFIG" --context "k3d-$cluster" \
  -n buzz-paseo exec paseo-order-up-e2e -c paseo-daemon -- \
  tail -n 40 /home/paseo/pa-events.jsonl

# Sandbox tombstones and swarm annotations
kubectl --kubeconfig "$KUBECONFIG" --context "k3d-$cluster" \
  -n buzz-agent-staging-dev1 get sandboxes -o wide
```

## Troubleshooting

| Symptom | Check and action |
| --- | --- |
| `Missing base image buzz-agent:local` | Build the base images shown above, or pass `AGENT_BASE_IMAGE` and `PASEO_BASE_IMAGE`. |
| Sandbox stays `Pending` during team scenarios | Confirm Docker has at least 6 GiB memory for the K3s node; inspect `kubectl -n buzz-agent-staging-dev1 describe pods`. |
| Order Up cannot wake the PA thread | Check `order-up` container logs for `PASEO_HOST` errors; confirm `PASEO_HOME` is unset in `order-up` and `PASEO_PASSWORD` matches `paseo-daemon`. |
| Swarm worker stays `queued` or fails with `request_id_reused` | Inspect `buzz-sandbox-manager` `serve` logs; confirm both `gk-relay` and `gk-agent` built from the current working tree. |
| Failure logs contain test secrets | Do not paste raw failure diagnostics into public issues; the ephemeral CA, keys, and tokens are disposable per run. |

## Cleanup after `KEEP_CLUSTER=1`

Normal runs delete the cluster, registry, local image tags, and temporary
directory automatically. After a retained run, clean up manually:

```bash
export KUBECONFIG="${KUBECONFIG:?}"
k3d cluster delete "${cluster:?}"
k3d registry delete "${registry:?}"
docker network rm --force "k3d-$cluster"
for tag in gk-relay:e2e gk-agent:e2e gk-paseo:e2e postgres:17-alpine redis:7-alpine moto:5.1.14; do
  docker image rm "${images:?}/$tag"
done
```
