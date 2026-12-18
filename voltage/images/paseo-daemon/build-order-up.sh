#!/bin/sh
# Run in an empty build directory. No network for default or checkout builds
# until Cargo resolves the locked dependencies.
set -eu
src=$1 out=$2 wrapper=$3
mkdir -p "$out/bin" "$out/plugin"
url=${ORDER_UP_TARBALL_URL:-}
sha=${ORDER_UP_TARBALL_SHA256:-}
if [ -n "$url$sha" ]; then
  test ! -f "$src/Cargo.toml"
  case "$url" in https://*) ;; *) exit 1 ;; esac
  case "$sha" in *[!a-f0-9]*) exit 1 ;; esac
  test "${#sha}" = 64
  curl --proto '=https' -fsSL --retry 5 --retry-all-errors "$url" -o source.tar.gz
  printf '%s  source.tar.gz\n' "$sha" | sha256sum -c -
  tar -xzf source.tar.gz --strip-components=1
elif [ -f "$src/Cargo.toml" ]; then
  cp -a "$src/Cargo.toml" "$src/Cargo.lock" "$src/crates" "$src/plugin" .
  # Newer servers embed this suite at compile time. Older checkouts may omit it.
  if [ -d "$src/benchmarks/order-up-core" ]; then
    mkdir benchmarks
    cp -a "$src/benchmarks/order-up-core" benchmarks/
  fi
elif [ "${ORDER_UP_REQUIRED:-0}" = 0 ] && [ -z "$(ls -A "$src")" ]; then
  exit 0
else
  echo "OrderUp source required" >&2
  exit 1
fi

test -s Cargo.toml
test -s Cargo.lock
test -s plugin/paseo-plugin.json
cp -a plugin/paseo-plugin.json plugin/OVERVIEW.md plugin/index.client.tsx plugin/index.server.ts plugin/client plugin/server plugin/shared "$out/plugin/"
# The pinned Order Up archive predates separate app requirements. Retire
# this fallback when the pin includes the app range.
if jq -e '.id == "lific-inbox" and .requirements == {"paseo": ">=0.17.3 <0.22.0"}' plugin/paseo-plugin.json >/dev/null; then
  jq '.requirements.app = ">=0.17.3"' plugin/paseo-plugin.json >"$out/plugin/paseo-plugin.json"
fi
sh "$wrapper" cargo build --locked --release -p order-up-server --bin order-up-server
install -m 0755 -s target/release/order-up-server "$out/bin/order-up-server"
readelf -l "$out/bin/order-up-server" > headers
if grep -q INTERP headers; then
  echo "order-up-server must be statically linked" >&2
  exit 1
fi
