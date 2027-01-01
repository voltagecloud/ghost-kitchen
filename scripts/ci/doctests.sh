#!/usr/bin/env bash
# nextest cannot archive rustdoc tests. Run the selected typestate examples
# together while the compiler is available, before the archive-only runners.
set -euo pipefail
cd "$(dirname "$0")/../.."

packages=()
for package in buzz-auth buzz-db buzz-acp buzz-backend-kubernetes buzz-sdk; do
  if [[ "$1" == full || " $* " == *" $package "* ]]; then
    packages+=("-p" "$package")
  fi
done
if ((${#packages[@]})); then
  cargo test --locked "${packages[@]}" --doc
fi
