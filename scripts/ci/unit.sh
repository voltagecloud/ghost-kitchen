#!/usr/bin/env bash
# GitHub and just run the full selection. Only Order Up opts into package scope.
set -euo pipefail
cd "$(dirname "$0")/../.."

libraries=(buzz-core buzz-auth buzz-audit buzz-sdk buzz-workflow buzz-db buzz-search)
packages=(buzz-relay-mesh buzz-cli buzz-acp buzz-dev-mcp buzz-conformance
          buzz-backend-kubernetes buzz-sandbox-reaper buzz-agent)
empty_ok=()
full=true
case "${1:-full}" in
  full) ;;
  order-up)
    case "${ORDER_UP_TIER:-full}" in
      scoped|quick|pr)
        # Order Up supplies one line of space-separated package names.
        [[ ${ORDER_UP_PACKAGES:-} != *$'\n'* ]] || exit 2
        read -ra requested <<< "${ORDER_UP_PACKAGES:-}"
        if ((${#requested[@]})); then
          selected_libs=()
          selected_packages=()
          full=false
          for package in "${requested[@]}"; do
            case "$package" in
              buzz-auth|buzz-audit|buzz-core|buzz-sdk|buzz-search|buzz-workflow)
                selected_libs+=("$package") ;;
              buzz-acp|buzz-agent|buzz-backend-kubernetes|buzz-backend-relay|buzz-cli|buzz-conformance|buzz-datastore-tracing|buzz-deletion|buzz-dev-mcp|buzz-ingest|buzz-pair-relay|buzz-persona|buzz-relay-mesh|buzz-sandbox-reaper|buzz-session-control|buzz-ws-client|git-sign-nostr)
                selected_packages+=("$package") ;;
              sprig|git-credential-nostr) empty_ok+=("$package") ;;
              *) full=true; break ;;
            esac
          done
          if ! "$full"; then
            libraries=("${selected_libs[@]}")
            packages=("${selected_packages[@]}")
          fi
        fi
        ;;
    esac ;;
  *) echo "usage: $0 [full|order-up]" >&2; exit 2 ;;
esac

function run_nextest() {
  cargo nextest run --locked "$@"
}

if "$full"; then
  scripts/test-ensure-local-relay-key.sh
fi

# Batch targets with identical selection rules so Cargo resolves their shared
# dependencies once. Keep the compile-fail doctests separate from nextest.
if ((${#libraries[@]})); then
  run_nextest --lib "${libraries[@]/#/--package=}"
  case " ${libraries[*]} " in
    *" buzz-auth "*)
      run_nextest -p buzz-auth --test mesh_jwks_proxy
      cargo test --locked -p buzz-auth --doc ;;
  esac
fi
if ((${#packages[@]})); then
  run_nextest "${packages[@]/#/--package=}"
fi
if ! "$full"; then
  if ((${#empty_ok[@]})); then
    run_nextest --no-tests=pass "${empty_ok[@]/#/--package=}"
  fi
  exit 0
fi

run_nextest -p buzz-db --test observability_source
cargo test --locked -p buzz-db --doc
run_nextest -p buzz-pubsub --lib -E 'test(/^conn_control::tests::/)'
run_nextest -p buzz-media --lib -E 'test(=bucket_index::tests::bucket_snapshot_json_round_trip_preserves_community_keys)'
run_nextest -p buzz-admin -E 'test(storage_snapshot) + test(/^communities::tests::/) + test(/^tests::communities_/) + test(=tests::partition_audit_outcomes_keep_their_json_names_and_exit_codes) + test(/^nip_fi::tests::/) + test(/^user_deletions::tests::/)'

# Keep the relay allowlist aligned with the Cargo-only fallback in run-tests.sh.
run_nextest -p buzz-relay --lib --bin buzz-relay -E "$(<scripts/ci/relay-unit.filter)"
run_nextest -p buzz-relay --test boot_lifecycle
run_nextest -p buzz-test-client --lib -E 'test(/^loadgen::/)'
