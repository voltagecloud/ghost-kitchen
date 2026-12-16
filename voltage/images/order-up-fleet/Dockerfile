# syntax=docker/dockerfile:1.7
FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential ca-certificates cmake curl pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
ARG CARGO_BUILD_JOBS=2
ENV CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
RUN --mount=type=bind,source=voltage/images/paseo-daemon/order-up-source.env,target=/order-up-source.env \
    --mount=type=bind,source=voltage/images/order-up-fleet/build.sh,target=/build.sh \
    --mount=type=cache,target=/usr/local/cargo/registry \
    bash /build.sh

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libstdc++6 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /out/libduckdb.so /usr/local/lib/libduckdb.so
RUN ldconfig
COPY --from=builder /out/order-up-fleet /usr/local/bin/order-up-fleet
ENV HOME=/tmp
WORKDIR /tmp
USER 10001:10001
# Fleet drains HTTP requests and stops its replica watcher on Ctrl-C.
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/order-up-fleet"]
