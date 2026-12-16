#!/usr/bin/env python3
"""Provider-side setup when tools run in a separate container (BUZZ_TOOLS_SOCKET set).

Claude Code's in-process tools run inside the provider process, where
/proc/self/environ and the account volume are readable. This script writes
user-level deny rules that turn them off, so file and shell work goes through
the MCP server (buzz-dev-mcp, a connector to the tools container). It never
reads a credential and touches only the provider's private settings file.
"""
import json
import os
import stat
import sys
from pathlib import Path

# In-process tools that read or write files, or run commands, in the provider.
NATIVE_FILE_TOOLS = ['Read', 'Write', 'Edit', 'MultiEdit', 'Glob', 'Grep', 'NotebookEdit', 'NotebookRead']
NATIVE_SHELL_TOOLS = ['Bash', 'BashOutput', 'KillShell']
# These run git in the provider. Git executes hooks and settings such as
# core.fsmonitor from the shared workspace, which a tool can write.
NATIVE_GIT_TOOLS = ['EnterWorktree', 'ExitWorktree']


def deny_rules(env):
    rules = list(NATIVE_FILE_TOOLS) + NATIVE_GIT_TOOLS
    # CLAUDE_CODE_SHELL points Bash at the bridge shim, but a Claude Code that
    # ignored it would run commands beside the login. Native Bash stays denied
    # unless an operator has verified the shim and opted in.
    if env.get('BUZZ_TOOLS_CLAUDE_BASH') != 'shim':
        rules += NATIVE_SHELL_TOOLS
    return rules


def settings_path(env):
    base = env.get('CLAUDE_CONFIG_DIR') or str(Path(env.get('HOME', '/home/agent')) / '.claude')
    return Path(base) / 'settings.json'


def apply(env):
    if not env.get('BUZZ_TOOLS_SOCKET'):
        return None
    path = settings_path(env)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    try:
        current = json.loads(path.read_text())
    except (OSError, ValueError):
        current = {}
    if not isinstance(current, dict):
        current = {}
    permissions = current.get('permissions')
    permissions = permissions if isinstance(permissions, dict) else {}
    deny = [r for r in permissions.get('deny', []) if isinstance(r, str)]
    permissions['deny'] = deny + [r for r in deny_rules(env) if r not in deny]
    # An explicit allow for a denied tool would be misleading; deny wins anyway.
    permissions['allow'] = [a for a in permissions.get('allow', [])
                            if isinstance(a, str) and a.split('(')[0] not in deny_rules(env)]
    current['permissions'] = permissions
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, stat.S_IRUSR | stat.S_IWUSR)
    with os.fdopen(fd, 'w') as handle:
        json.dump(current, handle, indent=2)
        handle.write('\n')
    return path


if __name__ == '__main__':
    try:
        apply(dict(os.environ))
    except OSError as error:
        # Fail closed: without the deny rules native tools would run beside the login.
        print(f'tool isolation setup failed: {error.strerror}', file=sys.stderr)
        sys.exit(1)
