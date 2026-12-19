# Multi-Project `mbx-cache` Service (`order-up-ci`)

Deploy [`ghcr.io/jdx/mbx-cache`](https://github.com/jdx/mr-boxington-cache) in the `order-up-ci` namespace alongside `ci-sccache-proxy` during migration.

## Storage and Cost Model

- **Blobs:** Existing S3 bucket in the cluster's region via **S3 VPC Gateway Endpoint** (`$0.00/GB` transfer, `$0.023/GB-mo` storage, 30-day S3 lifecycle expiry under `mbx/v1/`).
- **Metadata:** Dedicated database/schema in existing PostgreSQL (`MBX_CACHE_DATABASE_URL`) plus a daily CronJob running `mbx-cache --sweep-metadata-older-than-days 35` (keep sweep age > S3 lifecycle age).
- **TLS:** Internal cluster TLS certificate (`MBX_CACHE_TLS_CERT`, `MBX_CACHE_TLS_KEY`) signed by the same cluster CA as `ci-git-mirror`. (`mbx` refuses plain `http://` when bearer tokens are configured outside loopback.)

## Multi-Project Namespace Grants (`MBX_CACHE_TOKENS_JSON`)

Inject `MBX_CACHE_TOKENS_JSON` from a Kubernetes Secret. Each enrolled repository uses `<owner>/<repo>` as its `MBX_REMOTE_NAMESPACE`:

```json
[
  {
    "token": "<ci-ro-token>",
    "read": ["voltagecloud/*", "tee8z/*", "adbatch/*", "5day4cast/*"],
    "write": []
  },
  {
    "token": "<warmer-ghost-kitchen-token>",
    "read": ["voltagecloud/ghost-kitchen"],
    "write": ["voltagecloud/ghost-kitchen"]
  }
]
```

## Pod Template Rollout (1-Flag Cutover / Rollback)

| Workload | Key Environment Variables |
| --- | --- |
| `ci-rust` (PR verification) | `ORDER_UP_VERIFIER_CACHE_BACKEND=mbx`, `MBX_REMOTE_URL=https://mbx-cache.order-up-ci.svc:8443`, `MBX_REMOTE_NAMESPACE=<owner>/<repo>`, `MBX_REMOTE_MODE=read-only`, `MBX_REMOTE_TOKEN_FILE=/run/secrets/mbx/ro-token`, `MBX_LINKER=path:/usr/bin/mold`, `MBX_SHARED_INCREMENTAL=1` |
| `ci-rust-warmer` (`post-merge-batch` / `scheduled`) | Same, with `MBX_REMOTE_MODE=read-write`, `MBX_REMOTE_TRUST_WRITES=true`, `MBX_REMOTE_TOKEN_FILE=/run/secrets/mbx/rw-token` |
| `buzz-agent` (coding pods) | `BUZZ_MBX_ENABLE=1`, `MBX_REMOTE_URL=https://mbx-cache.order-up-ci.svc:8443`, `MBX_REMOTE_NAMESPACE=<owner>/<repo>`, `MBX_REMOTE_TOKEN_FILE=/run/secrets/mbx/ro-token` |

Setting `ORDER_UP_VERIFIER_CACHE_BACKEND=sccache` rolls any template back to `ci-sccache-proxy` immediately without rebuilding images.
