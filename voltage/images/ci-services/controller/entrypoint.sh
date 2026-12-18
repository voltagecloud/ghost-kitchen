#!/usr/bin/env bash
set -euo pipefail

listen="${ORDER_UP_LISTEN:-127.0.0.1:8741}"
metrics_listen="${ORDER_UP_METRICS_LISTEN:-127.0.0.1:9090}"

# Configure a host-scoped git credential helper for MIRROR_PUSH_TOKEN_FILE so
# internal verify-ref pushes authenticate only to MIRROR_PUSH_HOST and never
# send the mirror push token to github.com or any other HTTPS host.
if [[ -n "${MIRROR_PUSH_TOKEN_FILE:-}" && -r "${MIRROR_PUSH_TOKEN_FILE}" ]]; then
  mirror_host="${MIRROR_PUSH_HOST:-git-mirror.order-up-ci.svc}"
  helper="/tmp/git-mirror-credential-helper.sh"
  cat > "$helper" <<'EOF'
#!/bin/sh
set -eu
[ "${1:-}" = "get" ] || exit 0
target_host="${MIRROR_PUSH_HOST:-git-mirror.order-up-ci.svc}"
req_proto=""
req_host=""
while IFS='=' read -r k v; do
  [ -n "$k" ] || break
  case "$k" in
    protocol) req_proto="$v" ;;
    host) req_host="$v" ;;
  esac
done
req_host_no_port="${req_host%%:*}"
if [ "$req_proto" = "https" ] && [ "$req_host_no_port" = "$target_host" ]; then
  printf 'username=order-up-ci\n'
  printf 'password=%s\n' "$(tr -d '\r\n' < "${MIRROR_PUSH_TOKEN_FILE}")"
fi
EOF
  chmod 0700 "$helper"
  export MIRROR_PUSH_HOST="$mirror_host"
  export GIT_CONFIG_COUNT=2
  export GIT_CONFIG_KEY_0="credential.https://${mirror_host}:8443.helper"
  export GIT_CONFIG_VALUE_0="$helper"
  export GIT_CONFIG_KEY_1="credential.https://${mirror_host}.helper"
  export GIT_CONFIG_VALUE_1="$helper"
  export GIT_TERMINAL_PROMPT=0
fi

# Note: GITHUB_TOKEN_FILE is read directly by order-up-server's HttpGitHubClient
# with 401 rotation support; do not snapshot it into GITHUB_TOKEN env.
exec /usr/local/bin/order-up-server \
  --read-write \
  --controller \
  --runtime remote \
  --listen "$listen" \
  --metrics-listen "$metrics_listen" \
  "$@"
