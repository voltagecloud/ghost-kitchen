# Reusable CI Base Images (`ci-base`)

This directory defines repo-agnostic base images shared by Order Up staging CI
`SandboxTemplate` pools:

| Image | Dockerfile | Sandbox Templates | Purpose |
| --- | --- | --- | --- |
| `ci-rust` | [`rust/Dockerfile`](rust/Dockerfile) | `ci-rust`, `ci-rust-warmer` | Stage A compilation (`build-archive.sh`), lints (`fmt`, `deny`, `clippy`), web checks, Helm checks, and `main` cache warming. |
| `ci-test-runner` | [`test-runner/Dockerfile`](test-runner/Dockerfile) | `ci-test-runner`, `ci-test-services` | Slim Stage B test execution from prebuilt `cargo-nextest` archives with **zero `rustc`/`cargo` toolchain**. |
| `ci-order-up` | [`order-up/Dockerfile`](order-up/Dockerfile) | `ci-order-up` | Offline runner for the `tee8z/order-up` repository's own checks: its pinned Rust version, `cargo-deny`, `gitleaks`, DuckDB and Nix with the locked flake inputs. |
| `ci-builder` | [`builder/Dockerfile`](builder/Dockerfile) | `ci-builder` | Phase 2 rootless OCI image builder client (`buildctl` + `hadolint`, zero Docker socket) targeting in-cluster `buildkitd`. |

Except for the flake inputs in `ci-order-up`, no image bakes in repository lockfiles (`Cargo.lock`, `pnpm-lock.yaml`) or
repository source trees. Both images build `order-up-verifier` from the shared
pin in [`voltage/images/paseo-daemon/order-up-source.env`](../paseo-daemon/order-up-source.env)
(or `--build-context order-up-src=...`) and support native `linux/amd64` and
`linux/arm64`.

See [`rust/README.md`](rust/README.md) for `ci-rust` tool versions and build
examples.
