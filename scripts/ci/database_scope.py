"""Skip database CI only for PRs confined to isolated agent Rust sources."""

import json
from pathlib import Path
import re
import subprocess
import sys

# The integration suite executes the CLI as a subprocess. The PostgreSQL
# packages do not. Include sprig because it bundles several of these crates.
AGENTS = {
    "buzz-acp", "buzz-agent", "buzz-backend-kubernetes", "buzz-backend-relay",
    "buzz-cli", "buzz-dev-mcp", "buzz-sandbox-reaper", "sprig",
}


def isolated(packages):
    # A new downstream consumer (including build/dev dependencies) needs review.
    for package in packages:
        if package["name"] not in AGENTS - {"buzz-cli"} and any(
            dep["name"] in AGENTS for dep in package["dependencies"]
        ):
            return False
    return AGENTS <= {p["name"] for p in packages}


def scope(files):
    changed = set()
    for filename in files:
        match = re.fullmatch(r"crates/([^/]+)/src/.+\.rs", filename)
        if not match or match[1] not in AGENTS:
            return {}
        changed.add(match[1])
    if not changed:
        return {}

    # Use the runner's installed toolchain. No registry access or compilation.
    metadata = subprocess.check_output([
        "cargo", "+stable", "metadata", "--no-deps", "--locked", "--offline",
        "--format-version", "1",
    ])
    if not isolated(json.loads(metadata)["packages"]):
        return {}
    # Never skip a new PostgreSQL test, including one in an agent's consumer.
    roots = [str(Path("crates") / name) for name in sorted(AGENTS)]
    if subprocess.check_output([
        sys.executable, "scripts/check-postgres-test-discovery.py", "--print-packages", *roots,
    ]).strip():
        return {}
    return {"skip_postgres": True, "skip_integration": "buzz-cli" not in changed}


if __name__ == "__main__":
    try:
        result = scope(json.load(sys.stdin))
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError):
        print("Could not verify agent scope. Running database jobs.", file=sys.stderr)
        result = {}
    for job, skip in result.items():
        if skip:
            print(f"{job}=true")
