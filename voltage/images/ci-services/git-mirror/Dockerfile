# syntax=docker/dockerfile:1.7
# Dual-port TLS Git mirror (:8444 anonymous RO fetch, :8443 authenticated verify-ref push).
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-git-mirror" \
      org.opencontainers.image.description="In-cluster TLS Git mirror and verify-ref server for staging CI"
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates git openssl python3 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 mirror \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp mirror
COPY --chmod=0755 voltage/images/ci-services/git-mirror/server.py /usr/local/bin/git-mirror-server
ENV HOME=/tmp PYTHONUNBUFFERED=1
WORKDIR /tmp
USER 10001:10001
STOPSIGNAL SIGINT
ENTRYPOINT ["python3", "/usr/local/bin/git-mirror-server"]
