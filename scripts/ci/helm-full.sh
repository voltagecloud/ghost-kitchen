#!/usr/bin/env bash
# Full Helm chart verification with parity to .github/workflows/helm-chart.yml:
# dependency build, packaging checks, ct lint, helm unittest, and fixture render matrix.
set -euo pipefail
cd "$(dirname "$0")/../.."

chart="${1:-deploy/charts/buzz}"
if [[ ! -d "$chart" ]]; then
  echo "Helm chart directory not found: $chart" >&2
  exit 1
fi

helm dependency build "$chart"
scripts/test-chart-packaging.sh "$chart"
ct lint --config ct.yaml --all
helm unittest "$chart"

shopt -s nullglob
fixtures=(
  "$chart"/ci/*-values.yaml
  "$chart"/tests/fixtures/*-values.yaml
  "$chart"/examples/*-values.yaml
)
if ((${#fixtures[@]} == 0)); then
  echo "no Helm values fixtures found under $chart" >&2
  exit 1
fi

for f in "${fixtures[@]}"; do
  echo "Checking $f"
  # Rendered manifests include Secret values. Keep only Helm diagnostics.
  helm template ghost-kitchen "$chart" -f "$f" >/dev/null
done
