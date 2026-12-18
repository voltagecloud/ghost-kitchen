# Staging CI Cluster Service Images (`ci-services`)

Container images backing the in-cluster Order Up CI namespace:

| Image | Directory | Purpose |
| --- | --- | --- |
| `ci-controller` | [`controller/`](controller/) | Shared `order-up-server` controller built from the pinned Order Up revision (`order-up-source.env`). |
| `ci-git-mirror` | [`git-mirror/`](git-mirror/) | Dual-port TLS Git mirror (`:8444` RO fetch, `:8443` authenticated `refs/order-up/verify/*` push) + upstream syncer. |
| `ci-sccache-proxy` | [`sccache-proxy/`](sccache-proxy/) | Two-tier L1 NVMe + L2 S3 WebDAV cache with split RO (`:8080`) and RW (`:8081`) listeners. |
| `ci-artifact-proxy` | [`artifact-proxy/`](artifact-proxy/) | HMAC-SHA256-verified Stage A -> Stage B `cargo-nextest` archive store (L1 + S3 L2). |
| `ci-dep-proxy` | [`dep-proxy/`](dep-proxy/) | Allowlisted pull-through dependency mirror (`crates.io`, `npm`, `go`, `pypi`, `rustsec`) backed by L1 + S3. |
| `ci-seed-sync` | [`seed-sync/`](seed-sync/) | DaemonSet worker atomically syncing S3 warm Rust seeds onto node NVMe (`/var/lib/ci-nvme/seeds`). |
| `ci-kubectl-scaler` | [`kubectl-scaler/`](kubectl-scaler/) | Minimal pinned `kubectl` image for the active-hours `ci-placeholder` CronJob scaler. |

All images run non-root (`10001:10001`), support `readOnlyRootFilesystem: true`, drop all Linux capabilities, and include offline contract tests (`test-image.sh`).
