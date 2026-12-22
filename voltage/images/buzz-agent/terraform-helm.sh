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
# Walk from the filesystem root without following links. Pin each parent
# while creating its children and replace only a safe regular file.
python3 -I - "$HOME" "$dest" "$work/out/helm" <<'PY'
import os
from pathlib import Path
import secrets
import shutil
import stat
import sys

home, dest, binary = map(Path, sys.argv[1:])
if not home.is_absolute() or home == Path('/') or home not in dest.parents:
    sys.exit('invalid sandbox destination')
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
parent = os.open('/', flags)
for index, part in enumerate(dest.parts[1:], 1):
    if index >= len(home.parts):
        try:
            os.mkdir(part, 0o755, dir_fd=parent)
        except FileExistsError:
            pass
    child = os.open(part, flags, dir_fd=parent)
    os.close(parent)
    parent = child


def check_target():
    try:
        target = os.stat('helm', dir_fd=parent, follow_symlinks=False)
    except FileNotFoundError:
        return
    if not stat.S_ISREG(target.st_mode) or target.st_nlink != 1:
        sys.exit('unsafe helm target')


check_target()
name = '.helm-' + secrets.token_hex(16)
fd = os.open(name, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=parent)
try:
    with os.fdopen(fd, 'wb') as output, binary.open('rb') as source:
        shutil.copyfileobj(source, output)
        output.flush()
        os.fchmod(fd, 0o755)
    check_target()
    os.replace(name, 'helm', src_dir_fd=parent, dst_dir_fd=parent)
except BaseException:
    os.unlink(name, dir_fd=parent)
    raise
PY
# Run only the private verified copy, even if the destination changes.
chmod 0755 "$work/out/helm"
"$work/out/helm" version --short
