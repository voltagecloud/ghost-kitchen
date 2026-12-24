"""Offline parity with the default-only gh wrapper on main."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
from unittest.mock import patch

helper = Path(sys.argv[1] if len(sys.argv) > 1 else '/usr/local/bin/gh').resolve()
wrapper = runpy.run_path(str(helper))
# Locally pass main's gh.sh as the second path. In the image, use its
# equivalent exec contract: gh receives the single enrolled GH_TOKEN.
baseline = ['sh', str(Path(sys.argv[2]).resolve())] if len(sys.argv) > 2 else ['/usr/bin/gh']
with tempfile.TemporaryDirectory() as home:
    env = dict(HOME=home, PATH='/usr/bin:/bin', GIT_CONFIG_NOSYSTEM='1', GH_NO_UPDATE_NOTIFIER='1',
               GH_NO_EXTENSION_UPDATE_NOTIFIER='1', GH_PROMPT_DISABLED='1', HTTPS_PROXY='http://127.0.0.1:1')
    file = Path(home) / '.config/buzz-agent/github-token'
    file.parent.mkdir(parents=True)
    default = 'synthetic-default'
    file.write_text(default)
    if len(sys.argv) <= 2:
        extension = Path(home) / '.local/share/gh/extensions/gh-stack'
        extension.parent.mkdir(parents=True)
        extension.symlink_to('/opt/gh-extensions/gh-stack')
    original_env = env if len(sys.argv) > 2 else dict(env, GH_TOKEN=default)

    def run(command, settings, data=''):
        return subprocess.run(command, env=settings, cwd=home, text=True, input=data,
                              capture_output=True, timeout=10)

    for args in [
        ['auth', 'status'], ['auth', 'status', '-h', 'github.com'],
        ['auth', 'status', '--hostname', 'github.com'], ['auth', 'status', '--hostname=github.com'],
        ['api', 'https://uploads.github.com/repos/example-org/p/releases/1/assets'],
        ['extension', 'list'], ['alias', 'list'], ['config', 'list'],
    ]:
        original = run([*baseline, *args], original_env)
        for raw in [default, json.dumps({'': default})]:
            file.write_text(raw)
            with patch.dict(os.environ, env, clear=True), patch('os.execv') as dispatch:
                wrapper['main'](args)
                dispatch.assert_called_once_with('/usr/bin/gh', ['gh', *args])
                assert os.environ.get('GH_TOKEN') == default
                current = run(['/usr/bin/gh', *args], dict(os.environ))
                assert (current.returncode, current.stdout, current.stderr) == (
                    original.returncode, original.stdout, original.stderr)
            file.write_text(default)

    credential = ['auth', 'git-credential', 'get']
    for path in ['', 'path=invalid\n', 'path=example-org/p/extra\n', 'path=example-org/p\n']:
        data = 'protocol=https\nhost=github.com\n' + path + '\n'
        original = run([*baseline, *credential], original_env, data)
        assert original.returncode == 0 and 'password=' + default in original.stdout
        current = run(['/usr/bin/python3', '-I', helper, *credential], env, data)
        assert current.returncode == 0 and current.stdout.strip() == original.stdout.strip()
    for data in ('protocol=http\nhost=github.com\n\n', 'protocol=https\nhost=other.invalid\n\n'):
        assert not run(['/usr/bin/python3', '-I', helper, *credential], env, data).stdout

    for raw in [default, json.dumps({'example-org': 'synthetic-named'})]:
        file.write_text(raw)
        for args in [['token'], ['status', '-t'], ['status', '-t=true'], ['status', '--show-token'],
                     ['status', '--show-token=true'], ['status', '-ht'], ['status', '--show-token=false'],
                     ['status', '-h', 'github.com', '-t'], ['status', '--hostname=github.com', '--show-token']]:
            with patch.dict(os.environ, env, clear=True), patch('os.execv') as dispatch:
                try:
                    wrapper['main'](['auth', *args])
                except SystemExit:
                    dispatch.assert_not_called()
                    assert 'GH_TOKEN' not in os.environ
                else:
                    raise AssertionError('token display was not refused')
    for path in ['', 'path=invalid\n']:
        data = 'protocol=https\nhost=github.com\n' + path + '\n'
        assert not run(['/usr/bin/python3', '-I', helper, *credential], env, data).stdout
    print('PASS: default-only dispatch and Git credential parity, display refusals')
