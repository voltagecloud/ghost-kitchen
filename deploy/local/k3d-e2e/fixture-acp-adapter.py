#!/usr/bin/env python3
"""Deterministic ACP adapter for live k3d E2E validation inside buzz-agent.

Runs inside the real `agent` container (UID 10001) spawned by `buzz-acp`.
On `session/prompt`, exercises:
1. Provider-side isolation & permission invariants (UID 10001, HOME=/home/agent-provider,
   credentials absent from shared /home/agent, preserved umask 002, RO /run/buzz-tools).
2. Cross-container tool execution via `/usr/local/bin/buzz-tools-shell` (UID 10002)
   verifying shared workspace read/write across UIDs and zero secret leakage.
3. Isolated `buzz-heavy` observation round-trip over `/run/buzz-tools-observations/submit.sock`.
"""
import json
import os
from pathlib import Path
import subprocess
import sys


def check(condition, detail):
    if not condition:
        raise AssertionError(detail)


def run_probes():
    results = {}

    # 1. Provider-side checks (UID 10001)
    uid = os.getuid()
    home = os.environ.get("HOME", "")
    check(uid == 10001, f"expected provider UID 10001, got {uid}")
    check(home == "/home/agent-provider", f"expected HOME=/home/agent-provider, got {home!r}")

    cur_umask = os.umask(0o022)
    os.umask(cur_umask)
    check(cur_umask == 0o002, f"expected preserved umask 002, got {oct(cur_umask)}")

    prov_cred = Path("/home/agent-provider/.config/buzz-agent")
    ws_cred = Path("/home/agent/.config/buzz-agent")
    check((prov_cred / "github-token").is_file(), "provider github-token missing under /home/agent-provider")
    check((prov_cred / "ssh-signing-key").is_file(), "provider ssh-signing-key missing under /home/agent-provider")
    check((prov_cred / "github-token").stat().st_mode & 0o777 == 0o600, "github-token mode must be 0600")
    check(not (ws_cred / "github-token").exists(), "github-token leaked into shared /home/agent/.config/buzz-agent")
    check(not (ws_cred / "ssh-signing-key").exists(), "ssh-signing-key leaked into shared /home/agent/.config/buzz-agent")

    # 1b. Verify idempotent private file rewrite (regression test for O_EXCL crash on re-bootstrap)
    sys.path.insert(0, "/usr/local/bin")
    import buzz_env
    probe_secret = prov_cred / "idempotency-probe"
    buzz_env.write_private_file(probe_secret, "first\n")
    buzz_env.write_private_file(probe_secret, "second\n")
    check(probe_secret.read_text() == "second\n", "write_private_file was not idempotent")
    check(probe_secret.stat().st_mode & 0o777 == 0o600, "idempotency-probe mode must be 0600")
    probe_secret.unlink()

    # Verify /run/buzz-tools is mounted read-only in provider container.
    ro_blocked = False
    try:
        Path("/run/buzz-tools/.probe-write").write_text("x")
    except OSError:
        ro_blocked = True
    check(ro_blocked, "/run/buzz-tools should be mounted read-only in provider container")

    # Verify /run/buzz-job is an in-memory emptyDir (tmpfs) mounted on UID 10001
    # with private/ initialized 0700 (no setgid bit, no pre-seeded PVC).
    check(os.path.ismount("/run/buzz-job"), "/run/buzz-job must be a mount point")
    mounts = Path("/proc/mounts").read_text().splitlines()
    job_mounts = [line.split() for line in mounts if len(line.split()) >= 3 and line.split()[1] == "/run/buzz-job"]
    check(bool(job_mounts) and job_mounts[-1][2] == "tmpfs", f"/run/buzz-job must be tmpfs, got {job_mounts}")
    job_private = Path("/run/buzz-job/private")
    check(job_private.is_dir(), "/run/buzz-job/private missing")
    job_private_mode = job_private.stat().st_mode & 0o7777
    check(job_private_mode == 0o700, f"/run/buzz-job/private mode must be 0700, got {oct(job_private_mode)}")

    # Write a workspace file as UID 10001 for tools (UID 10002) to read & modify.
    handoff = Path("/home/agent/provider-handoff.txt")
    handoff.write_text("from-provider-10001\n")
    handoff_mode = handoff.stat().st_mode & 0o777
    check((handoff_mode & 0o060) == 0o060, f"provider workspace file not group-rw: {oct(handoff_mode)}")
    results["provider"] = {
        "uid": uid,
        "home": home,
        "umask": oct(cur_umask),
        "tools_mount_ro": True,
        "job_journal_tmpfs": True,
    }

    # 2. Tools-side checks via real buzz-tools-shell -> buzz-tools-bridge (UID 10002)
    tools_script = r"""
set -eu
test "$(id -u)" = "10002"
test "$HOME" = "/home/agent"
# Must be able to read and append to provider-created file (shared fsGroup=10001 + umask 002)
grep -qx "from-provider-10001" /home/agent/provider-handoff.txt
printf 'appended-by-tools-10002\n' >> /home/agent/provider-handoff.txt
# Write a new file from tools for provider to read & modify
printf 'from-tools-10002\n' > /home/agent/tools-reply.txt
# Must NOT see provider home, job journal, or any credentials
test ! -e /run/buzz-job
test ! -e /home/agent-provider/.config/buzz-agent/github-token
test ! -e /home/agent/.config/buzz-agent/github-token
for v in ANTHROPIC_API_KEY OPENAI_API_KEY BUZZ_PRIVATE_KEY BUZZ_AUTH_TAG GH_TOKEN OP_SERVICE_ACCOUNT_TOKEN AWS_SECRET_ACCESS_KEY; do
  eval "val=\${$v:-}"
  test -z "$val" || { echo "leaked env $v" >&2; exit 2; }
done
# 3. Submit an isolated job observation over /run/buzz-tools-observations/submit.sock via buzz-heavy
test -S /run/buzz-tools-observations/submit.sock
# Use the shipped gate on Pod loopback. An unavailable gate can fail open,
# so the verifier also checks the admitted count and both time buckets.
python3 - <<'GATE'
import asyncio
import os
import runpy

heavy = "/usr/local/bin/buzz-heavy"


async def run(address, exit_code):
    child = await asyncio.create_subprocess_exec(
        heavy, "--", "/bin/sh", "-c", f"sleep 0.1; exit {exit_code}",
        env=dict(os.environ, BUZZ_HEAVY_GATE=address),
    )
    if await child.wait() != exit_code:
        raise RuntimeError("buzz-heavy did not preserve the command exit code")


async def demo():
    gate = runpy.run_path(heavy)["Gate"](slots=1)
    async with await asyncio.start_server(gate.handle, "127.0.0.1", 0) as server:
        await run(f"127.0.0.1:{server.sockets[0].getsockname()[1]}", 0)
    await run("off", 9)


asyncio.run(demo())
GATE
echo "TOOLS_OK"
"""
    proc = subprocess.run(
        ["/usr/local/bin/buzz-tools-shell", "-c", tools_script],
        capture_output=True,
        text=True,
        timeout=30,
    )
    check(proc.returncode == 0 and "TOOLS_OK" in proc.stdout,
          f"tools-shell failed rc={proc.returncode} out={proc.stdout!r} err={proc.stderr!r}")

    # Verify provider (10001) can read and append to tools-created file (10002)
    reply_file = Path("/home/agent/tools-reply.txt")
    check(reply_file.read_text() == "from-tools-10002\n", "provider could not read tools-reply.txt")
    with reply_file.open("a") as fh:
        fh.write("acked-by-provider-10001\n")
    check("appended-by-tools-10002" in handoff.read_text(), "tools append missing in provider-handoff.txt")

    results["tools"] = {"uid": 10002, "cross_uid_rw": True, "secrets_isolated": True, "heavy_observation_sent": True}
    return results


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    session_counter = 0
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        msg = json.loads(raw)
        mid = msg.get("id")
        method = msg.get("method")
        if method == "initialize":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {},
                    "authMethods": [],
                },
            })
        elif method == "session/new":
            session_counter += 1
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "result": {"sessionId": f"fixture-session-{session_counter}"},
            })
        elif method == "session/prompt":
            sid = msg.get("params", {}).get("sessionId", "fixture-session-1")
            try:
                verdict = {"ok": True, "checks": run_probes()}
            except Exception as exc:
                verdict = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
            reply_text = "K3D_E2E_VERDICT:" + json.dumps(verdict)
            # Post the signed NIP-OA thread reply back to buzz-relay so acp-bridge receives it.
            bound_raw = os.environ.get("BUZZ_ACP_BOUND_SESSION", "")
            if bound_raw:
                bound = json.loads(bound_raw)
                channel_id = bound.get("channel_id", "")
                thread_root = bound.get("thread_root", "")
                relay_url = os.environ.get("BUZZ_RELAY_URL", "")
                if relay_url.startswith("wss://"):
                    relay_url = "https://" + relay_url[len("wss://"):]
                elif relay_url.startswith("ws://"):
                    relay_url = "http://" + relay_url[len("ws://"):]
                if channel_id and thread_root:
                    send_env = os.environ.copy()
                    if relay_url:
                        send_env["BUZZ_RELAY_URL"] = relay_url
                    res = subprocess.run(
                        [
                            "/usr/local/bin/buzz",
                            "messages",
                            "send",
                            "--channel", channel_id,
                            "--reply-to", thread_root,
                            "--content", reply_text,
                        ],
                        env=send_env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    if res.returncode != 0:
                        sys.stderr.write(
                            f"[fixture-acp-adapter] buzz messages send failed rc={res.returncode}: "
                            f"stdout={res.stdout} stderr={res.stderr}\n"
                        )
                        sys.stderr.flush()
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": reply_text},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})


if __name__ == "__main__":
    main()
