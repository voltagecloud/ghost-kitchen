#!/usr/bin/env bash
set -euo pipefail
image=${1:?expected local image}
[[ $(docker image inspect --format '{{.Os}}/{{.Architecture}} {{.Config.User}}' "$image") == 'linux/arm64 65532:65532' ]]
docker run --rm --network none --read-only --tmpfs /tmp "$image" sh -ec '
  test "$(id -u)" = 65532
  test "$(lific --version)" = "lific 3.0.5"
  test "$(litestream version)" = "0.5.21"
  nginx -v
  aws --version
  python3 -c "import sqlite3, ssl, tarfile"
  test -s /etc/ssl/certs/ca-certificates.crt
'
