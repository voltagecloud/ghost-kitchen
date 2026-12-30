#!/usr/bin/env bash
set -euo pipefail
docker run --platform linux/amd64 --rm -i --network none --read-only \
    --cap-drop ALL --security-opt no-new-privileges --tmpfs /tmp:rw,exec,nosuid,nodev \
    --entrypoint /bin/bash "${1:?expected image}" -eu -o pipefail <<'SH'
test "$(id -u):$(id -g)" = 10001:10001
test "$(uname -m)" = x86_64
test -x /usr/local/bin/order-up-verifier
rustc --version | grep -F 'rustc 1.97.1 '
cargo --version | grep -F 'cargo 1.97.1 '
cargo fmt --version
cargo clippy --version
cargo nextest --version
cargo machete --version
protoc --version
sccache --version
python3 -c 'import yaml; assert yaml.__version__ == "6.0.3"'
test "$(command -v helm)" = /usr/local/bin/helm
helm version --short | grep -F 'v3.17.3+'
traefik version | grep -E '^Version: +2\.11\.31$'
SH
