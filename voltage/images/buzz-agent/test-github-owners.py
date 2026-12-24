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
assert wrapper['api_owner'](['https://other.invalid/repos/example-org/project']) is None
assert wrapper['git_owner'](io.StringIO('protocol=https\nhost=github.com\n\n')) is None
