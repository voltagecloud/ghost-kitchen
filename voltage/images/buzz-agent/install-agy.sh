#!/bin/sh
# Install the pinned Antigravity CLI (`agy`) for the image's architecture.
#   sh install-agy.sh <destination>
# Google publishes one binary per platform and release. The URLs and SHA-512
# digests below come from the release manifests that Google's own installer
# reads (antigravity.google/cli/install.sh). The paseo-daemon image runs the
# same script, so both images carry the same release.
#
# The destination must be root-owned: agy's background updater then cannot
# replace the pinned binary at runtime.
set -eu
destination="$1"
version=1.5.29
release="https://storage.googleapis.com/antigravity-public/antigravity-cli/$version-4984632496750592"
case "$(uname -m)" in
    x86_64|amd64)
        url="$release/linux-x64/cli_linux_x64.tar.gz"
        sha512=c1a8daa2fba8a7e03d2281c524bf48ff8f76d83d8f91b8dda24d9638b913eed3c98a83bc7b2d3e46ca285ce908bc363ac0d04332a37b53ffa24bab989f892c26 ;;
    aarch64|arm64)
        url="$release/linux-arm/cli_linux_arm64.tar.gz"
        sha512=040fbdca9f8baac95744e03d5861229745861d694ef59c5c52d24b9fc430e31f99f3a355debac8692dde8a9f260e2a85842c9611d0df4dc52cf92149b3ec1b3b ;;
    *) echo "Unsupported architecture for agy: $(uname -m)" >&2; exit 1 ;;
esac
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-all-errors "$url" -o "$work/agy.tar.gz"
echo "$sha512  $work/agy.tar.gz" | sha512sum -c -
tar -xzf "$work/agy.tar.gz" -C "$work" antigravity
install -D -o root -g root -m 0755 "$work/antigravity" "$destination"
test "$(HOME="$work" "$destination" --version)" = "$version"
