#!/usr/bin/env bash
# Offline contract test for ci-dep-proxy: pull-through cache hit, allowlist enforcement, and traversal rejection.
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
cat > "$tmp/upstreams.json" <<'JSON'
{
  "listen_addr": "127.0.0.1:8080",
  "cache_dir": "/cache/deps",
  "s3_bucket": "",
  "cargo_download_url": "http://127.0.0.1:8080/crates_dl/crates/{crate}/{crate}-{version}.crate",
  "registries": {
    "crates_index": "http://127.0.0.1:18080",
    "crates_dl": "http://127.0.0.1:18080"
  }
}
JSON
chmod 0444 "$tmp/upstreams.json"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 256m --cpus 1)
id=$(docker run -d --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=32m' \
  --tmpfs '/cache/deps:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=64m' \
  -v "$tmp/upstreams.json:/etc/dep-proxy/upstreams.json:ro" \
  "$image")

docker run --rm -i "${flags[@]}" --network "container:$id" --entrypoint python3 "$image" - <<'PY'
import json, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

hits = [0]
class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.path == "/ssrf-redirect":
            self.send_response(302)
            self.send_header("Location", "http://169.254.169.254/latest/meta-data/")
            self.end_headers()
            return
        hits[0] += 1
        body = b"crate-tarball-bytes"
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

up = HTTPServer(("127.0.0.1", 18080), Upstream)
t = threading.Thread(target=up.serve_forever, daemon=True)
t.start()

base = "http://127.0.0.1:8080"
for _ in range(50):
    try:
        with urllib.request.urlopen(f"{base}/healthz", timeout=1) as r:
            if r.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    raise RuntimeError("dep-proxy never became healthy")

def get(path):
    try:
        with urllib.request.urlopen(f"{base}{path}", timeout=5) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()

# Unknown registry rejected
st, _ = get("/evil/pkg.tgz")
assert st == 404, st
# Traversal rejected
st, _ = get("/crates_dl/../secret")
assert st == 400, st
# SSRF redirect to IMDS blocked with 403
st, _ = get("/crates_dl/ssrf-redirect")
assert st == 403, f"expected 403 on IMDS redirect, got {st}"
# A cold Cargo client follows only the internal download template.
index = f"{base}/crates_index/config.json"
with urllib.request.urlopen(urllib.request.Request(index, method="HEAD"), timeout=5) as r:
    assert r.headers.get_content_type() == "application/json" and r.read() == b""
with urllib.request.urlopen(index, timeout=5) as r:
    dl = json.load(r)["dl"].format(crate="demo", version="0.1.0")
assert dl == f"{base}/crates_dl/crates/demo/demo-0.1.0.crate" and hits[0] == 0
st, body = get(dl.removeprefix(base))
assert st == 200 and body == b"crate-tarball-bytes" and hits[0] == 1
st, body = get("/crates_dl/simple/requests/")
assert st == 200 and body == b"crate-tarball-bytes" and hits[0] == 2
# Shut down upstream; second fetch served from L1 cache
up.shutdown()
st, body = get("/crates_dl/crates/demo/demo-0.1.0.crate")
assert st == 200 and body == b"crate-tarball-bytes" and hits[0] == 2
PY
echo "ci-dep-proxy image contract test passed"
