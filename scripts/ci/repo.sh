#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
node --test scripts/ci-hermit-retry.test.mjs scripts/check-file-sizes-core.test.mjs
python3 -B scripts/ci/test_stages.py
scripts/test-ensure-local-relay-key.sh
node web/scripts/check-file-sizes.mjs
