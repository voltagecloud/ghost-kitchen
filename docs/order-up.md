# Ghost Kitchen with Order Up

Use `ghost-kitchen` as the Order Up target ID and `voltagecloud/ghost-kitchen`
as the GitHub repository. The [registry example](../deploy/order-up/projects.example.toml)
identifies the project. The [stage manifest](../.order-up.toml) defines the checks.

## Direct Ghost Kitchen and Order Up job flow

Order Up can launch and stop isolated Ghost Kitchen Sandboxes directly through
`buzz-sandbox-reaper serve` and receive job telemetry over direct HTTP.
This path bypasses `<!-- order-up-bind -->`, `Op::JobBind`, `job-bind-*` Secrets,
mention-launch, and the in-cluster `buzz-job-receiver` sidecar when the start
request includes an ingest URL. The bind path remains supported, and grant-only
jobs still need a NIP-JE receiver such as `buzz-job-receiver serve` to
acknowledge their events.
The start request selects the telemetry transport. With `ingest_url` and
`ingest_token`, `buzz-acp` posts over HTTP only. With only `owner` and `grant`,
it publishes signed [NIP-JE](nips/NIP-JE.md) events through the relay.
The relay path is not a runtime fallback: failed HTTP deliveries are kept and
retried over HTTP. See the
[architecture overview](architecture-overview.md#job-telemetry-is-chosen-at-start-not-on-failure).

```mermaid
flowchart LR
    OU["Order Up controller"]
    REAPER["buzz-sandbox-reaper serve"]
    INGEST["Order Up POST /api/v1/job-events"]
    RELAY["Nostr relay (NIP-JE, grant-only jobs)"]

    subgraph POD["Kubernetes Sandbox Pod (fsGroup 10001, OnRootMismatch)"]
        AGENT["agent container (UID 10001, HOME=/home/agent-provider) - buzz-acp, profile.py, job-git.py"]
        TOOLS["tools native sidecar (UID 10002, HOME=/home/agent) - buzz-tools-bridge, build shells"]
        WS["/home/agent (shared emptyDir, umask 002)"]
        SOCK["/run/buzz-tools/tools.sock (1Mi Memory)"]
        OBS["/run/buzz-observations (RW) / /run/buzz-tools-observations (RO)"]
        PRIV["agent-only: /run/buzz-job (4Mi Memory), /run/buzz-profile (0400), /run/buzz-job-ingest/token (0400), /var/lib/buzz-git-mirror (RO)"]
    end

    OU -->|"POST /v1/jobs/start and /v1/jobs/stop (Bearer token)"| REAPER
    REAPER -->|"Creates Sandbox + buzz-job-ingest Secret"| POD
    AGENT <-->|"RO socket mount"| SOCK
    TOOLS <-->|"RW socket mount"| SOCK
    AGENT <--> WS
    TOOLS <--> WS
    TOOLS -->|"submit.sock (512B frame)"| OBS
    OBS --> AGENT
    PRIV --> AGENT
    AGENT -->|"Direct HTTP batch POST (Bearer /run/buzz-job-ingest/token)"| INGEST
    AGENT -.->|"Only when the start request has no ingest URL"| RELAY
```

### Hosted worker pickup

A single-agent Paseo session can miss the ephemeral `turn_started` frame.
The worker repeats `triggeringEventIds` on encrypted `turn_liveness` frames.
The bridge binds a pending prompt only when the expected agent signs a frame
for the same channel and prompt ID. Later heartbeats keep the bound turn alive.
An older worker without those IDs can still refresh an already bound turn.

Deploy both the worker and the Paseo bridge to enable recovery.
If pickup stays unconfirmed, check the original Buzz thread before resending.
The worker may still be running. A heartbeat confirms pickup only.
It cannot attest to a completed review or replace a verdict.

### Direct control API and telemetry

- Configure `buzz-sandbox-reaper serve` with `--jobs-listen` (`BUZZ_SANDBOX_JOBS_LISTEN`)
  and `--jobs-token-file` (`BUZZ_SANDBOX_JOBS_TOKEN_FILE`).
- Startup fails closed if the token file is missing, empty, or broader than mode
  `0400`, `0440`, or `0600`.
- Every request authenticates with a Bearer token checked by constant-time SHA-256
  digest and length comparison.
- `POST /v1/jobs/start` enforces `tool_isolation: true` and `enable_subagents: false`,
  strips untrusted `BUZZ_JOB_EVENT_*` and reserved keys from caller `env`, and starts
  the Sandbox in one atomic call. This disables headless Kubernetes claims.
  To resume an abruptly lost or ended job Sandbox on the same
  `(channel_id, thread_root)`, pass an optional `recovery` object
  (`{"mode":"checkpoint"}` or `{"mode":"fresh"}`, with optional `ended_before`
  and `unless_stopped`). The provider enforces the same identity, generation,
  journal-pin, and verified-checkpoint checks as mention recovery.
- **In-flight checkpoint recovery (rollout, rollback, and wire contract):**
  - **Controller dependency:** Older Order Up controllers remain wire-compatible
    (`recovery` and `checkpoint_source` omitted). To automatically recover an
    abruptly lost coding Sandbox across Order Up attempts via
    `POST /v1/jobs/start`, the Order Up controller (`tee8z/order-up` #414) waits
    for the reaper tombstone (with a verified `checkpoint` key) and sends
    `recovery: {"mode":"checkpoint"}` plus top-level `checkpoint_source`
    naming the prior attempt's `session`, `attempt`, and `checkpoint_key` while
    binding `job_events.scope` and `job_events.ingest_token` to the immediate
    next attempt (`attempt = prior + 1`, distinct `session` and token). The
    manager and Kubernetes provider verify the prior full journal binding
    (namespace, owner, relay, channel, thread, agent, scope, transport, and
    isolation mode) against the ended Sandbox tombstone and exact checkpoint
    key, keeping the new attempt's journal binding and `0400` ingest Secret
    distinct. Same-scope recovery (without `checkpoint_source`) and owner
    mention recovery on the thread remain unchanged.
  - **Hosted bridge checkpoint retry (`buzz acp-bridge`):** Hosted launches keep
    the existing first control line (`<!-- order-up-bind:<32-lowercase-hex> -->`).
    Only on a verified direct checkpoint retry, the exact second line is
    `<!-- order-up-checkpoint-v1 -->` before the worker header (it carries no
    routing authority). Before signing, `acp-bridge` strips both control lines
    (never forwarding them to the signed event or replay text), validates
    single-agent mode and no conflicting session thread, and POSTs
    `{"op":"resolve_checkpoint","nonce":...,"agent":...,"channel_id":...}` to
    the authenticated loopback `ORDER_UP_JOB_BIND_URL`. Only a matching
    unexpired direct checkpoint reservation returns HTTP 200
    `{"thread_root":"<64 lowercase hex>"}` without consuming the nonce or
    starting a job. The bridge signs a kind-9 reply on that root, executes the
    existing final bind callback with the signed root (which consumes the nonce
    once and starts the recovered Sandbox) before relay submit, and fails
    closed on any error or mismatch without publishing or silently starting
    fresh. Follow-up prompts and cancellation in that hosted session target the
    resolved thread root.
  - **Exact wire examples:**

    `POST /v1/jobs/start` (cross-attempt direct checkpoint retry):
    ```json
    {
      "developer": "dev",
      "agent_pubkey": "<64-lowercase-hex>",
      "channel_id": "11111111-2222-3333-4444-555555555555",
      "thread_root": "<64-lowercase-hex-prior-thread-root>",
      "recovery": { "mode": "checkpoint" },
      "checkpoint_source": {
        "session": "session-1",
        "attempt": "1",
        "checkpoint_key": "dev/<prior-gen>/<uuid>.tar.gz"
      },
      "job_events": {
        "scope": {
          "kitchen": "kitchen-1",
          "run": "run-1",
          "session": "session-2",
          "attempt": "2",
          "project": "ghost-kitchen"
        },
        "repository": "voltagecloud/ghost-kitchen",
        "ingest_url": "http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events",
        "ingest_token": "<fresh-attempt-2-bearer-token>"
      }
    }
    ```

    Hosted prompt prefix (checkpoint retry only):
    ```text
    <!-- order-up-bind:<32-lowercase-hex-nonce> -->
    <!-- order-up-checkpoint-v1 -->
    [order-up-worker run=... role=implement]
    ```

    Loopback `POST $ORDER_UP_JOB_BIND_URL` (pre-sign resolution, non-consuming):
    ```json
    // Request (headers: x-order-up-local: 1, Authorization: Bearer <token>)
    {
      "op": "resolve_checkpoint",
      "nonce": "<32-lowercase-hex-nonce>",
      "agent": "<64-lowercase-hex-agent-pubkey>",
      "channel_id": "11111111-2222-3333-4444-555555555555"
    }
    // Response (HTTP 200)
    {
      "thread_root": "<64-lowercase-hex-prior-thread-root>"
    }
    ```

    Loopback `POST $ORDER_UP_JOB_BIND_URL` (final bind before relay submit, consumes nonce once):
    ```json
    // Request (headers: x-order-up-local: 1, Authorization: Bearer <token>)
    {
      "nonce": "<32-lowercase-hex-nonce>",
      "agent": "<64-lowercase-hex-agent-pubkey>",
      "channel_id": "11111111-2222-3333-4444-555555555555",
      "thread_root": "<64-lowercase-hex-prior-thread-root>"
    }
    // Response (HTTP 200)
    { "ok": true }
    ```

  - **Rollout order:** (1) Deploy the updated `buzz-agent` image containing
    `checkpoint.py` (`--intermediate`, `--if-changed-from`) and `buzz-acp`
    (`BUZZ_ACP_CHECKPOINT_IN_TURN_SECS`, default 180s). (2) Deploy the updated
    `buzz-sandbox-reaper` image (accepting `recovery` and `checkpoint_source`
    on `POST /v1/jobs/start`) and the updated `buzz-cli` / Paseo daemon image
    (`buzz acp-bridge` handling `<!-- order-up-checkpoint-v1 -->` and
    `resolve_checkpoint`). (3) Enable direct checkpoint retries in the Order Up
    controller (`tee8z/order-up` #414). No IAM, S3 bucket, or Kubernetes CRD
    changes are required.
  - **Rollback:** (1) Disable direct checkpoint retries in the Order Up
    controller first so no new `checkpoint_source` or
    `<!-- order-up-checkpoint-v1 -->` launches are emitted. (2) Optionally set
    `BUZZ_ACP_CHECKPOINT_IN_TURN_SECS=0` in launch `env` (or roll back the
    `buzz-agent` image) to disable in-turn intermediate saves while keeping
    stop and idle-turn checkpoints intact. (3) Roll back `buzz-sandbox-reaper`
    and `buzz-cli` / Paseo daemon after in-flight checkpoint retries settle.
    Old and ordinary launches remain wire-compatible across both directions,
    and uploaded intermediate archives remain standard checkpoints readable by
    older `buzz-agent` images.
  - **Limitations:** Edits made after the last verified intermediate save (up
    to `BUZZ_ACP_CHECKPOINT_IN_TURN_SECS`, default 3 minutes) or while a secret
    scan or workspace mutation blocks saving are not in S3. Uncommitted edits
    are never pushed to GitHub branches as a recovery mechanism. When a Pod
    exits non-zero while still present on a node (`State::Failed`) with only a
    `listed` checkpoint, the reaper retains the existing 24-hour hold unless
    the Sandbox is stopped/deleted or confirmed `Lost`.
- A managed job can [delegate to Buzz workers](recovery-and-worker-delegation.md#delegating-to-workers-from-a-coder) (tools: [swarm-routing](swarm-routing.md#delegation-from-a-coder))
  through the `buzz-swarm` MCP server. Workers run in separate threads in the
  same channel. The parent keeps the job checkout, reporting credentials and
  responsibility for the final result.
- When `job_events.ingest_url` and `job_events.ingest_token` are provided, the
  provider creates an immutable, Sandbox-owned Secret (`buzz-job-ingest-<generation>`)
  and mounts it mode `0400` at `/run/buzz-job-ingest/token` on `agent` only.
- `POST /v1/jobs/stop` stops a Sandbox by `sandbox_name` or `(channel_id, thread_root)`
  scoped to `developer`.
- `buzz-acp` posts batched JSON observations to `BUZZ_JOB_EVENT_INGEST_URL` (Order Up
  `POST /api/v1/job-events`) with exponential backoff and shutdown drain.
- New pull requests from `job-git.py` remain drafts (`draft=True`). When
  `BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION=1` is set by the controller, `job-git.py` can
  also update an existing open PR that matches the assigned branch, base, repository,
  and bot account.
- `job-git.py` can also serve read-only source snapshots (`buzz-job-git source ID DIR`)
  for operator-approved repository and exact commit pairs, or same-repository pull
  requests pinned to number, head and base branch, as well as dynamic pinned
  read-only PR imports (`buzz-job-git source-pr NUMBER DIR [--expected-sha SHA]`)
  within the job's assigned target repository. Static sources use the optional
  `sources` map in `job-repositories.json`; absent means denied. See
  `voltage/images/buzz-agent/README.md`.

### Preserved failure diagnostics and Order Up controller follow-up

When a Sandbox Pod crashes, is evicted, or disappears before `pod_failure_watch`
scans it, `buzz-sandbox-reaper reconcile` persists bounded (<= 1024 B),
sanitized v1 JSON diagnostics in `sandbox.voltage.cloud/failure-diagnostics` on
the failed Sandbox tombstone (`ended-reason` in `failed`, `binding-failed`,
`lost`) before the Sandbox is suspended and the Pod is deleted. See
[Failure diagnostics](remote-agents.md#sandbox-lifecycle) for the full schema.

In-repo delivery paths:

1. **Sandbox tombstone annotation (`sandbox.voltage.cloud/failure-diagnostics`):**
   stored directly on the Sandbox object that Order Up already inspects via
   `sandbox.voltage.cloud/job-session-id` and `sandbox.voltage.cloud/ended-reason`.
2. **Signed Buzz thread notice (`buzz-sandbox-failed`):** `pod_failure_watch`
   reads the validated annotation after Pod cleanup and surfaces the bounded
   summary in both the kind-9 message body and the signed
   `["buzz-sandbox-failed", <sandbox>, <detail>]` tag (forwarded to the caller
   by `buzz acp-bridge`), falling back to `"failed"` / `"binding-failed"` /
   `"pod lost"` for legacy or missing data.

**Follow-up needed in the separate Order Up controller (`order-up-server`):**

- When reconciling a failed/lost worker Sandbox matched by
  `sandbox.voltage.cloud/job-session-id`, read and validate
  `sandbox.voltage.cloud/failure-diagnostics` (`version == 1`, `generation`
  matching `sandbox.voltage.cloud/generation`, and `pod_uid` matching
  `sandbox.voltage.cloud/initial-pod-uid` when present), keeping fallback to
  `ended-reason` when absent or malformed.
- Record `pod_phase`, `pod_reason` (e.g. `Evicted`), `containers` (both `agent`
  and `tools` termination `reason`, `exit_code`, `signal`, `finished_at`, or
  fatal `waiting` state), `resources.limits`, and `resources.usage` (when
  present) in run attempt diagnostics without inferring `OOMKilled` from exit
  `137` or presenting `resources.limits` as observed usage.
- Under current `buzz-sandbox-reaper` RBAC (no `metrics.k8s.io` or kubelet
  stats access), `resources.usage` is omitted (`None`). Capturing live or peak
  memory/CPU/ephemeral-storage usage requires a separate approved metrics
  source with explicit RBAC and unit/timestamp provenance.

### UID 10001 vs UID 10002 isolation invariants

All UID, GID, mount, and socket constants come from `buzz_sdk::isolation`
(`crates/buzz-sdk/src/isolation.rs`).

| Resource or setting | `agent` container (UID `10001`) | `tools` container (UID `10002`) |
| --- | --- | --- |
| Identity and `HOME` | UID `10001`, GID `10001`, `HOME=/home/agent-provider`, `umask 002` for shared writes | UID `10002`, GID `10002`, supplemental `fsGroup` `10001` (`OnRootMismatch`), `HOME=/home/agent` |
| Shared workspace (`/home/agent`) | Read-write `emptyDir` | Read-write `emptyDir` |
| Provider home & credentials (`/home/agent-provider`) | Read-write `2Gi` `emptyDir`; `buzz_env.py` writes `0700`/`0600` files under `.config/buzz-agent` | Not mounted |
| Shadowed login dirs (`/home/agent/.{codex,claude,gemini}`) | Read-write `64Mi` `emptyDir` per directory | Not mounted (sees only shared workspace) |
| Tools bridge socket (`/run/buzz-tools`) | Read-only `1Mi` Memory `emptyDir` | Read-write `1Mi` Memory `emptyDir` (`tools.sock`, mode `0660`) |
| Job journal (`/run/buzz-job`) | Read-write `4Mi` Memory `emptyDir`; `buzz-acp` auto-creates `0700` `private/` | Not mounted |
| Job observations (`submit.sock`) | Read-write `1Mi` Memory `emptyDir` at `/run/buzz-observations` | Read-only at `/run/buzz-tools-observations` (native sidecar) |
| Projected profile Secret (`/run/buzz-profile/profile.json`) | Read-only mode `0400` Secret (`pod_options.profile_secret_name`, zero `aws` CLI fork) | Not mounted |
| Direct ingest token (`/run/buzz-job-ingest/token`) | Read-only mode `0400` owner-referenced Secret (`BUZZ_JOB_EVENT_INGEST_TOKEN_FILE`) | Not mounted |
| Cluster bare Git mirror (`/var/lib/buzz-git-mirror`) | Read-only PVC (`pod_options.git_mirror_claim`, `BUZZ_GIT_MIRROR_DIR`) | Not mounted |
| Launch Secret (`envFrom`) | Mounted | Not mounted; explicit non-secret `env` only |

### Fast-boot and local restricted-PSA validation

- **Projected profile Secret:** Set `pod_options.profile_secret_name` so `profile.py`
  reads `/run/buzz-profile/profile.json` directly without spawning the AWS CLI.
- **Consolidated boot:** On profile-backed Sandboxes, `profile.py` applies
  `tool-isolation.py` in-process instead of starting a second Python interpreter.
- **Cluster bare Git mirror and warm pool:** Enable `.Values.gitMirror` (PVC + sync
  `CronJob`) and `.Values.warmPool` (`SandboxTemplate` + `SandboxWarmPool`) in the
  [Helm chart](../deploy/charts/buzz/values.yaml), and pass `pod_options.git_mirror_claim`
  to prefetch deltas before GitHub fetch.
- **Local end-to-end validation:**
  - Run `bash deploy/local/k3d-e2e/run.sh` to validate restricted Pod Security
    Admission (`pod-security.kubernetes.io/enforce=restricted`), `fsGroup`
    `02700` grant storage, and UID `10001`/`10002` isolation on a disposable
    `k3d` cluster. See [deploy/local/k3d-e2e/README.md](../deploy/local/k3d-e2e/README.md).
  - Run `bash deploy/local/k3d-e2e/handoffs/run-handoffs.sh` to validate the
    full Paseo Personal Assistant wiring: loopback `ORDER_UP_JOB_BIND_URL`,
    `PASEO_HOST` + `PASEO_PASSWORD` wakeups (with `PASEO_HOME` unset on
    `order-up-server`), read-only PR reviews (`kind="review"`),
    `sandbox.voltage.cloud/job-session-id` fast crash detection, question
    escalation, and lead-coder `buzz-swarm` coordination. See
    [deploy/local/k3d-e2e/handoffs/README.md](../deploy/local/k3d-e2e/handoffs/README.md).

## Try a local kitchen

Run the [minimal k3d observation example](../deploy/local/k3d-e2e/README.md)
to bind a thread, launch an isolated agent and compare a gated success with an
ungated failure in Order Up Health, or run the
[PA handoffs and team-coordination suite](../deploy/local/k3d-e2e/handoffs/README.md)
to exercise all 10 live Paseo PA, Order Up, and `buzz-swarm` handoff paths.
Both use temporary identities and need no GitHub grant. The operator setup
below covers repository verification separately.

## Optional per-turn usage

Leave `BUZZ_ORDER_UP_USAGE_KITCHEN` unset on the sandbox manager by default.
Upgrade Order Up and any relay receiver for [turn usage](nips/NIP-JE.md#optional-turn-usage)
first. Older receivers can reject an entire batch. Let old jobs finish before
setting the variable to the exact kitchen ID on the manager. Start a new coding
job and check the session totals before expanding the rollout.

For that kitchen only, the manager sets `BUZZ_JOB_EVENT_USAGE_ROLE=implement`
on bound jobs for both HTTP and relay delivery. The relay receiver adds the
verified session and project to the Order Up observation. The controller accepts
only implementation jobs with a matching recorded assignment. To disable new
reports, unset the manager variable and let outstanding journals drain.

The harness journals reliable provider deltas through the existing HTTP or
relay transport. Tool sockets cannot submit usage. Missing costs remain null.
The harness checks the [per-field limits](nips/NIP-JE.md#optional-turn-usage)
before enqueue. An out-of-range turn consumes no sequence number and leaves
runner results and work splits available for delivery.
Treat usage as advisory telemetry. It cannot satisfy verification or authorize a merge.

## Agent handoff

> Work from a new clone of `voltagecloud/ghost-kitchen` on `main`. Use Order Up
> target `ghost-kitchen`. Read AGENTS.md and CONTRIBUTING.md. Start a new
> branch for one task. Keep existing checkouts intact. Port outstanding work as
> reviewed file changes without old Git history, credentials or deployment files.
> Run the relevant checks and `just ci`. Push only to the new repository.
> Open a draft PR and report the URL, commit SHA, checks and independent review.
> Leave the PR in draft if enrollment, verification or access is missing.

Before starting, confirm that the repository and its initial commit match the
operator's handoff. If either is missing, stop before pushing. A hosted
personal daemon can use `paseo-code clone voltagecloud/ghost-kitchen` for
read access. Use a separate worker workspace for writes.

```sh
git clone https://github.com/voltagecloud/ghost-kitchen.git
cd ghost-kitchen
git remote get-url origin
git log -1 --format='%H %s'
git switch -c work/describe-the-task origin/main
cargo install --locked --path crates/buzz-cli --bin ghost-kitchen
ghost-kitchen --version
ghost-kitchen paseo setup --help
```

New commands use `ghost-kitchen`. The `buzz` executable, `BUZZ_*` variables,
`buzz://` links and `buzz-setup` plugin ID remain compatible. Reuse the
existing identity. A repository move requires no new key or relay. Keep
existing installations on their trusted bundle until a release is available.

## Operator setup

1. Verify ownership of the repository and the reviewed initial source on
   `main`. Order Up reads the manifest from the base commit. Review changes
   to verification policy separately.
2. Copy the target table into the trusted `projects.toml` used by the
   controller and verifier. Replace `GK` with your tracker key. Preserve
   the other targets. Activate the same registry on both sides. Grant the
   controller repository and PR read access and commit status write access.
   Keep credentials out of the verifier. Update the worker repository
   allowlist and any signed dispatch scope to the new target and repository.
3. Configure [Paseo and the controller](../voltage/images/paseo-daemon/order-up.md).
   For remote GitHub checks keep `remote_ci_require_checks` enabled and
   `remote_ci_required_actions_check` set to the exact job name `CI Result`.
   For sandbox verification use the [isolated verifier](../voltage/images/order-up-verifier/README.md)
   with a matching controller revision and a read-only mirror of the new repo.
   Omit the forge-only job setting in that mode. Rebuild the verifier when
   its lockfiles, manifests or other seed inputs change.
4. Run a same-repository draft PR through the isolated verifier. For example,
   a change under `voltage/paseo-setup/` selects the `paseo-setup` packaging
   tests. Keep the test runner and policy unchanged. The verifier blocks
   ordinary PRs that edit protected paths such as `scripts/` or `.order-up.toml`.
   Fetch the current base, check out the draft head and use its PR number.

```sh
repo=voltagecloud/ghost-kitchen
pr=123
order-up-pr plan --base origin/main --rev HEAD --tier verification
order-up-pr verify "$pr" --repo "$repo"
order-up-pr receipts "$pr" --repo "$repo" --tree "$(git rev-parse 'HEAD^{tree}')"
order-up-pr status "$pr" --repo "$repo"
```

Verification runs asynchronously. Check that the receipt covers the expected
stage and that GitHub reports `order-up/verification` on the latest commit.
A docs-only receipt can skip every stage. Use a separate draft
to confirm that a failing test blocks verification. Check the failure reason
and close that draft without merging it.

Before requiring the status on every PR, confirm how maintainers will land
reviewed changes to protected paths. Keep existing checks until their
replacements cover the same cases. Queue only a reviewed, ready PR.

## What runs where

| Check | Entry point |
| --- | --- |
| Order Up quick | Rust formatting, dependency policy, Clippy, repository tests and PostgreSQL test discovery |
| Order Up verification | Scoped Rust units, PostgreSQL tests, relay integration, web and admin checks, Paseo packaging, image inputs and Helm packaging |
| GitHub Actions | `ghost-kitchen CI` reports `CI Result`, including PostgreSQL and live relay integration when selected |
| Other Actions workflows | `ghost-kitchen Helm chart` renders fixtures and runs chart tests. `ghost-kitchen Order Up verifier` builds and smoke-tests an offline verifier on ARM64. |

The Helm packaging check compares the parent chart's image settings before
and after packaging. In a clean Order Up checkout it creates temporary
subcharts with only the names and versions from `Chart.lock`. GitHub Actions
downloads the real dependencies, repeats the packaging check and renders
the chart. Only the test helper uses temporary subcharts.

The local Nix runner starts [disposable archive services](../TESTING.md)
on private loopback. Kubernetes runners supply their own sidecars. The
offline verifier image alone has no Docker socket or live database.
The optional runner variables are `GHOST_KITCHEN_RUST_TEST_RUNNER` and
`GHOST_KITCHEN_IMAGE_RUNNER`. Use isolated runners for untrusted pull requests.
The workflows do not publish images or deploy a cluster.

## Ghost Kitchen staging releases (integration pending)

The [controller library](../deploy/order-up/staging.py) implements offline
reconciliation and draft preparation. The pinned `tee8z/order-up` server
lacks the release routes. Paseo hides both operations and rejects calls
before sending any request by default. The MCP contract test opts in with
`ORDER_UP_STAGING_RELEASES=1`, a local API token and a bound conversation
against a mock controller. The flag grants no release authority. No release
credentials or controller code belong in a coding Sandbox. Missing routes
or authority must stop the request. Never fall back to enqueue, retry, job
Git, a shell command or a different SHA.

After the [integration requirements](#controller-and-infrastructure-requirements)
are met, use the following procedure.

1. Use the existing owner approval service to create a dedicated release UUID.
   Display the repo, full SHA, image set, staging, expiry and run to the owner.
   Verify the authenticated human owner and approval signature using the
   controller's trusted identity registry. Persist the verification receipt,
   owner, decision time and revocations in the controller audit trail.
   A ticket, worker result, chat reply or conversation proof cannot grant approval.
2. From the originating Paseo conversation call `order_up_write` with
   `release_staging` and positional arguments `[release UUID, full lowercase SHA,
   "buzz-agent", "buzz-sandbox-reaper"]`. Omit an unselected image.
   Read `order_up_read release_status` with the same UUID. Neither accepts text.
3. For both POST and GET on
   `/api/v1/releases/ghost-kitchen/staging/{uuid}`, the upstream controller must
   authenticate the scoped local client, verify origin proof and match owner,
   server, conversation and dedicated run. Deny ordinary job principals.
   POST accepts exactly `repository`, `environment`, `sha`, `images` as in
   [the request builder](../voltage/images/paseo-daemon/order-up.mjs).
   GET only reads recorded state. Persist each status with the run and
   return it to the original thread, including workflow and PR links,
   publication, deployment, verification, step and recovery. Report adapter
   failures by step with sanitized diagnostics. Never return raw logs or tokens.

### Direct Buzz and Paseo admission

The external gateway must resolve the named agent, check current owner
and channel membership, verify the original signed human event and reject
forwards. If the scope is ambiguous, ask for the missing fields in the
originating thread before requesting approval. Present the same approval
card there as in Paseo. Map both authenticated entry points to one release
UUID. Never infer approval from a mention. Send the same POST and GET above
and relay status changes only to the authorized originating thread.

The trusted authenticator supplies author, owner, direct and an origin tuple
(surface buzz or paseo, enrolled agent ID, scoped thread or conversation ID,
original request ID). Bind these to the authenticated server and signed
request. The approval registry returns the allowed origin tuples in origins.
Do not accept these fields from the JSON body. The submissions table binds
each origin to one run and scope. Schedule resume_release with that run
until terminal status, including after restart. Only the trusted controller
can schedule ticks. Completed submissions return their recorded result.

### Upgrade a home from schema 0037 to 0044

Order Up `8d7490bb` changes the database. The new server migrates it when it
starts, so prepare first.

1. Stop other writers and traffic.
2. Take a backup of the database and verify it.
3. Start the new version.
4. Check the database read-only, before you let traffic or other writers back:

   ```sql
   SELECT version, success, execution_time FROM _sqlx_migrations
     WHERE version IN (43, 44) ORDER BY version;
   SELECT name FROM sqlite_schema
     WHERE type = 'trigger' AND name LIKE 'run_pr_observations_%';
   PRAGMA integrity_check;
   ```

   Versions 43 and 44 must both be listed with `success` set to 1. The trigger
   query must return no rows. The integrity check must return `ok`.

Migration 0043 creates the triggers `run_pr_observations_insert`,
`run_pr_observations_update` and `run_pr_observations_delete`. Migration 0044
removes them. This is a one-time approved exception to the no-triggers rule.

**If the upgrade is interrupted**, the triggers stay until 0044 completes. The
old version still starts normally on that database, but do not start it. Do one
of these:

- Start the new version again and repeat the checks.
- Restore the verified backup into a clean directory with a new replica prefix.

After an interruption, `execution_time` for 43 can stay at -1. That is not a
failure. Never drop the triggers or edit the migration history by hand.

**Restore only into an empty directory**, then compare the result with the
backup. A restore over leftover database, WAL or SHM files can report success
and still show newer data.

### Controller and infrastructure requirements

The [server pin](../voltage/images/paseo-daemon/order-up-source.env)
includes Order Up through [#171](https://github.com/tee8z/order-up/pull/171).
These changes do not add staging release routes.
Keep live activation blocked. Do not pass `ORDER_UP_STAGING_RELEASES`
through the hosted provider configuration until upstream registers both
methods with `release_route` or its equivalent and the gates below pass.
Review activation separately. Implement `authenticate` against the scoped
client and signed origin, `verified_approval` against the live owner
registry and `services(run, expected)` against the restricted broker.
The route tests simulate these dependencies. They do not verify real signatures.
Before activating a release-capable archive, exercise an authenticated
request through status against that exact server revision and verify its
archive checksum.

Vendor the reviewed library in a trusted worker or port its contract, update
the external server and repin the tested archive. Keep it disabled until the
following adapters and gates are deployed and independently tested.

- Use one durable controller ledger across developers. Call `initialize` once,
  then use a dedicated SQLite connection per tick on the same single host.
  For multiple hosts use equivalent serializable transactions in the controller
  database. Only the controller consuming a verified approval may insert an immutable
  `approvals` record with run, owner, `scope(run, request)`, Unix expiry in
  seconds and revoked=0. Mirror revocation synchronously by setting revoked=1.
  Fail closed if approval freshness is unknown. Construct the principal from
  authenticated service identity and bound owner. Call `advance` on submission
  and subsequent controller reconciliations. Enforce current authorization
  again at each external write, including branch and draft creation.
- `services.observe()` returns the shape in [the tests](../deploy/order-up/test_staging.py).
  Require complete, current paginated Actions evidence for workflow_dispatch
  on main at the requested SHA, including all attempts and pending runs.
  Match each successful Publish matrix job to the Summary step's
  `gk-published RUN ATTEMPT SHA IMAGE TAG DIGEST` record. A tag-exists message
  alone is insufficient. For older images require independently verified
  equivalent publication evidence. Read only designated staging ECR repositories
  with DescribeImages and DescribeRepositories. Require immutable tags without
  exclusions. Only ImageNotFound means absent. Denials and stale observations
  must never become empty inventory.
- `services.dispatch(run, intent)` must use a separate restricted broker
  permitting only POST to `/repos/voltagecloud/ghost-kitchen/actions/workflows/images.yml/dispatches`
  with the exact ref and inputs returned by the library. Check the reviewed
  workflow guard exists at that revision before setting `guard_installed`.
  Preserve protected main, the staging publish variable, image contracts,
  skills policy and OIDC. Keep AWS write credentials confined to Actions.
  **Blocked on a maintainer change to images.yml.** The assigned main
  revision lacks this guard. Keep guard_installed false. Add a string
  workflow_dispatch input expected_sha with empty default for existing
  manual callers. Before checkout in the changes job, pass the input via
  EXPECTED_SHA in the step environment. For dispatches with a nonempty
  value, fail unless both GITHUB_REF equals refs/heads/main and GITHUB_SHA
  exactly equals EXPECTED_SHA. Test a moved main and wrong ref. In the
  Summary step emit the gk-published record above only when RESULT equals
  Published. Never omit expected_sha to support an older workflow.
- Confirm the proposed cd manager and voltage-terraform agent mapping with
  infrastructure owners. Configure fixed staging paths, repositories and
  unique line templates including the image repository and a single
  `{digest}` placeholder for the manager and `provider_config.image`.
  `read_staging_pin(image)` returns file text, template and protected base SHA.
  `open_draft(run, repo, base, draft)` must verify the base, limit the diff
  to that digest, use the signed branch writer and reuse any existing branch
  or PR. Only allow draft creation. Require checks, reviews and normal
  deployment gates on the actual PR head. No merge, apply or cluster writes.
- Check BUZZ_AUTH_TAG, gateway adoption and rollback before reaper publication.
  Require a compatible intermediate pair and a drain-before-start rollout
  policy before preparing changes. Stop all previous manager writers before
  starting the replacement. Verify exclusive ownership before updating the
  agent. With staging-only get/list access, check observed generation, ready
  replicas, running image IDs and the post-cutover image selected for a fresh
  Sandbox. Keep verification pending until fresh evidence exists. Replace old
  harnesses before relying on new status. Follow [shared channel rollout](shared-channel-agents.md#rollout).

### Recovery and fixture run

The first authorized reconciliation reserves staging before it reads
external state. Other runs must wait for completion or an audited release
of the reservation, including when a workflow or PR is already pending.
Recheck a stored, approved origin on every resume and again before delivery.
Require exclusive manager ownership for agent-only upgrades too.

A new observation supersedes older reads. Pin preparation failures are
recorded before any claim and can be retried with a fresh base. Successful
publication requires a matching successful run per image and digest. If a
failed run alone produced a digest, keep it immutable and stop for gate
reconciliation. Never republish it to clear the gate.

Once a draft is claimed, require the matching merged PR, checks and rollback
digest even if the target pin appears current. A failed deployment freezes
the active run even after later healthy reads.
A crash during delivery leaves controller.delivering set. Before clearing
either fence, an operator must quiesce workers, audit the report and claims,
verify rollback or recovery and archive the failed report. Resume only with
current authorization and a fresh inventory.

The ledger reserves each effect before delivery. Never automatically resend
after a timeout, crash or partial result. Refresh run attempts, immutable
digests, draft branches, PRs and rollout first. If absence is proven and all
writers are quiescent, an operator must audit and retire the affected claim
before an authorized retry. Keep the staging lock on unresolved failures.
Revocation stops future writes. Inspect outstanding work separately and release
the lock only after reconciling it. Roll back with reviewed digest reversions
using the recorded previous pins, checking pair compatibility and draining
writers again. Preserve old images, checkpoints and handoffs.json. Check
pre-upgrade assignments manually before resubmitting any work.

Run from the repository root with no network or release credentials.

```sh
python3 -B deploy/order-up/test_staging.py
node --test deploy/order-up/staging.test.mjs
python3 -B deploy/order-up/test_staging.py --dry-run
```

The LDEV-159 fixture assumes both images absent for
`1f902b79c7aca3446672f7561d7eb93b565f7005` and main at
`119abf6c7da9c7ad8cba898a4ac12c3172776add`. It stops at main changed.
This says nothing about live ECR or Actions. If images are actually missing,
main-only publishing cannot rebuild that historical revision. Obtain a new
owner decision. Do not retry PA-21829f3f or run a delegation test.
