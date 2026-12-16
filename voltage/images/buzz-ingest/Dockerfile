# syntax=docker/dockerfile:1.7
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
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    sh /tmp/with-sccache.sh cargo build --locked --release -p buzz-ingest \
    && strip target/release/buzz-ingest

FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab
COPY --from=builder /build/target/release/buzz-ingest /usr/local/bin/buzz-ingest
USER 65532:65532
EXPOSE 5010
ENTRYPOINT ["/usr/local/bin/buzz-ingest"]
