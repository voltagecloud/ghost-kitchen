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


GUIDANCE = ('Unsupported or malformed GitHub arguments. Remove unknown options and use '
            'separate flags with values, for example gh pr list --draft --repo OWNER/REPO.')


def remote_urls(selected=None):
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
    remotes = names.stdout.splitlines()
    if selected is not None:
        if selected not in remotes:
            sys.exit('Use --remote with a configured Git remote name from git remote.')
        remotes = [selected]
    for name in remotes:
        for flags in ((), ('--push',)):
            result = remote('get-url', '--all', *flags, '--', name)
            if result.returncode or not result.stdout.strip():
                raise ValueError
            yield from result.stdout.splitlines()


def context_owner(remote=None):
    if remote is None and os.environ.get('GH_REPO'):
        try:
            return repository(os.environ['GH_REPO']).split('/')[0].lower()
        except ValueError:
            sys.exit('Invalid GH_REPO. Set GH_REPO=OWNER/REPO or unset it.')
    owners = set()
    for url in remote_urls(remote):
        if url.lower().startswith(('https://github.com/', 'git@github.com:', 'ssh://git@github.com/')):
            owners.add(repository(url).split('/')[0].lower())
        elif 'github.com' in url.lower():
            # Do not silently ignore an unfamiliar GitHub transport or userinfo.
            sys.exit('Use a GitHub HTTPS or SSH remote without embedded credentials.')
    if len(owners) != 1:
        if remote is not None:
            sys.exit('Choose a --remote with one GitHub owner for both fetch and push.')
        sys.exit('Cannot select one checkout owner. Set GH_REPO=OWNER/REPO for this command.')
    return owners.pop()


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
    '--ref': ('workflow', 'run'),
    '-r': ('workflow', 'run'),
    '--job': ('run', 'view'),
    '-j': ('run', 'view'),
    '--notes': ('release', 'create'),
    '-n': ('release', 'create'),
    '--notes-file': ('release', 'create'),
    '--target': ('release', 'create'),
    '--add-reviewer': ('pr', 'edit'),
    '--remove-reviewer': ('pr', 'edit'),
}


EDIT_VALUES = {'--add-label', '--remove-label', '--add-assignee', '--remove-assignee'}


def options(args, switches, values, attached):
    """Yield validated (flag, value) pairs. An empty flag is a positional."""
    it = iter(args)
    for arg in it:
        if not arg.startswith('-'):
            yield '', arg
            continue
        flag, equals, value = arg.partition('=')
        if flag in switches and not equals:
            yield flag, None
            continue
        if flag not in values:
            if arg[:2] not in attached or len(arg) <= 2:
                sys.exit('Remove unsupported flags or split combined options, for example --draft -R OWNER/REPO.')
            flag, value = arg[:2], arg[2:]
        elif not equals:
            value = next(it, '')
            if not value or (value.startswith('-') and value != '-'):
                sys.exit('Supply a value for each option. Use --option=value for a value starting with a dash.')
        yield flag, value


# The stack extension has its own grammar. In particular --json is a
# switch, and -s means --short. It does not implement gh's --repo.
STACK_FLAGS = {
    'add': ('-A --all -u --update', '-m --message'),
    'checkout': ('--print-path', ''),
    'init': ('', '-b --base'),
    'modify': ('--abort --continue', ''),
    'unstack': ('--local', ''),
    'view': ('--json -s --short', ''),
    'link': ('--no-atomic --open', '--base --remote'),
    'merge': ('--merge --rebase --squash -y --yes', '--merge-method'),
    'push': ('--no-atomic', '--remote'),
    'rebase': ('--abort --accept-base-change --committer-date-is-author-date --continue '
               '--downstack --no-trunk --preserve-dates --upstack', '--remote'),
    'submit': ('--auto --no-atomic --open', '--remote'),
    'sync': ('--accept-base-change --no-atomic --prune', '--remote'),
    'switch': ('', ''),
    **{name: ('--print-path', '') for name in ('bottom', 'down', 'top', 'trunk', 'up')},
}


def stack_owner(args):
    if not args:
        return context_owner()
    action = args[0]
    if action not in STACK_FLAGS:
        sys.exit('Unknown stack command. Run gh stack --help to choose a supported action.')
    switches, values = STACK_FLAGS[action]
    targets = set()
    remote_owners = set()
    for flag, value in options(args[1:], switches.split(), values.split(), set()):
        if flag == '--remote':
            remote_owners.add(context_owner(value))
        elif not flag and '://' in value:
            if action not in ('checkout', 'link'):
                sys.exit('Use a numeric PR or stack number and set GH_REPO=OWNER/REPO.')
            targets.add(url_repository(value, 'pr').lower())
    if len(targets) > 1:
        sys.exit('Remove conflicting stack URLs. Use PRs from one repository.')
    if targets:
        # gh-stack extracts the PR number but queries the context repository.
        os.environ['GH_REPO'] = targets.pop()
    owner = context_owner()
    if remote_owners - {owner}:
        sys.exit('Remove the conflicting --remote or select a remote matching the stack repository.')
    return owner


def url_repository(value, group):
    url = urlsplit(value)
    if (url.scheme, url.netloc.lower()) != ('https', 'github.com'):
        raise ValueError
    parts = url.path.strip('/').split('/')
    if group == 'repo':
        return repository('/'.join(parts))
    if (group not in ('pr', 'issue') or len(parts) != 4 or
            parts[2] != ('pull' if group == 'pr' else 'issues') or not parts[3].isdigit()):
        sys.exit('Use a full GitHub PR or issue URL, or supply --repo OWNER/REPO and a number.')
    return repository('/'.join(parts[:2]))


def api_owner(args, scoped=True):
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
    if endpoints[0] == 'graphql':
        return context_owner()
    parts = url.path.removeprefix('/').split('/')
    if '..' in parts or '.' in parts or '\\' in url.path or '%' in url.path:
        raise ValueError
    if parts[0] in ('orgs', 'users') and len(parts) > 1:
        return checked_owner(parts[1])
    if parts in (['user'], ['rate_limit']):
        return None
    if parts[0] != 'repos' or len(parts) < 3:
        sys.exit('Use a supported API path such as repos/OWNER/REPO or set GH_REPO=OWNER/REPO and use graphql.')
    # A literal owner takes precedence even when only the repository name
    # is a placeholder. Leave expansion of the name to gh.
    owner = context_owner() if parts[1] in ('{owner}', ':owner') else checked_owner(parts[1])
    if parts[2] not in ('{repo}', ':repo'):
        repository(f'{owner}/{parts[2]}')
    return owner


def command_owner(args):
    if args[0] == 'api':
        return api_owner(args[1:])
    if args[0] == 'stack':
        try:
            return stack_owner(args[1:])
        except ValueError:
            sys.exit('Check the stack arguments with gh stack <command> --help. Set GH_REPO=OWNER/REPO.')
    owners = set()

    def add_repo(value):
        owners.add(repository(value).split('/')[0].lower())

    selectors = {'-R', '--repo', '--org', '-o', '--owner'}
    group = action = None
    positionals = []
    values = VALUES | selectors | SHORT_VALUES.keys() | COMMAND_VALUES.keys() | EDIT_VALUES
    for flag, value in options(args, SWITCHES | {'--generate-notes'}, values, {'-R', '-o'}):
        if flag == '--generate-notes' and (group, action) != ('release', 'create'):
            raise ValueError
        if flag in EDIT_VALUES and (group not in ('issue', 'pr') or action != 'edit'):
            raise ValueError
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
        elif flag:
            # In particular --head other:branch identifies the source only.
            continue
        elif group is None:
            group = value
        elif action is None:
            action = value
        else:
            positionals.append(value)

    if action not in COMMANDS.get(group, '').split():
        sys.exit('Unsupported GitHub command. Use a supported subcommand or gh api repos/OWNER/REPO.')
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
            add_repo(url_repository(value, group))
        elif group == 'repo':
            add_repo(value)
    if listing and not owners:
        return None  # No positional owner lists the authenticated account.
    if group == 'search' and not owners:
        sys.exit('Scope the search with --repo OWNER/REPO or --owner OWNER.')

    if len(owners) > 1:
        sys.exit('Remove conflicting GitHub targets. Use one owner across flags, URLs and positionals.')
    return owners.pop() if owners else context_owner()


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
        elif args[:1] == ['stack'] and args[1:2] in (['--version'], ['-v'], ['alias'], ['feedback']):
            pass  # Local utilities and feedback do not need a repository credential.
        elif args and args[0] not in ('version', '--version', 'help', 'completion', 'extension', 'config', 'alias') and not {'-h', '--help'}.intersection(args):
            try:
                # Preserve legacy default-only command coverage. A named
                # grant always requires an unambiguous, supported invocation.
                if any(tokens):
                    owner = command_owner(args)
                else:
                    if args[0] == 'api':
                        api_owner(args[1:], scoped=False)
                    owner = None
            except (ValueError, OSError, subprocess.TimeoutExpired):
                sys.exit(GUIDANCE)
            token = tokens.get(owner, tokens.get(''))
            if not token and owner:
                sys.exit('No matching GitHub credential. Add the target owner in Setup.')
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
