# syntax=docker/dockerfile:1.7
# Headless Paseo daemon (paseo.sh) that runs one developer's personal
# assistant (PA) in front of their Buzz agents. This image adds the `buzz` CLI,
# the native assistant runtimes, the PA instructions, and a config wrapper.
# See README.md next to this file.
# Build from the repository root; Dockerfile.dockerignore next to this file
# selects the context.
# Build via v0.6.1 from immutable, checksum-pinned source. Its published
# GNU/Linux binaries need glibc 2.39, newer than the daemon runtime.
# Native Alpine builds produce static musl binaries on both image architectures.
# CI replaces this empty stage with a directory that holds sccache, and
# scripts/with-sccache.sh then caches Rust compilation. Local builds compile
# without a cache.
FROM scratch AS sccache
# Optional OrderUp source context (`--build-context order-up-src=/path/to/order-up`)
# or checksum-pinned tarball args (`ORDER_UP_TARBALL_URL` + `ORDER_UP_TARBALL_SHA256`).
# When omitted, the runtime image builds cleanly without bundling OrderUp.
FROM scratch AS order-up-src

# The Rust version matches rust-toolchain.toml, so cargo does not download
# another toolchain at build time.
FROM rust:1.98.1-alpine3.22@sha256:a1796ca6fa216d6727b5f61c69e4c665b120b1a4dcb969639e2f25f1ed309456 AS via-builder
RUN apk add --no-cache build-base curl musl-dev
WORKDIR /via
ENV CARGO_INCREMENTAL=0
# Two jobs fit a small builder's memory; CI passes more on larger runners.
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    curl -fsSL --retry 5 --retry-all-errors https://codeload.github.com/tee8z/via/tar.gz/87d1301158d9c1ac585110869f8bb993b15270da -o /tmp/via.tar.gz \
    && echo "7dcd493f5db9a7406bac7448a52f97de7a03bf7128ceff390910dfae8b525428  /tmp/via.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/via.tar.gz --strip-components=1 \
    && sh /tmp/with-sccache.sh cargo build --locked --release --bin via \
    && install -D -m 0755 -s target/release/via /out/via \
    && readelf -l /out/via > /tmp/via-headers \
    && if grep -q INTERP /tmp/via-headers; then echo "via must be statically linked" >&2; exit 1; fi \
    && /out/via version | grep -qx 'via 0.6.1' \
    && rm -rf /tmp/via.tar.gz /tmp/via-headers target

# Dedicated vault client; never copy the Sandbox op wrapper.
FROM via-builder AS op-builder
ARG TARGETARCH
RUN apk add --no-cache curl unzip \
    && case "$TARGETARCH" in \
        amd64) op_sha=198b05dcf9a0972778ce5a4e262c459979b0c837257b5da65e2fba6187734226 ;; \
        arm64) op_sha=7b5c361a23e738a3969cf676960f4843af4aa9aa68dbec23d18a9134da428ba3 ;; \
        *) echo "Unsupported architecture" >&2; exit 1 ;; \
    esac \
    && curl -fsSL --retry 5 --retry-all-errors "https://cache.agilebits.com/dist/1P/op2/pkg/v2.34.0/op_linux_${TARGETARCH}_v2.34.0.zip" -o /tmp/op.zip \
    && echo "$op_sha  /tmp/op.zip" | sha256sum -c - \
    && mkdir -p /out \
    && unzip -p /tmp/op.zip op > /out/op \
    && chmod 0755 /out/op

FROM rust:1.98.1-alpine3.22@sha256:a1796ca6fa216d6727b5f61c69e4c665b120b1a4dcb969639e2f25f1ed309456 AS builder
RUN apk add --no-cache build-base cmake git musl-dev perl pkgconf
WORKDIR /build
ENV CARGO_INCREMENTAL=0
# Two jobs fit a small builder's memory; CI passes more on larger runners.
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
# Only the Cargo workspace: a change to the wrapper or the docs does not
# rebuild the CLI.
COPY .cargo .cargo
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY examples examples
COPY scripts scripts
COPY test-fixtures test-fixtures
# The musl target links statically, so the binary runs on the Debian base.
# The target directory is removed in the same layer to keep the cache small.
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    sh /tmp/with-sccache.sh cargo build --locked --release -p buzz-cli --bin ghost-kitchen -p buzz-job-receiver --bin buzz-job-receiver \
    && install -D -m 0755 -s target/release/ghost-kitchen /out/ghost-kitchen \
    && install -D -m 0755 -s target/release/buzz-job-receiver /out/buzz-job-receiver \
    && rm -rf target

# Optional static musl build of order-up-server and its Paseo plugin.
FROM rust:1.98.1-alpine3.22@sha256:a1796ca6fa216d6727b5f61c69e4c665b120b1a4dcb969639e2f25f1ed309456 AS order-up-builder
RUN apk add --no-cache build-base curl jq musl-dev
WORKDIR /order-up
ENV CARGO_INCREMENTAL=0
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
ARG ORDER_UP_REQUIRED=0
ARG ORDER_UP_TARBALL_URL=""
ARG ORDER_UP_TARBALL_SHA256=""
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=bind,from=order-up-src,target=/tmp/order-up-src \
    --mount=type=secret,id=sccache_env \
    --mount=type=bind,source=voltage/images/paseo-daemon/build-order-up.sh,target=/tmp/build-order-up.sh \
    sh /tmp/build-order-up.sh /tmp/order-up-src /out /tmp/with-sccache.sh

# Export only the pinned executable and plugin to the CI cache. Leave source,
# Cargo build artifacts and the toolchain in the builder.
FROM scratch AS order-up-dist
COPY --from=order-up-builder /out/ /out/

# Use the developer image's integrity-locked Claude Code and Codex releases.
# Copy native executables and Codex resources, without package tools or adapters.
FROM node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa AS assistant-runtimes
WORKDIR /opt/buzz-runtimes
COPY voltage/images/buzz-agent/package.json voltage/images/buzz-agent/package-lock.json ./
COPY voltage/images/paseo-daemon/seccomp.mjs /tmp/seccomp.mjs
RUN npm ci --omit=dev --no-audit --no-fund \
    && install -D -m 0755 node_modules/@anthropic-ai/claude-code/bin/claude.exe /out/claude \
    && mkdir -p /out/codex \
    && case "$(node -p process.arch)" in x64) platform=x64; triple=x86_64 ;; arm64) platform=arm64; triple=aarch64 ;; *) exit 1 ;; esac \
    && cp -a "node_modules/@openai/codex-linux-${platform}/vendor/${triple}-unknown-linux-musl/." /out/codex/ \
    && node /tmp/seccomp.mjs /out/seccomp

# The agent image's pinned Antigravity CLI (agy) for the Gemini provider.
FROM node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa AS agy
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN --mount=type=bind,source=voltage/images/buzz-agent/install-agy.sh,target=/tmp/install-agy.sh \
    sh /tmp/install-agy.sh /out/agy

# The agent image's pinned Grok Build CLI (grok) for the Grok provider.
FROM node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa AS grok
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN --mount=type=bind,source=voltage/images/buzz-agent/install-grok.sh,target=/tmp/install-grok.sh \
    sh /tmp/install-grok.sh /out/grok

# ghcr.io/getpaseo/paseo:0.22.4 (linux/amd64 and linux/arm64)
FROM ghcr.io/getpaseo/paseo@sha256:08484d62f217e968f5e473b2cf0ba79f98ae95b0e3df036714e2dc813f1a81b6
LABEL maintainer="Voltage <hello@voltage.cloud>"
USER root
SHELL ["/bin/bash", "-o", "pipefail", "-c"]
# Paseo 0.22.4 installs its workspace packages under /opt/paseo/packages and
# shared dependencies under /opt/paseo/node_modules; keep /usr/local/lib/node_modules/@getpaseo
# symlinks so existing scripts, tests, and createRequire() calls resolve cleanly.
RUN mkdir -p /usr/local/lib/node_modules/@getpaseo \
    && ln -s /opt/paseo/node_modules /usr/local/lib/node_modules/@getpaseo/node_modules \
    && for pkg in server relay client cli protocol plugin; do \
         ln -s "/opt/paseo/packages/$pkg" "/usr/local/lib/node_modules/@getpaseo/$pkg"; \
       done
# Advertise the timeline lookup as read-only until upstream adds the annotation.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/annotate-activity.mjs,target=/tmp/annotate-activity.mjs \
    node /tmp/annotate-activity.mjs
# Allow native assistants to look up an active workspace by name.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/filter-workspaces.mjs,target=/tmp/filter-workspaces.mjs \
    node /tmp/filter-workspaces.mjs
# Set the managed Codex default for MCP servers supplied by Paseo.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/approve-codex-mcp.mjs,target=/tmp/approve-codex-mcp.mjs \
    node /tmp/approve-codex-mcp.mjs
# Publish only message text when Paseo prompts the Buzz ACP bridge.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/unwrap-buzz-prompts.mjs,target=/tmp/unwrap-buzz-prompts.mjs \
    node /tmp/unwrap-buzz-prompts.mjs
# Deliver explicitly selected uploads to native and remote providers.
COPY --chmod=0644 voltage/images/paseo-daemon/uploaded-files.mjs voltage/images/paseo-daemon/read-uploaded-document.py /usr/local/lib/paseo-buzz/
RUN --mount=type=bind,source=voltage/images/paseo-daemon/patch-uploaded-files.mjs,target=/tmp/patch-uploaded-files.mjs \
    node /tmp/patch-uploaded-files.mjs
# Keep browsing a saved chat from pinning another provider process.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/patch-hosted-runtime.mjs,target=/tmp/patch-hosted-runtime.mjs \
    node /tmp/patch-hosted-runtime.mjs
# Grant the image-bundled buzz-hosted-usage plugin launch visibility for hosted Claude/Codex accounts.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/patch-hosted-usage-launch.mjs,target=/tmp/patch-hosted-usage-launch.mjs \
    node /tmp/patch-hosted-usage-launch.mjs
# Paseo's Claude provider resolves the executable from PATH.
COPY --from=assistant-runtimes /out/claude /usr/local/bin/claude
COPY --from=assistant-runtimes /out/codex /opt/paseo-buzz/codex
# Root-owned, so agy's and grok's background updaters cannot replace the pinned releases.
COPY --from=agy /out/agy /usr/local/bin/agy
COPY --from=grok /out/grok /usr/local/bin/grok
COPY --from=assistant-runtimes /out/seccomp/ /etc/paseo-buzz/
# COPY --chmod also sets newly created parent directories to that mode.
# Create the directories first so UID 1000 can traverse them.
RUN install -d -m 0755 /etc/codex /etc/claude-code /etc/grok
COPY --chmod=0644 voltage/images/paseo-daemon/codex-requirements.toml /etc/codex/requirements.toml
COPY --chmod=0644 voltage/images/paseo-daemon/codex-config.toml /etc/codex/config.toml
COPY --chmod=0644 voltage/images/paseo-daemon/claude-managed-settings.json /etc/claude-code/managed-settings.json
COPY --chmod=0644 voltage/images/buzz-agent/grok-requirements.toml /etc/grok/requirements.toml
RUN ln -s /opt/paseo-buzz/codex/bin/codex /usr/local/bin/codex \
    && ln -s /opt/paseo-buzz/codex/codex-resources/bwrap /usr/local/bin/bwrap \
    && HOME=/tmp claude --version | grep -qx '2.1.357 (Claude Code)' \
    && HOME=/tmp codex --version | grep -qx 'codex-cli 0.177.4'
# Install analysis tools from Debian before removing package managers.
# Debian's yq is the Python jq wrapper, not mikefarah/yq. Python is for
# analysis only; no pip, compilers, build/test tools, or scanners are added.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        jq python3 sqlite3 xxd file tree unzip zstd less fd-find yq bsdextrautils \
        poppler-utils python3-defusedxml python3-openpyxl python3-xlrd \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd \
    && rm -rf /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/corepack \
    && rm -f /usr/local/bin/{npm,npx,corepack,yarn,yarnpkg} \
    && rm -rf /var/lib/apt/lists /usr/lib/apt /root/.npm \
    && rm -f /usr/bin/apt* /usr/bin/dpkg* /usr/bin/cpan* \
    && install -d -o root -g root -m 0555 /opt/paseo-buzz/no-terminal-worker /opt/paseo-buzz/no-hooks /etc/paseo-buzz /etc/paseo-buzz/agents /etc/paseo-buzz/credentials /usr/local/lib/paseo-buzz
COPY --from=builder /out/ghost-kitchen /usr/local/bin/ghost-kitchen
COPY --from=builder /out/buzz-job-receiver /usr/local/bin/buzz-job-receiver
RUN ln -s ghost-kitchen /usr/local/bin/buzz
COPY --from=order-up-dist /out/bin/ /usr/local/bin/
COPY --from=order-up-dist /out/plugin/ /opt/paseo-buzz/order-up/
COPY --chmod=0755 voltage/images/paseo-daemon/order-up-start.sh /usr/local/bin/order-up-start
COPY --chmod=0644 voltage/images/paseo-daemon/check-order-up-agents.mjs /usr/local/lib/paseo-buzz/
COPY --from=via-builder /out/via /opt/agent-tools/via
COPY --from=op-builder /out/op /opt/agent-tools/op
COPY --chmod=0755 voltage/images/paseo-daemon/via.sh /usr/local/bin/via
# Joins a hosted Claude account sign-in runner from the owner's Paseo terminal.
COPY --chmod=0755 voltage/images/buzz-agent/claude-signin.py /usr/local/bin/buzz-claude-signin
COPY voltage/images/paseo-daemon/recorder /opt/paseo-buzz/recorder
COPY voltage/images/paseo-daemon/profile /opt/paseo-buzz/profile
COPY voltage/images/paseo-daemon/usage /opt/paseo-buzz/usage
COPY voltage/images/paseo-daemon/channels/server/record-source.mjs /usr/local/lib/paseo-buzz/channels/server/record-source.mjs
COPY voltage/images/paseo-daemon/channels /opt/paseo-buzz/channels
COPY voltage/images/paseo-daemon/channels/shared/threads.mjs /usr/local/lib/paseo-buzz/channels/shared/threads.mjs
COPY voltage/images/paseo-daemon/channels/server/workspace-roster.mjs voltage/images/paseo-daemon/channels/server/activity.mjs voltage/images/paseo-daemon/channels/server/lific-intake.mjs voltage/images/paseo-daemon/channels/server/previews.mjs voltage/images/paseo-daemon/channels/server/scrub.mjs /usr/local/lib/paseo-buzz/channels/server/
COPY voltage/images/paseo-daemon/channels/shared/progress.mjs /usr/local/lib/paseo-buzz/channels/shared/
COPY voltage/images/paseo-daemon/channels/server/bridge-capacity.mjs voltage/images/paseo-daemon/channels/server/agent-records.mjs /usr/local/lib/paseo-buzz/channels/server/
COPY voltage/paseo-setup /opt/paseo-buzz/setup
COPY --chmod=0644 voltage/images/paseo-daemon/assistant.md /etc/paseo-buzz/assistant.md
COPY --chmod=0644 voltage/images/paseo-daemon/assistant-reference.md /opt/paseo-buzz/assistant-reference.md
COPY --chmod=0755 voltage/images/paseo-daemon/entrypoint.sh /usr/local/bin/paseo-buzz-entrypoint
COPY --chmod=0755 voltage/images/paseo-daemon/code.mjs /usr/local/bin/paseo-code
COPY --chmod=0644 voltage/images/paseo-daemon/github-child.mjs /usr/local/bin/
COPY --chmod=0644 voltage/images/paseo-daemon/github-child.mjs /usr/local/lib/paseo-buzz/
COPY --chmod=0755 voltage/images/paseo-daemon/workspaces.mjs /usr/local/bin/paseo-workspaces
COPY --chmod=0644 voltage/images/paseo-daemon/native-profiles.mjs voltage/images/paseo-daemon/managed-config.mjs /usr/local/lib/paseo-buzz/
RUN --mount=type=bind,source=voltage/images/paseo-daemon/patch-native-profiles.mjs,target=/tmp/patch-native-profiles.mjs \
    node /tmp/patch-native-profiles.mjs
COPY --chmod=0644 voltage/images/paseo-daemon/providers.mjs voltage/images/paseo-daemon/agents-watch.mjs voltage/images/paseo-daemon/input-watch.mjs voltage/images/paseo-daemon/restore.mjs voltage/images/paseo-daemon/tools.mjs voltage/images/paseo-daemon/memory-tools.mjs voltage/images/paseo-daemon/swarm-tools.mjs voltage/images/paseo-daemon/order-up.mjs voltage/images/paseo-daemon/assistant-providers.mjs voltage/images/paseo-daemon/work-account-launch.mjs voltage/images/paseo-daemon/shared-login.mjs /usr/local/lib/paseo-buzz/
# The work accounts parser lives in the usage plugin, which cannot import
# outside its directory; the helpers above import this copy. No --chmod, so
# the new parent directories stay traversable.
COPY voltage/images/paseo-daemon/usage/server/work-accounts.mjs voltage/images/paseo-daemon/usage/server/usage.mjs voltage/images/paseo-daemon/usage/server/claude.mjs /usr/local/lib/paseo-buzz/usage/server/
COPY voltage/images/paseo-daemon/assistant-routing.mjs voltage/images/paseo-daemon/assistant-continuation.mjs /usr/local/lib/paseo-buzz/
# Relay-only and TLS-only. The listener is loopback, for the in-container
# CLI, the agent MCP server, and the health check. Clients, including the web
# app at app.paseo.sh, reach the daemon only through the relay. The daemon's
# own web UI and the speech models are off (dictation downloads about 631 MB
# at first start). The wrapper refuses to start without TLS. Claude Code does
# not update itself or send telemetry.
ENV BUZZ_BRIDGE_ADMISSION=1 \
    PASEO_LISTEN=127.0.0.1:6767 \
    PASEO_RELAY_ENABLED=true \
    PASEO_RELAY_ENDPOINT=relay.example.invalid:443 \
    PASEO_RELAY_USE_TLS=true \
    PASEO_RELAY_PUBLIC_USE_TLS=true \
    PASEO_WEB_UI_ENABLED=false \
    PASEO_DICTATION_ENABLED=false \
    BUZZ_RELAY_URL=wss://relay.example.invalid \
    DISABLE_AUTOUPDATER=1 \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    DISABLE_TELEMETRY=1 \
    DISABLE_ERROR_REPORTING=1 \
    GROK_TELEMETRY_ENABLED=false \
    GROK_TELEMETRY_TRACE_UPLOAD=false \
    GROK_TELEMETRY_MIXPANEL_ENABLED=false \
    GROK_DISABLE_EXPERIMENTS=1
USER 1000:1000
WORKDIR /home/paseo
ENTRYPOINT ["/usr/local/bin/paseo-buzz-entrypoint"]
