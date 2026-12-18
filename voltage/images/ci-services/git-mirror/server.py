#!/usr/bin/env python3
"""Dual-port TLS Git Smart HTTP mirror (:8444 RO fetch, :8443 authenticated verify-ref push)."""

import base64
import hmac
import json
import os
import re
import signal
import ssl
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
GIT_BACKEND = "/usr/lib/git-core/git-http-backend"
MAX_BODY = 256 * 1024 * 1024


def parse_host_port(addr: str) -> tuple[str, int]:
    host, _, port_s = addr.rpartition(":")
    return (host or "0.0.0.0"), int(port_s)


def load_token(path: str) -> str:
    return Path(path).read_text(encoding="utf-8").strip()


def install_pre_receive_hook(bare_dir: Path, allowed_prefix: str) -> None:
    hooks_dir = bare_dir / "hooks"
    hooks_dir.mkdir(parents=True, exist_ok=True)
    hook = hooks_dir / "pre-receive"
    hook.write_text(
        f"""#!/bin/sh
set -eu
prefix={json.dumps(allowed_prefix)}
while read -r old new ref; do
  case "$ref" in
    "$prefix"*) ;;
    *) echo "rejected: only $prefix* may be pushed (got $ref)" >&2; exit 1 ;;
  esac
  if [ "$new" = "0000000000000000000000000000000000000000" ]; then
    echo "rejected: ref deletion forbidden for $ref" >&2
    exit 1
  fi
done
""",
        encoding="utf-8",
    )
    hook.chmod(0o755)


def ensure_bare_repo(repos_dir: Path, repo: dict, allowed_prefix: str) -> Path:
    repository = repo["repository"]
    ref = repo.get("read_only_ref")
    if ref is not None and not re.fullmatch(r"[a-f0-9]{40}|refs/heads/[a-zA-Z0-9_-]+", ref):
        raise ValueError("invalid dependency revision")
    if not REPO_RE.fullmatch(repository):
        raise ValueError(f"invalid repository slug: {repository}")
    bare = (repos_dir / f"{repository}.git").resolve()
    if not bare.is_relative_to(repos_dir.resolve()):
        raise ValueError("repository escapes repos_dir")
    if not (bare / "HEAD").is_file():
        bare.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    subprocess.run(["git", "-C", str(bare), "config", "http.uploadpack", "true"], check=True)
    git = ["git", "-C", str(bare)]
    subprocess.run([*git, "config", "http.receivepack", "false" if ref else "true"], check=True)
    if ref:
        subprocess.run([*git, "symbolic-ref", "HEAD", "refs/heads/upstream"], check=True)
    else:
        install_pre_receive_hook(bare, allowed_prefix)
    return bare


def verify_push_auth(header_val: str | None, expected_token: str) -> bool:
    if not header_val or not expected_token:
        return False
    if header_val.startswith("Bearer "):
        return hmac.compare_digest(header_val[7:].strip(), expected_token)
    if header_val.startswith("Basic "):
        try:
            decoded = base64.b64decode(header_val[6:].strip()).decode("utf-8")
        except Exception:
            return False
        _, _, password = decoded.partition(":")
        return hmac.compare_digest(password, expected_token)
    return False


def is_receive_pack(path: str, query: str) -> bool:
    decoded = unquote(path)
    if decoded.endswith("/git-receive-pack") or "/git-receive-pack/" in decoded:
        return True
    services = parse_qs(query).get("service", [])
    return any(s == "git-receive-pack" for s in services)


def read_request_body(rfile, headers) -> tuple[int | None, bytes]:
    te = headers.get("Transfer-Encoding", "").strip().lower()
    if te:
        if te != "chunked":
            return 501, b""
        buf = bytearray()
        while True:
            size_line = rfile.readline(64)
            if not size_line:
                return 400, b""
            size_hex = size_line.split(b";", 1)[0].strip()
            try:
                chunk_len = int(size_hex, 16)
            except ValueError:
                return 400, b""
            if chunk_len < 0 or len(buf) + chunk_len > MAX_BODY:
                return 413, b""
            if chunk_len == 0:
                while True:
                    trailer = rfile.readline(4096)
                    if trailer in (b"", b"\r\n", b"\n"):
                        break
                break
            chunk = rfile.read(chunk_len)
            if len(chunk) != chunk_len:
                return 400, b""
            buf.extend(chunk)
            crlf = rfile.read(2)
            if crlf != b"\r\n":
                return 400, b""
        return None, bytes(buf)

    raw_cl = headers.get("Content-Length")
    if raw_cl is None or raw_cl == "":
        return None, b""
    try:
        cl = int(raw_cl)
    except ValueError:
        return 400, b""
    if cl < 0:
        return 400, b""
    if cl > MAX_BODY:
        return 413, b""
    body = rfile.read(cl) if cl > 0 else b""
    if len(body) != cl:
        return 400, b""
    return None, body


class TLSThreadingHTTPServer(ThreadingHTTPServer):
    def __init__(self, server_address, RequestHandlerClass, tls_ctx: ssl.SSLContext):
        super().__init__(server_address, RequestHandlerClass)
        self.tls_ctx = tls_ctx
        self.socket = tls_ctx.wrap_socket(self.socket, server_side=True, do_handshake_on_connect=False)

    def process_request_thread(self, request, client_address):
        try:
            request.settimeout(15)
            request.do_handshake()
        except (ssl.SSLError, OSError):
            self.shutdown_request(request)
            return
        super().process_request_thread(request, client_address)


def make_handler(repos_dir: Path, allow_push: bool, push_token_file: str, label: str):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            sys.stderr.write(f"[git-mirror:{label}] {self.address_string()} {fmt % args}\n")

        def _send_text(self, code: int, body: str, headers: dict[str, str] | None = None):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)

        def _handle_git(self):
            parsed = urlparse(self.path)
            decoded_path = unquote(parsed.path)
            if decoded_path == "/healthz":
                self._send_text(200, "ok\n")
                return
            if ".." in decoded_path.split("/") or "\x00" in decoded_path:
                self._send_text(400, "invalid path\n")
                return
            wants_push = is_receive_pack(decoded_path, parsed.query)
            if wants_push and not allow_push:
                self._send_text(403, "push forbidden on read-only mirror listener\n")
                return
            if allow_push:
                expected = load_token(push_token_file)
                if not verify_push_auth(self.headers.get("Authorization"), expected):
                    self._send_text(
                        401,
                        "authentication required\n",
                        {"WWW-Authenticate": 'Basic realm="git-mirror-push"'},
                    )
                    return

            err_code, body = read_request_body(self.rfile, self.headers)
            if err_code is not None:
                self._send_text(err_code, f"request body error ({err_code})\n")
                return

            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": "/tmp",
                "GIT_PROJECT_ROOT": str(repos_dir),
                "GIT_HTTP_EXPORT_ALL": "1",
                "PATH_INFO": decoded_path,
                "QUERY_STRING": parsed.query,
                "REQUEST_METHOD": self.command,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "CONTENT_LENGTH": str(len(body)),
                "REMOTE_USER": "order-up-ci" if allow_push else "",
            }
            if not allow_push:
                # Defense-in-depth: disable git-receive-pack inside git-http-backend on RO listener.
                env["GIT_CONFIG_COUNT"] = "1"
                env["GIT_CONFIG_KEY_0"] = "http.receivepack"
                env["GIT_CONFIG_VALUE_0"] = "false"
            if self.headers.get("Git-Protocol"):
                env["HTTP_GIT_PROTOCOL"] = self.headers["Git-Protocol"]
            proc = subprocess.run(
                [GIT_BACKEND],
                input=body,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                timeout=120,
            )
            if proc.returncode != 0:
                sys.stderr.write(f"[git-mirror:{label}] backend err: {proc.stderr.decode(errors='replace')}\n")
                self._send_text(500, "git backend error\n")
                return

            sep = b"\r\n\r\n" if b"\r\n\r\n" in proc.stdout else b"\n\n"
            raw_hdrs, _, payload = proc.stdout.partition(sep)
            status_code = 200
            out_headers: list[tuple[str, str]] = []
            for line in raw_hdrs.decode("iso-8859-1").splitlines():
                if not line or ":" not in line:
                    continue
                k, _, v = line.partition(":")
                kl = k.strip().lower()
                val = v.strip()
                if kl == "status":
                    status_code = int(val.split()[0])
                elif kl not in ("content-length", "transfer-encoding"):
                    out_headers.append((k.strip(), val))
            self.send_response(status_code)
            for k, v in out_headers:
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(payload)

        def do_GET(self):
            self._handle_git()

        def do_POST(self):
            self._handle_git()

        def do_HEAD(self):
            self._handle_git()

    return Handler


def sync_loop(repos_dir: Path, cfg: dict, stop: threading.Event) -> None:
    interval = max(5, int(cfg.get("sync_interval_secs", 15)))
    prefix = str(cfg.get("allowed_push_prefix", "refs/order-up/verify/"))
    repos = cfg.get("repositories", [])
    for repo in repos:
        try:
            ensure_bare_repo(repos_dir, repo, prefix)
        except Exception as err:
            sys.stderr.write(f"[git-mirror:sync] init failed for {repo}: {err}\n")

    if os.environ.get("GIT_MIRROR_SYNC_DISABLED") == "1":
        return

    while not stop.is_set():
        for repo in repos:
            slug = repo["repository"]
            try:
                bare = ensure_bare_repo(repos_dir, repo, prefix)
                url = f"https://github.com/{slug}.git"
                git = ["git", "-C", str(bare)]
                ref = repo.get("read_only_ref")
                if ref:
                    # An immutable Cargo pin needs no further upstream polling.
                    if not ref.startswith("refs/") and subprocess.run(
                        [*git, "rev-parse", "--verify", "--quiet", "HEAD"], capture_output=True, text=True
                    ).stdout.strip() == ref:
                        continue
                    args = ["--no-tags", url, f"+{ref}:refs/heads/upstream"]
                else:
                    args = [url, "+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*",
                            "+refs/pull/*/head:refs/pull/*/head"]
                subprocess.run(
                    [*git, "fetch", "--quiet", *args],
                    env={**os.environ, "GIT_TERMINAL_PROMPT": "0"},
                    timeout=90,
                    check=False,
                )
            except Exception as err:
                sys.stderr.write(f"[git-mirror:sync] fetch {slug}: {err}\n")
        stop.wait(interval)


def make_tls_context(tls_dir: Path) -> ssl.SSLContext:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    ctx.load_cert_chain(certfile=str(tls_dir / "tls.crt"), keyfile=str(tls_dir / "tls.key"))
    return ctx


def main() -> int:
    cfg = json.loads(Path(os.environ.get("GIT_MIRROR_CONFIG", "/etc/git-mirror/mirror.json")).read_text(encoding="utf-8"))
    repos_dir = Path(os.environ.get("GIT_MIRROR_REPOS_DIR", "/var/lib/git-mirror")).resolve()
    repos_dir.mkdir(parents=True, exist_ok=True)
    tls_dir = Path(os.environ.get("GIT_MIRROR_TLS_DIR", "/var/run/git-mirror/tls"))
    push_auth_file = os.environ.get("GIT_MIRROR_PUSH_AUTH_FILE", "/var/run/git-mirror/push-auth/token")
    prefix = str(cfg.get("allowed_push_prefix", "refs/order-up/verify/"))

    for repo in cfg.get("repositories", []):
        ensure_bare_repo(repos_dir, repo, prefix)

    stop = threading.Event()
    threading.Thread(target=sync_loop, args=(repos_dir, cfg, stop), daemon=True).start()

    tls_ctx = make_tls_context(tls_dir)
    ro_srv = TLSThreadingHTTPServer(
        parse_host_port(cfg.get("ro_listen_addr", "0.0.0.0:8444")),
        make_handler(repos_dir, False, push_auth_file, "ro"),
        tls_ctx,
    )
    push_srv = TLSThreadingHTTPServer(
        parse_host_port(cfg.get("push_listen_addr", "0.0.0.0:8443")),
        make_handler(repos_dir, True, push_auth_file, "push"),
        tls_ctx,
    )

    def shutdown_handler(_signum, _frame):
        stop.set()
        for srv in (ro_srv, push_srv):
            threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown_handler)
    signal.signal(signal.SIGTERM, shutdown_handler)

    t_push = threading.Thread(target=push_srv.serve_forever, daemon=True)
    t_push.start()
    ro_srv.serve_forever()
    t_push.join(timeout=5)
    ro_srv.server_close()
    push_srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
