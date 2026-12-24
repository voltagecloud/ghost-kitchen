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
assert wrapper['git_owner'](io.StringIO('protocol=https\nhost=github.com\n\n')) is None


def invoke(args, expected=None, *, refuse=False, **settings):
    if refuse:
        settings.update(GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
    with patch.dict(os.environ, env | settings, clear=True), patch('os.execv') as execute:
        try:
            wrapper['main'](args)
        except SystemExit as error:
            assert refuse
            execute.assert_not_called()
            assert 'GH_TOKEN' not in os.environ and 'GITHUB_TOKEN' not in os.environ
            if args[0] != 'auth':
                assert '--repo' in str(error)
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
            return subprocess.run(['git', *args], env=env, capture_output=True, check=True, timeout=5).stdout

        git('init', '-q')
        # A partial clone annotates the fetch line in Git's human-readable
        # remote listing. Keep the actual filter and replace only the URL.
        Path('sample').write_text('fixture')
        git('add', 'sample')
        git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
            'commit', '-qm', 'fixture')
        git('config', 'uploadpack.allowFilter', 'true')
        git('clone', '--filter=blob:none', '--no-checkout', Path(home).as_uri(), 'filtered')
        os.chdir('filtered')
        assert git('config', '--get', 'remote.origin.partialclonefilter').strip() == b'blob:none'
        git('remote', 'set-url', 'origin', 'https://github.com/Example-Org/project.git')
        file.write_text(json.dumps(tokens))
        invoke(['pr', 'create', '--fill'], 'team-fixture')
        invoke(['api', 'repos/{owner}/{repo}/pulls'], 'team-fixture')
        git('remote', 'set-url', '--add', '--push', 'origin', 'git@github.com:example-org/project.git')
        git('remote', 'set-url', '--add', '--push', 'origin', 'git@github.com:example-user/project.git')
        invoke(['pr', 'create', '--fill'], refuse=True)
        invoke(['api', 'repos/{owner}/{repo}/pulls'], refuse=True)
        os.chdir(home)

        file.write_text('legacy-fixture')
        invoke(['pr', 'create'], 'legacy-fixture')
        invoke(['auth', 'status', '-t'], refuse=True)
        invoke(['api', '--hostname', 'other.invalid', 'repos/example-user/r'], refuse=True)
        invoke(['api', 'https://other.invalid/repos/example-user/r'], refuse=True)
        for default in [{}, {'': 'legacy-fixture'}]:
            git('remote', 'add', 'origin', 'https://github.com/Example-Org/project.git')
            file.write_text(json.dumps(tokens | default))
            for args in [
                ['pr', 'list', '-dR', 'example-user/r'],
                ['pr', 'merge', '-s', 'https://github.com/example-user/r/pull/1'],
                ['pr', 'view', 'example-user/r'],
                ['pr', 'list', '--unsupported', 'example-org'],
                ['secret', 'list', '--org', 'example-org', '--repo', 'example-user/p'],
                ['pr', 'list', '-dRexample-org/r'],
                ['secret', 'list', '-ao', 'example-org'],
                ['secret', 'list', '--org', 'example-user'],
                ['secret', 'list', '--organization=example-org'],
                ['pr', 'list', '--owner', 'example-org'],
                ['pr', 'unknown', '--repo', 'example-org/p'],
                ['unknown', 'view', '-R', 'example-org/p'],
                ['api', 'repos/example-user/p'], ['api', '--owner', 'example-org', 'repos/example-org/p'],
                ['pr', 'list', '--draft', '-R', 'example-user/r'],
                ['pr', 'view', 'https://github.com/example-user/project/pull/1'],
                ['repo', 'view', 'example-user/p'],
                ['pr', 'create', '--head', 'example-user:branch'],
            ]:
                invoke(args, refuse=True, GH_REPO='example-org/r')
            invoke(['pr', 'create'], refuse=True, GH_REPO='example-user/r')
            invoke(['pr', 'create', '-H', 'feature/example', '-t', 'Example', '--fill'], 'team-fixture')
            invoke(['pr', 'list', '-s', 'open'], 'team-fixture')
            invoke(['pr', 'list', '--draft', '-R', 'example-org/r'], 'team-fixture')
            invoke(['pr', 'create', '--title', 'Example', '--body-file', 'body.md'], 'team-fixture')
            invoke(['secret', 'list', '--org', 'Example-Org'], 'team-fixture')
            invoke(['api', 'https://api.github.com/repos/Example-Org/p'], 'team-fixture')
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
            git('remote', 'remove', 'origin')
            for command, option, value in [
                (['workflow', 'run'], '-f', 'target=test'),
                (['workflow', 'run'], '--raw-field', 'target=test'),
                (['release', 'download'], '-p', '*.zip'),
                (['release', 'download'], '--pattern', '*.zip'),
            ]:
                args = command + ['-R', 'example-user/r', option, value]
                invoke(args, 'personal-fixture')
                invoke(args[:-2] + [option + '=' + value], 'personal-fixture')
                invoke(args, refuse=True, GH_REPO='example-org/p')
                invoke(args + ['-R', 'example-org/p'], refuse=True)
                invoke(args[:-1] + ['--repo', 'example-org/p'], refuse=True)
                invoke(['pr', 'list', *args[2:]], refuse=True)
            for args in [
                ['secret', 'list', '--org', 'Example-User'],
                ['secret', 'list', '-o', 'example-user'],
                ['secret', 'list', '--org=example-user'],
                ['variable', 'list', '-oexample-user'],
                ['search', 'repos', '--owner', 'example-user'],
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
                invoke(args, 'personal-fixture', GH_REPO='example-user/p')
                invoke(args, refuse=True, GH_REPO='example-org/p')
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
            invoke(['secret', 'list', '--org', 'example-user'], refuse=True, GH_REPO='example-org/p')
            invoke(['api', '/repos/other/project'], default.get(''), refuse=not default)
            invoke(['pr', 'list', '-R', 'unknown/p'], default.get(''), refuse=not default)
        file.write_text(json.dumps({'example-org': tokens['example-org']}))
        invoke(['secret', 'list', '--org', 'example-user'], refuse=True)
        invoke(['pr', 'create'], refuse=True)
        file.write_text(json.dumps(tokens))
        invoke(['api', 'repos/{owner}/{repo}/pulls'], refuse=True)
        git('remote', 'add', 'origin', 'git@github.com:Example-User/p.git')
        invoke(['stack'], 'personal-fixture')
        git('remote', 'add', 'upstream', 'https://github.com/example-org/p.git')
        invoke(['pr', 'create'], refuse=True)
        invoke(['pr', 'create', '-R', 'example-user/p'], refuse=True)
        invoke(['pr', 'create'], refuse=True, GH_REPO='example-org/p')
    finally:
        os.chdir(previous)
