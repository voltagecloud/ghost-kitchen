#!/usr/bin/env bash
# Install architecture-pinned buildctl + hadolint with strict SHA-256 verification.
set -euo pipefail

arch="${1:?usage: install-tools.sh amd64|arm64}"
case "$arch" in
  amd64)
    hadolint_arch=x86_64
    buildkit_sha=4c4f173e211d644cc02b04f6af5701d570888edcc28509e2b2835fa1cff49b67
    hadolint_sha=a61d39d96e6567f80066a978f37374116392ebae7024f1e09130eb1c96402244
    ;;
  arm64)
    hadolint_arch=arm64
    buildkit_sha=57def7822b3159b49843bcce41adde80f5622d0f28352acd5779a082b6ab9eb1
    hadolint_sha=1456de767eff1cdd566a4a2f73d600f98d9f7af7e010212de98b40a02e02802e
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
  fetch_verified "$buildkit_sha" \
    "https://github.com/moby/buildkit/releases/download/v0.35.2/buildkit-v0.35.2.linux-${arch}.tar.gz" \
    "$dir/buildkit.tgz"
  tar -xzf "$dir/buildkit.tgz" -C "$dir" bin/buildctl
  install -m 0755 "$dir/bin/buildctl" /usr/local/bin/buildctl
)

fetch_verified "$hadolint_sha" \
  "https://github.com/hadolint/hadolint/releases/download/v2.16.1/hadolint-linux-${hadolint_arch}" \
  /usr/local/bin/hadolint
chmod 0755 /usr/local/bin/hadolint
