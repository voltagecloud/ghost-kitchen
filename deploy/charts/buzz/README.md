# Ghost Kitchen relay Helm chart

This chart deploys the Ghost Kitchen relay: one binary that serves the Nostr WebSocket,
the HTTP bridge, media, and git, backed by PostgreSQL, Redis, and
S3-compatible storage. It can also run the device pairing relay and, for
evaluation, bundled PostgreSQL, Redis, and MinIO.

The chart is not published to a Helm repository. Deploy it from this
repository, pinned to the commit your relay image was built from.

## Small relay (recommended)

A small relay serves one community on one pod: a team of people and their
agents. Voltage's relay serves its developers, their Paseo daemons, and their
Sandbox agents this way. When Voltage moved the relay onto this chart in
October 2026, its database held about 9,200 events (24 MB).

| Part | Example configuration | Why |
|---|---|---|
| Relay | One pod on an arm64 node. Requests 500m CPU, 512 MiB memory, 2 GiB ephemeral storage; limits 2 CPU, 2 GiB, 10 GiB | One pod is enough at this size and keeps the git volume and huddle audio simple |
| Rollout | `maxSurge: 0`, `maxUnavailable: 1` | The git volume is ReadWriteOnce, so the old pod must release it first. Each rollout has about a minute without a relay |
| Access | `requireAuthToken`, `requireRelayMembership`, `allowNipOaAuth` | A closed community: only admitted keys connect, and agents connect through their owner's membership |
| PostgreSQL | Amazon RDS for PostgreSQL 15, `db.t4g.small`, 20 GiB gp3 growing to 40 GiB, encrypted, private, 7-day backups, deletion protection | The event store is the record; keep it managed and backed up |
| Redis | Bundled Redis subchart as a Deployment, no volume, 192 MB LRU, NetworkPolicy | Redis holds only presence, typing, and fan-out state; messages survive a restart in PostgreSQL |
| Object storage | S3 bucket with versioning, encryption, public access blocked, old versions expired after 30 days, and access only through the VPC endpoint | Media and git objects |
| Git volume | 20 GiB ReadWriteOnce PVC | Scratch space for git requests; refs and objects live in S3 |
| Pairing relay | Enabled at `/pair` on the relay's host | Device pairing without another hostname |
| Ingress | Traefik IngressRoute from `extraManifests`, TLS at Traefik, behind the cluster's network load balancer | Routes `/pair` with a per-IP connection cap and answers invite preflights |
| Migrations | `migrate.autoMigrate: true` | Each upgrade migrates at startup; snapshot the database first |
| Monitoring | ServiceMonitor for `/metrics`; CloudWatch alarms at 5 GiB free database space and 45 GiB of media | The two resources that can fill up |

Push notifications, autoscaling, the storage accounting and deletion jobs,
the inter-relay mesh, and the moderation dashboard stay off. Push and the mesh
are off by relay default.

### Infrastructure you provide

- **PostgreSQL:** an RDS instance in private subnets with its own security
  group that admits port 5432 only from the cluster's nodes. Snapshot it
  before each upgrade.
- **S3 bucket:** versioning on, server-side encryption, all public access
  blocked, noncurrent versions expire after 30 days. The bucket policy denies
  object reads and writes that do not come through the cluster's S3 VPC
  endpoint, so a leaked presigned URL does not work from outside.
- **S3 credentials:** an IAM user limited to that bucket: `ListBucket` and
  `ListBucketVersions` on the bucket; `GetObject`, `GetObjectVersion`,
  `PutObject`, `DeleteObject`, and `DeleteObjectVersion` on its objects.
- **DNS:** an alias record for the relay host to the cluster's load balancer.
  The Paseo relay shares the host at `/ws`; see
  [docs/paseo-relay.md](../../../docs/paseo-relay.md).
- **Image registry:** a repository for the relay image. Set the repository and digest in your values file.
- **Alarms:** database free storage below 5 GiB, and bucket size above your
  media budget.
- **The Secret** named by `secrets.existingSecret`. See
  [`examples/secret-sample.yaml`](examples/secret-sample.yaml). Generate the
  relay key once and keep it, with the git hook secret and the credentials,
  in your secret manager.

### Deploy

1. Provision the infrastructure above and create the Secret in namespace
   `buzz`.
2. Build the relay image from the root `Dockerfile` (target `runtime`) and
   push it. Note the commit and the digest.
3. Copy [`examples/small-relay-values.yaml`](examples/small-relay-values.yaml)
   into your GitOps repository and fill in the host, owner key, image digest,
   bucket, and region.
4. Create an Argo CD Application like
   [`examples/argocd-app.yaml`](examples/argocd-app.yaml): the chart from this
   repository at the image's commit, values from your repository. Sync it by
   hand. Without Argo CD, from a checkout of that commit:

   ```sh
   helm dependency build deploy/charts/buzz
   helm upgrade --install buzz deploy/charts/buzz -n buzz --create-namespace -f values.yaml
   ```
5. Admit people. The relay is closed, so add each member's key:

   ```sh
   kubectl -n buzz exec deploy/buzz -- buzz-admin add-member --pubkey <hex> --role member
   ```
6. Check it: `curl -H 'Accept: application/nostr+json' https://<host>/` returns
   the relay's NIP-11 document, and the pod is Ready.

### Upgrade

1. Pick the commit to deploy and the relay image digest built from it.
2. Snapshot the database. Migrations only go forward, so the snapshot is the
   way back.
3. Set the chart revision and `image.digest` together, then sync.
4. The old pod stops, the new one migrates and starts. At this size each
   migration takes well under a second; measure first on a large database.

### Back up

1. **PostgreSQL:** automated backups plus a snapshot before each upgrade.
2. **S3:** versioning keeps 30 days of overwritten and deleted objects.
3. **`BUZZ_RELAY_PRIVATE_KEY`:** the relay's identity. A new key is a new relay.
4. **The owner key:** held by the operator, outside the cluster.

The git volume and Redis hold nothing that needs a backup.

## Evaluation install

For a throwaway relay, the chart can run PostgreSQL, Redis, and MinIO in the
cluster and generate its own secrets:

```sh
helm dependency build deploy/charts/buzz
helm install buzz deploy/charts/buzz --create-namespace --namespace buzz \
  -f deploy/charts/buzz/ci/quickstart-values.yaml \
  --set relayUrl=wss://buzz.example.com \
  --set ownerPubkey=<64-char-hex-pubkey> \
  --set image.repository=<your relay image> \
  --set image.digest=<sha256:...>
```

Everything runs as one replica with no backups, and these values turn relay
membership off, so any key can connect. The generated secrets use
Helm's `lookup`, which returns nothing under `helm template`, so Argo CD would
rotate them on every sync. Never use this profile for real data.

Bundled object storage uses [Silo](https://silo.pgsty.com/download/), a
maintained MinIO fork, pinned by multi-platform digest. Before you change its
version, run the
[object-store conformance probe](../../../docs/git-on-object-storage.md#conformance-admitting-a-backend-for-a3)
against it.

## Required inputs

| Key | What | When required |
|---|---|---|
| `relayUrl` | Public `wss://` URL clients connect to | Always |
| `ownerPubkey` | 64-char lowercase hex Nostr pubkey of the relay operator | When `relay.requireRelayMembership=true` (default) |
| `secrets.existingSecret` | Name of a pre-created Secret | Any GitOps deploy |
| `externalPostgresql.url` / `externalRedis.url` / `s3.endpoint` | External service URLs, unless the Secret carries them | When the matching bundled service is off (the default) |

The chart fails at `helm install` or `helm template` with a clear message if
any of these are missing or malformed (see `templates/_validate.tpl`).

## S3 URL addressing

| `s3.addressingStyle` | Request shape | Use for |
|---|---|---|
| `path` (default) | `https://endpoint/bucket/key` | Bundled MinIO, and endpoints whose DNS does not resolve bucket subdomains |
| `virtual` | `https://bucket.endpoint/key` | AWS S3 and AWS-style providers |

The chart renders `s3.addressingStyle` as `BUZZ_S3_ADDRESSING_STYLE` and
`s3.region` as `BUZZ_S3_REGION`. The region defaults to `us-east-1`; set it to
your bucket's region. Do not put the bucket in `s3.endpoint`.

At startup the relay runs the git object-store conformance probe
(`BUZZ_GIT_CONFORMANCE_PROBE`, on by default). A probe failure stops the
process, so the pod never becomes ready against storage that cannot support
git. `/_readiness` itself tests no external dependency; see the readiness
contract below.

## Device pairing relay

`pairingRelay.enabled: true` runs the stateless NIP-AB pairing relay as its
own Deployment and Service (`buzz-pairing:5000` for the release name `buzz`),
using the relay image.
The main relay advertises `pairingRelay.url` in NIP-11. The chart does not
route it; add the route to your ingress, as the small-relay example does for
`/pair`.

## Sandbox manager key

Set `sandboxManagerPubkey` to the hex public key of the Sandbox manager that
serves this relay's owners. The relay advertises it in NIP-11 as
`sandbox_manager`. Hosted Ghost Kitchen Setup sends the owner's encrypted work-account
operations to it when the daemon has no `BUZZ_SANDBOX_MANAGER_PUBKEY`. The key
is public. Leave it empty to omit it.

## Scaling past one pod

`replicaCount > 1` requires Redis for fan-out (`redis.enabled`,
`externalRedis.url`, or `REDIS_URL` in the Secret); the chart refuses to
render without it. Git does not need shared storage: each pod can keep its
own ReadWriteOnce volume, because git state lives in object storage (see
[docs/git-on-object-storage.md](../../../docs/git-on-object-storage.md)).
Before you add pods, read the replay-protection gate in
[docs/multi-tenant-relay.md](../../../docs/multi-tenant-relay.md): NIP-98
replay protection is per pod today. Huddle audio also works only on one pod.

The optional HPA (`autoscaling.enabled`) scales on CPU and, with a
custom-metrics adapter, on `buzz_ws_connections_active` per pod. It needs
Metrics Server; the chart does not install a metrics adapter.

## Migrations

Migrations are embedded in the relay and run at startup when
`migrate.autoMigrate` is true (the default). Replicas serialize them with a
PostgreSQL advisory lock. To run them separately, set
`migrate.autoMigrate=false` and run `buzz-admin migrate` against the database
before every install or upgrade; readiness does not check schema freshness.
Schema rules are in [docs/database.md](../../../docs/database.md).

## Optional jobs

Both are off by default and off at Voltage.

- `storageAccounting.enabled` adds a CronJob that runs
  `buzz-admin storage-snapshot` against the bucket and stores a snapshot the
  relay reports as storage metrics. See
  [docs/storage-accounting.md](../../../docs/storage-accounting.md).
- `operatorJobs.deletionDrain` adds a CronJob for
  `buzz-admin deletions drain`, which executes approved whole-community
  deletions. It gets only the database, Redis, and S3 settings, no relay key.

## Pod labels

Every pod the chart renders carries a chart-owned
`tags.datadoghq.com/version` label: `image.tag` when set, otherwise
`image.digest`, otherwise the chart's `appVersion`. A value for that label in
`podLabels` is ignored; other labels pass through.

## Development

```sh
cd deploy/charts/buzz
helm dependency build .

# Render every fixture and example
for f in ci/*-values.yaml tests/fixtures/*-values.yaml examples/*-values.yaml; do
  helm template buzz . -f "$f" >/dev/null && echo "ok: $f"
done

helm plugin install https://github.com/helm-unittest/helm-unittest
helm unittest .
ct lint --config ../../../ct.yaml --charts .
```

CI (`.github/workflows/helm-chart.yml`) runs the same checks on every change
to the chart.

## Reference: relay contracts

These describe relay behavior that the chart's probes and metrics depend on.

### Early-startup telemetry contract

`buzz_process_lifecycle` JSON records are the authoritative history for the
fixed phases `crypto_init`, `tracing_init`, `config_load`, `key_load`, and
`metrics_bind`, plus the aggregate `process_telemetry` result. They use bounded
status/reason values and never contain raw configuration, keys, URLs, or errors.
These phases intentionally do not emit metrics. Most run before the Prometheus
exporter exists, and one uniform log-only contract preserves every phase's real
event time and failure without assigning an eventual scrape time to earlier work.

Startup work **after** `metrics_bind` (database connect through public listener
bind) runs with a live recorder, so each step logs `Startup phase started` and
`Startup phase finished` (`phase`, `elapsed_ms`, and `status` =
`succeeded`/`degraded`/`failed`, the same values lifecycle records use) and sets
two gauges labelled `phase`:

- `buzz_startup_phase_current` is `1` while the step runs and `0` once it ends.
  A pod that has not opened its health port shows the step it is stuck on.
- `buzz_startup_phase_seconds` is the finished step's duration.

`degraded` means the step hit a non-fatal error and startup continued — for
example, some large channel rosters failed reconciliation or a NIP-FI issuer
did not warm. `failed` means startup aborted inside the step.

These are gauges, not counters, because each value is written once per boot
and a monotonic-counter scrape drops a series' first sample. Each is written
once, so it ages out after the gauge idle timeout: the `idle_timeout_secs`
field of the `Prometheus metrics exporter started` log (2700 s with default
intervals). A step that runs longer than that timeout loses its `_current`
series, so a pod stuck that long shows no current step. The `phase` values are
the closed `StartupStep` vocabulary in `crates/buzz-relay/src/startup_steps.rs`;
they never reuse an early lifecycle phase name.

### Readiness contract

**`/_readiness` reports local process lifecycle only.** It performs no
Postgres, Redis, or deletion-catalog I/O: `shutting_down` returns 503, and any
other state returns 200. Shared dependencies are shared by every replica, so
gating the probe on them removed the whole deployment from the load balancer at
once and left a reconnect burst with nowhere to land. There is no separate
"starting" state — the health listener does not bind until the database,
migrations, Redis, and pub/sub are up, so a process that can answer has booted.
With `BUZZ_NIP_FI_COMMUNITY_SOURCE=database` and a mode other than `off`, the
first NIP-FI binding snapshot also loads before any listener binds (startup
phase `nip_fi_snapshot_load`); a failed load exits the process, so a pod never
reports ready without one. Later refresh failures do not affect readiness —
watch `buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds` instead. The
source's env vars (`BUZZ_NIP_FI_COMMUNITY_SOURCE`,
`BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS`, `BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS`,
`BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX`, `BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT`)
are described in [NIP-FI](../../../docs/nips/NIP-FI.md); Voltage does not enable NIP-FI.

Shared-dependency health moved to **`/_status`** on the same private health
listener, under a `dependencies` object carrying the `postgres`, `redis`,
`deletion_catalog`, and aggregate `reason` fields the readiness body used to
return. Do not wire `/_status` to a Kubernetes probe.

**`/_status` is a cached read.** It performs no Postgres, Redis, or
deletion-catalog I/O of its own. One background loop per pod evaluates the
three dependencies **every 30 seconds**, awaiting each evaluation before taking
the next tick, so a pod never has more than one evaluation in flight no matter
how often — or how rarely — the endpoint is read. The loop publishes the
dependency metrics below and caches the report `/_status` serves. Its first
cycle runs at startup, and each evaluation is bounded by a two-second budget.

Every `dependencies` object therefore states how old its report is:

| Field | Meaning |
|-------|---------|
| `sample: "not_yet_sampled"` | the first cycle has not completed; no `postgres`/`redis`/`deletion_catalog`/`reason` fields are present, because there is no observation to report |
| `sample: "fresh"` | the report is at most two cadences (60s) old |
| `sample: "stale"` | the report outlived two cadences, so the sampler missed at least one cycle — read the verdict as history, not as current state |
| `sample_age_seconds` | age of the report at request time (absent when `not_yet_sampled`) |
| `sample_interval_seconds` | the sampling cadence, `30` |

Polling `/_status` more often than the cadence returns the same cached report;
it does not make the data fresher and adds no dependency load.

### Readiness telemetry contract

Only requests served by the private health listener (`BUZZ_HEALTH_PORT`) emit
rollout telemetry. The compatibility `/_readiness` route on the public app
listener returns the same lifecycle answer but does not change these metrics.

| Metric | Type | Labels | Source |
|--------|------|--------|--------|
| `buzz_readiness_checks_total` | counter | `reason` ∈ {`ready`, `shutting_down`} | `/_readiness` |
| `buzz_readiness_state` | gauge | `check="overall"`; latest private probe observation, 1 ready or 0 shutting down | `/_readiness` |
| `buzz_readiness_dependency_checks_total` | counter | `dependency`, typed bounded `outcome` | dependency sampler |
| `buzz_readiness_check_duration_seconds` | histogram | `check` only | dependency sampler |
| `buzz_readiness_dependency_sample_completed_timestamp_seconds` | gauge | none; Unix time the cached report completed | completion publisher |

The three dependency families keep their `buzz_readiness_*` names for dashboard
continuity, but nothing about them is request-driven any more: the 30-second
sampler publishes them whether or not anyone reads `/_status`, so a quiet
endpoint no longer produces a flat dashboard during the outage it exists to
explain.

`buzz_readiness_dependency_sample_completed_timestamp_seconds` carries **when
the cached report completed**, in Unix seconds. The relay sampler is the only
owner allowed to advance that epoch, and it writes it immediately after the
cache is replaced. A separate bounded publisher re-emits the stored epoch often
enough to survive local gauge idle-timeout; republishing never advances the
timestamp. If a republish races a newer completion, one scrape can briefly see
the older epoch, but the republish path verifies after writing and repairs to the
newer stored epoch before that republish call returns. So the value stands still
when sampling stops, and the time elapsed since it was written is whatever the
reader computes at read time.

Following the `buzz_storage_sweep_age_seconds` convention, the series is not
emitted until the first sample completes: its absence means "not yet sampled",
not "fresh".

That is the whole server-side contract. Freshness alerting is built from this
gauge in the monitoring provider, and the monitor query, thresholds, and
per-pod tag grouping belong with the deployment's monitor configuration rather
than in this chart — they depend on the provider's query grammar and on the
tags its agent attaches, neither of which this repo owns.

Two properties of the neighboring families are worth knowing when building
that alerting. `buzz_readiness_dependency_checks_total` and
`buzz_readiness_check_duration_seconds` are cumulative, so a sampler that stops
leaves their last values exported and scraped indefinitely: those series stay
present and flat rather than disappearing. And per-report freshness for a human
reading a single pod is already on the `sample`, `sample_age_seconds`, and
`sample_interval_seconds` fields of `/_status` above.

The schema has a ceiling of 87 raw Prometheus series per pod: 2 probe reasons,
11 valid dependency/outcome pairs, 72 histogram series, and 2 gauges (overall lifecycle + completion timestamp). Do not
add pod, ReplicaSet, version, rollout, error text, SQL, URL, tenant, user,
community, pubkey, header, query, or other request-controlled labels. A
readiness probe records no dependency attempt or latency sample at all.
The readiness gauge is not a monotonic lifecycle mirror: shutdown changes the
authoritative lifecycle flag, and the next private readiness probe observes and
publishes that state.

### Community admission telemetry

| Metric | Type | Labels |
|--------|------|--------|
| `buzz_community_admission_checks_total` | counter | `outcome` ∈ {`active`, `inactive`, `check_error`} |

Counts the durable community-active check run before a socket is admitted.
Admission is fail-closed: only `active` serves. `inactive` (a confirmed
archival answer) and `check_error` (the lookup itself failed, so the tenant
lifecycle is unknown) both refuse the socket before any AUTH or REQ frame is
read; the client sees an ordinary dial failure and retries. The two outcomes
stay distinct so a rise in `check_error` reads as database pressure rather than
archival. `outcome` is the only dimension — community and error text are
request-controlled and must never become labels.

### Operation-aware database pool acquisition contract

The operation-aware families separate four questions: when an operation asked
for a connection, who is waiting now, how completed/abandoned attempts ended,
and how long checkout waits took.
Outcome remains on the terminal counter for historical deployment comparison;
it is intentionally absent from the expensive duration histogram.

These families cover the explicitly routed deployment-critical operations
listed below; they are not a count of every SQLx checkout in Ghost Kitchen. In
particular, a zero operation waiter does not prove that the shared SQLx pool
has no uninstrumented waiter. Interpret it beside the pool active, idle, and
maximum gauges when diagnosing total capacity pressure.

| Metric | Type | Labels |
|--------|------|--------|
| `buzz_db_pool_acquire_started_total` | counter | `pool_role`, `operation` |
| `buzz_db_pool_acquire_duration_seconds` | histogram | `pool_role`, `operation` |
| `buzz_db_pool_acquire_attempts_total` | counter | `pool_role`, `operation`, `outcome` |
| `buzz_db_pool_waiters` | gauge | `pool_role`, `operation`; tracked operations only, periodically refreshed including zero |

Outcomes are `success`, `timeout`, `error`, and `cancelled`. Operations are
`bootstrap`, `readiness`, `tenant_resolution`, `authentication`,
`authorization`, `subscription_history`, `event_write`, and `maintenance`.
Only the following twelve pairs are valid:

```text
writer/bootstrap                 reader/bootstrap
writer/readiness
writer/tenant_resolution
writer/authentication
writer/authorization             reader/authorization
writer/subscription_history      reader/subscription_history
writer/event_write
writer/maintenance               reader/maintenance
```

Nine finite checkout buckets plus `+Inf`, sum, and count yield 12 histogram
series per valid pair. The new contract therefore has a hard ceiling of 216
raw Prometheus series per pod: `12 × (1 + 12 + 4 + 1)`. The two legacy acquisition
families remain temporarily for dashboard compatibility and are not part of
that new-family budget. No `other` operation or request-controlled/sensitive
label is valid.

### Writer connection setup contract

Writer connection setup is separate from checkout. At boot, SQLx constructs
the writer pool and creates its minimum physical connections. Later it may
create more when the pool grows or replaces a broken or expired connection.
Every connected writer session must install the created-at floor, install the
session timeouts, verify READ COMMITTED isolation, and reach `ready` before SQLx
can give it to a caller.

| Metric | Type | Labels |
|--------|------|--------|
| `buzz_db_connection_step_started_total` | counter | `pool_role`, `step` |
| `buzz_db_connection_step_duration_seconds` | histogram | `pool_role`, `step` |
| `buzz_db_connection_step_attempts_total` | counter | `pool_role`, `step`, `outcome` |

The fixed steps are `writer_pool`, `physical_connect`, `created_at_floor`,
`session_timeouts`, `isolation`, and `ready`. Measurable phases emit start,
duration, and terminal evidence. `physical_connect` and `ready` are success
milestones: SQLx 0.9 exposes `after_connect` only after DNS, network, TLS, and
authentication finish, so Ghost Kitchen does not invent separate timings for those
internal phases. Raw connect failures before `after_connect` are classified on
the aggregate `writer_pool` phase during initial construction. Outcomes are
`succeeded`, `failed`, `timed_out`, and `cancelled` where valid.

For a measurable phase on one pod, subtract all terminal outcomes from its
start counter to derive the number of attempts currently in progress. The
session phases run in order, so a later phase start also proves the earlier
phases succeeded for that attempt.

Four start counters, four 13-series histograms, and fifteen terminal counters
create a hard ceiling of 71 raw Prometheus series per pod. Connection ordinals,
database URLs, hosts, usernames, SQL, and raw errors are forbidden as metric
labels.

When audit logging is enabled, the `buzz_db_connection_*` metric totals combine
the main writer pool and the separate audit writer pool.

### Physical database pool utilization and configuration contract

Every physical Postgres pool the relay owns reports current utilization,
capacity, and configuration under role-labelled families. The role vocabulary
is closed — `writer`, `reader`, `audit`, `search` — and all four roles are always
present, so a series never appears or disappears when an optional pool is
enabled or disabled. An unconfigured optional pool reports
`buzz_db_pool_configured` `0` with zero utilization and capacity rather than
going missing.

| Metric | Type | Labels |
|--------|------|--------|
| `buzz_db_pool_connections` | gauge | `pool_role`, `state` |
| `buzz_db_pool_max_connections` | gauge | `pool_role` |
| `buzz_db_pool_configured` | gauge | `pool_role`; `1` configured, `0` not configured |

States are `idle` and `active`; their sum is the pool's current size.
`buzz_db_pool_max_connections` reports capacity separately, so summing the
connections family counts each current connection exactly once. The three
families are fixed at 16 raw Prometheus series per pod (`4 × 2` current
utilization plus `4` maximum capacity plus `4` configured). The `audit` and
`search` roles are statistics-only: pool ownership, capacities, timeouts, and
query routing are unchanged, and these roles emit no acquisition telemetry.

The pre-existing unlabelled `buzz_db_pool_*` (writer) and `buzz_db_read_pool_*`
(reader) gauges are still exported unchanged for dashboard compatibility. The
reader family remains absent when no read replica is configured; use
`buzz_db_pool_configured{pool_role="reader"}` for the explicit signal.

Pool sizing and the aggregate connection budget across all four roles remain
deployment configuration concerns. The relay does not enforce a combined
connection ceiling.

The reader pool keeps a warm floor of one fifth of its maximum (at least one)
established connections per relay pod, so standing reader connections are
that floor times the pod count; size the replica's `max_connections` for it.
Each routed read proves the replica is caught up before serving from it. A
proof that does not answer within 1s falls back to the writer, counted as
`buzz_db_route_decision{decision="writer",reason="reader_proof_timeout"}`.
A sustained rise in that series means the replica is reachable but not
answering, for example during a failover. Every connection returned to the
reader pool passes a release check first. A connection is closed instead of
returned, and the pool dials a replacement, when the check does not answer
within 5s (`reason="timeout"`), fails (`error`), or finds a transaction still
open (`open_transaction`). Each close increments
`buzz_db_reader_release_closed_total{reason}`, a counter with those three
series. A rise in `timeout` means reader sockets stopped answering.

### Relay Pod extensions

The chart exposes narrow extension points for init containers, volumes, relay
volume mounts, and image command/argument overrides. `extraManifests` creates
independent Kubernetes resources but cannot modify the chart-managed relay
Deployment. These extension values insert fields into that Deployment, avoiding
duplication of its environment, probes, security context, secrets, and
chart-owned volumes.

For example, an init container can copy a wrapper binary into a shared volume
and make that wrapper the relay entrypoint:

```yaml
extraInitContainers:
  - name: install-wrapper
    image: example.com/wrapper-init:v1
    args: [/opt/wrapper/wrapper]
    securityContext:
      runAsNonRoot: true
      runAsUser: 65532
      runAsGroup: 65532
      allowPrivilegeEscalation: false
      capabilities:
        drop: [ALL]
    resources:
      requests:
        cpu: 10m
        memory: 16Mi
    volumeMounts:
      - name: wrapper
        mountPath: /opt/wrapper

extraVolumes:
  - name: wrapper
    emptyDir: {}

relay:
  command: [/opt/wrapper/wrapper]
  args: [/usr/local/bin/buzz-relay]
  extraVolumeMounts:
    - name: wrapper
      mountPath: /opt/wrapper
```

These values are raw Kubernetes fragments rendered with `toYaml`, not `tpl`.
The chart does not validate cross-field relationships: extension names must not
collide with chart-owned containers or volumes, mounts must reference existing
volumes, and each init container must define an appropriate security context
and resources. Empty `relay.command` and `relay.args` arrays preserve the image
defaults; non-empty values override its entrypoint and arguments respectively.

### Restricted PSA, warm Sandbox pool, and bare Git mirror

The chart sets `automountServiceAccountToken: false` on the relay, pairing-relay,
and quickstart MinIO pods, and applies restricted Pod Security Admission
(`runAsNonRoot: true`, `allowPrivilegeEscalation: false`, `capabilities.drop: [ALL]`,
`seccompProfile.type: RuntimeDefault`) with resource bounds to quickstart MinIO
and its init Job. Validate restricted-PSA handoffs locally with
[deploy/local/k3d-e2e/README.md](../../local/k3d-e2e/README.md).

Two optional fast-boot resources are disabled by default in [`values.yaml`](values.yaml):

- **`.Values.warmPool`** (`templates/warm-pool.yaml`): renders a `SandboxTemplate`
  and `SandboxWarmPool` (`extensions.agents.x-k8s.io/v1alpha1`) with restricted
  security contexts, `toolIsolation: true` (agent UID `10001`, tools UID `10002`,
  `fsGroup: 10001`, `fsGroupChangePolicy: OnRootMismatch`), and optional
  `gitMirrorClaim`. Requires a digest-pinned `warmPool.image` when enabled.
- **`.Values.gitMirror`** (`templates/git-mirror.yaml`): renders a
  `PersistentVolumeClaim` (`ReadWriteMany`, default `20Gi`) and a `CronJob`
  (default `*/5 * * * *`, `runAsUser: 10001`, `readOnlyRootFilesystem: true`)
  that mirrors bare Git repositories listed in `gitMirror.repositories` into
  `/var/lib/buzz-git-mirror`. Mount that PVC read-only exclusively on `agent`
  via `pod_options.git_mirror_claim` or `warmPool.gitMirrorClaim`.
