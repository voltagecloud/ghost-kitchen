# syntax=docker/dockerfile:1.7
# Slim Stage B test-runner base image (`ci-test-runner` / `ci-test-services`).
# Executes prebuilt cargo-nextest archives against localhost sidecars with
# ZERO rustc/cargo toolchain installed.
#
# Build from the repository root:
#   docker buildx build -f voltage/images/ci-base/test-runner/Dockerfile -t ci-test-runner:local .
FROM scratch AS order-up-src
FROM scratch AS sccache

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

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-test-runner" \
      org.opencontainers.image.description="Slim zero-compile Stage B test-runner image for Order Up sandboxes"

RUN apt-get update && apt-get install -y --no-install-recommends \
        bash ca-certificates coreutils curl git jq openssl \
        postgresql-client procps python3 redis-tools tar zstd \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 verifier \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp verifier

ARG TARGETARCH
RUN --mount=type=bind,source=voltage/images/ci-base/test-runner/install-tools.sh,target=/install-tools.sh \
    bash /install-tools.sh "$TARGETARCH"

COPY --from=order-up-builder /out/order-up-verifier /usr/local/bin/order-up-verifier

ENV HOME=/tmp \
    ORDER_UP_DATA_DIR=/etc/order-up \
    PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

WORKDIR /tmp
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]
