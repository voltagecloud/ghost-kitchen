#!/bin/sh
# Run a Rust build command with sccache as the compiler wrapper when CI
# supplies one, and unchanged otherwise.
#
# The image builds with a shared cache give each
# Dockerfile RUN step that compiles Rust:
#   --mount=type=bind,from=sccache,target=/opt/sccache   the sccache binary
#   --mount=type=secret,id=sccache_env                   SCCACHE_* settings,
#                                                        one NAME=value a line
# Local builds supply neither, so the command runs without a cache.
#
# Usage: sh with-sccache.sh cargo build ...
set -eu

bin=/opt/sccache/sccache
env_file=/run/secrets/sccache_env
if [ ! -x "$bin" ] || [ ! -s "$env_file" ]; then
  exec "$@"
fi

# export "NAME=value" does not evaluate the value; only SCCACHE_* names pass.
while IFS= read -r line; do
  # shellcheck disable=SC2163 # $line is NAME=value, exported as written.
  case $line in
    SCCACHE_*=*) export "$line" ;;
  esac
done < "$env_file"

# An unreachable cache falls back to rustc instead of failing the build.
export SCCACHE_IGNORE_SERVER_IO_ERROR=1
# Each build's server listens on its own Unix socket. Concurrent RUN steps can
# share a network namespace (they do on the CI builders), where servers on
# sccache's fixed TCP port collide and the later step builds without the cache.
# A failure to set the cache up never fails the build: it runs without it.
if ! work=$(mktemp -d 2>/dev/null); then
  echo "with-sccache: no temporary directory for the sccache server; building without the cache" >&2
  exec "$@"
fi
export SCCACHE_SERVER_UDS="$work/server.sock"
# Keep at most 4 KiB of the server's startup output, and print only a fixed
# reason: build logs may be public.
{
  if "$bin" --start-server 2>&1; then code=0; else code=$?; fi
  echo "$code" >"$work/start-code"
} | { head -c 4096 >"$work/start-log" || true; cat >/dev/null; } || true
read -r code <"$work/start-code" 2>/dev/null || code=1
if [ "$code" != 0 ]; then
  reason="unrecognized error"
  if grep -q 'Address in use' "$work/start-log" 2>/dev/null; then
    reason="its address is in use"
  fi
  rm -rf "$work" || true
  echo "with-sccache: the sccache server did not start ($reason); building without the cache" >&2
  exec "$@"
fi
# cc-rs also routes C and C++ through a RUSTC_WRAPPER named sccache.
export RUSTC_WRAPPER="$bin"

status=0
"$@" || status=$?
"$bin" --show-stats || true
"$bin" --stop-server >/dev/null 2>&1 || true
rm -rf "$work" || true
exit "$status"
