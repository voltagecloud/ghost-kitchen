#!/usr/bin/env bash
set -euo pipefail

listen="${ORDER_UP_LISTEN:-127.0.0.1:8741}"
metrics_listen="${ORDER_UP_METRICS_LISTEN:-127.0.0.1:9090}"

git_configs=0
git_config() {
  export "GIT_CONFIG_KEY_$git_configs=$1" "GIT_CONFIG_VALUE_$git_configs=$2"
  git_configs=$((git_configs + 1))
  export GIT_CONFIG_COUNT=$git_configs GIT_TERMINAL_PROMPT=0
}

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
  git_config "credential.https://${mirror_host}:8443.helper" "$helper"
  git_config "credential.https://${mirror_host}.helper" "$helper"
fi

# Push a rebased branch only to repositories with their own write token. Entries
# use the same owner/name=/absolute/path format as order-up-server.
if [[ -n "${GITHUB_REPOSITORY_WRITE_TOKEN_FILES:-}" ]]; then
  helper="/tmp/github-credential-helper.sh"
  cat > "$helper" <<'EOF'
#!/bin/bash
set -euo pipefail
[[ ${1:-} == get ]] || exit 0
proto='' host='' path=''
while IFS='=' read -r k v; do
  [[ -n $k ]] || break
  case $k in
    protocol) proto=$v ;;
    host) host=$v ;;
    path) path=${v%.git} ;;
  esac
done
[[ $proto == https && $host == github.com && -n $path ]] || exit 0
IFS=, read -ra entries <<< "$GITHUB_REPOSITORY_WRITE_TOKEN_FILES"
for entry in "${entries[@]}"; do
  if [[ ${entry%%=*} == "${path,,}" ]]; then
    printf 'username=x-access-token\npassword=%s\n' "$(tr -d '\r\n' < "${entry#*=}")"
    exit 0
  fi
done
EOF
  chmod 0700 "$helper"
  git_config credential.https://github.com.useHttpPath true
  git_config credential.https://github.com.helper "$helper"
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
