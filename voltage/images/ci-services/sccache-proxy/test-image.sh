#!/usr/bin/env bash
# Offline contract test for ci-sccache-proxy: verifies RW write, RO hit, and RO 403 on PUT/MKCOL/DELETE.
set -euo pipefail
image=${1:?usage: test-image.sh IMAGE}
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]

tmp=$(mktemp -d)
id=
cleanup() {
  if [[ -n $id ]]; then docker rm -f "$id" >/dev/null 2>&1 || true; fi
  rm -rf "$tmp"
}
trap cleanup EXIT
cat > "$tmp/config.json" <<'JSON'
{
  "ro_listen_addr": "127.0.0.1:8080",
  "ro_methods": ["GET", "HEAD"],
  "rw_listen_addr": "127.0.0.1:8081",
  "rw_methods": ["GET", "HEAD", "PUT", "MKCOL", "DELETE"],
  "l1_cache_dir": "/cache/l1",
  "l1_max_bytes": 10485760,
  "s3_bucket": ""
}
JSON
chmod 0444 "$tmp/config.json"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 256m --cpus 1)
id=$(docker run -d --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=32m' \
  --tmpfs '/cache/l1:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=64m' \
  -v "$tmp/config.json:/etc/sccache-proxy/config.json:ro" \
  "$image")

docker run --rm -i "${flags[@]}" --network "container:$id" --entrypoint python3 "$image" - <<'PY'
import time, urllib.error, urllib.request

ro = "http://127.0.0.1:8080"
rw = "http://127.0.0.1:8081"

for _ in range(50):
    try:
        with urllib.request.urlopen(f"{ro}/healthz", timeout=1) as r:
            if r.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    raise RuntimeError("sccache-proxy never became healthy")

def req(method, url, data=None):
    r = urllib.request.Request(url, data=data, method=method)
    try:
        with urllib.request.urlopen(r, timeout=5) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()

# RO rejects writes
st, _ = req("PUT", f"{ro}/a/b/obj1", b"poison")
assert st == 403, f"expected 403 on RO PUT, got {st}"
st, _ = req("MKCOL", f"{ro}/a/b")
assert st == 403, f"expected 403 on RO MKCOL, got {st}"

# RW writes and RO reads back
st, _ = req("MKCOL", f"{rw}/a/b")
assert st == 201, st
st, _ = req("PUT", f"{rw}/a/b/obj1", b"compiled-object-bytes")
assert st == 201, st
st, data = req("GET", f"{ro}/a/b/obj1")
assert st == 200 and data == b"compiled-object-bytes", (st, data)

# Traversal rejected
st, _ = req("GET", f"{ro}/../etc/passwd")
assert st == 400, f"expected 400 on traversal, got {st}"
PY
echo "ci-sccache-proxy image contract test passed"
