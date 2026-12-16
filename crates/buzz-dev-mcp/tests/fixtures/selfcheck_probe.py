#!/usr/bin/env python3
"""Supply the tools process's own identity for the self-check test."""

import json
import os

print(json.dumps({
    "uid": os.geteuid(),
    "pidns": os.readlink("/proc/self/ns/pid"),
    "hashes": [],
    "readable_paths": [],
    "foreign_readable": [],
    "foreign_visible": 0,
    "socket_open_without_header": False,
}))
