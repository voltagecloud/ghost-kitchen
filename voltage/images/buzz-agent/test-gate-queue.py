"""Check the gate's live queue without starting any build jobs."""
import asyncio
import json
import os
import shutil
import signal
import sys
import tempfile
import unittest
from unittest.mock import Mock

import heavy


class GateQueue(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.gate = heavy.Gate(4)
        server = await asyncio.start_server(self.gate.handle, '127.0.0.1', 0)
        self.port = server.sockets[0].getsockname()[1]
        self.addCleanup(server.close)

    async def connect(self, request):
        reader, writer = await asyncio.open_connection('127.0.0.1', self.port)
        self.addCleanup(writer.close)
        writer.write(request)
        await writer.drain()
        return reader, writer

    async def acquire(self, reply):
        reader, writer = await self.connect(b'ACQUIRE\n')
        self.assertEqual(await asyncio.wait_for(reader.readline(), 3), reply)
        return reader, writer

    async def disconnect(self, client):
        # Waiting for the server's EOF establishes that it processed the close.
        reader, writer = client
        writer.write_eof()
        self.assertEqual(await asyncio.wait_for(reader.read(), 3), b'')
        writer.close()
        await writer.wait_closed()

    async def status(self, active, waiting):
        expected = dict(active=active, slots=4, waiting=waiting)
        for request in (b'STATUS\n', b'GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n'):
            reader, writer = await self.connect(request)
            response = await asyncio.wait_for(reader.read(), 3)
            if request.startswith(b'GET'):
                self.assertTrue(response.startswith(b'HTTP/1.1 200 OK'))
                response = response.split(b'\r\n\r\n', 1)[1]
            self.assertEqual(json.loads(response), expected)
            writer.close()
            await writer.wait_closed()

    async def test_disconnected_waiters_leave_before_a_slot_opens(self):
        holders = [await self.acquire(b'GRANTED\n') for _ in range(4)]
        cancelled = await self.acquire(b'QUEUED 1\n')
        first = await self.acquire(b'QUEUED 2\n')
        await self.disconnect(cancelled)
        await self.status(4, 1)
        for _ in range(32):
            await self.disconnect(await self.acquire(b'QUEUED 2\n'))
        await self.status(4, 1)
        second = await self.acquire(b'QUEUED 2\n')
        for survivor, remaining in ((first, 1), (second, 0)):
            await self.disconnect(holders.pop())
            self.assertEqual(await asyncio.wait_for(survivor[0].readline(), 3), b'GRANTED\n')
            await self.status(4, remaining)
        for client in [*holders, first, second]:
            await self.disconnect(client)
        await self.status(0, 0)

    async def test_failed_queue_reply_releases_concurrent_grant(self):
        self.gate.active = self.gate.slots
        reader = asyncio.StreamReader()
        reader.feed_data(b'ACQUIRE\n')
        writer = Mock()

        async def fail_write():
            self.gate.active -= 1
            self.gate._grant_next()
            raise ConnectionResetError

        writer.drain = fail_write
        await self.gate.handle(reader, writer)
        await self.status(3, 0)

    async def capture(self, reply=b'OK\n', delay=0):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = os.path.join(directory.name, 'events.sock')
        self.frames = []
        release = asyncio.Event()
        self.addCleanup(release.set)

        async def receive(reader, writer):
            try:
                frame = await asyncio.wait_for(reader.readexactly(513), 2)
            except asyncio.IncompleteReadError as eof:
                frame = eof.partial
            self.frames.append(frame)
            if reply is not None:
                if delay:
                    await asyncio.sleep(delay)
                writer.write(reply)
            else:
                await release.wait()
            writer.close()
            await writer.wait_closed()

        server = await asyncio.start_unix_server(receive, self.path)
        self.addCleanup(server.close)
        return release

    async def run_heavy(self, *command, gate=None, wrapper=False):
        env = {**os.environ, 'BUZZ_HEAVY_GATE': gate or f'127.0.0.1:{self.port}',
               'BUZZ_JOB_EVENT_SOCKET': self.path}
        env.pop('BUZZ_HEAVY_HELD', None)
        prefix = [] if wrapper else [sys.executable, heavy.__file__, '--']
        process = await asyncio.create_subprocess_exec(
            *prefix, *command, env=env, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE)
        try:
            _, stderr = await asyncio.wait_for(process.communicate(), 5)
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()
        for frame in self.frames:
            self.assertLessEqual(len(frame), 512)
            self.assertEqual(frame, json.dumps(json.loads(frame), separators=(',', ':')).encode() + b'\n')
        return process.returncode, stderr, [json.loads(frame) for frame in self.frames]

    async def test_only_outer_heavy_reports_real_grant_and_failed_command(self):
        await self.capture()
        code, warning, bodies = await self.run_heavy(
            sys.executable, heavy.__file__, '--', 'sh', '-c', 'sleep 0.02; exit 9', 'private-token')
        self.assertEqual((code, warning), (9, b''))
        admission, result, split = bodies
        self.assertEqual(admission, dict(kind='heavy_gate_admission', outcome='admitted',
                                         wait_ms=admission['wait_ms']))
        self.assertGreaterEqual(admission['wait_ms'], 0)
        duration = result['duration_ms']
        self.assertGreater(duration, 0)
        self.assertEqual(result, dict(kind='runner_result', runner='heavy', outcome='failed',
                                      duration_ms=duration))
        self.assertEqual(split, dict(kind='work_split', observed_ms=0, managed_ms=duration, idle_ms=0))

    async def test_default_gate_is_off_and_executes_without_tcp(self):
        self.assertEqual(heavy.DEFAULT_GATE, 'off')
        env = {k: v for k, v in os.environ.items() if k not in ('BUZZ_HEAVY_GATE', 'BUZZ_HEAVY_HELD', 'BUZZ_JOB_EVENT_SOCKET')}
        process = await asyncio.create_subprocess_exec(
            sys.executable, heavy.__file__, '--', 'sh', '-c', 'exit 0',
            env=env, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE)
        _, stderr = await asyncio.wait_for(process.communicate(), 5)
        self.assertEqual((process.returncode, stderr), (0, b''))

    async def test_gate_off_and_unavailable_only_observe_work(self):
        await self.capture()
        for address, warning in [('off', b'gate off'), ('invalid', b'gate unavailable')]:
            self.frames.clear()
            code, stderr, bodies = await self.run_heavy('sh', '-c', 'sleep 0.02', gate=address)
            self.assertEqual(code, 0)
            self.assertIn(warning, stderr)
            result, split = bodies
            duration = result['duration_ms']
            self.assertGreater(duration, 0)
            self.assertEqual(result, dict(kind='runner_result', runner='heavy', outcome='passed',
                                          duration_ms=duration))
            self.assertEqual(split, dict(kind='work_split', observed_ms=duration, managed_ms=0, idle_ms=0))

    async def test_signal_status_matches_each_gate_mode(self):
        await self.capture()
        for address, expected in [(None, 128 + signal.SIGTERM), ('off', -signal.SIGTERM)]:
            self.frames.clear()
            code, _, bodies = await self.run_heavy('sh', '-c', 'kill -TERM $$', gate=address)
            self.assertEqual(code, expected)
            self.assertEqual(bodies[-2]['outcome'], 'failed')

    async def test_durable_confirmation_can_arrive_after_connect_timeout(self):
        await self.capture(delay=0.15)
        code, stderr, bodies = await self.run_heavy('sh', '-c', 'exit 0')
        self.assertEqual((code, stderr), (0, b''))
        self.assertEqual([body['kind'] for body in bodies],
                         ['heavy_gate_admission', 'runner_result', 'work_split'])

    @unittest.skipUnless(sys.platform == 'linux', 'Linux peer credentials required')
    async def test_isolated_wrapper_rejects_wrong_server_and_lost_confirmation(self):
        with tempfile.TemporaryDirectory() as mount:
            path = os.path.join(mount, 'submit.sock')
            frames = []

            async def lose_reply(reader, writer):
                try:
                    writer.write(b'a' * 32)
                    await writer.drain()
                    frames.append(await reader.read())
                except ConnectionError:
                    pass
                finally:
                    writer.close()

            script = """
import heavy, os, sys
heavy.REPORT_DIRECTORY = sys.argv[1]
heavy.AGENT_UID = int(sys.argv[2])
sys.exit(heavy.run(['sh', '-c', 'exit 7']))
"""
            server = await asyncio.start_unix_server(lose_reply, path)
            async with server:
                for uid in (os.getuid() ^ 1, os.getuid()):
                    proc = await asyncio.create_subprocess_exec(
                        sys.executable, '-c', script, mount, str(uid),
                        env={'PATH': os.environ['PATH'], 'BUZZ_HEAVY_GATE': f'127.0.0.1:{self.port}',
                             'BUZZ_JOB_EVENT_SOCKET': '/ignored.sock'},
                        cwd=os.path.dirname(heavy.__file__), stderr=asyncio.subprocess.PIPE)
                    try:
                        _, stderr = await asyncio.wait_for(proc.communicate(), 5)
                    finally:
                        if proc.returncode is None:
                            proc.kill()
                            await proc.wait()
                    self.assertEqual(proc.returncode, 7)
                    self.assertEqual(stderr, b'buzz-heavy: local job event enqueue unconfirmed\n')
            sent = [f for f in frames if f]
            self.assertEqual(len(sent), 1)
            self.assertTrue(sent[0].startswith(b'a' * 32))
            self.assertEqual(json.loads(sent[0][32:])['outcome'], 'failed')

    async def test_unconfirmed_submission_does_not_change_command_status(self):
        for reply in (None, b'OK\nextra', b'OK', b'NO\n'):
            release = await self.capture(reply)
            code, stderr, bodies = await self.run_heavy('sh', '-c', 'exit 7')
            release.set()
            self.assertEqual(code, 7)
            self.assertIn(b'enqueue unconfirmed', stderr)
            self.assertEqual(len(bodies), 1)
        for path in ('relative-private-path', '/missing/private-socket'):
            self.path = path
            code, stderr, _ = await self.run_heavy('sh', '-c', 'exit 7')
            self.assertEqual((code, stderr), (7, b'buzz-heavy: local job event enqueue unconfirmed\n'))

    @unittest.skipUnless(shutil.which('buzz-dev-mcp') and shutil.which('buzz-heavy'), 'agent image required')
    async def test_installed_mcp_shell_loads_private_socket(self):
        await self.capture()
        home = os.path.dirname(self.path)
        env_file = os.path.join(home, 'env.json')
        with open(env_file, 'x') as stream:
            os.fchmod(stream.fileno(), 0o600)
            json.dump([dict(name='BUZZ_JOB_EVENT_SOCKET', value=self.path)], stream)
        # Model a fresh adapter child. Only the sealed file names the socket.
        mcp = await asyncio.create_subprocess_exec(
            'buzz-dev-mcp', cwd=home, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            env={'HOME': home, 'PATH': os.environ['PATH'], 'BUZZ_ACP_MCP_ENV_FILE': env_file,
                 'BUZZ_HEAVY_GATE': f'127.0.0.1:{self.port}'})

        async def request(method, **fields):
            frame = dict(jsonrpc='2.0', method=method, **fields)
            mcp.stdin.write(json.dumps(frame).encode() + b'\n')
            await mcp.stdin.drain()
            if 'id' in fields:
                while line := await mcp.stdout.readline():
                    reply = json.loads(line)
                    if reply.get('id') == fields['id']:
                        self.assertIn('result', reply)
                        return
                self.fail(f'MCP exited before replying to {method}')

        async def exercise():
            await request('initialize', id=1, params=dict(protocolVersion='2025-06-18', capabilities={},
                                                          clientInfo=dict(name='fixture', version='1')))
            await request('notifications/initialized')
            await request('tools/call', id=2, params=dict(name='shell', arguments=dict(
                command="/usr/local/bin/buzz-heavy -- sh -c 'exit 7'", timeout_ms=5000)))

        try:
            await asyncio.wait_for(exercise(), 10)
        finally:
            if mcp.returncode is None:
                mcp.kill()
            await mcp.wait()
        admission, result, split = map(json.loads, self.frames)
        self.assertEqual((admission['kind'], admission['outcome']), ('heavy_gate_admission', 'admitted'))
        self.assertEqual((result['kind'], result['runner'], result['outcome']), ('runner_result', 'heavy', 'failed'))
        self.assertEqual(split, dict(kind='work_split', observed_ms=0, managed_ms=result['duration_ms'], idle_ms=0))

    @unittest.skipUnless(shutil.which('cargo') == '/opt/buzz-heavy/bin/cargo', 'image wrappers required')
    async def test_installed_wrappers_use_public_runner_names(self):
        await self.capture()
        for runner in ('cargo', 'go'):
            self.frames.clear()
            _, _, bodies = await self.run_heavy(runner, 'test', '--help', wrapper=True)
            self.assertEqual(bodies[1]['runner'], runner)


if __name__ == '__main__':
    unittest.main()
