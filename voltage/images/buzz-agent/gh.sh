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


def git_owner(stream, *, default_only=False):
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
    if default_only:
        return ''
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


def git(*args):
    return subprocess.run(['git', *args], capture_output=True, text=True,
                          timeout=5, env=dict(os.environ, LC_ALL='C'))


def remote_names():
    names = git('remote')
    if names.returncode:
        if 'not a git repository' in names.stderr:
            return []
        raise ValueError
    return names.stdout.splitlines()


def remote_owners(name, *, fetch_only=False):
    # Avoid filter annotations from "remote -v" on partial clones.
    owners = set()
    directions = ((),) if fetch_only else ((), ('--push',))
    for flags in directions:
        urls = git('remote', 'get-url', '--all', *flags, '--', name)
        if urls.returncode or not urls.stdout.strip():
            raise ValueError
        for url in urls.stdout.splitlines():
            if url.lower().startswith(('https://github.com/', 'git@github.com:', 'ssh://git@github.com/')):
                owners.add(repository(url).split('/')[0].lower())
            elif 'github.com' in url.lower():
                sys.exit('Use a GitHub HTTPS or SSH remote without embedded credentials.')
    return owners


def resolved_owner(names):
    # gh repo set-default stores either "base" on the selected remote
    # or a separate base repository. Never change GH_REPO to emulate it:
    # pr create needs the original checkout for branch discovery.
    selected = []
    for name in names:
        result = git('config', '--get-all', f'remote.{name}.gh-resolved')
        if result.returncode == 1:
            continue
        if result.returncode:
            raise ValueError
        selected.extend((name, value) for value in result.stdout.splitlines())
    if not selected:
        return None
    if len(selected) == 1:
        name, value = selected[0]
        owners = remote_owners(name, fetch_only=True)
        if len(owners) == 1:
            if value == 'base':
                return owners.pop()
            target = value.removeprefix('github.com/')
            if REPO.fullmatch(target) and '..' not in target:
                return target.split('/')[0].lower()
    sys.exit('Ambiguous GitHub default. Keep only one remote.<name>.gh-resolved set to base or OWNER/REPO.')


def context_owner(remote=None, *, checkout_only=False, use_default=True):
    if remote is None and not checkout_only and os.environ.get('GH_REPO'):
        try:
            return repository(os.environ['GH_REPO']).split('/')[0].lower()
        except ValueError:
            sys.exit('Invalid GH_REPO. Set GH_REPO=OWNER/REPO or unset it.')
    names = remote_names()
    if remote is not None:
        if remote not in names:
            sys.exit('Use --remote with a configured Git remote name from git remote.')
        names = [remote]
    elif use_default:
        owner = resolved_owner(names)
        if owner:
            return owner
    owners = set()
    for name in names:
        owners.update(remote_owners(name))
    if len(owners) != 1:
        if remote is not None:
            sys.exit('Choose a --remote with one GitHub owner for both fetch and push.')
        if checkout_only:
            sys.exit('Choose the repository explicitly with gh repo view OWNER/REPO.')
        sys.exit('Cannot select one checkout owner. Set GH_REPO=OWNER/REPO for this command.')
    return owners.pop()


def checked_owner(value):
    if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9-]{0,38}', value):
        raise ValueError
    return value.lower()


# Checked against installed gh help by test-gh-flags.py. Each pair lists
# switches first, then options that consume a value. Even long flags such
# as --comment, --comments and --json change arity across commands.
COMMAND_FLAGS = {
    'api': (
        '-i --include --paginate --silent --verbose --help',
        '--cache -F --field -H --header --hostname --input -q --jq -X --method '
        '-p --preview -f --raw-field -t --template',
    ),
    'pr checks': ('--fail-fast --required --watch -w --web --help', '-i --interval -R --repo'),
    'pr checkout': ('--detach -f --force --recurse-submodules --help', '-b --branch -R --repo'),
    'pr close': ('-d --delete-branch --help', '-c --comment -R --repo'),
    'pr comment': ('--edit-last -e --editor -w --web --help', '-b --body -F --body-file -R --repo'),
    'pr create': (
        '-d --draft --dry-run -f --fill --fill-first --fill-verbose --no-maintainer-edit -w --web --help',
        '-a --assignee -B --base -b --body -F --body-file -H --head -l --label -m --milestone -p --project '
        '--recover -r --reviewer -T --template -t --title -R --repo',
    ),
    'pr diff': ('--name-only --patch -w --web --help', '--color -R --repo'),
    'pr edit': (
        '--help',
        '--add-assignee --add-label --add-project --add-reviewer -B --base -b --body -F --body-file -m '
        '--milestone --remove-assignee --remove-label --remove-project --remove-reviewer -t --title -R '
        '--repo',
    ),
    'pr list': (
        '-d --draft -w --web --help',
        '--app -a --assignee -A --author -B --base -H --head -q --jq --json -l --label -L --limit -S '
        '--search -s --state -t --template -R --repo',
    ),
    'pr merge': (
        '--admin --auto -d --delete-branch --disable-auto -m --merge -r --rebase -s --squash --help',
        '-A --author-email -b --body -F --body-file --match-head-commit -t --subject -R --repo',
    ),
    'pr ready': ('--undo --help', '-R --repo'),
    'pr reopen': ('--help', '-c --comment -R --repo'),
    'pr review': ('-a --approve -c --comment -r --request-changes --help', '-b --body -F --body-file -R --repo'),
    'pr status': ('-c --conflict-status --help', '-q --jq --json -t --template -R --repo'),
    'pr view': ('-c --comments -w --web --help', '-q --jq --json -t --template -R --repo'),
    'issue close': ('--help', '-c --comment -r --reason -R --repo'),
    'issue comment': ('--edit-last -e --editor -w --web --help', '-b --body -F --body-file -R --repo'),
    'issue create': (
        '-w --web --help',
        '-a --assignee -b --body -F --body-file -l --label -m --milestone -p --project --recover -T '
        '--template -t --title -R --repo',
    ),
    'issue delete': ('--yes --help', '-R --repo'),
    'issue edit': (
        '--help',
        '--add-assignee --add-label --add-project -b --body -F --body-file -m --milestone --remove-assignee '
        '--remove-label --remove-project -t --title -R --repo',
    ),
    'issue list': (
        '-w --web --help',
        '--app -a --assignee -A --author -q --jq --json -l --label -L --limit --mention -m --milestone -S '
        '--search -s --state -t --template -R --repo',
    ),
    'issue lock': ('--help', '-r --reason -R --repo'),
    'issue pin': ('--help', '-R --repo'),
    'issue reopen': ('--help', '-c --comment -R --repo'),
    'issue status': ('--help', '-q --jq --json -t --template -R --repo'),
    'issue unlock': ('--help', '-R --repo'),
    'issue unpin': ('--help', '-R --repo'),
    'issue view': ('-c --comments -w --web --help', '-q --jq --json -t --template -R --repo'),
    'repo clone': ('--help', '-u --upstream-remote-name'),
    'repo list': (
        '--archived --fork --no-archived --source --help',
        '-q --jq --json -l --language -L --limit -t --template --topic --visibility',
    ),
    'repo ls': (
        '--archived --fork --no-archived --source --help',
        '-q --jq --json -l --language -L --limit -t --template --topic --visibility',
    ),
    'repo view': ('-w --web --help', '-b --branch -q --jq --json -t --template'),
    'run cancel': ('--help', '-R --repo'),
    'run delete': ('--help', '-R --repo'),
    'run download': ('--help', '-D --dir -n --name -p --pattern -R --repo'),
    'run list': (
        '--help',
        '-b --branch -c --commit --created -e --event -q --jq --json -L --limit -s --status -t --template -u '
        '--user -w --workflow -R --repo',
    ),
    'run rerun': ('-d --debug --failed --help', '-j --job -R --repo'),
    'run view': (
        '--exit-status --log --log-failed -v --verbose -w --web --help',
        '-a --attempt -j --job -q --jq --json -t --template -R --repo',
    ),
    'run watch': ('--exit-status --help', '-i --interval -R --repo'),
    'workflow disable': ('--help', '-R --repo'),
    'workflow enable': ('--help', '-R --repo'),
    'workflow list': ('-a --all --help', '-q --jq --json -L --limit -t --template -R --repo'),
    'workflow run': ('--json --help', '-F --field -f --raw-field -r --ref -R --repo'),
    'workflow view': ('-w --web -y --yaml --help', '-r --ref -R --repo'),
    'release create': (
        '-d --draft --generate-notes --latest --notes-from-tag -p --prerelease --verify-tag --help',
        '--discussion-category -n --notes -F --notes-file --notes-start-tag --target -t --title -R --repo',
    ),
    'release delete': ('--cleanup-tag -y --yes --help', '-R --repo'),
    'release download': (
        '--clobber --skip-existing --help',
        '-A --archive -D --dir -O --output -p --pattern -R --repo',
    ),
    'release edit': (
        '--draft --latest --prerelease --verify-tag --help',
        '--discussion-category -n --notes -F --notes-file --tag --target -t --title -R --repo',
    ),
    'release list': (
        '--exclude-drafts --exclude-pre-releases --help',
        '-q --jq --json -L --limit -O --order -t --template -R --repo',
    ),
    'release upload': ('--clobber --help', '-R --repo'),
    'release view': ('-w --web --help', '-q --jq --json -t --template -R --repo'),
    'label create': ('-f --force --help', '-c --color -d --description -R --repo'),
    'label delete': ('--yes --help', '-R --repo'),
    'label edit': ('--help', '-c --color -d --description -n --name -R --repo'),
    'label list': (
        '-w --web --help',
        '-q --jq --json -L --limit --order -S --search --sort -t --template -R --repo',
    ),
    'secret delete': ('-u --user --help', '-a --app -e --env -o --org -R --repo'),
    'secret list': ('-u --user --help', '-a --app -e --env -q --jq --json -o --org -t --template -R --repo'),
    'secret set': (
        '--no-store -u --user --help',
        '-a --app -b --body -e --env -f --env-file -o --org -r --repos -v --visibility -R --repo',
    ),
    'variable delete': ('--help', '-e --env -o --org -R --repo'),
    'variable list': ('--help', '-e --env -q --jq --json -o --org -t --template -R --repo'),
    'variable set': ('--help', '-b --body -e --env -f --env-file -o --org -r --repos -v --visibility -R --repo'),
    'cache delete': ('-a --all --help', '-R --repo'),
    'cache list': (
        '--help',
        '-q --jq --json -k --key -L --limit -O --order -r --ref -S --sort -t --template -R --repo',
    ),
    'ruleset check': ('--default -w --web --help', '-R --repo'),
    'ruleset list': ('-p --parents -w --web --help', '-L --limit -o --org -R --repo'),
    'ruleset view': ('-p --parents -w --web --help', '-o --org -R --repo'),
    'search code': (
        '-w --web --help',
        '--extension --filename -q --jq --json --language -L --limit --match --owner -R --repo --size -t '
        '--template',
    ),
    'search commits': (
        '--merge -w --web --help',
        '--author --author-date --author-email --author-name --committer --committer-date --committer-email '
        '--committer-name --hash -q --jq --json -L --limit --order --owner --parent -R --repo --sort -t '
        '--template --tree --visibility',
    ),
    'search issues': (
        '--archived --include-prs --locked --no-assignee --no-label --no-milestone --no-project -w --web '
        '--help',
        '--app --assignee --author --closed --commenter --comments --created --interactions --involves -q '
        '--jq --json --label --language -L --limit --match --mentions --milestone --order --owner --project '
        '--reactions -R --repo --sort --state --team-mentions -t --template --updated --visibility',
    ),
    'search prs': (
        '--archived --draft --locked --merged --no-assignee --no-label --no-milestone --no-project -w --web '
        '--help',
        '--app --assignee --author -B --base --checks --closed --commenter --comments --created -H --head '
        '--interactions --involves -q --jq --json --label --language -L --limit --match --mentions '
        '--merged-at --milestone --order --owner --project --reactions -R --repo --review --review-requested '
        '--reviewed-by --sort --state --team-mentions -t --template --updated --visibility',
    ),
    'search repos': (
        '--archived -w --web --help',
        '--created --followers --forks --good-first-issues --help-wanted-issues --include-forks -q --jq '
        '--json --language --license -L --limit --match --number-topics --order --owner --size --sort '
        '--stars -t --template --topic --updated --visibility',
    ),
}


def options(args, switches, values):
    """Yield validated (flag, value) pairs. An empty flag is a positional."""
    attached = {flag for flag in values if len(flag) == 2}
    it = iter(args)
    for arg in it:
        if not arg.startswith('-'):
            yield '', arg
            continue
        flag, equals, value = arg.partition('=')
        if flag in switches and (not equals or value.lower() in ('true', 'false', '1', '0')):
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
    'add': ('-A --all -h --help -u --update', '-m --message'),
    'checkout': ('-h --help --print-path', ''),
    'init': ('-h --help', '-b --base'),
    'modify': ('--abort --continue -h --help', ''),
    'unstack': ('-h --help --local', ''),
    'view': ('-h --help --json -s --short', ''),
    'link': ('-h --help --no-atomic --open', '--base --remote'),
    'merge': ('-h --help --merge --rebase --squash -y --yes', '--merge-method'),
    'push': ('-h --help --no-atomic', '--remote'),
    'rebase': (
        '--abort --accept-base-change --committer-date-is-author-date --continue --downstack -h --help '
        '--no-trunk --preserve-dates --upstack',
        '--remote',
    ),
    'submit': ('--auto -h --help --no-atomic --open', '--remote'),
    'sync': ('--accept-base-change -h --help --no-atomic --prune', '--remote'),
    'switch': ('-h --help', ''),
    'bottom': ('-h --help --print-path', ''),
    'down': ('-h --help --print-path', ''),
    'top': ('-h --help --print-path', ''),
    'trunk': ('-h --help --print-path', ''),
    'up': ('-h --help --print-path', ''),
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
    for flag, value in options(args[1:], switches.split(), values.split()):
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
    switches, values = (set(flags.split()) for flags in COMMAND_FLAGS['api'])
    # Keep the established -iX GET syntax. -i is a switch, so the
    # following value-taking short option consumes the next argument.
    values.update({'-i' + flag[1] for flag in values if len(flag) == 2})
    endpoints = []
    for flag, value in options(args, switches, values):
        if not flag:
            endpoints.append(value)
        if flag == '--hostname' and value != 'github.com':
            raise ValueError
    if len(endpoints) != 1:
        raise ValueError
    url = urlsplit(endpoints[0])
    hosts = {'api.github.com', 'uploads.github.com'}
    if not scoped:
        hosts.add('github.com')
    if (url.scheme or url.netloc) and (url.scheme != 'https' or url.netloc.lower() not in hosts):
        sys.exit('Use HTTPS on api.github.com or uploads.github.com for GitHub API requests.')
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

    # A leading repository flag can precede the group or the action.
    # Resolve the command path before interpreting any local options.
    path = []
    index = 0
    while len(path) < 2 and index < len(args):
        arg = args[index]
        index += 1
        if arg in ('-R', '--repo'):
            if index >= len(args):
                raise ValueError
            add_repo(args[index])
            index += 1
        elif arg.startswith(('-R', '--repo=')):
            add_repo(arg[2:].removeprefix('=') if arg.startswith('-R') else arg.partition('=')[2])
        elif arg.startswith('-'):
            raise ValueError
        else:
            path.append(arg)
    command = ' '.join(path)
    if len(path) != 2 or command not in COMMAND_FLAGS:
        sys.exit('Unsupported GitHub command. Use a supported subcommand or gh api repos/OWNER/REPO.')
    group, action = path
    switches, values = COMMAND_FLAGS[command]
    if owners and '--repo' not in values.split():
        sys.exit('This command does not accept --repo. Use its repository argument instead.')
    arguments = args[index:]
    if command == 'repo clone' and '--' in arguments:
        arguments = arguments[:arguments.index('--')]
    positionals = []
    for flag, value in options(arguments, switches.split(), values.split()):
        if flag in ('-R', '--repo'):
            for item in value.split(','):
                add_repo(item)
        elif flag in ('--org', '-o', '--owner'):
            for item in value.split(','):
                owners.add(checked_owner(item))
        elif not flag:
            positionals.append(value)
    if command in ('secret list', 'variable list') and positionals:
        sys.exit('Use --org OWNER or --repo OWNER/REPO instead of a positional target.')
    if command == 'repo clone':
        if len(positionals) not in (1, 2):
            sys.exit('Use gh repo clone OWNER/REPO [DIRECTORY] [-- GIT_FLAGS].')
        positionals = positionals[:1]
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
    if owners:
        return owners.pop()
    # Bare repo view ignores GH_REPO. Secrets and variables operate on
    # the current remote rather than gh's resolved pull request base.
    return context_owner(checkout_only=command == 'repo view', use_default=group not in ('secret', 'variable'))


def main(args):
    home = Path(os.environ['HOME'])
    file = home / '.config/buzz-agent/github-token'
    if file.is_file():
        raw = file.read_text().strip()
        tokens = json.loads(raw) if raw.startswith('{') else {'': raw}
        default_only = not any(tokens)
        if args[:2] == ['auth', 'git-credential']:
            if args[2:] == ['get']:
                owner = git_owner(sys.stdin, default_only=default_only)
                token = tokens.get(owner, tokens.get('')) if owner is not None else None
                if token:
                    if default_only:
                        sys.stdout.write('protocol=https\nhost=github.com\n')
                    sys.stdout.write(f'username=x-access-token\npassword={token}\n\n')
            return
        os.environ.pop('GH_TOKEN', None)
        os.environ.pop('GITHUB_TOKEN', None)
        # Only allowlisted status arguments may receive the legacy default.
        if args[:1] == ['auth']:
            if args[1:2] == ['token'] or any(
                arg.partition('=')[0] == '--show-token' or
                (arg.startswith('-') and not arg.startswith('--') and 't' in arg.split('=')[0])
                for arg in args[1:]
            ):
                sys.exit('Enrolled GitHub credentials are write-only')
            if (default_only and tokens.get('') and args[1:2] == ['status']
                    and args[2:] in ([], ['-h', 'github.com'], ['--hostname', 'github.com'],
                                     ['--hostname=github.com'])):
                os.environ['GH_TOKEN'] = tokens['']
        elif default_only and args[:1] in (['extension'], ['alias'], ['config']):
            if tokens.get(''):
                os.environ['GH_TOKEN'] = tokens['']
        elif args[:1] == ['stack'] and args[1:2] in (['--version'], ['-v'], ['alias'], ['feedback']):
            pass  # Local utilities and feedback do not need a repository credential.
        elif args and args[0] not in ('version', '--version', 'help', 'completion', 'extension', 'config', 'alias') and not {'-h', '--help'}.intersection(args):
            try:
                # Preserve legacy default-only command coverage. A named
                # grant always requires an unambiguous, supported invocation.
                if not default_only:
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
