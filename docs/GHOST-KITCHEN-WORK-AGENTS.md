# Ghost Kitchen work agent handoff

Use the public [voltagecloud/ghost-kitchen](https://github.com/voltagecloud/ghost-kitchen)
repository on `main` for new work. The Order Up target and preferred CLI
are both `ghost-kitchen`. Start with the [signed import](#start-from-the-signed-import)
and follow the [contribution rules](../CONTRIBUTING.md#license) when porting work.

## Check hosted access

Adding a workspace source does not grant GitHub access. Use a worker with
its own authorized branch access.
Report missing access to the operator without sending credentials.

Ask the operator to confirm the settings for each service in use.

- **Controller reads and worker writes.** The [GitHub App grant and
  `GITHUB_READ_TOKEN_REPOSITORIES`](../voltage/images/paseo-daemon/order-up.md)
  both include `voltagecloud/ghost-kitchen`. Keep the controller reader read-only
  (`GITHUB_READ_TOKEN_FILE`). Remote Ghost Kitchen Sandboxes perform signed pushes,
  draft PR creation, and controller-authorized open-PR revisions
  (`BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION`). Use the enrolled builder for verification
  status writes.
- **Direct job control and telemetry.** Order Up can call `buzz-sandbox-reaper serve`
  directly (`POST /v1/jobs/start` and `POST /v1/jobs/stop`) and receive telemetry on
  `POST /api/v1/job-events` without `buzz-job-receiver` or `Op::JobBind`. See
  [Ghost Kitchen with Order Up](order-up.md) for the direct flow and the grant-only
  NIP-JE relay path.
- **Fleet visibility.** The source's `target_repositories` maps
  `ghost-kitchen` to `voltagecloud/ghost-kitchen`, and the caller's
  `allowed_repos` includes that repository. This controls which records
  the caller sees. It grants no Git access.
- **Signed dispatch (relay fallback).** If legacy relay dispatch is enabled, the
  controller's [`ORDER_UP_DISPATCH_SCOPE`](https://github.com/tee8z/order-up/blob/b2c8c4651c3a6f163cb5e1049c95ff3033a85ede/docs/operations.md)
  must match the relay enrollment for this target and repository. Leave
  dispatch off where it is disabled.

## Start from the signed import

Use a fresh directory in an authorized worker workspace.

```sh
git clone --branch main --no-tags https://github.com/voltagecloud/ghost-kitchen.git &&
cd ghost-kitchen &&
test "$(git rev-list --max-parents=0 origin/main)" = 18336fd7cce1e141e0a3e66899e0f8a0135b15a1
```

Stop if the clone or root check fails. GitHub verified the
[signed import](https://github.com/voltagecloud/ghost-kitchen/commit/18336fd7cce1e141e0a3e66899e0f8a0135b15a1).
The root stays fixed as `main` advances. Branch from current `origin/main`.

Order Up job Sandboxes skip the clone and the root check. The Sandbox
starts in a shallow checkout of the base commit that Order Up selected.
Order Up verifies that the pushed candidate descends from that base, so
the root commit is not in the checkout and must not be requested. Do not
ask the operator to confirm the root. Do not deepen or re-clone the
repository to run the check.

Keep previous checkouts intact. Port only reviewed file changes. Leave old
history, tags, artifacts, credentials and private deployment configuration
behind. Existing `buzz` commands, `BUZZ_*` settings, `buzz://` links and
the `buzz-setup` plugin ID remain compatible. Keep existing identities.

## Submit one task per branch

1. Read [AGENTS.md](../AGENTS.md), [CONTRIBUTING.md](../CONTRIBUTING.md)
   and the [Order Up workflow](order-up.md).
2. Branch from current `origin/main`. Run targeted tests and `just ci` before
   pushing a signed commit. Open a draft PR against `main`.
3. Obtain an independent review comment naming the reviewer and full commit
   SHA. When isolated verification is available, request it and match its
   receipt to the proposed tree.
4. Report the PR URL, head SHA, checks, review and verification outcome.
   Keep the PR in draft if a required check or review is missing.
   Queue only a reviewed, passing PR. Leave queued branches untouched.

Use the commands below on a controller with isolated verification enabled.
Substitute your PR number and check the receipt after verification finishes.
If a hosted controller only reads GitHub checks, request verification from
the enrolled builder and keep the PR in draft until it reports back.

```sh
repo=voltagecloud/ghost-kitchen
pr=YOUR_PR_NUMBER
order-up-pr plan --base origin/main --rev HEAD --tier verification
order-up-pr verify "$pr" --repo "$repo"
order-up-pr receipts "$pr" --repo "$repo" --tree "$(git rev-parse HEAD^{tree})"
order-up-pr status "$pr" --repo "$repo"
```

If the base branch advances before queueing, rebase and verify the new tree.
Check which jobs ran. GitHub's `CI Result` accepts path-based skips, so
report the local `just ci` outcome separately.

## Operator rollout

Merging a PR does not publish images or deploy a cluster. Choose a reviewed
revision, check its dependency scan, and validate restricted-PSA handoffs locally
with [deploy/local/k3d-e2e](../deploy/local/k3d-e2e/README.md). Follow
[remote agent setup](../voltage/remote-agents.md) to
[build and pin images](../voltage/images/README.md). The
[Helm chart](../deploy/charts/buzz/README.md) covers the relay, optional warm
Sandbox pools (`.Values.warmPool`), and optional cluster bare Git mirrors
(`.Values.gitMirror`). Verify a private thread using the
[onboarding guide](../voltage/onboarding.md) before switching installed agents.
