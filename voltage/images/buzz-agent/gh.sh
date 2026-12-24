#!/usr/bin/python3 -I
"""Select the enrolled GitHub credential without placing it in arguments."""
import json
import os
from pathlib import Path
import re
import sys
from urllib.parse import urlsplit

REPO = re.compile(r'([a-zA-Z0-9][a-zA-Z0-9-]{0,38})/[a-zA-Z0-9_.-]+')


def git_owner(stream):
    fields = {}
    for line in stream:
        if line == '\n':
            break
        key, sep, value = line.rstrip('\n').partition('=')
        if not sep or key in fields:
            return None
        if not key.endswith('[]'):
            fields[key] = value
    if fields.get('protocol') != 'https' or fields.get('host') != 'github.com':
        return None
    path = fields.get('path', '')
    match = REPO.fullmatch(path)
    return match[1].lower() if match and '..' not in path else None


def api_owner(args):
    # Parse only unambiguous repository endpoints. Never infer an owner from
    # a form value, header, query parameter or another host.
    endpoint = None
    it = iter(args)
    for arg in it:
        if arg in ('--hostname', '--method', '-X', '--header', '-H', '--field', '-F',
                   '--raw-field', '-f', '--input', '--jq', '-q', '--template', '-t', '--cache', '--preview', '-p'):
            value = next(it, None)
            if arg == '--hostname' and value != 'github.com':
                return None
        elif arg.startswith('--hostname=') and arg != '--hostname=github.com':
            return None
        elif not arg.startswith('-'):
            if endpoint is not None:
                return None
            endpoint = arg
    if not endpoint:
        return None
    url = urlsplit(endpoint)
    if (url.scheme or url.netloc) and (url.scheme, url.netloc) != ('https', 'api.github.com'):
        return None
    parts = url.path.removeprefix('/').split('/')
    if len(parts) < 3 or parts[0] != 'repos' or '..' in parts or '%' in url.path or '\\' in url.path:
        return None
    match = REPO.fullmatch('/'.join(parts[1:3]))
    return match[1].lower() if match else None


def main(args):
    home = Path(os.environ['HOME'])
    file = home / '.config/buzz-agent/github-token'
    if file.is_file():
        raw = file.read_text().strip()
        tokens = json.loads(raw) if raw.startswith('{') else {'': raw}
        if args[:2] == ['auth', 'git-credential']:
            if args[2:] == ['get']:
                owner = git_owner(sys.stdin)
                token = tokens.get(owner, tokens.get('')) if owner else None
                if token:
                    sys.stdout.write(f'username=x-access-token\npassword={token}\n\n')
            return
        if args[:2] == ['auth', 'token'] or '--show-token' in args:
            sys.exit('Enrolled GitHub credentials are write-only')
        owner = None
        if args[:1] == ['api']:
            owner = api_owner(args[1:])
        elif args[:1] and args[0] in ('pr', 'issue', 'release', 'run', 'workflow', 'repo'):
            # A repository flag selects the context for these commands.
            repos = [args[i + 1] for i, arg in enumerate(args[:-1]) if arg in ('-R', '--repo')]
            if len(repos) == 1 and REPO.fullmatch(repos[0]):
                owner = repos[0].split('/')[0].lower()
        token = tokens.get(owner, tokens.get(''))
        if not token:
            sys.exit('No GitHub credential for this request')
        os.environ.update(GH_TOKEN=token, GH_HOST='github.com')
    if args[:1] not in (['api'], ['auth']):
        extensions = Path(os.environ.get('XDG_DATA_HOME') or home / '.local/share') / 'gh/extensions'
        target = Path('/opt/gh-extensions/gh-stack')
        if target.is_dir() and not (extensions / 'gh-stack').exists():
            try:
                extensions.mkdir(parents=True, exist_ok=True)
                (extensions / 'gh-stack').symlink_to(target)
            except OSError:
                pass
    os.execv('/usr/bin/gh', ['gh', *args])


if __name__ == '__main__':
    try:
        main(sys.argv[1:])
    except (ValueError, OSError, TypeError, AttributeError):
        sys.exit('GitHub credential unavailable')
