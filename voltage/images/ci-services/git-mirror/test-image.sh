#!/usr/bin/env bash
# Offline contract test for ci-git-mirror: TLS RO fetch, authenticated verify-ref push, and hook/RO rejections.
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

openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -keyout "$tmp/tls.key" -out "$tmp/tls.crt" 2>/dev/null
printf 'fixture-push-token-123\n' > "$tmp/token"
cat > "$tmp/mirror.json" <<'JSON'
{
  "ro_listen_addr": "127.0.0.1:8444",
  "push_listen_addr": "127.0.0.1:8443",
  "allowed_push_prefix": "refs/order-up/verify/",
  "sync_interval_secs": 60,
  "repositories": [
    {"slug": "demo", "repository": "example/demo", "branch": "main"},
    {"repository": "example/advisories", "read_only_ref": "refs/heads/main"}
  ]
}
JSON
chmod 0444 "$tmp/tls.crt" "$tmp/tls.key" "$tmp/token" "$tmp/mirror.json"

flags=(--read-only --cap-drop ALL --security-opt no-new-privileges --pids-limit 128 --memory 256m --cpus 1)
id=$(docker run -d --network none "${flags[@]}" \
  --tmpfs '/tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=32m' \
  --tmpfs '/var/lib/git-mirror:rw,exec,nosuid,nodev,uid=10001,gid=10001,mode=0700,size=64m' \
  -v "$tmp/mirror.json:/etc/git-mirror/mirror.json:ro" \
  -v "$tmp/tls.crt:/var/run/git-mirror/tls/tls.crt:ro" \
  -v "$tmp/tls.key:/var/run/git-mirror/tls/tls.key:ro" \
  -v "$tmp/token:/var/run/git-mirror/push-auth/token:ro" \
  -e GIT_MIRROR_SYNC_DISABLED=1 \
  "$image")

docker run --rm -i "${flags[@]}" --network "container:$id" \
  --tmpfs '/tmp:rw,exec,nosuid,nodev,uid=10001,gid=10001,mode=0700,size=64m' \
  -v "$tmp/tls.crt:/ca.crt:ro" \
  --entrypoint /bin/sh "$image" -eu <<'SH'
export GIT_SSL_CAINFO=/ca.crt
export GIT_TERMINAL_PROMPT=0
python3 - <<'PY'
import ssl, time, urllib.request
ctx = ssl.create_default_context(cafile="/ca.crt")
for _ in range(50):
    try:
        with urllib.request.urlopen("https://127.0.0.1:8444/healthz", context=ctx, timeout=1) as r:
            if r.status == 200:
                break
    except Exception:
        time.sleep(0.1)
else:
    raise RuntimeError("git-mirror never became healthy")
PY

git init -q -b main /tmp/src
cd /tmp/src
git config user.name Fixture
git config user.email fixture@example.invalid
echo "hello" > file.txt
git add file.txt
git commit -qm "initial"
sha=$(git rev-parse HEAD)

# A dependency stays read-only even for an authenticated verify-ref push.
git ls-remote https://127.0.0.1:8444/example/advisories.git >/dev/null
if git push https://order-up-ci:fixture-push-token-123@127.0.0.1:8443/example/advisories.git "$sha:refs/order-up/verify/$sha" 2>/dev/null; then
  echo "Expected a read-only dependency to reject pushes" >&2
  exit 1
fi

# 1. Push to RO :8444 must fail
if git push https://127.0.0.1:8444/example/demo.git "$sha:refs/order-up/verify/$sha" 2>/dev/null; then
  echo "Expected RO push to fail" >&2
  exit 1
fi

# 2. Unauthenticated push to :8443 must fail
if git push https://127.0.0.1:8443/example/demo.git "$sha:refs/order-up/verify/$sha" 2>/dev/null; then
  echo "Expected unauthenticated push to fail" >&2
  exit 1
fi

# 3. Authenticated push to refs/heads/main must be rejected by pre-receive hook
if git push https://order-up-ci:fixture-push-token-123@127.0.0.1:8443/example/demo.git "$sha:refs/heads/main" 2>/dev/null; then
  echo "Expected push to refs/heads/main to be rejected" >&2
  exit 1
fi

# 4. Authenticated push to refs/order-up/verify/<sha> must succeed (including chunked Transfer-Encoding)
dd if=/dev/urandom bs=4096 count=8 of=/tmp/src/chunked.bin 2>/dev/null
git add chunked.bin
git commit -qm "chunked payload"
sha=$(git rev-parse HEAD)
git -c http.postBuffer=1024 push -q https://order-up-ci:fixture-push-token-123@127.0.0.1:8443/example/demo.git "$sha:refs/order-up/verify/$sha"

# 5. Anonymous RO fetch from :8444 must retrieve the exact commit
git init -q /tmp/dst
git -C /tmp/dst fetch -q --depth=1 https://127.0.0.1:8444/example/demo.git "refs/order-up/verify/$sha"
test "$(git -C /tmp/dst rev-parse FETCH_HEAD)" = "$sha"
SH
echo "ci-git-mirror image contract test passed"
