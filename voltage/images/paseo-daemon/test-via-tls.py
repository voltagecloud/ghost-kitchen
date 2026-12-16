#!/usr/bin/env python3
"""Exercise the production via wrapper against a local CA-signed HTTPS fixture.
Requires Python, openssl and via 0.6.1 at /opt/agent-tools/via. No vault access.
"""
import http.server
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
import time


def main():
    wrapper = Path(__file__).with_name("via.sh").resolve()
    with tempfile.TemporaryDirectory(prefix="paseo-via-tls-") as directory:
        root = Path(directory)
        config = root / ".config/paseo"
        config.mkdir(parents=True)
        cert, key = root / "fixture.crt", root / "fixture.key"
        ca, ca_key = root / "ca.crt", root / "ca.key"
        subprocess.run([
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
            "-keyout", str(ca_key), "-out", str(ca), "-days", "1",
            "-subj", "/CN=Paseo fixture CA", "-addext", "basicConstraints=critical,CA:TRUE",
        ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        csr = root / "leaf.csr"
        extensions = root / "leaf.ext"
        extensions.write_text("subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\n")
        for command in [
            ["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key),
             "-out", str(csr), "-subj", "/CN=localhost"],
            ["openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca), "-CAkey", str(ca_key),
             "-CAcreateserial", "-out", str(cert), "-days", "1", "-extfile", str(extensions)],
        ]:
            subprocess.run(command, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(b'{"fixture":"trusted"}')))
                self.end_headers()
                self.wfile.write(b'{"fixture":"trusted"}')

            def log_message(self, *_args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        (config / "via.toml").write_text(f'''version = 1
[providers.fixture]
type = "1password"
[services.fixture]
provider = "fixture"
[services.fixture.commands.api]
mode = "rest"
base_url = "https://localhost:{server.server_port}"
''')
        env = {
            "HOME": str(root), "PATH": os.defpath,
            "VIA_DAEMON_SOCKET": str(root / "via.sock"),
        }
        def call(cwd=None, environment=None):
            return subprocess.run(["sh", str(wrapper), "fixture", "api", "/"],
                                  cwd=cwd, env=env if environment is None else environment,
                                  capture_output=True, text=True, timeout=15)
        try:
            rejected = call()
            assert rejected.returncode != 0, "untrusted CA was accepted"
            (config / "kube-ca.crt").write_bytes(ca.read_bytes())
            trusted = call()
            assert trusted.returncode == 0, trusted.stderr
            assert '"trusted"' in trusted.stdout, trusted.stdout
            hostile = root / "hostile-repository"
            hostile.mkdir()
            marker = root / "repository-module-executed"
            (hostile / "pathlib.py").write_text(
                f"open({str(marker)!r}, 'w').write('executed')\n"
                "raise RuntimeError('repository module must not be imported')\n")
            for cwd, environment in [
                (hostile, env),
                (None, {**env, "PYTHONPATH": str(hostile)}),
            ]:
                isolated = call(cwd=cwd, environment=environment)
                assert not marker.exists(), "repository module was imported"
                assert isolated.returncode == 0, isolated.stderr
                assert '"trusted"' in isolated.stdout, isolated.stdout
            bundle = root / ".cache/paseo/ca-bundle.pem"
            system_roots = Path("/etc/ssl/certs/ca-certificates.crt").read_bytes()
            assert bundle.read_bytes() == system_roots + ca.read_bytes()
            assert bundle.stat().st_mode & 0o777 == 0o600
            original_inode = bundle.stat().st_ino
            original_mtime = bundle.stat().st_mtime_ns
            assert call().returncode == 0
            assert bundle.stat().st_ino == original_inode, "unchanged roots rebuilt the cache"
            assert bundle.stat().st_mtime_ns == original_mtime
            source = config / "kube-ca.crt"
            # Change the mounted CA contents while retaining a valid root.
            rotated_ca = ca.read_bytes() + b"\n"
            source.write_bytes(rotated_ca)
            # Preserved timestamps must not hide a replaced ConfigMap payload.
            os.utime(source, ns=(original_mtime, original_mtime))
            assert call().returncode == 0, "rotated CA request failed"
            assert bundle.read_bytes() == system_roots + rotated_ca
            assert bundle.stat().st_ino != original_inode, "CA rotation was not atomic"
            # Pause the production snapshot seam to force overlapping rotations.
            race_stub = root / "race-via"
            race_stub.write_text("#!/bin/sh\nexit 0\n")
            race_stub.chmod(0o700)
            race_wrapper = root / "race-wrapper"
            snapshot_line = '    contents = Path("/etc/ssl/certs/ca-certificates.crt").read_bytes() + source.read_bytes()'
            production = wrapper.read_text()
            assert production.count(snapshot_line) == 1
            pause_code = """
    if os.environ.get("PAUSE_SNAPSHOT"):
        import time
        Path(os.environ["SNAPSHOT_READY"]).touch()
        deadline = time.monotonic() + 10
        while not Path(os.environ["SNAPSHOT_RELEASE"]).exists():
            if time.monotonic() > deadline:
                raise TimeoutError("snapshot fixture was not released")
            time.sleep(0.01)
"""
            race_wrapper.write_text(production.replace("/opt/agent-tools/via", str(race_stub))
                                    .replace(snapshot_line, snapshot_line + pause_code))
            ready, release = root / "snapshot-ready", root / "snapshot-release"
            older = subprocess.Popen(["sh", str(race_wrapper)], env={**env,
                "PAUSE_SNAPSHOT": "1", "SNAPSHOT_READY": str(ready), "SNAPSHOT_RELEASE": str(release)})
            newer = None
            try:
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                assert ready.exists(), "older refresh did not reach its snapshot"
                concurrent_ca = rotated_ca + b"\n"
                source.write_bytes(concurrent_ca)
                os.utime(source, ns=(original_mtime, original_mtime))
                newer = subprocess.Popen(["sh", str(race_wrapper)], env=env)
                try:
                    newer.wait(timeout=0.25)
                    raise AssertionError("newer refresh bypassed the cache lock")
                except subprocess.TimeoutExpired:
                    pass
                release.touch()
                assert older.wait(timeout=5) == 0
                assert newer.wait(timeout=5) == 0
                assert bundle.read_bytes() == system_roots + concurrent_ca, "old snapshot rolled back the cache"
            finally:
                release.touch()
                for process in [older, newer]:
                    if process is not None and process.poll() is None:
                        process.kill()
                        process.wait(timeout=5)
            # Fake only the via executable to observe the wrapper's process boundary.
            stub = root / "via-fixture"
            stub.write_text("#!/usr/bin/python3\nimport os,sys\n"
                            "assert os.getsid(0) == int(os.environ['EXPECTED_SESSION'])\n"
                            "assert os.getpid() == int(os.environ['EXPECTED_WRAPPER_PID'])\n"
                            "assert sys.stdin.read() == 'stdin fixture\\n'\n"
                            "print('stdin and session preserved')\n")
            stub.chmod(0o700)
            fixture_wrapper = root / "via-wrapper"
            fixture_wrapper.write_text(wrapper.read_text().replace("/opt/agent-tools/via", str(stub)))
            for with_ca in [True, False]:
                if not with_ca:
                    source.unlink()
                observed = subprocess.run(["sh", "-c",
                    'export EXPECTED_WRAPPER_PID=$$; exec sh "$1"', "fixture", str(fixture_wrapper)],
                    env={**env, "EXPECTED_SESSION": str(os.getsid(0))}, input="stdin fixture\n",
                    text=True, capture_output=True, timeout=5)
                assert observed.returncode == 0, observed.stderr
                assert "stdin and session preserved" in observed.stdout
            assert call().returncode != 0, "removed CA was still trusted"
            print("PASS: via rejects unknown CA, accepts combined roots, rejects removed CA; system roots preserved; atomic cache reuse and serialized CA rotation; stdin, PID and session preserved; hostile cwd and PYTHONPATH ignored")
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


if __name__ == "__main__":
    main()
