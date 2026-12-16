#!/usr/bin/env bash
# The runner supplies disposable services. The wrapper owns template cleanup.
set -euo pipefail
cd "$(dirname "$0")/../.."
case "${1:-}" in
  buzz-db|other) lane=$1 ;;
  *) echo "usage: $0 buzz-db|other" >&2; exit 2 ;;
esac
# Capture the exit status before partitioning. A failed discovery must fail both lanes.
packages=$(scripts/postgres-test-packages.sh)
args=()
while IFS= read -r package; do
  [[ -n "$package" ]] || continue
  if [[ "$package" == buzz-db ]]; then
    [[ "$lane" == buzz-db ]] || continue
  else
    [[ "$lane" == other ]] || continue
  fi
  args+=(-p "$package")
done <<< "$packages"
if ((${#args[@]} == 0)); then
  echo "no PostgreSQL test packages were discovered for lane $lane" >&2
  exit 1
fi
exec scripts/postgres-test-run.sh --locked --cargo-profile ci "${args[@]}" --lib --tests
