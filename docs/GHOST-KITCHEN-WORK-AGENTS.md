# Ghost Kitchen work agent handoff

**Private source handoff · December 16, 2026**

Use [voltagecloud/ghost-kitchen](https://github.com/voltagecloud/ghost-kitchen)
on `main` for new work. The Order Up target and preferred CLI are both
`ghost-kitchen`. This handoff lives on a separate branch for sharing.

[GitHub CI passed](https://github.com/voltagecloud/ghost-kitchen/actions/runs/49897743900)
on the merged revision. The optional live Order Up rehearsal was deferred.
GitHub requires `CI Result` on a current branch. A passing isolated Order Up
receipt has not been demonstrated. Keep the original and new repositories private.

## Deployment scope

Build from [the verified merge](https://github.com/voltagecloud/ghost-kitchen/commit/da7f8e79b6bfaa688587326a440be841849dcd6a)
at `da7f8e79b6bfaa688587326a440be841849dcd6a`. The reviewed change in
[PR #2](https://github.com/voltagecloud/ghost-kitchen/pull/2) adds package
identity assertions. The application comes from the signed import.
The SDK and worker changes in [PR #3](https://github.com/voltagecloud/ghost-kitchen/pull/3) and [PR #4](https://github.com/voltagecloud/ghost-kitchen/pull/4) are outside this revision.

The repository move does not publish images or deploy a cluster. The operator
can follow [remote agent setup](https://github.com/voltagecloud/ghost-kitchen/blob/da7f8e79b6bfaa688587326a440be841849dcd6a/voltage/remote-agents.md)
to [build and pin images](https://github.com/voltagecloud/ghost-kitchen/blob/da7f8e79b6bfaa688587326a440be841849dcd6a/voltage/images/README.md).
The [Helm chart](https://github.com/voltagecloud/ghost-kitchen/tree/da7f8e79b6bfaa688587326a440be841849dcd6a/deploy/charts/buzz)
covers the relay. Verify a private thread using the
[onboarding guide](https://github.com/voltagecloud/ghost-kitchen/blob/da7f8e79b6bfaa688587326a440be841849dcd6a/voltage/onboarding.md).

The scheduled dependency check flagged `lru` 0.16.4 (RUSTSEC-2026-0253)
and `tokio` 1.52.3 (RUSTSEC-2026-0386). Resolve the findings and rerun
the dependency check before production use.

## Check hosted Voltage access

The builder registry is configured. Hosted Voltage permissions still need
confirmation in each worker environment. Adding a workspace source does
not grant GitHub access. Use a worker with its own authorized branch access.
Report missing access to the operator without sending credentials.

Ask the operator to confirm the settings for each service in use.

- **Controller reads.** The [GitHub App grant and
  `GITHUB_READ_TOKEN_REPOSITORIES`](https://github.com/voltagecloud/ghost-kitchen/blob/da7f8e79b6bfaa688587326a440be841849dcd6a/voltage/images/paseo-daemon/order-up.md)
  both include `voltagecloud/ghost-kitchen`. Keep the reader read-only.
  Use the enrolled builder for verification status writes.
- **Fleet visibility.** The source's `target_repositories` maps
  `ghost-kitchen` to `voltagecloud/ghost-kitchen`, and the caller's
  `allowed_repos` includes that repository. This controls which records
  the caller sees. It grants no Git access.
- **Signed dispatch.** If already enabled, the controller's
  [`ORDER_UP_DISPATCH_SCOPE`](https://github.com/tee8z/order-up/blob/388cc0662ff7c23c9928fec29c9476e3428c0faf/docs/operations.md)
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
The root stays fixed as `main` advances. For a reproducible deployment build,
run the following in the clean clone. For development, branch from current
`origin/main` instead.

```sh
revision=da7f8e79b6bfaa688587326a440be841849dcd6a
git merge-base --is-ancestor "$revision" origin/main &&
git switch --detach "$revision" &&
test "$(git rev-parse HEAD^{tree})" = 47fd7e44d39e67c591f552d0fc174044e2b166df
```

Keep previous checkouts intact. Port only reviewed file changes. Leave old
history, tags, artifacts, credentials and private deployment configuration
behind. Existing `buzz` commands, `BUZZ_*` settings, `buzz://` links and
the `buzz-setup` plugin ID remain compatible. Keep existing identities.

## Submit one task per branch

1. Read [AGENTS.md](https://github.com/voltagecloud/ghost-kitchen/blob/main/AGENTS.md),
   [CONTRIBUTING.md](https://github.com/voltagecloud/ghost-kitchen/blob/main/CONTRIBUTING.md)
   and the [Order Up workflow](https://github.com/voltagecloud/ghost-kitchen/blob/main/docs/order-up.md).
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

This handoff authorizes no releases, deployments or access changes.
Leave installed agents unchanged until the operator schedules the rollout.
