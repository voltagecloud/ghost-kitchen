# Ghost Kitchen End-to-End `k3d` Handoff Validation

Runs a disposable local `k3d` (K3s `v1.35.11+` + `agent-sandbox` `v1.0.14`) cluster with
`pod-security.kubernetes.io/enforce=restricted` namespaces and validates the full remote
job-handoff pipeline end-to-end:

1. **Paseo Daemon + Order Up sibling + `buzz-job-receiver`** (`buzz-paseo` namespace)
   - `buzz-job-receiver` runs against a Kubernetes `fsGroup=1000` (`0o2700` setgid) grant-store volume.
   - `buzz acp-bridge` strips `<!-- order-up-bind:<nonce> -->`, invokes the `ORDER_UP_JOB_BIND_URL`
     loopback callback (with optional bearer token), and submits the signed kind-9 thread prompt.
2. **`buzz-relay` (TLS + Postgres 17 + Redis 7 + Moto S3)** (`buzz-relay` namespace)
   - Authenticated WebSocket relay (`wss://`) backed by ephemeral cluster CA certs.
3. **`buzz-sandbox-reaper serve` + Moto AWS Secrets Manager** (`buzz-sandbox-manager` namespace)
   - Handles encrypted NIP-44 kind-24210 `Op::JobBind` (stores `job-bind-*` Secret without creating
     any per-attempt `job-*` PVC or `seed-job-*` Pod) and `Op::Start` (creates `Sandbox` with
     `tool_isolation: true` and a provider-only in-memory `emptyDir` at `/run/buzz-job`, with zero
     `check-job-journal` initContainer).
4. **Remote `buzz-agent` Pod (`agent` UID `10001` + `tools` UID `10002`)** (`buzz-agent-staging-dev1` namespace)
   - Validates in-memory `tmpfs` `/run/buzz-job` mounted only on `agent` (UID `10001`, absent in
     `tools` UID `10002`), auto-initialized `0700` `/run/buzz-job/private`, `buzz-agent-profile`
     bootstrap into `/home/agent-provider/.config/buzz-agent` (not shared `/home/agent`), preserved
     `umask 002`, read-only `/run/buzz-tools` mount in `agent`, cross-UID workspace read/write
     (`10001` ↔ `10002`), zero credential leakage into `tools`, isolated `buzz-heavy` observation
     round-trip (`submit.sock` → `Outbox` → `buzz-relay` → `buzz-job-receiver` → `order-up-server`
     → signed ack), and idempotent re-bind + profile re-bootstrap.

## Usage

```bash
bash deploy/local/k3d-e2e/run.sh
```

Options:
- `KEEP_CLUSTER=1 bash deploy/local/k3d-e2e/run.sh` — keep the `k3d` cluster after exit for debugging.
- `AGENT_BASE_IMAGE=<image>` / `PASEO_BASE_IMAGE=<image>` — override the base images onto which
  freshly compiled binaries and scripts from the working tree are overlaid.
