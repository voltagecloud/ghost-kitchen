"""Compare the selected grant with actual requests from the installed gh and gh-stack."""
import json
import os
from pathlib import Path
import re
import runpy
import shlex
import subprocess
import sys
import tempfile
from unittest.mock import patch
from urllib.parse import unquote

# The image runs this with --network none. Also block HTTPS on loopback and
# disable Git network transports. Never emit the captured request traces.
wrapper = runpy.run_path(str(Path(sys.argv[1] if len(sys.argv) > 1 else '/usr/local/bin/gh').resolve()))
grants = {'example-org': 'first-fixture', 'example-user': 'second-fixture'}
checked = refused = 0


def git(*args):
    subprocess.run(['git', *args], env=env, check=True, capture_output=True, timeout=5)


def check(command, expected, override=None):
    global checked, refused
    settings = dict(env)
    if override:
        settings['GH_REPO'] = override
    with patch.dict(os.environ, settings, clear=True), patch('os.execv') as dispatch:
        try:
            wrapper['main'](shlex.split(command))
        except SystemExit:
            assert expected is None, command
            dispatch.assert_not_called()
            assert 'GH_TOKEN' not in os.environ and 'GITHUB_TOKEN' not in os.environ
            refused += 1
            return
        assert expected is not None, command
        dispatch.assert_called_once()
        executable, args = dispatch.call_args.args
        assert executable == '/usr/bin/gh'
        assert os.environ.get('GH_TOKEN') == grants[expected], command
        if command.startswith('pr create'):
            assert os.environ.get('GH_REPO') == override
        result = subprocess.run([executable, *args[1:]], capture_output=True, text=True,
                                timeout=10, stdin=subprocess.DEVNULL)
    owners = set()
    for line in result.stderr.splitlines():
        if 'GraphQL variables:' in line:
            variables = json.loads(line.partition('GraphQL variables:')[2])
            if 'owner' in variables:
                owners.add(variables['owner'].lower())
        if line.startswith(('> GET ', '> POST ', '> PUT ', '> DELETE ', '> PATCH ')):
            owners.update(re.findall(r'(?:/(?:repos|orgs|users)/|(?:repo|user|org):)([\w-]+)', unquote(line)))
    assert result.returncode and owners == {expected}, command
    checked += 1


with tempfile.TemporaryDirectory() as home:
    env = dict(HOME=home, PATH='/usr/bin:/bin', GIT_CONFIG_NOSYSTEM='1', GIT_ALLOW_PROTOCOL='file',
               GH_DEBUG='api', GH_PROMPT_DISABLED='1', GH_NO_UPDATE_NOTIFIER='1', GH_NO_EXTENSION_UPDATE_NOTIFIER='1',
               HTTPS_PROXY='http://127.0.0.1:1', HTTP_PROXY='http://127.0.0.1:1')
    file = Path(home) / '.config/buzz-agent/github-token'
    file.parent.mkdir(parents=True)
    file.write_text(json.dumps(grants))
    os.chdir(home)
    git('init', '-q')
    git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
        'commit', '--allow-empty', '-qm', 'fixture')
    git('switch', '-c', 'feature')
    git('remote', 'add', 'origin', 'https://github.com/example-org/current.git')
    implicit = [
        'pr list', 'pr view 1', 'pr create --fill', 'issue list', 'repo view', 'run list',
        'workflow list', 'release list', 'label list', 'secret list', 'variable list', 'cache list',
        'ruleset list', 'api repos/{owner}/{repo}/issues',
        'api -X PUT repos/{owner}/{repo}/pulls/1/update-branch -f expected_head_sha=0123456789abcdef0123456789abcdef01234567',
        'api graphql -F owner={owner} -f query={viewer{login}}',
        'stack checkout 1', 'stack link 1 2', 'stack merge 1 --squash --yes',
    ]
    explicit = [
        'pr list -R example-user/p', 'pr list --repo=example-user/p',
        'pr view https://github.com/example-user/p/pull/1',
        'issue view https://github.com/example-user/p/issues/1',
        'repo view example-user/p', 'repo list example-user',
        'repo clone example-user/p work/p', 'repo clone example-user/p -- --depth=1',
        'secret list --org example-user', 'secret list -o example-user',
        'search repos --owner example-user', 'search prs --repo example-user/p',
        'api https://uploads.github.com/repos/example-user/p/releases/1/assets',
        'pr list -L5 --repo example-user/p', 'api repos/example-user/p/pulls',
        'api -X PUT repos/example-user/p/pulls/1/update-branch -f expected_head_sha=0123456789abcdef0123456789abcdef01234567',
        'api https://api.github.com/repos/example-user/p',
        'stack checkout https://github.com/example-user/p/pull/1',
    ] + [command + ' -R example-user/p' for command in
         ['run list', 'workflow list', 'release list', 'label list', 'variable list', 'cache list', 'ruleset list']]
    check('search repos --owner example-user', 'example-user')
    check('search repos --owner example-user', 'example-user', 'example-org/current')
    for command in implicit:
        check(command, 'example-org')
        check(command, 'example-org' if command == 'repo view' else 'example-user', 'example-user/p')
    for group, kind in [('issue', 'issues'), ('pr', 'pull')]:
        for action in ['close', 'reopen']:
            check(f'{group} {action} 1 --comment https://github.com/example-user/p/{kind}/2', 'example-org')
    for command in ['pr review 1 -a', 'pr review 1 --comment -b demo', 'pr checks 1 --required',
                    'run rerun 1 --failed']:
        check(command, 'example-org')

    git('config', 'remote.origin.gh-resolved', 'example-user/p')
    for command in implicit:
        # These groups query the current remote directly in gh 2.46.
        check(command, 'example-org' if command in ('secret list', 'variable list') else 'example-user')
        check(command, 'example-user' if command == 'repo view' else 'example-org', 'example-org/current')
    check('search repos --owner example-org', 'example-org')
    git('config', '--unset', 'remote.origin.gh-resolved')
    git('remote', 'add', 'upstream', 'https://github.com/example-user/p.git')
    for command in implicit:
        check(command, None)
        check(command, None if command == 'repo view' else 'example-org', 'example-org/current')
    check('search repos --owner example-user', 'example-user')
    git('config', 'remote.origin.gh-resolved', 'base')
    for command in implicit:
        check(command, None if command in ('secret list', 'variable list') else 'example-org')
    for command in explicit:
        check(command, 'example-user', 'example-org/current')
    check('search repos --owner example-user', 'example-user')
    git('config', 'remote.upstream.gh-resolved', 'base')
    check('pr list', None)
    check('repo view', None)
    git('config', '--unset', 'remote.origin.gh-resolved')
    check('pr list', 'example-user')
    git('config', 'remote.upstream.gh-resolved', 'invalid')
    check('pr list', None)
    print(f'PASS: {checked} selected owners matched installed CLI requests, {refused} refusals')
