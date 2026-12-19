#!/usr/bin/env bash
# Stage A compile-once builder: compiles unit, PostgreSQL, and integration test
# binaries plus helper binaries (buzz-relay, buzz, git-credential-nostr) into a
# single cargo-nextest archive for Stage B zero-compile fan-out.
set -euo pipefail
cd "$(dirname "$0")/../.."

mode="order-up"
archive_out="${ORDER_UP_ARTIFACT_OUT:-target/ci/nextest-ci.tar.zst}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    full|order-up)
      mode="$1"
      shift
      ;;
    --archive-file)
      archive_out="${2:?--archive-file requires a path}"
      shift 2
      ;;
    *)
      echo "usage: $0 [full|order-up] [--archive-file <path>]" >&2
      exit 2
      ;;
  esac
done

# Use mold when available on PATH unless caller or mbx explicitly configured a linker.
if command -v mold >/dev/null 2>&1 && [[ "${BUZZ_DISABLE_MOLD:-0}" != "1" ]] \
   && [[ -z "${MBX_LINKER:-}" || "${MBX_LINKER:-}" == "system" ]]; then
  if [[ "${RUSTFLAGS:-}" != *fuse-ld=* ]]; then
    if command -v clang >/dev/null 2>&1 && [[ "${RUSTFLAGS:-}" != *"linker="* ]]; then
      export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C linker=clang -C link-arg=-fuse-ld=mold"
    else
      export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C link-arg=-fuse-ld=mold"
    fi
  fi
fi

full=true
need_integration=true
requested=()

if [[ "$mode" == "order-up" ]]; then
  case "${ORDER_UP_TIER:-full}" in
    scoped|quick|pr)
      # Order Up supplies one line of space-separated package names.
      [[ ${ORDER_UP_PACKAGES:-} != *$'\n'* ]] || exit 2
      read -ra requested <<< "${ORDER_UP_PACKAGES:-}"
      if ((${#requested[@]})); then
        full=false
        need_integration=false
        for package in "${requested[@]}"; do
          case "$package" in
            buzz-cli|git-credential-nostr)
              need_integration=true
              ;;
            buzz-auth|buzz-audit|buzz-core|buzz-sdk|buzz-search|buzz-workflow|\
            buzz-acp|buzz-agent|buzz-backend-kubernetes|buzz-backend-relay|\
            buzz-conformance|buzz-datastore-tracing|buzz-deletion|buzz-dev-mcp|\
            buzz-ingest|buzz-pair-relay|buzz-persona|buzz-relay-mesh|\
            buzz-sandbox-reaper|buzz-session-control|buzz-ws-client|\
            git-sign-nostr|sprig)
              ;;
            *)
              # Packages outside the scoped unit allowlist (e.g. buzz-relay,
              # buzz-db, buzz-admin, buzz-test-client) require the full suite.
              full=true
              need_integration=true
              break
              ;;
          esac
        done
      fi
      ;;
  esac
fi

mkdir -p "$(dirname "$archive_out")"

# Build helper binaries before archiving so .config/nextest.toml's
# [[profile.default.archive.include]] bundles them into the single .tar.zst.
if "$need_integration"; then
  cargo build --locked --profile ci -p buzz-relay -p git-credential-nostr -p buzz-cli
fi

if "$full"; then
  cargo nextest archive --locked --cargo-profile ci \
    --workspace --lib --bins --tests \
    --archive-file "$archive_out"
  # Doctests require rustdoc and cannot be archived; run them in Stage A.
  cargo test --locked -p buzz-auth --doc
  cargo test --locked -p buzz-db --doc
else
  archive_pkgs=("${requested[@]}")
  if "$need_integration"; then
    for extra in buzz-relay buzz-test-client; do
      case " ${archive_pkgs[*]} " in
        *" ${extra} "*) ;;
        *) archive_pkgs+=("$extra") ;;
      esac
    done
  fi
  cargo nextest archive --locked --cargo-profile ci \
    "${archive_pkgs[@]/#/--package=}" --lib --bins --tests \
    --archive-file "$archive_out"
  case " ${requested[*]} " in
    *" buzz-auth "*) cargo test --locked -p buzz-auth --doc ;;
  esac
  case " ${requested[*]} " in
    *" buzz-db "*) cargo test --locked -p buzz-db --doc ;;
  esac
fi
