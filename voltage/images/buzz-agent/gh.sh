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


GUIDANCE = ('Cannot verify a single GitHub owner. Use separate flags such as '
            '--repo OWNER/REPO or --org OWNER on a supported command. '
            'Check GH_REPO and all checkout remotes for conflicts.')


def remote_urls():
    # Read expanded URLs directly. The human-readable listing can include
    # filter annotations on partial clones. Check every fetch and push URL.
    def remote(*args):
        return subprocess.run(['git', 'remote', *args], capture_output=True, text=True,
                              timeout=5, env=dict(os.environ, LC_ALL='C'))

    names = remote()
    if names.returncode:
        if 'not a git repository' in names.stderr:
            return
        raise ValueError
    for name in names.stdout.splitlines():
        for flags in ((), ('--push',)):
            result = remote('get-url', '--all', *flags, '--', name)
            if result.returncode or not result.stdout.strip():
                raise ValueError
            yield from result.stdout.splitlines()


def context_repositories():
    repos = []
    if os.environ.get('GH_REPO'):
        repos.append(repository(os.environ['GH_REPO']))
    for url in remote_urls():
        if url.lower().startswith(('https://github.com/', 'git@github.com:', 'ssh://git@github.com/')):
            repos.append(repository(url))
        elif 'github.com' in url.lower():
            # Do not silently ignore an unfamiliar GitHub transport or userinfo.
            raise ValueError
    return repos


def checked_owner(value):
    if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9-]{0,38}', value):
        raise ValueError
    return value.lower()


# Only these command paths and option shapes can receive scoped credentials.
# Never infer the arity of a new flag or skip an unknown subcommand.
COMMANDS = {
    'pr': 'checks checkout close comment create diff edit list merge ready reopen review status view',
    'issue': 'close comment create delete edit list lock pin reopen status unlock unpin view',
    'repo': 'clone list ls view',
    'run': 'cancel delete download list rerun view watch',
    'workflow': 'disable enable list run view',
    'release': 'create delete download edit list upload view',
    'label': 'create delete edit list',
    'secret': 'delete list set',
    'variable': 'delete get list set',
    'cache': 'delete list',
    'ruleset': 'check list view',
    'search': 'code commits issues prs repos',
}
SWITCHES = frozenset((
    '--draft -d --fill --fill-first --fill-verbose --web -w --watch --comments '
    '--approve --request-changes --comment --merge --squash --rebase --auto '
    '--delete-branch --admin --yes --patch --name-only --exit-status --log '
    '--log-failed --verbose --archived --no-archived --fork --source --public --private'
).split())
VALUES = frozenset((
    '--json --jq --template --limit --title --body --body-file '
    '--base --head --search --state --label --author --assignee '
    '--reviewer --milestone --project --branch --workflow --language --topic '
    '--visibility --env --app --sort --order --interval --match-head-commit'
).split())


# Only consume short option values where the command syntax is known.
# For example, -s takes a state in pr list but is a switch in pr merge.
SHORT_VALUES = {
    '-q': ('--jq', 'list ls view checks prs issues repos code commits'),
    '-L': ('--limit', 'list ls prs issues repos code commits'),
    '-t': ('--title', 'create edit'),
    '-b': ('--body', 'create edit comment review merge'),
    '-F': ('--body-file', 'create edit comment review merge'),
    '-B': ('--base', 'create edit list'),
    '-H': ('--head', 'create list'),
    '-S': ('--search', 'list'),
    '-s': ('--state', 'list'),
    '-l': ('--label', 'list create'),
    '-e': ('--env', 'list set delete get'),
}


# These aliases have other meanings elsewhere (e.g. pr create -f is a switch).
COMMAND_VALUES = {
    '-f': ('workflow', 'run'),
    '--raw-field': ('workflow', 'run'),
    '-p': ('release', 'download'),
    '--pattern': ('release', 'download'),
}


def options(args, switches, values, attached):
    """Yield validated (flag, value) pairs. An empty flag is a positional."""
    it = iter(args)
    for arg in it:
        if not arg.startswith('-'):
            yield '', arg
            continue
        flag, equals, value = arg.partition('=')
        if flag in switches and not equals:
            continue
        if flag not in values:
            if arg[:2] not in attached or len(arg) <= 2:
                raise ValueError
            flag, value = arg[:2], arg[2:]
        elif not equals:
            value = next(it, '')
            if not value or (value.startswith('-') and value != '-'):
                raise ValueError
        yield flag, value


def api_owner(args, repos, scoped=True):
    # The API command has its own grammar. Only its include/silent switches
    # may precede a value-taking short option in a cluster (e.g. -iX GET).
    switches = {'-i', '-s', '--include', '--silent', '--paginate', '--slurp', '--verbose'}
    short = {'-' + prefix + option for prefix in ('', 'i', 's', 'is', 'si') for option in 'XHFfqtp'}
    values = short | {'--hostname', '--method', '--header', '--field', '--raw-field',
                      '--input', '--jq', '--template', '--cache', '--preview'}
    endpoints = []
    for flag, value in options(args, switches, values, short):
        if not flag:
            endpoints.append(value)
        if flag == '--hostname' and value != 'github.com':
            raise ValueError
    if len(endpoints) != 1:
        raise ValueError
    url = urlsplit(endpoints[0])
    if (url.scheme or url.netloc) and (url.scheme, url.netloc) != ('https', 'api.github.com'):
        raise ValueError
    if not scoped:
        return None
    parts = url.path.removeprefix('/').split('/')
    if '..' in parts or '.' in parts or '\\' in url.path or '%' in url.path:
        raise ValueError
    if parts[0] in ('orgs', 'users') and len(parts) > 1:
        return checked_owner(parts[1])
    if parts in (['user'], ['rate_limit']):
        return None
    if parts[0] != 'repos' or len(parts) < 3:
        raise ValueError
    if parts[1] in ('{owner}', ':owner') or parts[2] in ('{repo}', ':repo'):
        if not repos:
            raise ValueError
        owner, name = repos[0].split('/')
        if parts[1] in ('{owner}', ':owner'):
            parts[1] = owner
        if parts[2] in ('{repo}', ':repo'):
            parts[2] = name
    return repository('/'.join(parts[1:3])).split('/')[0].lower()


def command_owner(args):
    repos = context_repositories()
    context = {repo.split('/')[0].lower() for repo in repos}
    if len(context) > 1:
        raise ValueError
    owners = set()

    def add_repo(value):
        owners.add(repository(value).split('/')[0].lower())

    if args[0] == 'api':
        owner = api_owner(args[1:], repos)
        if owner is None:
            return None
        owners.add(owner)
    else:
        selectors = {'-R', '--repo', '--org', '-o', '--owner'}
        group = action = None
        positionals = []
        values = VALUES | selectors | SHORT_VALUES.keys() | COMMAND_VALUES.keys()
        for flag, value in options(args, SWITCHES, values, {'-R', '-o'}):
            if flag in COMMAND_VALUES:
                if (group, action) != COMMAND_VALUES[flag]:
                    raise ValueError
                continue
            if flag in SHORT_VALUES:
                flag, allowed = SHORT_VALUES[flag]
                if action not in allowed.split():
                    raise ValueError
            if flag in ('-R', '--repo'):
                for item in value.split(','):
                    add_repo(item)
            elif flag in ('--org', '-o', '--owner'):
                if not (group in ('secret', 'variable') and flag in ('--org', '-o')
                        or group == 'search' and flag == '--owner'):
                    raise ValueError
                for item in value.split(','):
                    owners.add(checked_owner(item))
            elif flag == '--head' and ':' in value:
                owners.add(checked_owner(value.split(':', 1)[0]))
            elif flag:
                continue
            elif group is None:
                group = value
            elif action is None:
                action = value
            else:
                positionals.append(value)

        if (group, action) != ('stack', None) and action not in COMMANDS.get(group, '').split():
            raise ValueError
        listing = group == 'repo' and action in ('list', 'ls')
        for value in positionals:
            if listing:
                owners.add(checked_owner(value))
            elif group == 'search':
                for kind, target in re.findall(r'(?i)(?:^|\s)(repo|org|user):(\S+)', value):
                    target = target.strip('"')
                    if kind.lower() == 'repo':
                        add_repo(target)
                    else:
                        owners.add(checked_owner(target))
            elif '://' in value:
                url = urlsplit(value)
                if (url.scheme, url.netloc.lower()) != ('https', 'github.com'):
                    raise ValueError
                add_repo('/'.join(url.path.removeprefix('/').split('/')[:2]))
            elif group == 'repo' or (group in ('pr', 'issue') and REPO.fullmatch(value)):
                add_repo(value)
        if listing and not owners:
            return None  # No positional owner lists the authenticated account.
        if group == 'search' and not owners:
            raise ValueError

    owners.update(context)
    if len(owners) != 1:
        raise ValueError
    return owners.pop()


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
                # Preserve legacy default-only command coverage. A named
                # grant always requires an unambiguous, supported invocation.
                if any(tokens):
                    owner = command_owner(args)
                else:
                    if args[0] == 'api':
                        api_owner(args[1:], [], scoped=False)
                    owner = None
            except (ValueError, OSError, subprocess.TimeoutExpired):
                sys.exit(GUIDANCE)
            token = tokens.get(owner, tokens.get(''))
            if not token and owner:
                sys.exit('No GitHub credential for this request. Check --repo OWNER/REPO.')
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
