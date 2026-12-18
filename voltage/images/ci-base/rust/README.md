# `ci-rust` Reusable Base Image

`ci-rust` is a repo-agnostic CI build and lint image shared across Order Up
`SandboxTemplate` pools (`ci-rust` and `ci-rust-warmer`).

## Design Guarantees

- **Zero repository lockfiles baked in:** No `Cargo.lock`, `pnpm-lock.yaml`,
  or repository source is copied into the image. Dependency caches and warm
  `target/` seeds enter at runtime via read-only NVMe XFS reflink mounts
  (`/var/lib/ci-nvme/seeds`), `dep-proxy`, and `sccache`.
- **Toolchain parity:** Uses the exact Rust toolchain version pinned in
  `rust-toolchain.toml` (`1.98.1`) and `voltage/images/buzz-agent/Dockerfile`,
  with `rustfmt`, `clippy`, native `mold`, and `sccache` pre-installed for
  both `linux/amd64` and `linux/arm64`.
- **Verifier entrypoint:** Builds `order-up-verifier` from
  `voltage/images/paseo-daemon/order-up-source.env` (or an explicit
  `--build-context order-up-src=...` override) and runs as UID/GID `10001`
  with `ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]`.

## Included Toolchain & Utilities

- Rust `1.98.1` (`/opt/rust/bin`: `rustc`, `cargo`, `rustfmt`, `clippy`)
- Linker & build acceleration: `mold` (via `clang -fuse-ld=mold`), `sccache` `v0.18.0`, `cargo-nextest` `0.9.136`, `cargo-deny` `0.19.0`, `just`
- JS/Web & scripting: Node 22, `pnpm` `11.4.0`, `python3`, `ruby`
- Helm & linting: `helm` `v3.16.4`, `helm-unittest` `v0.8.2` (`HELM_PLUGINS=/opt/helm/plugins`), `ct` `v3.15.0` (`/etc/ct/` + `yamllint` + `yamale`), `hadolint` `v2.16.1`
- Database & service clients: `pgschema` `v1.13.3`, `psql` (`postgresql-client`), `redis-cli` (`redis-tools`)
- Verifier binary: `order-up-verifier`

## Building Locally

From the repository root:

```bash
# Using the pinned order-up archive in voltage/images/paseo-daemon/order-up-source.env:
docker buildx build --load \
  -f voltage/images/ci-base/rust/Dockerfile \
  -t ci-rust:local .

# Or using a local order-up checkout:
docker buildx build --load \
  -f voltage/images/ci-base/rust/Dockerfile \
  --build-context order-up-src=/path/to/order-up \
  -t ci-rust:local .
```
