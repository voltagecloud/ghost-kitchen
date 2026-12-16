"""Run the hosted launcher and a pinned Codex against the worker's synthetic TLS broker."""
import json
import os
from pathlib import Path
from queue import Queue
import runpy
import subprocess
import tempfile
import uuid
from threading import Thread

here = Path(__file__).resolve().parent
fixture = runpy.run_path(str(here.parent / "buzz-agent/test-codex-login.py"))["BootstrapTests"]
binary = Path(os.environ["BUZZ_TEST_CODEX"]).resolve()
fixture.setUpClass()
try:
    case = fixture()
    case.setUp()
    case.bundle["refresh_token"] = case.cookie.removesuffix("seed") + str(uuid.uuid4())
    fixture.response = json.dumps(case.bundle).encode()
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "codex-login.json").write_text(json.dumps(case.login))
        script = """
          import { launch } from "./shared-login.mjs";
          const result = await launch(["app-server"], {
            credentialsFile: process.env.HOME + "/codex-login.json",
            root: process.env.HOME + "/runtime", binary: process.argv[1],
          });
          process.exitCode = result.code ?? 1;
        """
        with subprocess.Popen(
            ["node", "--input-type=module", "-e", script, str(binary)], cwd=here,
            env={"HOME": directory, "PASEO_CREDENTIALS_DIR": directory, "PATH": os.environ["PATH"]},
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        ) as client:
            replies = Queue()
            reader = Thread(target=lambda: [replies.put(line) for line in client.stdout], daemon=True)
            reader.start()

            def request(identifier, method, params):
                client.stdin.write(json.dumps(dict(id=identifier, method=method, params=params)) + "\n")
                client.stdin.flush()
                for _ in range(100):
                    frame = json.loads(replies.get(timeout=15))
                    if frame.get("id") == identifier:
                        assert "result" in frame, "native request failed"
                        return frame["result"]
                raise AssertionError("missing reply")

            try:
                request(1, "initialize", {"clientInfo": {"name": "hosted-test", "version": "1.0"}})
                client.stdin.write('{"method":"initialized"}\n')
                for number in (2, 3):
                    auth = request(number, "getAuthStatus", {"refreshToken": True, "includeToken": False})
                    assert auth["authMethod"] == "chatgpt"
                assert len(case.requests) >= 2
                assert case.requests[0]["refresh_token"] == case.cookie
                assert case.requests[-1]["refresh_token"] == case.bundle["refresh_token"]
            finally:
                client.stdin.close()
                try:
                    client.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    client.terminate()
                    client.wait(timeout=10)
                reader.join(timeout=2)
        assert not list((root / "runtime").iterdir())
finally:
    fixture.tearDownClass()
