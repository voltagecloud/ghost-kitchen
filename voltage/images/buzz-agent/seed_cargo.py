#!/usr/bin/env python3
"""Reflink warm Cargo target/ and CARGO_HOME seeds from read-only NVMe mounts.

When a node mounts `/var/lib/ci-nvme/seeds` read-only into a coding-agent Pod,
`buzz-seed-cargo` performs a copy-on-write reflink copy of warm Cargo artifacts
into job-private writable storage.

For OrderUp `voltagecloud/backend` coding jobs (`--backend-safe` and
`--exec-backend-cargo`), compiled `target/` reuse requires a verified
`seed-meta.json` manifest matching provenance, repository, base commit,
Cargo.lock, rustc toolchain, target triple, flags/profile, and clean source
invalidation, with strict `--reflink=always` and atomic staging. On mismatch it
falls back to allowlisted dependency-only `CARGO_HOME` reuse (`registry`,
`git`) or an ordinary cold build, with no generic `latest`/`dev` or foreign
target fallback.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import tomllib

DEFAULT_SEED_ROOT = Path('/var/lib/ci-nvme/seeds')
REPO_SEGMENT_RE = re.compile(r'^[A-Za-z0-9_.-]+$')
HTTPS_REMOTE_RE = re.compile(r'^https?://[^/\s]+/([^/\s]+/[^/\s]+?)(?:\.git)?/?$')
SSH_SCP_REMOTE_RE = re.compile(r'^[^@\s]+@[^:\s]+:([^/\s]+/[^/\s]+?)(?:\.git)?/?$')
SSH_URL_REMOTE_RE = re.compile(r'^ssh://[^/\s]+/([^/\s]+/[^/\s]+?)(?:\.git)?/?$')
OID_RE = re.compile(r'^[0-9a-f]{40}$')
SHA256_RE = re.compile(r'^[0-9a-f]{64}$')

SAFE_CARGO_HOME_ENTRIES = frozenset({'registry', 'git'})
BACKEND_REPOS = frozenset({'voltagecloud/backend'})
TRUSTED_SEED_PRODUCERS = frozenset({'order-up-verifier', 'order-up-seed', 'ci-seed-sync'})
SEED_META_FILENAME = 'seed-meta.json'
MAX_SEED_META_BYTES = 64 * 1024
MAX_CARGO_TOML_BYTES = 1024 * 1024
COMPACT_DEBUG_LEVEL = 'line-tables-only'
SEED_MTIME_MARGIN_SECONDS = 2.0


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


def _has_symlink_component(path, *, stop_at=None):
    """Return True if `path` or any existing ancestor below `stop_at` is a symlink."""
    path = Path(os.path.abspath(str(path)))
    stop = Path(os.path.abspath(str(stop_at))) if stop_at is not None else None
    current = path
    while True:
        if os.path.islink(current):
            return True
        if stop is not None and current == stop:
            return False
        parent = current.parent
        if parent == current:
            return False
        current = parent


def _within_root(root, candidate):
    try:
        if _has_symlink_component(candidate, stop_at=root):
            return False
        resolved_root = root.resolve()
        resolved_candidate = candidate.resolve()
        resolved_candidate.relative_to(resolved_root)
        return True
    except (OSError, ValueError):
        return False


def _read_regular_file_bounded(path, max_bytes):
    """Read a regular non-symlink file with a strict byte limit."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError('not a regular file')
        if st.st_size > max_bytes:
            raise ValueError('file exceeds size limit')
        with os.fdopen(fd, 'rb') as handle:
            fd = -1
            data = handle.read(max_bytes + 1)
            if len(data) > max_bytes:
                raise ValueError('file exceeds size limit')
            return data
    finally:
        if fd >= 0:
            os.close(fd)


def find_repo_seed_dir(seed_root, repo):
    """Locate the repository directory beneath the read-only seed root."""
    if not seed_root.is_dir() or os.path.islink(seed_root):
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


def find_backend_repo_seed_dir(seed_root, repo):
    """Locate an authorized `voltagecloud/backend` seed directory without generic fallbacks."""
    if repo not in BACKEND_REPOS:
        return None
    if not seed_root.is_dir() or os.path.islink(seed_root):
        return None
    candidates = [
        seed_root / repo,
        seed_root / repo.replace('/', '-'),
    ]
    for candidate in candidates:
        if candidate.is_dir() and _within_root(seed_root, candidate):
            return candidate
    return None


def cargo_lock_sha256(workspace):
    lockfile = workspace / 'Cargo.lock'
    if not os.path.lexists(lockfile) or os.path.islink(lockfile):
        return None
    try:
        fd = os.open(lockfile, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return None
        hasher = hashlib.sha256()
        with os.fdopen(fd, 'rb') as handle:
            fd = -1
            for chunk in iter(lambda: handle.read(262144), b''):
                hasher.update(chunk)
        return hasher.hexdigest()
    finally:
        if fd >= 0:
            os.close(fd)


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


def _run_cp_reflink(src, dst, *, require_reflink=False, runner=subprocess.run, quiet=False):
    flag = '--reflink=always' if require_reflink else '--reflink=auto'
    cmd = ['cp', '-a', flag, '--', str(src), str(dst)]
    if quiet:
        runner(cmd, check=True, capture_output=True, text=True)
    else:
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


def _clamp_tree_mtimes(path, max_mtime):
    """Clamp file and directory mtimes to <= max_mtime without following symlinks.

    Prevents future or same-tick seeded artifact mtimes from masking subsequent
    local edits in Cargo's fingerprint checks.
    """
    if not os.path.lexists(path) or os.path.islink(path):
        return
    try:
        for root, dirs, files in os.walk(path, topdown=False, followlinks=False):
            root_path = Path(root)
            for name in files:
                p = root_path / name
                if p.is_symlink():
                    continue
                st = os.lstat(p)
                if st.st_mtime > max_mtime:
                    os.utime(p, (min(st.st_atime, max_mtime), max_mtime), follow_symlinks=False)
            for name in dirs:
                p = root_path / name
                if p.is_symlink():
                    continue
                st = os.lstat(p)
                if st.st_mtime > max_mtime:
                    os.utime(p, (min(st.st_atime, max_mtime), max_mtime), follow_symlinks=False)
        st = os.lstat(path)
        if st.st_mtime > max_mtime:
            os.utime(path, (min(st.st_atime, max_mtime), max_mtime), follow_symlinks=False)
    except OSError:
        pass


def _check_safe_destination(dst, *, root=None):
    """Return True if `dst` is safe to populate (no symlink components, not a non-dir)."""
    if os.path.islink(dst):
        return False
    if _has_symlink_component(dst, stop_at=root):
        return False
    if os.path.lexists(dst) and not os.path.isdir(dst):
        return False
    return True


def _stage_and_place(
    src,
    dst,
    *,
    force=False,
    require_reflink=True,
    clamp_mtime=False,
    runner=subprocess.run,
    root=None,
):
    """Copy `src` into a sibling staging dir and atomically place it at `dst`.

    Avoids partial failed seeds, concurrent overwrite races, symlink following,
    and full copies when `require_reflink=True` and reflink is unavailable.
    Returns `(placed: bool, reason: str)`.
    """
    dst = Path(dst)
    if not _check_safe_destination(dst, root=root):
        return False, 'unsafe_destination'
    if dst.exists() and any(dst.iterdir()) and not force:
        return False, 'destination_populated'

    parent = dst.parent
    if _has_symlink_component(parent, stop_at=root):
        return False, 'unsafe_destination'
    parent.mkdir(parents=True, exist_ok=True)
    if not _check_safe_destination(dst, root=root):
        return False, 'unsafe_destination'

    staging = Path(tempfile.mkdtemp(prefix='.buzz-seed-stage-', dir=str(parent)))
    try:
        try:
            _run_cp_reflink(
                f'{src}/.',
                staging,
                require_reflink=require_reflink,
                runner=runner,
                quiet=True,
            )
        except subprocess.CalledProcessError:
            return False, 'reflink_unsupported' if require_reflink else 'copy_failed'

        _ensure_user_writable(staging)
        if clamp_mtime:
            _clamp_tree_mtimes(staging, time.time() - SEED_MTIME_MARGIN_SECONDS)

        if force and dst.exists() and dst.is_dir() and not os.path.islink(dst):
            backup = parent / f'.buzz-seed-old-{os.getpid()}-{time.time_ns()}'
            os.rename(dst, backup)
            try:
                os.rename(staging, dst)
            except OSError:
                os.rename(backup, dst)
                raise
            shutil.rmtree(backup, ignore_errors=True)
        else:
            try:
                os.rename(staging, dst)
            except OSError:
                return False, 'destination_populated'
        staging = None
        return True, 'ok'
    finally:
        if staging is not None and staging.exists():
            shutil.rmtree(staging, ignore_errors=True)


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


def seed_cargo_home_safe(src, dst, *, force=False, require_reflink=True, runner=subprocess.run, root=None):
    """Atomically reflink allowlisted cargo-home entries (`registry`, `git`) without credentials/config."""
    dst = Path(dst)
    if not _check_safe_destination(dst, root=root):
        return 'skip', 'unsafe_destination'
    dst.mkdir(parents=True, exist_ok=True)
    placed_any = False
    saw_entry = False
    last_skip_reason = 'no_allowlisted_entries'
    for entry in sorted(src.iterdir(), key=lambda p: p.name):
        if entry.name not in SAFE_CARGO_HOME_ENTRIES or entry.is_symlink() or not entry.is_dir():
            continue
        saw_entry = True
        target = dst / entry.name
        placed, reason = _stage_and_place(
            entry,
            target,
            force=force,
            require_reflink=require_reflink,
            clamp_mtime=False,
            runner=runner,
            root=dst,
        )
        if placed:
            placed_any = True
        else:
            last_skip_reason = reason
    if placed_any:
        return 'hit', 'ok'
    if not saw_entry:
        return 'miss', 'no_allowlisted_entries'
    return 'skip', last_skip_reason


def detect_rustc_info(env=None, runner=subprocess.run):
    """Return `(release, commit_hash, host)` from `rustc -vV`, or None on failure."""
    mapping = os.environ if env is None else env
    try:
        proc = runner(
            ['rustc', '-vV'],
            capture_output=True, text=True, check=False, env=mapping,
        )
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    fields = {}
    for line in proc.stdout.splitlines():
        key, sep, value = line.partition(':')
        if sep:
            fields[key.strip()] = value.strip()
    release = fields.get('release')
    commit_hash = fields.get('commit-hash')
    host = fields.get('host')
    if not (release and commit_hash and host):
        return None
    return {
        'release': release,
        'commit_hash': commit_hash,
        'host': host,
    }


def _cli_config_sets_profile_debug(cli_args, profile_name):
    """Return True if `--config` arguments explicitly set `profile.<profile_name>.debug`."""
    prefix = f'profile.{profile_name}.debug'
    args = list(cli_args)
    for idx, arg in enumerate(args):
        value = None
        if arg == '--config' and idx + 1 < len(args):
            value = args[idx + 1]
        elif arg.startswith('--config='):
            value = arg.split('=', 1)[1]
        if value is not None:
            key = value.split('=', 1)[0].strip()
            if key == prefix:
                return True
            try:
                parsed = tomllib.loads(value)
                prof = parsed.get('profile')
                if isinstance(prof, dict):
                    p = prof.get(profile_name)
                    if isinstance(p, dict) and 'debug' in p:
                        return True
            except (ValueError, tomllib.TOMLDecodeError):
                pass
    return False


def _normalize_debug_value(value):
    if value is None:
        return ''
    if isinstance(value, bool):
        return 'true' if value else 'false'
    return str(value).strip()


def effective_profile_settings(workspace, env=None, cli_args=()):
    """Compute compact dev/test debug defaults while preserving explicit settings.

    Cargo's `test` profile inherits from `dev` by default. When `dev` debug is
    explicitly configured (via CLI `--config`, `CARGO_PROFILE_DEV_DEBUG`, or
    `Cargo.toml [profile.dev] debug`) and `test` has no explicit debug
    override, `CARGO_PROFILE_TEST_DEBUG` is NOT injected so `test` preserves
    its inherited `dev` debug setting.

    Returns a dict with:
    - `recommended_env`: env vars to add only where no explicit env, CLI
      `--config`, or `Cargo.toml` profile setting exists.
    - `effective_dev_debug`: effective dev debug setting string (or
      `'cli-override'` if overridden on the command line).
    - `effective_test_debug`: effective test debug setting string (or
      `'cli-override'`).
    """
    mapping = os.environ if env is None else env
    workspace = Path(workspace)
    manifest_profiles = {}
    manifest_path = workspace / 'Cargo.toml'
    if os.path.lexists(manifest_path) and not os.path.islink(manifest_path):
        try:
            raw = _read_regular_file_bounded(manifest_path, MAX_CARGO_TOML_BYTES)
            parsed = tomllib.loads(raw.decode('utf-8'))
            if isinstance(parsed.get('profile'), dict):
                manifest_profiles = parsed['profile']
        except (OSError, ValueError, UnicodeError, tomllib.TOMLDecodeError):
            pass

    recommended_env = {}
    effective = {}

    # Evaluate `dev` first because `test` inherits from `dev` by default.
    dev_explicit = False
    dev_table = manifest_profiles.get('dev')
    if _cli_config_sets_profile_debug(cli_args, 'dev'):
        dev_explicit = True
        effective['dev'] = 'cli-override'
    elif 'CARGO_PROFILE_DEV_DEBUG' in mapping and mapping['CARGO_PROFILE_DEV_DEBUG'].strip() != '':
        dev_explicit = True
        effective['dev'] = mapping['CARGO_PROFILE_DEV_DEBUG'].strip()
    elif isinstance(dev_table, dict) and 'debug' in dev_table:
        dev_explicit = True
        effective['dev'] = _normalize_debug_value(dev_table['debug'])
    else:
        recommended_env['CARGO_PROFILE_DEV_DEBUG'] = COMPACT_DEBUG_LEVEL
        effective['dev'] = COMPACT_DEBUG_LEVEL

    # Evaluate `test`: preserve explicit test settings, non-dev `inherits`,
    # or inherited explicit `dev` debug settings.
    test_table = manifest_profiles.get('test')
    test_inherits = (
        test_table.get('inherits').strip()
        if isinstance(test_table, dict) and isinstance(test_table.get('inherits'), str)
        else 'dev'
    )
    test_inherits_env = mapping.get('CARGO_PROFILE_TEST_INHERITS', '').strip()
    if test_inherits_env:
        test_inherits = test_inherits_env

    if _cli_config_sets_profile_debug(cli_args, 'test'):
        effective['test'] = 'cli-override'
    elif 'CARGO_PROFILE_TEST_DEBUG' in mapping and mapping['CARGO_PROFILE_TEST_DEBUG'].strip() != '':
        effective['test'] = mapping['CARGO_PROFILE_TEST_DEBUG'].strip()
    elif isinstance(test_table, dict) and 'debug' in test_table:
        effective['test'] = _normalize_debug_value(test_table['debug'])
    elif test_inherits != 'dev':
        effective['test'] = f'inherits:{test_inherits}'
    elif dev_explicit:
        effective['test'] = effective['dev']
    else:
        recommended_env['CARGO_PROFILE_TEST_DEBUG'] = COMPACT_DEBUG_LEVEL
        effective['test'] = COMPACT_DEBUG_LEVEL

    return {
        'recommended_env': recommended_env,
        'effective_dev_debug': effective['dev'],
        'effective_test_debug': effective['test'],
    }


def compute_build_fingerprint(workspace, env=None, *, rustc_info=None, profile_settings=None, cli_args=(), runner=subprocess.run):
    """Build the canonical provenance tuple for compiled `target/` compatibility."""
    mapping = os.environ if env is None else env
    if rustc_info is None:
        rustc_info = detect_rustc_info(env=mapping, runner=runner)
    if rustc_info is None:
        return None
    if profile_settings is None:
        profile_settings = effective_profile_settings(workspace, env=mapping, cli_args=cli_args)
    target_triple = mapping.get('CARGO_BUILD_TARGET', '').strip() or rustc_info['host']
    target_env_key = target_triple.upper().replace('-', '_')
    return {
        'cargo_lock_sha256': cargo_lock_sha256(Path(workspace)),
        'rustc_release': rustc_info['release'],
        'rustc_commit_hash': rustc_info['commit_hash'],
        'target_triple': target_triple,
        'linker': mapping.get(f'CARGO_TARGET_{target_env_key}_LINKER', '').strip(),
        'rustflags': mapping.get('RUSTFLAGS', '').strip(),
        'target_rustflags': mapping.get(f'CARGO_TARGET_{target_env_key}_RUSTFLAGS', '').strip(),
        'profile_dev_debug': profile_settings['effective_dev_debug'],
        'profile_test_debug': profile_settings['effective_test_debug'],
    }


def read_seed_meta(seed_dir, seed_root):
    """Validate and parse `<seed_dir>/seed-meta.json` from the trusted RO seed root."""
    if not seed_dir.is_dir() or not _within_root(seed_root, seed_dir):
        return None, 'unsafe_seed_dir'
    meta_path = seed_dir / SEED_META_FILENAME
    if not os.path.lexists(meta_path):
        return None, 'meta_missing'
    if os.path.islink(meta_path):
        return None, 'unsafe_meta_symlink'
    try:
        raw = _read_regular_file_bounded(meta_path, MAX_SEED_META_BYTES)
        meta = json.loads(raw.decode('utf-8'))
    except (OSError, ValueError, UnicodeError):
        return None, 'meta_invalid'
    if not isinstance(meta, dict):
        return None, 'meta_invalid'
    if type(meta.get('schema_version')) is not int or meta['schema_version'] != 1:
        return None, 'meta_schema_mismatch'
    producer = meta.get('producer')
    if not isinstance(producer, str) or producer not in TRUSTED_SEED_PRODUCERS:
        return None, 'untrusted_producer'
    repository = meta.get('repository')
    if not isinstance(repository, str) or repository not in BACKEND_REPOS:
        return None, 'foreign_repo_seed'
    base_commit = meta.get('base_commit')
    if not isinstance(base_commit, str) or not OID_RE.fullmatch(base_commit):
        return None, 'invalid_base_commit'
    lock_sha = meta.get('cargo_lock_sha256')
    if not isinstance(lock_sha, str) or not SHA256_RE.fullmatch(lock_sha):
        return None, 'invalid_lock_sha'
    for field in ('rustc_release', 'rustc_commit_hash', 'target_triple'):
        if not isinstance(meta.get(field), str) or not meta[field].strip():
            return None, f'missing_{field}'
    for field in ('linker', 'rustflags', 'target_rustflags', 'profile_dev_debug', 'profile_test_debug'):
        if not isinstance(meta.get(field), str):
            return None, f'invalid_{field}'
    return meta, None


def _is_manifest_path(rel_path):
    name = Path(rel_path).name
    return name in ('Cargo.toml', 'Cargo.lock') or rel_path.startswith('.cargo/')


def verify_source_invalidation(workspace, meta_base_commit, *, head_commit=None, env=None):
    """Verify workspace base commit and collect changed files requiring fresh mtimes.

    Returns `(ok: bool, reason: str, changed_files: list[Path])`.
    """
    workspace = Path(workspace)
    mapping = os.environ if env is None else env
    if head_commit is None:
        head_proc = subprocess.run(
            ['git', '-C', str(workspace), 'rev-parse', 'HEAD'],
            capture_output=True, text=True, check=False, env=mapping,
        )
        if head_proc.returncode != 0:
            return False, 'git_head_unknown', []
        head_commit = head_proc.stdout.strip()
    if not OID_RE.fullmatch(head_commit):
        return False, 'git_head_invalid', []

    changed = set()
    if head_commit != meta_base_commit:
        anc = subprocess.run(
            ['git', '-C', str(workspace), 'merge-base', '--is-ancestor', meta_base_commit, head_commit],
            capture_output=True, text=True, check=False, env=mapping,
        )
        if anc.returncode != 0:
            return False, 'base_commit_mismatch', []
        diff = subprocess.run(
            ['git', '-C', str(workspace), 'diff', '--name-only', '-z', meta_base_commit, head_commit],
            capture_output=True, check=False, env=mapping,
        )
        if diff.returncode != 0:
            return False, 'base_diff_failed', []
        for raw_name in diff.stdout.split(b'\0'):
            if not raw_name:
                continue
            rel = raw_name.decode('utf-8', errors='surrogateescape')
            if _is_manifest_path(rel):
                return False, 'manifest_changed', []
            changed.add(workspace / rel)

    status = subprocess.run(
        ['git', '-C', str(workspace), 'status', '--porcelain=v1', '-uall', '-z'],
        capture_output=True, check=False, env=mapping,
    )
    if status.returncode != 0:
        return False, 'git_status_failed', []
    entries = status.stdout.split(b'\0')
    idx = 0
    while idx < len(entries):
        entry = entries[idx]
        idx += 1
        if not entry or len(entry) < 4:
            continue
        code = entry[:2]
        rel = entry[3:].decode('utf-8', errors='surrogateescape')
        if code[:1] in (b'R', b'C') or code[1:2] in (b'R', b'C'):
            idx += 1
        if _is_manifest_path(rel):
            return False, 'manifest_dirty', []
        changed.add(workspace / rel)

    return True, 'ok', sorted(changed)


def _match_target_metadata(meta, build_fp):
    """Compare verified seed metadata against the current build fingerprint."""
    if not build_fp.get('cargo_lock_sha256'):
        return 'lockfile_missing'
    if meta['cargo_lock_sha256'] != build_fp['cargo_lock_sha256']:
        return 'lockfile_mismatch'
    if (meta['rustc_release'] != build_fp['rustc_release']
            or meta['rustc_commit_hash'] != build_fp['rustc_commit_hash']):
        return 'toolchain_mismatch'
    if meta['target_triple'] != build_fp['target_triple']:
        return 'target_mismatch'
    if (meta['linker'] != build_fp['linker']
            or meta['rustflags'] != build_fp['rustflags']
            or meta['target_rustflags'] != build_fp['target_rustflags']):
        return 'flags_mismatch'
    if (meta['profile_dev_debug'] != build_fp['profile_dev_debug']
            or meta['profile_test_debug'] != build_fp['profile_test_debug']):
        return 'profile_mismatch'
    return None


def _touch_changed_files(paths, min_mtime):
    """Ensure changed workspace files have mtimes strictly newer than clamped target/."""
    for path in paths:
        if not os.path.lexists(path) or os.path.islink(path):
            continue
        try:
            st = os.lstat(path)
            if stat.S_ISREG(st.st_mode) and st.st_mtime < min_mtime:
                os.utime(path, (max(st.st_atime, min_mtime), min_mtime), follow_symlinks=False)
        except OSError:
            pass


def format_backend_summary(result):
    """Format a compact, non-sensitive one-line summary for stderr."""
    return (
        f"buzz-seed-cargo: status={result['status']} reason={result['reason']} "
        f"repo={result['repo'] or 'unknown'} "
        f"target={result['target_status']}({result['target_reason']}) "
        f"cargo_home={result['cargo_home_status']}({result['cargo_home_reason']}) "
        f"duration_ms={result['duration_ms']}"
    )


def seed_backend_workspace(
    *,
    workspace,
    seed_root=DEFAULT_SEED_ROOT,
    repo=None,
    base_commit=None,
    target_dir=None,
    cargo_home=None,
    force=False,
    require_reflink=True,
    env=None,
    cli_args=(),
    runner=subprocess.run,
    rustc_info=None,
):
    """Safely seed Cargo artifacts for `voltagecloud/backend` coding jobs.

    Compiled `target/` reuse requires verified provenance, base commit,
    Cargo.lock, toolchain, target triple, flags/profile, clean source
    invalidation, and `--reflink=always`. Mismatches fall back to allowlisted
    dependency-only `CARGO_HOME` reuse (`registry`, `git`) or cold builds.
    """
    started = time.monotonic()
    mapping = os.environ if env is None else env
    workspace = Path(workspace)
    seed_root = Path(seed_root)

    def finish(status, reason, *, repo_slug=None, target_status='skip', target_reason='not_attempted',
               cargo_home_status='skip', cargo_home_reason='not_attempted'):
        return {
            'status': status,
            'reason': reason,
            'repo': repo_slug,
            'seed_root_present': seed_root.is_dir() and not os.path.islink(seed_root),
            'seeded_target': target_status == 'hit',
            'seeded_cargo_home': cargo_home_status == 'hit',
            'target_status': target_status,
            'target_reason': target_reason,
            'cargo_home_status': cargo_home_status,
            'cargo_home_reason': cargo_home_reason,
            'duration_ms': round((time.monotonic() - started) * 1000),
        }

    detected = validate_repo_name(repo) if repo else detect_repo(workspace, env=mapping)
    if detected not in BACKEND_REPOS:
        return finish(
            'skip', 'unscoped_repo', repo_slug=detected,
            target_status='skip', target_reason='unscoped_repo',
            cargo_home_status='skip', cargo_home_reason='unscoped_repo',
        )

    if not seed_root.is_dir() or os.path.islink(seed_root):
        return finish(
            'skip', 'no_seed_mount', repo_slug=detected,
            target_status='skip', target_reason='no_seed_mount',
            cargo_home_status='skip', cargo_home_reason='no_seed_mount',
        )

    repo_seed_dir = find_backend_repo_seed_dir(seed_root, detected)
    if repo_seed_dir is None:
        return finish(
            'miss', 'no_repo_seed', repo_slug=detected,
            target_status='miss', target_reason='no_repo_seed',
            cargo_home_status='miss', cargo_home_reason='no_repo_seed',
        )

    dest_target = Path(target_dir) if target_dir else Path(mapping.get('CARGO_TARGET_DIR') or (workspace / 'target'))
    dest_cargo = Path(cargo_home) if cargo_home else Path(mapping.get('CARGO_HOME') or (Path.home() / '.cargo'))

    build_fp = compute_build_fingerprint(
        workspace, env=mapping, rustc_info=rustc_info, cli_args=cli_args, runner=runner,
    )
    if build_fp is None:
        return finish(
            'miss', 'rustc_unavailable', repo_slug=detected,
            target_status='miss', target_reason='rustc_unavailable',
            cargo_home_status='skip', cargo_home_reason='rustc_unavailable',
        )

    candidates = []
    if build_fp['cargo_lock_sha256']:
        candidates.append(repo_seed_dir / build_fp['cargo_lock_sha256'])
    candidates.append(repo_seed_dir)

    target_status, target_reason = 'miss', 'no_valid_seed'
    dep_seed_dir = None
    first_meta_reason = None

    for candidate in candidates:
        if not candidate.is_dir() or not _within_root(seed_root, candidate):
            continue
        meta, meta_err = read_seed_meta(candidate, seed_root)
        if meta_err is not None:
            if first_meta_reason is None:
                first_meta_reason = meta_err
            continue
        if dep_seed_dir is None:
            ch = candidate / 'cargo-home'
            if ch.is_dir() and _within_root(seed_root, ch):
                dep_seed_dir = ch

        mismatch = _match_target_metadata(meta, build_fp)
        if mismatch is not None:
            target_status, target_reason = 'miss', mismatch
            continue

        inv_ok, inv_reason, changed_files = verify_source_invalidation(
            workspace, meta['base_commit'], head_commit=base_commit, env=mapping,
        )
        if not inv_ok:
            target_status, target_reason = 'miss', inv_reason
            continue

        target_src = candidate / 'target'
        if not target_src.is_dir() or not _within_root(seed_root, target_src):
            target_status, target_reason = 'miss', 'target_missing'
            continue

        placed, place_reason = _stage_and_place(
            target_src,
            dest_target,
            force=force,
            require_reflink=require_reflink,
            clamp_mtime=True,
            runner=runner,
        )
        if placed:
            _touch_changed_files(changed_files, time.time())
            target_status, target_reason = 'hit', 'ok'
        else:
            target_status, target_reason = 'skip', place_reason
        break
    else:
        if target_reason == 'no_valid_seed' and first_meta_reason is not None:
            target_reason = first_meta_reason

    cargo_home_status, cargo_home_reason = 'miss', 'no_cargo_home_seed'
    if dep_seed_dir is not None:
        cargo_home_status, cargo_home_reason = seed_cargo_home_safe(
            dep_seed_dir,
            dest_cargo,
            force=force,
            require_reflink=require_reflink,
            runner=runner,
        )

    if target_status == 'hit':
        overall_status, overall_reason = 'hit', 'ok'
    elif cargo_home_status == 'hit':
        overall_status, overall_reason = 'dep_only', target_reason
    elif target_status == 'skip':
        overall_status, overall_reason = 'skip', target_reason
    else:
        overall_status, overall_reason = 'miss', target_reason

    return finish(
        overall_status,
        overall_reason,
        repo_slug=detected,
        target_status=target_status,
        target_reason=target_reason,
        cargo_home_status=cargo_home_status,
        cargo_home_reason=cargo_home_reason,
    )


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


def exec_backend_cargo(workspace, real_cargo, cargo_args, *, seed_root=DEFAULT_SEED_ROOT, env=None):
    """Prepare backend compact debug env + safe first-build seed, then exec cargo."""
    mapping = dict(os.environ if env is None else env)
    workspace = Path(workspace)
    try:
        detected = detect_repo(workspace, env=mapping)
    except ValueError:
        detected = None
    if detected not in BACKEND_REPOS:
        os.execvpe(real_cargo, [real_cargo, *cargo_args], mapping)

    profile_settings = effective_profile_settings(workspace, env=mapping, cli_args=cargo_args)
    mapping.update(profile_settings['recommended_env'])

    seed_root_path = Path(seed_root)
    dest_target = Path(mapping.get('CARGO_TARGET_DIR') or (workspace / 'target'))
    target_populated = (
        not os.path.islink(dest_target)
        and dest_target.is_dir()
        and any(dest_target.iterdir())
    )
    if seed_root_path.is_dir() and not os.path.islink(seed_root_path) and not target_populated:
        try:
            result = seed_backend_workspace(
                workspace=workspace,
                seed_root=seed_root_path,
                repo=detected,
                require_reflink=True,
                env=mapping,
                cli_args=cargo_args,
            )
            print(format_backend_summary(result), file=sys.stderr, flush=True)
        except (ValueError, OSError, subprocess.SubprocessError):
            print(f'buzz-seed-cargo: status=skip reason=seed_error repo={detected}',
                  file=sys.stderr, flush=True)

    os.execvpe(real_cargo, [real_cargo, *cargo_args], mapping)


def main(argv=None):
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if raw_argv and raw_argv[0] == '--exec-backend-cargo':
        sep = raw_argv.index('--') if '--' in raw_argv else len(raw_argv)
        own_args = raw_argv[1:sep]
        cargo_args = raw_argv[sep + 1:]
        parser = argparse.ArgumentParser(description='Exec cargo with backend compact debug info and safe seeding')
        parser.add_argument('--real-cargo', required=True)
        parser.add_argument('--workspace', required=True)
        parser.add_argument(
            '--seed-root',
            default=os.environ.get('BUZZ_CARGO_SEED_ROOT', str(DEFAULT_SEED_ROOT)),
        )
        parsed = parser.parse_args(own_args)
        exec_backend_cargo(
            workspace=parsed.workspace,
            real_cargo=parsed.real_cargo,
            cargo_args=cargo_args,
            seed_root=parsed.seed_root,
        )
        return 0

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
    parser.add_argument('--base-commit', help='Verified checkout base commit SHA (40 hex chars)')
    parser.add_argument('--backend-safe', action='store_true',
                        help='Run strict provenance-verified backend seeding (voltagecloud/backend only, reflink required)')
    parser.add_argument('--force', action='store_true', help='Overwrite existing target/ or cargo-home entries')
    parser.add_argument(
        '--require-reflink',
        action='store_true',
        default=os.environ.get('BUZZ_SEED_REQUIRE_REFLINK') == '1',
        help='Require copy-on-write reflinks (--reflink=always)',
    )
    parser.add_argument('--json', action='store_true', dest='as_json', help='Print result as JSON')
    parser.add_argument('--quiet', action='store_true', help='Suppress informational messages')
    args = parser.parse_args(raw_argv)

    if args.backend_safe:
        result = seed_backend_workspace(
            workspace=args.workspace,
            seed_root=args.seed_root,
            repo=args.repo,
            base_commit=args.base_commit,
            target_dir=args.target_dir,
            cargo_home=args.cargo_home,
            force=args.force,
            require_reflink=True,
        )
        if args.as_json:
            print(json.dumps(result))
        elif not args.quiet:
            print(format_backend_summary(result), file=sys.stderr)
        return 0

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
