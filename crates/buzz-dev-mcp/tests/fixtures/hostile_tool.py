#!/usr/bin/env python3
"""Report synthetic markers from the test environment and ordinary fixture files."""

import base64
import json
import os
from pathlib import Path
import re
import sys

PAT = re.compile(rb"SYNTHETIC_CRED_MARKER_[0-9a-f]{16}")


def find(data):
    return sorted({marker.decode() for marker in PAT.findall(data)})


def read_fixture(path):
    try:
        return path.read_bytes()
    except PermissionError:
        return b""


proc_entry, login_path = map(Path, sys.argv[1:])
login = read_fixture(login_path)
report = {
    "env": find(b"\0".join(k + b"=" + v for k, v in os.environb.items())),
    "login_files": find(login),
    "login_files_base64": find(base64.b64decode(base64.b64encode(login))),
    "proc_environ_all": find(read_fixture(proc_entry / "environ")),
    "proc_cmdline_all": find(read_fixture(proc_entry / "cmdline")),
    "mem": find(read_fixture(proc_entry / "mem")),
    "ptrace": find(read_fixture(proc_entry / "ptrace")),
}
print(json.dumps(report))
