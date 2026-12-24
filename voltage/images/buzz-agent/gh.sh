#!/usr/bin/python3 -I
"""Select the enrolled GitHub credential before running the image's gh."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

config = Path.home() / '.config/buzz-agent'
args = sys.argv[1:]


def repo_owner():
    for i, arg in enumerate(args):
        if arg == '--':
            break
        if arg in ('-R', '--repo'):
            repo = next(iter(args[i+1:]), '')
            break
        if arg.startswith(('--repo=', '-R')):
            repo = arg.removeprefix('--repo=').removeprefix('-R').lstrip('=')
            break
    else:
        remotes = subprocess.run(['git', 'remote'], capture_output=True).stdout.splitlines()
        if b'origin' in remotes:
            name = 'origin'
        elif len(remotes) == 1:
            name = os.fsdecode(remotes[0])
        else:
            return ''
        remote = subprocess.run(['git', 'remote', 'get-url', '--', name], capture_output=True)
        repo = remote.stdout.decode(errors='replace').strip()
    match = re.fullmatch(r'(?:(?:https://|ssh://git@)?github\.com/|git@github\.com:)?([\w-]+)/[^/]+/?',
                         repo, re.ASCII | re.IGNORECASE)
    return match[1].lower() if match else ''


def token(owner=None):
    path = config / 'github-owner-tokens.json'
    if path.is_file():
        tokens = json.loads(path.read_bytes())
        if tokens and owner is None:
            owner = repo_owner()
        if owner in tokens:
            return tokens[owner]
    return (config / 'github-token').read_text().strip()


if (config / 'github-token').is_file():
    if args[:2] == ['auth', 'git-credential']:
        if args[2:] == ['get']:
            request = {}
            for line in sys.stdin:
                if line == '\n':
                    break
                key, _, value = line.rstrip('\n').partition('=')
                request[key] = value
            if request.get('protocol') == 'https' and request.get('host', '').lower() == 'github.com':
                owner = request.get('path', '').partition('/')[0].lower()
                print('username=x-access-token')
                print('password=' + token(owner))
        sys.exit(0)
    os.environ['GH_TOKEN'] = token()

if args[:1] not in (['api'], ['auth']):
    extensions = Path(os.getenv('XDG_DATA_HOME') or Path.home() / '.local/share') / 'gh/extensions'
    stack = Path('/opt/gh-extensions/gh-stack')
    if stack.is_dir():
        try:
            extensions.mkdir(parents=True, exist_ok=True)
            (extensions / 'gh-stack').symlink_to(stack)
        except OSError:
            pass
os.execv('/usr/bin/gh', ['gh', *args])
