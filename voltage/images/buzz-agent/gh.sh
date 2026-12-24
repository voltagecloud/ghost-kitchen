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


def checked_owner(value):
    if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9-]{0,38}', value):
        sys.exit('Invalid GitHub owner')
    return value.lower()


def single_owner(owners):
    if len(owners) != 1:
        sys.exit('Select a single GitHub resource owner')
    return owners.pop()


def list_owner(args):
    owners = set()
    it = iter(args)
    for arg in it:
        if arg in ('-L', '--limit', '-l', '--language', '--topic', '--visibility',
                   '-q', '--jq', '--json', '-t', '--template'):
            next(it, None)
        elif not arg.startswith('-'):
            owners.add(checked_owner(arg))
    # With no positional owner this lists the authenticated account.
    return single_owner(owners) if owners else None


def search_owner(args):
    owners = set()

    def add(kind, value):
        for item in value.split(','):
            if kind == 'repo':
                item = repository(item).split('/')[0]
            owners.add(checked_owner(item))

    it = iter(args)
    for arg in it:
        if arg in ('--repo', '-R', '--owner'):
            add('owner' if arg == '--owner' else 'repo', next(it, ''))
        elif arg.startswith(('--repo=', '--owner=')):
            add(arg[2:].split('=')[0], arg.partition('=')[2])
        elif arg.startswith('-R'):
            add('repo', arg[2:].removeprefix('='))
        else:
            for kind, value in re.findall(r'(?i)(?:^|\s)(repo|org|user):(\S+)', arg):
                add(kind.lower(), value.strip('"'))
    return single_owner(owners)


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
                raise ValueError
        elif arg.startswith('--hostname=') and arg != '--hostname=github.com':
            raise ValueError
        elif re.fullmatch(r'-[is]*[XHFfqtp]', arg):
            next(it, None)
        elif not arg.startswith('-'):
            if endpoint is not None:
                raise ValueError
            endpoint = arg
    if not endpoint:
        raise ValueError
    url = urlsplit(endpoint)
    if (url.scheme or url.netloc) and (url.scheme, url.netloc) != ('https', 'api.github.com'):
        raise ValueError
    parts = url.path.removeprefix('/').split('/')
    if '..' in parts or '\\' in url.path:
        raise ValueError
    if parts[0] in ('orgs', 'users') and len(parts) > 1:
        return checked_owner(parts[1])
    if parts[0] != 'repos':
        return None
    if len(parts) < 3:
        sys.exit('Missing GitHub repository')
    if parts[1] in ('{owner}', ':owner') or parts[2] in ('{repo}', ':repo'):
        repo = context_repo()
        if not repo:
            sys.exit('Cannot resolve GitHub repository placeholders')
        owner, name = repo.split('/')
        if parts[1] in ('{owner}', ':owner'):
            parts[1] = owner
        if parts[2] in ('{repo}', ':repo'):
            parts[2] = name
    return repository('/'.join(parts[1:3])).split('/')[0].lower()


def command_owner(args):
    if args[:1] == ['api']:
        return api_owner(args[1:])
    if args[:1] == ['search']:
        return search_owner(args[1:])
    if args[:1] == ['repo'] and args[1:2] in (['list'], ['ls']):
        return list_owner(args[2:])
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
                sys.exit('Cannot resolve the GitHub command target')
            continue
        elif arg.lower().startswith(('https://github.com/', 'http://github.com/')):
            parts = urlsplit(arg).path.removeprefix('/').split('/')
            repo = '/'.join(parts[:2])
        elif command == 'repo' and not arg.startswith('-') and '/' in arg:
            repo = arg
        else:
            continue
        owners.add(repository(repo).split('/')[0].lower())
    if owners:
        return single_owner(owners)
    repo = context_repo()
    if not repo:
        sys.exit('Select a GitHub repository explicitly')
    return repo.split('/')[0].lower()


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
        os.environ.pop('GH_TOKEN', None)
        os.environ.pop('GITHUB_TOKEN', None)
        # No auth subcommand receives an enrolled credential, including
        # status flags and future display modes unknown to this wrapper.
        if args[:1] == ['auth']:
            if args[1:2] == ['token'] or any(
                arg == '-t' or arg.partition('=')[0] == '--show-token' for arg in args
            ):
                sys.exit('Enrolled GitHub credentials are write-only')
        elif args and args[0] not in ('version', '--version', 'help', 'completion', 'extension', 'config', 'alias') and not {'-h', '--help'}.intersection(args):
            try:
                owner = command_owner(args)
            except ValueError:
                sys.exit('Invalid GitHub repository target')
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
