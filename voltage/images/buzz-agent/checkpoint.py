#!/usr/bin/python3 -Es
"""Save and explicitly restore private development workspaces."""
import argparse
import base64
import concurrent.futures
import difflib
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import selectors
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid
from urllib.parse import urlsplit, urlunsplit

MAX_BYTES = 256 * 1024 * 1024
DENY_ONLY_PREFIX = 'deny-only/'
# Session subdirectory for unscanned archives (lifecycle::QUARANTINE_DIR).
QUARANTINE = 'quarantine/'
MAX_FILES = 50000
# All origins are asked at once; this bounds the whole save's network wait.
ORIGIN_SECONDS = 20
EXCLUDED = {'.git', '.aws', '.ssh', '.gnupg', '.config', '.codex', '.claude', '.gemini', '.grok',
            '.cache', '.local', '.npm', '.cargo', '.rustup', '.venv', 'venv',
            'node_modules', 'target', '__pycache__', 'dist', 'build', '.terraform'}
# Bounded harness state carried through a checkpoint, by workspace-relative
# directory: buzz-acp's handoff-return claims (crates/buzz-acp/src/deny_only.rs,
# `Returns`), one JSON store per agent key. A store missing after a restore
# fails closed in the harness, so an older image that drops this entry admits
# nothing twice.
HARNESS_STATE = ('.buzz/handoff-returns',)
HARNESS_STATE_NAME = re.compile('[0-9a-f]{64}\\.json')
# The harness store's own bound (wake_receipts::MAX_BYTES), and a file count.
MAX_STATE_BYTES = 1024 * 1024
MAX_STATE_FILES = 16
PRIVATE_NAMES = {'credentials', 'credentials.json', 'auth.json', 'id_rsa', 'id_ed25519',
                 '.npmrc', '.netrc', '.pypirc', '.git-credentials', 'antigravity-oauth-token'}
# buzz-acp discards this helper's output, so the exit code names the failed
# step (helper_step in crates/buzz-acp/src/checkpoint.rs).
STEPS = {'reading the checkpoint settings': 10, 'scanning for secrets': 11,
         'packing the workspace': 12, 'uploading the checkpoint': 13,
         'restoring the checkpoint': 14}
STEP = ['packing the workspace']


def step(name):
    STEP[0] = name


def run(*args, cwd=None, timeout=60, env=None, input=None):
    result = subprocess.run(args, cwd=cwd, env=env, input=input, capture_output=True, timeout=timeout)
    if result.returncode:
        raise ValueError('Checkpoint command failed; command output suppressed')
    return result.stdout


SAFE_GIT_ARGS = (
    '-c', 'core.hooksPath=/dev/null',
    '-c', 'core.fsmonitor=false',
    '-c', 'core.attributesFile=/dev/null',
    '-c', 'diff.external=',
    '-c', 'protocol.ext.allow=never',
)

SAFE_GIT_ENTRIES = (
    'objects', 'refs', 'packed-refs', 'index', 'shallow', 'logs',
    'worktrees', 'ORIG_HEAD', 'FETCH_HEAD', 'MERGE_HEAD',
    'CHERRY_PICK_HEAD', 'REVERT_HEAD', 'BISECT_LOG',
)

COMMON_GIT_ENTRIES = (
    'objects', 'refs', 'packed-refs', 'shallow', 'logs',
)


def git(repo, *args, **kwargs):
    return run('git', *SAFE_GIT_ARGS, '-C', str(repo), *args, **kwargs)


def _resolve_git_dir(repo, workspace=None):
    """Resolve `repo/.git` without executing Git against untrusted repo config."""
    dot_git = repo / '.git'
    if dot_git.is_symlink():
        raise ValueError('Checkpoint refused a symlinked .git entry')
    if dot_git.is_dir():
        return dot_git
    if dot_git.is_file():
        raw = dot_git.read_bytes()[:4096].decode('utf-8', errors='strict').strip()
        if not raw.startswith('gitdir:'):
            raise ValueError('Invalid .git file')
        target = Path(raw.split(':', 1)[1].strip())
        resolved = (target if target.is_absolute() else (repo / target)).resolve(strict=True)
        bound = (workspace or repo).resolve(strict=True)
        if not resolved.is_relative_to(bound):
            raise ValueError('Checkpoint refused an external .git gitdir')
        return resolved
    raise ValueError('Repository has no .git directory')


def _read_git_config_value(config_path, key):
    """Read one key from a specific config file without includes or repo execution."""
    if not config_path.is_file() or config_path.is_symlink():
        return None
    env = {k: v for k, v in os.environ.items()
           if not k.startswith('GIT_CONFIG_') and k not in ('GIT_DIR', 'GIT_WORK_TREE')}
    env['GIT_CONFIG_NOSYSTEM'] = '1'
    env['GIT_CONFIG_GLOBAL'] = '/dev/null'
    result = subprocess.run(
        ['git', 'config', '--no-includes', '--file', str(config_path), '--get', key],
        cwd='/', env=env, capture_output=True, timeout=15,
    )
    if result.returncode != 0:
        return None
    return result.stdout.decode().strip()


def _resolve_common_dir(real_git_dir, workspace=None):
    """Safely resolve `.git/commondir` for worktrees without exposing untrusted config."""
    commondir_file = real_git_dir / 'commondir'
    if commondir_file.is_symlink():
        raise ValueError('Checkpoint refused a symlinked .git/commondir')
    if not commondir_file.is_file():
        return None
    fd = os.open(commondir_file, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        raw_bytes = stream.read(4097)
    if len(raw_bytes) > 4096:
        raise ValueError('Repository commondir exceeds size limit')
    raw = raw_bytes.decode('utf-8', errors='strict').strip()
    if not raw:
        raise ValueError('Empty .git/commondir')
    target = Path(raw)
    try:
        resolved = (target if target.is_absolute() else (real_git_dir / target)).resolve(strict=True)
    except OSError as exc:
        raise ValueError('Invalid .git/commondir target') from exc
    bound = (workspace or real_git_dir).resolve(strict=True)
    if not resolved.is_relative_to(bound):
        raise ValueError('Checkpoint refused an external .git commondir')
    if not resolved.is_dir():
        raise ValueError('Repository commondir is not a directory')
    return resolved


def _safe_git_env(repo, workspace, safe_dir):
    """Build a private UID-owned GIT_DIR referencing only safe data from `repo/.git`.

    Untrusted workspace `.git/config`, `.git/hooks`, `.git/info/attributes`, and
    untrusted `.git/commondir` configs are never parsed by Git or gitleaks
    running as UID 10001. For linked worktrees (`commondir`), a private
    `safe_common` directory holds only safe shared entries plus our synthetic
    config so per-worktree refs and shared `refs/heads/*` both resolve cleanly.
    """
    real_git_dir = _resolve_git_dir(repo, workspace)
    common_dir = _resolve_common_dir(real_git_dir, workspace)
    safe_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    head_src = real_git_dir / 'HEAD'
    if head_src.is_symlink() or not head_src.is_file():
        raise ValueError('Repository HEAD is missing or invalid')
    fd = os.open(head_src, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        head_bytes = stream.read(4097)
    if len(head_bytes) > 4096:
        raise ValueError('Repository HEAD exceeds size limit')
    (safe_dir / 'HEAD').write_bytes(head_bytes)
    for name in SAFE_GIT_ENTRIES:
        src = real_git_dir / name
        if src.exists() and not src.is_symlink():
            (safe_dir / name).symlink_to(src)
    exclude = real_git_dir / 'info' / 'exclude'
    if exclude.is_file() and not exclude.is_symlink():
        (safe_dir / 'info').mkdir(mode=0o700, exist_ok=True)
        (safe_dir / 'info' / 'exclude').symlink_to(exclude)
    config_file = real_git_dir / 'config'
    if not config_file.is_file() and common_dir is not None:
        config_file = common_dir / 'config'
    obj_fmt = (_read_git_config_value(config_file, 'extensions.objectformat') or 'sha1').lower()
    if obj_fmt not in ('sha1', 'sha256'):
        raise ValueError('Unsupported Git object format')
    if obj_fmt == 'sha256':
        cfg_text = (
            '[core]\n'
            '\trepositoryformatversion = 1\n'
            '\tfilemode = true\n'
            '\tbare = false\n'
            '\thooksPath = /dev/null\n'
            '\tfsmonitor = false\n'
            '\tattributesFile = /dev/null\n'
            '[diff]\n'
            '\texternal =\n'
            '[extensions]\n'
            '\tobjectformat = sha256\n'
        )
    else:
        cfg_text = (
            '[core]\n'
            '\trepositoryformatversion = 0\n'
            '\tfilemode = true\n'
            '\tbare = false\n'
            '\thooksPath = /dev/null\n'
            '\tfsmonitor = false\n'
            '\tattributesFile = /dev/null\n'
            '[diff]\n'
            '\texternal =\n'
        )
    (safe_dir / 'config').write_text(cfg_text)
    if common_dir is not None:
        safe_common = safe_dir.parent / (safe_dir.name + '-common')
        safe_common.mkdir(mode=0o700, parents=True, exist_ok=True)
        for name in COMMON_GIT_ENTRIES:
            csrc = common_dir / name
            if not (csrc.exists() and not csrc.is_symlink()):
                csrc = real_git_dir / name
            if csrc.exists() and not csrc.is_symlink():
                (safe_common / name).symlink_to(csrc)
        common_exclude = common_dir / 'info' / 'exclude'
        if common_exclude.is_file() and not common_exclude.is_symlink():
            (safe_common / 'info').mkdir(mode=0o700, exist_ok=True)
            (safe_common / 'info' / 'exclude').symlink_to(common_exclude)
        (safe_common / 'config').write_text(cfg_text)
        (safe_dir / 'commondir').write_text(str(safe_common) + '\n')
    env = {k: v for k, v in os.environ.items()
           if not k.startswith('GIT_CONFIG_') and k not in ('GIT_EXTERNAL_DIFF', 'GIT_COMMON_DIR')}
    env['GIT_DIR'] = str(safe_dir)
    env['GIT_WORK_TREE'] = str(repo)
    env['GIT_CONFIG_NOSYSTEM'] = '1'
    env['GIT_CONFIG_GLOBAL'] = '/dev/null'
    env['GIT_ATTR_NOSYSTEM'] = '1'
    return env


def shallow_commits(repo, *, env=None):
    """Keep the boundaries Git bundles omit from shallow repositories."""
    path = Path(os.fsdecode(git(repo, 'rev-parse', '--git-path', 'shallow', env=env)).strip())
    if not path.is_absolute():
        path = repo / path
    if not path.exists():
        return []
    with path.open('rb') as stream:
        content = stream.read(MAX_FILES * 65 + 1)
    commits = content.decode().splitlines()
    if len(content) > MAX_FILES * 65 or any(not re.fullmatch('[0-9a-f]{40,64}', c) for c in commits):
        raise ValueError('Invalid shallow repository boundaries')
    return commits


def history_check(repo):
    """Run fsck with a deadline and at most 1 MiB of private diagnostics."""
    process = subprocess.Popen(['git', '-c', 'core.hooksPath=/dev/null', '-C', str(repo),
                                'fsck', '--full', '--no-reflogs', '--no-dangling'],
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               env=dict(os.environ, LC_ALL='C'))
    deadline = time.monotonic() + 60
    output = bytearray()
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not selector.select(remaining):
                    raise ValueError('Checkpoint history validation timed out')
                chunk = os.read(process.stdout.fileno(), 65536)
                if not chunk:
                    break
                output.extend(chunk)
                if len(output) > 1024 * 1024:
                    raise ValueError('Checkpoint history diagnostics exceed the output limit')
        return process.wait(timeout=max(0, deadline - time.monotonic())), bytes(output)
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
        process.stdout.close()


def restore_history(bundle, record, repo):
    """Import and check a bundle without losing its shallow boundaries.

    Older checkpoints did not record those boundaries. For those alone, infer
    them from missing commit parents, then require every tree and blob to pass
    Git's integrity check. No network or forge credentials are needed.
    """
    head = record['head']
    if not re.fullmatch('[0-9a-f]{40,64}', head):
        raise ValueError('Invalid checkpoint revision')
    object_format = 'sha256' if len(head) == 64 else 'sha1'
    run('git', '-c', 'core.hooksPath=/dev/null', 'init', '--object-format=' + object_format, str(repo))
    refs = git(repo, 'bundle', 'unbundle', str(bundle)).decode().splitlines()
    if len(refs) > MAX_FILES:
        raise ValueError('Checkpoint has too many Git references')
    updates = []
    for line in refs:
        value, ref = line.split(' ', 1)
        if not re.fullmatch('[0-9a-f]{' + str(len(head)) + '}', value):
            raise ValueError('Invalid checkpoint reference')
        if ref == 'HEAD':
            continue
        # Replacement objects must never change the history being validated.
        if ref.startswith('refs/replace/'):
            raise ValueError('Unsupported checkpoint reference')
        git(repo, 'check-ref-format', ref)
        updates.append(f'update {ref} {value}\n')
    if updates:
        # update-ref is atomic; refs are validated before any are installed.
        git(repo, 'update-ref', '--stdin', input=''.join(updates).encode())
    # Include a detached HEAD as well as every saved ref in fsck's roots.
    git(repo, 'update-ref', '--no-deref', 'HEAD', head)
    shallow = record.get('shallow')
    if 'shallow' in record:
        if not isinstance(shallow, list) or len(shallow) > MAX_FILES or any(
                not isinstance(c, str) or not re.fullmatch('[0-9a-f]{' + str(len(head)) + '}', c)
                for c in shallow):
            raise ValueError('Invalid checkpoint shallow boundaries')
        if shallow:
            (repo / '.git' / 'shallow').write_text(''.join(c + '\n' for c in shallow))
    else:
        # Version 1 archives from older images can contain a shallow bundle
        # presented as complete history. Recover only missing parent links;
        # a missing tree/blob or any other corruption still fails fsck below.
        code, diagnostics = history_check(repo)
        if code:
            boundaries = re.findall(rb'broken link from\s+commit ([0-9a-f]{40,64})\n\s+to\s+commit [0-9a-f]{40,64}', diagnostics)
            if not boundaries or len(boundaries) > MAX_FILES:
                raise ValueError('Checkpoint history is incomplete')
            (repo / '.git' / 'shallow').write_bytes(b'\n'.join(sorted(set(boundaries))) + b'\n')
    if history_check(repo)[0]:
        raise ValueError('Checkpoint history integrity check failed')
    git(repo, 'remote', 'add', 'origin', str(bundle))


def safe_path(value):
    path = PurePosixPath(value)
    if path.is_absolute() or '..' in path.parts or not path.parts:
        raise ValueError('Checkpoint contains an unsafe path')
    return path


def excluded(path):
    return any(part in EXCLUDED or part in PRIVATE_NAMES or part.startswith('.env')
               or part.endswith(('.pem', '.key', '.p12', '.pfx', '.tfstate', '.tfstate.backup'))
               for part in path.parts)


def repositories(workspace):
    found = []
    for root, directories, files in os.walk(workspace, followlinks=False):
        if '.git' in directories or '.git' in files:
            found.append(Path(root))
        directories[:] = [d for d in directories if d not in EXCLUDED
                          and not Path(root, d).is_symlink()]
    return sorted(found)


def public_origin(repo, workspace=None):
    real_git_dir = _resolve_git_dir(repo, workspace)
    config_file = real_git_dir / 'config'
    if not config_file.is_file():
        common_dir = _resolve_common_dir(real_git_dir, workspace)
        if common_dir is not None:
            config_file = common_dir / 'config'
    value = _read_git_config_value(config_file, 'remote.origin.url')
    if not value:
        raise ValueError('Checkpoint requires an HTTPS or SSH repository origin')
    if value.startswith('git@github.com:'):
        value = 'https://github.com/' + value.split(':', 1)[1]
    parsed = urlsplit(value)
    if parsed.scheme not in {'https', 'ssh'} or not parsed.hostname:
        raise ValueError('Checkpoint requires an HTTPS or SSH repository origin')
    host = f'[{parsed.hostname}]' if ':' in parsed.hostname else parsed.hostname
    if parsed.port is not None:
        host += f':{parsed.port}'
    if parsed.scheme == 'ssh' and parsed.username:
        host = f'{parsed.username}@{host}'
    return urlunsplit((parsed.scheme, host, parsed.path, '', ''))


def scan(directory, *, history=False, revisions=(), env_override=None):
    """Refuse a credential the agent added: commits not on a remote, or files.

    History and files already on a remote are on the forge, where the agent's
    token can read them, so the scan leaves them out. `revisions` select an
    origin-based save's bundled commits in a few arguments, so the scan covers
    exactly what it uploads."""
    # Immutable image configuration prevents workspace allowlists from bypassing
    # the scan. Scanner output can contain secrets even on errors, so suppress it.
    previous = STEP[0]
    step('scanning for secrets')
    base_env = env_override if env_override is not None else os.environ
    env = {k: v for k, v in base_env.items() if not k.startswith('GITLEAKS_')}
    command = ['gitleaks', 'git' if history else 'dir', str(directory),
               '--config', '/opt/agent-tools/checkpoint-gitleaks.toml',
               '--gitleaks-ignore-path', '/dev/null', '--ignore-gitleaks-allow',
               '--no-banner', '--redact', '--timeout', '60']
    if history:
        command += ['--log-opts=' + (' '.join(revisions) if revisions
                                     else '--all HEAD --not --remotes')]
    run(*command, timeout=65, env=env)
    step(previous)


def review_added_lines(repo, path, content, *, env=None):
    """Return the lines `content` adds over `HEAD:<path>` for the secret scan."""
    result = subprocess.run(
        ['git', *SAFE_GIT_ARGS, '-C', str(repo), 'cat-file', 'blob', f'HEAD:{path.as_posix()}'],
        env=env, capture_output=True, timeout=60,
    )
    base_bytes = result.stdout if result.returncode == 0 else b''
    if base_bytes == content:
        return b''
    base_lines = base_bytes.splitlines()
    new_lines = content.splitlines()
    added = []
    for tag, _i1, _i2, j1, j2 in difflib.SequenceMatcher(a=base_lines, b=new_lines, autojunk=False).get_opcodes():
        if tag in ('insert', 'replace'):
            added.extend(new_lines[j1:j2])
    return (b'\n'.join(added) + b'\n') if added else b''


def workspace_fingerprint(workspace):
    """Compute a bounded, deterministic digest of recoverable workspace state.

    Covers repository origins, refs, HEAD, shallow boundaries, non-excluded
    working-tree edits/untracked files, and harness state. Excluded build
    artifacts and credential paths never enter the digest. Unsafe workspaces
    fail closed before any upload."""
    workspace = workspace.resolve(strict=True)
    repos = repositories(workspace)
    if any(repo == workspace for repo in repos):
        raise ValueError('Use a workspace directory containing repositories')
    hasher = hashlib.sha256()
    has_local_work = False
    total = 0
    count = 0

    def feed(kind, value):
        data = value.encode('utf-8') if isinstance(value, str) else value
        hasher.update(kind.encode('ascii'))
        hasher.update(b':')
        hasher.update(str(len(data)).encode('ascii'))
        hasher.update(b':')
        hasher.update(data)
        hasher.update(b'\n')

    with tempfile.TemporaryDirectory(prefix='agent-checkpoint-fp-') as git_temp:
        git_stage = Path(git_temp)
        for index, repo in enumerate(repos):
            relative = repo.relative_to(workspace).as_posix()
            origin = public_origin(repo, workspace=workspace)
            safe_env = _safe_git_env(repo, workspace, git_stage / str(index))
            head = git(repo, 'rev-parse', 'HEAD', env=safe_env).decode().strip()
            branch = git(repo, 'branch', '--show-current', env=safe_env).decode().strip()
            shallow = shallow_commits(repo, env=safe_env)
            refs = sorted(
                git(repo, 'for-each-ref', '--format=%(objectname) %(objecttype) %(refname)',
                    'refs/heads/', 'refs/tags/', 'refs/stash', env=safe_env).decode().splitlines()
            )
            remote_oids = set(
                git(repo, 'for-each-ref', '--format=%(objectname)',
                    'refs/remotes/', env=safe_env).decode().splitlines()
            )
            if head not in remote_oids:
                has_local_work = True
            for line in refs:
                oid, _kind, ref = line.split(' ', 2)
                if ref == 'refs/stash' or (ref.startswith('refs/heads/') and oid not in remote_oids):
                    has_local_work = True
            feed('repo', relative)
            feed('origin', origin)
            feed('head', head)
            feed('branch', branch)
            for item in shallow:
                feed('shallow', item)
            for item in refs:
                feed('ref', item)
            names = (
                git(repo, 'ls-files', '-z', '--others', '--exclude-standard', env=safe_env) + b'\0'
                + git(repo, 'diff', '--name-only', '--no-renames', '-z', 'HEAD', env=safe_env)
            )
            for raw in sorted(set(names.split(b'\0')) - {b''}):
                path = safe_path(os.fsdecode(raw))
                if excluded(path):
                    continue
                has_local_work = True
                source = repo / path
                if any((repo / PurePosixPath(*path.parts[:depth])).is_symlink()
                       for depth in range(1, len(path.parts))):
                    feed('deleted', path.as_posix())
                    continue
                if not source.exists() and not source.is_symlink():
                    feed('deleted', path.as_posix())
                    continue
                if source.is_dir() and not source.is_symlink():
                    continue
                info = source.lstat()
                if stat.S_ISLNK(info.st_mode):
                    link = os.readlink(source)
                    resolved = (source.parent / link).resolve()
                    if not resolved.is_relative_to(repo) or Path(link).is_absolute():
                        raise ValueError('Checkpoint refused an external repository symlink')
                    feed('symlink', path.as_posix())
                    feed('target', link)
                elif stat.S_ISREG(info.st_mode):
                    fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
                    with os.fdopen(fd, 'rb') as stream:
                        content = stream.read(MAX_BYTES + 1)
                    total += len(content)
                    if total > MAX_BYTES:
                        raise ValueError('Checkpoint exceeds the 256 MiB source budget')
                    feed('file', path.as_posix())
                    feed('mode', '755' if info.st_mode & 0o111 else '644')
                    feed('sha256', hashlib.sha256(content).hexdigest())
                else:
                    raise ValueError('Checkpoint refused a special file')
                count += 1
                if count > MAX_FILES:
                    raise ValueError('Checkpoint exceeds the file-count budget')
        state = harness_state(workspace)
        if state:
            has_local_work = True
        for path in state:
            content = read_state(workspace / path)
            feed('harness', path.as_posix())
            feed('sha256', hashlib.sha256(content).hexdigest())
    return hasher.hexdigest(), has_local_work


def review_changes(repo, review, *, env=None):
    """Write what the working tree adds to HEAD into review, for the secret scan.

    Untracked files are copied whole. A tracked file contributes only its added
    lines, so a credential already upstream in an edited file is not a finding."""
    def write(path, content):
        target = review / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)

    for raw in git(repo, 'ls-files', '-z', '--others', '--exclude-standard', env=env).split(b'\0'):
        path = safe_path(os.fsdecode(raw)) if raw else None
        if path and not excluded(path) and (repo / path).is_file() and not (repo / path).is_symlink():
            write(path, (repo / path).read_bytes())
    for raw in git(repo, 'diff', '--name-only', '--no-renames', '-z', 'HEAD', env=env).split(b'\0'):
        path = safe_path(os.fsdecode(raw)) if raw else None
        if not path or excluded(path):
            continue
        patch = git(repo, 'diff', '--no-ext-diff', '--no-textconv', '--no-color', '--no-renames', '-U0',
                    'HEAD', '--', str(path), env=env)
        hunks = patch.split(b'\n@@', 1)[1] if b'\n@@' in patch else b''
        added = [line[1:] for line in hunks.split(b'\n') if line.startswith(b'+')]
        if added:
            write(path, b'\n'.join(added) + b'\n')


def origin_listings(origins):
    """`git ls-remote --heads --tags` of each origin, or None where unusable.

    Asks the normalized URL restore clones, with the global Git configuration
    restore uses, so a save never relies on a credential restore lacks. Only
    HTTPS origins qualify: the Sandbox's GitHub credential serves HTTPS. All
    origins are asked at once under one ORIGIN_SECONDS deadline; an origin
    that cannot answer in time is saved as a bundle instead."""
    deadline = time.monotonic() + ORIGIN_SECONDS
    env = dict(os.environ, GIT_TERMINAL_PROMPT='0')

    def ask(origin):
        remaining = deadline - time.monotonic()
        if urlsplit(origin).scheme != 'https' or remaining <= 0:
            return None
        # Its own process group: git's HTTPS helper would otherwise outlive a
        # timed-out git and hold the output pipe open.
        process = subprocess.Popen(['git', '-c', 'core.hooksPath=/dev/null', 'ls-remote', '--heads',
                                    '--tags', origin], cwd='/', env=env, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   start_new_session=True)
        try:
            listing, _ = process.communicate(timeout=remaining)
        except subprocess.TimeoutExpired:
            listing = None
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.communicate()
        return listing if listing is not None and process.returncode == 0 else None

    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        return list(pool.map(ask, origins))


def origin_base(repo, listing, *, env=None):
    """What a clone of origin would give this repository.

    Returns `^<commit>` rev-list lines for origin's branch tips that this clone
    has, and origin's (ref, object) pairs. A clone restores everything
    reachable from those tips, so the checkpoint needs only what lies beyond
    them. Asks origin, not remote-tracking refs: those can be stale, and after
    a bundle restore they name commits origin never had. No tips means restore
    cannot build on origin."""
    if listing is None:
        return b'', set()
    refs = set()
    for line in listing.decode().splitlines():
        if '\t' in line:
            name, ref = line.split('\t', 1)
            refs.add((ref, name))
    heads = sorted({value for ref, value in refs if ref.startswith('refs/heads/')})
    found = git(repo, 'cat-file', '--batch-check=%(objectname) %(objecttype)',
                input=''.join(head + '\n' for head in heads).encode(), env=env)
    tips = b''.join(b'^' + line.split(b' ', 1)[0] + b'\n'
                    for line in found.splitlines() if line.endswith(b' commit'))
    return tips, refs


def local_refs(repo, origin_refs, *, env=None):
    """Branches, and tags origin lacks, for the bundle and for restore to
    recreate exactly.

    Annotated tag objects travel by content: a bundle omits a ref whose target
    origin already has, and a tag object is not on origin."""
    refs, tags = [], {}
    listing = git(repo, 'for-each-ref', '--format=%(objectname) %(objecttype) %(refname)',
                  'refs/heads/', 'refs/tags/', env=env)
    for line in listing.decode().splitlines():
        value, kind, ref = line.split(' ', 2)
        if ref.startswith('refs/tags/') and (ref, value) in origin_refs:
            continue
        refs.append([ref, value])
        if kind == 'tag':
            tags[value] = base64.b64encode(git(repo, 'cat-file', 'tag', value, env=env)).decode()
    return refs, tags


def has_commit(repo, *, env=None):
    return subprocess.run(['git', *SAFE_GIT_ARGS, '-C', str(repo),
                           'rev-parse', '--verify', '--quiet', 'HEAD'],
                          env=env, capture_output=True, timeout=60).returncode == 0


def quarantine_origin(repo, workspace=None):
    """The repository's origin for a quarantine, or '' where it has none usable.

    A verified save refuses such a repository; a quarantine keeps its history
    in a self-contained bundle instead."""
    try:
        return public_origin(repo, workspace=workspace)
    except ValueError:
        return ''


def harness_state(workspace):
    """The harness state files to carry, as workspace-relative paths.

    Only regular files named like a store in a listed directory, with no
    symlink on the way. Lock and temporary files are left behind."""
    found = []
    for name in HARNESS_STATE:
        directory = workspace / name
        parts = Path(name).parts
        if any((workspace / Path(*parts[:depth])).is_symlink() for depth in range(1, len(parts) + 1)):
            raise ValueError('Checkpoint refused a symlinked harness state directory')
        if not directory.is_dir():
            continue
        for entry in sorted(directory.iterdir()):
            if not HARNESS_STATE_NAME.fullmatch(entry.name):
                continue
            info = entry.lstat()
            if not stat.S_ISREG(info.st_mode):
                raise ValueError('Checkpoint refused a special harness state file')
            if info.st_size > MAX_STATE_BYTES:
                raise ValueError('Checkpoint harness state exceeds its budget')
            found.append(Path(name) / entry.name)
    if len(found) > MAX_STATE_FILES:
        raise ValueError('Checkpoint harness state exceeds its file budget')
    return found


def read_state(path):
    """Read one harness state file, refusing anything but a bounded regular file."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, 'rb') as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError('Checkpoint refused a special harness state file')
        content = stream.read(MAX_STATE_BYTES + 1)
    if len(content) > MAX_STATE_BYTES:
        raise ValueError('Checkpoint harness state exceeds its budget')
    return content


def harness_state_path(value):
    """Validate a manifest's harness state path."""
    path = safe_path(value)
    if str(path.parent) not in HARNESS_STATE or not HARNESS_STATE_NAME.fullmatch(path.name):
        raise ValueError('Checkpoint contains an unexpected harness state path')
    return path


def harness_state_contents(source, manifest):
    """Each harness state file the manifest lists, with its bytes in `source`."""
    return [(path, read_state(source / path))
            for path in map(harness_state_path, manifest.get('harness_state', []))]


def harness_state_targets(source, manifest, workspace):
    """Each harness state file's bytes, checked against its live target before
    any change: a symlink on the way or a different file already there refuses."""
    placed = harness_state_contents(source, manifest)
    for path, content in placed:
        parts = path.parts
        if any((workspace / Path(*parts[:depth])).is_symlink() for depth in range(1, len(parts) + 1)):
            raise ValueError('Restore refused a symlinked harness state path')
        target = workspace / path
        if target.exists() and read_state(target) != content:
            raise ValueError('Restore would overwrite existing harness state')
    return placed


def place_harness_state(source, manifest, workspace):
    """Put the checkpoint's harness state from `source` into `workspace`.

    Each file goes to its own path; an identical file already there is kept,
    so a retried restore completes, and a different one is never replaced."""
    for path, content in harness_state_targets(source, manifest, workspace):
        target = workspace / path
        if target.exists():
            continue
        parts = path.parts
        for depth in range(1, len(parts)):
            directory = workspace / Path(*parts[:depth])
            if not directory.exists():
                directory.mkdir(mode=0o700)
        with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(stream.name, 0o600)
        os.link(stream.name, target)
        os.unlink(stream.name)


def pack(workspace, output, *, scanned=True):
    """Pack the workspace's repositories into a checkpoint archive.

    With `scanned=False` (a quarantine, after a verified save failed) nothing
    is scanned for secrets and no bundle is integrity-checked: the archive
    holds the agent's work as found. Excluded paths stay excluded, so private
    runtime files and credential files are never packed. A repository with no
    usable origin is bundled whole. One whose HEAD has no commit (a new
    `git init`, an orphan checkout) keeps its branches and every file as
    base `unborn`, so a quarantine never drops a repository."""
    workspace = workspace.resolve(strict=True)
    manifest = {'version': 1, 'repositories': []}
    total = 0
    count = 0
    with tempfile.TemporaryDirectory(prefix='agent-checkpoint-') as temp, \
            tempfile.TemporaryDirectory(prefix='agent-checkpoint-review-') as review_temp, \
            tempfile.TemporaryDirectory(prefix='agent-checkpoint-git-') as git_temp:
        stage = Path(temp)
        # What the agent added to each repository, for the secret scan.
        review = Path(review_temp)
        git_stage = Path(git_temp)
        repos = repositories(workspace)
        if any(repo == workspace for repo in repos):
            raise ValueError('Use a workspace directory containing repositories')
        origins = [public_origin(repo, workspace=workspace) if scanned else quarantine_origin(repo, workspace=workspace) for repo in repos]
        listings = origin_listings(origins)
        for index, (repo, origin, listing) in enumerate(zip(repos, origins, listings)):
            relative = repo.relative_to(workspace).as_posix()
            # Never let UID 10001 parse workspace `.git/config`, hooks, or
            # attributes (which tools UID 10002 can write).
            safe_env = _safe_git_env(repo, workspace, git_stage / str(index))
            tips, origin_refs = origin_base(repo, listing, env=safe_env)
            # A verified save refuses an unborn HEAD at rev-parse below.
            unborn = not scanned and not has_commit(repo, env=safe_env)
            base = 'unborn' if unborn else 'origin' if tips else 'bundle'
            record = {'path': relative, 'origin': origin, 'base': base,
                      'head': None if unborn else git(repo, 'rev-parse', 'HEAD', env=safe_env).decode().strip(),
                      'branch': git(repo, 'branch', '--show-current', env=safe_env).decode().strip(),
                      'shallow': shallow_commits(repo, env=safe_env),
                      'excluded': [], 'files': [], 'deleted': []}
            if unborn:
                record['object_format'] = git(repo, 'rev-parse', '--show-object-format', env=safe_env).decode().strip()
            if base == 'origin':
                # Older images refuse version 2, so it marks only what needs it.
                manifest['version'] = 2
                record['refs'], record['tags'] = local_refs(repo, origin_refs, env=safe_env)
                total += sum(len(content) for content in record['tags'].values())
            destination = stage / 'repositories' / str(index)
            (destination / 'files').mkdir(parents=True)
            beyond = []
            if base == 'origin':
                # Only what the agent owns, beyond origin's branches: never
                # origin's remote-tracking refs or tags, whose boundaries would
                # sit on branches origin may delete before the restore. A ref at
                # or behind an origin tip adds no commit.
                owned = ['HEAD'] + [ref for ref, _ in record['refs']]
                if git(repo, 'for-each-ref', '--format=%(refname)', 'refs/stash', env=safe_env).strip():
                    owned.append('refs/stash')
                beyond = [name for name in owned if git(
                    repo, 'rev-list', '--max-count=1', '--stdin', input=(name + '\n').encode() + tips, env=safe_env).strip()]
                revisions = ''.join(name + '\n' for name in beyond).encode() + tips
                if beyond and scanned:
                    # The same commits as the bundle, bounded by their boundary
                    # rather than by every origin tip, which can exceed one
                    # argument's size limit.
                    boundary = [line[1:] for line in git(repo, 'rev-list', '--boundary', '--stdin',
                                                         input=revisions, env=safe_env).decode().splitlines()
                                if line.startswith('-')]
                    scan(repo, history=True, revisions=beyond + ['^' + value for value in boundary], env_override=safe_env)
            elif scanned:
                scan(repo, history=True, env_override=safe_env)
            untracked_review = set()
            dirty_review = set()
            if scanned:
                for raw in git(repo, 'ls-files', '-z', '--others', '--exclude-standard', env=safe_env).split(b'\0'):
                    if raw:
                        path = safe_path(os.fsdecode(raw))
                        if not excluded(path):
                            untracked_review.add(path.as_posix())
                for raw in git(repo, 'diff', '--name-only', '--no-renames', '-z', 'HEAD', env=safe_env).split(b'\0'):
                    if raw:
                        path = safe_path(os.fsdecode(raw))
                        if not excluded(path):
                            dirty_review.add(path.as_posix())
            bundle = destination / 'history.bundle'
            if base == 'bundle':
                # The whole history, and every file: restore needs nothing else.
                git(repo, 'bundle', 'create', str(bundle), '--all', 'HEAD', env=safe_env)
                names = git(repo, 'ls-files', '-z', '--cached', '--others', '--exclude-standard', env=safe_env)
            elif base == 'unborn':
                # Branches other than the unborn HEAD, if any, and every file.
                if git(repo, 'for-each-ref', '--count=1', '--format=%(refname)', env=safe_env).strip():
                    git(repo, 'bundle', 'create', str(bundle), '--all', env=safe_env)
                names = git(repo, 'ls-files', '-z', '--cached', '--others', '--exclude-standard', env=safe_env)
            else:
                # Only commits origin lacks, and only files that differ from HEAD.
                # git refuses an empty bundle, so a fully pushed repository has none.
                if beyond:
                    git(repo, 'bundle', 'create', str(bundle), '--stdin', input=revisions, env=safe_env)
                names = (git(repo, 'ls-files', '-z', '--others', '--exclude-standard', env=safe_env) + b'\0'
                         + git(repo, 'diff', '--name-only', '--no-renames', '-z', 'HEAD', env=safe_env))
            if bundle.exists():
                total += bundle.stat().st_size
            if total > MAX_BYTES:
                raise ValueError('Checkpoint history exceeds the 256 MiB source budget')
            if base == 'bundle' and scanned:
                # Preserve independent validation of self-contained bundles.
                # Origin deltas depend on prerequisites supplied by the forge.
                # A quarantine skips it to stay inside its deadline. Restore
                # validates the bundle again; for a quarantine, a bundle it
                # refuses falls back to this repository's files (every file,
                # for base `bundle`), so one bad history never voids the archive.
                with tempfile.TemporaryDirectory(prefix='agent-checkpoint-history-') as history_temp:
                    restore_history(bundle, record, Path(history_temp) / 'repo')
            for raw in sorted(set(names.split(b'\0')) - {b''}):
                path = safe_path(os.fsdecode(raw))
                if excluded(path):
                    record['excluded'].append(str(path))
                    continue
                source = repo / path
                if any((repo / PurePosixPath(*path.parts[:depth])).is_symlink()
                       for depth in range(1, len(path.parts))):
                    # A directory replaced by a symlink: the symlink is its own
                    # entry, and nothing is read through it.
                    if base == 'origin':
                        record['deleted'].append(str(path))
                    continue
                if not source.exists() and not source.is_symlink():
                    if base == 'origin':
                        record['deleted'].append(str(path))
                    continue  # A bundle snapshot represents a deletion by absence.
                if source.is_dir() and not source.is_symlink():
                    continue  # Submodule repositories are discovered separately.
                info = source.lstat()
                target = destination / 'files' / path
                target.parent.mkdir(parents=True, exist_ok=True)
                if stat.S_ISLNK(info.st_mode):
                    link = os.readlink(source)
                    resolved = (source.parent / link).resolve()
                    if not resolved.is_relative_to(repo) or Path(link).is_absolute():
                        raise ValueError('Checkpoint refused an external repository symlink')
                    target.symlink_to(link)
                elif stat.S_ISREG(info.st_mode):
                    fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW)
                    with os.fdopen(fd, 'rb') as stream:
                        content = stream.read(MAX_BYTES + 1)
                    total += len(content)
                    if total > MAX_BYTES:
                        raise ValueError('Checkpoint exceeds the 256 MiB source budget')
                    target.write_bytes(content)
                    target.chmod(0o755 if info.st_mode & 0o111 else 0o644)
                    if scanned:
                        rel_posix = path.as_posix()
                        if rel_posix in untracked_review:
                            review_target = review / str(index) / path
                            review_target.parent.mkdir(parents=True, exist_ok=True)
                            review_target.write_bytes(content)
                        elif rel_posix in dirty_review:
                            added = review_added_lines(repo, path, content, env=safe_env)
                            if added:
                                review_target = review / str(index) / path
                                review_target.parent.mkdir(parents=True, exist_ok=True)
                                review_target.write_bytes(added)
                else:
                    raise ValueError('Checkpoint refused a special file')
                count += 1
                if count > MAX_FILES:
                    raise ValueError('Checkpoint exceeds the file-count budget')
                record['files'].append(str(path))
            manifest['repositories'].append(record)
        if total > MAX_BYTES:
            raise ValueError('Checkpoint history exceeds the 256 MiB source budget')
        state = harness_state(workspace)
        for path in state:
            # One read: the archive and the scan get the same bytes.
            content = read_state(workspace / path)
            for root in (stage / 'harness', review / 'harness') if scanned else (stage / 'harness',):
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_bytes(content)
        if state:
            # Older images ignore the key; their harness then fails closed.
            manifest['harness_state'] = [str(path) for path in state]
        (stage / 'manifest.json').write_text(json.dumps(manifest))
        if scanned:
            shutil.copyfile(stage / 'manifest.json', review / 'manifest.json')
            scan(review)
        with tarfile.open(output, 'w:gz', dereference=False) as archive:
            archive.add(stage, arcname='snapshot')
    os.chmod(output, 0o600)
    return manifest


def digest(path):
    with open(path, 'rb') as stream:
        return hashlib.file_digest(stream, 'sha256').digest()


def restore(archive_path, destination, *, scanned=True):
    """Restore an archive into a new destination.

    `scanned=False` restores a quarantine, which pack() saved without the
    secret scan; it skips the restore-time scan, which would refuse it again."""
    if destination.exists():
        raise ValueError('Restore requires a new destination; existing work is never overwritten')
    with tempfile.TemporaryDirectory(prefix='agent-restore-') as temp:
        with tarfile.open(archive_path, 'r:gz') as archive:
            members = archive.getmembers()
            if len(members) > MAX_FILES * 3 or sum(m.size for m in members) > MAX_BYTES * 2:
                raise ValueError('Checkpoint exceeds restore budget')
            for member in members:
                safe_path(member.name)
                if member.islnk() or not (member.isfile() or member.isdir() or member.issym()):
                    raise ValueError('Checkpoint contains an unsupported archive entry')
            archive.extractall(temp, filter='data')
        stage = Path(temp) / 'snapshot'
        manifest = json.loads((stage / 'manifest.json').read_text())
        if manifest.get('version') not in (1, 2):
            raise ValueError('Unsupported checkpoint version')
        destination.mkdir(mode=0o700, parents=True)
        try:
            restore_repositories(stage, manifest, destination, scanned=scanned)
            place_harness_state(stage / 'harness', manifest, destination)
        except BaseException:
            # The destination is new, so a refused restore leaves nothing behind.
            shutil.rmtree(destination, ignore_errors=True)
            raise
        return manifest


def restore_repositories(stage, manifest, destination, *, scanned=True):
    with tempfile.TemporaryDirectory(prefix='agent-restore-review-') as review_temp:
        # The same scope as pack(): what each repository adds to its HEAD.
        review = Path(review_temp)
        (review / 'manifest.json').write_text(json.dumps(manifest))
        for index, record in enumerate(manifest['repositories']):
            relative = safe_path(record['path'])
            if excluded(relative):
                raise ValueError('Checkpoint repository path is reserved')
            source = stage / 'repositories' / str(index)
            repo = destination / relative
            # Version 1 checkpoints are all bundle snapshots.
            base = record.get('base', 'bundle')
            if base == 'unborn' and not scanned:
                restore_unborn(source, record, repo)
                continue
            # A scanned restore never accepts `unborn`: it has no head.
            if not isinstance(record['head'], str) or not re.fullmatch('[0-9a-f]{40,64}', record['head']):
                raise ValueError('Invalid checkpoint revision')
            if base == 'bundle':
                try:
                    restore_history(source / 'history.bundle', record, repo)
                except (ValueError, subprocess.SubprocessError):
                    if scanned:
                        raise
                    # The quarantine packed this bundle unvalidated, and the
                    # archive may be the only copy of the work: keep the files.
                    restore_without_history(source, record, repo)
                    continue
            elif base == 'origin':
                validate_origin_record(record)
                clone_origin(record['origin'], repo)
                if (source / 'history.bundle').exists():
                    fetch_bundle(repo, source / 'history.bundle')
                # HEAD or a saved ref can sit on a branch origin deleted after
                # the save, such as a pushed branch removed by a squash merge.
                fetch_missing(repo, [record['head']] + [value for _, value in record['refs']
                                                        if value not in record['tags']]
                              + [tag_target(content) for content in record['tags'].values()])
                restore_refs(repo, record)
            else:
                raise ValueError('Unsupported checkpoint repository base')
            # Checking out a large tree can take minutes.
            git(repo, 'checkout', '--detach', record['head'], timeout=600)
            if record['branch']:
                git(repo, 'check-ref-format', '--branch', record['branch'])
                git(repo, 'checkout', '-B', record['branch'], timeout=600)
            if record['origin']:
                git(repo, 'remote', 'set-url', 'origin', record['origin'])
            elif scanned:
                raise ValueError('Checkpoint repository has no origin')
            else:
                # A quarantined repository without a usable origin: drop the
                # temporary bundle URL, but keep its remote-tracking refs.
                git(repo, 'config', '--unset', 'remote.origin.url')
            if base == 'bundle':
                # Absence from the snapshot means deletion, except for excluded
                # paths: they were never saved, so they keep their committed content.
                deleted = [os.fsdecode(raw) for raw in git(repo, 'ls-files', '-z').split(b'\0') if raw]
            else:
                deleted = record.get('deleted', [])
            for value in deleted:
                path = safe_path(value)
                if not excluded(path):
                    remove(repo, path)
            for value in record['files']:
                path = safe_path(value)
                if excluded(path):
                    raise ValueError('Checkpoint file path is reserved')
                place(repo, source / 'files', path)
            if scanned:
                review_changes(repo, review / str(index))
        if scanned:
            # The harness state the restore will place, as packed.
            for path, content in harness_state_contents(stage / 'harness', manifest):
                (review / 'harness' / path).parent.mkdir(parents=True, exist_ok=True)
                (review / 'harness' / path).write_bytes(content)
            scan(review)


def restore_without_history(source, record, repo):
    """Restore a quarantined `bundle` repository whose history restore refused.

    A `bundle` record lists every file, so the working tree returns in full on
    the saved branch, with no commits. The refused bundle is kept unchanged at
    `.git/quarantined-history.bundle` for manual inspection."""
    shutil.rmtree(repo, ignore_errors=True)
    record['object_format'] = 'sha256' if len(record['head']) == 64 else 'sha1'
    restore_unborn(source, record, repo, history=False)
    shutil.copyfile(source / 'history.bundle', repo / '.git' / 'quarantined-history.bundle')
    record['history'] = 'refused'


def restore_unborn(source, record, repo, *, history=True):
    """Restore a quarantined repository whose HEAD had no commit.

    Its saved branches and latest stash come from the bundle, if it has one
    and `history` is set; HEAD names the unborn branch again, and the saved
    files return to the working tree."""
    if record.get('object_format') not in ('sha1', 'sha256') or not isinstance(record.get('files'), list):
        raise ValueError('Invalid checkpoint repository record')
    run('git', '-c', 'core.hooksPath=/dev/null', 'init',
        '--object-format=' + record['object_format'], str(repo))
    bundle = source / 'history.bundle'
    if history and bundle.exists():
        # A stash made before an orphan checkout is bundled with the branches.
        stash = git(repo, 'bundle', 'list-heads', str(bundle), 'refs/stash').decode().split()[:1]
        if stash and not re.fullmatch('[0-9a-f]{40,64}', stash[0]):
            raise ValueError('Invalid checkpoint reference')
        # Branches, tags, and remote-tracking refs, and the stash's objects;
        # never replacements. --update-head-ok: the new repository's default
        # branch can share a saved branch's name; HEAD is pointed at the
        # unborn branch below.
        git(repo, 'fetch', '--no-tags', '--update-head-ok', str(bundle), '+refs/heads/*:refs/heads/*',
            '+refs/tags/*:refs/tags/*', '+refs/remotes/*:refs/remotes/*',
            *(['refs/stash'] if stash else []), timeout=600)
        if stash:
            # `git stash` reads the reflog, which a bundle does not carry.
            git(repo, 'update-ref', '--create-reflog', '-m', 'Restored from checkpoint', 'refs/stash', stash[0])
    if record['branch']:
        git(repo, 'check-ref-format', '--branch', record['branch'])
        git(repo, 'symbolic-ref', 'HEAD', 'refs/heads/' + record['branch'])
    if record['origin']:
        git(repo, 'remote', 'add', 'origin', record['origin'])
    for value in record['files']:
        path = safe_path(value)
        if excluded(path):
            raise ValueError('Checkpoint file path is reserved')
        place(repo, source / 'files', path)


def clone_origin(origin, repo):
    """Clone a checkpoint's pushed base with the Sandbox's Git credentials.

    A large repository can clone slowly but steadily, so there is no overall
    deadline; Git fails the clone only when the transfer stalls."""
    if urlsplit(origin).scheme != 'https':
        raise ValueError('Checkpoint origin base requires an HTTPS origin')
    run('git', '-c', 'core.hooksPath=/dev/null', '-c', 'http.lowSpeedLimit=1000',
        '-c', 'http.lowSpeedTime=60', 'clone', '--no-checkout', '--', origin, str(repo),
        timeout=None, env=dict(os.environ, GIT_TERMINAL_PROMPT='0'))


def remove(repo, path):
    """Delete the file or symlink at path, never through a symlink or file.

    Git tracks nothing beyond a symlink, so a parent that is not a real
    directory means the path is already absent."""
    target = repo
    for part in path.parts[:-1]:
        target = target / part
        if target.is_symlink() or not target.is_dir():
            return
    target = target / path.parts[-1]
    if target.is_symlink() or target.is_file():
        target.unlink()


def place(repo, files, path):
    """Put the saved file or symlink at path, replacing whatever is there.

    The checkout can hold another type at the path or a parent: a symlink the
    agent retargeted or replaced, a file it turned into a directory, or the
    reverse. Replacing, not writing through, keeps every write inside repo."""
    target = repo
    for part in path.parts[:-1]:
        target = target / part
        if target.is_symlink() or (target.exists() and not target.is_dir()):
            target.unlink()
        target.mkdir(exist_ok=True)
    target = target / path.parts[-1]
    if target.is_symlink() or target.is_file():
        target.unlink()
    elif target.is_dir():
        shutil.rmtree(target)
    saved = files / path
    if saved.is_symlink():
        link_target = os.readlink(saved)
        resolved = (target.parent / link_target).resolve(strict=False)
        if not resolved.is_relative_to(repo.resolve(strict=False)):
            raise ValueError('Checkpoint symlink escapes repository')
        target.symlink_to(link_target)
    elif saved.is_file():
        shutil.copy2(saved, target, follow_symlinks=False)
    else:
        raise ValueError('Checkpoint file is missing from the archive')


def validate_origin_record(record):
    """Refuse a malformed origin record before acting on it."""
    if not (isinstance(record.get('origin'), str) and isinstance(record.get('files'), list)
            and isinstance(record.get('deleted', []), list) and isinstance(record.get('refs', []), list)
            and isinstance(record.get('tags', {}), dict)
            and all(isinstance(value, str) for value in record['files'] + record.get('deleted', []))
            and all(isinstance(pair, list) and len(pair) == 2 and all(isinstance(v, str) for v in pair)
                    for pair in record.get('refs', []))
            and all(isinstance(key, str) and isinstance(value, str)
                    for key, value in record.get('tags', {}).items())):
        raise ValueError('Invalid checkpoint repository record')
    record.setdefault('refs', [])
    record.setdefault('tags', {})


def tag_target(content):
    """The object an annotated tag names, from its saved content."""
    first = base64.b64decode(content, validate=True).split(b'\n', 1)[0].decode()
    if not re.fullmatch('object [0-9a-f]{40,64}', first):
        raise ValueError('Invalid checkpoint tag object')
    return first.split(' ', 1)[1]


def fetch_missing(repo, values):
    """Fetch the named commits the clone lacks from origin.

    GitHub still serves a commit by name after its branch is deleted or
    force-pushed; a commit origin no longer has fails the restore here."""
    for value in values:
        if not re.fullmatch('[0-9a-f]{40,64}', value):
            raise ValueError('Invalid checkpoint revision')
    found = git(repo, 'cat-file', '--batch-check=%(objectname) %(objecttype)',
                input=''.join(value + '\n' for value in sorted(set(values))).encode())
    missing = [line.split(' ', 1)[0] for line in found.decode().splitlines()
               if line.endswith(' missing')]
    if missing:
        git(repo, '-c', 'http.lowSpeedLimit=1000', '-c', 'http.lowSpeedTime=60', 'fetch',
            '--no-tags', '--no-write-fetch-head', 'origin', *missing, timeout=None,
            env=dict(os.environ, GIT_TERMINAL_PROMPT='0'))


def restore_refs(repo, record):
    """Recreate the saved branches and tags, annotated tag objects first."""
    for name, content in record.get('tags', {}).items():
        made = git(repo, 'hash-object', '-t', 'tag', '-w', '--stdin',
                   input=base64.b64decode(content, validate=True)).decode().strip()
        if made != name:
            raise ValueError('Checkpoint tag object does not match its name')
    for ref, value in record.get('refs', []):
        if not ref.startswith(('refs/heads/', 'refs/tags/')) or not re.fullmatch('[0-9a-f]{40,64}', value):
            raise ValueError('Invalid checkpoint ref')
        git(repo, 'check-ref-format', ref)
        git(repo, 'update-ref', ref, value)


def prerequisites(bundle):
    """The commits a bundle builds on, from its header."""
    with open(bundle, 'rb') as stream:
        header = stream.read(1024 * 1024)
    if b'\n\n' not in header:
        raise ValueError('Checkpoint bundle header is too large')
    lines = header.split(b'\n\n', 1)[0].split(b'\n')
    if lines[0] not in (b'# v2 git bundle', b'# v3 git bundle'):
        raise ValueError('Unsupported checkpoint bundle')
    found = []
    for line in lines[1:]:
        if line.startswith(b'-'):
            value = line[1:].split(b' ', 1)[0].decode()
            if not re.fullmatch('[0-9a-f]{40,64}', value):
                raise ValueError('Invalid checkpoint bundle prerequisite')
            found.append(value)
    return found


def fetch_bundle(repo, bundle):
    """Add a checkpoint's unpushed commits, and their refs, to an origin clone."""
    # A prerequisite can leave origin's branches after the save.
    fetch_missing(repo, prerequisites(bundle))
    specs = []
    for line in git(repo, 'bundle', 'list-heads', str(bundle)).decode().splitlines():
        name = line.split(' ', 1)[1] if ' ' in line else ''
        if name == 'HEAD':
            specs.append('HEAD')  # A detached HEAD commit is not on any branch.
        else:
            git(repo, 'check-ref-format', name)
            specs.append('+' + name + ':' + name)
    # The bundle's prerequisites are origin commits; a missing one fails here.
    git(repo, 'fetch', '--update-head-ok', '--no-tags', str(bundle), *specs)


def storage():
    bucket = os.environ.get('BUZZ_CHECKPOINT_BUCKET', '')
    prefix = os.environ.get('BUZZ_CHECKPOINT_PREFIX', '')
    session = os.environ.get('BUZZ_MANAGED_AGENT_START_NONCE', '')
    if not re.fullmatch('[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]', bucket):
        raise ValueError('Checkpoint bucket is missing or invalid')
    # A deny-only Sandbox (BUZZ_DENY_ONLY=1) gets its own prefix below the
    # developer's, `<developer>/deny-only/`, and no other.
    deny_only = os.environ.get('BUZZ_DENY_ONLY') == '1'
    shape = '[a-z0-9][a-z0-9-]{0,31}/' + (DENY_ONLY_PREFIX if deny_only else '')
    if not re.fullmatch(shape, prefix):
        raise ValueError('Checkpoint developer prefix is missing or invalid')
    if not re.fullmatch('[a-z0-9-]{8,64}', session):
        raise ValueError('Checkpoint session binding is missing or invalid')
    return bucket, prefix + session + '/'


def _upload_artifact(bucket, session, prefix, artifact, manifest):
    step('uploading the checkpoint')
    checksum = base64.b64encode(digest(artifact)).decode()
    key = session + prefix + str(uuid.uuid4()) + '.tar.gz'
    run('aws', 's3api', 'put-object', '--bucket', bucket, '--key', key,
        '--body', str(artifact), '--if-none-match', '*', '--server-side-encryption', 'AES256',
        '--checksum-algorithm', 'SHA256', '--checksum-sha256', checksum)
    head = json.loads(run('aws', 's3api', 'head-object', '--bucket', bucket,
                          '--key', key, '--checksum-mode', 'ENABLED'))
    if head.get('ChecksumSHA256') != checksum or head.get('ContentLength') != artifact.stat().st_size:
        raise ValueError('Checkpoint upload could not be verified')
    return {'version': 1, 'key': key, 'sha256': digest(artifact).hex(),
            'repositories': len(manifest['repositories']), 'bytes': artifact.stat().st_size}


def upload(workspace, prefix, *, scanned):
    """Pack the workspace, store it under `prefix`, and return its receipt."""
    step('reading the checkpoint settings')
    bucket, session = storage()
    with tempfile.TemporaryDirectory(prefix='agent-upload-') as temp:
        artifact = Path(temp) / 'checkpoint.tar.gz'
        step('packing the workspace')
        manifest = pack(workspace, artifact, scanned=scanned)
        return _upload_artifact(bucket, session, prefix, artifact, manifest)


def quarantine(workspace):
    """Store the workspace without the secret scan, after a verified save failed.

    The archive goes to the session's `quarantine/` prefix, which the reaper
    reads separately and restore accepts only through explicit recovery. It
    writes no verified receipt."""
    return upload(workspace, QUARANTINE, scanned=False)


def save_intermediate(workspace, *, if_changed_from=None):
    """Save a verified intermediate checkpoint only when recoverable state changed.

    Skips empty, clean, unchanged, or mid-mutation workspaces without uploading.
    Never writes `.config/buzz-agent/checkpoint.json` or a termination receipt."""
    if if_changed_from is not None and not re.fullmatch('[0-9a-f]{64}', if_changed_from):
        raise ValueError('Invalid checkpoint fingerprint')
    step('reading the checkpoint settings')
    bucket, session = storage()
    step('packing the workspace')
    pre_fp, has_local_work = workspace_fingerprint(workspace)
    if if_changed_from is not None and pre_fp == if_changed_from:
        return {'version': 1, 'skipped': True, 'reason': 'unchanged', 'fingerprint': pre_fp}
    if if_changed_from is None and not has_local_work:
        return {'version': 1, 'skipped': True, 'reason': 'unchanged', 'fingerprint': pre_fp}
    with tempfile.TemporaryDirectory(prefix='agent-upload-') as temp:
        artifact = Path(temp) / 'checkpoint.tar.gz'
        manifest = pack(workspace, artifact, scanned=True)
        post_fp, _ = workspace_fingerprint(workspace)
        if post_fp != pre_fp:
            return {'version': 1, 'skipped': True, 'reason': 'mutated'}
        receipt = _upload_artifact(bucket, session, '', artifact, manifest)
        receipt['fingerprint'] = pre_fp
        return receipt


def save(workspace, *, intermediate=False, if_changed_from=None):
    if intermediate:
        return save_intermediate(workspace, if_changed_from=if_changed_from)
    receipt = upload(workspace, '', scanned=True)
    private = workspace / '.config/buzz-agent'
    private.mkdir(parents=True, exist_ok=True, mode=0o700)
    receipt_path = private / 'checkpoint.json'
    fd = os.open(receipt_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump(receipt, stream)
    return receipt


def recover(key, destination):
    bucket, _ = storage()
    # Directly under this session's own prefix: a full session cannot restore
    # a deny-only checkpoint, nor a deny-only session a full one.
    prefix = os.environ['BUZZ_CHECKPOINT_PREFIX']
    match = re.fullmatch(re.escape(prefix) + '[a-z0-9-]{8,64}/(' + QUARANTINE + ')?[a-f0-9-]{36}\\.tar\\.gz', key)
    if not match:
        raise ValueError('Checkpoint does not belong to the configured developer prefix')
    # The key, not the archive's manifest, selects the unscanned restore. The
    # reaper records quarantine keys from its own listing, but every session
    # of the developer can write under the prefix, so the listing is only as
    # trustworthy as that developer's Sandboxes (as for `listed` keys).
    scanned = match.group(1) is None
    head = json.loads(run('aws', 's3api', 'head-object', '--bucket', bucket,
                          '--key', key, '--checksum-mode', 'ENABLED'))
    if not 0 < head.get('ContentLength', 0) <= MAX_BYTES * 2 or not head.get('ChecksumSHA256'):
        raise ValueError('Checkpoint size or checksum is missing')
    with tempfile.TemporaryDirectory(prefix='agent-download-') as temp:
        artifact = Path(temp) / 'checkpoint.tar.gz'
        # No overall deadline: a large archive may download slowly but steadily.
        # The CLI's socket timeouts fail the download only when it stalls.
        run('aws', 's3api', 'get-object', '--cli-connect-timeout', '10', '--cli-read-timeout', '60',
            '--bucket', bucket, '--key', key, str(artifact), timeout=None)
        if artifact.stat().st_size != head['ContentLength'] or base64.b64encode(digest(artifact)).decode() != head['ChecksumSHA256']:
            raise ValueError('Downloaded checkpoint checksum differs')
        return restore(artifact, destination, scanned=scanned)


def _grant_workspace_group_access(root):
    """Under tool isolation (fsGroup=10001), restored workspace files/dirs must
    remain group-readable and group-writable for the tools UID (10002)."""
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        for name in dirnames:
            p = Path(dirpath) / name
            if not p.is_symlink():
                mode = p.lstat().st_mode & 0o777
                os.chmod(p, mode | 0o070)
        for name in filenames:
            p = Path(dirpath) / name
            if not p.is_symlink():
                mode = p.lstat().st_mode & 0o777
                add = 0o070 if (mode & 0o100) else 0o060
                os.chmod(p, mode | add)
    if not root.is_symlink() and root.is_dir():
        mode = root.lstat().st_mode & 0o777
        os.chmod(root, mode | 0o070)


def restore_once(key, workspace):
    """Recover the launch checkpoint into the live workspace once.

    The marker lives in the excluded private directory, so it survives a
    container restart but never enters a later checkpoint.
    """
    if not key:
        return {'version': 1, 'restored': None}
    workspace = workspace.resolve(strict=True)
    isolated = bool(os.environ.get('BUZZ_TOOLS_SOCKET'))
    private = workspace / '.config/buzz-agent'
    marker = private / 'checkpoint-restored.json'
    if marker.exists() or marker.is_symlink():
        fd = os.open(marker, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(fd) as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                raise ValueError('Restore marker is not a regular file')
            recorded = json.loads(stream.read(4096))
        if recorded.get('key') != key:
            raise ValueError('Workspace was already restored from a different checkpoint')
        return {'version': 1, 'restored': key, 'skipped': True}
    # restore() requires a new destination; stage beside the workspace on the
    # same filesystem and move whole top-level entries without overwriting.
    staging = workspace / ('.checkpoint-restore-' + uuid.uuid4().hex)
    previous_umask = os.umask(0o002 if isolated else 0o022)
    try:
        manifest = recover(key, staging)
        # Harness state joins whatever the workspace already holds under its
        # directories (`.buzz` may exist), file by file, after everything else.
        state = {Path(value).parts[0] for value in manifest.get('harness_state', [])}
        if any(Path(record['path']).parts[0] in state for record in manifest['repositories']):
            raise ValueError('Checkpoint mixes a repository with harness state')
        entries = sorted(entry for entry in staging.iterdir() if entry.name not in state)
        if any((workspace / entry.name).exists() or (workspace / entry.name).is_symlink()
               for entry in entries):
            raise ValueError('Restore would overwrite existing workspace content')
        # Check every target first, then place the state, which a retry
        # completes, before the moves, which it cannot repeat.
        harness_state_targets(staging, manifest, workspace)
        place_harness_state(staging, manifest, workspace)
        for entry in entries:
            if isolated:
                _grant_workspace_group_access(entry)
            entry.rename(workspace / entry.name)
    finally:
        os.umask(previous_umask)
        shutil.rmtree(staging, ignore_errors=True)
    os.umask(0o077)
    private.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(marker, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump({'version': 1, 'key': key}, stream)
    # The manifest lists file names; report only counts.
    return {'version': 1, 'restored': key, 'repositories': len(manifest['repositories']),
            'harness_state': len(manifest.get('harness_state', [])),
            'history_refused': sum(record.get('history') == 'refused' for record in manifest['repositories'])}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['save', 'quarantine', 'pack', 'restore', 'recover', 'restore-once'])
    parser.add_argument('--workspace', type=Path, default=Path('/home/agent'))
    parser.add_argument('--archive', type=Path)
    parser.add_argument('--destination', type=Path)
    parser.add_argument('--key')
    parser.add_argument('--intermediate', action='store_true')
    parser.add_argument('--if-changed-from')
    args = parser.parse_args()
    if args.action in ('restore', 'recover', 'restore-once'):
        step('restoring the checkpoint')
    if args.action == 'save':
        result = save(args.workspace, intermediate=args.intermediate, if_changed_from=args.if_changed_from)
    elif args.action == 'quarantine':
        result = quarantine(args.workspace)
    elif args.action == 'pack' and args.archive:
        result = pack(args.workspace, args.archive)
    elif args.action == 'restore' and args.archive and args.destination:
        result = restore(args.archive, args.destination)
    elif args.action == 'recover' and args.key and args.destination:
        result = recover(args.key, args.destination)
    elif args.action == 'restore-once' and args.key is not None:
        result = restore_once(args.key, args.workspace)
    else:
        raise ValueError('pack requires --archive; restore also requires --destination')
    print(json.dumps(result))


if __name__ == '__main__':
    os.umask(0o077)
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired, tarfile.TarError):
        print('Checkpoint failed while '+STEP[0]+'; retain the workspace and inspect it before cleanup',
              file=sys.stderr)
        sys.exit(STEPS[STEP[0]])
