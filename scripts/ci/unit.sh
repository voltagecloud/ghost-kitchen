#!/usr/bin/env bash
# GitHub and just run the full selection. Only Order Up opts into package scope.
# With --archive, runs from a prebuilt nextest archive with zero compilation.
set -euo pipefail
cd "$(dirname "$0")/../.."

archive_mode=false
archive_file="${ORDER_UP_ARTIFACT_IN:-target/ci/nextest-ci.tar.zst}"
mode=""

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
    full|order-up)
      if [[ -n "$mode" ]]; then
        echo "usage: $0 [--archive] [--archive-file <path>] [full|order-up]" >&2
        exit 2
      fi
      mode="$1"
      shift
      ;;
    *)
      echo "usage: $0 [--archive] [--archive-file <path>] [full|order-up]" >&2
      exit 2
      ;;
  esac
done

mode="${mode:-full}"

libraries=(buzz-core buzz-auth buzz-audit buzz-sdk buzz-workflow buzz-db buzz-search)
packages=(buzz-relay-mesh buzz-cli buzz-acp buzz-dev-mcp buzz-conformance
          buzz-backend-kubernetes buzz-sandbox-reaper buzz-agent)
empty_ok=()
full=true
case "$mode" in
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
esac

function run_nextest() {
  cargo nextest run --locked "$@"
}

function run_nextest_archive() {
  if command -v cargo >/dev/null 2>&1; then
    cargo nextest run "$@"
  elif command -v cargo-nextest >/dev/null 2>&1; then
    cargo-nextest nextest run "$@"
  else
    echo "neither cargo nor cargo-nextest is available on PATH" >&2
    exit 1
  fi
}

function pkg_or() {
  local sep='' pkg
  for pkg in "$@"; do
    printf '%spackage(%s)' "$sep" "$pkg"
    sep=' | '
  done
}

if "$full" && ! "$archive_mode"; then
  scripts/test-ensure-local-relay-key.sh
fi

if "$archive_mode"; then
  if [[ ! -f "$archive_file" ]]; then
    echo "nextest archive not found: $archive_file" >&2
    exit 1
  fi

  exprs=()
  if ((${#libraries[@]})); then
    exprs+=("(($(pkg_or "${libraries[@]}")) & kind(lib))")
    case " ${libraries[*]} " in
      *" buzz-auth "*)
        exprs+=("(package(buzz-auth) & kind(test) & binary(=mesh_jwks_proxy))") ;;
    esac
  fi
  if ((${#packages[@]})); then
    exprs+=("($(pkg_or "${packages[@]}"))")
  fi
  if "$full"; then
    exprs+=(
      "(package(buzz-db) & kind(test) & binary(=observability_source))"
      "(package(buzz-pubsub) & kind(lib) & test(/^conn_control::tests::/))"
      "(package(buzz-media) & kind(lib) & test(=bucket_index::tests::bucket_snapshot_json_round_trip_preserves_community_keys))"
      "(package(buzz-admin) & (test(storage_snapshot) + test(/^communities::tests::/) + test(/^tests::communities_/) + test(=tests::partition_audit_outcomes_keep_their_json_names_and_exit_codes) + test(/^nip_fi::tests::/) + test(/^user_deletions::tests::/)))"
      "(package(buzz-relay) & (kind(lib) | (kind(bin) & binary(=buzz-relay))) & ($(<scripts/ci/relay-unit.filter)))"
      "(package(buzz-relay) & kind(test) & binary(=boot_lifecycle))"
      "(package(buzz-test-client) & kind(lib) & test(/^loadgen::/))"
    )
  fi

  if ((${#exprs[@]})); then
    combined=""
    sep=""
    for expr in "${exprs[@]}"; do
      combined+="${sep}${expr}"
      sep=" | "
    done
    run_nextest_archive --archive-file "$archive_file" --workspace-remap . -E "$combined"
  fi
  if ! "$full" && ((${#empty_ok[@]})); then
    run_nextest_archive --archive-file "$archive_file" --workspace-remap . \
      --no-tests=pass -E "$(pkg_or "${empty_ok[@]}")"
  fi
  # Doctests run in Stage A (build-archive.sh); Stage B images omit rustc/rustdoc.
  exit 0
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
