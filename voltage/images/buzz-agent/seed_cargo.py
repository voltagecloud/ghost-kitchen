#!/usr/bin/env python3
"""Reflink warm Cargo target/ and CARGO_HOME seeds from read-only NVMe mounts.

When a node mounts `/var/lib/ci-nvme/seeds` read-only into a coding-agent Pod,
`buzz-seed-cargo` performs a copy-on-write reflink copy of
`<seed-root>/<repo>/dev/target` (or `<Cargo.lock sha256>/target`) into the
workspace's `target/` directory and populates missing entries in `CARGO_HOME`.
If no seed mount or matching repository seed exists, it exits 0 cleanly.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

DEFAULT_SEED_ROOT = Path('/var/lib/ci-nvme/seeds')
REPO_SEGMENT_RE = re.compile(r'^[A-Za-z0-9_.-]+$')
HTTPS_REMOTE_RE = re.compile(r'^https?://[^/\s]+/([^/\s]+/[^/\s]+?)(?:\.git)?/?$')
SSH_SCP_REMOTE_RE = re.compile(r'^[^@\s]+@[^:\s]+:([^/\s]+/[^/\s]+?)(?:\.git)?/?$')
SSH_URL_REMOTE_RE = re.compile(r'^ssh://[^/\s]+/([^/\s]+/[^/\s]+?)(?:\.git)?/?$')


def validate_repo_name(repo):
    """Validate an owner/repo or single-segment repository identifier."""
    if not isinstance(repo, str) or not repo or repo.startswith('/') or '\\' in repo:
        raise ValueError(f'invalid repository identifier: {repo!r}')
    parts = repo.split('/')
    if len(parts) not in (1, 2):
        raise ValueError(f'repository must be <repo> or <owner>/<repo>: {repo!r}')
    for part in parts:
        if part in ('.', '..') or not REPO_SEGMENT_RE.fullmatch(part):
            raise ValueError(f'unsafe repository path segment: {part!r}')
    return '/'.join(parts)


def parse_repo_from_remote(remote_url):
    """Extract `owner/repo` from common Git HTTPS or SSH remote URLs."""
    url = remote_url.strip()
    for pattern in (HTTPS_REMOTE_RE, SSH_SCP_REMOTE_RE, SSH_URL_REMOTE_RE):
        match = pattern.match(url)
        if match:
            try:
                return validate_repo_name(match.group(1))
            except ValueError:
                return None
    return None


def detect_repo(workspace, env=None):
    """Detect repository slug from BUZZ_SEED_REPO or `git remote get-url origin`."""
    mapping = os.environ if env is None else env
    override = mapping.get('BUZZ_SEED_REPO', '').strip()
    if override:
        return validate_repo_name(override)
    result = subprocess.run(
        ['git', '-C', str(workspace), 'remote', 'get-url', 'origin'],
        capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        return None
    return parse_repo_from_remote(result.stdout)


def _within_root(root, candidate):
    try:
        resolved_root = root.resolve()
        resolved_candidate = candidate.resolve()
        resolved_candidate.relative_to(resolved_root)
        return True
    except (OSError, ValueError):
        return False


def find_repo_seed_dir(seed_root, repo):
    """Locate the repository directory beneath the read-only seed root."""
    if not seed_root.is_dir():
        return None
    validated = validate_repo_name(repo)
    candidates = [seed_root / validated]
    if '/' in validated:
        candidates.append(seed_root / validated.replace('/', '-'))
        candidates.append(seed_root / validated.rsplit('/', 1)[-1])
    for candidate in candidates:
        if candidate.is_dir() and _within_root(seed_root, candidate):
            return candidate
    return None


def cargo_lock_sha256(workspace):
    lockfile = workspace / 'Cargo.lock'
    if not lockfile.is_file():
        return None
    return hashlib.sha256(lockfile.read_bytes()).hexdigest()


SAFE_CARGO_HOME_ENTRIES = frozenset({'registry', 'git'})


def find_target_seed(repo_seed_dir, workspace, *, seed_root=None):
    """Find the best target/ seed: exact Cargo.lock hash, dev/target, or latest/target."""
    boundary = repo_seed_dir if seed_root is None else seed_root
    candidates = []
    lock_hash = cargo_lock_sha256(workspace)
    if lock_hash:
        candidates.append(repo_seed_dir / lock_hash / 'target')
    candidates.append(repo_seed_dir / 'dev' / 'target')
    candidates.append(repo_seed_dir / 'latest' / 'target')
    for candidate in candidates:
        if candidate.is_dir() and _within_root(boundary, candidate):
            return candidate
    return None


def find_cargo_home_seed(seed_root, repo_seed_dir):
    """Find a warm cargo-home seed for the repo or shared across repos."""
    candidates = [
        repo_seed_dir / 'dev' / 'cargo-home',
        repo_seed_dir / 'latest' / 'cargo-home',
        seed_root / 'shared' / 'cargo-home',
    ]
    for candidate in candidates:
        if candidate.is_dir() and _within_root(seed_root, candidate):
            return candidate
    return None


def _run_cp_reflink(src, dst, *, require_reflink=False, runner=subprocess.run):
    flag = '--reflink=always' if require_reflink else '--reflink=auto'
    cmd = ['cp', '-a', flag, '--', str(src), str(dst)]
    runner(cmd, check=True)


def _ensure_user_writable(path):
    """Recursively ensure copied dirs/files from a read-only mount allow owner writes without following symlinks."""
    if not os.path.lexists(path) or os.path.islink(path):
        return
    try:
        st = os.lstat(path)
        if os.path.isdir(path):
            os.chmod(path, st.st_mode | 0o700)
            for root, dirs, files in os.walk(path, followlinks=False):
                root_path = Path(root)
                for name in dirs:
                    p = root_path / name
                    if not p.is_symlink():
                        os.chmod(p, os.lstat(p).st_mode | 0o700)
                for name in files:
                    p = root_path / name
                    if not p.is_symlink():
                        os.chmod(p, os.lstat(p).st_mode | 0o200)
        else:
            os.chmod(path, st.st_mode | 0o200)
    except OSError:
        pass


def seed_target_dir(src, dst, *, force=False, require_reflink=False, runner=subprocess.run):
    """Reflink a warm target/ seed into dst unless dst is already populated."""
    if os.path.islink(dst):
        return False
    if dst.exists() and any(dst.iterdir()) and not force:
        return False
    dst.mkdir(parents=True, exist_ok=True)
    _run_cp_reflink(f'{src}/.', dst, require_reflink=require_reflink, runner=runner)
    _ensure_user_writable(dst)
    return True


def seed_cargo_home(src, dst, *, force=False, require_reflink=False, runner=subprocess.run):
    """Reflink allowlisted warm cargo-home caches into dst without importing config or credentials."""
    if os.path.islink(dst):
        return False
    dst.mkdir(parents=True, exist_ok=True)
    seeded = False
    for entry in sorted(src.iterdir(), key=lambda p: p.name):
        if entry.name not in SAFE_CARGO_HOME_ENTRIES or entry.is_symlink():
            continue
        target = dst / entry.name
        if os.path.islink(target):
            continue
        if os.path.lexists(target) and not force:
            continue
        _run_cp_reflink(entry, target, require_reflink=require_reflink, runner=runner)
        _ensure_user_writable(target)
        seeded = True
    return seeded


def seed_workspace(
    *,
    workspace,
    seed_root=DEFAULT_SEED_ROOT,
    repo=None,
    target_dir=None,
    cargo_home=None,
    force=False,
    require_reflink=False,
    env=None,
    runner=subprocess.run,
):
    """Seed Cargo target/ and CARGO_HOME for `workspace` when RO NVMe seeds exist."""
    mapping = os.environ if env is None else env
    workspace = Path(workspace)
    seed_root = Path(seed_root)
    result = {
        'repo': None,
        'seed_root_present': seed_root.is_dir(),
        'seeded_target': False,
        'seeded_cargo_home': False,
        'target_src': None,
        'cargo_home_src': None,
    }
    if not seed_root.is_dir():
        return result

    detected = validate_repo_name(repo) if repo else detect_repo(workspace, env=mapping)
    result['repo'] = detected
    if not detected:
        return result

    repo_seed_dir = find_repo_seed_dir(seed_root, detected)
    if repo_seed_dir is None:
        return result

    dest_target = Path(target_dir) if target_dir else Path(mapping.get('CARGO_TARGET_DIR') or (workspace / 'target'))
    dest_cargo = Path(cargo_home) if cargo_home else Path(mapping.get('CARGO_HOME') or (Path.home() / '.cargo'))

    target_src = find_target_seed(repo_seed_dir, workspace, seed_root=seed_root)
    if target_src is not None:
        result['target_src'] = str(target_src)
        result['seeded_target'] = seed_target_dir(
            target_src, dest_target, force=force,
            require_reflink=require_reflink, runner=runner,
        )

    cargo_src = find_cargo_home_seed(seed_root, repo_seed_dir)
    if cargo_src is not None:
        result['cargo_home_src'] = str(cargo_src)
        result['seeded_cargo_home'] = seed_cargo_home(
            cargo_src, dest_cargo, force=force,
            require_reflink=require_reflink, runner=runner,
        )

    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', help='Repository slug (owner/repo); auto-detected from git origin if omitted')
    parser.add_argument('--workspace', default='.', help='Workspace root directory (default: .)')
    parser.add_argument(
        '--seed-root',
        default=os.environ.get('BUZZ_CARGO_SEED_ROOT', str(DEFAULT_SEED_ROOT)),
        help='Read-only NVMe seed mount root (default: /var/lib/ci-nvme/seeds)',
    )
    parser.add_argument('--target-dir', help='Destination Cargo target directory (default: CARGO_TARGET_DIR or <workspace>/target)')
    parser.add_argument('--cargo-home', help='Destination CARGO_HOME directory (default: CARGO_HOME or ~/.cargo)')
    parser.add_argument('--force', action='store_true', help='Overwrite existing target/ or cargo-home entries')
    parser.add_argument(
        '--require-reflink',
        action='store_true',
        default=os.environ.get('BUZZ_SEED_REQUIRE_REFLINK') == '1',
        help='Require copy-on-write reflinks (--reflink=always)',
    )
    parser.add_argument('--json', action='store_true', dest='as_json', help='Print result as JSON')
    parser.add_argument('--quiet', action='store_true', help='Suppress informational messages')
    args = parser.parse_args(argv)

    result = seed_workspace(
        workspace=args.workspace,
        seed_root=args.seed_root,
        repo=args.repo,
        target_dir=args.target_dir,
        cargo_home=args.cargo_home,
        force=args.force,
        require_reflink=args.require_reflink,
    )
    if args.as_json:
        print(json.dumps(result))
    elif not args.quiet:
        if result['seeded_target'] or result['seeded_cargo_home']:
            print(
                f"buzz-seed-cargo: repo={result['repo']} "
                f"target={result['seeded_target']} cargo_home={result['seeded_cargo_home']}"
            )
    return 0


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.CalledProcessError) as exc:
        print(f'buzz-seed-cargo: {exc}', file=sys.stderr)
        sys.exit(1)
