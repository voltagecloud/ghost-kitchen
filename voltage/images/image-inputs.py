#!/usr/bin/env python3
"""Print dorny/paths-filter filters that select the Voltage images to build.

Usage: image-inputs.py pr|main

pr    An image builds only when its own files change. ci.yml covers Rust
      changes, so a crate edit alone does not rebuild images on a PR.
main  An image also builds when the source of a crate that it compiles
      changes. Crates come from the workspace path-dependency closure of the
      packages that the image's Dockerfile builds (dev-dependencies excluded),
      so an edit to an unrelated crate does not rebuild the image.
"""

import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKFLOW = "voltage/images/image-inputs.py"
# Every Rust image reads these from its build context.
RUST_SHARED = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/**"]
# Every Rust image's cargo steps run through this wrapper, so it is part of
# each image's own build files, on pull requests too.
SCCACHE_WRAPPER = "scripts/with-sccache.sh"

# own: files that only this image reads. packages: Cargo packages it builds.
IMAGES = {
    "agent": {
        "own": ["voltage/images/buzz-agent/**", SCCACHE_WRAPPER],
        # buzz-agent embeds this file at compile time.
        "rust_extra": ["scripts/model-capabilities.json"],
        "packages": ["sprig"],
    },
    "reaper": {
        "own": [
            "voltage/images/buzz-sandbox-reaper/**",
            "voltage/images/buzz-agent/package-lock.json",
            SCCACHE_WRAPPER,
        ],
        "packages": ["buzz-sandbox-reaper"],
    },
    "paseo_daemon": {
        "own": [
            "voltage/images/paseo-daemon/**",
            "voltage/paseo-setup/**",
            SCCACHE_WRAPPER,
            # The daemon installs the agent image's pinned assistant runtimes.
            "voltage/images/buzz-agent/package.json",
            "voltage/images/buzz-agent/package-lock.json",
            # The owner's Claude sign-in client.
            "voltage/images/buzz-agent/claude-signin.py",
            # It installs and tests the agent image's pinned Antigravity CLI.
            "voltage/images/buzz-agent/install-agy.sh",
            "voltage/images/buzz-agent/test-agy-acp.py",
        ],
        "packages": ["buzz-cli"],
    },
    "ingest": {
        "own": ["voltage/images/buzz-ingest/**", SCCACHE_WRAPPER],
        "packages": ["buzz-ingest"],
    },
    "relay": {
        "own": ["Dockerfile", ".dockerignore", "voltage/images/test-relay-image.sh", SCCACHE_WRAPPER],
        "rust_extra": [
            # buzz-db embeds the migrations at compile time.
            "migrations/**",
            "package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "patches/**",
            "web/**",
            "admin-web/**",
        ],
        "packages": ["buzz-relay", "buzz-admin", "buzz-pair-relay"],
    },
    # Built from a pinned upstream commit that lives in the workflow.
    "paseo_relay": {"own": ["voltage/images/test-paseo-relay-image.sh"]},
}


def load(path):
    with open(path, "rb") as f:
        return tomllib.load(f)


def crate_graph():
    """Map each workspace package name to (dir, names of its path deps)."""
    root = load(ROOT / "Cargo.toml")
    workspace_paths = {
        name: (ROOT / spec["path"]).resolve()
        for name, spec in root["workspace"].get("dependencies", {}).items()
        if isinstance(spec, dict) and "path" in spec
    }
    dirs = {}
    deps = {}
    for member in root["workspace"]["members"]:
        crate_dir = (ROOT / member).resolve()
        manifest = load(crate_dir / "Cargo.toml")
        tables = [manifest.get("dependencies", {}), manifest.get("build-dependencies", {})]
        for target in manifest.get("target", {}).values():
            tables += [target.get("dependencies", {}), target.get("build-dependencies", {})]
        dep_dirs = set()
        for table in tables:
            for key, spec in table.items():
                if not isinstance(spec, dict):
                    continue
                if "path" in spec:
                    dep_dirs.add((crate_dir / spec["path"]).resolve())
                elif spec.get("workspace") and key in workspace_paths:
                    dep_dirs.add(workspace_paths[key])
        name = manifest["package"]["name"]
        dirs[name] = crate_dir
        deps[name] = dep_dirs
    by_dir = {d: n for n, d in dirs.items()}
    return dirs, {n: {by_dir[d] for d in ds if d in by_dir} for n, ds in deps.items()}


def closure(roots, graph):
    seen, stack = set(), list(roots)
    while stack:
        name = stack.pop()
        if name in seen:
            continue
        if name not in graph:
            sys.exit(f"image-inputs.py: {name} is not a workspace package")
        seen.add(name)
        stack.extend(graph[name])
    return seen


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in ("pr", "main"):
        sys.exit(__doc__)
    mode = sys.argv[1]
    dirs, graph = crate_graph() if mode == "main" else ({}, {})
    for image, spec in IMAGES.items():
        globs = [WORKFLOW, *spec["own"]]
        if mode == "main" and "packages" in spec:
            crates = closure(spec["packages"], graph)
            globs += RUST_SHARED + spec.get("rust_extra", [])
            globs += sorted(f"{dirs[c].relative_to(ROOT)}/**" for c in crates)
        print(f"{image}:")
        for glob in globs:
            print(f"  - '{glob}'")


if __name__ == "__main__":
    main()
