#!/usr/bin/python3 -I
"""Select the enrolled GitHub credential without placing it in arguments."""
import json
import os
from pathlib import Path
import re
import subprocess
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


def repository(value):
    if value.startswith('git@github.com:'):
        value = value.split(':', 1)[1]
    elif '://' in value:
        url = urlsplit(value)
        if (url.scheme, url.netloc.lower()) not in (('https', 'github.com'), ('ssh', 'git@github.com')):
            raise ValueError
        value = url.path.removeprefix('/')
    value = value.removeprefix('github.com/').removesuffix('/').removesuffix('.git')
    if not REPO.fullmatch(value) or '..' in value or value.endswith('/.'):
        raise ValueError
    return value


def context_repo():
    if os.environ.get('GH_REPO'):
        return repository(os.environ['GH_REPO'])
    # Read Git's expanded URLs locally. A fork and an upstream can have
    # different credentials, so require an explicit selection in that case.
    result = subprocess.run(['git', 'remote', '-v'], capture_output=True, text=True, timeout=5)
    remotes = []
    for line in result.stdout.splitlines():
        remote = line.partition('\t')[2]
        url = remote.rsplit(' ', 1)[0]
        if url.startswith(('https://github.com/', 'git@github.com:', 'ssh://git@github.com/')):
            remotes.append(repository(url))
    if len({repo.split('/')[0].lower() for repo in remotes}) > 1:
        sys.exit('Ambiguous GitHub remotes. Select a repository explicitly.')
    return remotes[0] if remotes else None


def api_owner(args):
    # Parse the endpoint independently of form values and headers. A short
    # option taking a value ends a cluster, e.g. -iX GET or -iXGET.
    endpoint = None
    it = iter(args)
    for arg in it:
        if arg in ('--hostname', '--method', '--header', '--field', '--raw-field',
                   '--input', '--jq', '--template', '--cache', '--preview'):
            value = next(it, None)
            if arg == '--hostname' and value != 'github.com':
                return None
        elif arg.startswith('--hostname=') and arg != '--hostname=github.com':
            return None
        elif re.fullmatch(r'-[is]*[XHFfqtp]', arg):
            next(it, None)
        elif not arg.startswith('-'):
            if endpoint is not None:
                raise ValueError
            endpoint = arg
    if not endpoint:
        return None
    url = urlsplit(endpoint)
    if (url.scheme or url.netloc) and (url.scheme, url.netloc) != ('https', 'api.github.com'):
        return None
    parts = url.path.removeprefix('/').split('/')
    if len(parts) < 3 or parts[0] != 'repos':
        return None
    if '..' in parts or '\\' in url.path:
        raise ValueError
    if parts[1] in ('{owner}', ':owner') or parts[2] in ('{repo}', ':repo'):
        repo = context_repo()
        if not repo:
            raise ValueError
        owner, name = repo.split('/')
        if parts[1] in ('{owner}', ':owner'):
            parts[1] = owner
        if parts[2] in ('{repo}', ':repo'):
            parts[2] = name
    return repository('/'.join(parts[1:3])).split('/')[0].lower()


def command_owner(args):
    if args[:1] == ['api']:
        return api_owner(args[1:])
    owners = set()
    command = None
    it = iter(args)
    for arg in it:
        if arg in ('-R', '--repo'):
            repo = next(it, '')
        elif arg.startswith('--repo='):
            repo = arg.partition('=')[2]
        elif arg.startswith('-R'):
            repo = arg[2:].removeprefix('=')
        elif arg in ('--title', '-t', '--body', '-b', '--body-file', '-F', '--base', '-B',
                     '--head', '-H', '--search', '-S', '--jq', '-q', '--template', '--json'):
            next(it, None)
            continue
        elif command is None and not arg.startswith('-'):
            command = arg
            if command not in ('pr', 'issue', 'release', 'run', 'workflow', 'repo', 'stack',
                               'browse', 'label', 'ruleset', 'secret', 'variable', 'cache'):
                return None
            continue
        elif arg.lower().startswith(('https://github.com/', 'http://github.com/')):
            parts = urlsplit(arg).path.removeprefix('/').split('/')
            repo = '/'.join(parts[:2])
        elif command == 'repo' and not arg.startswith('-') and '/' in arg:
            repo = arg
        else:
            continue
        owners.add(repository(repo).split('/')[0].lower())
    if len(owners) > 1:
        sys.exit('Conflicting GitHub repository owners')
    if owners:
        return owners.pop()
    repo = context_repo()
    return repo.split('/')[0].lower() if repo else None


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
        os.environ.pop('GH_TOKEN', None)
        os.environ.pop('GITHUB_TOKEN', None)
        if args and args[0] not in ('version', '--version', 'help', 'completion') and not {'-h', '--help'}.intersection(args):
            owner = command_owner(args)
            token = tokens.get(owner, tokens.get(''))
            if not token and owner:
                sys.exit('No GitHub credential for this request')
            if token:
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
    except (ValueError, OSError, TypeError, AttributeError, subprocess.TimeoutExpired):
        sys.exit('GitHub credential unavailable')
