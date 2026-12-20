#!/usr/bin/env python3
"""Deterministic Coding / Review / Crash / Team-Swarm Worker ACP adapter for k3d handoff E2E.

Runs inside the real `agent` container (UID 10001) spawned by `buzz-acp` in a
two-container Ghost Kitchen Sandbox Pod (UID 10001 provider + UID 10002 tools).
Speaks real MCP JSON-RPC over stdio to `buzz-dev-mcp --swarm` (for lead
coordinators) and `buzz-dev-mcp --swarm-reply` (for teammates).
"""
import json
import os
from pathlib import Path
import re
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.request
import uuid

FORGE_URL = os.environ.get("MOCK_FORGE_URL", "https://mock-forge.buzz-relay.svc.cluster.local:8443")
REPO_URL = f"{FORGE_URL}/voltagecloud/ghost-kitchen.git"
PERSONA = os.environ.get("FIXTURE_PERSONA") or os.environ.get("GIT_AUTHOR_NAME") or "worker"
TURN_COUNT = 0
AWAITING_OWNER_REPLY = False
AWAITING_LEAD_FOLLOWUP = False
PENDING_TEAM_QUESTION = None  # (swarm_id, worker_roster)
SWARM_SERVER_SPEC = None
SWARM_MCP = None


def log_err(msg):
    sys.stderr.write(f"[fixture-worker-adapter:{PERSONA}] {msg}\n")
    sys.stderr.flush()


def ssl_context():
    ca = os.environ.get("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt")
    return ssl.create_default_context(cafile=ca if os.path.isfile(ca) else None)


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def emit_thought(sid, text):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })


class BuzzSwarmMcp:
    """Minimal real MCP JSON-RPC over stdio client for `/usr/local/bin/buzz-dev-mcp`."""

    def __init__(self, spec):
        self.spec = spec
        self.args = list(spec.get("args", []))
        self.is_reply_only = "--swarm-reply" in self.args
        env = os.environ.copy()
        for entry in spec.get("env", []):
            name = entry.get("name")
            value = entry.get("value")
            if name and value is not None:
                env[name] = value
        env.setdefault("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt")
        cmd = [spec["command"], *self.args]
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
            bufsize=1,
        )
        self._id = 0
        self.tool_names = []
        self._init()

    def _rpc(self, method, params=None):
        self._id += 1
        req_id = self._id
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            payload["params"] = params
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                err_tail = ""
                if self.proc.stderr:
                    try:
                        err_tail = self.proc.stderr.read()[:600]
                    except Exception:
                        pass
                raise RuntimeError(f"buzz-swarm MCP exited during {method}: {err_tail}")
            line = line.strip()
            if not line:
                continue
            msg = json.loads(line)
            if msg.get("id") == req_id:
                if "error" in msg:
                    raise RuntimeError(f"MCP error in {method}: {msg['error']}")
                return msg.get("result", {})

    def _notify(self, method, params=None):
        payload = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            payload["params"] = params
        assert self.proc.stdin
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()

    def _init(self):
        self._rpc("initialize", {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "fixture-worker-adapter", "version": "1.0.0"},
        })
        self._notify("notifications/initialized")
        listed = self._rpc("tools/list", {})
        self.tool_names = sorted(t["name"] for t in listed.get("tools", []))
        log_err(f"buzz-swarm MCP ready (args={self.args}, tools={self.tool_names})")

    def call(self, tool_name, arguments=None):
        res = self._rpc("tools/call", {"name": tool_name, "arguments": arguments or {}})
        if res.get("isError"):
            raise RuntimeError(f"buzz-swarm tool {tool_name} returned error: {res}")
        blocks = res.get("content", [])
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text").strip()
        try:
            return json.loads(text)
        except Exception:
            return {"raw": text}


def get_swarm_mcp():
    global SWARM_MCP
    if SWARM_MCP is not None:
        return SWARM_MCP
    if SWARM_SERVER_SPEC is None:
        return None
    SWARM_MCP = BuzzSwarmMcp(SWARM_SERVER_SPEC)
    return SWARM_MCP


def schedule_clean_exit(delay_secs=2.0):
    """Ask buzz-acp to shut down cleanly (exit 0) after finishing the current turn."""
    def _stop():
        time.sleep(delay_secs)
        try:
            os.kill(os.getppid(), signal.SIGTERM)
        except Exception:
            pass
    threading.Thread(target=_stop, daemon=True).start()


def wait_for_worker_reply(mcp, sid, swarm_id, roster, predicate, timeout=120):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        emit_thought(sid, f"Checking signed replies from {roster} in swarm {swarm_id}...")
        st = mcp.call("status", {"swarm_id": swarm_id, "worker": roster})
        last = st
        for r in st.get("replies", []):
            content = r.get("content", "")
            if predicate(content):
                return content, st
        time.sleep(2.0)
    raise RuntimeError(f"timed out waiting for reply from {roster} in {swarm_id}: {last}")


def do_team_coordinate(sid):
    mcp = get_swarm_mcp()
    if mcp is None or mcp.is_reply_only:
        raise RuntimeError(f"lead buzz-swarm MCP missing or wrong mode (spec={SWARM_SERVER_SPEC})")
    expected_tools = ["cancel", "message", "personas", "spawn", "status"]
    if mcp.tool_names != expected_tools:
        raise RuntimeError(f"unexpected lead buzz-swarm tools: {mcp.tool_names}")

    cat = mcp.call("personas", {})
    personas = cat.get("personas", {})
    self_pk = cat.get("self", "")
    if "bob" not in personas or "charlie" not in personas or not self_pk:
        raise RuntimeError(f"personas() missing expected entries: {cat}")

    spawned = mcp.call("spawn", {
        "title": "Coordinate team to get X done",
        "tasks": [
            {"persona": "bob", "brief": "SCENARIO:TEAMMATE_FOLLOWUP — Build backend slice of X"},
            {"persona": "charlie", "brief": "Build verification slice of X"},
            {"persona": self_pk, "brief": "Duplicate alice-2 slice: write integration notes for X"},
        ],
    })
    swarm = spawned.get("swarm") or spawned
    swarm_id = swarm.get("swarm_id")
    workers = swarm.get("workers", [])
    if not swarm_id or len(workers) != 3:
        raise RuntimeError(f"unexpected spawn response: {spawned}")

    rosters = [w["roster_name"] for w in workers]
    bob_roster = next(r for r in rosters if r.startswith("bob"))
    charlie_roster = next(r for r in rosters if r.startswith("charlie"))
    dup_roster = next(r for r in rosters if r not in (bob_roster, charlie_roster))

    bob_part1, _ = wait_for_worker_reply(mcp, sid, swarm_id, bob_roster, lambda c: "TEAMMATE_PART1:" in c)
    charlie_reply, _ = wait_for_worker_reply(mcp, sid, swarm_id, charlie_roster, lambda c: "TEAMMATE_DONE:" in c)
    dup_reply, _ = wait_for_worker_reply(mcp, sid, swarm_id, dup_roster, lambda c: "TEAMMATE_DONE:" in c)

    # Send a dual-signed follow-up constraint to bob-1 via buzz-swarm message()!
    sent = mcp.call("message", {
        "swarm_id": swarm_id,
        "worker": bob_roster,
        "message": "Follow-up: include edge-case check for X",
    })
    bob_part2, _ = wait_for_worker_reply(mcp, sid, swarm_id, bob_roster, lambda c: "TEAMMATE_PART2:" in c)

    result = {
        "swarm_id": swarm_id,
        "lead_tools": mcp.tool_names,
        "rosters": rosters,
        "followup_sent": sent.get("sent"),
        "replies": {
            bob_roster: [bob_part1, bob_part2],
            charlie_roster: charlie_reply,
            dup_roster: dup_reply,
        },
    }
    return "TEAM_COORDINATE_DONE:" + json.dumps(result)


def do_team_crash(sid):
    mcp = get_swarm_mcp()
    if mcp is None or mcp.is_reply_only:
        raise RuntimeError("lead buzz-swarm MCP missing for TEAM_CRASH")
    t0 = time.monotonic()
    spawned = mcp.call("spawn", {
        "title": "Team crash resilience test",
        "tasks": [
            {"persona": "bob", "brief": "Healthy backend slice for crash test"},
            {"persona": "charlie", "brief": "SCENARIO:CRASH_ON_STARTUP — Simulate teammate pod crash on kickoff"},
        ],
    })
    swarm = spawned.get("swarm") or spawned
    swarm_id = swarm["swarm_id"]
    workers = swarm["workers"]
    bob_roster = next(w["roster_name"] for w in workers if w["roster_name"].startswith("bob"))
    charlie_roster = next(w["roster_name"] for w in workers if w["roster_name"].startswith("charlie"))

    bob_reply, _ = wait_for_worker_reply(mcp, sid, swarm_id, bob_roster, lambda c: "TEAMMATE_DONE:" in c)
    deadline = time.monotonic() + 75
    charlie_state = None
    charlie_err = None
    while time.monotonic() < deadline:
        emit_thought(sid, f"Watching {charlie_roster} failure detection in swarm {swarm_id}...")
        st = mcp.call("status", {"swarm_id": swarm_id})
        sw = st.get("swarm") or st
        cw = next((w for w in sw.get("workers", []) if w["roster_name"] == charlie_roster), None)
        if cw and cw.get("state") == "failed":
            charlie_state = cw.get("state")
            charlie_err = cw.get("last_error_code")
            break
        time.sleep(2.0)
    if charlie_state != "failed":
        raise RuntimeError(f"{charlie_roster} did not transition to failed within 75s")
    elapsed = round(time.monotonic() - t0, 1)
    return "TEAM_CRASH_REPORT:" + json.dumps({
        "swarm_id": swarm_id,
        "seconds": elapsed,
        "bob_reply": bob_reply,
        "charlie_roster": charlie_roster,
        "charlie_state": charlie_state,
        "charlie_error": charlie_err,
    })


def do_team_question_turn1(sid):
    global PENDING_TEAM_QUESTION
    mcp = get_swarm_mcp()
    if mcp is None or mcp.is_reply_only:
        raise RuntimeError("lead buzz-swarm MCP missing for TEAM_QUESTION")
    spawned = mcp.call("spawn", {
        "title": "Team question escalation",
        "tasks": [
            {"persona": "bob", "brief": "SCENARIO:TEAMMATE_ASK_BLOCKER — Ask clarifying blocker before finishing"},
        ],
    })
    swarm = spawned.get("swarm") or spawned
    swarm_id = swarm["swarm_id"]
    bob_roster = swarm["workers"][0]["roster_name"]
    blocker, _ = wait_for_worker_reply(mcp, sid, swarm_id, bob_roster, lambda c: "BLOCKER:" in c)
    PENDING_TEAM_QUESTION = (swarm_id, bob_roster)
    return f"TEAM_NEEDS_PA_INPUT: {bob_roster} asked: {blocker}"


def do_team_question_turn2(sid, owner_answer):
    global PENDING_TEAM_QUESTION
    swarm_id, bob_roster = PENDING_TEAM_QUESTION
    PENDING_TEAM_QUESTION = None
    mcp = get_swarm_mcp()
    sent = mcp.call("message", {
        "swarm_id": swarm_id,
        "worker": bob_roster,
        "message": f"Owner decision: {owner_answer.strip()}",
    })
    resolved, _ = wait_for_worker_reply(mcp, sid, swarm_id, bob_roster, lambda c: "TEAMMATE_RESOLVED:" in c)
    return "TEAM_QUESTION_DONE:" + json.dumps({
        "swarm_id": swarm_id,
        "worker": bob_roster,
        "forwarded_event_id": sent.get("sent"),
        "resolved_reply": resolved,
    })


def do_coding_push(prompt_text, extra_note=""):
    suffix = uuid.uuid4().hex[:8]
    branch = f"order-up/k3d-{suffix}"
    work = Path(f"/home/agent/work-{suffix}")
    work.mkdir(parents=True, exist_ok=True)
    tools_shell = "/usr/local/bin/buzz-tools-shell"
    note_line = f"Updated by {PERSONA} ({suffix}). {extra_note}".strip()
    script = f"""
set -eu
export GIT_SSL_CAINFO=/etc/ssl/certs/ca-certificates.crt
export GIT_AUTHOR_NAME="K3d E2E Dev"
export GIT_AUTHOR_EMAIL="dev1@example.invalid"
export GIT_COMMITTER_NAME="K3d E2E Dev"
export GIT_COMMITTER_EMAIL="dev1@example.invalid"
git clone -q "{REPO_URL}" "{work}/repo"
cd "{work}/repo"
git checkout -q -b "{branch}"
printf '\n{note_line}\n' >> docs/notes.md
git add docs/notes.md
git commit -q -m "docs: k3d handoff update ({suffix})"
git push -q origin "{branch}"
HEAD_SHA=$(git rev-parse HEAD)
echo "PUSHED_HEAD=$HEAD_SHA"
"""
    if os.path.isfile(tools_shell):
        proc = subprocess.run([tools_shell, "-c", script], capture_output=True, text=True, timeout=60)
    else:
        proc = subprocess.run(["/bin/sh", "-c", script], capture_output=True, text=True, timeout=60)
    if proc.returncode != 0:
        raise RuntimeError(f"coding push failed rc={proc.returncode}: {proc.stdout}\n{proc.stderr}")
    head_sha = ""
    for line in proc.stdout.splitlines():
        if line.startswith("PUSHED_HEAD="):
            head_sha = line.split("=", 1)[1].strip()
    if len(head_sha) != 40:
        raise RuntimeError(f"invalid pushed head SHA: {head_sha!r} (out={proc.stdout!r})")

    pr_req = urllib.request.Request(
        f"{FORGE_URL}/repos/voltagecloud/ghost-kitchen/pulls",
        data=json.dumps({
            "title": f"docs: k3d handoff ({suffix})",
            "body": f"Automated draft PR pushed by {PERSONA} in k3d handoff E2E.\n\n{extra_note}".strip(),
            "head": branch,
            "base": "main",
            "draft": True,
        }).encode("utf-8"),
        headers={"Content-Type": "application/json", "Authorization": "Bearer synthetic-e2e-github-token"},
        method="POST",
    )
    with urllib.request.urlopen(pr_req, context=ssl_context(), timeout=20) as resp:
        pr = json.loads(resp.read().decode("utf-8"))
    pr_url = pr["html_url"]

    result_block = json.dumps({"status": "done", "branch": branch, "head": head_sha, "pr_url": pr_url})
    return (
        f"Implemented the requested change and pushed `{branch}` at `{head_sha}`.\n\n"
        f"```order-up-result\n{result_block}\n```"
    )


def do_order_up_team(sid, prompt_text):
    mcp = get_swarm_mcp()
    if mcp is None or mcp.is_reply_only:
        raise RuntimeError(f"Order Up direct job missing lead buzz-swarm MCP (spec={SWARM_SERVER_SPEC})")
    cat = mcp.call("personas", {})
    personas = cat.get("personas", {})
    if "bob" not in personas or "charlie" not in personas:
        raise RuntimeError(f"personas() missing bob/charlie: {cat}")
    spawned = mcp.call("spawn", {
        "title": "Order Up lead-coder team slice",
        "tasks": [
            {"persona": "bob", "brief": "Order Up sub-slice A: draft architecture bullet"},
            {"persona": "charlie", "brief": "Order Up sub-slice B: verify edge cases"},
        ],
    })
    swarm = spawned.get("swarm") or spawned
    swarm_id = swarm["swarm_id"]
    workers = swarm["workers"]
    r_a, _ = wait_for_worker_reply(mcp, sid, swarm_id, workers[0]["roster_name"], lambda c: "TEAMMATE_DONE:" in c)
    r_b, _ = wait_for_worker_reply(mcp, sid, swarm_id, workers[1]["roster_name"], lambda c: "TEAMMATE_DONE:" in c)
    return do_coding_push(prompt_text, extra_note=f"Swarm {swarm_id}: {r_a[:60]} | {r_b[:60]}")


def do_teammate_turn(text):
    global AWAITING_LEAD_FOLLOWUP
    mcp = get_swarm_mcp()
    if mcp is None or not mcp.is_reply_only:
        raise RuntimeError("expected --swarm-reply MCP on teammate")
    # T5 isolation checks inside the real teammate Sandbox!
    if mcp.tool_names != ["reply"]:
        raise RuntimeError(f"ISOLATION VIOLATION: teammate exposed unexpected tools: {mcp.tool_names}")
    if "BUZZ_CODER_SECRET" in os.environ or "BUZZ_JOB_EVENT_SCOPE" in os.environ:
        raise RuntimeError("ISOLATION VIOLATION: teammate env leaked BUZZ_CODER_SECRET or BUZZ_JOB_EVENT_SCOPE")

    if AWAITING_LEAD_FOLLOWUP:
        AWAITING_LEAD_FOLLOWUP = False
        snippet = re.sub(r"\s+", " ", text.strip())[:80]
        if "Owner decision:" in text:
            msg = f"TEAMMATE_RESOLVED: applied ({snippet}) isolation_ok=true"
        else:
            msg = f"TEAMMATE_PART2: follow-up handled ({snippet}) isolation_ok=true"
        mcp.call("reply", {"message": msg})
        return msg

    if "SCENARIO:TEAMMATE_ASK_BLOCKER" in text:
        AWAITING_LEAD_FOLLOWUP = True
        msg = "BLOCKER: Should we enable strict mode for X?"
        mcp.call("reply", {"message": msg})
        return msg

    if "SCENARIO:TEAMMATE_FOLLOWUP" in text:
        AWAITING_LEAD_FOLLOWUP = True
        msg = "TEAMMATE_PART1: bob backend slice ready (isolation_ok=true)"
        mcp.call("reply", {"message": msg})
        return msg

    snippet = re.sub(r"\s+", " ", text.strip())[:80]
    msg = f"TEAMMATE_DONE:{PERSONA}:isolation_ok=true:{snippet}"
    mcp.call("reply", {"message": msg})
    return msg


def do_review(prompt_text):
    wants_changes_once = "SCENARIO:REVIEW_CHANGES_ONCE" in prompt_text
    is_revision = ("attempt 2" in prompt_text.lower()) or ("revision" in prompt_text.lower() and "prior" in prompt_text.lower())
    test_integrity = {
        "weakened": False,
        "hardcoded_or_special_cased": False,
        "notes": "Verified cleanly in k3d.",
    }
    if wants_changes_once and not is_revision:
        verdict = {
            "verdict": "changes",
            "findings": [{
                "severity": "medium",
                "file": "docs/notes.md",
                "line": 1,
                "summary": "Requested one follow-up polish pass for k3d review-retry handoff verification.",
            }],
            "test_integrity": test_integrity,
            "within_task_scope": True,
        }
    else:
        verdict = {
            "verdict": "pass",
            "findings": [],
            "test_integrity": test_integrity,
            "within_task_scope": True,
        }
    if "decisions_honored" in prompt_text:
        verdict["decisions_honored"] = True
    return json.dumps(verdict)


def main():
    global TURN_COUNT, AWAITING_OWNER_REPLY, SWARM_SERVER_SPEC
    if len(sys.argv) >= 2 and sys.argv[1] == "login":
        token_path = Path(os.environ.get("HOME", "/home/agent")) / ".gemini/antigravity-cli/antigravity-oauth-token"
        email = "dev1@voltage.cloud"
        if token_path.is_file():
            try:
                saved = json.loads(token_path.read_text(encoding="utf-8"))
                email = saved.get("id_token_email") or email
            except Exception:
                pass
        print(f"Signed in as {email} (Google OAuth).", flush=True)
        sys.exit(0)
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
            params = msg.get("params", {})
            for srv in params.get("mcpServers", []):
                if srv.get("name") == "buzz-swarm":
                    SWARM_SERVER_SPEC = srv
                    log_err(f"captured buzz-swarm MCP server spec (args={srv.get('args')})")
            send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": f"worker-session-{session_counter}"}})
        elif method == "session/prompt":
            TURN_COUNT += 1
            params = msg.get("params", {})
            sid = params.get("sessionId", "worker-session-1")
            blocks = params.get("prompt", [])
            text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")

            if "SCENARIO:CRASH_ON_STARTUP" in text:
                log_err("simulating immediate pod crash (exit 1)")
                os.kill(os.getppid(), 9)
                sys.exit(1)

            fast_exit = False
            try:
                is_teammate = SWARM_SERVER_SPEC is not None and "--swarm-reply" in SWARM_SERVER_SPEC.get("args", [])
                if is_teammate:
                    reply_text = do_teammate_turn(text)
                elif '"verdict"' in text or "review verdict" in text.lower() or "independently identify assumptions" in text.lower():
                    reply_text = do_review(text)
                elif PENDING_TEAM_QUESTION is not None:
                    reply_text = do_team_question_turn2(sid, text)
                elif "SCENARIO:TEAM_COORDINATE" in text:
                    reply_text = do_team_coordinate(sid)
                elif "SCENARIO:TEAM_CRASH" in text:
                    reply_text = do_team_crash(sid)
                elif "SCENARIO:TEAM_QUESTION" in text:
                    reply_text = do_team_question_turn1(sid)
                elif "SCENARIO:ORDER_UP_TEAM" in text:
                    reply_text = do_order_up_team(sid, text)
                elif "SCENARIO:SWARM_FAST_EXIT" in text:
                    snippet = re.sub(r"\s+", " ", text.strip())[:80]
                    reply_text = f"SWARM_WORKER_DONE:{PERSONA}:{snippet}"
                    fast_exit = True
                elif AWAITING_OWNER_REPLY:
                    AWAITING_OWNER_REPLY = False
                    reply_text = do_coding_push(text)
                elif "SCENARIO:CODING_QUESTION" in text and TURN_COUNT == 1 and "Yes, include" not in text:
                    AWAITING_OWNER_REPLY = True
                    reply_text = (
                        "NEEDS_OWNER: Should we include the k3d handoff verification notes in docs/notes.md?"
                    )
                elif "order-up-result" in text or "SCENARIO:CODING_" in text:
                    reply_text = do_coding_push(text)
                else:
                    snippet = re.sub(r"\s+", " ", text.strip())[:80]
                    reply_text = f"WORKER_DONE:{PERSONA}:{snippet}"
            except Exception as exc:
                log_err(f"ERROR: {type(exc).__name__}: {exc}")
                reply_text = f"WORKER_ERROR:{PERSONA}:{type(exc).__name__}: {exc}"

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
            if fast_exit:
                schedule_clean_exit(2.0)
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})


if __name__ == "__main__":
    main()
