#!/usr/bin/env bash
# Prove the walkthrough-video toolchain works offline as the agent user with an
# empty HOME, like the provider volume: use the pre-baked Playwright + Chromium
# without downloading a browser, capture a page, narrate one line with Piper,
# and mux an MP4.
set -euo pipefail
IMAGE="${1:-buzz-agent:local}"
# Use the same pinned profile generator as the agent node installer.
profile=$(mktemp -d)
trap 'rm -rf "$profile"' EXIT
docker run --rm --network none --entrypoint cat "$IMAGE" /opt/playwright/seccomp/seccomp.json > "$profile/seccomp.json"
docker run --rm --init --network none --cap-drop ALL --security-opt no-new-privileges \
  --security-opt "seccomp=$profile/seccomp.json" --shm-size=512m \
  --tmpfs /home/agent:uid=10001,gid=10001,mode=0700,exec \
  --entrypoint /bin/bash "$IMAGE" -ceu '
    work=$(mktemp -d)
    cd "$work"
    test "$PLAYWRIGHT_BROWSERS_PATH" = /opt/playwright-browsers
    test "$(playwright --version)" = "Version 1.66.1"
    # Mirror frontend-turbo scripts/dev-setup.sh in a disposable HOME.
    mkdir -p "$HOME/.pki/nssdb"
    certutil -N -d "sql:$HOME/.pki/nssdb" --empty-password
    export TRUST_STORES=nss
    mkcert -cert-file localhost.crt -key-file localhost.key localhost 127.0.0.1 ::1
    if buzz-browser-check . >untrusted.log 2>&1; then
      echo "Chromium accepted an untrusted CA" >&2
      exit 1
    fi
    grep -q ERR_CERT_AUTHORITY_INVALID untrusted.log || { cat untrusted.log >&2; exit 1; }
    mkcert -install
    buzz-browser-check . frame.png
    env -u PLAYWRIGHT_BROWSERS_PATH buzz-browser-check .
    PLAYWRIGHT_BROWSERS_PATH=/tmp/spoofed-browsers buzz-browser-check .
    echo "This is a walkthrough narration check." \
      | "$WALKTHROUGH_CACHE/venv/bin/piper" \
          -m "$WALKTHROUGH_CACHE/voices/en_US-lessac-medium.onnx" -f line.wav
    ffmpeg -loglevel error -loop 1 -i frame.png -i line.wav \
      -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest check.mp4
    ffprobe -v error -show_entries stream=codec_type -of csv=p=0 check.mp4 | sort | tr "\n" " " \
      | grep -qx "audio video "
  '
printf 'PASS: walkthrough-video toolchain (%s)\n' "$IMAGE"
