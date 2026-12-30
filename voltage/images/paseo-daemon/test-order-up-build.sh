#!/bin/sh
# Exercise the image builder with an offline, dependency-free Rust fixture.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
src=$tmp/src
mkdir "$src"
build() (
  mkdir "$tmp/$1"
  cd "$tmp/$1"
  export CARGO_NET_OFFLINE=true RUSTFLAGS="-C target-feature=+crt-static"
  sh "$here/build-order-up.sh" "$src" "$PWD/out" "$here/../../../scripts/with-sccache.sh"
)
unset ORDER_UP_TARBALL_URL ORDER_UP_TARBALL_SHA256 ORDER_UP_REQUIRED
build disabled
test -z "$(ls -A "$tmp/disabled/out/bin" && ls -A "$tmp/disabled/out/plugin")"
if ORDER_UP_REQUIRED=1 build missing; then exit 1; fi
if ORDER_UP_TARBALL_URL=https://example.invalid/archive build unpinned; then exit 1; fi
if ORDER_UP_TARBALL_SHA256=bad build orphan; then exit 1; fi
mkdir -p "$src/crates" "$src/plugin/assets" "$src/plugin/client" "$src/plugin/server" "$src/plugin/shared"
echo '<svg/>' >"$src/plugin/assets/maple.svg"
cat >"$src/Cargo.toml" <<'TOML'
[package]
name = "order-up-server"
version = "0.0.0"
edition = "2021"
[[bin]]
name = "order-up-server"
path = "crates/main.rs"
TOML
mkdir -p "$src/benchmarks/order-up-core"
echo fixture >"$src/benchmarks/order-up-core/suite.yaml"
echo 'fn main() { print!("{}", include_str!("../benchmarks/order-up-core/suite.yaml")); }' >"$src/crates/main.rs"
cargo generate-lockfile --offline --manifest-path "$src/Cargo.toml"
touch "$src/plugin/OVERVIEW.md" "$src/plugin/index.client.tsx" "$src/plugin/index.server.ts"
if build incomplete; then exit 1; fi
echo '{"id":"lific-inbox","requirements":{"paseo":">=0.17.3 <0.22.0"}}' >"$src/plugin/paseo-plugin.json"
if ORDER_UP_REQUIRED=1 build missing-app-req; then exit 1; fi
echo '{"id":"lific-inbox","requirements":{"paseo":">=0.17.3 <0.22.0","app":">=0.19.0"}}' >"$src/plugin/paseo-plugin.json"
ORDER_UP_REQUIRED=1 build enabled
cmp "$src/plugin/paseo-plugin.json" "$tmp/enabled/out/plugin/paseo-plugin.json"
cmp "$src/plugin/assets/maple.svg" "$tmp/enabled/out/plugin/assets/maple.svg"
# Substitute only the download. Exercise the real checksum and extraction.
mkdir "$tmp/bin"
echo '{"id":"lific-inbox","requirements":{"paseo":">=0.17.3 <0.22.0","app":">=0.17.3"}}' >"$src/plugin/paseo-plugin.json"
tar -czf "$tmp/archive" -C "$tmp" src
cat >"$tmp/bin/curl" <<'CURL'
#!/bin/sh
cp "$ARCHIVE" source.tar.gz
CURL
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH" ARCHIVE="$tmp/archive"
export ORDER_UP_TARBALL_URL=https://example.invalid/archive
ORDER_UP_TARBALL_SHA256=$(sha256sum "$ARCHIVE" | cut -d ' ' -f1)
export ORDER_UP_TARBALL_SHA256
if build ambiguous; then exit 1; fi
src=$tmp/empty
mkdir "$src"
build pinned
test "$("$tmp/pinned/out/bin/order-up-server")" = fixture
jq -e '.requirements == {"paseo": ">=0.17.3 <0.22.0", "app": ">=0.17.3"}' \
  "$tmp/pinned/out/plugin/paseo-plugin.json" >/dev/null
test -s "$tmp/pinned/out/plugin/assets/maple.svg"
echo corrupted >>"$ARCHIVE"
if build corrupt; then exit 1; fi
out=$tmp/enabled/out
test "$("$out/bin/order-up-server")" = fixture
cd "$here"
node --input-type=module - "$out" <<'JS'
import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import { orderUpPlugins } from "./order-up.mjs";
const path = process.argv[2] + "/plugin";
const bin = process.argv[2] + "/bin/order-up-server";
assert.deepEqual(orderUpPlugins(false), {});
assert.throws(() => orderUpPlugins(true, path, bin + ".missing"));
assert.deepEqual(orderUpPlugins(true, path, bin), {
  "lific-inbox": { source: "directory", path, enabled: true },
});
writeFileSync(path + "/paseo-plugin.json", '{"id":"buzz-setup"}');
assert.throws(() => orderUpPlugins(true, path, bin));
JS

BUZZ_PASEO_OWNER=$(printf '%064d' 1)
export BUZZ_PASEO_OWNER
export BUZZ_PASEO_AGENTS_FILE="$tmp/agents.json"
for data in '' '[]' '[{}]'; do
  echo "$data" >"$BUZZ_PASEO_AGENTS_FILE"
  if node check-order-up-agents.mjs; then exit 1; fi
done
printf '[{"id":"worker","label":"Worker","agent":"%064d"}]' 2 >"$BUZZ_PASEO_AGENTS_FILE"
node check-order-up-agents.mjs
BUZZ_PASEO_AGENTS=$(cat "$BUZZ_PASEO_AGENTS_FILE")
export BUZZ_PASEO_AGENTS
rm "$BUZZ_PASEO_AGENTS_FILE"
if node check-order-up-agents.mjs; then exit 1; fi
unset BUZZ_PASEO_AGENTS_FILE
node check-order-up-agents.mjs
if BUZZ_PASEO_AGENTS=invalid node check-order-up-agents.mjs; then exit 1; fi
