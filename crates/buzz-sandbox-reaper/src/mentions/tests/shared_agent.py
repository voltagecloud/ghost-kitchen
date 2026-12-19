"""Bounded ACP test adapter. Real Buzz CLI and harness perform all routing."""
import ctypes
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import time

if sys.platform == "linux":
    ctypes.CDLL(None).prctl(1, 9)  # Do not survive a failed test's harness.


def send(value):
    print(json.dumps(value), flush=True)


for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    method = message.get("method")
    result = {}
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {},
                  "agentInfo": {"name": "shared-fixture", "version": "1"}}
    elif method == "session/new":
        result = {"sessionId": "shared-fixture"}
    elif method == "session/prompt":
        with Path("model-prompts.jsonl").open("a") as capture:
            capture.write(json.dumps(message) + "\n")
        hint = re.search(r"SHARED_GATEWAY_HINT:[a-f0-9-]+", json.dumps(message))
        response = ("shared fixture received " + hint.group(0)) if hint else "shared fixture completed"
        marker = Path("model-turns")
        count = int(marker.read_text()) if marker.exists() else 0
        marker.write_text(str(count + 1))
        if count == 0 and Path("hold-first-turn").exists():
            Path("model-busy").write_text("1")
            deadline = time.monotonic() + 30
            while not Path("release-first-turn").exists():
                if time.monotonic() >= deadline:
                    raise TimeoutError("fixture did not release the running model turn")
                time.sleep(0.02)
            Path("model-busy").unlink()
        if os.environ.get("SHARED_FIXTURE_TARGET") and count == 0:
            subprocess.run([os.environ["SHARED_FIXTURE_CLI"], "agents", "handoff",
                            os.environ["SHARED_FIXTURE_TARGET"], "--from",
                            os.environ["SHARED_FIXTURE_FROM"], "--message",
                            "shared fixture handoff"], check=True, timeout=15,
                           stdout=subprocess.DEVNULL)
        if os.environ.get("SHARED_FIXTURE_RETURN") and count == 0:
            prompts = [part["text"] for part in message["params"]["prompt"] if "text" in part]
            handoffs = re.findall(r"buzz agents return --from ([a-f0-9]{64}) --message -",
                                  "\n".join(prompts))
            if len(handoffs) != 1:
                raise ValueError("expected exactly one handoff in the worker prompt")
            command = ["agents", "return", "--from", handoffs[0], "--message", response]
        else:
            command = ["messages", "send", "--channel", os.environ["SHARED_FIXTURE_CHANNEL"],
                       "--reply-to", os.environ["SHARED_FIXTURE_FROM"], "--content", response]
        subprocess.run([os.environ["SHARED_FIXTURE_CLI"], *command], check=True,
                       timeout=15, stdout=subprocess.DEVNULL)
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "shared-fixture", "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": response}}}})
        result = {"stopReason": "end_turn"}
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})
