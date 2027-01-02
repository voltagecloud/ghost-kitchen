#!/usr/bin/env bash
# No account sign-in or model requests: prove the packaged adapters initialize
# through the real Buzz harness against an empty, container-local HOME.
set -euo pipefail
IMAGE="${1:-buzz-agent:local}"
HERE="$(cd "$(dirname "$0")" && pwd)"
python3 -I "$HERE/test-github-owners.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-gh-targets.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-gh-default.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-gh-flags.py"
python3 "$HERE/test-silverbullet.py"
python3 -I "$HERE/test-claude-signin.py"
python3 -I "$HERE/test-tool-isolation.py"
python3 -I "$HERE/test-fast-compile.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git.py"
docker run --rm -i --network none --user 0:0 --tmpfs /run --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git-bridge.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git-source.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git-workflow.py"
# Verify the installed buzz-job-git can load the packaged workflow_publisher.py
# helper under isolated Python (-I) with no network, credentials, or publishing.
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - <<'PY'
import runpy
from pathlib import Path

job_git_path = Path("/usr/local/bin/buzz-job-git")
helper_path = Path("/usr/local/bin/workflow_publisher.py")
assert job_git_path.is_file(), f"missing {job_git_path}"
assert helper_path.is_file(), f"missing {helper_path}"
lib = runpy.run_path(str(job_git_path))
wp = lib["_load_workflow_publisher"]()
assert Path(wp.__file__).resolve() == helper_path.resolve(), wp.__file__
assert wp.PURPOSE_V2 == "buzz:workflow-draft:v2"
assert callable(wp.validate_v2_authorization)
assert callable(wp.TrustedWorkflowPublisher)
PY
python3 -I "$HERE/test-workflow-proposals.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git-parent-pr.py"
docker run --rm -i --network none --entrypoint python3 "$IMAGE" -I - < "$HERE/test-job-git-reliability.py"
# The image deliberately lacks the installer. Mount the two checked-in files read-only at a test
# location, run by path as the nonroot user, and require the packaged buzz-job-git.
docker run --rm --network none --user 10001:10001 \
  -v "$HERE/test-job-git-tooling.py:/opt/test/test-job-git-tooling.py:ro" \
  -v "$HERE/terraform-helm.sh:/opt/test/terraform-helm.sh:ro" \
  -e REQUIRE_PACKAGED_JOB_GIT=1 -e TERRAFORM_HELM_INSTALLER=/opt/test/terraform-helm.sh \
  --entrypoint python3 "$IMAGE" -I /opt/test/test-job-git-tooling.py
python3 -I "$HERE/test-terraform-helm.py"
python3 -I "$HERE/test-codex-worker.py"
# check-bwrap.sh must reject a setuid Bubblewrap and accept the same file without it.
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
printf '#!/bin/sh\necho "bubblewrap 0.12.0"\n' > "$fixture/bwrap"
chmod 0755 "$fixture/bwrap"
bash "$HERE/check-bwrap.sh" "$fixture/bwrap"
chmod 4755 "$fixture/bwrap"
test -u "$fixture/bwrap"
if bash "$HERE/check-bwrap.sh" "$fixture/bwrap"; then
  echo "check-bwrap.sh accepted a setuid fixture" >&2
  exit 1
fi
docker run --rm -v "$HERE/check-bwrap.sh:/tmp/check-bwrap.sh:ro" \
  --entrypoint /bin/bash "$IMAGE" -ceu '
  test "$(id -u)" = 10001
  test "$(id -g)" = 10001
  test "$HOME" = /home/agent
  test "$(pwd)" = /home/agent
  for binary in buzz-acp buzz-dev-mcp buzz-lific-mcp buzz-tools-bridge buzz-tools-shell buzz-tools-probe buzz-tools-selfcheck codex-acp claude-agent-acp codex claude kubectl buzz-subagent buzz-agent-review buzz-claude-signin buzz-seed-cargo mold; do
    command -v "$binary" >/dev/null
  done
  mold --version >/dev/null
  test -r /etc/buzz-agent/remote-base.md
  test -r /etc/grok/requirements.toml
  test "${DISABLE_TELEMETRY:-}" = 1
  test "${DISABLE_ERROR_REPORTING:-}" = 1
  test "${GROK_TELEMETRY_ENABLED:-}" = false
  test "${GROK_TELEMETRY_TRACE_UPLOAD:-}" = false
  test "${GROK_TELEMETRY_MIXPANEL_ENABLED:-}" = false
  test "${GROK_DISABLE_EXPERIMENTS:-}" = 1
  python3 - <<"PY"
import json, subprocess, tempfile
from pathlib import Path

settings = json.loads(Path("/etc/claude-code/managed-settings.json").read_text())
assert "Read(//var/lib/buzz/claude-account/.credentials.json)" in settings["permissions"]["deny"]
assert settings["attribution"]["commit"] == ""
assert settings["attribution"]["pr"] == ""

grok_req = Path("/etc/grok/requirements.toml").read_text()
for expected in ("telemetry = false", "trace_upload = false", "error_reporting = false", "enabled = false"):
    assert expected in grok_req, grok_req
with tempfile.TemporaryDirectory() as tmp:
    out = subprocess.check_output(
        ["grok", "inspect", "--json"],
        env={"HOME": tmp, "GROK_HOME": f"{tmp}/.grok", "PATH": "/usr/local/bin:/usr/bin:/bin"},
        text=True,
    )
    layers = json.loads(out)["configSources"]["layers"]
    assert any(l.get("role") == "system-requirements" and l.get("path") == "/etc/grok/requirements.toml" for l in layers), layers
PY
  test -r /etc/buzz-agent/buzz-reference.md
  test "$(wc -c < /etc/buzz-agent/remote-base.md)" -lt 4096
  test -x /usr/local/libexec/buzz-silverbullet
  /usr/local/libexec/buzz-silverbullet --help >/dev/null
  (
    # CLI invocations must ignore the invalid MCP environment and absent bridge.
    export BUZZ_ACP_MCP_ENV_FILE=/dev/null BUZZ_TOOLS_SOCKET=/tmp/absent.sock
    version=$(ghost-kitchen --version)
    [[ $version == "ghost-kitchen "[0-9]* ]]
    legacy=$(buzz --version)
    test "$legacy" = "$version"
    for name in ghost-kitchen buzz; do
      test "$(readlink "$(command -v "$name")")" = sprig
      help=$("$name" --help)
      [[ $help == *"Usage: $name "* ]]
      "$name" knowledge --help >/dev/null
      status=0
      error=$("$name" --invalid-option 2>&1) || status=$?
      test "$status" = 1
      [[ $error == *"user_error"* ]]
    done
  )
  buzz-subagent review --help >/dev/null
  buzz-subagent job status --help >/dev/null
  test "$(codex --version)" = "codex-cli 0.177.4"
  test "$(claude --version)" = "2.1.357 (Claude Code)"
  test "$("$CLAUDE_CODE_EXECUTABLE" --version)" = "$(claude --version)"
  kubectl version --client
  # Build jobs isolate checkouts with Bubblewrap, which must not be setuid.
  bash /tmp/check-bwrap.sh /usr/bin/bwrap
  gh stack --help >/dev/null
  # op signs in with the profile token file, unless the caller passed a token.
  op --version >/dev/null
  mkdir -p "$HOME/.config/buzz-agent"
  printf ops_fixture > "$HOME/.config/buzz-agent/op-token"
  sed "s#^exec /opt/agent-tools/op #exec /usr/bin/env #" /usr/local/bin/op > /tmp/op-env
  sh /tmp/op-env | grep -qx OP_SERVICE_ACCOUNT_TOKEN=ops_fixture
  OP_SERVICE_ACCOUNT_TOKEN=caller sh /tmp/op-env | grep -qx OP_SERVICE_ACCOUNT_TOKEN=caller
  rm -r "$HOME/.config/buzz-agent" /tmp/op-env
  codex login --help | grep -q -- --device-auth
  claude setup-token --help >/dev/null
  # Startup appends the sub-agent guide to the harness instructions as this user.
  test -r /etc/buzz-agent/subagents.md
  test -r /etc/buzz-agent/cluster.md
  ! test -e /home/agent/.codex/auth.json
  ! test -e /home/agent/.claude/.credentials.json
  # Engineering skills (select-skills.sh): read-only, each with SKILL.md, none
  # of the excluded ones. Empty in pull request and local builds.
  test -r /opt/engineering-skills/REVISION
  ! test -w /opt/engineering-skills/skills
  for skill in /opt/engineering-skills/skills/*/; do
    [ -d "$skill" ] || continue
    test -r "$skill/SKILL.md"
  done
  ! test -e /opt/engineering-skills/skills/cli-demo-video
  # walkthrough-video and Playwright tools, outside HOME and read-only for the agent.
  ffmpeg -version >/dev/null
  test "$WALKTHROUGH_CACHE" = /opt/walkthrough-video
  test -x "$WALKTHROUGH_CACHE/venv/bin/piper"
  ! test -w "$WALKTHROUGH_CACHE/voices"
  for voice in en_GB-alan-medium en_US-lessac-medium; do
    test -r "$WALKTHROUGH_CACHE/voices/$voice.onnx"
    test -r "$WALKTHROUGH_CACHE/voices/$voice.onnx.json"
  done
  test "$PLAYWRIGHT_BROWSERS_PATH" = /opt/playwright-browsers
  test "$(stat -c %U /opt/playwright)" = root
  test "$(stat -c %U /opt/playwright-browsers)" = root
  test ! -w /opt/playwright
  test ! -w /opt/playwright-browsers
  test "$(command -v playwright)" = /usr/local/bin/playwright
  test "$(playwright --version)" = "Version 1.66.1"
  node - <<"JS"
    const fs = require("fs");
    const { chromium } = require("/opt/playwright/node_modules/playwright");
    const bin = chromium.executablePath();
    if (!bin.startsWith("/opt/playwright-browsers/")) {
      throw new Error("unexpected chromium path: " + bin);
    }
    fs.accessSync(bin, fs.constants.X_OK);
JS
'
# Use only the enrolled profile and leave it unchanged.
docker run --rm --entrypoint sh \
  -v "$(cd "$(dirname "$0")/../../.." && pwd)/test-fixtures/paseo-via.toml:/tmp/enrolled.toml:ro" \
  "$IMAGE" -ceu '
    profile="$HOME/.config/buzz-agent/via.toml"
    mkdir -p "$(dirname "$profile")"
    cp /tmp/enrolled.toml "$profile"
    via capabilities > /tmp/capabilities
    grep -q "^fixture" /tmp/capabilities
    test "$(via config path)" = "$profile"
    cmp /tmp/enrolled.toml "$profile"
  '
# Published images must carry skills (the publish job sets REQUIRE_SKILLS=1).
if [ "${REQUIRE_SKILLS:-0}" = 1 ]; then
  docker run --rm --entrypoint /bin/sh "$IMAGE" -ceu '
    grep -qE "^[0-9a-f]{40}$" /opt/engineering-skills/REVISION
    ls /opt/engineering-skills/skills/*/SKILL.md >/dev/null
  '
fi
for adapter in codex-acp claude-agent-acp; do
  docker run --rm "$IMAGE" auth-methods --agent-command "$adapter" --agent-args '' --json
done
# Shadow HOME like the provider volume. Runtime installs must remain available.
docker run --rm --network none --tmpfs /home/agent:uid=10001,gid=10001,mode=0700 \
  --entrypoint /bin/bash "$IMAGE" -ceu '
    test -w "$HOME"
    codex --version >/dev/null
    claude --version >/dev/null
    command -v codex-acp claude-agent-acp buzz-dev-mcp playwright >/dev/null
    test "$(playwright --version)" = "Version 1.66.1"
    test "$PLAYWRIGHT_BROWSERS_PATH" = /opt/playwright-browsers
    node - <<"JS"
      const fs = require("fs");
      const { chromium } = require("/opt/playwright/node_modules/playwright");
      fs.accessSync(chromium.executablePath(), fs.constants.X_OK);
JS
  '
# The pinned Antigravity CLI: root-owned, so its updater cannot replace it,
# and its ACP server starts without an account or network.
docker run --rm --network none --tmpfs /home/agent:uid=10001,gid=10001,mode=0700 \
  -v "$(cd "$(dirname "$0")" && pwd)/test-agy-acp.py:/tmp/test-agy-acp.py:ro" \
  --entrypoint /bin/bash "$IMAGE" -ceu '
    test "$(stat -c %U:%a /usr/local/bin/agy)" = root:755
    ! test -w /usr/local/bin/agy
    python3 -B /tmp/test-agy-acp.py 1.6.5
  '
# rust-crap-score accepts exactly these versions. Collect real coverage and
# complexity for a one-function crate, offline, as the skill does.
docker run --rm --entrypoint /bin/bash "$IMAGE" -ceu '
  test "$(cargo llvm-cov --version)" = "cargo-llvm-cov 0.8.5"
  test "$(knots --version)" = "knots 1.16.0"
  rustup component list --installed | grep -q "^llvm-tools"
  cd "$(mktemp -d)"
  cargo new --quiet --vcs none --lib crap-smoke
  cd crap-smoke
  printf "%s\n" "pub fn magnitude(x: i32) -> i32 { if x > 0 { x } else { -x } }" \
    "#[test] fn negative() { assert_eq!(magnitude(-1), 1); }" > src/lib.rs
  cargo llvm-cov --offline --lcov --output-path lcov.info 2>/dev/null
  grep -q "^SF:.*src/lib.rs" lcov.info
  knots --recursive --language rust --count-anonymous-closures --format json src > knots.json
  python3 -c "import json; json.load(open(\"knots.json\"))"
'
python3 -B "$(dirname "$0")/test-capacity.py"
python3 -B "$(dirname "$0")/test-review-events.py"
python3 "$(dirname "$0")/test-review.py" "$IMAGE"
docker run --rm --network none -v "$(cd "$(dirname "$0")" && pwd)/test-gate-queue.py:/tmp/test-gate-queue.py:ro" \
  -e PYTHONPATH=/usr/local/bin --entrypoint python3 "$IMAGE" -B /tmp/test-gate-queue.py
# Build-job fixtures run in the image, so a job's sandbox PATH finds the
# packaged toolchain. Docker's default seccomp profile denies nested user
# namespaces, so the real Bubblewrap test skips here. That test is a separate
# gate on a worker (BUZZ_REQUIRE_ISOLATION_TEST=1).
docker run --rm -v "$(cd "$(dirname "$0")" && pwd):/src:ro" -w /src \
  --entrypoint python3 "$IMAGE" -B test-job.py
printf 'PASS: agent adapter packaging and unauthenticated ACP initialization (%s)\n' "$IMAGE"
