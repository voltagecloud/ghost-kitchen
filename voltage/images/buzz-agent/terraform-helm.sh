#!/bin/sh
# Install Helm 3.17.3 for ONE Terraform job sandbox from a supplied official release tarball.
# Usage: terraform-helm.sh TARBALL DEST_DIR   (DEST_DIR must be under $HOME)
# Nothing is extracted or run unless the tarball matches the pinned official SHA-256.
set -eu
fail() { echo "terraform-helm: $1" >&2; exit 1; }

case "$(uname -m)" in
  aarch64|arm64) ARCH=arm64; SUM=7944e3defd386c76fd92d9e6fec5c2d65a323f6fadc19bfb5e704e3eee10348e ;;
  x86_64|amd64) ARCH=amd64; SUM=ee88b3c851ae6466a3de507f7be73fe94d54cbf2987cbaa3d1a3832ea331f2cd ;;
  *) fail "unsupported architecture" ;;
esac

[ "$#" -eq 2 ] || fail "usage: terraform-helm.sh TARBALL DEST_DIR"
tarball=$1; dest=$2
[ -n "${HOME:-}" ] || fail "HOME is not set"
case "$dest" in "$HOME"/*) ;; *) fail "destination must be under HOME" ;; esac
case "$dest" in *..*) fail "destination must not contain .." ;; esac
[ -f "$tarball" ] && [ ! -L "$tarball" ] || fail "tarball input is missing"

work=$(mktemp -d "${TMPDIR:-/tmp}/terraform-helm.XXXXXX")
trap 'rm -rf "$work"' EXIT INT TERM
# Verify a private copy so the file cannot change between the check and the extraction.
cp "$tarball" "$work/helm.tar.gz" || fail "tarball input is unreadable"
actual=$(sha256sum "$work/helm.tar.gz" | cut -d' ' -f1)
[ "$actual" = "$SUM" ] || fail "checksum mismatch, refusing to extract"

mkdir "$work/out"
tar -xzf "$work/helm.tar.gz" -C "$work/out" --strip-components=1 "linux-$ARCH/helm" || fail "extraction failed"
[ -f "$work/out/helm" ] && [ ! -L "$work/out/helm" ] || fail "helm binary missing from tarball"
mkdir -p "$dest"
mv "$work/out/helm" "$dest/helm"
chmod 0755 "$dest/helm"
"$dest/helm" version --short
