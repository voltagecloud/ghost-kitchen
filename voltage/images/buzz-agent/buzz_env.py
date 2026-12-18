"""Shared filesystem layout, umask scoping, and private file helpers for buzz-agent."""
import contextlib
import os
from pathlib import Path
import stat
import tempfile

WORKSPACE_HOME = Path('/home/agent')
PROVIDER_HOME = Path('/home/agent-provider')
DEFAULT_TOOLS_SOCKET = '/run/buzz-tools/tools.sock'


def is_isolated(env=None):
    """True when tools run in a separate container behind the tools bridge."""
    mapping = os.environ if env is None else env
    return bool(mapping.get('BUZZ_TOOLS_SOCKET'))


def provider_home(env=None):
    """Provider-only home directory: /home/agent-provider when isolated, else /home/agent."""
    return PROVIDER_HOME if is_isolated(env) else WORKSPACE_HOME


def credential_dir(env=None):
    """Directory holding provider credentials (ssh key, tokens, via.toml, kubeconfig)."""
    return provider_home(env) / '.config/buzz-agent'


def workspace_umask(env=None):
    """Umask for shared workspace files: group-writable (0o002) under tool isolation."""
    return 0o002 if is_isolated(env) else 0o022


@contextlib.contextmanager
def private_umask():
    """Temporarily restrict newly created files/dirs to owner-only (0o077)."""
    previous = os.umask(0o077)
    try:
        yield
    finally:
        os.umask(previous)


def is_provider_private_mount(path, env=None):
    """True for a provider-only mount point when tools run in another container.

    Mount roots such as /home/agent-provider or /home/agent/.codex are owned by
    root or fsGroup, so the per-subdirectory owner check stops at the mount boundary.
    """
    return path != WORKSPACE_HOME and os.path.ismount(path) and is_isolated(env)


def verify_private_parents(directory, *, root, env=None, error_cls=ValueError):
    """Verify every parent below `root` (or a private mount) is owner-only and non-symlink."""
    parent = directory
    while parent != root:
        if is_provider_private_mount(parent, env):
            break
        if parent == parent.parent:
            raise error_cls('Unsafe credential directory')
        info = parent.lstat()
        if not (stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
                and not (info.st_mode & 0o077)):
            raise error_cls('Unsafe credential directory')
        parent = parent.parent


def write_private_file(path, value, *, root=None, env=None, error_cls=ValueError):
    """Atomically write a mode-0600 file inside a verified private directory tree.

    Idempotent across container restarts (replaces regular files atomically) while
    refusing symlinks at the target or any parent below `root`.
    """
    path = Path(path)
    base = provider_home(env) if root is None else Path(root)
    with private_umask():
        # Verify any already-existing ancestors first so mkdir never traverses a symlink.
        ancestor = path.parent
        while ancestor != base and ancestor != ancestor.parent:
            if is_provider_private_mount(ancestor, env):
                break
            try:
                info = ancestor.lstat()
            except FileNotFoundError:
                ancestor = ancestor.parent
                continue
            if not (stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
                    and not (info.st_mode & 0o077)):
                raise error_cls('Unsafe credential directory')
            ancestor = ancestor.parent
        path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        verify_private_parents(path.parent, root=base, env=env, error_cls=error_cls)
        try:
            target_info = path.lstat()
        except FileNotFoundError:
            target_info = None
        if target_info is not None and not stat.S_ISREG(target_info.st_mode):
            raise error_cls('Unsafe credential file')
        fd, temp = tempfile.mkstemp(dir=path.parent, prefix=f'.{path.name}.')
        try:
            os.fchmod(fd, 0o600)
            with os.fdopen(fd, 'w') as stream:
                stream.write(value)
                stream.flush()
            os.replace(temp, path)
        except BaseException:
            with contextlib.suppress(OSError):
                os.unlink(temp)
            raise
