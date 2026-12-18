# syntax=docker/dockerfile:1.7
# Split RO (:8080) / RW (:8081) two-tier sccache WebDAV + seed proxy (L1 disk + optional S3 L2).
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
LABEL maintainer="Voltage <hello@voltage.cloud>" \
      org.opencontainers.image.title="ci-sccache-proxy" \
      org.opencontainers.image.description="Split RO/RW sccache and warm-seed cache proxy for staging CI"
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates python3 python3-boto3 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 ciproxy \
    && useradd --uid 10001 --gid 10001 --no-create-home --home-dir /tmp ciproxy
COPY --chmod=0755 voltage/images/ci-services/sccache-proxy/server.py /usr/local/bin/sccache-proxy
ENV HOME=/tmp PYTHONUNBUFFERED=1
WORKDIR /tmp
USER 10001:10001
STOPSIGNAL SIGINT
ENTRYPOINT ["python3", "/usr/local/bin/sccache-proxy"]
