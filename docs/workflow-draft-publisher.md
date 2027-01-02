# Isolated Trusted Workflow Draft Publisher (`POST /v1/workflow-proposals/publish`)

This document specifies the authenticated HTTP contract between Order Up (`#402`,
commit `65b799d6d859549ab592f7e8fe1e6fc9fb3cefba`) and the isolated trusted
workflow draft publisher in `crates/buzz-sandbox-reaper/src/workflow_publisher/`.

## Security boundary and default state

- **Disabled by default:** `PublisherConfig.enabled` defaults to `false`.
  `buzz-sandbox-reaper reconcile` and `buzz-sandbox-reaper serve` never start
  the publisher. Operators must explicitly invoke
  `buzz-sandbox-reaper workflow-publisher` with `enabled: true`, a dedicated
  service bearer token file, a dedicated scoped GitHub token file, a private
  SSH signing key file, and a `0700` durable state directory.
- **Outside worker processes and images:** The publisher runs outside
  `buzz-agent` Pods, `profile.py`, `job-git.py`, and ordinary worker images.
  Ordinary workers, `profile.py` restrictions, and v1 workflow-draft behavior
  remain unchanged.
- **No general GitHub token in Order Up:** Authority for commit signing,
  new-branch-only push (`--force-with-lease=refs/heads/<branch>:`), and
  confirmed `draft: true` PR creation stays isolated inside the trusted
  publisher service.
- **Independent cryptographic and policy verification:** The publisher never
  accepts a normalized worker object as proof. It verifies the original signed
  kind `24212` (`buzz:workflow-draft:v2`) Nostr event via
  `buzz_sdk::workflow_draft::verify_event_v2` against trusted local developer
  enrollment (`owner_pubkey`, `allowed_kitchens`, `allowed_agents`,
  `repositories`, `allowed_projects`), enforces expiry and approval after
  retention (`approval_event.created_at >= proposal_created_at`), checks
  current remote base and managed branch absence before reconstruction and
  again before push, reconstructs the Git tree in an isolated temporary index
  inside the trusted bare repository without executing proposal code, and
  validates the complete diff, modes, paths, case collisions, and workflow YAML
  structure fail-closed.

## HTTP Endpoint

`POST /v1/workflow-proposals/publish`

- **Authentication:** `Authorization: Bearer <service-token>` checked in
  constant time (SHA-256 + length comparison) against
  `--bearer-token-file` (`0400`/`0440`/`0600`).
- **Body limit:** 36 MiB (accommodates up to 16 MiB raw patch encoded as hex).
- **Strict JSON decoding:** `deny_unknown_fields` on both top-level request and
  `expected_launch`.

### Request JSON

```json
{
  "proposal_id": "wfp-0123456789abcdef0123456789abcdef",
  "candidate_ref": "refs/order-up/private/workflow-proposals/wfp-0123456789abcdef0123456789abcdef",
  "candidate_tree": "<40 lowercase hex Git tree OID>",
  "patch_sha256": "<64 lowercase hex SHA-256 of raw patch bytes>",
  "patch_hex": "<lowercase hex-encoded private patch bytes>",
  "approval_event": { "...original signed kind 24212 Nostr event..." },
  "commit_message": "ci: update workflow safely",
  "pr_title": "ci: update workflow safely",
  "pr_body": "Draft workflow PR description",
  "draft_only": true,
  "merge_mode": "human_manual",
  "proposal_created_at": 1800000000,
  "expected_launch": {
    "developer": "dev",
    "owner": "<64 lowercase hex owner pubkey>",
    "agent": "<64 lowercase hex agent pubkey>",
    "channel_id": "b462f128-d11a-4ee1-951b-dcef9fccbbd6",
    "thread_root": "<64 lowercase hex event id>",
    "scope": {
      "kitchen": "kitchen-1",
      "run": "d37c716d-e5dc-4178-8bb1-1cddaaa3e383",
      "session": "session-1",
      "attempt": "attempt-1",
      "project": "ghost-kitchen"
    },
    "repository": "voltagecloud/ghost-kitchen",
    "base_ref": "main",
    "base": "<40 lowercase hex pinned base commit SHA>",
    "branch": "order-up/pa-d37c716d-d37c716d",
    "paths": [".github/workflows/ci.yml"],
    "max_expires": 1800003600
  }
}
```

### Responses

- **HTTP `200 OK`:**
  ```json
  {
    "head_commit": "<40 lowercase hex signed commit SHA>",
    "pr_url": "https://github.com/OWNER/REPO/pull/123",
    "draft_only": true,
    "merge_mode": "human_manual"
  }
  ```

- **HTTP `4xx` / `5xx` (typed sanitized error):**
  ```json
  {
    "code": "policy_denied | permission_denied | sign_failed | push_failed | pr_failed | ambiguous_outcome",
    "error": "<sanitized diagnostic without credentials or patch bytes>",
    "pushed_head": "<40-hex commit SHA or null>"
  }
  ```

| Code | Typical HTTP status | Meaning |
|---|---|---|
| `permission_denied` | `401`, `403` | Missing/wrong bearer auth, service disabled, untrusted developer/owner/controller binding, owner signature mismatch |
| `policy_denied` | `400`, `409` | Malformed request, normalized object instead of signed event, tamper, expiry, pre-retention approval, base/branch/scope drift, unapproved/mixed/privileged diff, or replay of consumed event/proposal |
| `sign_failed` | `502` | Isolated commit signing failed (`pushed_head: null`) |
| `push_failed` | `502` | Push failed and remote probe confirmed branch absent (`pushed_head: null`) |
| `pr_failed` | `502` | Branch pushed (`pushed_head` set), draft PR creation rejected |
| `ambiguous_outcome` | `409`, `502` | Competing in-flight request or uncertain push/PR/confirmation outcome (`pushed_head` preserved when known); no blind retries |

## Durable duplicate prevention and audit

- `proposals/<proposal_id>.json` is claimed atomically via `O_CREAT | O_EXCL` +
  `fsync` before signing/pushing and updated via atomic temp-file rename at
  each stage (`in_progress` -> `push_pending` -> `branch_pushed` -> `published`,
  or terminal/uncertain states).
- `replays/<event_id>.json` is consumed atomically via `O_CREAT | O_EXCL` +
  `fsync` through `VerifiedWorkflowDraftAny::into_consumed`.
- `audit.jsonl` records sanitized JSONL outcomes (`0600`, `fsync`). Credentials,
  bearer tokens, GitHub tokens, and private patch bytes are never logged.

## Private Proposal Handoff (Provider Staging -> Offline Collector -> Order Up `#402`)

Because `ProposalStore` inside the Sandbox defaults to ephemeral pod storage
(`/run/buzz-job/private/workflow-proposals`), an opt-in, disabled-by-default
provider-to-trusted-collector handoff preserves retained pairs before Sandbox
teardown without ever mounting the controller's `private_artifact_dir` inside
any Sandbox or exposing raw patches over chat, logs, event streams, or
checkpoint exports:

1. **Provider-private per-assignment staging (`ProposalHandoffStager`):**
   Configured only under root-owned `job-repositories.json`
   (`workflow_proposal.handoff: {"enabled": true, "staging_dir": "<abs-path>"}`).
   Disabled by default. When enabled on a proposal-only job, `profile.py` and
   `job-git.py` fail closed unless `scope.attempt` is a canonical positive
   decimal integer and `staging_dir` is an already-mounted, non-symlink,
   `0700` provider-private directory. On `propose_workflow`, the exact original
   `<proposal_id>.patch` and `<proposal_id>.json` bytes are staged atomically
   (`.patch` first + `fsync`, `.json` commit marker second + `fsync`) under
   `<staging_dir>/<run UUID>/<decimal attempt>/`. Ordinary jobs remain
   completely unchanged.
2. **Separate trusted offline collector (`WorkflowProposalCollector` / `workflow_publisher.py collect-proposal`):**
   Runs outside the worker with explicit opt-in (`--enabled`) and a trusted
   `0600` assignment JSON file binding `run`, `attempt`, `repository`,
   `base_ref`, `base`, `branch`, and `approved_paths`. Validates every staged
   pair against the trusted assignment (run, canonical decimal attempt,
   repository, branch, base, approved paths, `draft_only: true`, size/count
   bounds, patch SHA-256 digest, and derived 64-hex `proposal_id`), enforces
   `O_NOFOLLOW` + `st_nlink == 1` + `0700`/`0600` permissions (rejecting
   symlinks, hard links, conflicts, incomplete pairs, and cross-attempt
   substitution), and atomically exposes complete pairs into Order Up `#402`'s
   controller-private layout:
   `private_artifact_dir/<run UUID>/<decimal attempt>/<64 lowercase hex proposal_id>.json`
   and `.patch`. Identical retries and interrupted post-`.patch` collections
   recover idempotently. Delivery confers no approval or publish access.

## Rollout boundary / missing integrations

This PR delivers and tests the isolated publisher service, HTTP contract, and
opt-in provider-to-collector handoff offline. The following live integrations
and provisioning steps remain out of scope and disabled:

- Provisioning a dedicated per-assignment `0700` provider-private staging
  volume (isolated per assignment, never shared across jobs, never mounted
  into `tools`, never mounting the controller `private_artifact_dir` into any
  Sandbox) and configuring `workflow_proposal.handoff` in root-owned
  `job-repositories.json`.
- Scheduling or invoking the trusted offline collector
  (`workflow_publisher.py collect-proposal --enabled ...`) with the trusted
  assignment record before staging cleanup.
- Kubernetes Deployment, Service, NetworkPolicy, and Terraform/Helm manifests
  for `buzz-sandbox-reaper workflow-publisher`.
- Provisioning the dedicated service bearer token, scoped GitHub App/token,
  and dedicated SSH signing key in staging/production secret stores.
- Enabling the publisher URL and bearer secret on the live Order Up controller.
