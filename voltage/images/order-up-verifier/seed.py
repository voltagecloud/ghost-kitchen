"""Fetch public dependencies from the trusted Ghost Kitchen checkout, without compiling it."""

import hashlib
import os
import re
import shutil
import subprocess
import tomllib
from pathlib import Path


INPUTS = Path("/inputs")
WORK = Path("/tmp/ghost-kitchen")
SEEDS = Path("/tmp/seeds")
HOME = Path("/tmp/fetch-home")


def copy_input(name):
    destination = WORK / name
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(INPUTS / name, destination)
    return destination


def fetch(*args, cwd=WORK):
    subprocess.run(args, cwd=cwd, env=dict(os.environ, HOME=str(HOME)), check=True)


def seed_cargo():
    lock = tomllib.loads(copy_input("Cargo.lock").read_text())
    for package in lock["package"]:
        source = package.get("source")
        if source is None:
            continue
        if source == "registry+https://github.com/rust-lang/crates.io-index":
            if re.fullmatch("[a-f0-9]{64}", package.get("checksum", "")):
                continue
        if re.fullmatch(
            r"git\+https://github\.com/(?:launchbadge/sqlx|tlongwell-block/rust-s3)"
            r"\?rev=([a-f0-9]{40})#\1",
            source,
        ):
            continue
        raise ValueError(f"Review the dependency source for {package['name']}")

    # Cargo discovers targets from the filesystem. A placeholder library
    # suffices for fetch/metadata even for crates with no explicit targets.
    manifest = tomllib.loads(copy_input("Cargo.toml").read_text())
    for member in manifest["workspace"]["members"]:
        if not re.fullmatch(r"crates/[a-z0-9_-]+", member):
            raise ValueError("Review the Cargo workspace layout")
        crate = tomllib.loads(copy_input(f"{member}/Cargo.toml").read_text())
        src = WORK / member / "src"
        src.mkdir()
        (src / "lib.rs").touch()
        for target in crate.get("bin", []):
            if "path" in target:
                path = Path(target["path"])
                if path.is_absolute() or ".." in path.parts:
                    raise ValueError("Expected a binary target inside its crate")
                (WORK / member / path.parent).mkdir(parents=True, exist_ok=True)
                (WORK / member / path).touch()

    fetch("cargo", "fetch", "--locked")
    # Use cargo-deny's own default RustSec source and database layout.
    # A dependency-free crate lets the offline check exercise database
    # loading independently of the candidate's advisory findings.
    probe = Path("/tmp/probe")
    (probe / "src").mkdir(parents=True)
    (probe / "src/lib.rs").touch()
    (probe / "Cargo.toml").write_text(
        '[package]\nname = "advisory-probe"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    fetch("cargo", "generate-lockfile", "--offline", cwd=probe)
    fetch("/opt/cargo-deny", "fetch", "db", cwd=probe)

    # Ship source archives, indexes and Git databases. Cargo can unpack
    # and check out the sources offline in the disposable worker home.
    cargo = SEEDS / ".cargo"
    for name in ("registry/cache", "registry/index", "git/db", "advisory-dbs"):
        shutil.copytree(HOME / ".cargo" / name, cargo / name, symlinks=True)
    (cargo / "config.toml").write_text("[net]\noffline = true\n")


def seed_pnpm():
    inputs = (
        "package.json",
        "web/package.json",
        "admin-web/package.json",
        "pnpm-workspace.yaml",
        "patches/isomorphic-git.patch",
        "pnpm-lock.yaml",
    )
    web_deps = Path("/tmp/web-deps")
    web_deps.mkdir()
    with (web_deps / "inputs.sha256").open("w") as hashes:
        for name in inputs:
            digest = hashlib.sha256(copy_input(name).read_bytes()).hexdigest()
            hashes.write(f"{digest}  {name}\n")
    lock = (WORK / "pnpm-lock.yaml").read_text()
    resolutions = [line.strip() for line in lock.splitlines() if "resolution:" in line]
    if not resolutions or any(
        not re.fullmatch(r"resolution: \{integrity: sha512-[a-zA-Z0-9+/]+=*\}", line)
        for line in resolutions
    ):
        raise ValueError("Review non-registry or unpinned pnpm dependency")
    fetch(
        "/opt/pnpm/bin/pnpm",
        "install",
        "--frozen-lockfile",
        "--ignore-scripts",
        "--store-dir",
        str(HOME / "pnpm-store"),
    )
    # pnpm 11 checks registry attestations even on an offline install.
    # Keep the linked result of the trusted install, including relative links.
    paths = ("node_modules", "web/node_modules", "admin-web/node_modules")
    fetch("tar", "-cf", str(web_deps / "modules.tar"), *paths)
    for path in paths:
        shutil.rmtree(WORK / path)


if __name__ == "__main__":
    HOME.mkdir()
    seed_cargo()
    seed_pnpm()
