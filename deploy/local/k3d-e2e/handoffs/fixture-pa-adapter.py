#!/usr/bin/env python3
"""Deterministic Personal Assistant ACP adapter for live k3d handoff verification.

Runs inside the real `paseo-daemon` container as an interactive Paseo Personal
Assistant session. Receives the real daemon-signed `ORDER_UP_ORIGIN_CONTEXT`
and `ORDER_UP_ORIGIN_PROOF` injected by Order Up's `agent.open.before` hook,
executes real Order Up / Paseo operations on command, and logs every incoming
wakeup/notification delivered to the assistant thread to `/home/paseo/pa-events.jsonl`.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid

LOG_PATH = Path(os.environ.get("PA_EVENTS_LOG", "/home/paseo/pa-events.jsonl"))
ORDER_UP_API = os.environ.get("ORDER_UP_SERVER_API", "http://127.0.0.1:8741").rstrip("/")


def record_event(event):
    event = {"ts": time.time(), **event}
    LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
    with LOG_PATH.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(event) + "\n")


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def post_order_up(path, payload, *, signed_origin=False, submission_id=None):
    headers = {
        "Accept": "application/json",
        "Content-Type": "application/json",
        "X-Order-Up-Local": "1",
    }
    token = os.environ.get("ORDER_UP_API_TOKEN", "").strip()
    if token:
        headers["X-Order-Up-Api-Token"] = token
    if signed_origin:
        ctx = os.environ.get("ORDER_UP_ORIGIN_CONTEXT", "").strip()
        proof = os.environ.get("ORDER_UP_ORIGIN_PROOF", "").strip()
        if not ctx or not proof:
            return 500, {"error": "missing ORDER_UP_ORIGIN_CONTEXT or ORDER_UP_ORIGIN_PROOF from agent.open.before hook"}
        headers["X-Order-Up-Origin-Context"] = ctx
        headers["X-Order-Up-Origin-Proof"] = proof
        headers["X-Order-Up-Submission-Id"] = submission_id or str(uuid.uuid4())
    req = urllib.request.Request(
        f"{ORDER_UP_API}{path}",
        data=json.dumps(payload).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            return err.code, json.loads(raw)
        except Exception:
            return err.code, {"error": raw}


def handle_prompt(sid, text):
    record_event({
        "kind": "prompt_received",
        "session_id": sid,
        "has_origin_context": bool(os.environ.get("ORDER_UP_ORIGIN_CONTEXT")),
        "has_origin_proof": bool(os.environ.get("ORDER_UP_ORIGIN_PROOF")),
        "text": text,
    })
    stripped = text.strip()
    if stripped.startswith("CMD:ENQUEUE "):
        payload = json.loads(stripped[len("CMD:ENQUEUE "):])
        sub_id = payload.pop("submission_id", None)
        status, body = post_order_up("/api/v1/runs", payload, signed_origin=True, submission_id=sub_id)
        record_event({"kind": "enqueue_result", "status": status, "body": body})
        return f"PA_ENQUEUE_RESULT:{json.dumps({'status': status, 'body': body})}"

    if stripped.startswith("CMD:REPLY "):
        payload = json.loads(stripped[len("CMD:REPLY "):])
        run_id = payload.pop("run_id")
        status, body = post_order_up(f"/api/v1/runs/{run_id}/reply", payload, signed_origin=False)
        record_event({"kind": "reply_result", "status": status, "body": body})
        return f"PA_REPLY_RESULT:{json.dumps({'status': status, 'body': body})}"

    if stripped.startswith("CMD:DIRECT_DELEGATE "):
        spec = json.loads(stripped[len("CMD:DIRECT_DELEGATE "):])
        provider = spec["provider"]
        worker_prompt = spec["prompt"]
        wait_timeout = spec.get("wait_timeout", "150s")
        # Create a child worker session via the real Paseo CLI inside the daemon container
        cmd = [
            "paseo", "agent", "run",
            "--provider", provider,
            "--model", "buzz",
            "--cwd", "/home/paseo/assistant",
            "--title", spec.get("title", f"direct-{provider}"),
            "--wait-timeout", wait_timeout,
            "--json",
            worker_prompt,
        ]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
        out = {"returncode": res.returncode, "stdout": res.stdout[-4000:], "stderr": res.stderr[-1000:]}
        record_event({"kind": "direct_delegate_result", **out})
        return f"PA_DIRECT_DELEGATE_RESULT:{json.dumps(out)}"

    if stripped.startswith("CMD:SEND_AGENT "):
        spec = json.loads(stripped[len("CMD:SEND_AGENT "):])
        cmd = [
            "paseo", "agent", "send", spec["agent_id"],
            "--json",
            "--prompt", spec["prompt"],
        ]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=150)
        out = {"returncode": res.returncode, "stdout": res.stdout[-4000:], "stderr": res.stderr[-1000:]}
        record_event({"kind": "send_agent_result", **out})
        return f"PA_SEND_AGENT_RESULT:{json.dumps(out)}"

    if stripped.startswith("CMD:SWARM_CREATE "):
        spec = json.loads(stripped[len("CMD:SWARM_CREATE "):])
        manifest = spec["manifest"]
        parent_id = spec.get("parent_agent_id") or os.environ.get("PASEO_AGENT_ID", "")
        env = os.environ.copy()
        if parent_id:
            env["PASEO_AGENT_ID"] = parent_id
        # Invoke the real Paseo buzz MCP server (`tools.mjs`) with `buzz_write` `swarm_create`!
        proc = subprocess.Popen(
            ["node", "/usr/local/lib/paseo-buzz/tools.mjs"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
        )
        reqs = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "pa-fixture", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "buzz_write", "arguments": {"operation": "swarm_create", "text": json.dumps(manifest)}}},
        ]
        mcp_out = ""
        mcp_err = ""
        try:
            assert proc.stdin and proc.stdout
            for r in reqs:
                proc.stdin.write(json.dumps(r) + "\n")
            proc.stdin.flush()
            deadline = time.monotonic() + 45
            call_resp = None
            while time.monotonic() < deadline:
                line = proc.stdout.readline()
                if not line:
                    break
                parsed = json.loads(line)
                if parsed.get("id") == 2:
                    call_resp = parsed
                    break
            proc.terminate()
            try:
                _, mcp_err = proc.communicate(timeout=5)
            except Exception:
                proc.kill()
            mcp_out = json.dumps(call_resp) if call_resp else ""
        except Exception as exc:
            proc.kill()
            mcp_err = f"{type(exc).__name__}: {exc}"
        out = {"response": mcp_out, "stderr": mcp_err[-1000:]}
        record_event({"kind": "swarm_create_result", **out})
        return f"PA_SWARM_CREATE_RESULT:{json.dumps(out)}"

    if stripped.startswith("[Order Up]"):
        record_event({"kind": "order_up_wakeup", "text": stripped})
        return f"PA_WAKE_ACK:{stripped.splitlines()[0]}"

    if stripped.startswith("[Buzz swarm]"):
        record_event({"kind": "swarm_watch_wakeup", "text": stripped})
        return f"PA_SWARM_WAKE_ACK:{stripped.splitlines()[0]}"

    if "[Ghost Kitchen worker]" in stripped or "[Buzz worker]" in stripped:
        record_event({"kind": "worker_watch_wakeup", "text": stripped})
        return f"PA_WORKER_NOTICE_ACK:{stripped.splitlines()[0]}"

    return f"PA_ACK:{stripped[:120]}"


def main():
    counter = 0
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
                    "agentCapabilities": {"loadSession": True},
                    "authMethods": [],
                },
            })
        elif method == "session/new":
            counter += 1
            send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": f"pa-session-{counter}"}})
        elif method == "session/load":
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
        elif method == "session/prompt":
            params = msg.get("params", {})
            sid = params.get("sessionId", "pa-session-1")
            blocks = params.get("prompt", [])
            text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
            reply = handle_prompt(sid, text)
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": reply},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})


if __name__ == "__main__":
    main()
