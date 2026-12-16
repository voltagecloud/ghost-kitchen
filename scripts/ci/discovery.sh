#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
scripts/test-postgres-test-discovery.sh
scripts/test-postgres-test-wrapper.sh
