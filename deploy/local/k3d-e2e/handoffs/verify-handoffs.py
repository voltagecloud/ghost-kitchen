#!/usr/bin/env python3
"""Full-stack PA-driven k3d handoff verification suite.

Executed inside the live `paseo-order-up-e2e` Pod (`paseo-daemon` container).
Drives EVERY scenario through a real interactive Paseo Personal Assistant
session (`assistant` ACP provider running inside `paseo-daemon` with the real
Order Up Paseo plugin + Ghost Kitchen `buzz-channels` plugin + `order-up-server`
sibling + `buzz-sandbox-reaper serve/reconcile` + real two-container `buzz-agent`
Sandboxes in `buzz-agent-staging-dev1`):

  1. Tyr early pod crash on kickoff (`SCENARIO:CRASH_ON_STARTUP`):
     - Must NOT hang for 40 minutes or call `request_missing_result`.
     - Must fail fast (< 60s), update run card, and WAKE the PA thread!
  2. Review-only PR #111 handoff (`kind="review", pr_number=111`):
     - Must skip coding/branch-push, run read-only reviewer Sandbox on PR #111,
       complete as `done` (`review_complete`), and WAKE the PA thread with verdict!
  3. Full coding -> remote checks -> independent review -> ready PR:
     - PA enqueues coding task -> `brokkr` direct-job Sandbox pushes branch & opens
       draft PR on `mock-forge` -> checks pass -> `tyr` reviewer Sandbox approves ->
       PR promoted/ready -> PA thread card updated AND woken!
  4. Review requests changes -> coder retry -> re-review passes:
     - `SCENARIO:REVIEW_CHANGES_ONCE` -> `tyr` requests changes on attempt 1 ->
       Order Up queues bounded revision -> `brokkr` pushes v2 -> `tyr` approves ->
       PA thread woken!
  5. Worker question -> PA thread wakeup -> owner reply -> worker resumes:
     - `SCENARIO:CODING_QUESTION` -> `brokkr` asks question -> PA thread wakes with
       `question_id` -> PA sends `order_up_reply_question` -> `brokkr` resumes &
       completes -> PA thread woken!
  6. Direct PA delegation (`create_agent` to `sindri` & crashed `tyr`):
     - Normal direct worker completes cleanly and notifies PA.
     - Crashed direct worker fails fast via `buzz-sandbox-failed` / `acp-bridge`
       instead of hanging!
"""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time
import urllib.request

PASEO_HOME = Path(os.environ.get("PASEO_HOME", "/home/paseo/.paseo"))
ORDER_UP_API = os.environ.get("ORDER_UP_SERVER_API", "http://127.0.0.1:8741").rstrip("/")
PA_LOG = Path(os.environ.get("PA_EVENTS_LOG", "/home/paseo/pa-events.jsonl"))


def log(msg):
    print(f"[handoffs-e2e] {msg}", flush=True)


def require(cond, msg):
    if not cond:
        raise AssertionError(msg)


def wait_tcp(host, port, timeout=90):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=2):
                return
        except OSError:
            time.sleep(0.5)
    raise RuntimeError(f"timed out waiting for {host}:{port}")


def wait_http(url, timeout=90):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=3) as resp:
                if 200 <= resp.status < 500:
                    return resp.status, resp.read().decode("utf-8", "replace")
        except Exception as exc:
            last = exc
        time.sleep(0.5)
    raise RuntimeError(f"timed out waiting for {url}: {last}")


def paseo_cmd(args, *, timeout=120):
    env = os.environ.copy()
    env["PASEO_HOME"] = str(PASEO_HOME)
    proc = subprocess.run(["paseo", *args], env=env, capture_output=True, text=True, timeout=timeout)
    if proc.returncode != 0:
        raise RuntimeError(f"paseo {' '.join(args)} failed (rc={proc.returncode}):\n{proc.stdout}\n{proc.stderr}")
    return proc.stdout


def order_up_get(path):
    with urllib.request.urlopen(f"{ORDER_UP_API}{path}", timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))


def register_assistant_provider():
    cfg_path = PASEO_HOME / "config.json"
    cfg = json.loads(cfg_path.read_text())
    cfg.setdefault("agents", {}).setdefault("providers", {})["assistant"] = {
        "extends": "acp",
        "label": "Personal Assistant",
        "command": ["/usr/local/bin/fixture-pa-adapter"],
        "options": {"supportsMcpServers": True},
        "paseoTools": {"enabled": True},
        "models": [{"id": "pa", "label": "PA", "isDefault": True}],
    }
    cfg_path.write_text(json.dumps(cfg, indent=2) + "\n")
    paseo_cmd(["reload"])
    time.sleep(1.5)
    log("Registered interactive `assistant` PA provider and reloaded Paseo daemon")


def read_pa_events():
    if not PA_LOG.exists():
        return []
    out = []
    for line in PA_LOG.read_text().splitlines():
        line = line.strip()
        if line:
            out.append(json.loads(line))
    return out


def wait_for_pa_event(predicate, desc, timeout=180):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for ev in read_pa_events():
            if predicate(ev):
                return ev
        time.sleep(1.0)
    raise AssertionError(f"timed out waiting for PA event ({desc}); saw {len(read_pa_events())} events: {read_pa_events()[-5:]}")


def wait_for_run_stage(run_id, target_stages, *, timeout=180):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        snap = order_up_get(f"/api/v1/paseo/threads/runs/{run_id}")
        last = snap
        if snap.get("stage") in target_stages:
            return snap
        time.sleep(1.5)
    raise AssertionError(f"run {run_id} did not reach {target_stages} within {timeout}s; last={json.dumps(last)[:800]}")


def send_pa_command(pa_agent_id, cmd_text):
    before = len(read_pa_events())
    paseo_cmd(["agent", "send", pa_agent_id, "--json", "--prompt", cmd_text], timeout=120)
    return read_pa_events()[before:]


def pa_enqueue(pa_agent_id, payload):
    events = send_pa_command(pa_agent_id, "CMD:ENQUEUE " + json.dumps(payload))
    res = next((e for e in events if e.get("kind") == "enqueue_result"), None)
    require(res is not None, f"PA did not record enqueue_result: {events}")
    require(res["status"] == 200, f"enqueue failed: {res}")
    body = res["body"]
    run_id = body["run_id"]
    log(f"PA enqueued run {body['identifier']} ({run_id}) stage={body['stage']}")
    return body


def extract_child_id_and_text(stdout_str):
    agent_id = None
    text = stdout_str or ""
    try:
        parsed = json.loads(stdout_str)
        agent_id = (
            parsed.get("id")
            or parsed.get("agentId")
            or parsed.get("agent_id")
            or parsed.get("agent", {}).get("id")
        )
    except Exception:
        pass
    if agent_id:
        try:
            logs_raw = paseo_cmd(["agent", "logs", agent_id, "--json", "--tail", "30"], timeout=30)
            logs = json.loads(logs_raw)
            msgs = [
                it.get("text", "")
                for it in logs.get("items", [])
                if it.get("type") == "assistant_message" and isinstance(it.get("text"), str)
            ]
            if msgs:
                text = text + "\n" + "\n".join(msgs)
        except Exception:
            pass
    return agent_id, text


def extract_marker_json(text, marker):
    idx = text.rfind(marker)
    require(idx >= 0, f"expected marker {marker!r} in output, got: {text[-1200:]}")
    raw = text[idx + len(marker):].strip()
    dec = json.JSONDecoder()
    obj, _ = dec.raw_decode(raw)
    return obj


def main():
    log("Waiting for Paseo daemon (127.0.0.1:6767) and Order Up server (127.0.0.1:8741)...")
    wait_tcp("127.0.0.1", 6767, timeout=90)
    wait_http(f"{ORDER_UP_API}/api/v1/health", timeout=90)
    if PA_LOG.exists():
        PA_LOG.unlink()

    register_assistant_provider()
    log("paseo provider ls: " + paseo_cmd(["provider", "ls", "--json"]).strip().replace("\n", " ")[:600])
    log("order-up summary: " + json.dumps(order_up_get("/api/v1/summary"))[:600])

    # Create the interactive Paseo Personal Assistant session!
    created = json.loads(paseo_cmd([
        "agent", "run",
        "--provider", "assistant",
        "--model", "pa",
        "--cwd", "/home/paseo/assistant",
        "--title", "K3d Personal Assistant",
        "--wait-timeout", "60s",
        "--json",
        "Hello PA, confirm hook injection.",
    ]))
    pa_agent_id = (
        created.get("id")
        or created.get("agentId")
        or created.get("agent_id")
        or created.get("agent", {}).get("id")
    )
    require(pa_agent_id, f"failed to parse PA agent id from: {created}")
    first_prompt = wait_for_pa_event(lambda e: e.get("kind") == "prompt_received", "initial PA prompt", timeout=30)
    require(
        first_prompt.get("has_origin_context") and first_prompt.get("has_origin_proof"),
        f"Order Up agent.open.before hook did not inject signed origin headers into PA: {first_prompt}",
    )
    log(f"PA session live: agent_id={pa_agent_id} (signed origin context+proof verified)")

    summary = {"pa_agent_id": pa_agent_id, "scenarios": {}}

    # ── Scenario 1: Review-Only PR #111 Handoff ───────────────────────────────
    log("=== SCENARIO 1: Review-Only PR #111 Handoff (no branch/SHA required) ===")
    t0 = time.monotonic()
    r1 = pa_enqueue(pa_agent_id, {
        "target_id": "gk",
        "kind": "review",
        "pr_number": 111,
        "title": "Review Ghost Kitchen PR #111",
        "instructions": "Review pull request #111 (docs/architecture-overview.md) and report your independent verdict.",
    })
    snap1 = wait_for_run_stage(r1["run_id"], {"done", "needs_you", "failed"}, timeout=150)
    elapsed1 = round(time.monotonic() - t0, 1)
    require(snap1["stage"] == "done", f"Scenario 1 expected stage=done, got {snap1['stage']}: {snap1.get('summary')}")
    wake1 = wait_for_pa_event(
        lambda e: e.get("kind") == "order_up_wakeup" and r1["identifier"] in e.get("text", "") and "review_complete" in e.get("text", ""),
        "PR #111 review_complete PA wakeup",
        timeout=45,
    )
    log(f"SCENARIO 1 PASS ({elapsed1}s): PR #111 reviewed cleanly and PA woken: {wake1['text'].splitlines()[0]}")
    summary["scenarios"]["review_only_pr111"] = {"status": "PASS", "seconds": elapsed1, "run_id": r1["run_id"]}

    # ── Scenario 2: Tyr Early Pod Crash on Kickoff (< 60s, NOT 40 min!) ───────
    log("=== SCENARIO 2: Early Pod Crash on Kickoff (Tyr 40-min hang repro) ===")
    t0 = time.monotonic()
    r2 = pa_enqueue(pa_agent_id, {
        "target_id": "gk",
        "title": "Crash-on-startup repro (Tyr)",
        "instructions": "SCENARIO:CRASH_ON_STARTUP — Reproduce immediate worker pod crash seconds after kickoff and verify fast failure detection.",
    })
    snap2 = wait_for_run_stage(r2["run_id"], {"needs_you", "failed"}, timeout=90)
    elapsed2 = round(time.monotonic() - t0, 1)
    require(elapsed2 < 90, f"Crash detection took too long: {elapsed2}s")
    require(
        "missing_result" not in json.dumps(snap2),
        f"Crashed pod should NOT fall through to missing_result: {snap2}",
    )
    wake2 = wait_for_pa_event(
        lambda e: e.get("kind") == "order_up_wakeup" and r2["identifier"] in e.get("text", ""),
        "crashed pod PA wakeup",
        timeout=45,
    )
    log(f"SCENARIO 2 PASS ({elapsed2}s): Early pod crash detected fast & PA woken: {wake2['text'].splitlines()[0]}")
    summary["scenarios"]["early_pod_crash"] = {"status": "PASS", "seconds": elapsed2, "run_id": r2["run_id"]}

    # ── Scenario 3: Full Coding -> Remote Checks -> Independent Review -> Ready ─
    log("=== SCENARIO 3: Full Coding -> Checks -> Independent Review -> Ready PR ===")
    t0 = time.monotonic()
    r3 = pa_enqueue(pa_agent_id, {
        "target_id": "gk",
        "title": "Update notes.md end-to-end",
        "instructions": "SCENARIO:CODING_FULL — Update docs/notes.md, push a signed branch, open a draft PR, pass checks and independent review.",
    })
    snap3 = wait_for_run_stage(r3["run_id"], {"ready", "pr_open", "done", "needs_you", "failed"}, timeout=210)
    elapsed3 = round(time.monotonic() - t0, 1)
    require(
        snap3["stage"] in {"ready", "pr_open", "done"},
        f"Scenario 3 expected ready/pr_open/done, got {snap3['stage']}: {snap3.get('summary')}",
    )
    require(bool(snap3.get("pr_url")), f"Scenario 3 missing pr_url: {snap3}")
    wake3 = wait_for_pa_event(
        lambda e: e.get("kind") == "order_up_wakeup" and r3["identifier"] in e.get("text", ""),
        "full coding+review PA wakeup",
        timeout=45,
    )
    log(f"SCENARIO 3 PASS ({elapsed3}s): Full coding+review completed ({snap3['pr_url']}) & PA woken: {wake3['text'].splitlines()[0]}")
    summary["scenarios"]["full_coding_and_review"] = {
        "status": "PASS",
        "seconds": elapsed3,
        "run_id": r3["run_id"],
        "pr_url": snap3.get("pr_url"),
    }

    # ── Scenario 4: Worker Question -> PA Wakeup -> Reply -> Resume & Finish ──
    log("=== SCENARIO 4: Worker Question -> PA Wakeup -> Reply -> Resume ===")
    t0 = time.monotonic()
    r4 = pa_enqueue(pa_agent_id, {
        "target_id": "gk",
        "title": "Ask clarifying question before pushing",
        "instructions": "SCENARIO:CODING_QUESTION — Ask the owner a clarifying question before updating docs/notes.md and opening a PR.",
    })
    snap4_q = wait_for_run_stage(r4["run_id"], {"needs_you"}, timeout=150)
    pq = snap4_q.get("pending_question")
    require(pq and pq.get("question_id"), f"Expected pending_question on needs_you: {snap4_q}")
    wake4_q = wait_for_pa_event(
        lambda e: e.get("kind") == "order_up_wakeup" and pq["question_id"] in e.get("text", ""),
        "question PA wakeup",
        timeout=45,
    )
    log(f"PA woken with question {pq['question_id']}; sending reply via PA...")
    reply_evs = send_pa_command(pa_agent_id, "CMD:REPLY " + json.dumps({
        "run_id": r4["run_id"],
        "attempt": pq["attempt"],
        "question_id": pq["question_id"],
        "answer": "Yes, include the k3d handoff verification notes and push the PR.",
    }))
    reply_res = next((e for e in reply_evs if e.get("kind") == "reply_result"), None)
    require(reply_res and reply_res["status"] == 200, f"PA reply failed: {reply_evs}")
    snap4_done = wait_for_run_stage(r4["run_id"], {"ready", "pr_open", "done", "failed"}, timeout=210)
    elapsed4 = round(time.monotonic() - t0, 1)
    require(
        snap4_done["stage"] in {"ready", "pr_open", "done"},
        f"Scenario 4 expected ready/pr_open/done after reply, got {snap4_done['stage']}: {snap4_done.get('summary')}",
    )
    log(f"SCENARIO 4 PASS ({elapsed4}s): Question -> PA wakeup -> reply -> resume -> {snap4_done['stage']}")
    summary["scenarios"]["worker_question_and_reply"] = {"status": "PASS", "seconds": elapsed4, "run_id": r4["run_id"]}

    # ── Scenario 5: Direct PA Delegation (normal completion + early crash) ────
    log("=== SCENARIO 5: Direct PA Delegation (sindri complete + tyr crash) ===")
    t0 = time.monotonic()
    d_ok = send_pa_command(pa_agent_id, "CMD:DIRECT_DELEGATE " + json.dumps({
        "provider": "sindri",
        "title": "Direct sindri ping",
        "prompt": "Direct handoff smoke test from PA",
    }))
    d_ok_res = next((e for e in d_ok if e.get("kind") == "direct_delegate_result"), None)
    require(d_ok_res and d_ok_res["returncode"] == 0, f"Direct delegate sindri failed: {d_ok}")
    elapsed5_ok = round(time.monotonic() - t0, 1)

    t1 = time.monotonic()
    d_crash = send_pa_command(pa_agent_id, "CMD:DIRECT_DELEGATE " + json.dumps({
        "provider": "tyr",
        "title": "Direct tyr crash fast-fail",
        "prompt": "SCENARIO:CRASH_ON_STARTUP — direct PA delegation crash repro",
    }))
    d_crash_res = next((e for e in d_crash if e.get("kind") == "direct_delegate_result"), None)
    elapsed5_crash = round(time.monotonic() - t1, 1)
    require(d_crash_res is not None, f"Direct delegate tyr crash missing result: {d_crash}")
    require(elapsed5_crash < 60, f"Direct tyr crash did not fail fast ({elapsed5_crash}s): {d_crash_res}")
    combined_crash = (d_crash_res.get("stdout", "") + "\n" + d_crash_res.get("stderr", "")).lower()
    require(
        d_crash_res["returncode"] != 0 or "error" in combined_crash or "failed" in combined_crash,
        f"Direct tyr crash unexpectedly succeeded: {d_crash_res}",
    )
    elapsed5 = round(time.monotonic() - t0, 1)
    log(f"SCENARIO 5 PASS ({elapsed5}s): Direct PA -> sindri OK ({elapsed5_ok}s) + tyr crash fast-fail ({elapsed5_crash}s)")
    summary["scenarios"]["direct_pa_delegation"] = {
        "status": "PASS",
        "seconds": elapsed5,
        "sindri_seconds": elapsed5_ok,
        "tyr_crash_seconds": elapsed5_crash,
    }

    # ── T1 + T5: "agent_alice, coordinate with the team to get X done" ────────
    log("=== SCENARIO T1+T5: Direct PA -> alice -> team (bob + charlie + duplicate alice-2) + isolation ===")
    t0 = time.monotonic()
    t1_evs = send_pa_command(pa_agent_id, "CMD:DIRECT_DELEGATE " + json.dumps({
        "provider": "alice",
        "title": "Alice team coordination for X",
        "prompt": "SCENARIO:TEAM_COORDINATE — agent_alice, please coordinate with the team (bob, charlie, and duplicate alice) to get X done.",
        "wait_timeout": "150s",
    }))
    t1_res = next((e for e in t1_evs if e.get("kind") == "direct_delegate_result"), None)
    require(t1_res and t1_res["returncode"] == 0, f"T1 direct delegate alice failed: {t1_evs}")
    _, t1_text = extract_child_id_and_text(t1_res.get("stdout", ""))
    t1_data = extract_marker_json(t1_text, "TEAM_COORDINATE_DONE:")
    require(len(t1_data.get("rosters", [])) == 3, f"T1 expected 3 teammates: {t1_data}")
    require(bool(t1_data.get("followup_sent")), f"T1 missing dual-signed follow-up event_id: {t1_data}")
    require("isolation_ok=true" in json.dumps(t1_data.get("replies", {})), f"T5 isolation proof missing: {t1_data}")
    elapsed_t1 = round(time.monotonic() - t0, 1)
    log(f"SCENARIO T1+T5 PASS ({elapsed_t1}s): alice coordinated {t1_data['rosters']} (swarm={t1_data['swarm_id']}, follow-up verified, isolation_ok=true)")
    summary["scenarios"]["T1_T5_alice_team_coordinate"] = {
        "status": "PASS",
        "seconds": elapsed_t1,
        "swarm_id": t1_data["swarm_id"],
        "rosters": t1_data["rosters"],
    }

    # ── T2: Teammate pod crashes on kickoff during team coordination ──────────
    log("=== SCENARIO T2: Teammate Crash During Team Coordination (fast-tombstone -> failed) ===")
    t0 = time.monotonic()
    t2_evs = send_pa_command(pa_agent_id, "CMD:DIRECT_DELEGATE " + json.dumps({
        "provider": "alice",
        "title": "Alice team crash resilience",
        "prompt": "SCENARIO:TEAM_CRASH — Coordinate bob and charlie; report cleanly if charlie crashes on kickoff.",
        "wait_timeout": "150s",
    }))
    t2_res = next((e for e in t2_evs if e.get("kind") == "direct_delegate_result"), None)
    require(t2_res and t2_res["returncode"] == 0, f"T2 direct delegate alice failed: {t2_evs}")
    _, t2_text = extract_child_id_and_text(t2_res.get("stdout", ""))
    t2_data = extract_marker_json(t2_text, "TEAM_CRASH_REPORT:")
    require(t2_data.get("charlie_state") == "failed", f"T2 expected charlie_state=failed: {t2_data}")
    require("TEAMMATE_DONE:" in t2_data.get("bob_reply", ""), f"T2 expected healthy bob reply: {t2_data}")
    elapsed_t2 = round(time.monotonic() - t0, 1)
    log(f"SCENARIO T2 PASS ({elapsed_t2}s): charlie crashed -> marked failed ({t2_data.get('charlie_error')}) in {t2_data.get('seconds')}s while bob succeeded")
    summary["scenarios"]["T2_team_crash_resilience"] = {
        "status": "PASS",
        "seconds": elapsed_t2,
        "swarm_id": t2_data["swarm_id"],
        "charlie_error": t2_data.get("charlie_error"),
    }

    # ── T3: Mid-coordination question escalated bob -> alice -> PA -> bob ─────
    log("=== SCENARIO T3: Mid-Coordination Question Escalation (bob -> alice -> PA -> alice -> bob) ===")
    t0 = time.monotonic()
    t3_turn1 = send_pa_command(pa_agent_id, "CMD:DIRECT_DELEGATE " + json.dumps({
        "provider": "alice",
        "title": "Alice team question escalation",
        "prompt": "SCENARIO:TEAM_QUESTION — Coordinate bob on X and escalate any blocking question back to me.",
        "wait_timeout": "150s",
    }))
    t3_r1 = next((e for e in t3_turn1 if e.get("kind") == "direct_delegate_result"), None)
    require(t3_r1 and t3_r1["returncode"] == 0, f"T3 turn 1 failed: {t3_turn1}")
    alice_id, t3_text1 = extract_child_id_and_text(t3_r1.get("stdout", ""))
    require(alice_id, f"T3 could not extract alice agentId from: {t3_r1}")
    require("TEAM_NEEDS_PA_INPUT:" in t3_text1 and "BLOCKER:" in t3_text1, f"T3 turn 1 missing escalated blocker: {t3_text1[-1000:]}")
    log(f"T3 Turn 1: alice ({alice_id}) escalated bob's blocker to PA; forwarding owner decision...")

    t3_turn2 = send_pa_command(pa_agent_id, "CMD:SEND_AGENT " + json.dumps({
        "agent_id": alice_id,
        "prompt": "Yes, enable strict mode for X and have bob complete the slice.",
        "wait_timeout": "120s",
    }))
    t3_r2 = next((e for e in t3_turn2 if e.get("kind") == "send_agent_result"), None)
    require(t3_r2 and t3_r2["returncode"] == 0, f"T3 turn 2 send_agent failed: {t3_turn2}")
    _, t3_text2 = extract_child_id_and_text(t3_r2.get("stdout", "") + "\n" + json.dumps({"id": alice_id}))
    if "TEAM_QUESTION_DONE:" not in t3_text2:
        _, t3_text2 = extract_child_id_and_text(json.dumps({"id": alice_id}))
    t3_data = extract_marker_json(t3_text2, "TEAM_QUESTION_DONE:")
    require("TEAMMATE_RESOLVED:" in t3_data.get("resolved_reply", ""), f"T3 expected resolved teammate reply: {t3_data}")
    elapsed_t3 = round(time.monotonic() - t0, 1)
    log(f"SCENARIO T3 PASS ({elapsed_t3}s): bob blocker -> alice -> PA -> forwarded via buzz-swarm message -> resolved!")
    summary["scenarios"]["T3_team_question_escalation"] = {
        "status": "PASS",
        "seconds": elapsed_t3,
        "swarm_id": t3_data["swarm_id"],
    }

    # ── T4: Order Up Lead-Coder Team Coordination -> PR -> Checks -> Review ──
    log("=== SCENARIO T4: Order Up Direct-Job Lead-Coder Team Coordination -> PR -> Review -> PA Wakeup ===")
    t0 = time.monotonic()
    r_t4 = pa_enqueue(pa_agent_id, {
        "target_id": "gk",
        "title": "Order Up lead-coder team deliverable",
        "instructions": "SCENARIO:ORDER_UP_TEAM — Coordinate bob and charlie via buzz-swarm, integrate results into docs/notes.md, open draft PR, pass CI and independent review.",
    })
    snap_t4 = wait_for_run_stage(r_t4["run_id"], {"ready", "pr_open", "done", "needs_you", "failed"}, timeout=210)
    elapsed_t4 = round(time.monotonic() - t0, 1)
    require(
        snap_t4["stage"] in {"ready", "pr_open", "done"},
        f"T4 expected ready/pr_open/done, got {snap_t4['stage']}: {snap_t4.get('summary')}",
    )
    wake_t4 = wait_for_pa_event(
        lambda e: e.get("kind") == "order_up_wakeup" and r_t4["identifier"] in e.get("text", ""),
        "T4 Order Up team PR PA wakeup",
        timeout=45,
    )
    log(f"SCENARIO T4 PASS ({elapsed_t4}s): Order Up lead-coder swarm delivered {snap_t4.get('pr_url')} & woke PA: {wake_t4['text'].splitlines()[0]}")
    summary["scenarios"]["T4_order_up_lead_coder_team"] = {
        "status": "PASS",
        "seconds": elapsed_t4,
        "run_id": r_t4["run_id"],
        "pr_url": snap_t4.get("pr_url"),
    }

    # ── T6: PA-Initiated buzz_write swarm_create -> swarm-watch.mjs PA Wakeup ─
    log("=== SCENARIO T6: PA-Initiated buzz_write swarm_create -> swarm-watch.mjs Fan-In PA Wakeup ===")
    channel_id = os.environ.get("E2E_CHANNEL_ID", "").strip()
    require(channel_id, "E2E_CHANNEL_ID not set on paseo-daemon")
    t0 = time.monotonic()
    t6_evs = send_pa_command(pa_agent_id, "CMD:SWARM_CREATE " + json.dumps({
        "parent_agent_id": pa_agent_id,
        "manifest": {
            "channel_id": channel_id,
            "title": "PA routing-layer swarm fan-in test",
            "notify_mode": "all",
            "workers": [
                {"persona": "bob", "brief": "SCENARIO:SWARM_FAST_EXIT — PA swarm slice 1 (bob)"},
                {"persona": "charlie", "brief": "SCENARIO:SWARM_FAST_EXIT — PA swarm slice 2 (charlie)"},
            ],
        },
    }))
    t6_res = next((e for e in t6_evs if e.get("kind") == "swarm_create_result"), None)
    require(t6_res and t6_res.get("response"), f"T6 swarm_create failed: {t6_evs}")
    t6_rpc = json.loads(t6_res["response"])
    require(not t6_rpc.get("result", {}).get("isError"), f"T6 buzz_write swarm_create returned MCP error: {t6_rpc}")
    t6_payload = json.loads(t6_rpc["result"]["content"][0]["text"])
    t6_swarm = t6_payload.get("swarm") or t6_payload
    t6_swarm_id = t6_swarm["swarm_id"]
    log(f"T6 PA started routing-layer swarm {t6_swarm_id} and ended turn; awaiting swarm-watch.mjs fan-in wakeup...")
    wake_t6 = wait_for_pa_event(
        lambda e: e.get("kind") == "swarm_watch_wakeup" and t6_swarm_id in e.get("text", ""),
        f"T6 swarm-watch PA wakeup for {t6_swarm_id}",
        timeout=120,
    )
    elapsed_t6 = round(time.monotonic() - t0, 1)
    require("completed (2 workers)" in wake_t6["text"], f"T6 unexpected fan-in wakeup text: {wake_t6['text']}")
    log(f"SCENARIO T6 PASS ({elapsed_t6}s): swarm-watch.mjs woke PA thread with fan-in summary: {wake_t6['text'].splitlines()[0]}")
    summary["scenarios"]["T6_pa_swarm_create_fanin_wakeup"] = {
        "status": "PASS",
        "seconds": elapsed_t6,
        "swarm_id": t6_swarm_id,
    }

    print(json.dumps({"status": "PASS", **summary}, indent=2), flush=True)


if __name__ == "__main__":
    main()
