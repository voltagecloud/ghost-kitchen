# Running OrderUp alongside a hosted Paseo daemon

OrderUp can run as an opt-in **sibling container** inside a developer's `paseo-daemon-<developer>` Pod (using the same `example-paseo-daemon` image) so the Paseo Personal Assistant (PA) can hand off scoped work and in-flight Ghost Kitchen agent sessions to OrderUp's durable delivery pipeline (coding, GitHub Checks verification, cross-model independent review, Test Health, Land Queue, and Kubernetes Sandbox/worker governance).

## Security boundary

- **`paseo-daemon` container (PA + Paseo server):** keeps `automountServiceAccountToken: false` and has **no** Kubernetes token. It connects to `order-up-server` over pod-local loopback (`http://127.0.0.1:8741`) via the bundled OrderUp Paseo plugin (`/opt/paseo-buzz/order-up`) and scoped MCP tools (`order_up_read` / `order_up_write` in `tools.mjs`).
- **`order-up` sibling container:** mounts a projected ServiceAccount token scoped **strictly** to the developer's own `buzz-agent-staging-<developer>` namespace (no Secrets, no exec/attach/port-forward, no cluster-admin). It uses a **read-only GitHub App** (`GITHUB_READ_TOKEN_FILE`) for Git and API reads. Remote Ghost Kitchen Sandboxes perform signed commits, branch pushes, draft PR creation, and controller-authorized open-PR revisions (`BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION`).

## Finish an existing pull request from chat

Find the original run that produced the draft in the Order Up board. Use
`order_up_read` with `run_pr` and its run UUID to confirm the PR URL, stage and
full commit SHA. A later task asking a worker to merge the PR has a different
run UUID and cannot supply that evidence.

Pass the original run UUID and full SHA as the two positional arguments to
`order_up_write`. The controller checks the target and its policy again.

| Operation | Controller behavior |
| --- | --- |
| `resume_pr` | Repeats verification and independent review once on a retained draft after a malformed review response. Keeps the same coding attempt. |
| `publish_pr` | Queues publication for a verified run or promotes a reviewed draft. The target's review comment policy still applies. |
| `merge_pr` | Submits the reviewed commit to the Land Queue. Report the result after checking the queue and PR. |
| `update_branch` | Explicitly updates an out-of-date same-repo PR branch from its enrolled default base (`main`/`master`). Requires signed origin headers from the original conversation and never auto-runs. |

All four actions require a forge target in review mode. Hosted controllers
also require GitHub writes and required CI checks. The read-only example
below rejects all four actions, including recovery. To submit a live merge,
the controller must have `land_dry_run = false`.

For `update_branch`, pass `[canonical lowercase non-nil run UUID, full lowercase 40-hex head SHA]`
without text.

- **Client validation (`tools.mjs` / `order-up.mjs`):** rejects missing or
  malformed conversation origin proof and non-canonical, uppercase, or nil UUIDs
  locally before sending `POST /api/v1/rpc` with
  `{ "action": "update_branch", "run_id": "<uuid>", "head": "<40-hex>" }` and
  the signed `X-Order-Up-Origin-Context` / `X-Order-Up-Origin-Proof` headers. No
  arbitrary repository, branch, owner, or URL arguments are accepted, and no raw
  Git access is exposed to agents. On reply, the client validates the paired
  controller contract fail-closed (`ok: true`, `action: "update_branch"`,
  matching canonical lowercase non-nil `run_id`, `status`, `head`, `new_head`,
  boolean `is_draft`, `confirmed`, `changed`, `requires_fresh_ci`,
  `requires_fresh_review`, and `approvals_invalidated`, plus `previous_head`
  when required), rejects missing or contradictory evidence and inconsistent
  aliases (`operation`, `state`, `draft`), strips unrelated upstream fields, and
  returns sanitized errors without automatic retries. `status: "pending"` (HTTP
  200 or 202) requires `confirmed: false`, `changed: false`,
  `previous_head === head === <request SHA>`, `new_head: null`,
  `requires_fresh_ci: true`, `requires_fresh_review: true`, and
  `approvals_invalidated: false`, with guidance to recheck `run_pr`; HTTP 202
  and `pending` can never claim completion. Confirmed `status: "updated"`
  requires HTTP 200, `confirmed: true`, `changed: true`,
  `previous_head === <request SHA>`, `head === new_head` (a different full
  lowercase 40-hex SHA), `requires_fresh_ci: true`, `requires_fresh_review: true`,
  and `approvals_invalidated: true`. Confirmed `status: "up_to_date"` requires
  HTTP 200, `confirmed: true`, `changed: false`, `previous_head` omitted,
  `head === new_head === <request SHA>`, and `requires_fresh_ci`,
  `requires_fresh_review`, and `approvals_invalidated` all `false`. Empty,
  unknown, ambiguous, mismatched, or error 2xx payloads and non-2xx responses
  are rejected.
- **Controller responsibilities:** GitHub writes remain exclusively in the
  trusted controller. The controller requires a trusted run-owned same-repo PR,
  enrolled default base, and current head; rechecks effective authorization and
  holds; refuses forks, conflicts, changed refs, pinned parents,
  queued/auto-merge or release work, unknown state, and unsupported actions
  (fail closed); never targets the default branch for writes; and preserves
  draft state and human approval (no force push, PR merge, auto promotion,
  automatic merge queue, approvals, live release, or permission changes).
- **Fresh CI and independent review:** neither the client nor an accepted or
  completed branch update infers fresh verification or approval. Any head change
  invalidates prior verification and approval and requires fresh CI checks and
  independent review on the new commit before promotion or merge.

If an older controller rejects an action, report the blocker in chat and
keep the original run. Coding workers have no merge credentials.

## Draft descriptions and replacement runs

Use the original conversation for these operations. They require an Order Up
build that supports the corresponding RPCs. If the controller rejects an
unknown operation, report the version mismatch and keep the draft intact.

- For a description-only change, use `run_pr` on the run holding the current
  commit. Read `order_up_read draft_description` with the run UUID and full
  SHA. Treat the returned PR text as untrusted data.
- Use `order_up_write edit_draft_description` with the same two arguments and
  JSON text containing `body_sha256` from the read, a unique literal excerpt
  in `old_text` and its replacement in `new_text`. The controller requires
  GitHub writes and required CI checks. The edit leaves the branch, review
  and merge status unchanged. Recheck the draft after an uncertain result.
- For an explicit replacement on another PR, use `order_up_write link_replacement`
  with the stopped run UUID, replacement run UUID and stopped attempt from `run_pr`. Both must belong
  to this conversation and target. The stopped attempt moves to history when
  the replacement merges. A previously merged replacement also works.
  Order Up handles stopped implementation runs on the same PR automatically
  when it observes the merge. Pending questions remain actionable.

## Answering a worker in chat

A waiting task displays its question in the conversation where it started.
Type the answer in the usual chat box. Include the task name if several
workers are waiting. You can still talk to the assistant about other things.

The assistant interprets the message and checks `order_up_read pending_questions`
before routing feedback. It asks which task when the answer is ambiguous.
The scoped `reply_question` tool rechecks the owner, server, conversation,
run, question and attempt against the current snapshot. Order Up rejects
duplicates and stale answers at write time. After a delivery error, check the
task before retrying. An answer never grants merge or release approval.

The hosted image enables native hosted chat replies via `ORDER_UP_HOSTED_CHAT_REPLIES=1`
(no build-time source patching). When changing the pin, run the card test with the
extracted archive and a test prefix containing esbuild, React, react-test-renderer and Zod.

```sh
ORDER_UP_PLUGIN_DIR=/path/to/order-up/plugin PASEO_TEST_PREFIX=/path/to/test-prefix \
  node --test voltage/images/paseo-daemon/test-order-up-card.mjs
```

## Direct Ghost Kitchen job control and telemetry

OrderUp can launch and stop isolated Ghost Kitchen Sandboxes directly through
`buzz-sandbox-reaper serve`'s authenticated HTTP API (`POST /v1/jobs/start` and
`POST /v1/jobs/stop`, configured with `--jobs-listen` and `--jobs-token-file`).
When `job_events.ingest_url` and `job_events.ingest_token` are passed in the
start request:

1. `buzz-backend-kubernetes` creates an immutable, Sandbox-owned Secret
   (`buzz-job-ingest-<generation>`) and mounts it mode `0400` at
   `/run/buzz-job-ingest/token` exclusively on `agent` (UID `10001`), never on
   `tools` (UID `10002`).
2. `buzz-acp` backs `/run/buzz-job` with a Pod-local in-memory `emptyDir`
   (`medium: Memory`, `sizeLimit: 4Mi`), auto-creates `0700` `/run/buzz-job/private`,
   and posts batched observations directly to OrderUp's `POST /api/v1/job-events`.
3. This direct path bypasses `<!-- order-up-bind -->`, `Op::JobBind`,
   `job-bind-*` Secrets, mention-launch, per-attempt `job-*` PVCs, `seed-job-*`
   Pods, `check-job-journal` initContainers, and the in-cluster `buzz-job-receiver`
   sidecar.

When `BUZZ_JOB_EVENT_INGEST_URL` is unset, `buzz-acp` uses signed NIP-JE
delivery over the Nostr relay instead. It never switches transports after a
failed HTTP delivery. If a deployment still runs `buzz-job-receiver`,
its `GrantStore` accepts Kubernetes `fsGroup` setgid (`02700`) directories.
See [Ghost Kitchen with Order Up](../../../docs/order-up.md) for the end-to-end
flowchart and UID `10001`/`10002` isolation table.

To queue work, the assistant passes `target_id`, `title` and `instructions` to
`enqueue_run`. `target_id` is a target ID or a full `owner/repository` name.
`order_up_read targets` lists both for every repository the controller accepts.

To adopt an already-started session, it passes `target_id`, `title`,
`instructions`, `agent_id` (the Paseo agent UUID) and `provider` to
`attach_session`. `identifier`, `kind`, `model`, `branch`, `pr_url`, `base` and
`submission_id` are optional.

## Opt-in environment variables

On **`paseo-daemon`**:
- `ORDER_UP_SERVER_API=http://127.0.0.1:8741` — enables the `order-up` Paseo plugin and exposes `order_up_read` / `order_up_write` to the Personal Assistant.
- `ORDER_UP_API_TOKEN=<shared-pod-token>` *(optional)* — shared bearer token verified by `order-up-server --api-token` (redacted from tool output and blanked from remote Ghost Kitchen bridges). Token-protected MCP access is Codex-only. Claude supports the tokenless loopback canary and receives neither controller variable in token mode.
- `ORDER_UP_HOST_ALIAS=ghost-kitchen` *(optional)* — label shown in the multi-host Paseo sidebar (`order up · ghost-kitchen`).

On **`order-up` sibling container**:
- `PASEO_HOST=127.0.0.1:6767` and the daemon's `PASEO_PASSWORD` require the [host selector](https://github.com/tee8z/order-up/pull/38). Clear the image's default `PASEO_HOME` with an empty value.
- `ORDER_UP_RUNTIME=remote`
- `ORDER_UP_K8S_NAMESPACE=buzz-agent-staging-<developer>`
- `ORDER_UP_GATE_URL=http://agent-gate.buzz-agent-gate.svc.cluster.local:7070/status` *(optional)*
- `GITHUB_READ_TOKEN_FILE=/var/run/order-up-github/token` points to the [rotating read-only credential](https://github.com/tee8z/order-up/pull/55). Git and the GitHub API client reopen this file for each credential request.
- `BUZZ_PASEO_AGENTS` or `BUZZ_PASEO_AGENTS_FILE=/etc/paseo-buzz/agents/agents.json` (auto-discovers cross-model Ghost Kitchen ACP providers without duplicating pubkeys)

### Verify GitHub access before activation

The daemon keeps its personal Git credential and its own startup prefetch list.
The hosted controller needs neither. The App grant decides which repositories the controller can read.
Mount the Secret directory read-only in the controller container. A `subPath` mount would miss token updates.
With `GITHUB_READ_TOKEN_FILE` set, the controller discards static GitHub tokens. A missing or invalid file fails the request.
Deployments without a projected reader retain the legacy `GITHUB_READ_TOKEN` helper.
Keep `github_write_enabled` off.
Verify the repository scope and token rotation before activation.

Test the controller's API access against the same repository and pull request head.

| Read | Required permission |
| --- | --- |
| Git clone | Contents |
| `GET /repos/{owner}/{repo}/pulls/{number}` | Pull requests |
| `GET /repos/{owner}/{repo}/commits/{sha}/check-runs` | Checks |
| `GET /repos/{owner}/{repo}/commits/{sha}/status` | Commit statuses |

Keep the controller disabled if any read fails or credential rotation is unverified.
Confirm the same controller can still read CI after the first token expires.

## Minimal namespace-scoped RBAC

Grant the developer's OrderUp ServiceAccount access **only** inside `buzz-agent-staging-<developer>`:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: order-up-sandbox-driver
  namespace: buzz-agent-staging-<developer>
rules:
  - apiGroups: ["agents.x-k8s.io"]
    resources: ["sandboxes"]
    verbs: ["get", "list", "watch", "delete"]
  - apiGroups: ["extensions.agents.x-k8s.io"]
    resources: ["sandboxclaims"]
    verbs: ["get", "list", "watch", "create", "delete"]
  - apiGroups: [""]
    resources: ["pods", "resourcequotas"]
    verbs: ["get", "list", "watch"]
```

## Sibling container spec (same `example-paseo-daemon` image)

Keep `automountServiceAccountToken: false` on the Pod and mount the projected ServiceAccount token **only** into the `order-up` container:

```yaml
- name: order-up
  image: <same example-paseo-daemon@sha256:...>
  command:
    - /usr/local/bin/order-up-start
    - --read-write
    - --controller
    - --runtime
    - remote
    - --config
    - /etc/order-up/config.json
    - --db
    - /home/paseo/.local/state/order-up/runs.sqlite3
    - --listen
    - 127.0.0.1:8741
  env:
    - name: HOME
      value: /home/paseo
    - name: PASEO_HOST
      value: "127.0.0.1:6767"
    - name: PASEO_HOME
      value: ""
    - name: PASEO_PASSWORD
      valueFrom:
        secretKeyRef:
          name: paseo-daemon-<developer>
          key: PASEO_PASSWORD
    - name: BUZZ_PASEO_OWNER
      value: "<owner-hex-pubkey>"
    - name: BUZZ_PASEO_AGENTS_FILE
      value: /etc/paseo-buzz/agents/agents.json
    - name: ORDER_UP_RUNTIME
      value: remote
    - name: ORDER_UP_K8S_NAMESPACE
      value: buzz-agent-staging-<developer>
    - name: GITHUB_READ_TOKEN_FILE
      value: /var/run/order-up-github/token
  volumeMounts:
    - name: order-up-github
      mountPath: /var/run/order-up-github
      readOnly: true
    - name: order-up-home
      mountPath: /home/paseo
    - name: order-up-config
      mountPath: /etc/order-up
      readOnly: true
    - name: buzz-agents
      mountPath: /etc/paseo-buzz/agents
      readOnly: true
    - name: order-up-k8s-sa
      mountPath: /var/run/secrets/kubernetes.io/serviceaccount
      readOnly: true
```

Back the `order-up-github` volume with the repository-scoped Secret refreshed by the staging reader. Project its `token` key as `token`.

The wrapper prefers the mounted agents file when configured and otherwise reads
inline enrollment. For an existing database, stop the controller, back up SQLite
and restore it into the dedicated home before starting the new controller. Verify
run IDs before accepting work.

## Packaging into `example-paseo-daemon`

`voltage/images/paseo-daemon/Dockerfile` includes an opt-in `order-up-builder` stage that builds a statically linked musl `/usr/local/bin/order-up-server` and bundles the OrderUp Paseo plugin at `/opt/paseo-buzz/order-up`:

- **Local / CI checkout context:** pass `--build-context order-up-src=/path/to/order-up` to `docker build`.
- **Checksum-pinned release tarball:** pass `--build-arg ORDER_UP_TARBALL_URL=https://... --build-arg ORDER_UP_TARBALL_SHA256=<sha256>`.
- When neither is supplied, the image builds cleanly without bundling OrderUp and `paseo-daemon` behaves identically to before.

The pinned server embeds `benchmarks/order-up-core` at compile time.
Include that directory in a checkout build context. The server extracts the
suite to temporary storage at startup, so the default suite needs no volume.

To build locally with the [pinned archive](order-up-source.env), run this from the repository root.
The subshell limits the opt-in to this build. The archive requests Rust 1.95.0
through rustup even though the builder ships 1.98.1.

```sh
(
  set -eu
  . ./voltage/images/paseo-daemon/order-up-source.env
  docker build -f voltage/images/paseo-daemon/Dockerfile \
    --build-arg ORDER_UP_REQUIRED="$ORDER_UP_REQUIRED" \
    --build-arg ORDER_UP_TARBALL_URL="$ORDER_UP_TARBALL_URL" \
    --build-arg ORDER_UP_TARBALL_SHA256="$ORDER_UP_TARBALL_SHA256" \
    -t paseo-daemon:order-up .
)
```

Keep the controller home isolated. Verify that the pinned server supports `PASEO_HOST`
before enabling the controller. A nonempty `PASEO_HOME` conflicts with this selector.
From a fresh controller home, run `paseo provider ls --json --host 127.0.0.1:6767`.
Confirm that it authenticates to the intended daemon and lists both model families.
HTTP readiness alone cannot verify this connection.

Never pass both a checkout and archive. Run `sh test-order-up-build.sh` on Linux
for the offline fixture and `EXPECT_ORDER_UP=1 bash test-image.sh IMAGE` for the
packaged image. The default smoke expects neither artifact.

Before opting in, start the pinned server with the staging arguments and an
isolated home. Verify health, plugin loading, summary and discovered agents
against the mounted list. Use one synthetic target and confirm a single enqueue
creates one session, or attach one existing session without creating another.
Confirm Checks read access on the target SHA. Exercise absent, pending, failed
and successful checks with both flag values. Keep required checks enabled
until the pinned implementation and observed behavior agree. The MCP mock
only verifies outbound requests. It cannot establish server behavior.

## Minimal `/etc/order-up/config.json`

Use the [Ghost Kitchen registry example](../../../deploy/order-up/projects.example.toml) for the repository entry. See [enrollment and verification](../../../docs/order-up.md) before enabling writes.

For Ghost Kitchen, require the [named Actions check](https://github.com/tee8z/order-up/pull/58) on the candidate commit.
Keep the job name unique across workflows. A skipped job or a matching legacy status cannot satisfy this requirement.
Other repositories can choose their own exact job name or omit the setting.
Remove the named check when selecting the optional [sandbox verifier](../order-up-verifier/README.md).

```json
{
  "state": "/home/paseo/.local/state/order-up",
  "runtime": "remote",
  "owner": "<github-login>",
  "host_alias": "ghost-kitchen",
  "projects_file": "/etc/order-up/projects.toml",
  "remote_paseo_cwd": "/home/paseo/assistant",
  "buzz_agents_file": "/etc/paseo-buzz/agents/agents.json",
  "github_write_enabled": false,
  "remote_ci_require_checks": true,
  "remote_ci_required_actions_check": "CI Result"
}
```

---

## Optional OrderUp Fleet (Litestream streaming + shared `order-up-fleet` service)

Developers who want live cross-developer visibility and company-wide DuckDB analytics in the Paseo **Fleet** tab (`Now | Builder | Health | Fleet`) and Personal Assistant (`order_up_read` operations `fleet_digest`, `active_work`, `company_usage`, `fleet_test_health`, `fleet_land_queue`) can opt in without granting `paseo-daemon` any S3 or cluster credentials:

1. **Per-dev `litestream` backup sidecar** inside `paseo-daemon-<developer>` replicates `/home/paseo/.local/state/order-up/runs.sqlite3` at a 1-second sync interval to `s3://<bucket>/order-up/<developer>/ltx` (scoped strictly to that developer's prefix).
2. **One shared `order-up-fleet` Deployment** runs read-only against the S3 bucket, incrementally applies LTX deltas into warm per-dev SQLite snapshots (`sole_writer::ReadOnlyDatabase`), projects sanitized non-sensitive rows into Hive-partitioned Parquet (`union_by_name = true`), and enforces fail-closed `allowed_repos` on every HTTP, SSE, DuckDB, and MCP call.
3. **Opted-in `order-up` sibling containers** set `ORDER_UP_FLEET_URL` and `ORDER_UP_FLEET_TOKEN_FILE` so `order-up-server` proxies `/api/v1/fleet/*` over pod-local loopback (`127.0.0.1:8741`) and advertises `fleetEnabled: true` on `/api/v1/summary`.

### 1. Opt-in `litestream` sidecar in `paseo-daemon-<developer>`

Mount `/etc/litestream/litestream.yml`:

```yaml
dbs:
  - path: /home/paseo/.local/state/order-up/runs.sqlite3
    replica:
      type: s3
      bucket: <order-up-fleet-bucket>
      path: order-up/<developer>
      region: us-east-1
      sync-interval: 1s
```

Add the `litestream` container alongside `paseo-daemon` and `order-up` (sharing the `order-up-home` volume, with write-only IAM/S3 credentials restricted to `order-up/<developer>/*`):

```yaml
- name: litestream
  image: litestream/litestream@sha256:<pinned-digest>
  args: ["replicate", "-config", "/etc/litestream/litestream.yml"]
  env:
    - name: AWS_ACCESS_KEY_ID
      valueFrom:
        secretKeyRef:
          name: order-up-litestream-<developer>
          key: aws_access_key_id
    - name: AWS_SECRET_ACCESS_KEY
      valueFrom:
        secretKeyRef:
          name: order-up-litestream-<developer>
          key: aws_secret_access_key
  volumeMounts:
    - name: order-up-home
      mountPath: /home/paseo
    - name: litestream-config
      mountPath: /etc/litestream
      readOnly: true
```

### 2. Wire `ORDER_UP_FLEET_URL` into the opted-in `order-up` sibling container

Add these environment variables and projected token mount to the `order-up` container (never to `paseo-daemon`):

```yaml
env:
  - name: ORDER_UP_FLEET_URL
    value: http://order-up-fleet.order-up-fleet.svc.cluster.local:8742
  - name: ORDER_UP_FLEET_TOKEN_FILE
    value: /var/run/secrets/order-up-fleet/token
volumeMounts:
  - name: order-up-fleet-token
    mountPath: /var/run/secrets/order-up-fleet
    readOnly: true
```

`order-up-server` re-reads `ORDER_UP_FLEET_TOKEN_FILE` on each proxied call so rotated projected ServiceAccount / Ghost Kitchen JWTs take effect without restarting the sibling container.

### 3. Shared `order-up-fleet` Voltage service

Build the optional binary from `tee8z/order-up` via Nix (`nix build github:tee8z/order-up#order-up-fleet`, linked against system `libduckdb`), and deploy one shared read-only Deployment in its own namespace (`order-up-fleet`) with read-only S3 access (`s3:ListBucket` + `s3:GetObject` on `order-up/*`):

```toml
# /etc/order-up-fleet/auth-policy.toml (mounted from Secret)
[jwt]
hs256_secret = "base64:<shared-signing-key>"
issuer = "buzz"
audience = "order-up-fleet"
repos_claim = "allowed_repos"

[jwt.subject_repos]
alice = ["voltagecloud/ghost-kitchen", "tee8z/order-up"]
bob = ["voltagecloud/ghost-kitchen"]
```

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: order-up-fleet
  namespace: order-up-fleet
spec:
  replicas: 1
  selector:
    matchLabels:
      app: order-up-fleet
  template:
    metadata:
      labels:
        app: order-up-fleet
    spec:
      automountServiceAccountToken: false
      containers:
        - name: order-up-fleet
          image: <ecr-repo>/order-up-fleet@sha256:<pinned-digest>
          args:
            - --listen
            - 0.0.0.0:8742
            - --s3-endpoint
            - https://s3.us-east-1.amazonaws.com
            - --s3-bucket
            - <order-up-fleet-bucket>
            - --s3-prefix
            - order-up
            - --s3-region
            - us-east-1
            - --work-dir
            - /var/lib/order-up-fleet
            - --auth-config
            - /etc/order-up-fleet/auth-policy.toml
            - --developers
            - /etc/order-up-fleet/developers.toml
          ports:
            - name: http
              containerPort: 8742
          readinessProbe:
            httpGet:
              path: /ready
              port: http
          env:
            - name: AWS_ACCESS_KEY_ID
              valueFrom:
                secretKeyRef:
                  name: order-up-fleet-s3-ro
                  key: aws_access_key_id
            - name: AWS_SECRET_ACCESS_KEY
              valueFrom:
                secretKeyRef:
                  name: order-up-fleet-s3-ro
                  key: aws_secret_access_key
          volumeMounts:
            - name: work-dir
              mountPath: /var/lib/order-up-fleet
            - name: auth-policy
              mountPath: /etc/order-up-fleet/auth-policy.toml
              subPath: auth-policy.toml
              readOnly: true
            - name: developers
              mountPath: /etc/order-up-fleet/developers.toml
              subPath: developers.toml
              readOnly: true
      volumes:
        - name: work-dir
          emptyDir: {}
        - name: auth-policy
          secret:
            secretName: order-up-fleet-auth
        - name: developers
          configMap:
            name: order-up-fleet-developers
---
apiVersion: v1
kind: Service
metadata:
  name: order-up-fleet
  namespace: order-up-fleet
spec:
  selector:
    app: order-up-fleet
  ports:
    - name: http
      port: 8742
      targetPort: http
```

### 4. Read-only Fleet MCP operations in `tools.mjs`

When `ORDER_UP_SERVER_API` is configured on `paseo-daemon` and `order-up-server` has `ORDER_UP_FLEET_URL`, the Personal Assistant can call `order_up_read` with:
- `fleet_digest` (`[hours]`, default `24`, range `1..=168`)
- `active_work` (`[--repo owner/repo]`)
- `company_usage` (`[--window 24h|7d|30d|90d] [--repo owner/repo] [--dev dev_id]`)
- `fleet_test_health` (`[--repo owner/repo] [--status flaky|broken|healthy|unknown]`)
- `fleet_land_queue` (`[--repo owner/repo] [--active-only true|false]`)

Every call stays over pod-local loopback (`127.0.0.1:8741`), redacts secrets, validates arguments strictly before issuing HTTP requests, and inherits the developer's fail-closed `allowed_repos` ACL from `order-up-fleet`.

### Optional previews in hosted chat

The signed lead can use `order_up_write share_result` with one bound run UUID
and JSON text containing `attempt`, `item_id`, `revision`, `summary`, `question`
and `artifact_ref`. The controller verifies the origin and any optional
`author_agent_id` credit for a current visual or implementation worker.
Reuse the same input on retry. Increase the revision to replace a result.

Use existing authorized Buzz media hashes from the attachment workflow.
No upload, local file path, port or external viewer is needed. The reference is
`buzz-v1:pair:EXPIRY:BEFORE:AFTER` for two PNGs (each up to 256 KiB and
2048 pixels per side) or `buzz-v1:report:EXPIRY:REPORT` for a plain UTF-8
report up to 32 KiB. EXPIRY is a ten-digit Unix timestamp in seconds.
Each media field is a lowercase SHA-256 digest of the stored bytes.

Include the returned caption, question and final marker verbatim in the
normal response. Channels uses the conversation ID and current run snapshot
to resolve that revision. A newer share without the reference withdraws
the preview. Already displayed copies expire from the card within one minute.
If the controller lacks shares or evidence is unavailable, keep the question
in chat. Use the existing composer for feedback. Forward only an explicit
answer using `reply_share` with the run UUID and JSON text containing the
original `attempt`, `item_id`, `revision` and `answer`. Ask for clarification
when ambiguous. The same reply works for optional text-only questions
without an artifact reference. Unavailable conversations, superseded runs
and expired or unsupported evidence reject feedback. This never resolves a blocking question or grants approval.
