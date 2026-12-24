"""Compare the installed gh client's offline request targets with the worker's selections."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from urllib.parse import unquote

# In the image this runs with --network none. Route HTTPS to a closed loopback
# port as well. Only inspect request metadata, never emit the captured trace.
wrapper = Path(sys.argv[1] if len(sys.argv) > 1 else '/usr/local/bin/gh').resolve()
with tempfile.TemporaryDirectory() as home:
    env = dict(HOME=home, PATH='/usr/bin:/bin', GIT_CONFIG_NOSYSTEM='1', GH_DEBUG='api',
               GH_PROMPT_DISABLED='1', GH_NO_UPDATE_NOTIFIER='1', GH_NO_EXTENSION_UPDATE_NOTIFIER='1',
               GH_REPO='example-org/current', HTTPS_PROXY='http://127.0.0.1:1', HTTP_PROXY='http://127.0.0.1:1')
    file = Path(home) / '.config/buzz-agent/github-token'
    file.parent.mkdir(parents=True)
    # Only the explicit owner has a grant. Selecting the context would stop dispatch.
    file.write_text(json.dumps({'example-user': 'synthetic-fixture'}))
    for args in [
        ['init', '-q'],
        ['remote', 'add', 'origin', 'https://github.com/example-org/current.git'],
        ['remote', 'add', 'upstream', 'https://github.com/example-fork/second.git'],
    ]:
        subprocess.run(['git', *args], cwd=home, env=env, capture_output=True, check=True, timeout=5)

    pr = 'https://github.com/example-user/p/pull/1'
    cases = [
        (['pr', 'list', '-R', 'example-user/p'], '"owner":"example-user"'),
        (['pr', 'list', '--repo=example-user/p'], '"owner":"example-user"'),
        (['pr', 'view', pr], '"owner":"example-user"'),
        (['issue', 'view', 'https://github.com/example-user/p/issues/1'], '"owner":"example-user"'),
        (['repo', 'view', 'example-user/p'], '"owner":"example-user"'),
        (['repo', 'list', 'example-user'], '"owner":"example-user"'),
        (['secret', 'list', '--org', 'example-user'], '/orgs/example-user/actions/secrets'),
        (['secret', 'list', '-o', 'example-user'], '/orgs/example-user/actions/secrets'),
        (['search', 'repos', '--owner', 'example-user'], 'user:example-user'),
        (['search', 'prs', '--repo', 'example-user/p'], 'repo:example-user/p'),
        (['api', 'repos/example-user/p/pulls'], '/repos/example-user/p/pulls'),
        (['api', 'https://api.github.com/repos/example-user/p'], '/repos/example-user/p'),
        (['stack', 'checkout', pr], '/repos/example-user/p/stacks'),
    ]
    for args, expected in cases:
        result = subprocess.run(['/usr/bin/python3', '-I', wrapper, *args], cwd=home, env=env,
                                capture_output=True, text=True, timeout=10, stdin=subprocess.DEVNULL)
        requests = [unquote(line) for line in result.stderr.splitlines()
                    if 'GraphQL variables:' in line or line.startswith('> GET ')]
        assert result.returncode and any(expected in re.sub(r'\s+', '', line) for line in requests), args
        assert not any('example-org' in line or 'example-fork' in line for line in requests), args
    print(f'PASS: {len(cases)} offline GitHub CLI target checks')
