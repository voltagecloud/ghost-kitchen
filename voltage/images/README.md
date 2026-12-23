# Remote agent images

## Build and test locally

Build from the repository root. The [agent instructions](buzz-agent/README.md#build-and-test)
include an empty skills context for local builds. Use separate images for the
[manager and reaper](buzz-sandbox-reaper/Dockerfile) and the
[Paseo daemon](paseo-daemon/README.md#build-and-validation).
Review each image's external dependencies before building. The daemon's
optional Order Up integration uses a [pinned source archive](paseo-daemon/order-up-source.env).

For the [relay](../../Dockerfile), build the runtime target and keep it local
until you have reviewed the image and its configuration.

```sh
docker build --target runtime -t buzz-relay:local .
```

## Deploying a digest

Push reviewed images to a registry you control. Record the resulting
`repository@sha256:…` references independently of mutable tags. Supply the
relay repository and digest to Helm and the agent reference to the manager's
`provider_config.image`. Test a new session before retiring older images.
Keep old digests available for rollback and checkpoint recovery.

## CI validation and opt-in publishing

[`.github/workflows/images.yml`](../../.github/workflows/images.yml) builds
and contract-tests changed images natively on `linux/arm64` on pull requests
with read-only permissions, no cloud credentials, and an empty skills context.

After the Order Up daemon passes its contract tests in a manual run on
`main`, BuildKit exports the `order-up-dist` stage to the GitHub Actions cache.
Only the public, pinned plugin and executable are in this stage. To populate
the cache without publishing, select only the Order Up daemon and leave
`publish` off. A pull request can reuse that stage while the source pin,
toolchain and build inputs match. On a miss it compiles from source. Every
build still tests the final image. Publication never imports this cache.

Publishing requires a manual `workflow_dispatch` run on `main` with
`publish=true` and the repository variable `GHOST_KITCHEN_STAGING_PUBLISH=true`.
Operators supply cloud credentials and target repository names through
repository secrets (`GHOST_KITCHEN_PUBLISH_ROLE`, `GHOST_KITCHEN_AWS_REGION`,
`GHOST_KITCHEN_AGENT_REPO`, `GHOST_KITCHEN_PASEO_DAEMON_REPO`,
`GHOST_KITCHEN_REAPER_REPO`, and `GHOST_KITCHEN_FLEET_REPO`), plus optional
main-locked skills settings (`GHOST_KITCHEN_SKILLS_ENVIRONMENT` variable and
environment secrets `GHOST_KITCHEN_SKILLS_OWNER`, `GHOST_KITCHEN_SKILLS_REPO`,
`AGENT_IMAGE_APP_CLIENT_ID`, and `AGENT_IMAGE_APP_PRIVATE_KEY`). The publish
job runs the full contract and packaged-tool test suite before assuming cloud
credentials, writes immutable `gk-<sha>` tags, and deploys nothing. Keep
`buzz_sandbox_reaper` off until shared-task attestation (`BUZZ_AUTH_TAG`),
gateway adoption, and rollback are verified.

### Relay image

[`.github/workflows/relay-image.yml`](../../.github/workflows/relay-image.yml)
builds the root Dockerfile's `runtime` target on `linux/arm64` and runs
[`test-relay-image.sh`](test-relay-image.sh). Pull requests run it when they
change the Dockerfile or the image build scripts. To build other changes, start
a manual run with `publish` off.

Publishing requires a manual run on `main` with `publish=true` and the
repository variable `GHOST_KITCHEN_RELAY_PUBLISH=true`. Set the repository
secrets `GHOST_KITCHEN_RELAY_PUBLISH_ROLE` and `GHOST_KITCHEN_RELAY_REPO`. The
workflow also uses `GHOST_KITCHEN_AWS_REGION`. Use a role that can push only to
the relay repository, not the role in `GHOST_KITCHEN_PUBLISH_ROLE`. Without the
variable, or on another branch, the run only builds and tests the image.

This workflow uses no shared compiler or layer cache, because unmerged branches
can write to those caches.

The job writes an immutable `gk-<sha>` tag, prints the digest in the run
summary, and deploys nothing. The smoke test does not start the relay, because
the relay needs PostgreSQL, Redis and object storage. Test the digest against
those services before you deploy it.
