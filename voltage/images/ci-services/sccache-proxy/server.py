#!/usr/bin/env python3
"""Two-tier (L1 NVMe + L2 S3) sccache WebDAV & warm-seed proxy with split RO/RW listeners."""

import json
import os
import re
import signal
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlparse

SAFE_SEG = re.compile(r"^[A-Za-z0-9._:@+-]+$")
MAX_OBJECT_BYTES = 512 * 1024 * 1024
CHUNK = 256 * 1024


def parse_host_port(addr: str) -> tuple[str, int]:
    host, _, port_s = addr.rpartition(":")
    return (host or "0.0.0.0"), int(port_s)


def sanitize_rel_path(raw_path: str) -> str | None:
    clean = unquote(urlparse(raw_path).path).lstrip("/")
    if not clean or len(clean) > 512:
        return None
    parts = [p for p in clean.split("/") if p]
    if not parts:
        return None
    for seg in parts:
        if seg in (".", "..") or not SAFE_SEG.match(seg):
            return None
    return "/".join(parts)


class TieredCache:
    def __init__(self, cfg: dict):
        self.l1_dir = Path(cfg.get("l1_cache_dir", "/cache/l1")).resolve()
        self.l1_dir.mkdir(parents=True, exist_ok=True)
        self.l1_max_bytes = int(cfg.get("l1_max_bytes", 8 * 1024 * 1024 * 1024))
        self.s3_bucket = str(cfg.get("s3_bucket", "")).strip()
        self.s3_sccache_prefix = str(cfg.get("s3_sccache_prefix", "sccache/")).lstrip("/")
        self.s3_seeds_prefix = str(cfg.get("s3_seeds_prefix", "seeds/")).lstrip("/")
        for attr in ("s3_sccache_prefix", "s3_seeds_prefix"):
            val = getattr(self, attr)
            if val and not val.endswith("/"):
                setattr(self, attr, val + "/")
        self._evict_lock = threading.Lock()
        self._s3 = None
        if self.s3_bucket:
            import boto3  # type: ignore

            region = cfg.get("s3_region") or os.environ.get("AWS_REGION", "us-west-2")
            self._s3 = boto3.client("s3", region_name=region)

    def _s3_key(self, rel: str) -> str:
        if rel.startswith("seeds/"):
            return self.s3_seeds_prefix + rel[len("seeds/") :]
        return self.s3_sccache_prefix + rel

    def _l1_path(self, rel: str) -> Path:
        target = (self.l1_dir / rel).resolve()
        if not target.is_relative_to(self.l1_dir):
            raise ValueError("path escapes cache root")
        return target

    def get_file(self, rel: str) -> Path | None:
        path = self._l1_path(rel)
        if path.is_file():
            try:
                os.utime(path, None)
            except OSError:
                pass
            return path
        if self._s3 is None:
            return None
        path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp_name = tempfile.mkstemp(prefix=".s3-", dir=str(path.parent))
        os.close(fd)
        tmp_path = Path(tmp_name)
        try:
            self._s3.download_file(self.s3_bucket, self._s3_key(rel), str(tmp_path))
            os.replace(tmp_path, path)
            return path
        except Exception:
            tmp_path.unlink(missing_ok=True)
            return None

    def put_stream(self, rel: str, stream, content_length: int) -> int:
        path = self._l1_path(rel)
        path.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp_name = tempfile.mkstemp(prefix=".put-", dir=str(path.parent))
        tmp_path = Path(tmp_name)
        written = 0
        try:
            with os.fdopen(fd, "wb") as out:
                remaining = content_length
                while remaining > 0:
                    chunk = stream.read(min(CHUNK, remaining))
                    if not chunk:
                        raise EOFError("truncated body")
                    out.write(chunk)
                    written += len(chunk)
                    remaining -= len(chunk)
            os.replace(tmp_path, path)
        except Exception:
            tmp_path.unlink(missing_ok=True)
            raise
        if self._s3 is not None:
            self._s3.upload_file(str(path), self.s3_bucket, self._s3_key(rel))
        self.evict_if_needed()
        return written

    def delete(self, rel: str) -> None:
        path = self._l1_path(rel)
        path.unlink(missing_ok=True)
        if self._s3 is not None:
            try:
                self._s3.delete_object(Bucket=self.s3_bucket, Key=self._s3_key(rel))
            except Exception:
                pass

    def evict_if_needed(self) -> None:
        if not self._evict_lock.acquire(blocking=False):
            return
        try:
            entries = []
            total = 0
            for p in self.l1_dir.rglob("*"):
                if p.is_file() and not p.name.startswith("."):
                    try:
                        st = p.stat()
                        total += st.st_size
                        entries.append((st.st_mtime, st.st_size, p))
                    except OSError:
                        pass
            if total <= self.l1_max_bytes:
                return
            target = int(self.l1_max_bytes * 0.85)
            entries.sort(key=lambda item: item[0])
            for _, size, p in entries:
                if total <= target:
                    break
                try:
                    p.unlink(missing_ok=True)
                    total -= size
                except OSError:
                    pass
        finally:
            self._evict_lock.release()


def make_handler(cache: TieredCache, allowed_methods: set[str], label: str):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            sys.stderr.write(f"[sccache-proxy:{label}] {self.address_string()} {fmt % args}\n")

        def _send_text(self, code: int, body: str):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)

        def _check_method(self) -> bool:
            if self.command not in allowed_methods:
                self._send_text(403, f"method {self.command} forbidden on {label} listener\n")
                return False
            return True

        def do_GET(self):
            if urlparse(self.path).path == "/healthz":
                self._send_text(200, "ok\n")
                return
            if not self._check_method():
                return
            rel = sanitize_rel_path(self.path)
            if not rel:
                self._send_text(400, "invalid path\n")
                return
            path = cache.get_file(rel)
            if path is None:
                self._send_text(404, "miss\n")
                return
            try:
                fh = path.open("rb")
                size = os.fstat(fh.fileno()).st_size
            except FileNotFoundError:
                self._send_text(404, "miss\n")
                return
            with fh:
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(size))
                self.end_headers()
                if self.command == "GET":
                    while True:
                        buf = fh.read(CHUNK)
                        if not buf:
                            break
                        self.wfile.write(buf)

        def do_HEAD(self):
            self.do_GET()

        def do_PUT(self):
            if not self._check_method():
                return
            rel = sanitize_rel_path(self.path)
            if not rel:
                self._send_text(400, "invalid path\n")
                return
            try:
                cl = int(self.headers.get("Content-Length", "-1"))
            except ValueError:
                self._send_text(411, "missing Content-Length\n")
                return
            if cl < 0:
                self._send_text(411, "missing Content-Length\n")
                return
            if cl > MAX_OBJECT_BYTES:
                self._send_text(413, "object exceeds size limit\n")
                return
            try:
                cache.put_stream(rel, self.rfile, cl)
            except (ValueError, EOFError) as err:
                self._send_text(400, f"{err}\n")
                return
            except Exception as err:
                sys.stderr.write(f"[sccache-proxy:{label}] S3/store error: {err}\n")
                self._send_text(502, "upstream cache write failed\n")
                return
            self._send_text(201, "stored\n")

        def do_MKCOL(self):
            if not self._check_method():
                return
            rel = sanitize_rel_path(self.path)
            if not rel:
                self._send_text(400, "invalid path\n")
                return
            cache._l1_path(rel).mkdir(parents=True, exist_ok=True)
            self._send_text(201, "created\n")

        def do_DELETE(self):
            if not self._check_method():
                return
            rel = sanitize_rel_path(self.path)
            if not rel:
                self._send_text(400, "invalid path\n")
                return
            cache.delete(rel)
            self._send_text(204, "")

    return Handler


def main() -> int:
    cfg_path = os.environ.get("SCCACHE_PROXY_CONFIG", "/etc/sccache-proxy/config.json")
    cfg = json.loads(Path(cfg_path).read_text(encoding="utf-8"))
    cache = TieredCache(cfg)

    ro_methods = {m.upper() for m in cfg.get("ro_methods", ["GET", "HEAD"])}
    rw_methods = {m.upper() for m in cfg.get("rw_methods", ["GET", "HEAD", "PUT", "MKCOL", "DELETE"])}

    ro_srv = ThreadingHTTPServer(
        parse_host_port(cfg.get("ro_listen_addr", "0.0.0.0:8080")),
        make_handler(cache, ro_methods, "ro"),
    )
    rw_srv = ThreadingHTTPServer(
        parse_host_port(cfg.get("rw_listen_addr", "0.0.0.0:8081")),
        make_handler(cache, rw_methods, "rw"),
    )

    def shutdown_handler(_signum, _frame):
        for srv in (ro_srv, rw_srv):
            threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown_handler)
    signal.signal(signal.SIGTERM, shutdown_handler)

    t_rw = threading.Thread(target=rw_srv.serve_forever, daemon=True)
    t_rw.start()
    ro_srv.serve_forever()
    t_rw.join(timeout=5)
    ro_srv.server_close()
    rw_srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
