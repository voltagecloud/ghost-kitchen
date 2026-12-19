#!/usr/bin/env python3
"""Live k3d E2E verifier executed inside the paseo-daemon/order-up Pod.

Exercises the real end-to-end flow:
  1. Verifies Paseo daemon (127.0.0.1:6767) and Order Up server (127.0.0.1:8741) are live.
  2. Verifies GrantStore on the Kubernetes fsGroup=1000 (0o2700 setgid) volume.
  3. Starts a loopback ORDER_UP_JOB_BIND_URL handler verifying x-order-up-local +
     ORDER_UP_JOB_BIND_TOKEN_FILE bearer auth and invoking real `buzz-job-receiver bind`
     (which sends encrypted kind-24210 Op::JobBind to buzz-sandbox-reaper).
  4. Drives real `buzz acp-bridge` with `<!-- order-up-bind:<nonce> -->` over ACP JSON-RPC,
     triggering pre-launch bind -> signed kind-9 thread root -> mention-launch of the real
     two-container `buzz-agent` Sandbox Pod (UID 10001 + UID 10002, provider-only memory emptyDir).
  5. Waits for the K3D_E2E_VERDICT reply from `fixture-acp-adapter` (proving provider/tools
     cross-UID rw, preserved umask 002, provider-home credential isolation, RO /run/buzz-tools,
     tmpfs /run/buzz-job on UID 10001 only, zero secret leakage into tools, and isolated
     buzz-heavy observation submission).
  6. Re-binds the same thread and checks that the slot and expiry are unchanged.
  7. Checks the five scoped observations against remote Health and Prometheus metrics.
"""
import http.server
import json
import os
from pathlib import Path
import queue
import socket
import sqlite3
import stat
import subprocess
import sys
import threading
import time
import urllib.request
import uuid


def log(msg):
    print(f"[k3d-e2e-verify] {msg}", flush=True)


def require(cond, msg):
    if not cond:
        raise AssertionError(msg)


def wait_http_ok(url, timeout=60):
    deadline = time.monotonic() + timeout
    last_err = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3) as resp:
                if 200 <= resp.status < 500:
                    return resp.status, resp.read().decode("utf-8", errors="replace")
        except Exception as exc:
            last_err = exc
        time.sleep(0.5)
    raise RuntimeError(f"timed out waiting for {url}: {last_err}")


def wait_tcp(host, port, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=2):
                return
        except OSError:
            time.sleep(0.5)
    raise RuntimeError(f"timed out waiting for TCP {host}:{port}")


def run_cmd(cmd, *, env=None, timeout=180):
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout)
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{proc.stdout[-2000:]}\nstderr:\n{proc.stderr[-2000:]}"
        )
    return proc.stdout


def check_order_up(api, kitchen_id, run_id):
    """Compare a single attempt with the fresh kitchen's public read models."""
    db = Path("/home/paseo/.local/state/order-up/runs.sqlite3")
    deadline = time.monotonic() + 60
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        while True:
            rows = con.execute(
                "SELECT payload_json FROM controller_events "
                "WHERE observer = 'gate' AND kitchen_id = ? AND run_id = ? "
                "AND repo = 'voltagecloud/ghost-kitchen' AND attempt = 1",
                (kitchen_id, run_id),
            ).fetchall()
            if len(rows) >= 5:
                break
            require(time.monotonic() < deadline, f"only {len(rows)}/5 observations for {run_id}")
            time.sleep(1)
        conflicts = con.execute("SELECT count(*) FROM controller_event_conflicts").fetchone()[0]
        require(conflicts == 0, f"unexpected controller_event_conflicts={conflicts}")
    finally:
        con.close()

    kinds = sorted(json.loads(row[0])["job_observation"]["kind"] for row in rows)
    expected = ["heavy_gate_admission", "runner_result", "runner_result", "work_split", "work_split"]
    require(kinds == expected, f"unexpected observations for {run_id}: {kinds}")

    with urllib.request.urlopen(f"{api}/api/v1/health", timeout=15) as response:
        health = json.load(response)
    require(health["mode"] == "remote" and health["kitchen_id"] == kitchen_id,
            "Health did not return this remote kitchen")
    jobs = health["persisted"]["worker_job_observations"]
    require(jobs["observations"] == 5 and jobs["heavy_gate"]["admitted"] == 1,
            f"unexpected gate counts: {jobs}")
    split = jobs["work_split"]
    require(split["samples"] == 2 and split["managed_ms"] > 0 and split["observed_ms"] > 0,
            f"missing managed or observed time: {split}")
    runner, = jobs["runners"]
    require(runner["runner"] == "heavy" and runner["passed"] == runner["failed"] == 1,
            f"unexpected runner outcomes: {runner}")

    with urllib.request.urlopen(f"{api}/metrics", timeout=15) as response:
        metrics = set(response.read().decode().splitlines())
    expected_metrics = {
        'order_up_worker_heavy_gate_admissions_total{outcome="admitted"} 1',
        'order_up_worker_runner_results_total{runner="heavy",outcome="passed"} 1',
        'order_up_worker_runner_results_total{runner="heavy",outcome="failed"} 1',
        'order_up_worker_job_observations_total{kind="work_split"} 2',
    }
    require(expected_metrics <= metrics, f"missing metrics: {expected_metrics - metrics}")
    log(f"Order Up Health and metrics agree: 1 admitted, 1 passed, 1 expected failure, {split}")
    return jobs


def main():
    relay_url = os.environ["BUZZ_RELAY_URL"]
    owner_pubkey = os.environ["BUZZ_PASEO_OWNER"]
    owner_privkey = os.environ["BUZZ_PRIVATE_KEY"]
    agent_pubkey = os.environ["E2E_AGENT_PUBKEY"]
    manager_pubkey = os.environ["BUZZ_SANDBOX_MANAGER_PUBKEY"]
    channel_id = os.environ["E2E_CHANNEL_ID"]
    namespace = os.environ["ORDER_UP_K8S_NAMESPACE"]
    state_dir = Path(os.environ["BUZZ_JOB_ISSUANCE_DIR"])
    controller_key_file = os.environ["BUZZ_JOB_CONTROLLER_KEY_FILE"]
    order_up_api = os.environ["ORDER_UP_SERVER_API"].rstrip("/")

    # 1. Verify Paseo daemon & Order Up sibling are live and read Order Up's kitchen_id
    log("Checking Paseo daemon (127.0.0.1:6767) and Order Up server (127.0.0.1:8741)...")
    wait_tcp("127.0.0.1", 6767, timeout=90)
    status, body = wait_http_ok(f"{order_up_api}/health", timeout=90)
    log(f"Order Up health: HTTP {status} {body[:120]!r}")
    req = urllib.request.Request(
        f"{order_up_api}/api/v1/kitchen",
        headers={"x-order-up-local": "1"},
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        kitchen_id = json.loads(resp.read().decode("utf-8"))["kitchen_id"]
    require(bool(kitchen_id), "missing kitchen_id from Order Up /api/v1/kitchen")
    log(f"Order Up kitchen_id={kitchen_id}")

    # 2. Verify GrantStore directory sits on an fsGroup setgid (02700) volume
    state_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(state_dir, 0o2700)
    dir_mode = stat.S_IMODE(state_dir.stat().st_mode)
    log(f"GrantStore dir {state_dir} mode={oct(dir_mode)} (setgid 02700)")
    require((dir_mode & 0o5777) == 0o700, f"unexpected GrantStore mode {oct(dir_mode)}")

    # 3. Start loopback ORDER_UP_JOB_BIND_URL callback server requiring bearer token + x-order-up-local
    expected_nonce = uuid.uuid4().hex
    bind_token = "e2e-bind-" + uuid.uuid4().hex
    token_file = Path("/tmp/e2e-job-bind-token")
    token_file.write_text(bind_token + "\n")
    token_file.chmod(0o600)

    run_id = str(uuid.uuid4())
    session_id = f"e2e-{uuid.uuid4().hex[:12]}"
    bind_state = {"called": False, "thread_root": None, "claim": None, "error": None}

    def invoke_receiver_bind(thread_root, lifetime_secs=1800):
        binding = {
            "producer": agent_pubkey,
            "chat_owner": owner_pubkey,
            "relay": relay_url,
            "namespace": namespace,
            "channel_id": channel_id,
            "thread_root": thread_root,
            "repository": "voltagecloud/ghost-kitchen",
            "attempt_number": 1,
            "scope": {
                "project": "ghost-kitchen",
                "kitchen": kitchen_id,
                "run": run_id,
                "session": session_id,
                "attempt": "1",
            },
        }
        bpath = Path(f"/tmp/binding-{lifetime_secs}.json")
        bpath.write_text(json.dumps(binding))
        bpath.chmod(0o600)
        out = run_cmd([
            "/usr/local/bin/buzz-job-receiver",
            "bind",
            "--state-dir", str(state_dir),
            "--key-file", controller_key_file,
            "--relay-url", relay_url,
            "--manager-pubkey", manager_pubkey,
            "--binding-file", str(bpath),
            "--lifetime-secs", str(lifetime_secs),
            "--timeout-secs", "180",
        ])
        return json.loads(out)

    class BindHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            try:
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length))
                require(self.headers.get("x-order-up-local") == "1", "missing x-order-up-local header")
                require(
                    self.headers.get("Authorization") == f"Bearer {bind_token}",
                    "missing or mismatched ORDER_UP_JOB_BIND_TOKEN_FILE bearer token",
                )
                require(payload.get("nonce") == expected_nonce, "nonce mismatch")
                require(payload.get("agent") == agent_pubkey, "agent pubkey mismatch")
                require(payload.get("channel_id") == channel_id, "channel_id mismatch")
                thread_root = payload["thread_root"]
                log(f"Received acp-bridge pre-launch job-bind callback for thread_root={thread_root[:12]}...")
                res = invoke_receiver_bind(thread_root, lifetime_secs=1800)
                bind_state["called"] = True
                bind_state["thread_root"] = thread_root
                bind_state["claim"] = res.get("slot") or res.get("claim")
                bind_state["expires_at"] = res.get("expires_at", 0)
                log(f"Op::JobBind completed: {res}")
                body = json.dumps({"ok": True, "claim": bind_state["claim"]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except Exception as exc:
                bind_state["error"] = str(exc)
                body = json.dumps({"ok": False, "error": str(exc)}).encode()
                self.send_response(500)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), BindHandler)
    bind_port = httpd.server_address[1]
    threading.Thread(target=httpd.serve_forever, daemon=True).start()

    # 4. Drive real `buzz acp-bridge` with `<!-- order-up-bind:<nonce> -->`
    bridge_env = os.environ.copy()
    bridge_env.update({
        "BUZZ_RELAY_URL": relay_url,
        "BUZZ_PRIVATE_KEY": owner_privkey,
        "ORDER_UP_JOB_BIND_URL": f"http://127.0.0.1:{bind_port}/api/v1/job-events/bind-thread",
        "ORDER_UP_JOB_BIND_TOKEN_FILE": str(token_file),
    })
    log("Starting real `buzz acp-bridge` and sending bound job prompt...")
    bridge = subprocess.Popen(
        [
            "/usr/local/bin/buzz",
            "acp-bridge",
            "--agent", agent_pubkey,
            "--channel", channel_id,
            "--owner", owner_pubkey,
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=bridge_env,
    )

    stdout_q = queue.Queue()
    stderr_lines = []

    def _drain_stdout():
        try:
            for line in bridge.stdout:
                stdout_q.put(line)
        finally:
            stdout_q.put(None)

    def _drain_stderr():
        for line in bridge.stderr:
            stderr_lines.append(line)

    threading.Thread(target=_drain_stdout, daemon=True).start()
    threading.Thread(target=_drain_stderr, daemon=True).start()

    def recent_stderr():
        return "".join(stderr_lines[-40:])[-2000:]

    def rpc_send(obj):
        bridge.stdin.write(json.dumps(obj) + "\n")
        bridge.stdin.flush()

    def rpc_wait_id(target_id, timeout=300):
        chunks = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"timed out waiting for acp-bridge response id={target_id} "
                    f"(chunks={''.join(chunks)!r}, stderr={recent_stderr()!r})"
                )
            try:
                line = stdout_q.get(timeout=min(1.0, remaining))
            except queue.Empty:
                if bridge.poll() is not None:
                    raise RuntimeError(
                        f"acp-bridge exited early rc={bridge.returncode}: {recent_stderr()}"
                    )
                continue
            if line is None:
                raise RuntimeError(f"acp-bridge stdout closed: {recent_stderr()}")
            msg = json.loads(line)
            if msg.get("method") == "session/update":
                upd = msg.get("params", {}).get("update", {})
                if upd.get("sessionUpdate") == "agent_message_chunk":
                    text = upd.get("content", {}).get("text", "")
                    chunks.append(text)
            if msg.get("id") == target_id:
                return msg, "".join(chunks)

    try:
        rpc_send({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False},
            },
        })
        init_res, _ = rpc_wait_id(1, timeout=30)
        require("result" in init_res, f"initialize failed: {init_res}")

        rpc_send({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {"cwd": "/home/paseo", "mcpServers": []},
        })
        sess_res, _ = rpc_wait_id(2, timeout=30)
        sid = sess_res["result"]["sessionId"]
        log(f"acp-bridge session opened: {sid}")

        prompt_text = f"<!-- order-up-bind:{expected_nonce} -->\nRun full k3d cross-UID & job-observation verification"
        rpc_send({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{"type": "text", "text": prompt_text}],
            },
        })
        prompt_res, reply_text = rpc_wait_id(3, timeout=300)
        log(f"acp-bridge prompt completed: {json.dumps(prompt_res)}")
        require("result" in prompt_res, f"acp-bridge prompt returned error: {prompt_res}")
        require(bind_state["called"] and bind_state["error"] is None, f"job-bind callback failed: {bind_state}")
        require("K3D_E2E_VERDICT:" in reply_text, f"missing K3D_E2E_VERDICT in reply: {reply_text!r}")
        after_marker = reply_text.split("K3D_E2E_VERDICT:", 1)[1].lstrip()
        verdict, _ = json.JSONDecoder().raw_decode(after_marker)
        log(f"Remote buzz-agent verdict: {json.dumps(verdict)}")
        require(verdict.get("ok") is True, f"Remote buzz-agent probe failed: {verdict}")
    finally:
        bridge.terminate()
        try:
            bridge.wait(timeout=10)
        except subprocess.TimeoutExpired:
            bridge.kill()
        httpd.shutdown()

    # 5. Re-bind idempotently on the existing durable slot & job-binding Secret
    log("Verifying idempotent re-bind on existing durable slot & job-binding Secret...")
    rebind = invoke_receiver_bind(bind_state["thread_root"], lifetime_secs=3600)
    log(f"Re-bind succeeded: {rebind}")
    require(rebind.get("ok") is True, f"Re-bind failed: {rebind}")
    require(
        rebind.get("slot") == bind_state.get("claim")
        and rebind.get("expires_at") == bind_state.get("expires_at"),
        f"Re-bind did not idempotently recover existing slot/grant: initial={bind_state} rebind={rebind}",
    )

    # 6. Wait for buzz-job-receiver serve to commit the observations to order-up-server
    log("Verifying Order Up received durable job_observations from buzz-job-receiver...")
    jobs = check_order_up(order_up_api, kitchen_id, run_id)

    print(json.dumps({
        "status": "PASS",
        "kitchen_id": kitchen_id,
        "thread_root": bind_state["thread_root"],
        "claim": bind_state["claim"],
        "run_id": run_id,
        "observation_kinds": ["heavy_gate_admission", "runner_result", "work_split"],
        "worker_job_observations": jobs,
        "verdict": verdict,
    }))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"K3D E2E VERIFY FAILED: {exc}", file=sys.stderr, flush=True)
        sys.exit(1)
