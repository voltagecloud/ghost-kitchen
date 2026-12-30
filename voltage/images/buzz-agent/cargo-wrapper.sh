#!/bin/sh
# Scoped Cargo wrapper for OrderUp coding pods.
# Preserves existing compiler caches, linker, explicit profile settings, and
# bounded concurrency. For compiling commands inside voltagecloud/backend,
# applies compact dev/test debug info where compatible and safely seeds warm
# read-only Cargo artifacts into job-private storage before exec'ing cargo.
real="${BUZZ_REAL_CARGO:-/usr/local/libexec/rustup/cargo}"
seed_helper="${BUZZ_SEED_CARGO_BIN:-/usr/local/bin/buzz-seed-cargo}"

if [ "${BUZZ_BACKEND_CACHE_DISABLE:-0}" = "1" ]; then
  exec "$real" "$@"
fi

sub=""
chdir=""
manifest_path=""
expect_next=""
for arg in "$@"; do
  if [ -n "$expect_next" ]; then
    case "$expect_next" in
      chdir) [ -z "$chdir" ] && chdir="$arg" ;;
      manifest) manifest_path="$arg" ;;
    esac
    expect_next=""
    continue
  fi
  if [ -z "$sub" ]; then
    case "$arg" in
      +*) continue ;;
      -C) expect_next="chdir"; continue ;;
      --color|--config|-Z) expect_next="skip"; continue ;;
      --manifest-path) expect_next="manifest"; continue ;;
      --manifest-path=*) manifest_path="${arg#--manifest-path=}"; continue ;;
      -*) continue ;;
      *) sub="$arg"; continue ;;
    esac
  fi
  case "$arg" in
    --manifest-path) expect_next="manifest" ;;
    --manifest-path=*) manifest_path="${arg#--manifest-path=}" ;;
  esac
done

case "$sub" in
  b|build|c|check|clippy|bench|d|doc|install|llvm-cov|nextest|r|run|t|test) ;;
  *) exec "$real" "$@" ;;
esac

search_dir="$PWD"
if [ -n "$manifest_path" ]; then
  search_dir="$(dirname "$manifest_path")"
elif [ -n "$chdir" ]; then
  search_dir="$chdir"
fi

repo_root=""
dir="$search_dir"
if [ -d "$dir" ]; then
  dir="$(cd "$dir" 2>/dev/null && pwd -P)" || dir="$search_dir"
fi
while [ -n "$dir" ]; do
  if [ -e "$dir/.git" ]; then
    repo_root="$dir"
    break
  fi
  parent="$(dirname "$dir")"
  [ "$parent" = "$dir" ] && break
  dir="$parent"
done

is_backend=0
if [ -n "${BUZZ_SEED_REPO:-}" ]; then
  [ "$BUZZ_SEED_REPO" = "voltagecloud/backend" ] && is_backend=1
elif [ -n "$repo_root" ]; then
  origin_url="$(git -C "$repo_root" remote get-url origin 2>/dev/null || true)"
  if [ -n "$origin_url" ] && printf '%s\n' "$origin_url" | grep -Eq '^(https?://[^/[:space:]]+/|ssh://[^/[:space:]]+/|[^@[:space:]]+@[^:[:space:]]+:)voltagecloud/backend(\.git)?/?$'; then
    is_backend=1
  fi
fi

if [ "$is_backend" = "1" ] && [ -x "$seed_helper" ]; then
  exec "$seed_helper" --exec-backend-cargo --real-cargo "$real" --workspace "${repo_root:-$search_dir}" -- "$@"
fi

exec "$real" "$@"
