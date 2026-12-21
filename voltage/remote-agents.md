# Operating remote agents

## How it works

Each developer pairs with a personal Paseo daemon. The daemon uses a revocable
gateway key to post to Ghost Kitchen. The manager checks the signed request, owner and
channel before creating a thread Sandbox. The harness posts results to the
relay and saves recoverable state in object storage. The
[architecture overview](../docs/architecture-overview.md) traces a prompt
through this path. See the
[provider contract](../docs/remote-agents.md) for lifecycle and recovery.

## Before installing

This source distribution targets **new installations**. Hostnames ending in
`.invalid`, sample IDs, registry paths and vault entries are placeholders.
It includes no hosted credentials or private deployment pipeline. A working
relay alone cannot provision a Sandbox.

| Component | What the operator supplies |
| --- | --- |
| Ghost Kitchen relay | TLS, PostgreSQL, Redis and object storage. Configure closed membership and back up the signing identity. The [chart](../deploy/charts/buzz/README.md) enforces restricted-PSA defaults (`automountServiceAccountToken: false` and non-root security contexts) and provides optional `.Values.warmPool` (`SandboxTemplate` + `SandboxWarmPool`) and `.Values.gitMirror` (`PVC` + sync `CronJob`). |
| Paseo | A compatible [transport relay](../docs/paseo-relay.md), client and [daemon](images/paseo-daemon/README.md) with persistent storage for each developer. Restrict access to paired devices. |
| Kubernetes | Agent Sandbox controller and CRDs, restricted-PSA worker namespaces, resource limits, admission policies, network isolation and service accounts. Validate locally with [deploy/local/k3d-e2e](../deploy/local/k3d-e2e/README.md). |
| Manager and reaper | Build the [controller image](images/buzz-sandbox-reaper/Dockerfile). Configure the manager identity, explicit developer mapping, allowed namespaces, agent image digest, per-owner checkpoint storage, and optional `--jobs-listen` / `--jobs-token-file` for direct Order Up job control. |
| Worker | Supply the [agent image](images/buzz-agent/README.md), a dedicated profile (AWS Secrets Manager or projected `pod_options.profile_secret_name`), optional `pod_options.git_mirror_claim`, and narrowly scoped repository and model credentials. Keep secrets out of image layers, prompts and logs. |

Review compiled trust settings before building. The CLI's
[device login allowlist](../crates/buzz-cli/src/commands/paseo/device_login.rs)
and [setup target](paseo-setup/shared/chatgpt-target.json) must agree on a verified
relay and manager public key. Keep device login disabled until you control both.
Set the paired relay endpoint consistently in the manager and daemon. Review
the built-in [via profile](../crates/buzz-cli/src/commands/paseo/shared-via-profile.toml)
before enrollment. Do not point development identities at a production service.

### Upgrading an existing installation

Sandbox ownership, session IDs and lifecycle annotations use
`sandbox.voltage.cloud/`. Consumers of these annotations must agree on the
prefix, including external controllers, admission policies and monitoring.
The recovery journal type changes with it. Drain sessions, retain the original
manager for recovery and verify restoration in isolation before cutting over.
Do not mix versions in an active namespace. The CLI also looks for channel
templates under `cloud.voltage.buzz.app` in the platform data directory.

## Onboard a developer

Follow [developer onboarding](onboarding.md). Start with a disposable repository,
a private channel, and a read-only task. Check that a second, unenrolled account
cannot read the thread or launch the agent. Verify that stopping and recovering
the Sandbox preserves the conversation. Revoke the gateway grant and confirm
the daemon loses access before enrolling real accounts.

## Operate Paseo daemons

Keep one backed-up home per owner. Restore to an isolated volume before
replacing a lost daemon. Avoid two active copies of the same identity.
Keep repository write credentials out of the daemon.

## Troubleshooting

If pairing fails, check the device's transport endpoint and the daemon's
advertised key. If a post succeeds but a worker never starts, check channel
membership, manager routing, image digest, admission and quota in that order.
For failed recovery, compare session ownership and checkpoint availability
before replacing anything. Share only redacted diagnostic information.

### Order Up jobs and telemetry

Controllers such as Order Up can start and stop tool-isolated Sandboxes directly
through `buzz-sandbox-reaper serve` (`POST /v1/jobs/start` and `POST /v1/jobs/stop`)
authenticated with `--jobs-listen` (`BUZZ_SANDBOX_JOBS_LISTEN`) and
`--jobs-token-file` (`BUZZ_SANDBOX_JOBS_TOKEN_FILE`).
In direct mode, the provider mounts a per-Sandbox owner-referenced `0400` Secret at
`/run/buzz-job-ingest/token` on `agent` (UID `10001`) only, and `buzz-acp` posts
observations straight to Order Up's `POST /api/v1/job-events`.
This bypasses `<!-- order-up-bind -->`, `Op::JobBind`, `job-bind-*` Secrets,
mention-launch, and the in-cluster `buzz-job-receiver` sidecar.

Managed Order Up jobs back `/run/buzz-job` with a Pod-local in-memory `emptyDir`
(`medium: Memory`, `sizeLimit: 4Mi`) mounted exclusively in `agent` (UID `10001`),
never in `tools` (UID `10002`).
`buzz-acp` auto-creates `0700` `/run/buzz-job/private` on startup.
No per-attempt PVC, `seed-job-*` Pod, `check-job-journal` initContainer, or zone
pinning is required.
When `BUZZ_JOB_EVENT_INGEST_URL` is unset, `buzz-acp` uses the signed NIP-JE
Nostr relay path instead. It does not switch to that path when HTTP delivery
fails. `buzz-job-receiver` accepts Kubernetes `fsGroup` setgid
(`02700`) directories in `GrantStore`.
See [Ghost Kitchen with Order Up](../docs/order-up.md) for the full diagram and
isolation table.

### EKS web identity for hosted Sandboxes

When the EKS webhook normally injects web identity, configure the manager's
`pod_options.eks_irsa` with a `region` and a `roles` map from each exact
`namespace/service-account` to its existing IAM role ARN. Include every
account selected by routing, including restricted sessions. An unknown
account stops the launch. The manager renders the rotating STS projection
and AWS environment for the agent and opts both containers out of webhook
injection. The tools container must have neither the mount nor those
variables. Check a fresh Sandbox before enabling job dispatch. An unexpected
mutation still prevents job credential binding.
