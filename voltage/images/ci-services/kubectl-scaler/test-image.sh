#!/usr/bin/env bash
# Offline contract test for ci-kubectl-scaler.
set -euo pipefail
image=${1:?usage: test-image.sh IMAGE}
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]
docker run --rm --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --pids-limit 64 --memory 128m --cpus 1 \
  "$image" version --client | grep -q 'v1.35.12'
echo "ci-kubectl-scaler image contract test passed"
