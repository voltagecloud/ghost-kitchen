"""Run the Git credential protocol and gh wrapper with disposable fixtures."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
from unittest.mock import patch

here = Path(__file__).resolve().parent
profile = runpy.run_path(str(here / 'profile.py'))
github = {'login': 'dev', 'token': 'legacy'}
for bad in [None, [], {'bad/name': 'github_pat_Test'}, {'a': None}, {'a': 'ghp_bad'},
            {'a': 'github_pat_A', 'A': 'github_pat_B'}]:
    try:
        profile['owner_tokens']({'owner_tokens': bad})
    except profile['Refused']:
        continue
    raise AssertionError('invalid owner map accepted')

with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, HOME=tmp, GIT_CONFIG_NOSYSTEM='1'):
    root = Path(tmp)
    config = root / '.config/buzz-agent'
    config.mkdir(parents=True)
    (config / 'github-token').write_text(github['token'])
    wrapper = here / 'gh.sh'
    helper = root / 'gh'
    helper.write_bytes(wrapper.read_bytes())
    helper.chmod(0o700)
    os.environ['PATH'] = tmp + ':' + os.environ['PATH']
    os.chdir(tmp)
    subprocess.run(['git', 'init', '-q'], check=True)
    subprocess.run(['git', 'remote', 'add', 'origin', 'git@github.com:Tee8z/order-up.git'], check=True)

    def check_gh(expected, *args):
        with patch.object(sys, 'argv', [str(wrapper), *args]), patch('os.execv') as execute:
            runpy.run_path(str(wrapper))
            execute.assert_called_once_with('/usr/bin/gh', ['gh', *args])
            assert os.environ.pop('GH_TOKEN') == expected

    for entries in [{}, {'tee8z': 'github_pat_First', 'VoltageCloud': 'github_pat_Second'}, {'VoltageCloud': 'github_pat_Third'}]:
        tokens = profile['owner_tokens']({'owner_tokens': entries})
        if entries:
            (config / 'github-owner-tokens.json').write_text(json.dumps(tokens))
        for owner in ['TEE8Z', 'voltagecloud', 'unknown']:
            repo = owner + '/project'
            expected = tokens.get(owner.lower(), 'legacy')
            request = f'url=https://github.com/{repo}.git\n\n'
            result = subprocess.run(['git', '-c', 'credential.https://github.com.useHttpPath=true',
                                     '-c', 'credential.https://github.com.helper=!gh auth git-credential',
                                     'credential', 'fill'], input=request, capture_output=True, text=True, check=True)
            assert 'password=' + expected in result.stdout.splitlines()
            check_gh(expected, 'pr', 'list', '-R', repo)
            check_gh(expected, 'pr', 'list', '--repo=' + repo)
        check_gh(tokens.get('tee8z', 'legacy'), 'pr', 'list')

    subprocess.run(['git', 'remote', 'rename', 'origin', 'upstream'], check=True)
    subprocess.run(['git', 'remote', 'set-url', 'upstream', 'https://github.com/VoltageCloud/repo.git'], check=True)
    check_gh('github_pat_Third', 'pr', 'list')
    check_gh('legacy', 'pr', 'list', '--repo', 'unknown/project')

    # Isolated jobs have no wrapper or account files. The broker must pick
    # the source repository's credential independently of its push target.
    forge_class = runpy.run_path(str(here / 'job-git.py'))['Forge']
    settings = dict(repository='TEE8Z/order-up', token='legacy', expires=4102444800,
                    owner_tokens={'tee8z': 'github_pat_First', 'voltagecloud': 'github_pat_Second'},
                    base='main', branch='fixture',
                    identity=dict(name='Fixture', email='fixture@example.invalid', ssh_signing_key='unused'))
    with tempfile.TemporaryDirectory() as work:
        forge = forge_class(Path(work), settings)
        assert forge.token == 'github_pat_First'
        for owner, expected in [('tee8z', 'github_pat_First'), ('VoltageCloud', 'github_pat_Second'),
                                ('unlisted', 'legacy')]:
            with patch.dict(forge.git.__globals__, execute=lambda args, env, *a, **kw: (args, env)):
                argv, env = forge.git('fetch', f'https://github.com/{owner}/example.git', remote=True)
                assert expected not in ' '.join(argv)
                assert env['GH_TOKEN'] == expected
