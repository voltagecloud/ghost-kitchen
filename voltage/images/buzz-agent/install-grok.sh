#!/bin/sh
# Install the pinned Grok Build CLI (`grok`) for the image's architecture.
#   sh install-grok.sh <destination>
# xAI publishes one brotli-compressed native binary per platform on npm under
# @xai-official/grok-linux-{x64,arm64}. The paseo-daemon image runs the same
# script, so both images carry the exact same release.
#
# The destination must be root-owned: grok's auto-updater then cannot replace
# the pinned binary at runtime.
set -eu
destination="$1"
version=1.0.122
case "$(uname -m)" in
    x86_64|amd64)
        url="https://registry.npmjs.org/@xai-official/grok-linux-x64/-/grok-linux-x64-$version.tgz"
        sha512=2895809f377da69b7f7cdf28a3649809da4066ebbde203c34364d61cbda4e67dd44cad3972920a29d31924e2fe76c47e0241e1f33e0d3113ddd46ce12fdb7afa ;;
    aarch64|arm64)
        url="https://registry.npmjs.org/@xai-official/grok-linux-arm64/-/grok-linux-arm64-$version.tgz"
        sha512=13a50739b6729f1031ac042408b7c9014119d377b04a14d459fd19baeebf477aa2b3eaa36a50dd0a965a3f2a6c9cecba727dcaa98ce252acfa892849db2ea76d ;;
    *) echo "Unsupported architecture for grok: $(uname -m)" >&2; exit 1 ;;
esac
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-all-errors "$url" -o "$work/grok.tgz"
echo "$sha512  $work/grok.tgz" | sha512sum -c -
tar -xzf "$work/grok.tgz" -C "$work" package/bin/grok.br
node -e '
const fs = require("node:fs");
const zlib = require("node:zlib");
const compressed = fs.readFileSync(process.argv[1]);
fs.writeFileSync(process.argv[2], zlib.brotliDecompressSync(compressed));
' "$work/package/bin/grok.br" "$work/grok"
install -D -o root -g root -m 0755 "$work/grok" "$destination"
HOME="$work" GROK_HOME="$work/.grok" "$destination" --version | grep -q "$version"
