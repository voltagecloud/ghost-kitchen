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
version=1.6.5
release="https://storage.googleapis.com/antigravity-public/antigravity-cli/$version-6320729260687360"
case "$(uname -m)" in
    x86_64|amd64)
        url="$release/linux-x64/cli_linux_x64.tar.gz"
        sha512=3b9749fb83e1b10b22aa168449467d417b216a1dac595d574453f86c7f8022c46004381f9d5bf8898b44dd5bbc6cbacc9abc3c4b338dbcafb02f4962f36bb1f8 ;;
    aarch64|arm64)
        url="$release/linux-arm/cli_linux_arm64.tar.gz"
        sha512=e9133262ff02b247489eca683d912334033875cc86e59300fcaa237b84696d7b66de345a69abdec01fa15a7fd4876abbd4d87347f06a8128ff891e89c664984e ;;
    *) echo "Unsupported architecture for agy: $(uname -m)" >&2; exit 1 ;;
esac
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-all-errors "$url" -o "$work/agy.tar.gz"
echo "$sha512  $work/agy.tar.gz" | sha512sum -c -
tar -xzf "$work/agy.tar.gz" -C "$work" antigravity
install -D -o root -g root -m 0755 "$work/antigravity" "$destination"
test "$(HOME="$work" "$destination" --version)" = "$version"
