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
