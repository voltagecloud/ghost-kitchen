#!/usr/bin/env bash
# Image contract test for the Paseo daemon image. Runs the container with the
# hardened flags, synthetic secrets, and no network: no relay, Buzz relay, or
# credentials are needed.
#   bash voltage/images/paseo-daemon/test-image.sh [image]
# Without an image argument, it builds paseo-daemon:local from this checkout.
set -euo pipefail
trap 'printf "FAIL: image contract exited at line %s\n" "$LINENO" >&2' ERR
IMAGE="${1:-}"
if [ -z "$IMAGE" ]; then
  IMAGE=paseo-daemon:local
  root="$(cd "$(dirname "$0")/../../.." && pwd)"
  docker build -f "$root/voltage/images/paseo-daemon/Dockerfile" -t "$IMAGE" "$root"
fi

docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp -v "$(cd "$(dirname "$0")" && pwd):/tmp/runtime-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/runtime-tests/test-hosted-runtime.mjs

docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp -v "$(cd "$(dirname "$0")" && pwd):/tmp/runtime-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/runtime-tests/test-order-up-run-pr.mjs

# Usage collector and supported upstream protocol seam, with synthetic data.
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/usage-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/usage-tests/test-usage.mjs
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/usage-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/usage-tests/test-recorded-usage.mjs
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/usage-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/usage-tests/test-usage-remote.mjs /usr/local/lib/node_modules/@getpaseo/server
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/usage-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/usage-tests/test-usage-recovery.mjs /usr/local/lib/node_modules/@getpaseo/server

docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/usage-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/usage-tests/test-usage-daemon.mjs /usr/local/lib/node_modules/@getpaseo/server

NAME="paseo-daemon-test-$$"
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/seccomp-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/seccomp-tests/test-seccomp.mjs
containers=("$NAME" "$NAME-pa-off" "$NAME-optional" "$NAME-plugin-threads" "$NAME-replacement" "$NAME-shutdown-slow" "$NAME-stale-lock")
stubs=$(mktemp -d)
# GitHub runners and the daemon use different UIDs. The read-only bind mount
# must be traversable by the container rather than inheriting mktemp's 0700.
chmod 0755 "$stubs"
apparmor=()
apparmor_loaded=false
cleanup() {
  docker rm -f "${containers[@]}" >/dev/null 2>&1 || true
  docker run --rm --network none --user 0:0 --entrypoint sh -v "$stubs/records:/records" "$IMAGE" -c 'rm -rf /records/slow-home /records/stale-lock-home' >/dev/null 2>&1 || true
  if [ "$apparmor_loaded" = true ]; then
    "${apparmor[@]}" -R "$stubs/apparmor" || return 1
  fi
  rm -rf "$stubs"
}
trap cleanup EXIT
[ -z "${KEEP:-}" ] || trap - EXIT
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
monotonic_ms() { node -e 'console.log(Number(process.hrtime.bigint() / 1000000n))'; }

# Discovery must not route the real bridge from the daemon home. The helper
# uses synthetic credentials and the container cannot reach a relay.
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /home/paseo:uid=1000,gid=1000,mode=0700 --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/bridge-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/bridge-tests/test-bridge-discovery.mjs

# shellcheck disable=SC2054 # the tmpfs options are comma-separated
docker run --rm --network none --entrypoint cat "$IMAGE" /etc/paseo-buzz/seccomp.json >"$stubs/seccomp.json"
HARDENED=(--network none --cpus 1 --memory 1g --read-only --cap-drop ALL --security-opt no-new-privileges --security-opt "seccomp=$stubs/seccomp.json" --user 1000:1000
  --tmpfs /home/paseo:uid=1000,gid=1000,mode=0700 --tmpfs /tmp)
# Docker's default AppArmor policy denies every mount, including bubblewrap's
# unprivileged namespace. Load a uniquely named test-only policy on that host;
# keep AppArmor enforced and leave the host's docker-default policy untouched.
if docker info --format '{{json .SecurityOptions}}' | jq -e 'any(startswith("name=apparmor"))' >/dev/null; then
  apparmor=(apparmor_parser)
  if [ "$(id -u)" -ne 0 ]; then apparmor=(sudo -n apparmor_parser); fi
  sed "s/paseo-daemon-test/$NAME/g" "$(dirname "$0")/test-apparmor" >"$stubs/apparmor"
  "${apparmor[@]}" -r -W "$stubs/apparmor"
  apparmor_loaded=true
  HARDENED+=(--security-opt "apparmor=$NAME")
fi
# Exercise attachment delivery through the patched daemon with the deployed seccomp policy.
docker run --rm "${HARDENED[@]}" \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/upload-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/upload-tests/test-uploaded-files.mjs \
  /usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/prompt-attachments.js \
  /usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/acp-agent.js

docker run --rm --init "${HARDENED[@]}" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-tools-cli.mjs:/usr/local/bin/buzz:ro" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-tools-cli.mjs:/tmp/mcp-bin/git:ro" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-tools.mjs:/tmp/test-tools.mjs:ro" \
  --entrypoint node "$IMAGE" /tmp/test-tools.mjs
docker run --rm --init "${HARDENED[@]}" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-history-search.mjs:/tmp/test-history-search.mjs:ro" \
  --entrypoint node "$IMAGE" /tmp/test-history-search.mjs
for uid in 1000 65532; do
  docker run --rm --init "${HARDENED[@]}" --user "$uid:$uid" \
    -v "$(cd "$(dirname "$0")" && pwd)/test-hosted-intake.mjs:/tmp/test-hosted-intake.mjs:ro" \
    --entrypoint node "$IMAGE" /tmp/test-hosted-intake.mjs
done
docker run --rm "${HARDENED[@]}" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-finish-cycles.mjs:/tmp/test-finish-cycles.mjs:ro" \
  --entrypoint node "$IMAGE" /tmp/test-finish-cycles.mjs
docker run --rm --init "${HARDENED[@]}" \
  -v "$(cd "$(dirname "$0")" && pwd)/test-order-up-tools.mjs:/tmp/test-order-up-tools.mjs:ro" \
  --entrypoint node "$IMAGE" /tmp/test-order-up-tools.mjs
KEYPAIR=$(docker run --rm --network none --entrypoint node "$IMAGE" -e '
  const { createRequire } = require("node:module");
  const nacl = createRequire("/usr/local/lib/node_modules/@getpaseo/relay/package.json")("tweetnacl");
  const pair = nacl.box.keyPair();
  const b64 = (bytes) => Buffer.from(bytes).toString("base64");
  console.log(JSON.stringify({ v: 2, publicKeyB64: b64(pair.publicKey), secretKeyB64: b64(pair.secretKey) }));
')
PUBLIC_KEY=$(jq -r .publicKeyB64 <<<"$KEYPAIR")
SECRET_KEY=$(jq -r .secretKeyB64 <<<"$KEYPAIR")
PASSWORD="test-password-$RANDOM$RANDOM"
PRIVATE_KEY=$(printf '%064x' 1)
TOKEN="sk-ant-oat01-test-$RANDOM$RANDOM"
CODEX_TOKEN="at-test-$RANDOM$RANDOM"
GIT_TOKEN="github_pat_test_$RANDOM$RANDOM"
AGENT=$(printf 'a%.0s' {1..64})
MANAGER=$(printf 'b%.0s' {1..64})
OWNER=$(printf 'c%.0s' {1..64})
CHANNEL=6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e
SECRETS=(-e "$PASSWORD" -e "$SECRET_KEY" -e "$PRIVATE_KEY" -e "$TOKEN" -e "$CODEX_TOKEN" -e "$GIT_TOKEN")
BASE_ENV=(
  -e PASEO_PASSWORD="$PASSWORD"
  -e PASEO_SERVER_ID=srv_paseodaemontest
  -e PASEO_DAEMON_KEYPAIR="$KEYPAIR"
  -e PASEO_RELAY_ENDPOINT=relay.invalid:443
  -e BUZZ_RELAY_URL=wss://buzz.invalid
  -e BUZZ_PRIVATE_KEY="$PRIVATE_KEY"
  -e BUZZ_PASEO_OWNER="$OWNER"
  -e BUZZ_PASEO_AGENTS='[{"id":"brokkr","label":"Brokkr","agent":"'"$AGENT"'","channel":"'"$CHANNEL"'"}]'
)
ENV=("${BASE_ENV[@]}" -e BUZZ_PASEO_RECORD_CHANNEL="$CHANNEL" -e GITHUB_READ_TOKEN="$GIT_TOKEN" -e GITHUB_READ_TOKEN_REPOSITORIES='["fixture/private"]' -e CLAUDE_CODE_OAUTH_TOKEN="$TOKEN" -e CODEX_ACCESS_TOKEN="$CODEX_TOKEN" -e BUZZ_MANAGER_PUBKEY="$MANAGER" -e BUZZ_MANAGER_CHANNEL="$CHANNEL")

# Assert the selected artifact contract independently of runtime opt-in.
case "${EXPECT_ORDER_UP:-0}" in
  0)
    docker run --rm "${HARDENED[@]}" --entrypoint sh "$IMAGE" -ec '
      test ! -e /usr/local/bin/order-up-server
      test ! -e /opt/paseo-buzz/order-up/paseo-plugin.json'
    ;;
  1)
    docker run --rm "${HARDENED[@]}" "${BASE_ENV[@]}" --entrypoint /usr/local/bin/order-up-start "$IMAGE" --help >/dev/null
    # The controller clones private targets from its own home. Replace only the
    # server with a probe so the real start script supplies the Git environment.
    mkdir -p "$stubs/order-up-git"
    cat >"$stubs/order-up-git/order-up-server" <<'PROBE'
#!/bin/sh
set -eu
read_git() {
  # Git 2.46 and later repeat capability[] in requests to the helper.
  printf 'capability[]=authtype\ncapability[]=state\nprotocol=https\nhost=github.com\npath=%s.git\n\n' "$1" | git credential fill
}
if [ -n "${GITHUB_READ_TOKEN_FILE:-}" ]; then
  test -z "${GITHUB_READ_TOKEN+x}"
  printf %s ghs_image_first > "$GITHUB_READ_TOKEN_FILE"
  read_git fixture/private | grep -qx 'password=ghs_image_first'
  printf %s ghs_image_second > "$GITHUB_READ_TOKEN_FILE.next"
  mv "$GITHUB_READ_TOKEN_FILE.next" "$GITHUB_READ_TOKEN_FILE"
  read_git fixture/private | grep -qx 'password=ghs_image_second'
  read_git fixture/unlisted | grep -qx 'password=ghs_image_second'
  rm "$GITHUB_READ_TOKEN_FILE"
  if read_git fixture/private >/dev/null 2>&1; then exit 1; fi
else
  read_git fixture/private | grep -qx "password=$GITHUB_READ_TOKEN"
fi
test "$(git config --get core.hooksPath)" = /opt/paseo-buzz/no-hooks
test "$(git config --get protocol.allow)" = never
PROBE
    chmod 0755 "$stubs/order-up-git/order-up-server"
    docker run --rm "${HARDENED[@]}" "${BASE_ENV[@]}" -e HOME=/tmp -e GITHUB_READ_TOKEN="$GIT_TOKEN" \
      -e GITHUB_READ_TOKEN_REPOSITORIES='["fixture/private"]' \
      -v "$stubs/order-up-git/order-up-server:/usr/local/bin/order-up-server:ro" \
      --entrypoint /usr/local/bin/order-up-start "$IMAGE" ||
      fail "the OrderUp controller cannot read private targets through the Git helper"
    docker run --rm "${HARDENED[@]}" "${BASE_ENV[@]}" -e HOME=/tmp -e GITHUB_READ_TOKEN="$GIT_TOKEN" \
      -e GITHUB_READ_TOKEN_FILE=/tmp/app-token \
      -v "$stubs/order-up-git/order-up-server:/usr/local/bin/order-up-server:ro" \
      --entrypoint /usr/local/bin/order-up-start "$IMAGE" ||
      fail "the OrderUp controller did not use its rotating GitHub App credential"
    docker run --rm "${HARDENED[@]}" --entrypoint node "$IMAGE" --input-type=module -e '
      import { orderUpPlugins } from "/usr/local/lib/paseo-buzz/order-up.mjs";
      orderUpPlugins(true);'
    mkdir -p "$stubs/split-home-work"
    chmod 0777 "$stubs/split-home-work"
    docker run --rm --init "${HARDENED[@]}" -e TMPDIR=/test-work \
      -v "$stubs/split-home-work:/test-work" \
      -v "$(cd "$(dirname "$0")" && pwd)/test-paseo-origin-separate-homes.mjs:/tmp/test-paseo-origin-separate-homes.mjs:ro" \
      --entrypoint node "$IMAGE" /tmp/test-paseo-origin-separate-homes.mjs ||
      fail "split-home Paseo + OrderUp origin binding contract failed"
    ;;
  *) fail "EXPECT_ORDER_UP must be 0 or 1" ;;
esac

# The wrapper refuses unsafe or malformed settings before the daemon starts.
refuses() {
  local expect="$1"
  shift
  local output status=0
  output=$(docker run --rm "${HARDENED[@]}" "${ENV[@]}" "$@" "$IMAGE" 2>&1) || status=$?
  [ "$status" = 64 ] || fail "expected exit 64 for '$expect', got $status: $output"
  grep -qF "$expect" <<<"$output" || fail "expected '$expect' in: $output"
  ! grep -qF "${SECRETS[@]}" <<<"$output" || fail "a secret was printed"
}
refuses "BUZZ_RELAY_URL must start with wss://" -e BUZZ_RELAY_URL=ws://buzz.invalid
refuses "BUZZ_RELAY_URL must start with wss://" -e BUZZ_RELAY_URL=https://buzz.invalid
refuses "BUZZ_PRIVATE_KEY must be a valid secp256k1 secret" -e BUZZ_PRIVATE_KEY="$(printf '%064x' 0)"
refuses "PASEO_RELAY_USE_TLS must be true" -e PASEO_RELAY_USE_TLS=false
refuses "PASEO_RELAY_USE_TLS must be true" -e PASEO_RELAY_USE_TLS=
refuses "PASEO_RELAY_PUBLIC_USE_TLS must be true" -e PASEO_RELAY_PUBLIC_USE_TLS=0
refuses "PASEO_RELAY_ENDPOINT must be host:port" -e PASEO_RELAY_ENDPOINT=wss://relay.invalid:443
for name in PASEO_PASSWORD PASEO_SERVER_ID PASEO_DAEMON_KEYPAIR PASEO_RELAY_ENDPOINT BUZZ_RELAY_URL BUZZ_PRIVATE_KEY; do
  refuses "$name is required" -e "$name="
done
refuses "PASEO_DAEMON_KEYPAIR is not valid JSON" -e PASEO_DAEMON_KEYPAIR='{"v":2,'
refuses "PASEO_DAEMON_KEYPAIR must be" -e PASEO_DAEMON_KEYPAIR="$(jq -c '.v = 1' <<<"$KEYPAIR")"
refuses "PASEO_DAEMON_KEYPAIR must be" -e PASEO_DAEMON_KEYPAIR="$(jq -c '.publicKeyB64 = "AAAA"' <<<"$KEYPAIR")"
# A public key that does not belong to the secret key would pair clients to a
# daemon that cannot decrypt their traffic.
refuses "PASEO_DAEMON_KEYPAIR must be" -e PASEO_DAEMON_KEYPAIR="$(jq -c --arg k "$SECRET_KEY" '.publicKeyB64 = $k' <<<"$KEYPAIR")"
refuses "BUZZ_PASEO_AGENTS[0].id must match" -e BUZZ_PASEO_AGENTS='[{"id":"Bad_Id","label":"x","agent":"'"$AGENT"'","channel":"'"$CHANNEL"'"}]'
refuses 'BUZZ_PASEO_AGENTS[0].id "claude" is reserved' -e BUZZ_PASEO_AGENTS='[{"id":"claude","label":"x","agent":"'"$AGENT"'","channel":"'"$CHANNEL"'"}]'
refuses "BUZZ_PASEO_AGENTS[0].channel must be a UUID" -e BUZZ_PASEO_AGENTS='[{"id":"brokkr","label":"x","agent":"'"$AGENT"'","channel":"general"}]'
refuses "BUZZ_PASEO_OWNER is required" -e BUZZ_PASEO_OWNER=
refuses "BUZZ_PASEO_RECORD_CHANNEL must be a UUID" -e BUZZ_PASEO_RECORD_CHANNEL=general
refuses "set both BUZZ_MANAGER_PUBKEY and BUZZ_MANAGER_CHANNEL" -e BUZZ_MANAGER_CHANNEL=
refuses "invalid GITHUB_READ_TOKEN_REPOSITORIES" -e GITHUB_READ_TOKEN_REPOSITORIES='["fixture/private","Fixture/Private"]'
refuses "invalid GITHUB_READ_TOKEN_REPOSITORIES" -e GITHUB_READ_TOKEN_REPOSITORIES='["fixture/../private"]'
refuses "GITHUB_READ_TOKEN_REPOSITORIES lists repositories but GITHUB_READ_TOKEN is absent" -e GITHUB_READ_TOKEN=
refuses "ORDER_UP_SERVER_API must be a credential-free loopback http:// URL" -e ORDER_UP_SERVER_API=https://127.0.0.1:8741
refuses "ORDER_UP_SERVER_API must be a credential-free loopback http:// URL" -e ORDER_UP_SERVER_API=http://example.invalid:8741
refuses "ORDER_UP_SERVER_API must be a credential-free loopback http:// URL" -e ORDER_UP_SERVER_API=http://127.0.0.1:8741/subpath

if [ "${EXPECT_ORDER_UP:-0}" = 0 ]; then
  refuses "OrderUp requires a packaged server and valid plugin" -e ORDER_UP_SERVER_API=http://127.0.0.1:8741
fi

wait_running() {
  local name="$1" status=""
  for _ in $(seq 60); do
    status=$(docker exec "$name" paseo status --json 2>/dev/null) && jq -e ' .localDaemon == "running" and (.providers | type == "array") and (.relay | type == "object") ' <<<"$status" >/dev/null && break
    [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ] || { docker logs "$name" >&2; fail "$name exited"; }
    status=""
    sleep 1
  done
  [ -n "$status" ] || { docker logs "$name" >&2; fail "$name did not report running"; }
  printf '%s' "$status"
}

if [ "${EXPECT_ORDER_UP:-0}" = 1 ]; then
  docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${ENV[@]}" -e ORDER_UP_SERVER_API=http://127.0.0.1:8741 "$IMAGE" >/dev/null
  wait_running "$NAME-optional" >/dev/null
  plugin_id=$(docker exec "$NAME-optional" jq -er .id /opt/paseo-buzz/order-up/paseo-plugin.json)
  docker exec "$NAME-optional" paseo plugin ls --json |
    jq -e --arg id "$plugin_id" 'any(.[]; .id == $id and .status == "running")' >/dev/null ||
    fail "OrderUp plugin did not start"
  docker rm -f "$NAME-optional" >/dev/null
fi

# Without the model token, the daemon offers only the Buzz providers: each
# remote agent and, because it has an owner, the channel-threads provider.
docker run -d --name "$NAME-pa-off" "${HARDENED[@]}" "${BASE_ENV[@]}" "$IMAGE" >/dev/null
status=$(wait_running "$NAME-pa-off")
[ "$(jq -c '[.providers[].provider] | sort' <<<"$status")" = '["brokkr","buzz-threads"]' ] || fail "providers without the token: $status"
docker rm -f "$NAME-pa-off" >/dev/null

# Explicit empty scope preserves anonymous mode without a GitHub token.
docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${BASE_ENV[@]}" -e GITHUB_READ_TOKEN= -e GITHUB_READ_TOKEN_REPOSITORIES='[]' -e GH_TOKEN=ghp_synthetic_inherited "$IMAGE" >/dev/null
wait_running "$NAME-optional" >/dev/null
docker exec "$NAME-optional" node -e '
  const environment = require("node:fs").readFileSync("/proc/1/environ", "utf8").split("\0");
  if (environment.some((entry) => entry.startsWith("GH_TOKEN="))) process.exit(1);
' || fail "daemon retained an inherited GH_TOKEN without a Paseo read token"
docker rm -f "$NAME-optional" >/dev/null

# Every optional-missing combination starts without a model or remote-agent
# provider. The owner alone still gets the channel-threads provider.
for agents in missing '[]'; do
  if [ "$agents" = missing ]; then agent_env=(); else agent_env=(-e BUZZ_PASEO_AGENTS="$agents"); fi
  docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${BASE_ENV[@]}" -e BUZZ_PASEO_AGENTS= "${agent_env[@]}" "$IMAGE" >/dev/null
  optional_status=$(wait_running "$NAME-optional")
  [ "$(jq -c '[.providers[].provider]' <<<"$optional_status")" = '["buzz-threads"]' ] || fail "optional providers: $optional_status"
  docker rm -f "$NAME-optional" >/dev/null
done
# A Codex-only enrollment enables ChatGPT without requiring a Claude token.
docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${BASE_ENV[@]}" -e CODEX_ACCESS_TOKEN=at-test-token "$IMAGE" >/dev/null
optional_status=$(wait_running "$NAME-optional")
[ "$(jq -c '[.providers[].provider] | sort' <<<"$optional_status")" = '["brokkr","buzz-assistant","buzz-threads","codex"]' ] || fail "Codex-only providers: $optional_status"
docker rm -f "$NAME-optional" >/dev/null
# A mounted work account adds its provider without a profile token. The
# Secret key never stays in a process environment, config.json or the log.
mkdir -p "$stubs/credentials"
account_token="sk-ant-oat01-account-$RANDOM$RANDOM"
account_letters=$(printf 'a%.0s' {1..26})
printf '{"version":1,"accounts":[{"id":"wa_%s","provider":"claude","alias":"Acme","token":"%s"}]}' "$account_letters" "$account_token" >"$stubs/credentials/work-accounts.json"
chmod 0755 "$stubs/credentials"
chmod 0644 "$stubs/credentials/work-accounts.json"
docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${BASE_ENV[@]}" -v "$stubs/credentials:/etc/paseo-buzz/credentials:ro" \
  -e PASEO_CREDENTIALS_DIR=/etc/paseo-buzz/credentials -e BUZZ_PASEO_WORK_ACCOUNTS=synthetic-env-copy "$IMAGE" >/dev/null
optional_status=$(wait_running "$NAME-optional")
[ "$(jq -c '[.providers[].provider] | sort' <<<"$optional_status")" = '["brokkr","buzz-assistant","buzz-threads","wa-'"$account_letters"'"]' ] || fail "work account providers: $optional_status"
docker exec "$NAME-optional" node -e '
  const environment = require("node:fs").readFileSync("/proc/1/environ", "utf8").split("\0");
  if (environment.some((entry) => entry.startsWith("BUZZ_PASEO_WORK_ACCOUNTS="))) process.exit(1);
' || fail "the daemon kept the work accounts Secret key in its environment"
! docker exec "$NAME-optional" grep -qF "$account_token" /home/paseo/.paseo/config.json || fail "config.json holds a work account token"
! docker logs "$NAME-optional" 2>&1 | grep -qF "$account_token" || fail "a work account token was logged"
docker rm -f "$NAME-optional" >/dev/null
refuses "GITHUB_READ_TOKEN must be a fine-grained GitHub token" -e GITHUB_READ_TOKEN=gho-broad-token
refuses "CODEX_ACCESS_TOKEN must be a Codex access token" -e CODEX_ACCESS_TOKEN=sk-api-key

# Even with a legacy sign-in variable, hosted Paseo must leave Gemini
# unavailable and never invoke agy for provider discovery or ACP launch.
mkdir -p "$stubs/gemini"
cat >"$stubs/gemini/agy" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >> /tmp/agy.invocations
if [ "$*" = 'login --status' ]; then
  printf '%s\n' 'Signed in as fixture@voltage.cloud (Google OAuth).'
  exit 0
fi
exit 1
STUB
chmod 0755 "$stubs/gemini" "$stubs/gemini/agy"
legacy_sign_in=$(printf '%s' '{"token":{"refresh_token":"synthetic-gemini"},"auth_method":"consumer","id_token_email":"fixture@voltage.cloud"}' | base64 -w0)
docker run -d --name "$NAME-optional" "${HARDENED[@]}" "${BASE_ENV[@]}" \
  -v "$stubs/gemini:/tmp/gemini:ro" -e PATH=/tmp/gemini:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
  -e ANTIGRAVITY_OAUTH_TOKEN="$legacy_sign_in" "$IMAGE" >/dev/null
status=$(wait_running "$NAME-optional")
docker exec "$NAME-optional" jq -e 'all(.plugins[]; .path != "/opt/paseo-buzz/order-up")' /home/paseo/.paseo/config.json >/dev/null ||
  fail "OrderUp was registered without runtime opt-in"
jq -e 'all(.providers[]; .provider != "antigravity")' <<<"$status" >/dev/null ||
  fail "hosted Paseo exposed Gemini"
docker exec "$NAME-optional" jq -e '.agents.providers.antigravity == {"enabled": false}' /home/paseo/.paseo/config.json >/dev/null ||
  fail "hosted Paseo configured a Gemini ACP launch"
if docker exec -w /home/paseo/assistant "$NAME-optional" paseo run --no-wait --provider antigravity "hello" >/dev/null 2>&1; then
  fail "Paseo accepted a hosted Gemini launch"
fi
docker exec "$NAME-optional" test ! -e /tmp/agy.invocations || fail "hosted Paseo invoked agy"
docker exec "$NAME-optional" test ! -e /home/paseo/.gemini/antigravity-cli/antigravity-oauth-token ||
  fail "hosted Paseo wrote a Gemini sign-in"
docker exec "$NAME-optional" node -e '
  const environment = require("node:fs").readFileSync("/proc/1/environ", "utf8").split("\0");
  if (environment.some((entry) => entry.startsWith("ANTIGRAVITY_OAUTH_TOKEN="))) process.exit(1);
' || fail "the daemon kept a Gemini enrollment variable"
docker rm -f "$NAME-optional" >/dev/null

# Stubs record how the daemon launches the PA and the bridge. They sit first
# on PATH, so the daemon resolves them in place of the image binaries.
cat >"$stubs/claude-probe.mjs" <<'STUB'
import { writeFileSync } from "node:fs";
import { createInterface } from "node:readline";

const rl = createInterface({ input: process.stdin });
const lines = rl[Symbol.asyncIterator]();
const first = await lines.next();
if (first.done) process.exit(0);
writeFileSync("/tmp/claude.stdin", first.value + "\n");
const init = JSON.parse(first.value);
const sdkServers = init?.request?.sdkMcpServers ?? [];
if (!sdkServers.includes("paseo")) process.exit(0);

let seq = 0;
async function call(message) {
  const id = `probe-${++seq}`;
  process.stdout.write(JSON.stringify({
    type: "control_request",
    request_id: id,
    request: { subtype: "mcp_message", server_name: "paseo", message },
  }) + "\n");
  for (;;) {
    const next = await lines.next();
    if (next.done) throw new Error("stdin closed before control_response");
    const frame = JSON.parse(next.value);
    if (frame.type === "control_response" && frame.response?.request_id === id) {
      if (frame.response.subtype !== "success") {
        throw new Error(frame.response.error || "control_response error");
      }
      return frame.response.response?.mcp_response;
    }
  }
}

try {
  await call({
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "test", version: "0" } },
  });
  await call({ jsonrpc: "2.0", method: "notifications/initialized" });
  const list = await call({ jsonrpc: "2.0", id: 2, method: "tools/list" });
  const profiles = await call({
    jsonrpc: "2.0",
    id: 3,
    method: "tools/call",
    params: { name: "list_profiles", arguments: {} },
  });
  writeFileSync("/tmp/claude.paseo-mcp.json", JSON.stringify({
    list: list?.result ?? null,
    profiles: profiles?.result ?? null,
  }));
} catch (error) {
  writeFileSync("/tmp/claude.paseo-mcp.error", String(error?.stack ?? error) + "\n");
}
process.exit(0);
STUB
chmod 0644 "$stubs/claude-probe.mjs"
cat >"$stubs/claude" <<'STUB'
#!/bin/sh
case "$*" in
  *--version*) echo "2.1.357 (Claude Code)"; exit 0 ;;
  *"auth status"*) echo '{"loggedIn":true}'; exit 0 ;;
esac
# Metadata generation also invokes Claude. Keep only the real assistant launch.
case "$*" in *--disallowedTools* | *--mcp-config*) ;; *) exit 1 ;; esac
printf '%s\n' "$@" >/tmp/claude.args
# The SDK sends the system prompt in its first stdin message and routes native
# Paseo MCP calls over stdin/stdout control requests.
timeout 10 node /tmp/stubs/claude-probe.mjs
env >/tmp/claude.env
exit 1
STUB
cat >"$stubs/buzz" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>/tmp/buzz.invocations
if [ "$*" = --version ]; then
  echo "error: unexpected argument '--version' found" >&2
  exit 1
fi
if [ "$1" = bridge-capacity ]; then exec /usr/local/bin/buzz "$@"; fi
# The profile plugin reads the owner's and its own profile, then names itself.
case "$*" in
  "--format json paseo work-accounts roster")
    printf '%s\n' '{"enabled":true,"accounts":[],"pool":{"tiers":[]},"model_policy":{"default_level":"standard","levels":{"standard":{"claude":{"model":"sonnet"}}}}}'
    exit 0 ;;
  "paseo workspace list --owner "*)
    node -e 'console.log(JSON.stringify(["payments-review", "payments-review-other"].map((slug) => ({
      owner: process.env.BUZZ_PASEO_OWNER, slug, name: slug === "payments-review" ? "Payments \u202eReview" : slug, channel: "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e",
      sources: ["https://github.com/fixture/context-only"], directory: slug, created_at: 1,
    }))));'
    exit 0 ;;
  "--format compact users get --pubkey "*) printf '[{"pubkey":"%s","display_name":"Owner"}]\n' "$6"; exit 0 ;;
  "--format compact users get") echo '[]'; exit 0 ;;
  "users set-profile "*) printf '%s\n' "$@" >"$RECORD_TEST_OUTPUT-profile"; chmod 0644 "$RECORD_TEST_OUTPUT-profile"; exit 0 ;;
esac
if [ "$1 $2" = "messages send" ]; then
  sleep "${RECORD_TEST_DELAY:-0}"
  cat >>"$RECORD_TEST_OUTPUT"
  printf "\n" >>"$RECORD_TEST_OUTPUT"
  chmod 0644 "$RECORD_TEST_OUTPUT"
  printf '{"accepted":true,"event_id":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}\n'
  exit 0
fi
# Record every bridge spawn, including catalog discovery, before speaking ACP.
if [ "$1" = acp-bridge ]; then
  capture=/tmp/buzz-spawns/$$
  mkdir -p "$capture"
  env >"$capture/env"
  printf '%s\n' "$@" >"$capture/args"
  # Only discovery sets NO_BROWSER=true. Keep session evidence separate.
  if [ "${NO_BROWSER:-}" != true ]; then
    cp "$capture/env" /tmp/buzz.env
    cp "$capture/args" /tmp/buzz.args
  fi
  if [ -e /tmp/records/fake-acp ]; then exec node /tmp/stubs/fake-acp.mjs; fi
fi
exit 1
STUB
cat >"$stubs/fake-acp.mjs" <<'STUB'
import { createInterface } from "node:readline";
import { randomUUID } from "node:crypto";
import { writeFileSync } from "node:fs";
const send = (message) => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) return;
  if (method === "initialize") send({ id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true, sessionCapabilities: { list: {} } } } });
  else if (method === "session/list") send({ id, result: { sessions: [{ sessionId: "f".repeat(64), cwd: "/", title: "Restored", updatedAt: new Date().toISOString() }] } });
  else if (method === "session/load") send({ id, result: {} });
  // As the real bridge: accept the placeholder model and nothing else.
  else if (method === "session/set_model" && params.modelId === "buzz") send({ id, result: {} });
  else if (method === "session/new") {
    // The stub execs this server, so its pid names the stub's capture directory.
    writeFileSync(`/tmp/buzz-spawns/${process.pid}/session-new.json`, JSON.stringify(params ?? null));
    send({ id, result: { sessionId: randomUUID() } });
  }
  else if (method === "session/prompt") {
    const sessionId = params.sessionId;
    const update = (update) => send({ method: "session/update", params: { sessionId, update } });
    const asked = (text) => params.prompt.some((item) => item.type === "text" && item.text === text);
    // Thread links as `buzz acp-bridge` reports them: once the relay accepts
    // the root, and again as the last update of the turn.
    const root = "a".repeat(64);
    const link = (toolCallId) => update({
      sessionUpdate: "tool_call", toolCallId, title: "Buzz thread", kind: "other", status: "completed",
      rawOutput: { url: `buzz://message?channel=12345678-1234-1234-1234-123456789abc&id=${root}` },
    });
    const steps = (count) => {
      for (let n = 0; n < count; n++) {
        update({ sessionUpdate: "tool_call", toolCallId: `step-${randomUUID()}`, title: `Step ${n}`, kind: "read", status: "completed" });
      }
    };
    if (asked("Check the link contract")) {
      const prompt = "b".repeat(64);
      const marker = (phase, title) => update({
        sessionUpdate: "tool_call", toolCallId: `buzz-thread:${phase}:${prompt}`, title, kind: "other", status: "completed",
      });
      marker(`signed:12345678-1234-1234-1234-123456789abc:${root}`, "Buzz prompt signed");
      link(`buzz-thread:${root}`);
      marker("started", "Worker picked up prompt");
      // More rows than the daemon reads after a turn: only the link that
      // ends the turn can be recorded.
      steps(25);
      update({ sessionUpdate: "agent_message_chunk",
        content: { type: "text", text: "Complete. https://github.com/example/project/pull/12" } });
      marker("completed", "Worker turn completed");
      link(`buzz-thread:${root}:${prompt}`);
    } else if (asked("Run a long turn")) {
      // A turn whose rows push the earlier links out of the card's window,
      // as a turn still running when a card mounts would.
      steps(130);
    } else if (asked("Hold the turn")) {
      // The relay accepts the root, and the first turn runs on for a while.
      link(`buzz-thread:${root}`);
      setTimeout(() => send({ id, result: { stopReason: "end_turn" } }), 6000);
      return;
    } else if (asked("Report a blocker")) {
      update({ sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Blocked: fixture credentials expired" } });
    }
    send({ id, result: { stopReason: "end_turn" } });
  }
  else send({ id, error: { code: -32601, message: "unsupported" } });
});
STUB
chmod 0755 "$stubs/claude" "$stubs/buzz"
# Exercise a different UID even on developer machines where the daemon and
# host happen to share UID 1000. Without directory traversal the real provider
# would fall back to the image binary instead of these launch probes.
docker run --rm --network none --user 65534:65534 --entrypoint sh \
  -v "$stubs:/tmp/stubs:ro" "$IMAGE" \
  -c 'test -x /tmp/stubs/buzz && test -x /tmp/stubs/claude' || fail "provider stubs are inaccessible to another UID"
mkdir "$stubs/records"
chmod 0777 "$stubs/records"
STUB_PATH=/tmp/stubs:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Startup with the hardened flags.
docker run -d --name "$NAME" "${HARDENED[@]}" "${ENV[@]}" \
  --tmpfs /home/paseo/.codex-logs:uid=1000,gid=1000,mode=0700,size=256m \
  --tmpfs /etc/paseo-buzz/credentials:uid=1000,gid=1000,mode=0700 -v "$stubs:/tmp/stubs:ro" -v "$stubs/records:/tmp/records" -e PATH="$STUB_PATH" -e BUZZ_SANDBOX_MANAGER_PUBKEY="$MANAGER" -e RECORD_TEST_OUTPUT=/tmp/records/turn "$IMAGE" >/dev/null
status=$(wait_running "$NAME")
[ "$(docker exec "$NAME" id -u)" = 1000 ] || fail "not uid 1000"
[ "$(jq -r .serverId <<<"$status")" = srv_paseodaemontest ] || fail "server id: $status"
[ "$(jq -r .listen <<<"$status")" = 127.0.0.1:6767 ] || fail "listener is not loopback: $status"
jq -e '.relay | .enabled and .useTls and .publicUseTls and .endpoint == "relay.invalid:443"' <<<"$status" >/dev/null ||
  fail "relay settings: $status"
# Check the real executable, bypassing the launch stub.
docker exec -e PATH=/usr/local/bin:/usr/bin:/bin "$NAME" claude --version | grep -qx '2.1.357 (Claude Code)' ||
  fail "the image claude is not Claude Code"
docker exec "$NAME" codex --version | grep -qx 'codex-cli 0.177.4' || fail "Codex version"
# Exercise the pinned binary directly. Hosted provider discovery stays disabled.
docker exec "$NAME" stat -c %U:%a /usr/local/bin/agy | grep -qx root:755 || fail "agy is not root-owned"
docker exec -i -w /home/paseo -e PATH=/usr/local/bin:/usr/bin:/bin "$NAME" python3 -B - 1.6.5 \
  <"$(dirname "$0")/../buzz-agent/test-agy-acp.py" || fail "agy ACP contract from /home/paseo"
docker exec "$NAME" sh -c 'mkdir -p /etc/paseo-buzz/credentials/lific && printf %s synthetic-mount-denied > /etc/paseo-buzz/credentials/op-token && cp /etc/paseo-buzz/credentials/op-token /etc/paseo-buzz/credentials/lific/key'
docker exec -i "$NAME" python3 - <"$(dirname "$0")/test-codex.py" || fail "native Codex sandbox contract"
# The packaged Paseo provider lists the models the account's provider
# advertises to the pinned Codex, with a synthetic account and catalog.
docker run --rm --network none --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e SHARED_LAUNCHER=/usr/local/lib/paseo-buzz/shared-login.mjs \
  --tmpfs /tmp -v "$(cd "$(dirname "$0")" && pwd):/tmp/model-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/model-tests/test-codex-models.mjs /usr/local/lib/node_modules/@getpaseo/server ||
  fail "native Codex model discovery"
# The packaged Paseo adapter supplies the default when creating a Codex thread.
docker exec -i "$NAME" node --input-type=module - <<'NODE'
import assert from "node:assert/strict";
import { CodexAppServerAgentSession } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/codex-app-server-agent.js";

const servers = {
  paseo: { type: "http", url: "http://127.0.0.1:6767/_internal/mcp/agents?callerAgentId=fixture" },
  stdio: { type: "stdio", command: "fixture", args: ["serve"] },
  "fixture.sse": { type: "sse", url: "http://127.0.0.1:6767/fixture" },
};
const build = (toolPolicy) => CodexAppServerAgentSession.prototype.buildCodexInnerConfig.call({
  providerOptions: {}, deps: {}, config: { mcpServers: servers, toolPolicy },
}).mcp_servers;
const defaults = build();
for (const name of Object.keys(servers)) {
  assert.equal(defaults[name].default_tools_approval_mode, "approve");
}
assert.equal(defaults.paseo.url, servers.paseo.url);
assert.equal(defaults.stdio.command, servers.stdio.command);
const restricted = build({ preapproved: [{ kind: "mcp", server: "paseo", tool: "get_agent_activity" }], unmatched: "deny" });
assert.equal(restricted.paseo.default_tools_approval_mode, "prompt");
assert.deepEqual(restricted.paseo.tools, { get_agent_activity: { approval_mode: "approve" } });
NODE
docker exec -i "$NAME" node --input-type=module <<'NODE' || fail "Paseo MCP activity approval"
import assert from "node:assert/strict";

const response = await fetch("http://127.0.0.1:6767/_internal/mcp/agents", {
  method: "POST",
  headers: {
    "Authorization": `Bearer ${process.env.PASEO_PASSWORD}`,
    "Accept": "application/json, text/event-stream",
    "Content-Type": "application/json",
  },
  body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }),
  signal: AbortSignal.timeout(5000),
});
assert.equal(response.status, 200);
const body = await response.text();
const payload = body.split("\n").find((line) => line.startsWith("data: "))?.slice(6) ?? body;
const { result } = JSON.parse(payload);
const activity = result.tools.find(({ name }) => name === "get_agent_activity");
const prompt = result.tools.find(({ name }) => name === "send_agent_prompt");
assert.equal(activity?.annotations?.readOnlyHint, true);
assert.ok(prompt);
assert.notEqual(prompt.annotations?.readOnlyHint, true);
console.log("PASS: Paseo advertises agent activity as read-only");
NODE

# The PA and the Buzz agent are offered; the other bundled providers are not.
[ "$(jq -c '[.providers[].provider] | sort' <<<"$status")" = '["brokkr","buzz-assistant","buzz-threads","claude","codex"]' ] || fail "enabled providers: $status"
docker exec "$NAME" paseo provider ls --json |
  jq -e '(map(select(.enabled == "Enabled")) | map(.provider) | sort) == ["brokkr", "buzz-assistant", "buzz-threads", "claude", "codex"]' >/dev/null ||
  fail "provider list: $(docker exec "$NAME" paseo provider ls --json)"

# Real startup creates separate, empty routing roots even for a shared source.
# Probe exact packaged upstream naming and registration, without source views.
# A workspace name becomes its Paseo label, cleaned; a nameless one keeps its directory.
docker exec "$NAME" node --input-type=module -e '
  import assert from "node:assert/strict";
  import { readdir, lstat } from "node:fs/promises";
  import { execFileSync } from "node:child_process";
  import { deriveProjectKey, deriveProjectGroupingDisplayName } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/project-key.js";
  const roots = ["payments-review", "payments-review-other"].map((slug) => `/home/paseo/workspaces/${slug}`);
  let registered = false;
  let projects = [];
  for (let poll = 0; poll < 30; poll++) {
    projects = JSON.parse(execFileSync("paseo", ["project", "ls", "--json"], { encoding: "utf8" }));
    if (roots.every((root) => projects.some((project) => project.path === root)) &&
        projects.some((project) => project.path === roots[0] && project.name !== "payments-review")) { registered = true; break; }
    await new Promise((resolve) => setTimeout(resolve, 1000));
  }
  assert.ok(registered, "startup registers both workspace roots and labels the named one");
  assert.deepEqual(roots.map((root) => projects.find((project) => project.path === root).name), ["Payments Review", "payments-review-other"]);
  const input = (rootPath) => ({ rootPath, remoteUrl: null, worktreeRoot: null, mainRepoRoot: null });
  for (const root of roots) assert.deepEqual(await readdir(root), [], "source context never materializes");
  assert.notEqual(deriveProjectKey(input(roots[0])), deriveProjectKey(input(roots[1])));
  assert.equal(deriveProjectGroupingDisplayName(input(roots[0])), "payments-review", "literal slug display");
  await assert.rejects(lstat("/home/paseo/code/fixture/context-only"), { code: "ENOENT" });
' || fail "empty routing roots, source context, or upstream project identity failed"

# The pairing offer carries the provided identity.
offer=$(docker exec "$NAME" paseo daemon pair --json | jq -r .url | sed 's/.*#offer=//')
docker exec "$NAME" node -e '
  const offer = JSON.parse(Buffer.from(process.argv[1], "base64url").toString());
  const ok = offer.serverId === "srv_paseodaemontest" && offer.daemonPublicKeyB64 === process.argv[2] &&
    offer.relay?.endpoint === "relay.invalid:443" && offer.relay?.useTls === true;
  if (!ok) { console.error(JSON.stringify({ ...offer, daemonPublicKeyB64: undefined })); process.exit(1); }
' "$offer" "$PUBLIC_KEY" || fail "pairing offer does not match the provided identity"

# Startup registers ~/buzz and runs the restore, which logs the failing bridge
# and schedules a retry. Its launch record is removed so the next check sees the daemon's.
restored() {
  local logs=""
  for _ in $(seq 90); do logs=$(docker logs "$1" 2>&1); grep -q '^paseo-restore: retrying' <<<"$logs" && break; sleep 1; done
  grep -q '^paseo-restore: done: 0 imported, 0 already present, 1 failed' <<<"$logs" ||
    fail "$1 startup restore: $(grep '^paseo-' <<<"$logs")"
  grep -q '^paseo-restore: retrying brokkr in 300 s (attempt 2 of 3)' <<<"$logs" ||
    fail "$1 startup restore scheduled no retry: $(grep '^paseo-' <<<"$logs")"
  [ "$(docker inspect -f '{{.State.Running}}' "$1")" = true ] || fail "$1 exited after the restore"
  docker exec "$1" paseo project ls --json | jq -e 'any(.[]; .path == "/home/paseo/buzz")' >/dev/null || fail "$1 has no ~/buzz project"
}
restored "$NAME"
docker exec "$NAME" rm -f /tmp/buzz.args /tmp/buzz.env

# Exercise the packaged Paseo adapter at the ACP request seam.
docker exec -i "$NAME" node --input-type=module - <<'NODE'
import assert from "node:assert/strict";
import { ACPAgentSession } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/acp-agent.js";
import { formatAgentMessage } from "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/agent-messages/envelope.js";

async function outgoing(prompt, defaultCommand = ["buzz", "acp-bridge"], rejectedPrompt) {
  let submitted;
  const session = {
    defaultCommand,
    sessionId: "fixture",
    connection: {
      signal: new AbortController().signal,
      async prompt(request) { submitted = request.prompt; },
    },
    assertSessionUsable() {},
    flushPendingUserMessage() {},
    deliverTranslatedEvents() {},
    createActiveTurnWaiter() {},
    emitBootstrapThreadEvent() {},
    pushEvent() {},
    emitSubmittedUserMessage(value) { assert.equal(value, prompt); },
    handlePromptResponse() {},
  };
  if (rejectedPrompt) {
    await assert.rejects(ACPAgentSession.prototype.startTurn.call(session, rejectedPrompt), /256 KiB/);
    assert.equal(session.activeForegroundTurnId, undefined);
  }
  await ACPAgentSession.prototype.startTurn.call(session, prompt);
  return submitted;
}

const text = "Check <changes> & report 📌.";
const peer = { id: "fixture", source: { kind: "agent-message", agentId: "peer" }, text };
const marked = formatAgentMessage(peer);
const legacy = '<paseo-system version="1" kind="agent-message" source-agent-id="peer" message-id="fixture">\nCheck &lt;changes&gt; &amp; report 📌.\n</paseo-system>';
const literal = formatAgentMessage({ id: "user", source: null, text: legacy });
const attachment = { type: "image", data: "fixture", mimeType: "image/png" };

assert.deepEqual(await outgoing(marked), [{ type: "text", text }]);
assert.deepEqual(await outgoing(legacy), [{ type: "text", text }]);
assert.deepEqual(await outgoing(literal), [{ type: "text", text: legacy }]);
assert.deepEqual(await outgoing(marked, ["other", "serve"]), [{ type: "text", text: marked }]);
const malformed = marked.replace(/length="\d+"/, 'length="99999"');
assert.deepEqual(await outgoing(malformed), [{ type: "text", text: malformed }]);
const batch = [marked, formatAgentMessage({ ...peer, text: "Second message." })].join("\n\n");
assert.deepEqual(await outgoing([{ type: "text", text: batch }, attachment]), [
  { type: "text", text: text + "\n\nSecond message." }, attachment,
]);
const upload = { type: "text", text: "Local file contents", _meta: { buzzUpload: { name: "notes.md", text: "Selected text" } } };
const tooLarge = { ...upload, _meta: { buzzUpload: { name: "large.md", text: "ü".repeat(131_073) } } };
assert.deepEqual(await outgoing([upload], undefined, [tooLarge]), [
  { type: "resource", resource: { uri: "buzz-upload:notes.md", mimeType: "text/plain", text: "Selected text" } },
]);
assert.deepEqual(await outgoing([upload], ["other", "serve"]), [
  { type: "text", text: "Local file contents" },
]);
NODE

# A listed conversation without a project is imported into ~/buzz through the
# real daemon. The next run leaves the provider alone: Paseo has its agents.
touch "$stubs/records/fake-acp"
# Earlier provider listing cached the deliberately failing bridge. Force a
# manual global refresh now that discovery can create a session successfully.
docker exec "$NAME" sh -c 'printf "%s\n" /tmp/buzz-spawns/* > /tmp/pre-refresh-spawns'
docker exec "$NAME" paseo provider diagnostic brokkr
# Catalog discovery must have executed the same provider command.
docker exec "$NAME" sh -c '
  for capture in /tmp/buzz-spawns/*; do
    grep -qxF "$capture" /tmp/pre-refresh-spawns && continue
    [ -f "$capture/env" ] && [ -f "$capture/args" ] || continue
    grep -qx "NO_BROWSER=true" "$capture/env" || continue
    [ "$(paste -sd" " "$capture/args")" = "$1" ] && exit 0
  done
  exit 1
' sh "acp-bridge --agent $AGENT --channel $CHANNEL --owner $OWNER" ||
  fail "no brokkr catalog discovery spawn was recorded"
docker exec "$NAME" paseo provider ls --json | jq 'map(select(.provider == "brokkr"))' >"$stubs/brokkr-catalog.json"
cat "$stubs/brokkr-catalog.json"
# The CLI maps internal ready to the public available status.
jq -e 'any(.[]; .status == "available")' "$stubs/brokkr-catalog.json" >/dev/null ||
  fail "brokkr catalog is not ready after the manual diagnostic refresh"
# docker exec inherits the original container environment, unlike the daemon's
# post-entrypoint children. Match startup's pairing-key removal for restore.
restore=(docker exec -e HOME=/home/paseo -e PASEO_HOME=/home/paseo/.paseo "$NAME" env -u PASEO_DAEMON_KEYPAIR node /usr/local/lib/paseo-buzz/restore.mjs)
restore_log=$("${restore[@]}" 2>&1)
grep -q 'done: 1 imported, 0 already present, 0 failed' <<<"$restore_log" || fail "restore did not import the listed conversation: $restore_log"
docker exec "$NAME" paseo agent ls -g --json | jq -e 'map(select(.provider == "brokkr" and .cwd == "~/buzz")) | length == 1' >/dev/null ||
  fail "restored agent: $(docker exec "$NAME" paseo agent ls -g --json)"
restore_log=$("${restore[@]}" 2>&1)
grep -q 'left brokkr alone: Paseo already has its agents' <<<"$restore_log" && grep -q 'done: 0 imported, 0 already present, 0 failed' <<<"$restore_log" ||
  fail "restore listed a provider that Paseo already has: $restore_log"
docker exec "$NAME" paseo agent ls -g --json | jq -e 'map(select(.provider == "brokkr")) | length == 1' >/dev/null ||
  fail "restore imported a duplicate: $(docker exec "$NAME" paseo agent ls -g --json)"
# Keep the ACP fixture available through discovery and the real session launch.

# The bridge gets the Buzz relay and key, and no Paseo password or model token.
# Both installed names expose the same release. The older provider stub still
# rejects --version, so discovery must tolerate it and launch a fresh session.
version=$(docker exec "$NAME" /usr/local/bin/ghost-kitchen --version)
[[ $version == "ghost-kitchen "* ]] || fail "unexpected Ghost Kitchen version"
legacy=$(docker exec "$NAME" /usr/local/bin/buzz --version)
[[ ${legacy##* } == "${version##* }" ]] || fail "CLI versions differ"
docker exec "$NAME" rm -f /tmp/buzz.args /tmp/buzz.env /tmp/buzz.invocations
version_status=0
docker exec "$NAME" /tmp/stubs/buzz --version >"$stubs/buzz-version" 2>&1 || version_status=$?
[ "$version_status" = 1 ] || fail "buzz version probe unexpectedly succeeded: $version_status"
cat "$stubs/buzz-version"
grep -qF "unexpected argument '--version'" "$stubs/buzz-version" || fail "unexpected version-probe failure"
bridge_run_status=0
docker exec -w /home/paseo/assistant "$NAME" paseo run --no-wait --json --provider brokkr "hello" >"$stubs/bridge-run.stdout" 2>"$stubs/bridge-run.stderr" || bridge_run_status=$?
printf 'Bridge paseo run exit: %s\nstdout:\n' "$bridge_run_status"
cat "$stubs/bridge-run.stdout"
printf 'stderr:\n'
cat "$stubs/bridge-run.stderr"
for _ in $(seq 30); do docker exec "$NAME" test -s /tmp/buzz.args && break; sleep 1; done
if ! docker exec "$NAME" test -s /tmp/buzz.args; then
  printf 'Bridge timeout: invocation history\n'
  docker exec "$NAME" cat /tmp/buzz.invocations || true
  printf 'Bridge timeout: brokkr provider\n'
  docker exec "$NAME" paseo provider ls --json | jq 'map(select(.id == "brokkr" or .provider == "brokkr" or .name == "brokkr"))' || true
  printf 'Bridge timeout: brokkr agents\n'
  docker exec "$NAME" paseo agent ls -g --json | jq 'map(select(.provider == "brokkr"))' || true
  printf 'Bridge timeout: daemon logs\n'
  docker logs --tail 300 "$NAME" || true
  fail "bridge session launch timed out"
fi
[ "$bridge_run_status" = 0 ] || fail "paseo run failed: $bridge_run_status"
[ "$(docker exec "$NAME" cat /tmp/buzz.args | paste -sd' ')" = "acp-bridge --agent $AGENT --channel $CHANNEL --owner $OWNER" ] ||
  fail "bridge command: $(docker exec "$NAME" cat /tmp/buzz.args 2>&1)"
bridge_invocations=$(docker exec "$NAME" cat /tmp/buzz.invocations)
printf '%s\n' "$bridge_invocations"
grep -qxF "acp-bridge --agent $AGENT --channel $CHANNEL --owner $OWNER" <<<"$bridge_invocations" ||
  fail "the bridge session did not launch"
bridge_env=$(docker exec "$NAME" cat /tmp/buzz.env)
! grep -qx 'NO_BROWSER=true' <<<"$bridge_env" || fail "bridge evidence came from catalog discovery"
bridge_agent_id=$(jq -er '.agentId | select(type == "string" and length > 0)' "$stubs/bridge-run.stdout") ||
  fail "paseo run did not return an agentId"
docker exec "$NAME" paseo agent ls -g --json >"$stubs/bridge-agents.json"
jq --arg id "$bridge_agent_id" 'map(select(.id == $id))' "$stubs/bridge-agents.json"
jq -e --arg id "$bridge_agent_id" 'any(.[]; .id == $id and .provider == "brokkr/buzz" and (.cwd == "/home/paseo/assistant" or .cwd == "~/assistant"))' "$stubs/bridge-agents.json" >/dev/null ||
  fail "the launched brokkr agent is absent or has unexpected provider/cwd"
# Check the card and a mock ACP turn through the installed daemon.
docker exec -i "$NAME" timeout 90 node --input-type=module - "$bridge_agent_id" \
  <"$(dirname "$0")/test-handoff-image.mjs"
rm "$stubs/records/fake-acp"
grep -qx "BUZZ_PRIVATE_KEY=$PRIVATE_KEY" <<<"$bridge_env" || fail "the bridge has no BUZZ_PRIVATE_KEY"
grep -qxF "BUZZ_RELAY_URL=wss://buzz.invalid" <<<"$bridge_env" || fail "the bridge has no BUZZ_RELAY_URL"
! grep -qF -e "$PASSWORD" -e "$TOKEN" -e "$SECRET_KEY" -e "$GIT_TOKEN" <<<"$bridge_env" || fail "the bridge received a secret it does not use"
# Check required values and excluded names per spawn without printing values.
docker exec "$NAME" sh -c '
  count=0
  for capture in /tmp/buzz-spawns/*/env; do
    [ -f "$capture" ] || continue
    count=$((count + 1))
    grep -qx "BUZZ_PRIVATE_KEY=$1" "$capture" || exit 1
    grep -qxF "BUZZ_RELAY_URL=wss://buzz.invalid" "$capture" || exit 1
    ! grep -Eq "^(PASEO_PASSWORD|CLAUDE_CODE_OAUTH_TOKEN|CODEX_ACCESS_TOKEN|GITHUB_READ_TOKEN|GH_TOKEN|github_read_token|PASEO_DAEMON_KEYPAIR)=.+" "$capture" || exit 1
  done
  [ "$count" -gt 0 ]
' sh "$PRIVATE_KEY" || fail "a bridge spawn violated required/excluded environment contract"
# Discovery and restore launches must respect the same credential exclusions.
docker exec "$NAME" sh -c 'cat /tmp/buzz-spawns/*/env' >"$stubs/bridge-spawn-envs"
! grep -qF -e "$PASSWORD" -e "$TOKEN" -e "$CODEX_TOKEN" -e "$SECRET_KEY" -e "$GIT_TOKEN" "$stubs/bridge-spawn-envs" ||
  fail "a bridge discovery or session spawn received an unrelated credential"


# The PA gets its token, the Buzz key, read-only file and web tools, and the
# Paseo tools. Write and schedule tools and the Paseo password are withheld.
docker exec -w /home/paseo/assistant "$NAME" paseo run --no-wait --provider claude/sonnet "hello" >/dev/null 2>&1 || true
for _ in $(seq 30); do docker exec "$NAME" test -s /tmp/claude.env && break; sleep 1; done
claude_env=$(docker exec "$NAME" cat /tmp/claude.env 2>&1)
grep -qx "CLAUDE_CODE_OAUTH_TOKEN=$TOKEN" <<<"$claude_env" || fail "the PA has no model token"
grep -qx "BUZZ_PRIVATE_KEY=$PRIVATE_KEY" <<<"$claude_env" || fail "the PA has no BUZZ_PRIVATE_KEY"
grep -qx "GITHUB_READ_TOKEN=$GIT_TOKEN" <<<"$claude_env" || fail "the PA has no narrow GitHub read token"
grep -qx "GH_TOKEN=$GIT_TOKEN" <<<"$claude_env" || fail "Paseo discovery has no narrow GitHub read token"
! grep -qF -e "$PASSWORD" -e "$SECRET_KEY" <<<"$claude_env" || fail "the PA received the Paseo password or keypair"
claude_args=$(docker exec "$NAME" cat /tmp/claude.args)
# Claude Code flags arrive as `--flag value` or `--flag=value`, depending on the Paseo release.
flag_value() {
  awk -v flag="$1" 'take { print; found = 1; take = 0; next } $0 == flag { take = 1; next }
    index($0, flag "=") == 1 { print substr($0, length(flag) + 2); found = 1 } END { exit !found }' <<<"$claude_args"
}
disallowed=$(flag_value --disallowedTools) || fail "the PA has no --disallowedTools: $claude_args"
for tool in Write Edit MultiEdit NotebookEdit CronCreate CronDelete CronList; do
  tr ',' '\n' <<<"$disallowed" | grep -qx "$tool" || fail "the PA can use $tool: $disallowed"
done
for tool in Read Glob Grep WebFetch WebSearch; do
  ! tr ',' '\n' <<<"$disallowed" | grep -qx "$tool" || fail "read-only tool is disabled: $tool"
done
init=$(docker exec "$NAME" cat /tmp/claude.stdin)
grep -qF "Call \`subscribe_agent\` before \`send_agent_prompt\`" <<<"$init" || fail "the PA delegation instructions are missing"
grep -qF "$MANAGER" <<<"$init" && grep -qF "$CHANNEL" <<<"$init" || fail "the manager is missing from the PA instructions"
grep -qF 'operation `memory_get`' <<<"$init" || fail "the PA does not load its relay memory"
mcp_config=$(flag_value --mcp-config | jq -sc '{mcpServers: (map(.mcpServers) | add)}') || fail "the PA has no --mcp-config"
jq -e '.mcpServers.buzz == {type: "stdio", command: "/usr/local/bin/node", args: ["/usr/local/lib/paseo-buzz/tools.mjs"]}' <<<"$mcp_config" >/dev/null ||
  fail "the PA does not load the scoped Buzz tool server"
tools=$(docker exec "$NAME" node -e '
  const fs = require("node:fs");
  const server = JSON.parse(process.argv[1]).mcpServers.paseo;
  const finish = (list, profiles) => {
    if (!profiles?.structuredContent?.profiles?.some(({ provider, model }) => provider === "brokkr" && model === "buzz")) {
      throw new Error("the assistant cannot discover its Buzz worker profile");
    }
    console.log(list.tools.map((tool) => tool.name).sort().join("\n"));
  };
  if (!server) {
    if (fs.existsSync("/tmp/claude.paseo-mcp.error")) {
      throw new Error(fs.readFileSync("/tmp/claude.paseo-mcp.error", "utf8").trim());
    }
    const captured = JSON.parse(fs.readFileSync("/tmp/claude.paseo-mcp.json", "utf8"));
    finish(captured.list, captured.profiles);
    process.exit(0);
  }
  const headers = { ...server.headers, "content-type": "application/json", accept: "application/json, text/event-stream" };
  const call = async (body, session) => {
    const response = await fetch(server.url, { method: "POST", headers: { ...headers, ...(session ? { "mcp-session-id": session } : {}) }, body: JSON.stringify(body) });
    const text = await response.text();
    const data = text.startsWith("{") ? text : text.split("\n").filter((line) => line.startsWith("data:")).map((line) => line.slice(5)).pop();
    return { session: response.headers.get("mcp-session-id"), result: JSON.parse(data).result };
  };
  (async () => {
    const init = await call({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "test", version: "0" } } });
    await fetch(server.url, { method: "POST", headers: { ...headers, ...(init.session ? { "mcp-session-id": init.session } : {}) }, body: JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) });
    const list = await call({ jsonrpc: "2.0", id: 2, method: "tools/list" }, init.session);
    const profiles = await call({ jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "list_profiles", arguments: {} } }, init.session);
    finish(list.result, profiles.result);
  })().catch((error) => { console.error(error); process.exit(1); });
' "$mcp_config") || fail "could not discover the PA Paseo tools or Buzz worker profile"
for tool in create_agent send_agent_prompt get_agent_status list_profiles list_providers list_models; do
  grep -qx "$tool" <<<"$tools" || fail "the PA lacks the Paseo tool $tool: $tools"
done
! grep -E '^(create_terminal|send_terminal_keys|start_workspace_script|create_workspace|create_schedule|create_heartbeat|run_schedule_once)$' <<<"$tools" ||
  fail "the PA has a Paseo tool that runs commands: $tools"

# A managed assistant launch must persist the real provider with the policy model.
docker exec -w /home/paseo/assistant "$NAME" paseo run --no-wait --json --provider buzz-assistant "route" >"$stubs/assistant-run.json" ||
  fail "could not launch Personal Assistant"
assistant_id=$(jq -er '.agentId' "$stubs/assistant-run.json")
docker exec "$NAME" paseo agent ls -g --json | jq -e --arg id "$assistant_id" 'any(.[]; .id == $id and .provider == "claude/sonnet")' >/dev/null ||
  fail "the assistant did not keep its native provider and owner model"
docker exec "$NAME" grep -qxF -- '--format json paseo work-accounts roster' /tmp/buzz.invocations ||
  fail "the assistant did not check the owner roster"

# Terminals are off for clients as well.
workspace=$(docker exec "$NAME" paseo workspace ls --json | jq -r '.[0].workspaceId // .[0].id // empty')
[ -n "$workspace" ] || fail "no workspace: $(docker exec "$NAME" paseo workspace ls --json)"
terminal=$(docker exec "$NAME" paseo terminal create --workspace "$workspace" --cwd /home/paseo/assistant --json 2>&1 || true)
grep -q TERMINAL_CREATE_FAILED <<<"$terminal" || fail "a terminal was created: $terminal"

# Secrets stay out of logs and out of the daemon environment.
logs=$(docker logs "$NAME" 2>&1)
! grep -qF "${SECRETS[@]}" <<<"$logs" || fail "a secret was logged"
! docker exec "$NAME" sh -c 'tr "\0" "\n" < /proc/1/environ' | grep -q '^PASEO_DAEMON_KEYPAIR=' ||
  fail "PASEO_DAEMON_KEYPAIR reached the daemon environment"
[ "$(docker exec "$NAME" stat -c %a /home/paseo/.paseo/daemon-keypair.json)" = 600 ] || fail "keypair file mode"
[ "$(docker exec "$NAME" stat -c %a /home/paseo/.paseo/config.json)" = 600 ] || fail "config file mode"
docker exec "$NAME" cat /home/paseo/.claude/settings.json | jq -e '.permissions.disableBypassPermissionsMode == "disable"' >/dev/null || fail "Claude bypass protection"
docker exec "$NAME" cat /home/paseo/.claude/settings.json |
  jq -e '[.permissions.deny[]] | (index("Read(//proc/**)") != null) and (index("Read(~/.paseo/**)") != null) and (index("Read(//run/**)") != null) and (index("Read(//var/run/**)") != null)' >/dev/null ||
  fail "Claude can read process environments, runtime secrets, or the pairing keypair"
docker exec "$NAME" cat /home/paseo/.paseo/config.json |
  jq -e '[.. | .allow? // empty | .[]] | (map(select(test("messages send|^Read$"))) | length) == 0' >/dev/null ||
  fail "posting or unrestricted reads are pre-approved"
docker exec "$NAME" node -e '
  const assert=require("node:assert/strict"),cp=require("node:child_process");
  const lookup=(requested)=>cp.spawnSync("git",["credential","fill"],{env:{...process.env,GIT_TERMINAL_PROMPT:"0"},input:`protocol=https\nhost=github.com\npath=${requested}\n\n`,encoding:"utf8",timeout:2000});
  const allowed=lookup("fixture/private.git");
  assert.equal(allowed.status,0);assert.ok(allowed.stdout.includes(`password=${process.env.GITHUB_READ_TOKEN}\n`));
  const unlisted=lookup("fixture/public.git");
  assert.equal(unlisted.status,0);assert.ok(unlisted.stdout.includes(`password=${process.env.GITHUB_READ_TOKEN}\n`));
  const refused=lookup("fixture/private.git/extra");assert.notEqual(refused.status,0);assert.equal(refused.stdout,"");
' || fail "packaged Git credential path binding"

# Nothing is written outside the tmpfs mounts.
[ "$(docker inspect -f '{{.HostConfig.ReadonlyRootfs}}' "$NAME")" = true ] || fail "root filesystem is writable"
changes=$(docker diff "$NAME")
[ -z "$changes" ] || fail "writes outside tmpfs: $changes"

# Native runtimes and analysis tools work; installers and toolchains are absent.
docker exec "$NAME" sh -c '
  set -eu
  for command in npm npx yarn corepack apt apt-get dpkg cargo rustc gcc cc make cmake pip pip3 gitleaks; do
    if command -v "$command" >/dev/null 2>&1; then echo "unexpected runtime tool: $command" >&2; exit 1; fi
  done
  for command in codex bwrap git node via jq python3 buzz-claude-signin sqlite3 xxd file tree unzip zstd less fdfind fd yq column hexdump; do
    command -v "$command" >/dev/null || { echo "missing runtime tool: $command" >&2; exit 1; }
  done
  [ "$(readlink /usr/local/bin/fd)" = /usr/bin/fdfind ]
  printf "%s\n" "{\"value\":42}" | jq -e ".value == 42" >/dev/null
  printf "value: 42\n" | yq -e ".value == 42" >/dev/null
  python3 -c "import json, sqlite3; assert json.loads(\"{\\\"value\\\":42}\")[\"value\"] == 42"
  [ "$(sqlite3 :memory: "select 42;")" = 42 ]
' || fail "runtime tool inventory"
docker exec "$NAME" /opt/agent-tools/op --version | grep -qx '2.34.0' || fail "op version"
if docker exec "$NAME" sh -c 'command -v op'; then fail "op exposed on global PATH"; fi
# Exercise the production wrapper with a synthetic via binary, without a vault.
cat >"$stubs/via-token-fixture" <<'SH'
#!/bin/sh
set -eu
[ "$(command -v op)" = /opt/agent-tools/op ]
[ "$1" = --config ]
[ "$2" = "${PASEO_CREDENTIALS_DIR:-$HOME/.config/paseo}/via.toml" ]
[ "${OP_SERVICE_ACCOUNT_TOKEN-unset}" = "$EXPECTED_DAEMON_TOKEN" ]
SH
chmod 0755 "$stubs/via-token-fixture"
docker run --rm "${HARDENED[@]}" \
  -v "$stubs/via-token-fixture:/opt/agent-tools/via:ro" \
  --entrypoint sh "$IMAGE" -eu -c '
    mkdir -p "$HOME/.config/paseo" "$HOME/.config/buzz-agent"
    printf %s sandbox-fixture > "$HOME/.config/buzz-agent/op-token"
    OP_SERVICE_ACCOUNT_TOKEN=inherited-fixture EXPECTED_DAEMON_TOKEN=unset via capabilities
    printf %s daemon-fixture > "$HOME/.config/paseo/op-token"
    OP_SERVICE_ACCOUNT_TOKEN=inherited-fixture EXPECTED_DAEMON_TOKEN=daemon-fixture via capabilities
    printf %s rotated-fixture > "$HOME/.config/paseo/op-token"
    EXPECTED_DAEMON_TOKEN=rotated-fixture via capabilities
    : > "$HOME/.config/paseo/op-token"
    if EXPECTED_DAEMON_TOKEN=unset via capabilities; then exit 1; fi
    rm "$HOME/.config/paseo/op-token"
    EXPECTED_DAEMON_TOKEN=unset via capabilities
    # A mounted credentials directory replaces the home-volume files.
    mkdir -p /tmp/credentials
    printf %s mounted-fixture > /tmp/credentials/op-token
    PASEO_CREDENTIALS_DIR=/tmp/credentials EXPECTED_DAEMON_TOKEN=mounted-fixture via capabilities
    rm /tmp/credentials/op-token
    PASEO_CREDENTIALS_DIR=/tmp/credentials EXPECTED_DAEMON_TOKEN=unset via capabilities
  ' || fail "daemon vault token isolation and rotation"
# Packaging does not enroll services or inherit the Sandbox profile.
docker exec "$NAME" via version | grep -qx 'via 0.6.1' || fail "via version"
# Competing profiles must not become daemon enrollment through a fallback.
docker exec "$NAME" node -e '
  const fs = require("node:fs");
  for (const [directory, service] of [["via", "default-fixture"], ["buzz-agent", "sandbox-fixture"]]) {
    const base = `/home/paseo/.config/${directory}`;
    fs.mkdirSync(base, { recursive: true });
    const filename = directory === "via" ? "config.toml" : "via.toml";
    fs.writeFileSync(`${base}/${filename}`, `version = 1
[providers.fixture]
type = "1password"
[services.${service}]
provider = "fixture"
[services.${service}.commands.api]
mode = "rest"
base_url = "http://127.0.0.1:1"
`, { mode: 0o600 });
  }
' || fail "competing via profiles"
if docker exec -e VIA_CONFIG=/home/paseo/.config/buzz-agent/via.toml "$NAME" via capabilities >"$stubs/via-output" 2>&1; then
  fail "via unexpectedly worked without daemon enrollment"
fi
grep -qF '/home/paseo/.config/paseo/via.toml' "$stubs/via-output" || fail "via profile path"
if grep -qE 'default-fixture|sandbox-fixture' "$stubs/via-output"; then
  fail "via exposed a competing profile"
fi
docker exec "$NAME" rm /home/paseo/.config/via/config.toml /home/paseo/.config/buzz-agent/via.toml
# Only a daemon-specific, synthetic profile enables discovery. No vault is used.
docker exec "$NAME" node -e '
  const fs = require("node:fs");
  fs.mkdirSync("/home/paseo/.config/paseo", { recursive: true });
  fs.writeFileSync("/home/paseo/.config/paseo/via.toml", `version = 1
[providers.fixture]
type = "1password"
[services.fixture]
provider = "fixture"
[services.fixture.commands.api]
mode = "rest"
base_url = "http://127.0.0.1:1"
`, { mode: 0o600 });
' || fail "synthetic daemon via profile"
docker exec "$NAME" via capabilities | grep -q 'fixture' || fail "daemon via discovery"
docker exec "$NAME" rm /home/paseo/.config/paseo/via.toml

docker exec "$NAME" node -e '
  const fs = require("node:fs");
  const config = JSON.parse(fs.readFileSync("/home/paseo/.paseo/config.json"));
  if (config.daemon.terminalProfiles || !config.agents.providers.codex.enabled) process.exit(1);
  const codex = config.agents.providers.codex;
  const approval = codex.options.approval_policy?.granular;
  if (approval?.sandbox_approval !== false || approval?.request_permissions !== false ||
      approval?.mcp_elicitations !== true || codex.options.sandbox_mode !== "read-only") process.exit(1);
  if (codex.options.web_search !== "live") process.exit(1);
  if (codex.env.CLAUDE_CODE_OAUTH_TOKEN !== "" || config.agents.providers.claude.env.CODEX_ACCESS_TOKEN !== "") process.exit(1);
  const claudeDefaults = JSON.parse(fs.readFileSync("/etc/claude-code/managed-settings.json"));
  if (claudeDefaults.effortLevel !== "medium") process.exit(1);
  const grokReq = fs.readFileSync("/etc/grok/requirements.toml", "utf8");
  for (const line of ["telemetry = false", "trace_upload = false", "error_reporting = false", "enabled = false"]) {
    if (!grokReq.includes(line)) process.exit(1);
  }
  const { execFileSync } = require("node:child_process");
  const inspectOut = execFileSync("/usr/local/bin/grok", ["inspect", "--json"], {
    env: { HOME: "/tmp", GROK_HOME: "/tmp/.grok-inspect-test", PATH: "/usr/local/bin:/usr/bin:/bin" },
    encoding: "utf8",
  });
  for (const [k, v] of Object.entries({
    DISABLE_TELEMETRY: "1",
    DISABLE_ERROR_REPORTING: "1",
    GROK_TELEMETRY_ENABLED: "false",
    GROK_TELEMETRY_TRACE_UPLOAD: "false",
    GROK_TELEMETRY_MIXPANEL_ENABLED: "false",
    GROK_DISABLE_EXPERIMENTS: "1",
  })) {
    if (process.env[k] !== v) process.exit(1);
  }
  const layers = JSON.parse(inspectOut)?.configSources?.layers || [];
  if (!layers.some((l) => l.role === "system-requirements" && l.path === "/etc/grok/requirements.toml")) process.exit(1);
  const allow = config.agents.providers.claude.options.settings.permissions.allow;
  for (const tool of ["WebFetch", "WebSearch", "mcp__buzz__buzz_read", "mcp__buzz__buzz_write"]) if (!allow.includes(tool)) process.exit(1);
  if (allow.includes("Bash(buzz:*)") || allow.some((rule) => /workflows (create|update|trigger)/.test(rule))) process.exit(1);
  for (const verb of ["list", "delete"]) if (!allow.includes(`Bash(buzz workflows ${verb}:*)`)) process.exit(1);
  const models = config.agents.providers.brokkr.models;
  if (models?.length !== 1 || models[0].isDefault !== true || models[0].label !== "Brokkr") process.exit(1);
  // Memory reads run unprompted; every memory write needs approval.
  for (const verb of ["ls", "get", "hash"]) if (!allow.includes(`Bash(buzz mem ${verb}:*)`)) process.exit(1);
  if (allow.some((rule) => /mem (set|patch|rm)/.test(rule))) process.exit(1);
' || fail "native assistant policy, remote model selection, or memory allowlist is wrong"

# The bundled plugin compiles and starts in the unmodified daemon.
docker exec "$NAME" paseo plugin ls --json >"$stubs/plugins.json"
jq -e 'any(.[]; .id == "buzz-recorder" and .status == "running")' "$stubs/plugins.json" >/dev/null || fail "recorder plugin did not load"
jq -e 'any(.[]; .id == "buzz-profile" and .status == "running")' "$stubs/plugins.json" >/dev/null || fail "profile plugin did not load"
jq -e 'any(.[]; .id == "buzz-channels" and .status == "running")' "$stubs/plugins.json" >/dev/null || fail "channels plugin did not load"
jq -e 'any(.[]; .id == "buzz-setup" and .status == "running")' "$stubs/plugins.json" >/dev/null || fail "Ghost Kitchen Setup plugin did not load"
for _ in $(seq 1 20); do [ -s "$stubs/records/turn-profile" ] && break; sleep 0.5; done
grep -qx "Owner (Paseo)" "$stubs/records/turn-profile" || fail "gateway profile name was not published"
grep -qx -- "--gateway-for" "$stubs/records/turn-profile" || fail "gateway profile does not name its owner"
node "$(dirname "$0")/test-annotate-activity.mjs"
node "$(dirname "$0")/test-profile.mjs"
node "$(dirname "$0")/test-recorder.mjs"
BUZZ_RECORDER_TEST_PROVIDER=codex node "$(dirname "$0")/test-recorder.mjs"
BUZZ_RECORDER_TEST_PROVIDER=wa-abcdefghijklmnopqrstuvwxyz node "$(dirname "$0")/test-recorder.mjs"
node "$(dirname "$0")/test-github-owners.mjs"
node "$(dirname "$0")/test-code.mjs"
docker run --rm -i --entrypoint node "$IMAGE" --input-type=module - <"$(dirname "$0")/test-named-workspaces.mjs"
node "$(dirname "$0")/test-workspaces.mjs"
node "$(dirname "$0")/test-channels.mjs"
node "$(dirname "$0")/test-channel-agents.mjs"
node "$(dirname "$0")/test-progress.mjs"
node "$(dirname "$0")/test-thread-view.mjs"
node --test "$(dirname "$0")/test-thread-status.mjs" "$(dirname "$0")/test-question-choices.mjs"
node --test "$(dirname "$0")/test-workspace-create.mjs"
node --test "$(dirname "$0")/test-workspace-roster.mjs"
node "$(dirname "$0")/test-threads.mjs"
node --test "$(dirname "$0")/test-thread-watch.mjs"
node "$(dirname "$0")/test-speakers.mjs"
node "$(dirname "$0")/test-downloads.mjs"
node "$(dirname "$0")/test-linked-runs.mjs"
node "$(dirname "$0")/test-linked-decisions.mjs"
node "$(dirname "$0")/test-linked-contract.mjs"
node "$(dirname "$0")/test-status.mjs"

# The plugin gates an older CLI; a supported CLI must expose both commands.
if docker run --rm --entrypoint buzz "$IMAGE" paseo inbox --help > "$stubs/inbox-help" 2>/dev/null; then
  grep -q -- '--watch' "$stubs/inbox-help"
  docker run --rm --entrypoint buzz "$IMAGE" paseo inbox read --help >/dev/null
  docker run --rm --entrypoint buzz "$IMAGE" paseo speakers --help | grep -- '--event' >/dev/null
  docker run --rm --entrypoint buzz "$IMAGE" paseo thread-control --help | grep -- '--action' >/dev/null
fi
node "$(dirname "$0")/test-inbox.mjs"
node --test "$(dirname "$0")/test-catchup-board.mjs"
node "$(dirname "$0")/test-previews.mjs"
node "$(dirname "$0")/test-handoffs.mjs"
node --test "$(dirname "$0")/test-lific-intake.mjs"
node --test "$(dirname "$0")/test-memory-tools.mjs"
node "$(dirname "$0")/test-delegated-watch.mjs"
node --test "$(dirname "$0")/test-swarm-watch.mjs"
node --test "$(dirname "$0")/test-shared-chats.mjs"
node "$(dirname "$0")/test-agents-watch.mjs"
node "$(dirname "$0")/test-native-profiles.mjs"
node "$(dirname "$0")/test-native-profile-startup.mjs"
docker run --rm --network none --tmpfs /tmp \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/profile-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/profile-tests/test-native-profile-store.mjs
node "$(dirname "$0")/test-managed-config.mjs"
node --test "$(dirname "$0")/test-assistant-routing.mjs"
docker run --rm --network none --entrypoint node "$IMAGE" --input-type=module -e \
  'await import("/usr/local/lib/paseo-buzz/assistant-routing.mjs"); await import("/usr/local/lib/paseo-buzz/assistant-continuation.mjs");'
docker run --rm "${HARDENED[@]}" -e TMPDIR=/test-work \
  -v "$stubs/records:/test-work" \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/assistant-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/assistant-tests/test-assistant-storage.mjs /usr/local/lib/node_modules/@getpaseo/server
docker run --rm "${HARDENED[@]}" -e TMPDIR=/test-work \
  -v "$stubs/records:/test-work" \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/assistant-tests:ro" --entrypoint node "$IMAGE" \
  /tmp/assistant-tests/test-assistant-continuation-daemon.mjs /usr/local/lib/node_modules/@getpaseo/server
node "$(dirname "$0")/test-work-accounts.mjs"
docker run --rm --network none --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges \
  -v "$(cd "$(dirname "$0")" && pwd):/tmp/shared-tests:ro" --entrypoint node "$IMAGE" /tmp/shared-tests/test-shared-login.mjs
docker run --rm --network none --entrypoint node "$IMAGE" --input-type=module -e \
  'await import("/usr/local/lib/paseo-buzz/shared-login.mjs")'
node "$(dirname "$0")/test-restore.mjs"
node "$(dirname "$0")/test-code-git.mjs"
# The fake Git executable needs an owned executable bind: /tmp stays noexec.
docker run --rm "${HARDENED[@]}" --entrypoint node -e PASEO_CODE_HELPER=/usr/local/bin/paseo-code -e TMPDIR=/test-work \
  -v "$stubs/records:/test-work" -v "$(cd "$(dirname "$0")" && pwd)/test-code.mjs:/test-code.mjs:ro" "$IMAGE" /test-code.mjs
docker run --rm "${HARDENED[@]}" --entrypoint node -e PASEO_CODE_HELPER=/usr/local/bin/paseo-code \
  -v "$(cd "$(dirname "$0")" && pwd)/test-code-git.mjs:/test-code-git.mjs:ro" "$IMAGE" /test-code-git.mjs

# Opt-in plugin providers (BUZZ_PASEO_PLUGIN_PROVIDERS=1): config.json holds
# only an override for buzz-threads, so only the buzz-channels plugin can
# provide it. The plugin's thread-view transformer is the only path that
# sends `_meta.buzz.threadItems` in session/new; a config.json entry never does.
touch "$stubs/records/fake-acp"
docker run -d --name "$NAME-plugin-threads" "${HARDENED[@]}" "${BASE_ENV[@]}" -e BUZZ_PASEO_PLUGIN_PROVIDERS=1 \
  -v "$stubs:/tmp/stubs:ro" -v "$stubs/records:/tmp/records" -e PATH="$STUB_PATH" -e RECORD_TEST_OUTPUT=/tmp/records/plugin-turn "$IMAGE" >/dev/null
plugin_status=$(wait_running "$NAME-plugin-threads")
docker exec "$NAME-plugin-threads" cat /home/paseo/.paseo/config.json |
  jq -e '.agents.providers["buzz-threads"] | (has("extends") or has("command")) | not' >/dev/null ||
  fail "opt-in config.json: buzz-threads is not an override: $(docker exec "$NAME-plugin-threads" cat /home/paseo/.paseo/config.json | jq -c '.agents.providers["buzz-threads"]')"
plugins_ready=false
for _ in $(seq 30); do
  docker exec "$NAME-plugin-threads" paseo plugin ls --json | jq -e 'any(.[]; .id == "buzz-channels" and .status == "running")' >/dev/null &&
    docker exec "$NAME-plugin-threads" paseo status --json | jq -e 'any(.providers[]; .provider == "buzz-threads")' >/dev/null &&
    { plugins_ready=true; break; }
  sleep 1
done
[ "$plugins_ready" = true ] || {
  docker exec "$NAME-plugin-threads" paseo plugin ls --json || true
  docker logs --tail 200 "$NAME-plugin-threads" || true
  fail "opt-in: buzz-channels is not running or buzz-threads is missing: $plugin_status"
}
plugin_run_status=0
docker exec -w /home/paseo/assistant "$NAME-plugin-threads" paseo run --no-wait --json --provider buzz-threads "hello" \
  >"$stubs/plugin-run.stdout" 2>"$stubs/plugin-run.stderr" || plugin_run_status=$?
printf 'Opt-in paseo run exit: %s\nstdout:\n' "$plugin_run_status"
cat "$stubs/plugin-run.stdout"
printf 'stderr:\n'
cat "$stubs/plugin-run.stderr"
plugin_session=""
for _ in $(seq 30); do
  # Catalog discovery also opens a session, without _meta, so look for the
  # spawn whose session/new carries the plugin transformer's request.
  plugin_session=$(docker exec "$NAME-plugin-threads" sh -c 'for d in /tmp/buzz-spawns/*; do grep -qx -- --threads "$d/args" 2>/dev/null && grep -qF "\"threadItems\":true" "$d/session-new.json" 2>/dev/null && { echo "$d"; break; }; done' || true)
  [ -n "$plugin_session" ] && break
  sleep 1
done
[ -n "$plugin_session" ] || {
  cat "$stubs/plugin-run.stdout" "$stubs/plugin-run.stderr"
  docker exec "$NAME-plugin-threads" sh -c 'cat /tmp/buzz.invocations; for d in /tmp/buzz-spawns/*; do echo "$d: $(paste -sd" " "$d/args") $(cat "$d/session-new.json" 2>/dev/null)"; done' || true
  docker logs --tail 200 "$NAME-plugin-threads" || true
  fail "opt-in: no buzz-threads session opened through the plugin provider (paseo run exit $plugin_run_status)"
}
[ "$plugin_run_status" = 0 ] || {
  docker exec "$NAME-plugin-threads" paseo provider ls --json | jq 'map(select(.provider == "buzz-threads"))' || true
  docker exec "$NAME-plugin-threads" paseo agent ls -g --json || true
  docker logs --tail 200 "$NAME-plugin-threads" || true
  fail "opt-in paseo run failed: $plugin_run_status"
}
[ "$(docker exec "$NAME-plugin-threads" cat "$plugin_session/args" | paste -sd' ')" = "acp-bridge --threads --owner $OWNER" ] ||
  fail "opt-in bridge command: $(docker exec "$NAME-plugin-threads" cat "$plugin_session/args")"
docker exec "$NAME-plugin-threads" cat "$plugin_session/session-new.json" | jq -e '._meta.buzz.threadItems == true' >/dev/null ||
  fail "opt-in session was not opened by the plugin's provider: $(docker exec "$NAME-plugin-threads" cat "$plugin_session/session-new.json")"
! docker exec "$NAME-plugin-threads" cat "$plugin_session/env" |
  grep -Eq "^(PASEO_PASSWORD|CLAUDE_CODE_OAUTH_TOKEN|CODEX_ACCESS_TOKEN|GITHUB_READ_TOKEN|GH_TOKEN|github_read_token|PASEO_DAEMON_KEYPAIR)=.+" ||
  fail "opt-in bridge kept a daemon secret"
docker rm -f "$NAME-plugin-threads" >/dev/null
rm "$stubs/records/fake-acp"

docker stats --no-stream --format '  {{.MemUsage}} container memory' "$NAME"
# Test the packaged scrubber, including opaque credentials and public IDs.
docker exec "$NAME" node --input-type=module -e '
  import assert from "node:assert/strict";
  import { scrub } from "/opt/paseo-buzz/recorder/server/recorder.mjs";
  const pubkey = "a1".repeat(32);
  assert.equal(scrub(pubkey, {}), pubkey);
  for (const label of ["private_key", "secret", "token"]) assert.match(scrub(JSON.stringify({ [label]: pubkey }), {}), /omitted/);
  const publicFields = JSON.stringify({ pubkey, event_id: pubkey });
  assert.equal(scrub(publicFields, {}), publicFields);
  assert.match(scrub(Buffer.alloc(32, 0x87).toString("base64"), {}), /omitted/);
' || fail "packaged scrubber"

# A real SIGTERM reaches the plugin while a durable intent remains. The
# publisher must acknowledge it before the daemon exits within the grace.
docker exec "$NAME" node -e '
  const fs = require("node:fs");
  fs.mkdirSync("/home/paseo/.paseo/buzz-recording", { recursive: true });
  const id = "e".repeat(64);
  fs.writeFileSync(`/home/paseo/.paseo/buzz-recording/${id}.json`, JSON.stringify({ version: 2, id, session: id, order: 1, next: 0,
    messages: [{ content: "final shutdown turn", seqEnd: 1, role: "developer", part: 1, parts: 1, entry: id,
      metadata: { session: id, entry: id, role: "developer", part: 1, parts: 1, sequence: 1, created_at: 100 } }] }));
'
# Recording was enabled at startup through this test-specific channel.
started=$(monotonic_ms)
docker stop --time 30 "$NAME" >/dev/null
elapsed=$(( $(monotonic_ms) - started ))
[ "$elapsed" -lt 25000 ] || fail "shutdown exceeded the recorder grace budget (${elapsed}ms)"
grep -qx "final shutdown turn" "$stubs/records/turn" || fail "SIGTERM did not flush the durable turn"
docker rm "$NAME" >/dev/null

# A slow publisher cannot outlive upstream's plugin shutdown window. Keep
# this test's home on an owned bind so the unacknowledged intent is inspectable.
docker run -d --name "$NAME-shutdown-slow" "${HARDENED[@]}" "${BASE_ENV[@]}" \
  -e BUZZ_PASEO_RECORD_CHANNEL="$CHANNEL" -e PASEO_HOME=/tmp/records/slow-home \
  -v "$stubs:/tmp/stubs:ro" -v "$stubs/records:/tmp/records" -e PATH="$STUB_PATH" \
  -e RECORD_TEST_OUTPUT=/tmp/records/slow-ack -e RECORD_TEST_DELAY=5 "$IMAGE" >/dev/null
wait_running "$NAME-shutdown-slow" >/dev/null
docker exec "$NAME-shutdown-slow" paseo plugin ls --json | jq -e 'any(.[]; .id == "buzz-recorder" and .status == "running")' >/dev/null || fail "slow-case plugin not loaded"
docker exec "$NAME-shutdown-slow" node -e '
  const fs = require("node:fs"); const id = "d".repeat(64);
  const directory = `${process.env.PASEO_HOME}/buzz-recording`;
  fs.mkdirSync(directory, { recursive: true });
  fs.writeFileSync(`${directory}/${id}.json`, JSON.stringify({ version: 2, id, session: id, order: 1, next: 0,
    messages: [{ content: "unacknowledged slow turn", seqEnd: 1, role: "developer", part: 1, parts: 1, entry: id,
      metadata: { session: id, entry: id, role: "developer", part: 1, parts: 1, sequence: 1, created_at: 100 } }] }));
'
started=$(monotonic_ms)
docker stop --time 10 "$NAME-shutdown-slow" >/dev/null
elapsed=$(( $(monotonic_ms) - started ))
[ "$elapsed" -lt 8000 ] || fail "slow publisher exceeded bounded shutdown (${elapsed}ms)"
[ ! -e "$stubs/records/slow-ack" ] || fail "slow publisher survived shutdown"
docker run --rm --network none --user 0:0 --entrypoint sh -v "$stubs/records:/records:ro" "$IMAGE" \
  -c 'test -f /records/slow-home/buzz-recording/dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd.json' || fail "slow publisher lost unacknowledged intent"
docker rm "$NAME-shutdown-slow" >/dev/null

# A daemon killed without shutdown leaves its lock in the persistent home. The
# next container shares the boot ID and reuses low PIDs, so a lock naming
# PID 1 looks alive to upstream. Startup must clear it instead of refusing.
docker run --rm --network none --user 1000:1000 --entrypoint node -v "$stubs/records:/records" "$IMAGE" -e '
  const fs = require("node:fs");
  fs.mkdirSync("/records/stale-lock-home", { recursive: true, mode: 0o700 });
  fs.writeFileSync("/records/stale-lock-home/paseo.pid", JSON.stringify({
    pid: 1, startedAt: new Date().toISOString(), hostname: "stale", uid: 1000, listen: "127.0.0.1:6767",
    heartbeat: true, bootId: fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim(),
  }));
'
docker run -d --name "$NAME-stale-lock" "${HARDENED[@]}" "${BASE_ENV[@]}" -e PASEO_HOME=/tmp/records/stale-lock-home \
  -v "$stubs/records:/tmp/records" "$IMAGE" >/dev/null
wait_running "$NAME-stale-lock" >/dev/null
docker rm -f "$NAME-stale-lock" >/dev/null

# Fresh home, same synthetic Secret: pairing identity must remain unchanged.
# Keep workspace discovery offline, as in the first container. Without the
# stub, --network none makes the workspace read fail and intentionally leaves
# all project registration untouched, so restore cannot become ready.
docker run -d --name "$NAME-replacement" "${HARDENED[@]}" "${ENV[@]}" \
  -v "$stubs:/tmp/stubs:ro" -v "$stubs/records:/tmp/records" -e PATH="$STUB_PATH" \
  -e RECORD_TEST_OUTPUT=/tmp/records/replacement "$IMAGE" >/dev/null
replacement_status=$(wait_running "$NAME-replacement")
[ "$(jq -r .serverId <<<"$replacement_status")" = srv_paseodaemontest ] || fail "replacement server identity changed"
# The bridge stub fails; restore schedules a retry and the daemon stays up.
restored "$NAME-replacement"
replacement_offer=$(docker exec "$NAME-replacement" paseo daemon pair --json | jq -r .url | sed 's/.*#offer=//')
docker exec "$NAME-replacement" node -e '
  const offer = JSON.parse(Buffer.from(process.argv[1], "base64url").toString());
  if (offer.daemonPublicKeyB64 !== process.argv[2]) process.exit(1);
' "$replacement_offer" "$PUBLIC_KEY" || fail "replacement pairing key changed"
printf 'PASS: Paseo daemon image contract (%s)\n' "$IMAGE"
