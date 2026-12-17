"""Exercise the packaged Codex sandbox and app-server with synthetic credentials."""
import http.server
import threading
import json
import os
from pathlib import Path
import selectors
import signal
import socket
import subprocess
import time
import tomllib

home = Path.home()
with Path('/etc/codex/config.toml').open('rb') as config:
    image_config = tomllib.load(config)
buzz = image_config['mcp_servers']['buzz']
assert {'BUZZ_LIFIC_REPOSITORY', 'BUZZ_LIFIC_BRANCH'} <= set(buzz['env_vars'])
assert 'ORDER_UP_API_TOKEN' in buzz['env_vars']
assert 'ORDER_UP_API_TOKEN' not in image_config['shell_environment_policy']['include_only']
assert 'ORDER_UP_SERVER_API' in buzz['env_vars']
assert 'ORDER_UP_SERVER_API' not in image_config['shell_environment_policy']['include_only']
assert buzz['default_tools_approval_mode'] == 'approve'
assert buzz.get('tools', {}).get('buzz_write', {}).get('approval_mode', 'approve') == 'approve'
status = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)
assert os.geteuid() == 1000 and int(status['CapEff'].strip(), 16) == 0, 'outer container must remain non-root and capability-free'
assert status['NoNewPrivs'].strip() == '1', 'privilege escalation must remain disabled'
readable = home / 'code' / 'codex-smoke.txt'
readable.parent.mkdir(exist_ok=True)
readable.write_text('readable-code-fixture')
credential = home / '.paseo' / 'codex-smoke-secret'
credential.write_text('synthetic-secret-must-not-be-readable')


def sandbox(arguments):
    return subprocess.run(['codex', 'sandbox', '--include-managed-config', '-P', ':read-only', '--', *arguments],
                          capture_output=True, timeout=30)


allowed = sandbox(['cat', str(readable)])
assert allowed.stdout == b'readable-code-fixture', allowed.stderr[-1500:].decode(errors='replace')
denied = sandbox(['cat', str(credential)])
assert denied.returncode != 0 and b'synthetic-secret-must-not-be-readable' not in denied.stdout
mounted = Path('/etc/paseo-buzz/credentials/op-token')
assert mounted.read_bytes() == b'synthetic-mount-denied'
denied = sandbox(['cat', str(mounted)])
assert denied.returncode != 0 and b'synthetic-mount-denied' not in denied.stdout
lific = mounted.parent / 'lific/key'
assert lific.read_bytes() == b'synthetic-mount-denied'
denied = sandbox(['cat', str(lific)])
assert denied.returncode != 0 and b'synthetic-mount-denied' not in denied.stdout
blocked = home / 'code' / 'codex-smoke-write'
assert sandbox(['sh', '-c', 'echo forbidden > "$1"', 'sh', str(blocked)]).returncode != 0
assert not blocked.exists()
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    listener.listen(8)
    port = listener.getsockname()[1]
    connect = ['python3', '-c', f'import socket; socket.create_connection(("127.0.0.1", {port}), timeout=1)']
    assert subprocess.run(connect, capture_output=True, timeout=5).returncode == 0
    assert sandbox(connect).returncode != 0
readable.unlink()
credential.unlink()

class Summary(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != '/api/v1/summary' or self.headers.get('X-Order-Up-Token') != 'fixture-local-token':
            self.send_error(403)
            return
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"fixtureSummary":true}')


fixture = http.server.HTTPServer(('127.0.0.1', 0), Summary)
threading.Thread(target=fixture.serve_forever, daemon=True).start()
os.environ['ORDER_UP_SERVER_API'] = f'http://127.0.0.1:{fixture.server_port}'
os.environ['ORDER_UP_API_TOKEN'] = 'fixture-local-token'
with subprocess.Popen(['codex', 'app-server'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                      stderr=subprocess.DEVNULL, start_new_session=True) as child:
    try:
        buffer = bytearray()
        def call(identifier, method, params):
            child.stdin.write((json.dumps({'id': identifier, 'method': method, 'params': params}) + '\n').encode())
            child.stdin.flush()
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    while b'\n' in buffer:
                        line, _, remainder = buffer.partition(b'\n')
                        buffer[:] = remainder
                        reply = json.loads(line)
                        if reply.get('id') == identifier:
                            return reply
                    if not selector.select(1):
                        continue
                    chunk = os.read(child.stdout.fileno(), 65536)
                    assert chunk, 'Codex app-server exited'
                    buffer.extend(chunk)
                    assert len(buffer) <= 1024 * 1024, 'oversized Codex response'
            raise RuntimeError('Codex RPC timed out')

        assert 'error' not in call(1, 'initialize', {
            'clientInfo': {'name': 'paseo', 'version': '0.15.3'}, 'capabilities': {'experimentalApi': True}})
        child.stdin.write(b'{"method":"initialized"}\n')
        child.stdin.flush()
        effective = call(6, 'config/read', {})['result']['config']
        logs = home / '.codex-logs' / 'private'
        assert image_config['log_dir'] == str(logs)
        assert logs.parent.is_mount()
        assert list(logs.glob('logs_*.sqlite')), 'Codex did not open its diagnostic database'
        assert list((home / '.codex').glob('state_*.sqlite')), 'Codex session state moved'
        probe = logs / 'read-probe'
        probe.write_bytes(b'private-diagnostic')
        denied = sandbox(['cat', str(probe)])
        assert denied.returncode != 0 and b'private-diagnostic' not in denied.stdout
        assert effective['model_auto_compact_token_limit'] == 131072
        assert effective['skills']['config'] == image_config['skills']['config']
        # Read the provider's real startup configuration, including its policy.
        config = json.loads((Path(os.environ['PASEO_HOME']) / 'config.json').read_text())
        policy = config['agents']['providers']['codex']['options']
        approval = policy['approval_policy']['granular']
        assert approval['sandbox_approval'] is False
        assert approval['request_permissions'] is False
        started = call(2, 'thread/start', {'cwd': str(home / 'assistant'), 'config': policy})
        assert 'error' not in started, 'native read-only thread creation failed'
        assert started['result']['sandbox'] == {'type': 'readOnly', 'networkAccess': False}
        summary = call(20, 'mcpServer/tool/call', {
            'threadId': started['result']['thread']['id'], 'server': 'buzz',
            'tool': 'order_up_read', 'arguments': {'operation': 'summary', 'arguments': []}})
        assert 'fixtureSummary' in json.dumps(summary['result']['content'])
        forbidden = call(3, 'thread/start', {'cwd': str(home / 'assistant'), 'config': {
            'approval_policy': 'never', 'sandbox_mode': 'danger-full-access'}})
        if 'error' not in forbidden:
            # Codex can clamp unsupported requests to the managed policy.
            assert forbidden['result']['approvalPolicy'] == started['result']['approvalPolicy']
            assert forbidden['result']['sandbox'] == {'type': 'readOnly', 'networkAccess': False}
        reviewed = call(4, 'thread/start', {'cwd': str(home / 'assistant'), 'config': policy,
                                            'approvalsReviewer': 'auto_review', 'ephemeral': True})
        assert 'error' not in reviewed, 'native Auto-review thread creation failed'
        assert reviewed['result']['approvalsReviewer'] == 'auto_review'
        assert reviewed['result']['approvalPolicy'] == started['result']['approvalPolicy']
        assert reviewed['result']['sandbox'] == started['result']['sandbox']
        expanded = call(5, 'thread/start', {
            'cwd': str(home / 'assistant'),
            'config': {**policy, 'approval_policy': {'granular': {
                **approval, 'sandbox_approval': True, 'request_permissions': True,
            }}},
            'approvalsReviewer': 'auto_review', 'ephemeral': True,
        })
        if 'error' not in expanded:
            assert expanded['result']['approvalPolicy'] == started['result']['approvalPolicy']
    finally:
        os.killpg(child.pid, signal.SIGTERM)
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait(timeout=5)
print('PASS: native Codex starts read-only; code reads work; credentials, writes, network, and full-access mode are denied')
