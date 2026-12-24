#!/usr/bin/env bash
# Install the tool versions in Order Up's dev shell, with SHA-256 verification.
set -euo pipefail

case "${1:?usage: install-tools.sh amd64|arm64}" in
  amd64)
    cpu=x86_64 gitleaks_arch=x64 duckdb_arch=amd64
    deny_sha=0021d321c781f0159a150ca308859ad93ccce64a887b22ad2e129f096a8a2c07
    gitleaks_sha=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
    duckdb_sha=4711438f0fdb04f0441803409bec5430b763d4f2ac3482c1f97cfa6b5ecb4c15
    ;;
  arm64)
    cpu=aarch64 gitleaks_arch=arm64 duckdb_arch=arm64
    deny_sha=d27bdcc361099068db61652761633e338372d4fa318d38944f09af3b1639d52a
    gitleaks_sha=e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080
    duckdb_sha=b4acbd9d871c99788c303af982f2e39325f28fd415f9a927d0a73e206f09e75d
    ;;
  *) echo "Unsupported architecture: $1" >&2; exit 1 ;;
esac

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
fetch() {
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 --retry-all-errors "$2" -o "$dir/$3"
  printf '%s  %s\n' "$1" "$dir/$3" | sha256sum -c -
}

fetch "$deny_sha" "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.19.6/cargo-deny-0.19.6-${cpu}-unknown-linux-musl.tar.gz" deny.tgz
tar -xzf "$dir/deny.tgz" -C "$dir" --strip-components=1
install -m 0755 "$dir/cargo-deny" /usr/local/bin/cargo-deny

fetch "$gitleaks_sha" "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_${gitleaks_arch}.tar.gz" gitleaks.tgz
tar -xzf "$dir/gitleaks.tgz" -C "$dir" gitleaks
install -m 0755 "$dir/gitleaks" /usr/local/bin/gitleaks

fetch "$duckdb_sha" "https://github.com/duckdb/duckdb/releases/download/v1.5.2/libduckdb-linux-${duckdb_arch}.zip" duckdb.zip
unzip -q "$dir/duckdb.zip" libduckdb.so duckdb.h duckdb.hpp -d "$dir"
install -m 0755 "$dir/libduckdb.so" /usr/local/lib/libduckdb.so
install -m 0644 "$dir/duckdb.h" "$dir/duckdb.hpp" /usr/local/include/
ldconfig
