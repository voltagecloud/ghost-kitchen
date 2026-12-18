#!/usr/bin/env bash
# Build order-up-verifier from either a mounted local checkout (--build-context
# order-up-src=...) or the checksum-pinned tarball in
# voltage/images/paseo-daemon/order-up-source.env (or explicit build args).
set -euo pipefail

download() {
  local url=$1 sha=$2 file=$3
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 --retry-all-errors "$url" -o "$file"
  printf '%s  %s\n' "$sha" "$file" | sha256sum -c -
}

url=${ORDER_UP_TARBALL_URL:-}
sha=${ORDER_UP_TARBALL_SHA256:-}

if [[ -n "$url$sha" ]]; then
  if [[ -d /src ]] && [[ -n "$(ls -A /src 2>/dev/null || true)" ]]; then
    echo "Specify either order-up-src build context or ORDER_UP_TARBALL_*, not both" >&2
    exit 1
  fi
  case "$url" in https://*) ;; *) echo "ORDER_UP_TARBALL_URL must be https://" >&2; exit 1 ;; esac
  case "$sha" in *[!a-f0-9]*) echo "ORDER_UP_TARBALL_SHA256 must be lowercase hex" >&2; exit 1 ;; esac
  [[ ${#sha} -eq 64 ]] || { echo "ORDER_UP_TARBALL_SHA256 must be 64 hex chars" >&2; exit 1; }
  download "$url" "$sha" source.tar.gz
  mkdir -p /source
  tar -xzf source.tar.gz --strip-components=1 -C /source
  src=/source
elif [[ -f /src/Cargo.toml ]]; then
  src=/src
elif [[ -f /order-up-source.env ]]; then
  mapfile -t pin < /order-up-source.env
  if ! [[ ${#pin[@]} -eq 3 && ${pin[0]} == ORDER_UP_REQUIRED=1 &&
      ${pin[1]} =~ ^ORDER_UP_TARBALL_URL=https://codeload[.]github[.]com/tee8z/order-up/tar[.]gz/[0-9a-f]{40}$ &&
      ${pin[2]} =~ ^ORDER_UP_TARBALL_SHA256=[0-9a-f]{64}$ ]]; then
    echo "Invalid Order Up pin in /order-up-source.env" >&2
    exit 1
  fi
  download "${pin[1]#*=}" "${pin[2]#*=}" source.tar.gz
  mkdir -p /source
  tar -xzf source.tar.gz --strip-components=1 -C /source
  src=/source
else
  echo "Supply order-up-src build context, ORDER_UP_TARBALL_*, or /order-up-source.env" >&2
  exit 1
fi

test -s "$src/crates/order-up-verifier/src/sandbox.rs" || {
  echo "Order Up source is missing crates/order-up-verifier/src/sandbox.rs" >&2
  exit 1
}

cp -a "$src/Cargo.toml" "$src/Cargo.lock" "$src/crates" .
if [[ -x /with-sccache.sh ]]; then
  sh /with-sccache.sh cargo build --locked --release -p order-up-verifier --bin order-up-verifier
else
  cargo build --locked --release -p order-up-verifier --bin order-up-verifier
fi
install -D -m 0755 -s target/release/order-up-verifier /out/order-up-verifier
