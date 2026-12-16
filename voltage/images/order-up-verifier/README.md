# Order Up verifier

This standalone image runs one verification claim in a fresh Kubernetes sandbox.
Build it separately from the coding agents and Paseo daemon.
The ARM64 workflow uses the daemon's pinned Order Up archive.
On relevant pull requests it builds the verifier and tests offline claims on a native runner.
The workflow has no publishing step. Provision the pool separately after verifying the image digest and mirror.

## Build and test

Use a reviewed Ghost Kitchen checkout and the trusted Order Up revision that matches
the controller and includes `order-up-verifier sandbox`. From the Ghost Kitchen
repository root, choose one Order Up source.
For a clean local checkout, run

```bash
docker buildx build --load -f voltage/images/order-up-verifier/Dockerfile \
  --build-context order-up-src=/absolute/path/to/order-up \
  -t order-up-verifier:local .
```

For an archive, export a public HTTPS `ORDER_UP_TARBALL_URL` and its independently
reviewed lowercase `ORDER_UP_TARBALL_SHA256`. Use a tar.gz with one top-level
directory. Never include credentials in build arguments.

```bash
docker buildx build --load -f voltage/images/order-up-verifier/Dockerfile \
  --build-arg ORDER_UP_TARBALL_URL --build-arg ORDER_UP_TARBALL_SHA256 \
  -t order-up-verifier:local .
bash voltage/images/order-up-verifier/test-image.sh order-up-verifier:local
```

The build seeds dependencies from Ghost Kitchen's lockfiles and the public RustSec
database. A build step with networking disabled resolves Cargo metadata
against placeholder targets, restores the frozen web workspace and loads
the advisory database using a small probe crate. Rebuild for dependency or
patch changes and refresh advisories regularly with `--no-cache-filter seeds`.
Missing packages and stale advisories can fail verification offline.

Run the same smoke test after either build on native Linux amd64 or arm64. It disables
networking, checks that an idle worker fails, then checks passing and failing
claims against a disposable Git mirror. It exercises tool startup and the result
format. It does not run the full Ghost Kitchen suite or exercise cluster admission.

## Pod contract

- Set the controller's `remote_verifier` to `sandbox` and `remote_verifier_template`
  to a dedicated v1beta1 SandboxWarmPool name. Set `replicas: 0` and point its
  `sandboxTemplateRef` at a fresh pod template with `restartPolicy: Never`.
  Restrict claim overrides to `ORDER_UP_VERIFY` and the
  `sandbox.users.io/order-up-verification` label.
- Pin the image by digest. Name its container `verifier` and keep the default
  `order-up-verifier sandbox` entrypoint. The controller checks the exit code
  and the bounded receipt in `/dev/termination-log`. Keep the default file
  termination policy and allow the worker to write that file.
- Run as UID/GID 10001 with a read-only root filesystem, no capabilities, no
  privilege escalation and `automountServiceAccountToken: false`. Omit agent,
  cloud, signing, tracker and forge credentials. Mount a private, executable
  `emptyDir` at `/tmp` with `fsGroup: 10001` for HOME, checkout and build caches.
  Discard it after each claim.
- Mount trusted `projects.toml`, `types/` and any fallback manifests read-only
  under `/etc/order-up` (`ORDER_UP_DATA_DIR`). Use the controller's exact target
  profile and policy files. Keep secrets out of this mount.
- Serve both requested Git objects anonymously. For private sources, set
  `GIT_CONFIG_GLOBAL=/etc/order-up/gitconfig` with a read-only
  Git `url.<mirror>.insteadOf` mapping from
  the canonical GitHub HTTPS URL or the enrolled Git remote to an HTTPS or
  read-only filesystem mirror. Keep upstream authentication on the mirror.

## Ghost Kitchen stage requirements

Allow egress only to DNS and the read-only Git mirror. The launcher copies
the packaged Cargo and RustSec caches into disposable scratch before
each claim. Cargo and cargo-deny run offline. The image includes the Rust toolchain,
nextest, cargo-deny, just, Node, pnpm, Python, Ruby, Helm and native build tools.
The build runs a frozen pnpm install with lifecycle scripts disabled.
Before each web check, the wrapper compares the lockfile, manifests, patch and
workspace configuration against the build inputs. It restores the linked modules
from the image only for matching inputs. Rebuild the image when they change. The image supplies no live databases, Docker socket or cluster access.

Set CPU, memory and ephemeral storage limits for the caches, checkout and compiled
artifacts. Ghost Kitchen's unit stage declares six jobs and 8 GiB per shard.
Allow room for worker overhead. Each phase uses the shortest selected stage
timeout, defaulting to one hour. A missing object, policy mismatch or lost pod
fails verification.
