# syntax=docker/dockerfile:1.7
# Runner for the Order Up repository's own checks (`ci-order-up`).
#
# Verifier pods have no internet access. This image replaces the repository's
# Nix dev shell with the same tool versions, and carries its locked flake inputs
# so `nix eval` works offline. Rebuild it when the pinned flake.lock,
# rust-toolchain.toml or dev shell versions change.
#
# Build from the repository root:
#   docker buildx build -f voltage/images/ci-base/order-up/Dockerfile -t ci-order-up:local .
FROM scratch AS order-up-src
FROM scratch AS sccache

# rust-toolchain.toml in Order Up pins this version.
FROM rust:1.95.0-slim-trixie@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS order-up-builder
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
    bash /build.sh \
    && if [ -d /source ]; then src=/source; else src=/src; fi \
    && install -D -m 0644 -t /out/flake "$src/flake.nix" "$src/flake.lock" \
    && grep -qx 'channel = "1.95.0"' "$src/rust-toolchain.toml"

FROM rust:1.95.0-slim-trixie@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS toolchain
RUN rustup component add rustfmt clippy && mv "$(rustc --print sysroot)" /opt/rust

# Copy the locked inputs into a compressed binary cache, and Nix's own closure.
FROM nixos/nix:2.31.2@sha256:29fc5fe207f159ceb0143c25c19c774062fee02ce5eda118f3067547b3054894 AS flake
COPY --from=order-up-builder /out/flake /flake
COPY voltage/images/ci-base/order-up/archive-flake.sh /archive-flake.sh
RUN bash /archive-flake.sh /flake /out

FROM node:22-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-order-up" \
      org.opencontainers.image.description="Offline runner for the Order Up repository's checks"

RUN apt-get update && apt-get install -y --no-install-recommends \
        bash build-essential ca-certificates coreutils curl gawk git jq just libssl-dev \
        openssh-client pkg-config procps python3 ripgrep sqlite3 tar unzip zstd \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 verifier \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp verifier

ARG TARGETARCH
RUN --mount=type=bind,source=voltage/images/ci-base/order-up/install-tools.sh,target=/install-tools.sh \
    bash /install-tools.sh "$TARGETARCH"

COPY --from=toolchain /opt/rust /opt/rust
COPY --from=flake /out/nix-closure /nix/store
COPY --from=flake /out/bin/nix /usr/local/bin/nix
COPY --from=flake /out/runner /usr/local/share/order-up-runner
COPY voltage/images/ci-base/order-up/runner.env /usr/local/share/order-up-runner/env
COPY --from=order-up-builder /out/order-up-verifier /usr/local/bin/order-up-verifier

ENV HOME=/tmp \
    ORDER_UP_DATA_DIR=/etc/order-up \
    CARGO_INCREMENTAL=0 \
    PATH=/opt/rust/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

WORKDIR /tmp
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]
