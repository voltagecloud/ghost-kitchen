# Operating remote agents

## How it works

Each developer pairs with a personal Paseo daemon. The daemon uses a revocable
gateway key to post to Ghost Kitchen. The manager checks the signed request, owner and
channel before creating a thread Sandbox. The harness posts results to the
relay and saves recoverable state in object storage. See the
[provider contract](../docs/remote-agents.md) for lifecycle and recovery.

## Before installing

This source distribution targets **new installations**. Hostnames ending in
`.invalid`, sample IDs, registry paths and vault entries are placeholders.
It includes no hosted credentials or private deployment pipeline. A working
relay alone cannot provision a Sandbox.

| Component | What the operator supplies |
| --- | --- |
| Ghost Kitchen relay | TLS, PostgreSQL, Redis and object storage. Configure closed membership and back up the signing identity. See the [chart](../deploy/charts/buzz/README.md). |
| Paseo | A compatible [transport relay](../docs/paseo-relay.md), client and [daemon](images/paseo-daemon/README.md) with persistent storage for each developer. Restrict access to paired devices. |
| Kubernetes | Agent Sandbox controller and CRDs, isolated worker namespaces, resource limits, admission policies, network isolation and service accounts. |
| Manager and reaper | Build the [controller image](images/buzz-sandbox-reaper/Dockerfile). Configure the manager identity, explicit developer mapping, allowed namespaces, agent image digest and per-owner checkpoint storage. |
| Worker | Supply the [agent image](images/buzz-agent/README.md), a dedicated profile and narrowly scoped repository and model credentials. Keep secrets out of image layers, prompts and logs. |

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

### Order Up journal placement

On a cluster with zonal storage, check the zone of any existing account disk
before enabling job events. For a home whose accounts share a zone, set the
manager environment variable `BUZZ_JOB_JOURNAL_ZONES` to a JSON map such as
`{"agent-namespace":"zone-a"}`. This adds a zone selector only to that home's
journal seed pods. Keep the worker pool selector and ensure the pool can
scale up in that zone. Omit homes without a zone constraint. Recheck the
mapping when moving an account or adding another disk.

The seed waits up to 180 seconds for a new node, storage driver and disk.
Set the hosted receiver timeout to 210 seconds. The bridge allows 240
seconds for the controller callback. No worker starts before a successful
bind. If the scheduler reports a volume affinity conflict, check both
volumes and start a fresh job after correcting placement. Existing disks
stay in their original zones.
