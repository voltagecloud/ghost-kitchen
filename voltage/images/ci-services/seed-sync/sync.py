#!/usr/bin/env python3
"""Atomically sync warm Cargo/target seed archives from S3 onto local node NVMe."""

import hashlib
import os
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
from pathlib import Path

SAFE_NAME = re.compile(r"^[A-Za-z0-9._-]+$")


def validate_tar_members(tar_path: Path) -> None:
    with tarfile.open(tar_path, "r:*") as tf:
        for member in tf.getmembers():
            name = member.name
            if not name or name.startswith("/") or ".." in Path(name).parts:
                raise ValueError(f"unsafe tar path: {name}")
            if member.isdev() or member.isfifo():
                raise ValueError(f"unsafe special file in tar: {name}")
            if member.issym() or member.islnk():
                link = member.linkname
                if link.startswith("/") or ".." in Path(link).parts:
                    raise ValueError(f"unsafe symlink/hardlink in tar: {name} -> {link}")


def extract_archive_atomically(archive: Path, dest_dir: Path, stamp: str) -> None:
    dest_dir.parent.mkdir(parents=True, exist_ok=True)
    stamp_file = dest_dir / ".seed-etag"
    if stamp_file.is_file() and stamp_file.read_text(encoding="utf-8").strip() == stamp:
        return

    staging = Path(tempfile.mkdtemp(prefix=f".stage-{dest_dir.name}-", dir=str(dest_dir.parent)))
    tar_path = archive
    decompressed: Path | None = None
    try:
        if archive.name.endswith(".tar.zst"):
            fd, raw_tar = tempfile.mkstemp(prefix=".unzstd-", suffix=".tar", dir=str(dest_dir.parent))
            os.close(fd)
            decompressed = Path(raw_tar)
            subprocess.run(["zstd", "-d", "-q", "-f", str(archive), "-o", str(decompressed)], check=True)
            tar_path = decompressed
        validate_tar_members(tar_path)
        with tarfile.open(tar_path, "r:*") as tf:
            tf.extractall(staging, filter="data")
        (staging / ".seed-etag").write_text(f"{stamp}\n", encoding="utf-8")
        os.chmod(staging, 0o755)
        # Swap atomically via directory rename on the same XFS filesystem.
        backup = dest_dir.parent / f".old-{dest_dir.name}-{os.getpid()}"
        if backup.exists():
            shutil.rmtree(backup, ignore_errors=True)
        if dest_dir.exists():
            os.replace(dest_dir, backup)
        os.replace(staging, dest_dir)
        shutil.rmtree(backup, ignore_errors=True)
    except Exception:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    finally:
        if decompressed is not None:
            decompressed.unlink(missing_ok=True)


def seed_dest_name(filename: str) -> str | None:
    for suffix in (".tar.zst", ".tar.gz", ".tgz", ".tar"):
        if filename.endswith(suffix):
            stem = filename[: -len(suffix)]
            return stem if SAFE_NAME.match(stem) else None
    return None


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            buf = fh.read(256 * 1024)
            if not buf:
                break
            h.update(buf)
    return h.hexdigest()


def sync_from_local(src_dir: Path, local_dir: Path) -> int:
    count = 0
    for entry in sorted(src_dir.iterdir()):
        if not entry.is_file():
            continue
        stem = seed_dest_name(entry.name)
        if not stem:
            continue
        stamp = sha256_file(entry)
        extract_archive_atomically(entry, local_dir / stem, stamp)
        count += 1
    return count


def sync_from_s3(bucket: str, prefix: str, local_dir: Path) -> int:
    import boto3  # type: ignore

    s3 = boto3.client("s3")
    paginator = s3.get_paginator("list_objects_v2")
    count = 0
    for page in paginator.paginate(Bucket=bucket, Prefix=prefix):
        for obj in page.get("Contents", []):
            key = obj["Key"]
            rel = key[len(prefix) :].lstrip("/")
            if "/" in rel:
                continue
            stem = seed_dest_name(rel)
            if not stem:
                continue
            etag = obj.get("ETag", "").strip('"')
            dest_dir = local_dir / stem
            stamp_file = dest_dir / ".seed-etag"
            if stamp_file.is_file() and stamp_file.read_text(encoding="utf-8").strip() == etag:
                continue
            fd, dl_name = tempfile.mkstemp(prefix=".dl-", suffix=rel, dir=str(local_dir))
            os.close(fd)
            dl_path = Path(dl_name)
            try:
                s3.download_file(bucket, key, str(dl_path))
                extract_archive_atomically(dl_path, dest_dir, etag)
                count += 1
            finally:
                dl_path.unlink(missing_ok=True)
    return count


def main() -> int:
    local_dir = Path(os.environ.get("SEED_LOCAL_DIR", "/var/lib/ci-nvme/seeds")).resolve()
    local_dir.mkdir(parents=True, exist_ok=True)
    interval = max(5, int(os.environ.get("SEED_SYNC_INTERVAL_SECS", "60")))
    bucket = os.environ.get("SEED_S3_BUCKET", "").strip()
    prefix = os.environ.get("SEED_S3_PREFIX", "seeds/").lstrip("/")
    if prefix and not prefix.endswith("/"):
        prefix += "/"
    local_src = os.environ.get("SEED_LOCAL_SOURCE_DIR", "").strip()
    once = os.environ.get("SEED_SYNC_ONCE", "") == "1"

    stop = threading.Event()
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    signal.signal(signal.SIGTERM, lambda *_: stop.set())

    while not stop.is_set():
        try:
            if local_src:
                sync_from_local(Path(local_src), local_dir)
            elif bucket:
                sync_from_s3(bucket, prefix, local_dir)
        except Exception as err:
            sys.stderr.write(f"[ci-seed-sync] sync error: {err}\n")
            if once:
                return 1
        if once:
            break
        stop.wait(interval)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
