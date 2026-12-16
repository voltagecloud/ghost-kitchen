#!/usr/bin/env bash
# Fail unless $1 (default /usr/bin/bwrap) is an executable, non-setuid Bubblewrap.
# Build jobs rely on the Pod allowing unprivileged user namespaces, not setuid.
# Use `test !`, not `! test`: set -e ignores a command negated with `!`.
set -eu
bwrap="${1:-/usr/bin/bwrap}"
test -x "$bwrap"
test ! -u "$bwrap"
"$bwrap" --version | grep -q "^bubblewrap "
