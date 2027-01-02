# syntax=docker/dockerfile:1.7
# Build from the repository root so the image packages the checked-out Buzz
# source; Dockerfile.dockerignore next to this file selects the context.
# CI replaces this empty stage with a directory that holds sccache, and
# scripts/with-sccache.sh then caches Rust compilation. Local builds compile
# without a cache.
FROM scratch AS sccache

# The Rust version matches rust-toolchain.toml, so cargo does not download
# another toolchain at build time.
FROM rust:1.98.1-alpine3.22@sha256:a1796ca6fa216d6727b5f61c69e4c665b120b1a4dcb969639e2f25f1ed309456 AS source
RUN apk add --no-cache bash build-base cmake git musl-dev openssl-dev \
    openssl-libs-static perl pkgconf protoc python3 procps
WORKDIR /build
ENV CARGO_INCREMENTAL=0
# Two jobs fit a small builder's memory; CI passes more on larger runners.
ARG CARGO_BUILD_JOBS=2
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
COPY . .
FROM source AS package-checks
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    apk add --no-cache tini \
    && tini -s -- sh /tmp/with-sccache.sh cargo test --locked -p sprig -p buzz-acp -p buzz-agent -p buzz-dev-mcp -- --test-threads=1

FROM source AS builder
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    sh /tmp/with-sccache.sh cargo build --locked --profile sprig -p sprig --bin sprig \
    && strip target/sprig/sprig

# Matches rust-toolchain.toml: build jobs run cargo offline in the checkout,
# so the pinned toolchain must already be installed.
FROM rust:1.98.1-slim-trixie@sha256:4cd829461bd5c4d511c32e269da9cb8929223b666519d8004e35fc8d1d771ab7 AS development-rust
# cargo-llvm-cov (the engineering-skills rust-crap-score skill) reads coverage
# with the toolchain's LLVM tools.
RUN rustup component add llvm-tools-preview

# knots 1.16.0, the complexity analyzer rust-crap-score requires. Its releases
# have no linux arm64 binary, so build it from crates.io with its published
# Cargo.lock; cargo checks the crate against the registry checksum.
FROM development-rust AS crap-tools
RUN --mount=type=bind,source=scripts/with-sccache.sh,target=/tmp/with-sccache.sh \
    --mount=type=bind,from=sccache,target=/opt/sccache \
    --mount=type=secret,id=sccache_env \
    sh /tmp/with-sccache.sh cargo install --locked --version 1.16.0 knots --root /opt/crap-tools \
    && strip /opt/crap-tools/bin/knots

FROM node:22-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1
LABEL maintainer="Voltage <hello@voltage.cloud>"
RUN apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates curl git gh gnupg openssh-client socat tini \
        build-essential clang cmake mold pkg-config libssl-dev protobuf-compiler \
        python3 python3-venv python3-pip python3-tomli-w golang-go postgresql-client sqlite3 \
        jq unzip time procps just awscli ffmpeg bubblewrap mkcert libnss3-tools \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 agent \
    && useradd --uid 10001 --gid 10001 --create-home --home-dir /home/agent agent
COPY --from=development-rust /usr/local/rustup /opt/rustup
COPY --from=development-rust /usr/local/cargo/bin /usr/local/bin
RUN install -d -m 0755 /usr/local/libexec/rustup \
    && if [ -L /usr/local/bin/cargo ]; then \
        ln -s /usr/local/bin/rustup /usr/local/libexec/rustup/cargo && rm /usr/local/bin/cargo; \
    else \
        mv /usr/local/bin/cargo /usr/local/libexec/rustup/cargo; \
    fi
COPY --chmod=0755 voltage/images/buzz-agent/cargo-wrapper.sh /usr/local/bin/cargo
ENV RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/home/agent/.cargo \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"
# Release assets are public and pinned by checksum per architecture;
# credentials enter only at runtime.
ARG TARGETARCH
RUN case "$TARGETARCH" in \
        amd64) via=x86_64 gitleaks=x64 sccache=x86_64 llvm_cov=x86_64 \
            kubectl_sha=874d5e72dbb819f43cff16bcd1e4f8bac5b7f2361fe1e55049b0a6c676fb0cbf \
            via_sha=9e5a7f9384cacda29061d814e9397e7b6d90a72ee4663775362978ac9b65d8b7 \
            op_sha=198b05dcf9a0972778ce5a4e262c459979b0c837257b5da65e2fba6187734226 \
            gitleaks_sha=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb \
            depot_sha=7a469c767bd3b7e67b3174f91af9c6315fea0ced4871948ee9d41a006fb2347e \
            sccache_sha=45f1447fbe231e3037bde351ef70677dd212216c8d62ae7ca409fecc4d6acc89 \
            mbx_sha=882ca1c8a2ffe9000ce98048bd4f38b08299a14b84130fb02b972e1b9abae1f5 \
            ghstack_sha=957e822cfa7e435cd84a297cd96c419b58e51e3ac58be249762c24bd9e45099b \
            llvm_cov_sha=e9fc23dbbdc502ee9267544f8c6e8e162c6d7df8fb2e3f62d8289a4c0bd240ce ;; \
        arm64) via=arm64 gitleaks=arm64 sccache=aarch64 llvm_cov=aarch64 \
            kubectl_sha=cc749967b62f4422260bc9c0aa7a7c55f45175ae38cb8d95767b5d2b7e04c1fd \
            via_sha=26cc174802c875424b9846a398d4b2d890b911506f7c574dee96859620caa535 \
            op_sha=7b5c361a23e738a3969cf676960f4843af4aa9aa68dbec23d18a9134da428ba3 \
            gitleaks_sha=e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080 \
            depot_sha=042d846f544919e6b5bcb328387b1963af4e298bfa441a41f36bc46663202f2b \
            sccache_sha=2b3284d5da3b46a47dc4229e75bb7b88ac4aa99c8d754fb7d2f84997e5a4354a \
            mbx_sha=4bbe93b9b5692f461a262c4559d3b3a7458593b125e8f15521793983bb4849f6 \
            ghstack_sha=803ec91eeba9b2ac38827e299a79830fe75ca7284f0c28d60e6a2704bb34ed13 \
            llvm_cov_sha=bc14a4551e633b12ec89bb15469e6099b4ddc998a5d1bcad0fd95320b148a40f ;; \
        *) echo "Unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/tee8z/via/releases/download/v0.6.1/via-linux-$via.tar.gz" -o /tmp/via.tar.gz \
    && echo "$via_sha  /tmp/via.tar.gz" | sha256sum -c - \
    && mkdir -p /opt/agent-tools \
    && tar -xzf /tmp/via.tar.gz -C /opt/agent-tools via \
    && curl -fsSL --retry 5 --retry-all-errors "https://cache.agilebits.com/dist/1P/op2/pkg/v2.34.0/op_linux_${TARGETARCH}_v2.34.0.zip" -o /tmp/op.zip \
    && echo "$op_sha  /tmp/op.zip" | sha256sum -c - \
    && unzip -p /tmp/op.zip op > /opt/agent-tools/op \
    && chmod 0755 /opt/agent-tools/op \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_$gitleaks.tar.gz" -o /tmp/gitleaks.tar.gz \
    && echo "$gitleaks_sha  /tmp/gitleaks.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/gitleaks.tar.gz -C /usr/local/bin gitleaks \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/depot/cli/releases/download/v2.102.18/depot_2.102.18_linux_${TARGETARCH}.tar.gz" -o /tmp/depot.tar.gz \
    && echo "$depot_sha  /tmp/depot.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/depot.tar.gz -C /usr/local/bin --strip-components=1 bin/depot \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/mozilla/sccache/releases/download/v0.18.0/sccache-v0.18.0-$sccache-unknown-linux-musl.tar.gz" -o /tmp/sccache.tar.gz \
    && echo "$sccache_sha  /tmp/sccache.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/sccache.tar.gz -C /usr/local/bin --strip-components=1 "sccache-v0.18.0-$sccache-unknown-linux-musl/sccache" \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/jdx/mr-boxington/releases/download/v2.4.0/mbx-$sccache-unknown-linux-musl.tar.gz" -o /tmp/mbx.tar.gz \
    && echo "$mbx_sha  /tmp/mbx.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/mbx.tar.gz -C /usr/local/bin mbx \
    && install -d -m 0755 /usr/local/libexec/mbx \
    && printf '#!/bin/sh\nexport MBX_CARGO_SHIM_MODE=1\nexport MBX_CARGO_SHIM_PATH=/usr/local/libexec/mbx/cargo\nexec /usr/local/bin/mbx "$@"\n' > /usr/local/libexec/mbx/cargo \
    && chmod 0755 /usr/local/libexec/mbx/cargo \
    && curl -fsSL --retry 5 --retry-all-errors "https://dl.k8s.io/release/v1.35.8/bin/linux/${TARGETARCH}/kubectl" -o /usr/local/bin/kubectl \
    && echo "$kubectl_sha  /usr/local/bin/kubectl" | sha256sum -c - \
    && chmod 0755 /usr/local/bin/kubectl \
    && mkdir -p /opt/gh-extensions/gh-stack \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/github/gh-stack/releases/download/v0.3.0/linux-${TARGETARCH}" -o /opt/gh-extensions/gh-stack/gh-stack \
    && echo "$ghstack_sha  /opt/gh-extensions/gh-stack/gh-stack" | sha256sum -c - \
    && chmod 0755 /opt/gh-extensions/gh-stack/gh-stack \
    && printf 'owner: github\nname: gh-stack\nhost: github.com\ntag: v0.3.0\nispinned: true\npath: /opt/gh-extensions/gh-stack/gh-stack\n' > /opt/gh-extensions/gh-stack/manifest.yml \
    && curl -fsSL --retry 5 --retry-all-errors "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v0.8.5/cargo-llvm-cov-$llvm_cov-unknown-linux-musl.tar.gz" -o /tmp/cargo-llvm-cov.tar.gz \
    && echo "$llvm_cov_sha  /tmp/cargo-llvm-cov.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/cargo-llvm-cov.tar.gz -C /usr/local/bin cargo-llvm-cov \
    && rm /tmp/via.tar.gz /tmp/op.zip /tmp/gitleaks.tar.gz /tmp/depot.tar.gz /tmp/sccache.tar.gz /tmp/mbx.tar.gz /tmp/cargo-llvm-cov.tar.gz
# Antigravity CLI (agy) for Gemini workers: a pinned Google release, root-owned
# so its background updater cannot replace it.
RUN --mount=type=bind,source=voltage/images/buzz-agent/install-agy.sh,target=/tmp/install-agy.sh \
    sh /tmp/install-agy.sh /usr/local/bin/agy
# Grok Build CLI (grok) for xAI workers: a pinned xAI release, root-owned so
# its auto-updater cannot replace it, with root-owned requirements.toml
# pinning telemetry, trace uploads, crash reporting, and experiments off.
# Create /etc/grok with 0755 first because COPY --chmod=0644 strips execute
# bits from newly created parent directories under BuildKit.
RUN --mount=type=bind,source=voltage/images/buzz-agent/install-grok.sh,target=/tmp/install-grok.sh \
    sh /tmp/install-grok.sh /usr/local/bin/grok \
    && install -d -m 0755 /etc/grok
COPY --chmod=0644 voltage/images/buzz-agent/grok-requirements.toml /etc/grok/requirements.toml
# Browser testing, recording, and narration (Playwright + walkthrough-video).
# Pre-bake Playwright 1.66.1 (matching frontend-turbo/packages/e2e) and its
# Chromium binaries (including headless shell) into root-owned, read-only paths
# outside /home/agent so sessions and isolated tools containers can run offline
# without a ~330 MiB runtime download. Repos pinning another Playwright version
# can install into a writable scratch PLAYWRIGHT_BROWSERS_PATH using these OS
# deps. Piper and its voices live outside /home/agent under WALKTHROUGH_CACHE.
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/playwright-browsers \
    WALKTHROUGH_CACHE=/opt/walkthrough-video
RUN install -d -m 0755 /opt/playwright "$PLAYWRIGHT_BROWSERS_PATH" \
    && npm --prefix /opt/playwright install --no-save --no-audit --no-fund playwright@1.66.1 \
    && ln -s /opt/playwright/node_modules/.bin/playwright /usr/local/bin/playwright \
    && /opt/playwright/node_modules/.bin/playwright install-deps chromium \
    && /opt/playwright/node_modules/.bin/playwright install chromium \
    && chmod -R a+rX,go-w /opt/playwright "$PLAYWRIGHT_BROWSERS_PATH" \
    && rm -rf /var/lib/apt/lists/* /root/.npm \
    && python3 -m venv "$WALKTHROUGH_CACHE/venv" \
    && "$WALKTHROUGH_CACHE/venv/bin/pip" install --no-cache-dir piper-tts==1.8.0 \
    && mkdir -p "$WALKTHROUGH_CACHE/voices" \
    && cd "$WALKTHROUGH_CACHE/voices" \
    && voices=https://huggingface.co/rhasspy/piper-voices/resolve/e7229f7d33a10e145e109b886d661984201ac3c4/en \
    && for voice in en_GB/alan/medium/en_GB-alan-medium en_US/lessac/medium/en_US-lessac-medium; do \
        curl -fsSLO --retry 5 --retry-all-errors "$voices/$voice.onnx" && curl -fsSLO --retry 5 --retry-all-errors "$voices/$voice.onnx.json"; \
    done \
    && printf '%s  %s\n' \
        0a309668932205e762801f1efc2736cd4b0120329622adf62be09e56339d3330 en_GB-alan-medium.onnx \
        c0f0d124e5895c00e7c03b35dcc8287f319a6998a365b182deb5c8e752ee8c1e en_GB-alan-medium.onnx.json \
        5efe09e69902187827af646e1a6e9d269dee769f9877d17b16b1b46eeaaf019f en_US-lessac-medium.onnx \
        efe19c417bed055f2d69908248c6ba650fa135bc868b0e6abb3da181dab690a0 en_US-lessac-medium.onnx.json \
        | sha256sum -c -
# Keep the offline Docker test on the same architecture-specific profile as
# the staging node installer. The runtime only uses the profile set by kubelet.
RUN --mount=type=bind,source=voltage/images/paseo-daemon/seccomp.mjs,target=/tmp/seccomp.mjs \
    node /tmp/seccomp.mjs /opt/playwright/seccomp
COPY voltage/images/buzz-agent/checkpoint-gitleaks.toml /opt/agent-tools/checkpoint-gitleaks.toml
WORKDIR /opt/buzz-runtimes
COPY voltage/images/buzz-agent/package.json voltage/images/buzz-agent/package-lock.json ./
RUN npm ci --omit=dev --no-audit --no-fund \
    # This image is Debian (glibc), not Alpine (musl).
    && rm -rf node_modules/@anthropic-ai/*-linux-*-musl \
    && npm cache clean --force
RUN --mount=type=bind,source=voltage/images/buzz-agent/patch-codex-timeout.mjs,target=/tmp/patch-codex-timeout.mjs \
    node /tmp/patch-codex-timeout.mjs
COPY --from=builder /build/target/sprig/sprig /usr/local/bin/sprig
COPY --from=crap-tools /opt/crap-tools/bin/knots /usr/local/bin/knots
COPY --chmod=0644 voltage/images/buzz-agent/buzz_env.py /usr/local/bin/buzz_env.py
COPY --chmod=0755 voltage/images/buzz-agent/account.py /usr/local/bin/buzz-agent-account
COPY --chmod=0755 voltage/images/buzz-agent/job-git.py /usr/local/bin/buzz-job-git
COPY --chmod=0644 voltage/images/buzz-agent/workflow_publisher.py /usr/local/bin/workflow_publisher.py
COPY --chmod=0755 voltage/images/buzz-agent/lific-mcp.py /usr/local/bin/buzz-lific-mcp
COPY --chmod=0755 voltage/images/buzz-agent/profile.py /usr/local/bin/buzz-agent-profile
COPY --chmod=0644 voltage/images/buzz-agent/tool-isolation.py /usr/local/bin/tool_isolation.py
COPY --chmod=0755 voltage/images/buzz-agent/tool-isolation.py /usr/local/bin/buzz-agent-tool-isolation
COPY --chmod=0644 voltage/images/buzz-agent/buzz_gemini.py /usr/local/bin/buzz_gemini.py
RUN install -d -m 0755 /usr/local/lib/buzz-gemini
COPY --chmod=0755 voltage/images/buzz-agent/buzz_gemini.py /usr/local/lib/buzz-gemini/agy
COPY --chmod=0644 voltage/images/buzz-agent/buzz_grok.py /usr/local/bin/buzz_grok.py
RUN install -d -m 0755 /usr/local/lib/buzz-grok
COPY --chmod=0755 voltage/images/buzz-agent/buzz_grok.py /usr/local/lib/buzz-grok/grok
COPY --chmod=0755 voltage/images/buzz-agent/claude-signin.py /usr/local/bin/buzz-claude-signin
# Claude Code's tools may not read or change a Claude account runner's login.
# Managed settings outrank user settings, so the agent cannot lift the denial.
# COPY --chmod would give a directory it creates mode 0644; create it first.
RUN install -d -m 0755 /etc/claude-code
COPY --chmod=0644 voltage/images/buzz-agent/claude-managed-settings.json /etc/claude-code/managed-settings.json
COPY --chmod=0755 voltage/images/buzz-agent/cache.py /usr/local/bin/buzz-agent-cache
COPY --chmod=0755 voltage/images/buzz-agent/seed_cargo.py /usr/local/bin/buzz-seed-cargo
COPY --chmod=0755 voltage/images/buzz-agent/checkpoint.py /usr/local/bin/buzz-agent-checkpoint
COPY --chmod=0755 voltage/images/buzz-agent/review.py /usr/local/bin/buzz-agent-review
COPY --chmod=0755 voltage/images/buzz-agent/heavy.py /usr/local/bin/buzz-heavy
COPY --chmod=0755 voltage/images/buzz-agent/worker.py /usr/local/bin/buzz-agent-worker
COPY --chmod=0755 voltage/images/buzz-agent/browser-check.cjs /usr/local/bin/buzz-browser-check
COPY --chmod=0755 voltage/images/buzz-agent/subagent.py /usr/local/bin/buzz-subagent
COPY --chmod=0644 voltage/images/buzz-agent/buzz_job.py /usr/local/bin/buzz_job.py
# COPY --chmod also sets the mode of a directory it creates, so create this one first:
# a 0644 /etc/buzz-agent cannot be entered, and every Sandbox with sub-agents failed to start.
RUN install -d -m 0755 /etc/buzz-agent
COPY --chmod=0644 voltage/images/buzz-agent/subagents.md /etc/buzz-agent/subagents.md
COPY --chmod=0644 voltage/images/buzz-agent/cluster.md /etc/buzz-agent/cluster.md
# Voltage engineering skills from the `engineering-skills` build context, made by
# select-skills.sh: master of the optional skills repository on main, empty for
# pull requests and local builds. Root owns the copy, so the agent can read but
# not change it; profile.py links each skill into the harnesses.
# hadolint ignore=DL3022
COPY --from=engineering-skills . /opt/engineering-skills/
COPY --chmod=0644 voltage/images/buzz-agent/remote-base.md /etc/buzz-agent/remote-base.md
COPY --chmod=0644 crates/buzz-acp/src/base_prompt.md /etc/buzz-agent/buzz-reference.md
COPY --chmod=0644 voltage/images/buzz-agent/environment.md /etc/buzz-agent/environment.md
COPY --chmod=0755 voltage/images/buzz-agent/heavy-bin/ /opt/buzz-heavy/bin/
COPY --chmod=0755 voltage/images/buzz-agent/gh.sh /usr/local/bin/gh
COPY --chmod=0755 voltage/images/buzz-agent/silverbullet.py /usr/local/libexec/buzz-silverbullet
COPY --chmod=0755 voltage/images/buzz-agent/via.sh /usr/local/bin/via
COPY --chmod=0755 voltage/images/buzz-agent/op.sh /usr/local/bin/op
COPY --chmod=0755 voltage/images/buzz-agent/entrypoint.sh /usr/local/bin/sprig-entrypoint
RUN ln -s /usr/local/bin/buzz-heavy /usr/local/bin/heavy.py \
 && ln -s /usr/local/bin/buzz-heavy /usr/local/bin/buzz-agent-gate \
    && for name in buzz-acp buzz-agent buzz-dev-mcp buzz-tools-bridge buzz-tools-shell buzz-tools-probe buzz-tools-selfcheck rg tree ghost-kitchen buzz git-credential-nostr git-sign-nostr; do \
        ln -s sprig "/usr/local/bin/$name"; \
    done
# /opt/buzz-heavy/bin gates compiling cargo and go commands through buzz-heavy.
ENV HOME=/home/agent PATH=/opt/buzz-heavy/bin:/opt/buzz-runtimes/node_modules/.bin:/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin
# Use the pinned CLI rather than the Claude adapter SDK bundled executable.
ENV CLAUDE_CODE_EXECUTABLE=/opt/buzz-runtimes/node_modules/@anthropic-ai/claude-code/bin/claude.exe \
    DISABLE_TELEMETRY=1 \
    DISABLE_ERROR_REPORTING=1 \
    GROK_TELEMETRY_ENABLED=false \
    GROK_TELEMETRY_TRACE_UPLOAD=false \
    GROK_TELEMETRY_MIXPANEL_ENABLED=false \
    GROK_DISABLE_EXPERIMENTS=1
WORKDIR /home/agent
USER 10001:10001
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/sprig-entrypoint"]
