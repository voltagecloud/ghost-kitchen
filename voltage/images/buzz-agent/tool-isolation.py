#!/usr/bin/env python3
"""Provider-side setup when tools run in a separate container (BUZZ_TOOLS_SOCKET set).

Claude Code's in-process tools run inside the provider process, where
/proc/self/environ and the account volume are readable. This script writes
user-level deny rules that turn them off, so file and shell work goes through
the MCP server (buzz-dev-mcp, a connector to the tools container). It never
reads a credential and touches only the provider's private settings file.

When CLAUDE_CONFIG_DIR is a persistent account volume shared across isolated
and non-isolated sessions, a companion state file tracks the exact rules this
script added or removed so a later non-isolated launch restores the user's
original native-tool permissions cleanly.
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
STATE_FILENAME = '.buzz-tool-isolation-state.json'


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


def state_path(env):
    return settings_path(env).parent / STATE_FILENAME


def _write_private_json(path, payload):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, stat.S_IRUSR | stat.S_IWUSR)
    with os.fdopen(fd, 'w') as handle:
        json.dump(payload, handle, indent=2)
        handle.write('\n')


def _read_json_dict(path):
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


def restore(env):
    """Remove only the deny/allow edits previously injected by tool isolation."""
    marker = state_path(env)
    if not marker.exists():
        return None
    saved = _read_json_dict(marker)
    added_deny = [r for r in saved.get('added_deny', []) if isinstance(r, str)]
    removed_allow = [r for r in saved.get('removed_allow', []) if isinstance(r, str)]
    path = settings_path(env)
    if path.exists():
        current = _read_json_dict(path)
        permissions = current.get('permissions')
        if isinstance(permissions, dict):
            deny = [r for r in permissions.get('deny', []) if isinstance(r, str)]
            allow = [a for a in permissions.get('allow', []) if isinstance(a, str)]
            permissions['deny'] = [r for r in deny if r not in added_deny]
            for entry in removed_allow:
                if entry not in allow:
                    allow.append(entry)
            permissions['allow'] = allow
            current['permissions'] = permissions
            _write_private_json(path, current)
    marker.unlink(missing_ok=True)
    return path


def apply(env):
    if not env.get('BUZZ_TOOLS_SOCKET'):
        return restore(env)
    path = settings_path(env)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    current = _read_json_dict(path)
    permissions = current.get('permissions')
    permissions = permissions if isinstance(permissions, dict) else {}
    rules = deny_rules(env)
    deny = [r for r in permissions.get('deny', []) if isinstance(r, str)]
    allow = [a for a in permissions.get('allow', []) if isinstance(a, str)]

    prior = _read_json_dict(state_path(env))
    added_deny = [r for r in prior.get('added_deny', []) if isinstance(r, str)]
    removed_allow = [a for a in prior.get('removed_allow', []) if isinstance(a, str)]

    for rule in rules:
        if rule not in deny:
            deny.append(rule)
            if rule not in added_deny:
                added_deny.append(rule)

    kept_allow = []
    for entry in allow:
        if entry.split('(')[0] in rules:
            if entry not in removed_allow:
                removed_allow.append(entry)
        else:
            kept_allow.append(entry)

    permissions['deny'] = deny
    permissions['allow'] = kept_allow
    current['permissions'] = permissions
    _write_private_json(state_path(env), {
        'added_deny': added_deny,
        'removed_allow': removed_allow,
    })
    _write_private_json(path, current)
    return path


if __name__ == '__main__':
    try:
        apply(dict(os.environ))
    except OSError as error:
        # Fail closed: without the deny rules native tools would run beside the login.
        print(f'tool isolation setup failed: {error.strerror}', file=sys.stderr)
        sys.exit(1)
