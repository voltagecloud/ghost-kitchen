#!/usr/bin/env bash
# Offline contract test for ci-artifact-proxy: validates HMAC PUT/GET, digest check, and 403 rejections.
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
printf 'fixture-hmac-secret-key\n' > "$tmp/key"
chmod 0444 "$tmp/key"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 256m --cpus 1)
id=$(docker run -d --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=32m' \
  --tmpfs '/cache/artifacts:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=64m' \
  -v "$tmp/key:/var/run/artifact-hmac/key:ro" \
  -e ARTIFACT_PROXY_LISTEN=127.0.0.1:8080 \
  -e ARTIFACT_HMAC_KEY_FILE=/var/run/artifact-hmac/key \
  -e ARTIFACT_L1_DIR=/cache/artifacts \
  -e ARTIFACT_S3_BUCKET= \
  "$image")

docker run --rm -i "${flags[@]}" --network "container:$id" --entrypoint python3 "$image" - <<'PY'
import hashlib, hmac, time, urllib.error, urllib.request

secret = b"fixture-hmac-secret-key"
base = "http://127.0.0.1:8080"

for _ in range(50):
    try:
        with urllib.request.urlopen(f"{base}/healthz", timeout=1) as r:
            if r.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    raise RuntimeError("artifact-proxy never became healthy")

def req(method, url, data=None):
    r = urllib.request.Request(url, data=data, method=method)
    try:
        with urllib.request.urlopen(r, timeout=5) as resp:
            return resp.status, resp.read(), dict(resp.headers)
    except urllib.error.HTTPError as e:
        return e.code, e.read(), dict(e.headers)

key = "run1/build/archive.tar.zst"
body = b"nextest-archive-bytes-v1"
sha = hashlib.sha256(body).hexdigest()
exp = int(time.time()) + 300

# Unsigned PUT rejected
st, _, _ = req("PUT", f"{base}/v1/artifacts/{key}?op=put&exp={exp}&sig={'0'*64}", body)
assert st == 403, f"expected 403 on bad sig, got {st}"

# Signed PUT succeeds
put_sig = hmac.new(secret, f"PUT\n{key}\n{exp}".encode(), hashlib.sha256).hexdigest()
st, out, hdrs = req("PUT", f"{base}/v1/artifacts/{key}?op=put&exp={exp}&sig={put_sig}", body)
assert st == 200 and out.strip().decode() == sha, (st, out)

# Signed GET succeeds and returns exact payload
get_sig = hmac.new(secret, f"GET\n{key}\n{sha}\n{exp}".encode(), hashlib.sha256).hexdigest()
st, out, _ = req("GET", f"{base}/v1/artifacts/{key}?op=get&sha256={sha}&exp={exp}&sig={get_sig}")
assert st == 200 and out == body, (st, out)

# Tampered sha256 rejected
bad_sha = "1" * 64
bad_sig = hmac.new(secret, f"GET\n{key}\n{bad_sha}\n{exp}".encode(), hashlib.sha256).hexdigest()
st, _, _ = req("GET", f"{base}/v1/artifacts/{key}?op=get&sha256={bad_sha}&exp={exp}&sig={bad_sig}")
assert st == 404, f"expected 404 on digest mismatch, got {st}"
PY
echo "ci-artifact-proxy image contract test passed"
