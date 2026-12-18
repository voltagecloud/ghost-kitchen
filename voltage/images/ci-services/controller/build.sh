#!/usr/bin/env bash
set -euo pipefail

if [[ -f /src/Cargo.toml ]]; then
  cp -a /src/. /build/
else
  url="${ORDER_UP_TARBALL_URL:-}"
  sha="${ORDER_UP_TARBALL_SHA256:-}"
  if [[ -z "$url" || -z "$sha" ]]; then
    mapfile -t pin < /order-up-source.env
    if ! [[ ${#pin[@]} == 3 && ${pin[0]} == ORDER_UP_REQUIRED=1 &&
      ${pin[1]} =~ ^ORDER_UP_TARBALL_URL=https://codeload[.]github[.]com/tee8z/order-up/tar[.]gz/[0-9a-f]{40}$ &&
      ${pin[2]} =~ ^ORDER_UP_TARBALL_SHA256=[0-9a-f]{64}$ ]]; then
      echo "Invalid controller pin in order-up-source.env" >&2
      exit 1
    fi
    url="${pin[1]#*=}"
    sha="${pin[2]#*=}"
  fi
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 --retry-all-errors "$url" -o source.tar.gz
  printf '%s  source.tar.gz\n' "$sha" | sha256sum -c -
  tar -xzf source.tar.gz --strip-components=1
fi

export PATH="/opt/sccache:${PATH}"
bash /with-sccache.sh cargo build --locked --release -p order-up-server --bin order-up-server
mkdir -p /out
install -m 0755 -s target/release/order-up-server /out/order-up-server
