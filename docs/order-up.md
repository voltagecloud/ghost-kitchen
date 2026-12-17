# Ghost Kitchen with Order Up

Use `ghost-kitchen` as the Order Up target ID and `voltagecloud/ghost-kitchen`
as the GitHub repository. The [registry example](../deploy/order-up/projects.example.toml)
identifies the project. The [stage manifest](../.order-up.toml) defines the checks.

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
| Order Up verification | Scoped Rust units, web and admin checks, Paseo packaging, image inputs and Helm packaging |
| GitHub Actions | `ghost-kitchen CI` reports `CI Result`, including PostgreSQL and live relay integration when selected |
| Other Actions workflows | `ghost-kitchen Helm chart` renders fixtures and runs chart tests. `ghost-kitchen Order Up verifier` builds and smoke-tests an offline verifier on ARM64. |

The Helm packaging check compares the parent chart's image settings before
and after packaging. In a clean Order Up checkout it creates temporary
subcharts with only the names and versions from `Chart.lock`. GitHub Actions
downloads the real dependencies, repeats the packaging check and renders
the chart. Only the test helper uses temporary subcharts.

The offline verifier has no Docker socket or live database. Keep the
service-backed suites on GitHub Actions until equivalent capacity exists.
The optional runner variables are `GHOST_KITCHEN_RUST_TEST_RUNNER` and
`GHOST_KITCHEN_IMAGE_RUNNER`. Use isolated runners for untrusted pull requests.
The workflows do not publish images or deploy a cluster.
