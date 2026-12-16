#!/usr/bin/env bash
set -euo pipefail

download() {
    local url=$1 sha=$2 file=$3
    curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 "$url" -o "$file"
    printf '%s  %s\n' "$sha" "$file" | sha256sum -c -
}

# Parse the controller pin as data. Local builds and CI use the same source.
mapfile -t pin < /order-up-source.env
if ! [[ ${#pin[@]} == 3 && ${pin[0]} == ORDER_UP_REQUIRED=1 &&
    ${pin[1]} =~ ^ORDER_UP_TARBALL_URL=https://codeload[.]github[.]com/tee8z/order-up/tar[.]gz/[0-9a-f]{40}$ &&
    ${pin[2]} =~ ^ORDER_UP_TARBALL_SHA256=[0-9a-f]{64}$ ]]; then
    echo "Invalid controller pin in order-up-source.env" >&2
    exit 1
fi
download "${pin[1]#*=}" "${pin[2]#*=}" source.tar.gz
tar -xzf source.tar.gz --strip-components=1 "order-up-${pin[1]##*/}"/{Cargo.toml,Cargo.lock,crates}

# libduckdb-sys 1.20001.0 targets DuckDB 2.0.1. Review the shared library
# and both release archive checksums whenever the binding changes.
if [[ $(sed -n '/^name = "libduckdb-sys"$/ {n;p;}' Cargo.lock) != 'version = "1.20001.0"' ]]; then
    echo "Update the DuckDB release pin for this Order Up revision" >&2
    exit 1
fi
arch=$(dpkg --print-architecture)
case "$arch" in
    amd64) sha=e25502612fed533a243b61f23a2a574daad030e7e88906222a5f0ab30d06769e ;;
    arm64) sha=811e8b4d0226f5e531f583aadc798070ffb33b350e3823be563a2ebeb2c68593 ;;
    *) echo "Unsupported DuckDB architecture: $arch" >&2; exit 1 ;;
esac
download "https://github.com/duckdb/duckdb/releases/download/v2.0.1/duckdb-shared-libs-linux-$arch.tar.gz" \
    "$sha" duckdb.tar.gz
mkdir /out
tar -xzf duckdb.tar.gz -C /out libduckdb.so duckdb.h
DUCKDB_LIB_DIR=/out DUCKDB_INCLUDE_DIR=/out \
    cargo build --locked --release -p order-up-fleet --bin order-up-fleet
install -m 0755 -s target/release/order-up-fleet /out/order-up-fleet
