# syntax=docker/dockerfile:1.7
# In-cluster reaper for ended and orphaned Buzz Agent Sandbox sessions.
# Build from the repository root so the image packages the checked-out Buzz
# source; Dockerfile.dockerignore next to this file selects the context.
# CI replaces this empty stage with a directory that holds sccache, and
# scripts/with-sccache.sh then caches Rust compilation. Local builds compile
# without a cache.
FROM scratch AS sccache

# The Rust version matches rust-toolchain.toml, so cargo does not download
# another toolchain at build time.
FROM rust:1.98.1-alpine3.22@sha256:a1796ca6fa216d6727b5f61c69e4c665b120b1a4dcb969639e2f25f1ed309456 AS builder
RUN apk add --no-cache build-base cmake git musl-dev perl pkgconf
WORKDIR /build
ENV CARGO_INCREMENTAL=0
# Two jobs fit a small builder's memory; CI passes more on larger runners.
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
COPY . .
# The musl target links statically, so the runtime image needs no libc.
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    sh /tmp/with-sccache.sh cargo build --locked --release -p buzz-sandbox-reaper --bin buzz-sandbox-reaper \
    && strip target/release/buzz-sandbox-reaper

# Resolve the worker's exact Codex package without installing Node, running
# lifecycle scripts or including other tools in the manager runtime.
FROM --platform=$BUILDPLATFORM node:22-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1 AS app-inventory
ARG TARGETARCH
WORKDIR /inventory
COPY voltage/images/buzz-agent/package-lock.json ./
RUN node --input-type=module <<'JS'
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
const arch = { amd64: "x64", arm64: "arm64" }[process.env.TARGETARCH];
const { packages } = JSON.parse(readFileSync("package-lock.json", "utf8"));
const { resolved, integrity } = packages["node_modules/@openai/codex-linux-" + arch];
const response = await fetch(resolved);
if (!response.ok) throw new Error("Codex download failed");
const data = Buffer.from(await response.arrayBuffer());
if ("sha512-" + createHash("sha512").update(data).digest("base64") !== integrity) {
    throw new Error("Codex integrity mismatch");
}
writeFileSync("codex.tgz", data);
JS
RUN tar -xzf codex.tgz --wildcards 'package/vendor/*/bin/codex' \
    && cp package/vendor/*/bin/codex /inventory/codex

FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab
LABEL maintainer="Voltage <hello@voltage.cloud>"
COPY --from=builder /build/target/release/buzz-sandbox-reaper /usr/local/bin/buzz-sandbox-reaper
COPY --from=app-inventory /inventory/codex /usr/local/bin/codex
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/buzz-sandbox-reaper"]
CMD ["reconcile"]
