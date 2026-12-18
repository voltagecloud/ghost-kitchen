#!/usr/bin/env bash
# The runner owns services and the database reset between the two relay runs.
set -euo pipefail
cd "$(dirname "$0")/../.."
db=${DB_TEST_BINARIES:-target/ci/postgres-test-binaries.json}
e2e=${E2E_TEST_BINARIES:-target/ci/e2e-test-binaries.json}
extracted=${BUZZ_NEXTEST_EXTRACTED_DIR:-}
scheduler=(e2e_event_reminder e2e_author_only_deletion e2e_existence_oracle)
relay=(
  e2e_persona e2e_team_catalog e2e_nostr_interop e2e_thread_roots e2e_project
  e2e_media e2e_media_extended e2e_media_video e2e_channel_agents
  e2e_channel_members e2e_membership_writes e2e_paseo_workspaces
  e2e_paseo_new_workspace e2e_paseo_agents e2e_paseo_channel_settings
  e2e_paseo_delegated_channels e2e_solo_sharing
)

function run_nextest() {
  if command -v cargo >/dev/null 2>&1; then
    cargo nextest run "$@"
  elif command -v cargo-nextest >/dev/null 2>&1; then
    cargo-nextest nextest run "$@"
  else
    echo "neither cargo nor cargo-nextest is available on PATH" >&2
    exit 1
  fi
}

function backend() {
  if [[ -n "$extracted" ]]; then
    run_nextest \
      --binaries-metadata "$extracted/target/nextest/binaries-metadata.json" \
      --cargo-metadata "$extracted/target/nextest/cargo-metadata.json" \
      --target-dir-remap "$extracted/target" \
      --workspace-remap . \
      "$@"
  else
    run_nextest --binaries-metadata "$db" "$@"
  fi
}

function run_e2e() {
  if [[ -n "$extracted" ]]; then
    run_nextest \
      --binaries-metadata "$extracted/target/nextest/binaries-metadata.json" \
      --cargo-metadata "$extracted/target/nextest/cargo-metadata.json" \
      --target-dir-remap "$extracted/target" \
      --workspace-remap . \
      "$@"
  else
    run_nextest --binaries-metadata "$e2e" "$@"
  fi
}

function binaries() {
  local sep='' name
  for name in "$@"; do
    printf '%sbinary(=%s)' "$sep" "$name"
    sep=' | '
  done
}

case "${1:-}" in
  build)
    mkdir -p "$(dirname "$db")" "$(dirname "$e2e")"
    list=(nextest list --locked --cargo-profile ci --list-type binaries-only --message-format json)
    cargo "${list[@]}" -p buzz-relay --lib > "$db"
    tests=("${scheduler[@]}" "${relay[@]}" e2e_relay)
    cargo "${list[@]}" -p buzz-test-client "${tests[@]/#/--test=}" > "$e2e"
    cargo build --locked --profile ci -p buzz-relay -p git-credential-nostr -p buzz-cli ;;
  git) backend --run-ignored ignored-only -E 'package(buzz-relay) & kind(lib) & test(/api::git::settings::tests::external_infra::/)' ;;
  attachments) backend --run-ignored ignored-only -E 'package(buzz-relay) & kind(lib) & test(/api::admin::postgres_tests::external_infra_minio_tests::/)' ;;
  quota) backend --run-ignored all -E 'package(buzz-relay) & kind(lib) & (test(/^rejection::/) | test(/^admission::/))' ;;
  replay) backend --run-ignored ignored-only -E 'package(buzz-relay) & kind(lib) & test(/^api::nip_fi::route_integration_tests::external_infra_redis::/)' ;;
  workflow) backend -E 'package(buzz-relay) & kind(lib) & test(/workflow_sink/)' ;;
  scheduler)
    run_e2e --run-ignored ignored-only \
      -E "$(binaries "${scheduler[@]}")" ;;
  relay)
    # Only the membership and invitation regressions from e2e_relay run here.
    subset='binary(=e2e_relay) & (
      test(invite)
      | test(nip43_membership_snapshots_are_rejected)
      | test(nip29_departure_wire)
      | test(nip29_batch_put_user_wire)
      | test(nip29_announce_channel_wire)
      | test(nip29_unlisted_channel_wire)
      | test(nip29_solo_share_and_convert_wire)
      | test(nip29_member_raises_guest_agent)
      | test(nip29_guest_is_read_only_in_normal_channel)
      | test(nip29_relay_rejects_role_change_by_unprivileged_actor)
    )'
    run_e2e --run-ignored ignored-only --no-fail-fast \
      -E "$(binaries "${relay[@]}") | ($subset)" ;;
  *) echo "usage: $0 build|git|attachments|quota|replay|workflow|scheduler|relay" >&2; exit 2 ;;
esac
