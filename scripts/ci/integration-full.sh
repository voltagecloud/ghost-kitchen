#!/usr/bin/env bash
# Self-contained Stage B integration and relay e2e runner against localhost
# Kubernetes native sidecars (Postgres 17, Redis 7, MinIO/Silo). Uses zero
# Docker commands and supports --archive mode for zero-compile execution.
set -euo pipefail
cd "$(dirname "$0")/../.."

archive_mode=false
archive_file="${ORDER_UP_ARTIFACT_IN:-target/ci/nextest-ci.tar.zst}"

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
    *)
      echo "usage: $0 [--archive] [--archive-file <path>]" >&2
      exit 2
      ;;
  esac
done

# Honor Order Up blast-radius scoping on PRs; exit 0 cleanly when no
# integration-relevant crate is affected.
case "${ORDER_UP_TIER:-full}" in
  scoped|quick|pr)
    [[ ${ORDER_UP_PACKAGES:-} != *$'\n'* ]] || exit 2
    read -ra requested <<< "${ORDER_UP_PACKAGES:-}"
    if ((${#requested[@]})); then
      affected=false
      for package in "${requested[@]}"; do
        case "$package" in
          buzz-relay|buzz-test-client|buzz-cli|git-credential-nostr)
            affected=true
            break
            ;;
        esac
      done
      if ! "$affected"; then
        echo "skipping integration tests: no affected integration packages in ORDER_UP_PACKAGES"
        exit 0
      fi
    fi
    ;;
esac

if "$archive_mode" && [[ -f "$archive_file" ]]; then
  source scripts/ci/local-services.sh
  provision_local_services integration-full --archive-file "$archive_file"
fi

export PGHOST="${PGHOST:-localhost}"
export PGPORT="${PGPORT:-5432}"
export PGUSER="${PGUSER:-buzz}"
export PGPASSWORD="${PGPASSWORD:-buzz_dev}"
export PGDATABASE="${PGDATABASE:-buzz}"
export PGSCHEMA_PLAN_HOST="${PGSCHEMA_PLAN_HOST:-$PGHOST}"
export PGSCHEMA_PLAN_PORT="${PGSCHEMA_PLAN_PORT:-$PGPORT}"
export PGSCHEMA_PLAN_DB="${PGSCHEMA_PLAN_DB:-$PGDATABASE}"
export PGSCHEMA_PLAN_USER="${PGSCHEMA_PLAN_USER:-$PGUSER}"
export PGSCHEMA_PLAN_PASSWORD="${PGSCHEMA_PLAN_PASSWORD:-$PGPASSWORD}"
export REDIS_HOST="${REDIS_HOST:-127.0.0.1}"
export REDIS_PORT="${REDIS_PORT:-6379}"
export REDIS_URL="${REDIS_URL:-redis://${REDIS_HOST}:${REDIS_PORT}}"
export MINIO_ENDPOINT="${MINIO_ENDPOINT:-http://localhost:9000}"
export BUZZ_EXTERNAL_SERVICES=1

if [[ -n "${PGSCHEMA_BIN:-}" ]]; then
  pgschema="$PGSCHEMA_BIN"
elif command -v pgschema >/dev/null 2>&1; then
  pgschema="$(command -v pgschema)"
else
  pgschema="./bin/pgschema"
fi

extract_dir=""
relay_run_dir="$(mktemp -d "${TMPDIR:-/tmp}/buzz-ci-relay.XXXXXX")"
export BUZZ_RELAY_RUN_DIR="$relay_run_dir"
relay_pid_file="$relay_run_dir/buzz-relay.pid"

stop_relay() {
  if [[ -f "$relay_pid_file" ]]; then
    local pid
    pid="$(cat "$relay_pid_file" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      for _ in $(seq 1 30); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 1
      done
      if kill -0 "$pid" 2>/dev/null; then
        kill -9 "$pid" 2>/dev/null || true
      fi
    fi
    rm -f "$relay_pid_file"
  fi
}

cleanup() {
  local rc=$?
  stop_relay
  if [[ "$rc" -ne 0 ]]; then
    for log_file in "$relay_run_dir/buzz-relay-scheduler.log" "$relay_run_dir/buzz-relay.log"; do
      if [[ -s "$log_file" ]]; then
        echo "=== $log_file ===" >&2
        tail -n 200 "$log_file" >&2 || true
      fi
    done
  fi
  if [[ -n "$extract_dir" && -d "$extract_dir" ]]; then
    rm -rf "$extract_dir"
  fi
  rm -rf "$relay_run_dir"
  return "$rc"
}
trap cleanup EXIT

if "$archive_mode"; then
  if [[ ! -f "$archive_file" ]]; then
    echo "nextest archive not found: $archive_file" >&2
    exit 1
  fi
  extract_dir="$(mktemp -d "${TMPDIR:-/tmp}/buzz-ci-archive.XXXXXX")"
  tar --zstd -xf "$archive_file" -C "$extract_dir"
  export BUZZ_NEXTEST_EXTRACTED_DIR="$extract_dir"
  bin_dir="$extract_dir/target/ci"
else
  bin_dir="$(pwd)/target/ci"
fi
export BUZZ_BINARY_DIR="$bin_dir"

for bin in buzz-relay buzz git-credential-nostr; do
  if [[ ! -x "${bin_dir}/${bin}" ]]; then
    echo "required binary missing or not executable: ${bin_dir}/${bin}" >&2
    exit 1
  fi
done

# Wait for localhost sidecars to accept connections.
for attempt in $(seq 1 60); do
  if pg_isready -h "$PGHOST" -p "$PGPORT" -U "$PGUSER" >/dev/null 2>&1; then
    break
  fi
  if [[ "$attempt" -eq 60 ]]; then
    echo "Postgres sidecar did not become ready at ${PGHOST}:${PGPORT}" >&2
    exit 1
  fi
  sleep 1
done
for attempt in $(seq 1 60); do
  if redis-cli -h "$REDIS_HOST" -p "$REDIS_PORT" ping >/dev/null 2>&1; then
    break
  fi
  if [[ "$attempt" -eq 60 ]]; then
    echo "Redis sidecar did not become ready at ${REDIS_HOST}:${REDIS_PORT}" >&2
    exit 1
  fi
  sleep 1
done
for attempt in $(seq 1 60); do
  if curl -fsS "${MINIO_ENDPOINT}/minio/health/live" >/dev/null 2>&1; then
    break
  fi
  if [[ "$attempt" -eq 60 ]]; then
    echo "MinIO sidecar did not become ready at ${MINIO_ENDPOINT}" >&2
    exit 1
  fi
  sleep 1
done

# 1. Apply schema and seed deployment community.
"$pgschema" apply --file schema/schema.sql --auto-approve
psql -v ON_ERROR_STOP=1 < scripts/reconcile-schema-after-pgschema.sql
psql -qtA -c "
INSERT INTO communities (id, host)
VALUES ('00000000-0000-4000-8000-00000000c0de', 'localhost:3000')
ON CONFLICT (lower(host)) DO NOTHING;"

# 2. Backend integration regressions against localhost sidecars.
db_url="postgres://${PGUSER}:${PGPASSWORD}@${PGHOST}:${PGPORT}/${PGDATABASE}"

BUZZ_TEST_SCHEMA_MODE=desired \
  BUZZ_TEST_DATABASE_URL="$db_url" \
  BUZZ_TEST_REDIS_URL="$REDIS_URL" \
  BUZZ_TEST_S3_ENDPOINT="$MINIO_ENDPOINT" \
  BUZZ_TEST_S3_BUCKET=buzz-media \
  bash scripts/ci/integration.sh git

DATABASE_URL="$db_url" \
  BUZZ_S3_ENDPOINT="$MINIO_ENDPOINT" \
  BUZZ_S3_BUCKET=buzz-media \
  bash scripts/ci/integration.sh attachments

BUZZ_TEST_REDIS_URL="$REDIS_URL" \
  bash scripts/ci/integration.sh quota

BUZZ_TEST_REDIS_URL="$REDIS_URL" \
  bash scripts/ci/integration.sh replay

bash scripts/ci/integration.sh workflow

# 3. Start relay with a 1-second reminder scheduler and run scheduler e2e.
env \
  DATABASE_URL="$db_url" \
  REDIS_URL="$REDIS_URL" \
  RELAY_URL=ws://localhost:3000 \
  BUZZ_BIND_ADDR=0.0.0.0:3000 \
  BUZZ_RELAY_PRIVATE_KEY="$(openssl rand -hex 32)" \
  BUZZ_REQUIRE_AUTH_TOKEN=false \
  BUZZ_RECONCILE_CHANNELS=true \
  BUZZ_GIT_PROBE_WRITERS=8 \
  SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS=1 \
  "${bin_dir}/buzz-relay" > "$relay_run_dir/buzz-relay-scheduler.log" 2>&1 &
echo $! > "$relay_pid_file"

ready=false
for _ in $(seq 1 60); do
  if ! kill -0 "$(cat "$relay_pid_file")" 2>/dev/null; then
    cat "$relay_run_dir/buzz-relay-scheduler.log" >&2
    exit 1
  fi
  if [[ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3000/_readiness || true)" == "200" ]]; then
    ready=true
    break
  fi
  sleep 1
done
if ! "$ready"; then
  cat "$relay_run_dir/buzz-relay-scheduler.log" >&2
  exit 1
fi

RELAY_URL=ws://localhost:3000 \
  BUZZ_TEST_SEARCH_INDEXES_DELETIONS=1 \
  bash scripts/ci/integration.sh scheduler

# 4. Stop relay and reset Postgres + Redis state (no docker exec).
stop_relay
if [[ ! "$PGDATABASE" =~ ^[A-Za-z0-9_]+$ ]]; then
  echo "invalid PGDATABASE identifier: $PGDATABASE" >&2
  exit 1
fi
psql --dbname postgres -v ON_ERROR_STOP=1 \
  -c "DROP DATABASE \"${PGDATABASE}\" WITH (FORCE)" \
  -c "CREATE DATABASE \"${PGDATABASE}\""
redis-cli -h "$REDIS_HOST" -p "$REDIS_PORT" FLUSHALL

# 5. Start relay via start-relay-for-tests.sh --no-build and run relay e2e.
BUZZ_EXTERNAL_SERVICES=1 BUZZ_BINARY_DIR="$bin_dir" \
  ./scripts/start-relay-for-tests.sh --no-build

RELAY_URL=ws://localhost:3000 \
  RELAY_HTTP_URL=http://localhost:3000 \
  GIT_CREDENTIAL_NOSTR_BIN="${bin_dir}/git-credential-nostr" \
  BUZZ_CLI_BIN="${bin_dir}/buzz" \
  bash scripts/ci/integration.sh relay
