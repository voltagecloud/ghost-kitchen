#!/usr/bin/env bash
# The runner supplies disposable services. The wrapper owns template cleanup.
# Supports --archive for zero-compile Stage B execution and Order Up package
# scoping via ORDER_UP_TIER + ORDER_UP_PACKAGES.
set -euo pipefail
cd "$(dirname "$0")/../.."

archive_mode=false
archive_file="${ORDER_UP_ARTIFACT_IN:-target/ci/nextest-ci.tar.zst}"
lane=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --archive)
      archive_mode=true
      shift
      ;;
    --archive-file)
      archive_mode=true
      archive_file="${2:?--archive-file requires a path}"
      shift 2
      ;;
    buzz-db|other)
      if [[ -n "$lane" ]]; then
        echo "usage: $0 [--archive] [--archive-file <path>] buzz-db|other" >&2
        exit 2
      fi
      lane="$1"
      shift
      ;;
    *)
      echo "usage: $0 [--archive] [--archive-file <path>] buzz-db|other" >&2
      exit 2
      ;;
  esac
done

if [[ -z "$lane" ]]; then
  echo "usage: $0 [--archive] [--archive-file <path>] buzz-db|other" >&2
  exit 2
fi

# Capture the exit status before partitioning. A failed discovery must fail both lanes.
packages=$(scripts/postgres-test-packages.sh)
lane_packages=()
while IFS= read -r package; do
  [[ -n "$package" ]] || continue
  if [[ "$package" == buzz-db ]]; then
    [[ "$lane" == buzz-db ]] || continue
  else
    [[ "$lane" == other ]] || continue
  fi
  lane_packages+=("$package")
done <<< "$packages"

if ((${#lane_packages[@]} == 0)); then
  echo "no PostgreSQL test packages were discovered for lane $lane" >&2
  exit 1
fi

# Honor Order Up blast-radius scoping on PRs; exit 0 cleanly when no PG package
# in this lane is affected.
case "${ORDER_UP_TIER:-full}" in
  scoped|quick|pr)
    [[ ${ORDER_UP_PACKAGES:-} != *$'\n'* ]] || exit 2
    read -ra requested <<< "${ORDER_UP_PACKAGES:-}"
    if ((${#requested[@]})); then
      scoped_packages=()
      for package in "${lane_packages[@]}"; do
        case " ${requested[*]} " in
          *" ${package} "*) scoped_packages+=("$package") ;;
        esac
      done
      if ((${#scoped_packages[@]} == 0)); then
        echo "skipping PostgreSQL lane $lane: no affected PostgreSQL packages in ORDER_UP_PACKAGES"
        exit 0
      fi
      lane_packages=("${scoped_packages[@]}")
    fi
    ;;
esac

if "$archive_mode"; then
  if [[ ! -f "$archive_file" ]]; then
    echo "nextest archive not found: $archive_file" >&2
    exit 1
  fi
  source scripts/ci/local-services.sh
  provision_local_services postgres --archive-file "$archive_file" "$lane"
  export PGHOST="${PGHOST:-localhost}"
  export PGPORT="${PGPORT:-5432}"
  export PGUSER="${PGUSER:-buzz}"
  export PGPASSWORD="${PGPASSWORD:-buzz_dev}"
  export PGSCHEMA_PLAN_HOST="${PGSCHEMA_PLAN_HOST:-$PGHOST}"
  export PGSCHEMA_PLAN_PORT="${PGSCHEMA_PLAN_PORT:-$PGPORT}"
  export PGSCHEMA_PLAN_USER="${PGSCHEMA_PLAN_USER:-$PGUSER}"
  export PGSCHEMA_PLAN_PASSWORD="${PGSCHEMA_PLAN_PASSWORD:-$PGPASSWORD}"
  export REDIS_URL="${REDIS_URL:-redis://localhost:6379}"
  export BUZZ_POSTGRES_ADMIN_URL="${BUZZ_POSTGRES_ADMIN_URL:-postgres://${PGUSER}:${PGPASSWORD}@${PGHOST}:${PGPORT}/postgres}"

  pkg_filter=""
  sep=""
  for package in "${lane_packages[@]}"; do
    pkg_filter+="${sep}package(${package})"
    sep=" | "
  done
  exec scripts/postgres-test-run.sh \
    --archive-file "$archive_file" \
    --workspace-remap . \
    -E "default() & (${pkg_filter}) & (kind(lib) | kind(test))"
fi

args=()
for package in "${lane_packages[@]}"; do
  args+=(-p "$package")
done
exec scripts/postgres-test-run.sh --locked --cargo-profile ci "${args[@]}" --lib --tests
