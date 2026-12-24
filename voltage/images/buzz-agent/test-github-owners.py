"""Offline Git credential protocol and GitHub REST selection checks."""
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
from unittest.mock import patch

helper = Path(__file__).with_name('gh.sh').resolve()
wrapper = runpy.run_path(str(helper))
tokens = {'example-org': 'team-fixture', 'example-user': 'personal-fixture'}
with tempfile.TemporaryDirectory() as home:
    env = {'HOME': home, 'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1', 'GIT_TERMINAL_PROMPT': '0'}
    file = Path(home) / '.config/buzz-agent/github-token'
    file.parent.mkdir(parents=True)

    def check(path, expected=None):
        result = subprocess.run(['git', '-c', 'credential.useHttpPath=true', '-c',
                                 f'credential.helper=!python3 -I {helper} auth git-credential',
                                 'credential', 'fill'], input=f'url=https://github.com/{path}\n\n',
                                env=env, text=True, capture_output=True, timeout=5)
        assert (result.returncode == 0) == bool(expected)
        assert ('password=' + expected in result.stdout) if expected else not result.stdout

    file.write_text('legacy-fixture')
    check('Example-Org/project.git', 'legacy-fixture')
    file.write_text(json.dumps(tokens))
    check('Example-Org/project.git', tokens['example-org'])
    check('example-user/project', tokens['example-user'])
    check('other/project')
    file.write_text(json.dumps(tokens | {'': 'legacy-fixture'}))
    check('other/project', 'legacy-fixture')
    for endpoint, expected in [('repos/Example-Org/project/issues', 'team-fixture'),
                               ('https://api.github.com/repos/example-user/project', 'personal-fixture'),
                               ('/repos/other/project', 'legacy-fixture')]:
        with patch.dict(os.environ, env, clear=True), patch('os.execv'):
            wrapper['main'](['api', '-X', 'GET', endpoint])
            assert os.environ['GH_TOKEN'] == expected
assert wrapper['git_owner'](io.StringIO('protocol=https\nhost=github.com\n\n')) is None


def invoke(args, expected=None, *, refuse=False, **settings):
    with patch.dict(os.environ, env | settings, clear=True), patch('os.execv') as execute:
        try:
            wrapper['main'](args)
        except SystemExit:
            assert refuse
            execute.assert_not_called()
            return
        assert not refuse
        execute.assert_called_once_with('/usr/bin/gh', ['gh', *args])
        assert os.environ.get('GH_TOKEN') == expected
        assert 'GITHUB_TOKEN' not in os.environ


with tempfile.TemporaryDirectory() as home:
    env = {'HOME': home, 'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1'}
    file = Path(home) / '.config/buzz-agent/github-token'
    file.parent.mkdir(parents=True)
    previous = os.getcwd()
    os.chdir(home)
    try:
        def git(*args):
            subprocess.run(['git', *args], env=env, capture_output=True, check=True, timeout=5)

        git('init', '-q')
        git('remote', 'add', 'origin', 'https://github.com/Example-Org/project.git')
        for default in [{}, {'': 'legacy-fixture'}]:
            file.write_text(json.dumps(tokens | default))
            for args in [
                ['pr', 'view', 'https://github.com/example-user/proj/pull/1', '-R', 'example-org/p'],
                ['issue', 'view', '--repo=example-org/p', 'https://github.com/example-user/proj/issues/2'],
                ['repo', 'view', 'example-user/proj', '-Rexample-org/p'],
                ['pr', 'list', '-R', 'example-org/p', '--repo', 'example-user/proj'],
            ]:
                invoke(args, refuse=True)
            for args in [
                ['pr', 'create', '--fill'], ['pr', 'create'], ['stack'],
                ['api', 'repos/{owner}/{repo}/pulls'],
                ['api', '-iX', 'GET', 'repos/example-org/p'],
                ['api', '-H', 'Accept: application/json', '/repos/EXAMPLE-ORG/p/issues'],
            ]:
                invoke(args, 'team-fixture')
            for args in [
                ['--repo=example-user/p', 'pr', 'list'], ['-Rexample-user/p', 'pr', 'list'],
                ['pr', 'list', '--repo=Example-User/p'], ['pr', 'list', '-Rexample-user/p'],
                ['pr', 'list', '--repo', 'example-user/p'], ['repo', 'view', 'example-user/p'],
                ['pr', 'view', 'https://github.com/example-user/p/pull/1'],
                ['issue', 'view', 'https://github.com/example-user/p/issues/1', '-R', 'Example-User/p'],
                ['api', '-iX', 'GET', 'repos/example-user/p'],
            ]:
                invoke(args, 'personal-fixture')
            invoke(['pr', 'create'], 'personal-fixture', GH_REPO='Example-User/p')
            invoke(['api', 'repos/{owner}/{repo}/pulls'], 'personal-fixture', GH_REPO='Example-User/p')
            for args in [
                ['repo', 'list', 'example-user'], ['repo', 'ls', '--limit', '2', 'Example-User'],
                ['search', 'prs', '--repo', 'example-user/p'],
                ['search', 'repos', '--owner=Example-User'],
                ['search', 'issues', 'open repo:example-user/p'],
                ['search', 'code', '-Rexample-user/p', '--repo=example-user/q'],
                ['api', 'orgs/example-user/repos'],
            ]:
                invoke(args, 'personal-fixture', GH_REPO='example-org/p')
            for args in [
                ['search', 'prs', '--repo', 'example-user/p', '--owner', 'example-org'],
                ['search', 'prs', '--repo=example-user/p,example-org/q'],
                ['search', 'prs', 'repo:example-org/p', '-Rexample-user/p'],
                ['search', 'prs', '--repo', 'invalid'], ['search', 'prs', 'unscoped'],
                ['repo', 'list', 'example-user', 'example-org'], ['repo', 'list', 'invalid/owner'],
                ['api', 'https://other.invalid/repos/example-org/project'],
                ['api', '--hostname=other.invalid', 'repos/example-org/project'],
                ['auth', 'token'], ['auth', 'status', '-t'], ['auth', 'status', '--show-token=true'],
                ['auth', 'status', '--show-token'],
            ]:
                invoke(args, refuse=True)
            invoke(['auth', 'status'], GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
            invoke(['--version'], GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
            invoke(['pr', '--help'])
            invoke(['pr', 'list', '-R', 'unknown/p'], default.get(''), refuse=not default)
        git('remote', 'remove', 'origin')
        invoke(['pr', 'create'], refuse=True)
        invoke(['api', 'repos/{owner}/{repo}/pulls'], refuse=True)
        git('remote', 'add', 'origin', 'git@github.com:Example-User/p.git')
        invoke(['stack'], 'personal-fixture')
        git('remote', 'add', 'upstream', 'https://github.com/example-org/p.git')
        invoke(['pr', 'create'], refuse=True)
        invoke(['pr', 'create', '-R', 'example-user/p'], 'personal-fixture')
        invoke(['pr', 'create'], 'team-fixture', GH_REPO='example-org/p')
    finally:
        os.chdir(previous)
