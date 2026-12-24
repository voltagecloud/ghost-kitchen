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


def invoke(args, expected=None, *, refuse=False, guidance=None, **settings):
    if refuse:
        settings.update(GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
    with patch.dict(os.environ, env | settings, clear=True), patch('os.execv') as execute:
        try:
            wrapper['main'](args)
        except SystemExit as error:
            assert refuse
            execute.assert_not_called()
            assert 'GH_TOKEN' not in os.environ and 'GITHUB_TOKEN' not in os.environ
            if guidance:
                assert guidance in str(error)
            assert str(error)
            return
        assert not refuse, args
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
        invoke(['api', 'https://github.localhost/repos/example-user/p'], refuse=True)
        invoke(['api', '--hostname', 'github.localhost', 'repos/example-user/p'], refuse=True)
        target = 'example-user/p'
        pr_url = 'https://github.com/example-user/p/pull/1'
        issue_url = 'https://github.com/example-user/p/issues/1'
        explicit = [
            ['secret', 'list', '--org', 'Example-User'], ['secret', 'list', '-o', 'example-user'],
            ['secret', 'list', '--org=example-user'], ['variable', 'list', '-oexample-user'],
            ['search', 'repos', '--owner', 'example-user'], ['search', 'repos', '--owner=Example-User'],
            ['search', 'prs', '--repo', target], ['search', 'issues', 'open repo:example-user/p'],
            ['search', 'code', '-Rexample-user/p', '--repo=example-user/q'],
            ['--repo=example-user/p', 'pr', 'list'], ['-Rexample-user/p', 'pr', 'list'],
            ['pr', 'list', '--repo=Example-User/p'], ['pr', 'list', '-Rexample-user/p'],
            ['pr', 'list', '--repo', target], ['pr', 'list', '--draft', '-R', target],
            ['repo', 'view', target], ['repo', 'list', 'example-user'],
            ['repo', 'ls', '--limit', '2', 'Example-User'],
            ['pr', 'view', pr_url], ['issue', 'view', issue_url],
            ['api', 'https://uploads.github.com/repos/Example-User/p/releases/1/assets'],
            ['pr', 'merge', '-m', pr_url], ['pr', 'merge', '-s', pr_url], ['pr', 'review', '-a', pr_url],
            ['repo', 'clone', target, 'work/p'], ['repo', 'clone', target, '--', '--filter=blob:none'],
            ['repo', 'clone', target, 'work/p', '--', '--depth', '1'],
            ['issue', 'view', issue_url, '-R', 'Example-User/p'],
            ['pr', 'create', '--head', 'example-fork:branch', '-R', target],
            ['api', '-iX', 'GET', 'repos/example-user/p'], ['api', 'orgs/example-user/repos'],
            ['api', 'https://api.github.com/repos/Example-User/p'],
            ['stack', 'checkout', pr_url],
        ]
        actions = [
            ['pr', 'list', '-L5'], ['pr', 'ready', '1', '--undo'],
            ['issue', 'close', '1', '--reason', 'completed'],
            ['label', 'create', 'demo', '--color', 'aabbcc'],
            ['pr', 'checks', '1', '--watch', '--fail-fast', '-i5'],
            ['run', 'download', '1', '--dir', 'work/p', '--name', 'demo'],
            ['run', 'download', '1', '-Dwork/p', '-ndemo'],
            ['pr', 'close', '1', '-c' + pr_url],
            ['run', 'view', '--job', '123', '--log'], ['run', 'rerun', '1', '--failed'],
            ['pr', 'merge', '1', '-s'], ['pr', 'review', '1', '-a'], ['pr', 'checks', '1', '--required'],
            ['pr', 'review', '1', '--comment', '-b', 'demo'],
            ['pr', 'close', '1', '--comment', pr_url], ['issue', 'reopen', '1', '-c', issue_url],
            ['workflow', 'run', 'build.yml', '--json'], ['run', 'list', '-w', 'build.yml'],
            ['label', 'edit', 'demo', '-d', pr_url],
            ['release', 'create', 'v1', '--notes', 'example', '--target', 'main', '--generate-notes'],
            ['release', 'create', 'v1', '--notes-file', 'notes.md', '--target=main'],
            ['workflow', 'run', 'build.yml', '--ref', 'main', '-f', 'target=test'],
            ['release', 'download', '-p', '*.zip'],
        ]
        for kind in ['pr', 'issue']:
            for operation in ['add', 'remove']:
                for field in ['label', 'assignee'] + (['reviewer'] if kind == 'pr' else []):
                    actions.append([kind, 'edit', '1', f'--{operation}-{field}', 'example-fork/team'])
        explicit.extend(args + ['--repo', target] for args in actions)
        implicit = [
            ['pr', 'create', '--fill'], ['pr', 'create', '--head', 'example-fork:branch'],
            ['pr', 'create', '-H', 'feature/example', '-t', 'Example', '--fill'],
            ['pr', 'view', 'feature/branch'], ['pr', 'list', '-s', 'open'], ['pr', 'create', '--title', 'Example', '--body-file', 'body.md'],
            ['api', 'repos/{owner}/{repo}/pulls'], ['api', 'graphql', '-f', 'query={viewer{login}}'],
            ['stack'], ['stack', 'merge', '42', '--squash', '--yes'], ['stack', 'view', '--json'],
            ['stack', 'submit', '--auto'], ['stack', 'sync', '--prune'],
        ] + actions
        conflicts = [
            ['pr', 'view', pr_url, '-R', 'example-org/p'],
            ['issue', 'view', '--repo=example-org/p', issue_url],
            ['pr', 'list', '-R', 'example-org/p', '--repo', target],
            ['secret', 'list', '--org', 'example-org', '--repo', target],
            ['search', 'prs', '--repo', target, '--owner', 'example-org'],
            ['search', 'prs', '--repo=example-user/p,example-org/q'],
            ['search', 'prs', 'repo:example-org/p', '-Rexample-user/p'],
            ['repo', 'list', 'example-user', 'example-org'],
            ['stack', 'link', pr_url, 'https://github.com/example-org/p/pull/2'],
        ]
        for default in [{}, {'': 'legacy-fixture'}]:
            file.write_text(json.dumps(tokens | default))
            for args in [['pr', 'create'], ['api', 'repos/{owner}/{repo}/pulls'], ['api', 'graphql']]:
                invoke(args, refuse=True, guidance='GH_REPO')
            git('remote', 'add', 'origin', 'https://github.com/Example-Org/project.git')
            for action in 'add checkout init modify unstack view link merge push rebase submit sync bottom down switch top trunk up'.split():
                invoke(['stack', action], 'team-fixture')
            invoke(['stack', 'push', '--remote', 'origin'], 'team-fixture')
            invoke(['stack', 'alias'])
            invoke(['stack', 'feedback'])
            invoke(['stack', '--version'])
            git('config', 'remote.origin.gh-resolved', target)
            invoke(['repo', 'view'], 'personal-fixture', GH_REPO='example-org/current')
            invoke(['pr', 'list'], 'personal-fixture')
            invoke(['pr', 'create', '--fill'], 'personal-fixture')
            git('config', 'remote.origin.gh-resolved', 'base')
            invoke(['repo', 'view'], 'team-fixture', GH_REPO=target)
            git('config', '--unset', 'remote.origin.gh-resolved')
            for args in implicit:
                invoke(args, 'team-fixture')
                invoke(args, 'personal-fixture', GH_REPO=target)
            for args in explicit:
                invoke(args, 'personal-fixture')
            git('remote', 'add', 'upstream', 'git@github.com:example-fork/second.git')
            invoke(['stack', 'push', '--remote', 'origin'], refuse=True, GH_REPO=target)
            invoke(['stack', 'push', '--remote', 'origin'], 'team-fixture', GH_REPO='example-org/project')
            for args in explicit:
                invoke(args, 'personal-fixture', GH_REPO='example-org/r')
                invoke(args, 'personal-fixture')
            for args in implicit:
                invoke(args, refuse=True, guidance='GH_REPO')
                invoke(args, 'personal-fixture', GH_REPO=target)
            for args in conflicts:
                invoke(args, refuse=True, guidance='conflicting', GH_REPO=target)
            for args in [
                ['pr', 'list', '-dR', target], ['pr', 'list', '-dRexample-org/r'],
                ['repo', 'view', target, '-Rexample-org/p'], ['pr', 'list', '--unsupported', 'example-org'],
                ['secret', 'list', '-ao', 'example-org'], ['secret', 'list', '--organization=example-org'],
                ['pr', 'list', '--owner', 'example-org'], ['pr', 'unknown', '--repo', 'example-org/p'],
                ['unknown', 'view', '-R', 'example-org/p'], ['api', '--owner', 'example-org', 'repos/example-org/p'],
                ['search', 'prs', '--repo', 'invalid'], ['search', 'prs', 'unscoped'],
                ['repo', 'list', 'invalid/owner'], ['api', 'https://other.invalid/repos/example-org/project'],
                ['api', '--hostname=other.invalid', 'repos/example-org/project'],
                ['auth', 'token'], ['auth', 'status', '-t'], ['auth', 'status', '--show-token=true'],
                ['auth', 'status', '--show-token'], ['issue', 'edit', '1', '--add-reviewer', 'example-user'],
                ['run', 'list', '--job', '1'], ['workflow', 'run', '--ref', '--repo', target],
                ['repo', 'fork', target], ['repo', 'clone', target, 'dir', 'extra'],
                ['pr', 'close', '1', '--comment'], ['issue', 'reopen', '1', '-c'],
                ['stack', 'merge', '1', '--unknown'], ['stack', 'unknown'], ['pr', 'list', '--generate-notes'],
            ]:
                invoke(args, refuse=True, GH_REPO=target)
            for group in ['extension', 'alias', 'config']:
                invoke([group, 'list'])
            invoke(['auth', 'status'], GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
            invoke(['--version'], GH_TOKEN='ambient', GITHUB_TOKEN='ambient')
            invoke(['pr', '--help'])
            invoke(['api', '/repos/other/project'], default.get(''), refuse=not default)
            invoke(['pr', 'list', '-R', 'unknown/p'], default.get(''), refuse=not default)
            invoke(['api', '-H', 'Accept: application/json', '/repos/EXAMPLE-ORG/p/issues'], 'team-fixture')
            for command, option, value in [
                (['workflow', 'run'], '-f', 'target=test'),
                (['workflow', 'run'], '--raw-field', 'target=test'),
                (['release', 'download'], '-p', '*.zip'),
                (['release', 'download'], '--pattern', '*.zip'),
            ]:
                args = command + ['-R', target, option, value]
                invoke(args, 'personal-fixture')
                invoke(args[:-2] + [option + '=' + value], 'personal-fixture')
                invoke(args, 'personal-fixture', GH_REPO='example-org/p')
                invoke(args + ['-R', 'example-org/p'], refuse=True)
                invoke(args[:-1] + ['--repo', 'example-org/p'], refuse=True)
                invoke(['pr', 'list', *args[2:]], refuse=True)
            git('remote', 'remove', 'upstream')
            git('remote', 'remove', 'origin')
        file.write_text(json.dumps({'example-org': tokens['example-org']}))
        invoke(['secret', 'list', '--org', 'example-user'], refuse=True, guidance='Setup')
    finally:
        os.chdir(previous)
