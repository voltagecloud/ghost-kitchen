#!/usr/bin/env bash
# =============================================================================
# start-relay-for-tests.sh — Start the Buzz relay and its backing services
# =============================================================================
# Shared script for CI jobs that need a running relay. Starts docker compose
# services, waits for health, applies the schema, builds the relay, starts it,
# and polls readiness.
#
# Usage:
#   ./scripts/start-relay-for-tests.sh [--profile <cargo-profile>] [--no-build]
#
# Options:
#   --profile <profile>   Cargo build profile (default: ci)
#   --no-build            Use existing target/<profile>/ binaries (CI artifact reuse)
#
# Exports:
#   RELAY_URL=ws://localhost:3000
# =============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# ── Defaults ──────────────────────────────────────────────────────────────────

relay_run_dir="${BUZZ_RELAY_RUN_DIR:-/tmp}"
CARGO_PROFILE="${CARGO_PROFILE:-ci}"
SKIP_BUILD=false
EXTERNAL_SERVICES="${BUZZ_EXTERNAL_SERVICES:-0}"

# ── Parse args ────────────────────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      CARGO_PROFILE="$2"
      shift 2
      ;;
    --no-build)
      SKIP_BUILD=true
      shift
      ;;
    --external-services)
      EXTERNAL_SERVICES=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

# ── Colors ────────────────────────────────────────────────────────────────────

BLUE='\033[0;34m'
GREEN='\033[0;32m'
RED='\033[0;31m'
NC='\033[0m'

log()   { echo -e "${BLUE}[relay-test]${NC} $*"; }
ok()    { echo -e "${GREEN}[relay-test]${NC} $*"; }
err()   { echo -e "${RED}[relay-test]${NC} $*" >&2; }

# ── Start or verify backing services ─────────────────────────────────────────

cd "${REPO_ROOT}"

export PGHOST="${PGHOST:-localhost}"
export PGPORT="${PGPORT:-5432}"
export PGUSER="${PGUSER:-buzz}"
export PGPASSWORD="${PGPASSWORD:-buzz_dev}"
export PGDATABASE="${PGDATABASE:-buzz}"
REDIS_HOST="${REDIS_HOST:-127.0.0.1}"
REDIS_PORT="${REDIS_PORT:-6379}"
MINIO_ENDPOINT="${MINIO_ENDPOINT:-http://localhost:9000}"

if [[ "${EXTERNAL_SERVICES}" == "1" ]]; then
  log "Using pre-started external services (Postgres=${PGHOST}:${PGPORT}, Redis=${REDIS_HOST}:${REDIS_PORT}, MinIO=${MINIO_ENDPOINT})..."
  for attempt in $(seq 1 60); do
    if pg_isready -h "${PGHOST}" -p "${PGPORT}" -U "${PGUSER}" >/dev/null 2>&1; then
      ok "Postgres is ready"
      break
    fi
    if [[ "$attempt" -eq 60 ]]; then
      err "Postgres did not become ready within 120s"
      exit 1
    fi
    sleep 2
  done
  for attempt in $(seq 1 60); do
    if redis-cli -h "${REDIS_HOST}" -p "${REDIS_PORT}" ping >/dev/null 2>&1; then
      ok "Redis is ready"
      break
    fi
    if [[ "$attempt" -eq 60 ]]; then
      err "Redis did not become ready within 120s"
      exit 1
    fi
    sleep 2
  done
  for attempt in $(seq 1 60); do
    if curl -fsS "${MINIO_ENDPOINT}/minio/health/live" >/dev/null 2>&1; then
      ok "MinIO is ready"
      break
    fi
    if [[ "$attempt" -eq 60 ]]; then
      err "MinIO did not become ready within 120s"
      exit 1
    fi
    sleep 2
  done
else
  log "Starting docker compose services..."
  docker compose up -d postgres redis minio minio-init

  wait_healthy() {
    local service="$1"
    local container="$2"
    log "Waiting for ${service}..."
    for attempt in $(seq 1 60); do
      status=$(docker inspect --format='{{.State.Health.Status}}' "${container}" 2>/dev/null || echo "not_found")
      if [ "${status}" = "healthy" ]; then
        ok "${service} is healthy"
        return 0
      fi
      sleep 2
    done
    err "${service} did not become healthy within 120s"
    docker logs "${container}" || true
    return 1
  }

  wait_healthy "Postgres" "buzz-postgres"
  wait_healthy "Redis" "buzz-redis"
  wait_healthy "MinIO" "buzz-minio"
fi

# ── Apply database schema ────────────────────────────────────────────────────

log "Applying database schema..."

# Use the already-running postgres for desired-state planning instead of
# downloading an embedded Postgres from Maven Central (transient-fetch flake source).
export PGSCHEMA_PLAN_HOST="${PGSCHEMA_PLAN_HOST:-$PGHOST}"
export PGSCHEMA_PLAN_PORT="${PGSCHEMA_PLAN_PORT:-$PGPORT}"
export PGSCHEMA_PLAN_DB="${PGSCHEMA_PLAN_DB:-$PGDATABASE}"
export PGSCHEMA_PLAN_USER="${PGSCHEMA_PLAN_USER:-$PGUSER}"
export PGSCHEMA_PLAN_PASSWORD="${PGSCHEMA_PLAN_PASSWORD:-$PGPASSWORD}"

run_psql_script() {
  if [[ "${EXTERNAL_SERVICES}" == "1" ]] || command -v psql >/dev/null 2>&1; then
    psql -h "${PGHOST}" -p "${PGPORT}" -U "${PGUSER}" -d "${PGDATABASE}" -v ON_ERROR_STOP=1 < "$1"
  else
    docker exec -i -e PGPASSWORD="${PGPASSWORD}" buzz-postgres \
      psql -U "${PGUSER}" -d "${PGDATABASE}" -v ON_ERROR_STOP=1 < "$1"
  fi
}

# This database persists across runs. One reconciled before the events_pkey
# repair existed would fail apply, so repair it first (see the script).
run_psql_script scripts/repair-events-pkey.sql
if [[ -n "${PGSCHEMA_BIN:-}" ]]; then
  "${PGSCHEMA_BIN}" apply --file schema/schema.sql --auto-approve
elif command -v pgschema >/dev/null 2>&1; then
  pgschema apply --file schema/schema.sql --auto-approve
else
  ./bin/pgschema apply --file schema/schema.sql --auto-approve
fi
run_psql_script scripts/reconcile-schema-after-pgschema.sql
ok "Schema applied"

# ── Seed the deployment community ────────────────────────────────────────────
# Multi-tenant: the relay resolves every connection's tenant from the durable
# communities host map (WHERE host = normalize_host($1)). normalize_host keeps
# non-default ports, so the host must be 'localhost:3000' verbatim to match
# RELAY_URL=ws://localhost:3000. The relay never auto-seeds a community
# (ensure_configured_community has no callers) and fails closed on an unmapped
# host, so without this row every e2e connection would 404 at host-binding.
# The unique index is on lower(host), so ON CONFLICT must target that expression.
# psql is not on PATH in the hermit env; postgres runs as the buzz-postgres
# docker container, so exec into it (same fallback as setup-desktop-test-data.sh).
log "Seeding deployment community (host=localhost:3000)..."
if command -v psql >/dev/null 2>&1; then
  seed_psql() { PGPASSWORD="${PGPASSWORD}" psql -h "${PGHOST}" -p "${PGPORT}" -U "${PGUSER}" -d "${PGDATABASE}" -qtA "$@"; }
else
  seed_psql() { docker exec -e PGPASSWORD="${PGPASSWORD}" buzz-postgres psql -U "${PGUSER}" -d "${PGDATABASE}" -qtA "$@"; }
fi
seed_psql -c "
INSERT INTO communities (id, host)
VALUES ('00000000-0000-4000-8000-00000000c0de', 'localhost:3000')
ON CONFLICT (lower(host)) DO NOTHING
;
"
ok "Community seeded"

# ── Build relay ──────────────────────────────────────────────────────────────

BINARY_DIR="${BUZZ_BINARY_DIR:-./target/${CARGO_PROFILE}}"

if [[ "${SKIP_BUILD}" == "true" ]]; then
  for bin in buzz-relay git-credential-nostr; do
    if [[ ! -x "${BINARY_DIR}/${bin}" ]]; then
      err "--no-build: ${BINARY_DIR}/${bin} missing or not executable"
      exit 1
    fi
  done
  log "Skipping relay build (--no-build); using existing ${BINARY_DIR}/ binaries"
else
  log "Building relay (profile: ${CARGO_PROFILE})..."
  cargo build --profile "${CARGO_PROFILE}" -p buzz-relay -p git-credential-nostr
  ok "Relay built"
fi

# ── Start relay ──────────────────────────────────────────────────────────────

log "Starting relay..."

TEST_RELAY_PRIVATE_KEY="${BUZZ_RELAY_PRIVATE_KEY:-$(openssl rand -hex 32)}"

# Optional NIP-43 membership gating: exported by callers that need a
# membership-gated relay (e.g. the mesh lifecycle smoke). All three must be
# set together — the relay fails fast otherwise.
MEMBERSHIP_ENV=()
if [[ "${BUZZ_REQUIRE_RELAY_MEMBERSHIP:-}" == "true" ]]; then
  MEMBERSHIP_ENV+=(
    BUZZ_REQUIRE_RELAY_MEMBERSHIP=true
    RELAY_OWNER_PUBKEY="${RELAY_OWNER_PUBKEY:?RELAY_OWNER_PUBKEY required with BUZZ_REQUIRE_RELAY_MEMBERSHIP=true}"
  )
  : "${BUZZ_RELAY_PRIVATE_KEY:?BUZZ_RELAY_PRIVATE_KEY required with BUZZ_REQUIRE_RELAY_MEMBERSHIP=true}"
  log "Membership gating enabled (NIP-43)"
fi

nohup env \
  DATABASE_URL="postgres://${PGUSER}:${PGPASSWORD}@${PGHOST}:${PGPORT}/${PGDATABASE}" \
  REDIS_URL="${REDIS_URL:-redis://${REDIS_HOST}:${REDIS_PORT}}" \
  RELAY_URL=ws://localhost:3000 \
  BUZZ_BIND_ADDR=0.0.0.0:3000 \
  BUZZ_RELAY_PRIVATE_KEY="${TEST_RELAY_PRIVATE_KEY}" \
  BUZZ_REQUIRE_AUTH_TOKEN=false \
  BUZZ_RECONCILE_CHANNELS=true \
  BUZZ_GIT_PROBE_WRITERS=8 \
  ${MEMBERSHIP_ENV[@]+"${MEMBERSHIP_ENV[@]}"} \
  "${BINARY_DIR}/buzz-relay" > "$relay_run_dir/buzz-relay.log" 2>&1 &
echo $! > "$relay_run_dir/buzz-relay.pid"

# ── Poll readiness ───────────────────────────────────────────────────────────

log "Waiting for relay readiness..."
for attempt in $(seq 1 60); do
  if ! kill -0 "$(cat "$relay_run_dir/buzz-relay.pid")" 2>/dev/null; then
    err "Relay process died"
    cat "$relay_run_dir/buzz-relay.log"
    exit 1
  fi
  status_code=$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:3000/_readiness || true)
  if [ "${status_code}" = "200" ]; then
    ok "Relay is ready at ws://localhost:3000"
    export RELAY_URL=ws://localhost:3000
    exit 0
  fi
  sleep 1
done

err "Relay did not become ready within 60s"
cat "$relay_run_dir/buzz-relay.log"
exit 1
