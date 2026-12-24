#!/bin/sh
# Only the controller depends on agent enrollment. Keep daemon startup independent.
set -eu
(unset GITHUB_READ_TOKEN GH_TOKEN GITHUB_TOKEN github_read_token GITHUB_READ_TOKEN_FILE; node /usr/local/lib/paseo-buzz/check-order-up-agents.mjs)
# The hosted controller uses its rotating App grant for both Git and the API.
# Preserve the original helper for deployments without a projected reader.
export GIT_CONFIG_COUNT=8
export GIT_CONFIG_KEY_0='credential.https://github.com.helper' GIT_CONFIG_VALUE_0=''
export GIT_CONFIG_KEY_1='credential.https://github.com.helper' GIT_CONFIG_VALUE_1='!/usr/local/bin/paseo-code credential'
if [ "${GITHUB_READ_TOKEN_FILE+x}" = x ]; then
  unset GITHUB_READ_TOKEN GH_TOKEN GITHUB_TOKEN
  export GIT_CONFIG_VALUE_1='!/usr/local/bin/paseo-code order-up-credential'
else
  # This controller accepts one bearer credential for all requests.
  case "${GITHUB_READ_TOKEN:-}" in
    '{'*)
      unset GH_TOKEN GITHUB_TOKEN
      GITHUB_READ_TOKEN=$(node -e '
        try {
          const token = JSON.parse(process.env.GITHUB_READ_TOKEN)[""];
          if (token !== undefined) {
            if (typeof token !== "string" || !/^github_pat_[A-Za-z0-9_]+$/.test(token)) process.exit(64);
            process.stdout.write(token);
          }
        } catch { process.exit(64); }
      ')
      if [ -z "$GITHUB_READ_TOKEN" ]; then unset GITHUB_READ_TOKEN; fi ;;
  esac
fi
export GIT_CONFIG_KEY_2='credential.https://github.com.useHttpPath' GIT_CONFIG_VALUE_2='true'
export GIT_CONFIG_KEY_3='core.hooksPath' GIT_CONFIG_VALUE_3='/opt/paseo-buzz/no-hooks'
export GIT_CONFIG_KEY_4='protocol.allow' GIT_CONFIG_VALUE_4='never'
export GIT_CONFIG_KEY_5='protocol.https.allow' GIT_CONFIG_VALUE_5='always'
export GIT_CONFIG_KEY_6='fetch.recurseSubmodules' GIT_CONFIG_VALUE_6='false'
export GIT_CONFIG_KEY_7='http.https://github.com.followRedirects' GIT_CONFIG_VALUE_7='false'
export GIT_TERMINAL_PROMPT=0
exec /usr/local/bin/order-up-server "$@"
