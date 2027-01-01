# Staging Image Build Safeguards (Inert Draft Proposal)

This directory holds an **inert, reviewable draft** for PA-c19c76c9 covering the
`voltagecloud/ghost-kitchen` slice of guarded staging image builds:

1. [`patches/images-workflow.patch`](patches/images-workflow.patch) — workflow
   dispatch guard and `staging-image-build-v1` digest/scan evidence collection
   for `.github/workflows/images.yml`.
2. [`patches/paseo-daemon-client.patch`](patches/paseo-daemon-client.patch) —
   narrow, disabled-by-default Paseo MCP client (`build_staging_image` and
   `staging_image_build_status`) in `voltage/images/paseo-daemon/{order-up.mjs,tools.mjs}`.
3. [`controller-fixture.mjs`](controller-fixture.mjs) — offline reference model
   for the proposed OrderUp controller routes (`POST /v1/staging-image-builds`
   and `GET /v1/staging-image-builds/{request_id}`).
4. [`staging-image-builds.test.mjs`](staging-image-builds.test.mjs) — runnable
   offline test suite that applies both patches to **temporary copies only**,
   executes the workflow guard and evidence script against local fixtures, and
   verifies the patched Paseo client and controller model.

## Why this proposal is inert

* `.github/workflows/images.yml` and `voltage/images/paseo-daemon/**` trigger
  PR image builds in GitHub Actions. Keeping these changes as inert patches
  under `docs/orderup/staging-image-builds/` prevents PR image builds,
  publication, deployment, or promotion while the cross-repo integration is
  reviewed.
* Runner selection (`runs-on`) in `.github/workflows/images.yml` is left
  completely untouched to avoid overlapping the independent Depot transition
  (PA-6efc17cf).
* Real workflows, image inputs, and daemon files are unchanged in this branch.

## Shared contract (`voltagecloud/ghost-kitchen` slice)

### Dispatch kinds and fixed mappings

`build_staging_image` is **disabled by default** (`ORDER_UP_STAGING_IMAGE_BUILDS=1`
plus authenticated OrderUp origin proof) and requires authenticated explicit
owner approval for one immutable request. No generic dispatch, approval, or
promotion operation is exposed to agents or workers.

| `kind` | Repository | Workflow | Ref | Fixed / Required Inputs |
| --- | --- | --- | --- | --- |
| `buzz_agent` | `voltagecloud/ghost-kitchen` | `.github/workflows/images.yml` | `main` (`refs/heads/main`) | `publish=true`, `buzz_agent=true`, `paseo_daemon_order_up=false`, `paseo_daemon=false`, `buzz_sandbox_reaper=false`, `order_up_fleet=false`, `ci_rust=false`, `ci_test_runner=false`, `ci_order_up=false`, `republish_skills=false`, `request_id` (canonical lowercase UUID), `expected_sha` (40 lowercase hex) |
| `private_worker` | `voltagecloud/voltage-terraform` | `.github/workflows/build-private-staging-worker.yml` | `master` (`refs/heads/master`) | `request_id` (canonical lowercase UUID), `expected_sha` (40 lowercase hex), `expected_worker_tree` (40 lowercase hex), `expected_parent_digest` (`sha256:` + 64 lowercase hex) |

Key safeguards in `patches/images-workflow.patch`:

* **Manual operator path preserved:** when `request_id` and `expected_sha` are
  both empty, existing `workflow_dispatch` behavior and `GHOST_KITCHEN_STAGING_PUBLISH`
  opt-in gates work unchanged.
* **Explicit `false` on default-on daemon:** `paseo_daemon_order_up` defaults to
  `true` in `images.yml`; the guard rejects any guarded dispatch where
  `paseo_daemon_order_up` (or any non-`buzz_agent` image / `republish_skills`)
  is not explicitly `false`.
* **Pre-build and pre-AWS SHA verification:** `expected_sha` is verified against
  both `github.sha` and `git rev-parse HEAD` on `refs/heads/main` in `changes`
  and again at the start of `publish` before `Build` and before
  `aws-actions/configure-aws-credentials`.
* **Workflow-only AWS access:** AWS OIDC role assumption and ECR login remain
  exclusively inside the `publish` job after build and contract tests pass.

### Proposed controller API

* `POST /v1/staging-image-builds` — accepts only `request_id`, `kind`,
  `expected_sha`, and (for `private_worker` only) `expected_worker_tree` and
  `expected_parent_digest`. Rejects arbitrary inputs, refs, or approval flags.
* `GET /v1/staging-image-builds/{request_id}` — reads bounded, sanitized status
  and hold state for that request.
* **No approval route in worker:** owner approvals are recorded exclusively by
  the separate authenticated owner approval service.

### Evidence artifact (`staging-image-build-v1`)

Artifact name: `staging-image-build-v1`, containing `staging-image-build-v1.json`:

```json
{
  "schema_version": 1,
  "request_id": "11111111-1111-4111-8111-111111111111",
  "kind": "buzz_agent",
  "repository": "voltagecloud/ghost-kitchen",
  "workflow": ".github/workflows/images.yml",
  "ref": "refs/heads/main",
  "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "run_id": "987654321",
  "run_attempt": 1,
  "tag": "gk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "ecr_digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "scan": {
    "status": "complete",
    "severity_counts": {
      "critical": 0,
      "high": 0,
      "medium": 0,
      "low": 0,
      "informational": 0,
      "undefined": 0
    },
    "requires_follow_up": false
  }
}
```

For `private_worker`, the artifact additionally includes `worker_tree` (40
lowercase hex) and `parent_digest` (`sha256:` + 64 lowercase hex).

Validation and hold rules:

* Bound and sanitize all fields; reject unknown keys or malformed identifiers.
* Reject any mismatch between `digest` and `ecr_digest`, `sha` and
  `expected_sha`, `repository`/`workflow`/`ref` and the kind's fixed contract, or
  (for `private_worker`) `worker_tree`/`parent_digest` and the expected pins.
* **Scan hold:** incomplete (`in_progress`, `pending`), absent, `failed`,
  `unsupported`, `unavailable`, or flagged (`critical > 0`, `high > 0`, or
  `requires_follow_up !== false`) scans **never clear the hold**.
* **No promotion:** clearing the scan hold only marks the build evidence
  verified; staging promotion remains a separate, out-of-scope action.

## Integration dependencies

Before applying these patches live or enabling `ORDER_UP_STAGING_IMAGE_BUILDS=1`:

1. **Dedicated GitHub App:** create a dedicated GitHub App installed **only** on
   `voltagecloud/ghost-kitchen` and `voltagecloud/voltage-terraform`, minting
   one-repo short-lived installation tokens via the trusted OrderUp dispatcher.
   Do not broaden worker or publisher permissions. Keep AWS OIDC credentials
   strictly inside the existing GitHub Actions workflows.
2. **OrderUp controller endpoints & approval store:** implement
   `POST /v1/staging-image-builds` and `GET /v1/staging-image-builds/{request_id}`
   backed by the authenticated explicit owner approval store (immutable per
   `request_id`, no approval route on the worker surface).
3. **Sibling `voltage-terraform` workflow:** land the matching guard and
   `staging-image-build-v1` evidence artifact in
   `voltagecloud/voltage-terraform` `.github/workflows/build-private-staging-worker.yml`
   (`master` ref, `expected_worker_tree`, `expected_parent_digest`).
4. **Apply inert patches in dedicated follow-up PRs:** apply
   `patches/images-workflow.patch` (after PA-6efc17cf Depot transition settles
   so there are no workflow conflicts) and `patches/paseo-daemon-client.patch`
   once the controller routes exist, keeping `ORDER_UP_STAGING_IMAGE_BUILDS`
   disabled until end-to-end staging readiness is verified.

## Running the offline tests

From the repository root:

```bash
node --test docs/orderup/staging-image-builds/staging-image-builds.test.mjs
```

No Docker, AWS, GitHub, or live OrderUp controller access is required.
