# Run Ghost Kitchen with Order Up on k3d

See how a command in a remote Sandbox appears in Order Up. A deterministic
ACP adapter runs two short shell commands in the tools container. One passes
through a one-slot gate. The other deliberately exits 9 with the gate off.
A successful demo reports **one pass and one failure**.

The relay, manager, agent, Paseo daemon, job receiver and Order Up server
are real processes. The verifier drives the ACP bridge and supplies its
loopback bind callback. Moto stands in for S3 and Secrets Manager. No model
account, GitHub token, hosted cluster or existing relay is needed. Worker
observations carry no PR verification or merge authority. See
[repository enrollment](../../../docs/order-up.md) for that separate setup.

> **Looking for the full Personal Assistant handoffs and team-coordination suite?**
> Run [handoffs/README.md](handoffs/README.md) (`bash deploy/local/k3d-e2e/handoffs/run-handoffs.sh`)
> to exercise live Paseo PA wakeups, Order Up coding and review-only PR runs,
> early pod crash recovery, question escalation, lead-coder `buzz-swarm`
> delegation, and PA-initiated `swarm_create` fan-in wakeups across 10
> scenarios. Use `run.sh` on this page for the smaller two-command `buzz-heavy`
> observation demo.

## Prepare the images

Run from the repository root on Linux with a local Docker daemon at
`/var/run/docker.sock`, BuildKit/buildx, Bash, Python 3, Node.js, jq, curl,
OpenSSL, ssh-keygen, sha256sum, k3d 5.8.3 and kubectl. Allow for a 6 GiB
K3s node and the separate Rust and developer image builds. First builds
download toolchains, packages and images. Use a trusted local machine.
The temporary directory and failure logs can contain test credentials.

If you already have compatible [agent](../../../voltage/images/buzz-agent/README.md#build-and-test)
and [Paseo](../../../voltage/images/paseo-daemon/README.md#build-and-validation)
images, set `AGENT_BASE_IMAGE` and `PASEO_BASE_IMAGE` to their local tags.
Otherwise build the default tags once.

```bash
skills=$(mktemp -d)
sh voltage/images/buzz-agent/select-skills.sh --none "$skills"
docker build -f voltage/images/buzz-agent/Dockerfile \
  --build-context engineering-skills="$skills" -t buzz-agent:local .
docker build -f voltage/images/paseo-daemon/Dockerfile -t paseo-daemon:local .
```

## Run the example

```bash
bash deploy/local/k3d-e2e/run.sh
```

[run.sh](run.sh) builds the overlays in [Dockerfile.e2e](Dockerfile.e2e),
using the [pinned Order Up archive](../../../voltage/images/paseo-daemon/order-up-source.env).
It starts a private registry and a single-node cluster with a separate
kubeconfig. It generates a CA and identities, seeds the relay, registers
the agent and drives a new thread. Each run starts with an empty kitchen.

Look for the JSON line with `"status": "PASS"`, then `K8S STATE OK` and
the final `SUCCESS` message. Require exit code zero. The JSON includes
the kitchen, thread, claim and run IDs and the Health summary.

| Command in the tools container | What Order Up stores | Health result |
| --- | --- | --- |
| Gate on, exit 0 | Admission, runner result, work split | One admitted, one passed, positive managed time |
| Gate off, exit 9 | Runner result, work split | One failed, positive observed time |

[verify.py](verify.py) checks five rows for this kitchen, repository, run
and attempt, zero event conflicts, and the matching remote Health summary
and Prometheus counters. A repeated bind must recover the same slot and
expiry with one binding Secret. The final Kubernetes checks require a
4 MiB memory journal mounted only by the provider, a read-only observation
mount for tools and no per-job PVC or seed Pod.

## Follow the configuration

| Location in the runner | Setting and purpose |
| --- | --- |
| `buzz-relay` | TLS WebSocket relay with PostgreSQL and Redis. The owner creates the channel and signs the agent listing. |
| `buzz-sandbox-manager` | The manager accepts the encrypted JobBind and launches the Sandbox on mention. |
| `buzz-paseo` | Paseo, Order Up and the receiver share Pod loopback. The server runs with `--runtime remote --read-write --listen 127.0.0.1:8741`. Keep that listener private. |
| `buzz-agent-staging-dev1` | The provider (UID 10001) owns the journal. Tools (UID 10002) share workspace files and submit observations via a Unix socket. |

The verifier reads `/api/v1/kitchen` from `ORDER_UP_SERVER_API` and puts
that ID in the binding alongside the run, session and attempt. The bridge
uses `ORDER_UP_JOB_BIND_URL` and `ORDER_UP_JOB_BIND_TOKEN_FILE` to call the
verifier before posting the prompt. The receiver uses the shared grant
store and forwards observations to Order Up with `--loopback-local`.

To change the workload, edit [fixture-acp-adapter.py](fixture-acp-adapter.py)
and the expected counts in `check_order_up` together. The example binds
the shipped gate to an ephemeral Pod loopback port. A shared gate would
use `BUZZ_HEAVY_GATE=host:port`. An unreachable gate can let commands run
without admission, so check the admitted count even when a command succeeds.

## Inspect a running kitchen

Use `KEEP_CLUSTER=1 bash deploy/local/k3d-e2e/run.sh` to retain the cluster.
Copy the printed `cluster`, `registry`, `KUBECONFIG` and `images` assignments
into the same shell. Use the temporary kubeconfig explicitly.

```bash
kubectl --kubeconfig "$KUBECONFIG" --context "k3d-$cluster" \
  -n buzz-paseo exec -i paseo-order-up-e2e -c paseo-daemon -- python3 - <<'PY'
import json
import urllib.request

api = "http://127.0.0.1:8741"
with urllib.request.urlopen(api + "/api/v1/health") as response:
    print(json.dumps(json.load(response)["persisted"]["worker_job_observations"], indent=2))
with urllib.request.urlopen(api + "/metrics") as response:
    for line in response.read().decode().splitlines():
        if line.startswith("order_up_worker_"):
            print(line)
PY
```

If no agent appears, inspect the manager events and the signed listing
step. If the agent replies but rows are missing, inspect the job-receiver
container logs and compare the kitchen and run IDs. Keep logs private.

Normally the runner removes the cluster, registry, local registry tags and
temporary directory on exit. After a retained run, use its printed names
to clean up and remove the printed temporary directory after inspection.

```bash
export KUBECONFIG="${KUBECONFIG:?}"
k3d cluster delete "${cluster:?}"
k3d registry delete "${registry:?}"
docker network rm --force "k3d-$cluster"
for tag in gk-relay:e2e gk-agent:e2e gk-paseo:e2e postgres:17-alpine redis:7-alpine moto:5.1.14; do
  docker image rm "${images:?}/$tag"
done
```
