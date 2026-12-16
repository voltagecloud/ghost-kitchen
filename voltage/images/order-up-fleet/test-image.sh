#!/usr/bin/env bash
# Only synthetic credentials. The probe shares Fleet's loopback-only network.
set -euo pipefail
image=${1:?usage: test-image.sh IMAGE}
probe=node:22-trixie-slim@sha256:154ba2f4d6fec323d28e4f4bb86bba4677f1223391a1979cf521304e03a98dfa
tmp=$(mktemp -d)
id=
cleanup() {
    if [[ -n $id ]]; then docker rm -f "$id" >/dev/null 2>&1 || true; fi
    rm -f "$tmp/auth.toml"
    rmdir "$tmp"
}
trap cleanup EXIT

cat > "$tmp/auth.toml" <<'TOML'
[[sources]]
prefix = "east"
dev_id = "alice"
kitchen_id = "d84ad0e6-386d-4a48-8f03-b29e4f3f6c12"
target_repositories = { demo = "example/demo" }

[[sources]]
prefix = "west"
dev_id = "bob"
kitchen_id = "36b4044a-d5bb-4eac-81da-b9b128a27087"
target_repositories = { demo = "example/demo" }

[[tokens]]
subject = "viewer"
token = "fixture-viewer"
allowed_developers = ["alice"]
allowed_repos = ["example/demo"]

[[tokens]]
subject = "monitor"
token = "fixture-monitor"
metrics = true
TOML
chmod 0444 "$tmp/auth.toml"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 512m --cpus 1)
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]
id=$(docker run -d --network none "${flags[@]}" \
    --tmpfs /tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=64m \
    -v "$tmp/auth.toml:/auth.toml:ro" \
    -e TOKIO_WORKER_THREADS=2 -e AWS_ACCESS_KEY_ID=fixture-reader -e AWS_SECRET_ACCESS_KEY=fixture-secret \
    "$image" --auth-config /auth.toml --work-dir /tmp/work --poll-secs 1 \
    --s3-endpoint http://127.0.0.1:9333 --s3-bucket fixture --s3-prefix replicas --s3-path-style)

docker run --rm -i "${flags[@]}" --user 10001:10001 --network "container:$id" \
    "$probe" node --input-type=module - <<'JS'
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";

const timeout = setTimeout(() => { throw Error("Fleet never listed configured prefixes"); }, 15000);
const seen = new Set();
const s3 = createServer((req, res) => {
  const url = new URL(req.url, "http://127.0.0.1:9333");
  assert.equal(req.method, "GET");
  assert.equal(url.pathname, "/fixture/");
  assert.match(req.headers.authorization, /^AWS4-HMAC-SHA256 Credential=fixture-reader\//);
  assert.equal(url.searchParams.get("list-type"), "2");
  const prefix = url.searchParams.get("prefix");
  assert.ok(["replicas/", "replicas/east/", "replicas/west/"].includes(prefix));
  const entries = prefix === "replicas/" ? ["east", "west", "unknown"].map(name =>
    "<CommonPrefixes><Prefix>replicas/" + name + "/</Prefix></CommonPrefixes>").join("") : "";
  res.end("<ListBucketResult><IsTruncated>false</IsTruncated>" + entries + "</ListBucketResult>");
  seen.add(prefix);
  if (seen.size === 3) s3.emit("listed");
});
const listed = once(s3, "listed");
s3.listen(9333, "127.0.0.1");
await listed;
clearTimeout(timeout);

async function get(path, token, status) {
  const headers = token ? { Authorization: "Bearer " + token } : {};
  const response = await fetch("http://127.0.0.1:8742" + path, { headers, signal: AbortSignal.timeout(5000) });
  assert.equal(response.status, status, path);
  return response.text();
}
await get("/ready", null, 200);
const path = "/api/v1/fleet/timeline?from_ms=0&to_ms=10000";
await get(path, null, 401);
await get(path + "&repo=example%2Fprivate", "fixture-viewer", 403);
const report = JSON.parse(await get(path, "fixture-viewer", 200));
assert.deepEqual(report.sources, [{ name: "alice", status: "missing" }]);
assert.deepEqual(report.spans, []);
await get("/metrics", "fixture-viewer", 403);
assert.match(await get("/metrics", "fixture-monitor", 200), /order_up_fleet_ltx_applied_total 0/);
s3.close();
JS
docker stop --time 10 "$id" >/dev/null
[[ $(docker inspect --format '{{.State.ExitCode}}' "$id") == 0 ]]
echo "Fleet image passed scoped S3 discovery, viewer and metrics checks"
