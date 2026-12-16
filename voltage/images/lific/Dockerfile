FROM debian:trixie-slim
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends nginx-light awscli ca-certificates curl python3 \
    && rm -rf /var/lib/apt/lists/*
RUN set -eu; \
    case "$TARGETARCH" in \
      arm64) lific_arch=aarch64; lific_sha=7663a6d9f69a2fdb82323b8fb0b29759e5e1a942285c1f04eb412ab0974eceb3; \
             stream_arch=arm64; stream_sha=9633042e7586712b44412c8e4326175cb27ffd23f44696a2cea82100685be066 ;; \
      amd64) lific_arch=x86_64; lific_sha=ffc3d687e0bb5b9e0f49c628c5063a9c0368b37ec5cd29c2ec30e384674034f3; \
             stream_arch=x86_64; stream_sha=c6bf22d41d4d33a1b7bdcab72babba74f412d20b3404ac4079dd32902c914cb6 ;; \
      *) exit 1 ;; \
    esac; \
    curl --fail --silent --show-error --location -o /usr/local/bin/lific \
      "https://github.com/VoidNullable/lific/releases/download/v3.0.5/lific-linux-$lific_arch"; \
    curl --fail --silent --show-error --location -o /tmp/litestream.tgz \
      "https://github.com/benbjohnson/litestream/releases/download/v0.5.21/litestream-0.5.21-linux-$stream_arch.tar.gz"; \
    printf '%s  %s\n' "$lific_sha" /usr/local/bin/lific "$stream_sha" /tmp/litestream.tgz | sha256sum -c -; \
    tar -xzf /tmp/litestream.tgz -C /usr/local/bin litestream; \
    chmod 0755 /usr/local/bin/lific; \
    rm /tmp/litestream.tgz; \
    lific --version; litestream version
USER 65532:65532
