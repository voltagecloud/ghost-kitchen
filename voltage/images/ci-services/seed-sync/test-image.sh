#!/usr/bin/env bash
# Offline contract test for ci-seed-sync: atomic tar.zst extraction and traversal rejection.
set -euo pipefail
image=${1:?usage: test-image.sh IMAGE}
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]

docker run --rm --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 64 --memory 256m --cpus 1 \
  --tmpfs '/tmp:rw,nosuid,nodev,noexec,uid=10001,gid=10001,mode=0700,size=64m' \
  --entrypoint /bin/sh "$image" -eu <<'SH'
mkdir -p /tmp/src /tmp/stage/seed /tmp/dest
echo "warm-fingerprint" > /tmp/stage/seed/ok.txt
tar -C /tmp/stage/seed -cf /tmp/seed.tar ok.txt
zstd -q /tmp/seed.tar -o /tmp/src/ghost-kitchen-main.tar.zst
rm -f /tmp/seed.tar

SEED_LOCAL_SOURCE_DIR=/tmp/src SEED_LOCAL_DIR=/tmp/dest SEED_SYNC_ONCE=1 \
  python3 /usr/local/bin/ci-seed-sync

grep -qx "warm-fingerprint" /tmp/dest/ghost-kitchen-main/ok.txt
test -s /tmp/dest/ghost-kitchen-main/.seed-etag

# Negative test: tar archive with ../ traversal must be rejected without writing outside dest
mkdir -p /tmp/bad-src
python3 - <<'PY'
import io, tarfile
with tarfile.open("/tmp/bad-src/evil-traversal.tar", "w") as tf:
    data = b"pwned"
    ti = tarfile.TarInfo(name="../escape.txt")
    ti.size = len(data)
    tf.addfile(ti, io.BytesIO(data))
PY
if SEED_LOCAL_SOURCE_DIR=/tmp/bad-src SEED_LOCAL_DIR=/tmp/dest SEED_SYNC_ONCE=1 \
    python3 /usr/local/bin/ci-seed-sync 2>/dev/null; then
  echo "Expected traversal tar to be rejected" >&2
  exit 1
fi
test ! -e /tmp/escape.txt
SH
echo "ci-seed-sync image contract test passed"
