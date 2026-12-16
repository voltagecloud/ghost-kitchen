#!/usr/bin/env python3
"""Contract test for the packaged Antigravity CLI, run inside an image.

    python3 test-agy-acp.py <version>

It needs no account and no network. It checks the behavior that the
Buzz harness and the Paseo provider probe rely on, from the current
directory and the image user's HOME:

- `agy login --status` exits 1 when no account is signed in.
- `agy acp` answers `initialize` with the pinned version and the
  "Continue with Google" sign-in method.
- `session/new` fails with the ACP "Authentication required" error
  (-32000) instead of hanging or exiting.
"""
import json
import os
import select
import subprocess
import sys
import time

AGY = '/usr/local/bin/agy'
TIMEOUT = 30


def fail(message):
    print('agy contract: ' + message, file=sys.stderr)
    sys.exit(1)


def request(process, ident, method, params):
    process.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': ident, 'method': method,
                                    'params': params}).encode() + b'\n')
    process.stdin.flush()
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        ready, _, _ = select.select([process.stdout], [], [], 1)
        if not ready:
            continue
        line = process.stdout.readline(1 << 20)
        if not line:
            fail(f'agy acp exited before answering {method}')
        message = json.loads(line)
        if message.get('id') == ident:
            return message
    fail(f'agy acp did not answer {method} within {TIMEOUT}s')


def main():
    version = sys.argv[1]
    status = subprocess.run([AGY, 'login', '--status'], capture_output=True, text=True, timeout=TIMEOUT)
    if status.returncode != 1:
        fail(f'login --status exited {status.returncode} without an account')
    process = subprocess.Popen([AGY, 'acp', '--disable-telemetry'], stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    try:
        init = request(process, 1, 'initialize', {
            'protocolVersion': 1,
            'clientCapabilities': {'fs': {'readTextFile': False, 'writeTextFile': False}, 'terminal': False}})
        result = init.get('result') or fail(f'initialize failed: {init.get("error")}')
        if result.get('agentInfo', {}).get('version') != version:
            fail(f'agentInfo is {result.get("agentInfo")}, want version {version}')
        if 'oauth-personal' not in {method.get('id') for method in result.get('authMethods', [])}:
            fail('initialize does not offer Google sign-in (oauth-personal)')
        session = request(process, 2, 'session/new', {'cwd': os.getcwd(), 'mcpServers': []})
        if session.get('error', {}).get('code') != -32000:
            fail(f'session/new without an account answered {session}')
    finally:
        process.kill()
        process.wait(TIMEOUT)


if __name__ == '__main__':
    main()
