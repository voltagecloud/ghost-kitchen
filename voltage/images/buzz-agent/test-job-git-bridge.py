"""Offline image test. Run the real provider and tools bridge under their distinct job UIDs."""
import json
import os
from pathlib import Path
import subprocess
import time

helper = os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git'
provider = dict(user=10001, group=10001, extra_groups=[])
tools = dict(user=10002, group=10002, extra_groups=[10001])
workspace = Path('/tmp/job workspace')
observations = Path('/run/buzz-observations')
bridge = Path('/run/buzz-tools/tools.sock')
for directory in (workspace, observations, bridge.parent):
    directory.mkdir()
    os.chown(directory, 10001, 10001)
    directory.chmod(0o2770)
Path('/run/buzz-tools-observations').symlink_to(observations)


def run(identity, *args, cwd=workspace, success=True):
    result = subprocess.run([helper, *args], cwd=cwd, **identity, capture_output=True,
                            text=True, timeout=15)
    assert result.returncode == (0 if success else 1), result
    return result.stdout if success else result.stderr


assert 'job Git service unavailable' in run(provider, 'status', success=False)
settings = dict(repository='org/project', base='main', branch='order-up/pa-1234-1234',
                token='fixture', expires=int(time.time()) + 120,
                identity=dict(name='Fixture', email='test@example.com', ssh_signing_key='fixture'))
with subprocess.Popen([helper, 'serve'], **provider, stdin=subprocess.PIPE,
                      stdout=subprocess.PIPE, text=True) as server, \
     subprocess.Popen(['buzz-tools-bridge', bridge], cwd=workspace, **tools) as router:
    try:
        json.dump(settings, server.stdin)
        server.stdin.close()
        assert server.stdout.readline().strip() == 'ready'
        direct = run(tools, 'status')
        assert json.loads(direct)['repository'] == 'org/project'
        assert run(provider, 'status') == direct
        assert 'shared workspace' in run(provider, 'status', cwd='/tmp', success=False)
        # The shell must receive literal arguments, even for rejected commands.
        bad = '$(touch injected); echo "unexpected"'
        assert 'invalid int value' in subprocess.run(
            [helper, 'status', '--pr', bad], cwd=workspace, **provider,
            capture_output=True, text=True, timeout=15).stderr
        assert not (workspace / 'injected').exists()
    finally:
        router.terminate()
        server.terminate()
print('PASS: isolated provider routes job Git through the tools UID')
