# syntax=docker/dockerfile:1.7
# Repo-agnostic Rust/Node/Helm CI base image (`ci-rust` / `ci-rust-warmer`).
# Intentionally bakes NO repository lockfiles (`Cargo.lock`, `pnpm-lock.yaml`)
# or source trees; dependency caches enter at runtime via NVMe seeds, dep-proxy,
# and sccache.
#
# Build from the repository root:
#   docker buildx build -f voltage/images/ci-base/rust/Dockerfile -t ci-rust:local .
FROM scratch AS order-up-src
FROM scratch AS sccache

# Exact pinned Rust toolchain matching rust-toolchain.toml and buzz-agent.
FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS order-up-builder
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential ca-certificates cmake curl libssl-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
ARG CARGO_BUILD_JOBS=2
ENV CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
ARG ORDER_UP_TARBALL_URL=""
ARG ORDER_UP_TARBALL_SHA256=""
RUN --mount=type=bind,from=order-up-src,target=/src \
    --mount=type=bind,source=voltage/images/paseo-daemon/order-up-source.env,target=/order-up-source.env \
    --mount=type=bind,source=voltage/images/ci-base/build-order-up-verifier.sh,target=/build.sh \
    --mount=type=bind,source=scripts/with-sccache.sh,target=/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    --mount=type=cache,target=/usr/local/cargo/registry \
    bash /build.sh

# Copy the direct compiler sysroot (with rustfmt & clippy), not rustup proxies
# that require a writable RUSTUP_HOME inside an ephemeral /tmp home.
FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS toolchain
RUN rustup component add rustfmt clippy && mv "$(rustc --print sysroot)" /opt/rust

FROM node:22-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-rust" \
      org.opencontainers.image.description="Repo-agnostic Rust/Node/Helm CI base image for Order Up sandboxes"

RUN apt-get update && apt-get install -y --no-install-recommends \
        bash build-essential ca-certificates clang cmake coreutils curl ffmpeg git jq just \
        libssl-dev mold openssh-client pkg-config postgresql-client procps protobuf-compiler \
        python3 python3-venv python3-yaml redis-tools ruby sqlite3 tar unzip yamllint zstd \
    && rm -rf /var/lib/apt/lists/* \
    && npm install --global --prefix /opt/pnpm --ignore-scripts --no-audit --no-fund pnpm@11.4.0 \
    && ln -s /opt/pnpm/bin/pnpm /usr/local/bin/pnpm \
    && python3 -m venv /opt/ct-venv \
    && /opt/ct-venv/bin/pip install --no-cache-dir yamale==6.0.0 \
    && ln -s /opt/ct-venv/bin/yamale /usr/local/bin/yamale \
    && groupadd --gid 10001 verifier \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp verifier

ARG TARGETARCH
RUN --mount=type=bind,source=voltage/images/ci-base/rust/install-tools.sh,target=/install-tools.sh \
    bash /install-tools.sh "$TARGETARCH"

COPY --from=toolchain /opt/rust /opt/rust
COPY --from=order-up-builder /out/order-up-verifier /usr/local/bin/order-up-verifier

ENV HOME=/tmp \
    ORDER_UP_DATA_DIR=/etc/order-up \
    ORDER_UP_VERIFIER_MBX_SHIM_DIR=/usr/local/libexec/mbx \
    HELM_PLUGINS=/opt/helm/plugins \
    CARGO_INCREMENTAL=0 \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    PATH=/opt/rust/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

WORKDIR /tmp
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]
