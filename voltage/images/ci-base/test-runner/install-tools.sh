#!/usr/bin/env bash
# Install architecture-pinned runtime binaries for ci-test-runner / ci-test-services.
# Intentionally installs zero rustc/cargo toolchain components.
set -euo pipefail

arch="${1:?usage: install-tools.sh amd64|arm64}"
case "$arch" in
  amd64)
    cpu=x86_64
    nextest_sha=a098eed56f2dd88c7fdca1e554a6b99fa1ffbd2a7a1c41b865700112981f6f52
    pgschema_sha=83d5c6c08e19cdf09bbc00c44aa60ae7fd6047760e4107f17182a60915f2ae14
    ;;
  arm64)
    cpu=aarch64
    nextest_sha=2a6d9e1dd07b56b4bbe03b73778615dbff2f623e54c8dd4fa9642901e11494ee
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

(
  dir="$(mktemp -d)"
  trap 'rm -rf "$dir"' EXIT
  fetch_verified "$nextest_sha" \
    "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.136/cargo-nextest-0.9.136-${cpu}-unknown-linux-gnu.tar.gz" \
    "$dir/nextest.tgz"
  tar -xzf "$dir/nextest.tgz" -C "$dir"
  install -m 0755 "$(find "$dir" -type f -name cargo-nextest | head -n 1)" /usr/local/bin/cargo-nextest
)

fetch_verified "$pgschema_sha" \
  "https://github.com/pgplex/pgschema/releases/download/v1.13.3/pgschema-1.13.3-linux-${arch}" \
  /usr/local/bin/pgschema
chmod 0755 /usr/local/bin/pgschema
