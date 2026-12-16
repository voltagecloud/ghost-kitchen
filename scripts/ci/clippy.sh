#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
selection=(--workspace)
case "${1:-full}" in
  full) ;;
  order-up)
    case "${ORDER_UP_TIER:-full}" in
      scoped|quick|pr)
        # Order Up supplies one line of space-separated package names.
        [[ ${ORDER_UP_PACKAGES:-} != *$'\n'* ]] || exit 2
        read -ra packages <<< "${ORDER_UP_PACKAGES:-}"
        if ((${#packages[@]})); then
          selection=("${packages[@]/#/--package=}")
        fi ;;
    esac ;;
  *) echo "usage: $0 [full|order-up]" >&2; exit 2 ;;
esac
exec cargo clippy --locked --all-targets "${selection[@]}" -- -D warnings
