#!/usr/bin/env bash
# Install architecture-pinned CI binaries for ci-rust with strict SHA-256 verification.
set -euo pipefail

arch="${1:?usage: install-tools.sh amd64|arm64}"
case "$arch" in
  amd64)
    cpu=x86_64
    hadolint_arch=x86_64
    deny_sha=0e8c2aa59128612c90d9e09c02204e912f29a5b8d9a64671b94608cbe09e064f
    nextest_sha=a098eed56f2dd88c7fdca1e554a6b99fa1ffbd2a7a1c41b865700112981f6f52
    sccache_sha=45f1447fbe231e3037bde351ef70677dd212216c8d62ae7ca409fecc4d6acc89
    mbx_sha=882ca1c8a2ffe9000ce98048bd4f38b08299a14b84130fb02b972e1b9abae1f5
    helm_sha=fc307327959aa38ed8f9f7e66d45492bb022a66c3e5da6063958254b9767d179
    helm_unittest_sha=56ab3091e6fa52a7c92ee951def9bed957f295d9ce98483aed404e748d7b3a94
    ct_sha=467561730f25fe09d5e6cd09a3e1f6aa759871c657a57602947c716d9be2c583
    hadolint_sha=a61d39d96e6567f80066a978f37374116392ebae7024f1e09130eb1c96402244
    pgschema_sha=83d5c6c08e19cdf09bbc00c44aa60ae7fd6047760e4107f17182a60915f2ae14
    ;;
  arm64)
    cpu=aarch64
    hadolint_arch=arm64
    deny_sha=2b3567a60b7491c159d1cef8b7d8479d1ad2a31e29ef49462634ad4552fcc77d
    nextest_sha=2a6d9e1dd07b56b4bbe03b73778615dbff2f623e54c8dd4fa9642901e11494ee
    sccache_sha=2b3284d5da3b46a47dc4229e75bb7b88ac4aa99c8d754fb7d2f84997e5a4354a
    mbx_sha=4bbe93b9b5692f461a262c4559d3b3a7458593b125e8f15521793983bb4849f6
    helm_sha=d3f8f15b3d9ec8c8678fbf3280c3e5902efabe5912e2f9fcf29107efbc8ead69
    helm_unittest_sha=10a7cad7aab812f26f1478d53c16cc58935870475f449d03aab5e81ee7be3ab4
    ct_sha=732d3187e8d7f9c72ab6775f4ebc374562e384e50f94fc0b2844c002e8bad5e5
    hadolint_sha=1456de767eff1cdd566a4a2f73d600f98d9f7af7e010212de98b40a02e02802e
    pgschema_sha=12a439ef4fb02fce845470f0dec57e4b031aee30c17103e52e94814f725d9a8f
    ;;
  *)
    echo "Unsupported architecture: $arch" >&2
    exit 1
    ;;
esac

fetch_verified() {
  local sha="$1" url="$2" dest="$3"
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 --retry-all-errors "$url" -o "$dest"
  printf '%s  %s\n' "$sha" "$dest" | sha256sum -c -
}

install_tar_bin() (
  local name="$1" sha="$2" url="$3"
  local dir
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  fetch_verified "$sha" "$url" "$dir/archive.tgz"
  tar -xzf "$dir/archive.tgz" -C "$dir"
  install -m 0755 "$(find "$dir" -type f -name "$name" | head -n 1)" "/usr/local/bin/$name"
)

install_tar_bin cargo-deny "$deny_sha" \
  "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.19.0/cargo-deny-0.19.0-${cpu}-unknown-linux-musl.tar.gz"

install_tar_bin cargo-nextest "$nextest_sha" \
  "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.136/cargo-nextest-0.9.136-${cpu}-unknown-linux-gnu.tar.gz"

install_tar_bin sccache "$sccache_sha" \
  "https://github.com/mozilla/sccache/releases/download/v0.18.0/sccache-v0.18.0-${cpu}-unknown-linux-musl.tar.gz"

install_tar_bin mbx "$mbx_sha" \
  "https://github.com/jdx/mr-boxington/releases/download/v2.4.0/mbx-${cpu}-unknown-linux-musl.tar.gz"

# Stable Cargo shim activated by order-up-verifier only when mbx backend is enabled.
install -d -m 0755 /usr/local/libexec/mbx
cat <<'EOF' > /usr/local/libexec/mbx/cargo
#!/bin/sh
export MBX_CARGO_SHIM_MODE=1
export MBX_CARGO_SHIM_PATH=/usr/local/libexec/mbx/cargo
exec /usr/local/bin/mbx "$@"
EOF
chmod 0755 /usr/local/libexec/mbx/cargo

# Install helm under /opt/helm/bin and wrap /usr/local/bin/helm so HELM_PLUGINS
# survives order-up-verifier's sanitized stage environment (env_clear + ephemeral HOME).
(
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  fetch_verified "$helm_sha" \
    "https://get.helm.sh/helm-v3.16.4-linux-${arch}.tar.gz" \
    "$dir/helm.tgz"
  tar -xzf "$dir/helm.tgz" -C "$dir"
  install -d -m 0755 /opt/helm/bin
  install -m 0755 "$(find "$dir" -type f -name helm | head -n 1)" /opt/helm/bin/helm
  cat <<'EOF' > /usr/local/bin/helm
#!/bin/sh
export HELM_PLUGINS="${HELM_PLUGINS:-/opt/helm/plugins}"
exec /opt/helm/bin/helm "$@"
EOF
  chmod 0755 /usr/local/bin/helm
)

# helm-unittest plugin installed under /opt/helm/plugins so ephemeral HOME=/tmp never hides it.
(
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  fetch_verified "$helm_unittest_sha" \
    "https://github.com/helm-unittest/helm-unittest/releases/download/v0.8.2/helm-unittest-linux-${arch}-0.8.2.tgz" \
    "$dir/helm-unittest.tgz"
  install -d -m 0755 /opt/helm/plugins/helm-unittest
  tar -xzf "$dir/helm-unittest.tgz" -C /opt/helm/plugins/helm-unittest
  chmod 0755 /opt/helm/plugins/helm-unittest/untt
)

# chart-testing (ct) binary plus its schema and lint configs under /etc/ct.
(
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  fetch_verified "$ct_sha" \
    "https://github.com/helm/chart-testing/releases/download/v3.15.0/chart-testing_3.15.0_linux_${arch}.tar.gz" \
    "$dir/ct.tar.gz"
  tar -xzf "$dir/ct.tar.gz" -C "$dir"
  install -m 0755 "$dir/ct" /usr/local/bin/ct
  install -d -m 0755 /etc/ct
  install -m 0644 "$dir/etc/chart_schema.yaml" /etc/ct/chart_schema.yaml
  install -m 0644 "$dir/etc/lintconf.yaml" /etc/ct/lintconf.yaml
)

# Single-binary releases: hadolint and pgschema.
fetch_verified "$hadolint_sha" \
  "https://github.com/hadolint/hadolint/releases/download/v2.16.1/hadolint-linux-${hadolint_arch}" \
  /usr/local/bin/hadolint
chmod 0755 /usr/local/bin/hadolint

fetch_verified "$pgschema_sha" \
  "https://github.com/pgplex/pgschema/releases/download/v1.13.3/pgschema-1.13.3-linux-${arch}" \
  /usr/local/bin/pgschema
chmod 0755 /usr/local/bin/pgschema
