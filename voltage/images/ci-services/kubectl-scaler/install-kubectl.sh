#!/usr/bin/env bash
set -euo pipefail
arch="${1:?usage: install-kubectl.sh amd64|arm64}"
version="v1.35.12"
case "$arch" in
  amd64) sha="8f92535a14b567adbda5b48f8192105ad42f53027d9b5f9edb869451809917e6" ;;
  arm64) sha="5b00a68918f73c03b370264504ba5d378b39493d3267130b69f29cab0e019569" ;;
  *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac
curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 --retry-all-errors \
  "https://dl.k8s.io/release/${version}/bin/linux/${arch}/kubectl" -o /usr/local/bin/kubectl
printf '%s  /usr/local/bin/kubectl\n' "$sha" | sha256sum -c -
chmod 0755 /usr/local/bin/kubectl
