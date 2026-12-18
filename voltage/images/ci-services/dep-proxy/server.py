#!/usr/bin/env python3
"""Allowlisted pull-through dependency proxy (L1 disk + optional S3 L2) with SSRF-safe redirects."""

import hashlib
import ipaddress
import json
import os
import re
import signal
import socket
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlparse

SAFE_REG = re.compile(r"^[A-Za-z0-9_-]+$")
MUTABLE_REGISTRIES = {"crates_index", "npm", "pypi_simple", "rustsec"}
MUTABLE_TTL_SECS = 300
DEFAULT_MAX_BYTES = 512 * 1024 * 1024
DEFAULT_REDIRECT_HOSTS = {
    "static.crates.io",
    "index.crates.io",
    "files.pythonhosted.org",
    "pypi.org",
    "registry.npmjs.org",
    "proxy.golang.org",
    "storage.googleapis.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "codeload.github.com",
    "github.com",
}
CHUNK = 256 * 1024


def parse_host_port(addr: str) -> tuple[str, int]:
    host, _, port_s = addr.rpartition(":")
    return (host or "0.0.0.0"), int(port_s)


def sanitize_header_value(val: str) -> str:
    clean = val.replace("\r", "").replace("\n", "").strip()
    return clean or "application/octet-stream"


def is_public_host(hostname: str) -> bool:
    try:
        infos = socket.getaddrinfo(hostname, None)
    except OSError:
        return False
    if not infos:
        return False
    for info in infos:
        raw_ip = info[4][0]
        try:
            ip = ipaddress.ip_address(raw_ip)
        except ValueError:
            return False
        if (
            ip.is_private
            or ip.is_loopback
            or ip.is_link_local
            or ip.is_multicast
            or ip.is_reserved
            or ip.is_unspecified
        ):
            return False
    return True


def make_safe_opener(allowed_redirect_hosts: set[str]):
    class SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            parsed = urlparse(newurl)
            host = (parsed.hostname or "").lower()
            if parsed.scheme != "https" or host not in allowed_redirect_hosts:
                raise urllib.error.HTTPError(
                    newurl, 403, f"blocked redirect to disallowed target {parsed.scheme}://{host}", headers, fp
                )
            if not is_public_host(host):
                raise urllib.error.HTTPError(
                    newurl, 403, f"blocked redirect to non-public IP for {host}", headers, fp
                )
            return super().redirect_request(req, fp, code, msg, headers, newurl)

    return urllib.request.build_opener(SafeRedirectHandler)


def atomic_write_json(path: Path, data: dict) -> None:
    fd, tmp_name = tempfile.mkstemp(prefix=".meta-", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(data, fh)
        os.replace(tmp_path, path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


class DepProxy:
    def __init__(self, cfg: dict):
        self.cache_dir = Path(cfg.get("cache_dir", "/cache/deps")).resolve()
        self.cache_dir.mkdir(parents=True, exist_ok=True)
        self.s3_bucket = str(cfg.get("s3_bucket", "")).strip()
        self.s3_prefix = str(cfg.get("s3_prefix", "deps/")).lstrip("/")
        if self.s3_prefix and not self.s3_prefix.endswith("/"):
            self.s3_prefix += "/"
        self.max_bytes = int(cfg.get("max_response_bytes", DEFAULT_MAX_BYTES))
        self.registries: dict[str, str] = {
            k: v.rstrip("/") for k, v in cfg.get("registries", {}).items() if SAFE_REG.match(k)
        }
        self.cargo_download_url = cfg.get("cargo_download_url")
        if self.cargo_download_url and not {"crates_index", "crates_dl"} <= self.registries.keys():
            raise ValueError("cargo_download_url requires crates_index and crates_dl")
        allowed_hosts = {h.lower() for h in cfg.get("allowed_redirect_hosts", DEFAULT_REDIRECT_HOSTS)}
        for base in self.registries.values():
            h = (urlparse(base).hostname or "").lower()
            if h and urlparse(base).scheme == "https":
                allowed_hosts.add(h)
        self._opener = make_safe_opener(allowed_hosts)
        self._s3 = None
        if self.s3_bucket:
            import boto3  # type: ignore

            self._s3 = boto3.client("s3")

    def _cache_paths(self, registry: str, rel: str) -> tuple[Path, Path]:
        digest = hashlib.sha256(f"{registry}/{rel}".encode()).hexdigest()
        sub = self.cache_dir / registry / digest[:2]
        sub.mkdir(parents=True, exist_ok=True)
        return sub / f"{digest}.body", sub / f"{digest}.meta"

    def _s3_key(self, registry: str, rel: str) -> str:
        return f"{self.s3_prefix}{registry}/{rel}"

    def fetch(self, registry: str, rel: str) -> tuple[int, str, Path | None]:
        base = self.registries.get(registry)
        if not base:
            return 404, "text/plain; charset=utf-8", None
        body_path, meta_path = self._cache_paths(registry, rel)
        mutable = registry in MUTABLE_REGISTRIES

        if body_path.is_file() and meta_path.is_file():
            try:
                meta = json.loads(meta_path.read_text(encoding="utf-8"))
                if not mutable or (time.time() - meta.get("ts", 0)) < MUTABLE_TTL_SECS:
                    return 200, sanitize_header_value(meta.get("content_type", "")), body_path
            except Exception:
                pass

        if not mutable and not body_path.is_file() and self._s3 is not None:
            fd, tmp_name = tempfile.mkstemp(prefix=".s3-", dir=str(body_path.parent))
            os.close(fd)
            tmp_path = Path(tmp_name)
            try:
                self._s3.download_file(self.s3_bucket, self._s3_key(registry, rel), str(tmp_path))
                os.replace(tmp_path, body_path)
                atomic_write_json(meta_path, {"content_type": "application/octet-stream", "ts": time.time()})
                return 200, "application/octet-stream", body_path
            except Exception:
                tmp_path.unlink(missing_ok=True)

        url = f"{base}/{rel}"
        req = urllib.request.Request(url, headers={"User-Agent": "voltage-dep-proxy/1"})
        try:
            with self._opener.open(req, timeout=30) as resp:
                ctype = sanitize_header_value(resp.headers.get("Content-Type", "application/octet-stream"))
                fd, tmp_name = tempfile.mkstemp(prefix=".up-", dir=str(body_path.parent))
                tmp_path = Path(tmp_name)
                written = 0
                try:
                    with os.fdopen(fd, "wb") as out:
                        while True:
                            buf = resp.read(CHUNK)
                            if not buf:
                                break
                            written += len(buf)
                            if written > self.max_bytes:
                                raise ValueError("upstream response exceeds size limit")
                            out.write(buf)
                    os.replace(tmp_path, body_path)
                    atomic_write_json(meta_path, {"content_type": ctype, "ts": time.time()})
                except Exception:
                    tmp_path.unlink(missing_ok=True)
                    raise
                if not mutable and self._s3 is not None:
                    try:
                        self._s3.upload_file(str(body_path), self.s3_bucket, self._s3_key(registry, rel))
                    except Exception:
                        pass
                return 200, ctype, body_path
        except urllib.error.HTTPError as err:
            return err.code, "text/plain; charset=utf-8", None
        except ValueError:
            return 502, "text/plain; charset=utf-8", None
        except Exception:
            if body_path.is_file() and meta_path.is_file():
                try:
                    meta = json.loads(meta_path.read_text(encoding="utf-8"))
                    return 200, sanitize_header_value(meta.get("content_type", "")), body_path
                except Exception:
                    pass
            return 502, "text/plain; charset=utf-8", None


def make_handler(proxy: DepProxy):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            sys.stderr.write(f"[dep-proxy] {self.address_string()} {fmt % args}\n")

        def _send_text(self, code: int, body: str, content_type: str = "text/plain; charset=utf-8"):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)

        def do_GET(self):
            parsed = urlparse(self.path)
            if parsed.path == "/healthz":
                self._send_text(200, "ok\n")
                return
            raw_clean = unquote(parsed.path).lstrip("/")
            trailing_slash = raw_clean.endswith("/")
            parts = raw_clean.rstrip("/").split("/")
            if len(parts) < 2 or any(p in ("", ".", "..") for p in parts):
                self._send_text(400, "invalid dependency path\n")
                return
            registry = parts[0]
            rel = "/".join(parts[1:]) + ("/" if trailing_slash else "")
            if registry not in proxy.registries:
                self._send_text(404, "unknown registry\n")
                return
            # Cargo follows the index download URL for every crate. Use only
            # the configured origin, independent of the request Host header.
            if registry == "crates_index" and rel == "config.json" and proxy.cargo_download_url:
                self._send_text(200, json.dumps({"dl": proxy.cargo_download_url}), "application/json")
                return
            code, ctype, path = proxy.fetch(registry, rel)
            if code != 200 or path is None:
                self._send_text(code, f"upstream status {code}\n")
                return
            size = path.stat().st_size
            self.send_response(200)
            self.send_header("Content-Type", sanitize_header_value(ctype))
            self.send_header("Content-Length", str(size))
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

    return Handler


def main() -> int:
    cfg = json.loads(Path(os.environ.get("DEP_PROXY_CONFIG", "/etc/dep-proxy/upstreams.json")).read_text(encoding="utf-8"))
    proxy = DepProxy(cfg)
    server = ThreadingHTTPServer(parse_host_port(cfg.get("listen_addr", "0.0.0.0:8080")), make_handler(proxy))

    def shutdown_handler(_signum, _frame):
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown_handler)
    signal.signal(signal.SIGTERM, shutdown_handler)
    server.serve_forever()
    server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
