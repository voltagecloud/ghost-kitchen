#!/usr/bin/env python3
"""HMAC-SHA256-verified Stage A -> Stage B artifact store (L1 disk + optional S3 L2).

Matches order-up-adapters' sign_artifact_put_url / sign_artifact_get_url wire format:
  PUT /v1/artifacts/<key>?op=put&exp=<unix>&sig=<hex>
      HMAC-SHA256("PUT\n<key>\n<exp>")
  GET /v1/artifacts/<key>?op=get&sha256=<hex>&exp=<unix>&sig=<hex>
      HMAC-SHA256("GET\n<key>\n<sha256>\n<exp>")
"""

import hashlib
import hmac
import os
import re
import signal
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

KEY_RE = re.compile(r"^[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
CHUNK = 256 * 1024


def load_hmac_key(path: str) -> bytes:
    raw = Path(path).read_bytes()
    if raw.endswith(b"\r\n"):
        raw = raw[:-2]
    elif raw.endswith(b"\n"):
        raw = raw[:-1]
    if not raw:
        raise ValueError(f"ARTIFACT_HMAC_KEY_FILE {path} is empty")
    return raw


def parse_host_port(addr: str) -> tuple[str, int]:
    host, _, port_s = addr.rpartition(":")
    return (host or "0.0.0.0"), int(port_s)


def sanitize_artifact_key(raw_path: str) -> str | None:
    prefix = "/v1/artifacts/"
    if not raw_path.startswith(prefix):
        return None
    key = unquote(raw_path[len(prefix) :])
    parts = key.split("/")
    if not key or len(key) > 256 or any(p in ("", ".", "..") for p in parts) or not KEY_RE.fullmatch(key):
        return None
    return key


def verify_sig(
    secret: bytes,
    method: str,
    key: str,
    exp: int,
    sig: str,
    expected_sha256: str | None = None,
) -> bool:
    if not secret or time.time() > exp or not SHA256_RE.fullmatch(sig):
        return False
    if method == "PUT":
        payload = f"PUT\n{key}\n{exp}".encode()
    elif method == "GET" and expected_sha256 and SHA256_RE.fullmatch(expected_sha256):
        payload = f"GET\n{key}\n{expected_sha256}\n{exp}".encode()
    else:
        return False
    want = hmac.new(secret, payload, hashlib.sha256).hexdigest()
    return hmac.compare_digest(want, sig)


class ArtifactStore:
    def __init__(
        self,
        l1_dir: Path,
        hmac_key: bytes,
        s3_bucket: str,
        s3_prefix: str,
        ttl_secs: int,
        max_bytes: int,
    ):
        self.l1_dir = l1_dir.resolve()
        self.l1_dir.mkdir(parents=True, exist_ok=True)
        self.hmac_key = hmac_key
        self.s3_bucket = s3_bucket.strip()
        self.s3_prefix = s3_prefix.lstrip("/")
        if self.s3_prefix and not self.s3_prefix.endswith("/"):
            self.s3_prefix += "/"
        self.ttl_secs = max(60, ttl_secs)
        self.max_bytes = max(1024, max_bytes)
        self._s3 = None
        if self.s3_bucket:
            import boto3  # type: ignore

            self._s3 = boto3.client("s3")

    def _l1_path(self, key: str) -> Path:
        digest = hashlib.sha256(key.encode()).hexdigest()
        sub = self.l1_dir / digest[:2]
        sub.mkdir(parents=True, exist_ok=True)
        return sub / f"{digest}.bin"

    def _s3_key(self, key: str) -> str:
        return f"{self.s3_prefix}{key}"

    def put_stream(self, key: str, stream, content_length: int) -> tuple[str, int]:
        if content_length < 0 or content_length > self.max_bytes:
            raise ValueError("content length out of bounds")
        dest = self._l1_path(key)
        fd, tmp_name = tempfile.mkstemp(prefix=".put-", dir=str(dest.parent))
        tmp_path = Path(tmp_name)
        hasher = hashlib.sha256()
        written = 0
        try:
            with os.fdopen(fd, "wb") as out:
                remaining = content_length
                while remaining > 0:
                    chunk = stream.read(min(CHUNK, remaining))
                    if not chunk:
                        raise EOFError("truncated request body")
                    written += len(chunk)
                    if written > self.max_bytes:
                        raise ValueError("artifact exceeds max size")
                    hasher.update(chunk)
                    out.write(chunk)
                    remaining -= len(chunk)
            os.replace(tmp_path, dest)
        except Exception:
            tmp_path.unlink(missing_ok=True)
            raise
        sha = hasher.hexdigest()
        if self._s3 is not None:
            self._s3.upload_file(
                str(dest),
                self.s3_bucket,
                self._s3_key(key),
                ExtraArgs={"Metadata": {"sha256": sha}},
            )
        return sha, written

    def _digest_matches(self, path: Path, expected_sha256: str) -> bool:
        hasher = hashlib.sha256()
        with path.open("rb") as fh:
            while True:
                buf = fh.read(CHUNK)
                if not buf:
                    break
                hasher.update(buf)
        return hmac.compare_digest(hasher.hexdigest(), expected_sha256)

    def fetch_verified(self, key: str, expected_sha256: str) -> Path | None:
        dest = self._l1_path(key)
        if dest.is_file() and self._digest_matches(dest, expected_sha256):
            return dest
        if self._s3 is not None:
            fd, tmp_name = tempfile.mkstemp(prefix=".get-", dir=str(dest.parent))
            os.close(fd)
            tmp_path = Path(tmp_name)
            try:
                self._s3.download_file(self.s3_bucket, self._s3_key(key), str(tmp_path))
                if not self._digest_matches(tmp_path, expected_sha256):
                    tmp_path.unlink(missing_ok=True)
                    return None
                os.replace(tmp_path, dest)
                return dest
            except Exception:
                tmp_path.unlink(missing_ok=True)
                return None
        return None

    def reap_expired(self) -> None:
        cutoff = time.time() - self.ttl_secs
        for path in self.l1_dir.rglob("*.bin"):
            try:
                if path.stat().st_mtime < cutoff:
                    path.unlink(missing_ok=True)
            except OSError:
                pass


def make_handler(store: ArtifactStore):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            sys.stderr.write(f"[artifact-proxy] {self.address_string()} {fmt % args}\n")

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

        def _parse_signed(self, method: str) -> tuple[str, str | None] | None:
            parsed = urlparse(self.path)
            key = sanitize_artifact_key(parsed.path)
            if not key:
                self._send_text(400, "invalid artifact key\n")
                return None
            qs = parse_qs(parsed.query, keep_blank_values=False)
            op = (qs.get("op") or [""])[0]
            exp_s = (qs.get("exp") or [""])[0]
            sig = (qs.get("sig") or [""])[0]
            sha = (qs.get("sha256") or [None])[0]
            want_op = "put" if method == "PUT" else "get"
            if op != want_op:
                self._send_text(403, "invalid op\n")
                return None
            try:
                exp = int(exp_s)
            except ValueError:
                self._send_text(403, "invalid exp\n")
                return None
            if not verify_sig(store.hmac_key, method, key, exp, sig, sha):
                self._send_text(403, "invalid or expired signature\n")
                return None
            return key, sha

        def do_GET(self):
            if urlparse(self.path).path == "/healthz":
                self._send_text(200, "ok\n")
                return
            parsed = self._parse_signed("GET")
            if not parsed:
                return
            key, expected_sha = parsed
            assert expected_sha is not None
            path = store.fetch_verified(key, expected_sha)
            if path is None:
                self._send_text(404, "artifact not found or digest mismatch\n")
                return
            size = path.stat().st_size
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(size))
            self.send_header("X-Artifact-Sha256", expected_sha)
            self.end_headers()
            if self.command == "GET":
                with path.open("rb") as fh:
                    while True:
                        buf = fh.read(CHUNK)
                        if not buf:
                            break
                        self.wfile.write(buf)

        def do_HEAD(self):
            self.do_GET()

        def do_PUT(self):
            parsed = self._parse_signed("PUT")
            if not parsed:
                return
            key, _ = parsed
            try:
                cl = int(self.headers.get("Content-Length", "-1"))
            except ValueError:
                self._send_text(411, "missing Content-Length\n")
                return
            if cl < 0:
                self._send_text(411, "missing Content-Length\n")
                return
            if cl > store.max_bytes:
                self._send_text(413, "artifact exceeds size limit\n")
                return
            try:
                sha, _ = store.put_stream(key, self.rfile, cl)
            except (ValueError, EOFError) as err:
                self._send_text(400, f"{err}\n")
                return
            except Exception as err:
                sys.stderr.write(f"[artifact-proxy] S3/store error: {err}\n")
                self._send_text(502, "upstream artifact write failed\n")
                return
            self._send_text(200, f"{sha}\n", {"X-Artifact-Sha256": sha})

    return Handler


def main() -> int:
    listen = os.environ.get("ARTIFACT_PROXY_LISTEN", "0.0.0.0:8080")
    key_file = os.environ["ARTIFACT_HMAC_KEY_FILE"]
    l1_dir = Path(os.environ.get("ARTIFACT_L1_DIR", "/cache/artifacts"))
    s3_bucket = os.environ.get("ARTIFACT_S3_BUCKET", "")
    s3_prefix = os.environ.get("ARTIFACT_S3_PREFIX", "artifacts/")
    ttl_secs = int(os.environ.get("ARTIFACT_TTL_SECS", "7200"))
    max_bytes = int(os.environ.get("ARTIFACT_MAX_BYTES", str(2 * 1024 * 1024 * 1024)))

    store = ArtifactStore(
        l1_dir=l1_dir,
        hmac_key=load_hmac_key(key_file),
        s3_bucket=s3_bucket,
        s3_prefix=s3_prefix,
        ttl_secs=ttl_secs,
        max_bytes=max_bytes,
    )
    stop = threading.Event()

    def reaper():
        while not stop.wait(300):
            store.reap_expired()

    threading.Thread(target=reaper, daemon=True).start()
    host, port = parse_host_port(listen)
    server = ThreadingHTTPServer((host, port), make_handler(store))

    def shutdown_handler(_signum, _frame):
        stop.set()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown_handler)
    signal.signal(signal.SIGTERM, shutdown_handler)
    server.serve_forever()
    server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
