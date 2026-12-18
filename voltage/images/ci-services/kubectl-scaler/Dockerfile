# syntax=docker/dockerfile:1.7
# Minimal pinned kubectl image for the active-hours ci-placeholder CronJob scaler.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-kubectl-scaler" \
      org.opencontainers.image.description="Minimal pinned kubectl image for staging CI placeholder scaling"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 scaler \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp scaler
ARG TARGETARCH
RUN --mount=type=bind,source=voltage/images/ci-services/kubectl-scaler/install-kubectl.sh,target=/install-kubectl.sh \
    bash /install-kubectl.sh "$TARGETARCH" \
    && apt-get purge -y --auto-remove curl \
    && rm -rf /var/lib/apt/lists/*
ENV HOME=/tmp
WORKDIR /tmp
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/kubectl"]
