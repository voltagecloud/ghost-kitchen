# syntax=docker/dockerfile:1.7
FROM scratch AS order-up-src
FROM scratch AS sccache

FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential ca-certificates cmake curl libssl-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
ARG CARGO_BUILD_JOBS=2
ENV CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
ARG ORDER_UP_TARBALL_URL=""
ARG ORDER_UP_TARBALL_SHA256=""
RUN --mount=type=bind,from=order-up-src,target=/src \
    --mount=type=bind,source=voltage/images/order-up-verifier/build.sh,target=/build.sh \
    --mount=type=bind,source=scripts/with-sccache.sh,target=/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    --mount=type=cache,target=/usr/local/cargo/registry \
    sh /build.sh

# Stages run with a cleared environment. Copy the compiler, not rustup proxies
# that would look for a toolchain in the ephemeral home.
FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS toolchain
RUN rustup component add rustfmt clippy && mv "$(rustc --print sysroot)" /opt/rust

FROM node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa AS tools
RUN apt-get update && apt-get install -y --no-install-recommends \
        bash build-essential ca-certificates clang cmake curl ffmpeg git jq just \
        libssl-dev mold openssh-client pkg-config procps protobuf-compiler python3 ruby sqlite3 unzip \
    && rm -rf /var/lib/apt/lists/* \
    && npm install --global --prefix /opt/pnpm --ignore-scripts --no-audit --no-fund pnpm@11.4.0 \
    && groupadd --gid 10001 verifier \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp verifier
ARG TARGETARCH
RUN --mount=type=bind,source=voltage/images/order-up-verifier/install-tools.sh,target=/install-tools.sh \
    sh /install-tools.sh "$TARGETARCH" && mv /usr/local/bin/cargo-deny /opt/cargo-deny
COPY --from=toolchain /opt/rust /opt/rust
COPY --chmod=0755 voltage/images/order-up-verifier/pnpm /usr/local/bin/pnpm
COPY --chmod=0755 voltage/images/order-up-verifier/cargo-deny /usr/local/bin/cargo-deny
ENV HOME=/tmp \
    ORDER_UP_DATA_DIR=/etc/order-up \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    PATH=/opt/rust/bin:${PATH}
WORKDIR /tmp
USER 10001:10001

# Only dependency metadata and the reviewed patch enter this stage. No
# compiler cache credentials, workspace source, build scripts or npm hooks.
FROM tools AS seeds
RUN --mount=type=bind,target=/inputs \
    python3 /inputs/voltage/images/order-up-verifier/seed.py
FROM seeds AS verified
COPY --from=seeds /tmp/web-deps /opt/web-deps
# Recreate the writable caches from only what will ship. Resolve the full
# locked workspace, restore the linked web packages and open the advisory database.
RUN --network=none cp -R /tmp/seeds/. /tmp/ \
    && cd /tmp/ghost-kitchen \
    && cargo metadata --frozen --format-version 1 >/dev/null \
    && timeout 60 pnpm -C web exec tsc --version \
    && timeout 60 pnpm -C admin-web exec tsc --version \
    && echo changed >>pnpm-lock.yaml \
    && if pnpm -C web exec tsc --version; then exit 1; fi \
    && cd /tmp/probe && cargo-deny check advisories

FROM tools
COPY --from=verified /tmp/seeds /opt/seeds
COPY --from=verified /opt/web-deps /opt/web-deps
COPY --from=builder /out/order-up-verifier /opt/order-up-verifier
COPY --chmod=0755 voltage/images/order-up-verifier/order-up-verifier /usr/local/bin/order-up-verifier
ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]
