#!/usr/bin/env bash
# Offline contract test for ci-controller: boots order-up-server on loopback, probes /api/v1/health,
# and verifies the host-scoped mirror credential helper never leaks tokens to github.com.
set -euo pipefail
image=${1:?usage: test-image.sh IMAGE}
probe=node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]

tmp=$(mktemp -d)
id=
cleanup() {
  if [[ -n $id ]]; then docker rm -f "$id" >/dev/null 2>&1 || true; fi
  rm -rf "$tmp"
}
trap cleanup EXIT

cat > "$tmp/projects.toml" <<'TOML'
version = 2
[targets.demo]
name = "Demo"
project = "DEMO"
repository = "example/demo"
branch = "main"
deployment = "Manual."
TOML
cat > "$tmp/config.json" <<'JSON'
{
  "state": "/tmp/state",
  "runtime": "remote",
  "owner": "fixture",
  "projects_file": "/etc/order-up/projects.toml",
  "github_write_enabled": false,
  "remote_ci_require_checks": false
}
JSON
printf 'fixture-mirror-push-secret\n' > "$tmp/mirror-token"
chmod 0444 "$tmp/projects.toml" "$tmp/config.json" "$tmp/mirror-token"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 512m --cpus 1)

# 1. Verify host-scoped credential helper replies ONLY for MIRROR_PUSH_HOST and never for github.com.
docker run --rm --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,exec,nosuid,nodev,uid=10001,gid=10001,mode=0700,size=32m' \
  -v "$tmp/mirror-token:/var/run/mirror-token:ro" \
  -e MIRROR_PUSH_TOKEN_FILE=/var/run/mirror-token \
  -e MIRROR_PUSH_HOST=git-mirror.order-up-ci.svc \
  --entrypoint /bin/sh "$image" -eu <<'SH'
# Trigger helper generation without starting server via --help
/usr/local/bin/ci-controller-entrypoint --help >/dev/null
match=$(printf 'protocol=https\nhost=git-mirror.order-up-ci.svc:8443\n\n' | /tmp/git-mirror-credential-helper.sh get)
echo "$match" | grep -q '^password=fixture-mirror-push-secret$'
other=$(printf 'protocol=https\nhost=github.com\n\n' | /tmp/git-mirror-credential-helper.sh get)
test -z "$other"
SH

# 2. Boot order-up-server on loopback and verify /api/v1/health responds 200.
id=$(docker run -d --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,exec,nosuid,nodev,uid=10001,gid=10001,mode=0700,size=128m' \
  -v "$tmp/config.json:/etc/order-up/config.json:ro" \
  -v "$tmp/projects.toml:/etc/order-up/projects.toml:ro" \
  -v "$tmp/mirror-token:/var/run/mirror-token:ro" \
  -e ORDER_UP_LISTEN=127.0.0.1:8741 \
  -e ORDER_UP_METRICS_LISTEN=127.0.0.1:9090 \
  -e MIRROR_PUSH_TOKEN_FILE=/var/run/mirror-token \
  "$image" --config /etc/order-up/config.json)

docker run --rm -i "${flags[@]}" --user 10001:10001 --network "container:$id" \
  "$probe" node --input-type=module - <<'JS'
const deadline = Date.now() + 15000;
while (Date.now() < deadline) {
  try {
    const res = await fetch("http://127.0.0.1:8741/api/v1/health", { signal: AbortSignal.timeout(2000) });
    if (res.status === 200) process.exit(0);
  } catch {}
  await new Promise((r) => setTimeout(r, 200));
}
throw new Error("ci-controller /api/v1/health never returned 200");
JS

docker stop --time 10 "$id" >/dev/null
echo "ci-controller image contract test passed"
