#!/usr/bin/env python3
"""Node-local admission for heavy agent jobs such as builds and test suites.

Agent Pods on one worker share its CPU and memory, and Kubernetes limits do not
stop several builds from peaking at once. As `buzz-agent-gate`, this script is
the per-node gate: a job holds one of BUZZ_HEAVY_SLOTS slots for as long as its
TCP connection stays open, so a job that crashes releases its slot when the
kernel closes the socket. Waiters are served in arrival order.

As `buzz-heavy [--] COMMAND ...`, it runs COMMAND while holding a slot. Nested
calls (a build that runs cargo again) reuse the outer slot. If the gate is
unreachable, the command runs without admission and a warning is printed, so a
gate outage never blocks development work.
"""
import asyncio
import collections
import contextlib
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import time

# Disabled by default so container memory/cgroup limits bound builds instead of
# a node-local FIFO TCP lock. Set BUZZ_HEAVY_GATE=host:port to opt in.
DEFAULT_GATE = 'off'
HELD = 'BUZZ_HEAVY_HELD'
EVENT_SOCKET = 'BUZZ_JOB_EVENT_SOCKET'
REPORT_DIRECTORY = '/run/buzz-tools-observations'
AGENT_UID = 10001
RUNNERS = {'/usr/local/bin/cargo': 'cargo', '/usr/bin/go': 'go'}


def log(message, **fields):
    print(json.dumps({'msg': message, **fields}), flush=True)


class Gate:
    def __init__(self, slots):
        self.slots = slots
        self.active = 0
        # FIFO grants and constant-time removal anywhere in the queue.
        self.waiting = collections.OrderedDict()

    def _grant_next(self):
        while self.waiting and self.active < self.slots:
            waiter, _ = self.waiting.popitem(last=False)
            self.active += 1
            waiter.set_result(None)

    def status_payload(self):
        return json.dumps({
            'active': self.active,
            'slots': self.slots,
            'waiting': len(self.waiting),
        }).encode() + b'\n'

    async def handle(self, reader, writer):
        waiter = None
        closed = None
        try:
            request = await asyncio.wait_for(reader.readline(), 10)
            line = request.strip()
            if line == b'STATUS':
                writer.write(self.status_payload())
                await writer.drain()
                return
            if line.startswith(b'GET /status HTTP/'):
                # Drain bounded HTTP request headers before responding.
                for _ in range(32):
                    header = await asyncio.wait_for(reader.readline(), 5)
                    if header in (b'', b'\r\n', b'\n'):
                        break
                body = self.status_payload()
                writer.write(
                    b'HTTP/1.1 200 OK\r\n'
                    b'Content-Type: application/json\r\n'
                    b'Cache-Control: no-store\r\n'
                    + f'Content-Length: {len(body)}\r\n'.encode()
                    + b'Connection: close\r\n\r\n'
                    + body
                )
                await writer.drain()
                return
            if line != b'ACQUIRE':
                writer.write(b'ERROR expected ACQUIRE or STATUS\n')
                return
            started = time.monotonic()
            # Completes when the client closes the connection: a waiter that
            # gives up leaves the queue, and a holder releases its slot.
            closed = asyncio.ensure_future(reader.read())
            waiter = asyncio.get_running_loop().create_future()
            self.waiting[waiter] = None
            self._grant_next()
            if not waiter.done():
                writer.write(f'QUEUED {len(self.waiting)}\n'.encode())
                await writer.drain()
                await asyncio.wait({waiter, closed}, return_when=asyncio.FIRST_COMPLETED)
                if closed.done():
                    return
            writer.write(b'GRANTED\n')
            await writer.drain()
            log('granted', waited_seconds=round(time.monotonic() - started, 1),
                active=self.active, waiting=len(self.waiting))
            await closed
        except (asyncio.TimeoutError, ConnectionError):
            pass
        finally:
            if closed is not None:
                closed.cancel()
            # A slot may have been granted while the QUEUED reply was draining,
            # even if that write failed or the handler was cancelled.
            if waiter in self.waiting:
                del self.waiting[waiter]
                waiter.cancel()
            elif waiter is not None:
                self.active -= 1
                log('released', active=self.active, waiting=len(self.waiting))
                self._grant_next()
            writer.close()


async def serve(port, slots):
    gate = Gate(slots)
    server = await asyncio.start_server(gate.handle, '0.0.0.0', port)
    log('serving', port=port, slots=slots)
    async with server:
        await server.serve_forever()


def acquire(address, deadline=None):
    """Return a connection that holds a slot, or None to run without admission."""
    host, _, port = address.rpartition(':')
    if host.startswith('[') and host.endswith(']'):
        host = host[1:-1]
    connection = None

    def remaining():
        if deadline is None:
            return None
        delay = deadline - time.monotonic()
        if delay <= 0:
            raise TimeoutError('heavy job admission deadline expired')
        return delay

    try:
        delay = remaining()
        connection = socket.create_connection((host, int(port)), timeout=min(3, delay) if delay is not None else 3)
        connection.sendall(b'ACQUIRE\n')
        stream = connection.makefile('rb')
        while True:
            connection.settimeout(remaining())
            line = stream.readline()
            if line.startswith(b'GRANTED'):
                return connection
            if line.startswith(b'QUEUED'):
                print(f'buzz-heavy: waiting for a heavy-job slot on this node '
                      f'(position {line.split()[1].decode()})', file=sys.stderr, flush=True)
                continue
            raise ConnectionError(line.decode(errors='replace').strip() or 'gate closed the connection')
    except (OSError, ValueError) as error:
        if connection is not None:
            connection.close()
        if deadline is not None and isinstance(error, TimeoutError):
            raise
        print(f'buzz-heavy: job gate unavailable ({error}); running without admission',
              file=sys.stderr, flush=True)
        return None


def receive(client, limit, timeout):
    deadline = time.monotonic() + timeout
    reply = b''
    while len(reply) < limit:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError('local enqueue unconfirmed')
        client.settimeout(remaining)
        chunk = client.recv(limit - len(reply))
        if not chunk:
            break
        reply += chunk
    return reply


def enqueue(path, body, isolated=False):
    """Submit one scope-free body to the local producer. Never retry an ambiguous write."""
    frame = json.dumps(body, separators=(',', ':')).encode() + b'\n'
    if not os.path.isabs(path) or len(frame) + (32 if isolated else 0) > 512:
        raise ValueError('invalid local event request')
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(0.1)
        client.connect(path)
        if isolated:
            # The Pod mounts the submission directory read-only in tools.
            # Confirm the peer before sending any observations.
            credentials = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('iII'))
            if struct.unpack('iII', credentials)[1] != AGENT_UID:
                raise ConnectionError('wrong local producer')
            challenge = receive(client, 32, 0.25)
            if len(challenge) != 32:
                raise ConnectionError('missing challenge')
            frame = challenge + frame
        client.sendall(frame)
        client.shutdown(socket.SHUT_WR)
        # A confirmation includes file and directory fsync. Bound the whole
        # reply, including EOF, even when a peer trickles one byte at a time.
        if receive(client, 4, 0.5) != b'OK\n':
            raise ConnectionError('local enqueue unconfirmed')


def event_warning(message):
    with contextlib.suppress(OSError, ValueError):
        print(f'buzz-heavy: {message}', file=sys.stderr, flush=True)


class JobEvents:
    """Time one outer runner. Keep socket I/O outside the slot and the worker deadline."""

    def __init__(self, env):
        # Detect the manager's mount, even if the listener has failed. No
        # socket path or launch data is passed through the tools environment.
        self.isolated = os.path.isdir(REPORT_DIRECTORY)
        self.path = (os.path.join(REPORT_DIRECTORY, 'submit.sock') if self.isolated
                     else env.get(EVENT_SOCKET))
        self.admission = None
        self.bypass = None
        self.duration_ms = None

    def acquire(self, address, deadline=None):
        if address in ('', 'off'):
            self.bypass = 'off'
            return None
        started = time.monotonic()
        try:
            slot = acquire(address, deadline)
        except TimeoutError:
            self.record_admission(started, 'timed_out')
            raise
        if slot is None:
            self.bypass = 'unavailable'
        else:
            self.record_admission(started, 'admitted')
        return slot

    def record_admission(self, started, outcome):
        self.admission = dict(kind='heavy_gate_admission', outcome=outcome,
                              wait_ms=round((time.monotonic() - started) * 1000))

    @contextlib.contextmanager
    def executing(self):
        started = time.monotonic()
        try:
            yield
        finally:
            self.duration_ms = round((time.monotonic() - started) * 1000)

    def finish(self, runner, outcome):
        if not self.path:
            return
        if self.bypass:
            event_warning(f'gate {self.bypass}')
        try:
            if self.isolated:
                admission = None
                if self.admission:
                    admission = dict(wait_ms=self.admission['wait_ms'], outcome=self.admission['outcome'])
                enqueue(self.path, dict(admission=admission, runner=runner, outcome=outcome,
                                        duration_ms=self.duration_ms), isolated=True)
                return
            if self.admission:
                enqueue(self.path, self.admission)
            enqueue(self.path, dict(kind='runner_result', runner=runner, outcome=outcome,
                                    duration_ms=self.duration_ms or 0))
            if self.duration_ms is not None:
                enqueue(self.path, dict(kind='work_split', idle_ms=0,
                                        observed_ms=self.duration_ms if self.bypass else 0,
                                        managed_ms=0 if self.bypass else self.duration_ms))
        except (OSError, ValueError):
            event_warning('local job event enqueue unconfirmed')


def node_capacity():
    # The gate admits work in *other* Pods. Its own cgroup is not the node.
    try:
        memory = os.sysconf('SC_PHYS_PAGES') * os.sysconf('SC_PAGE_SIZE')
    except (ValueError, OSError):
        memory = 0
    return os.cpu_count() or 1, max(0, memory)


def default_slots(cpus, memory):
    # Match Order Up's heavy lane and host reserve. Unknown sizes admit one.
    return max(1, min(cpus // 8, (memory // (1 << 30) - 3) // 12))


def cargo_jobs(cpus, memory, cgroup=Path('/sys/fs/cgroup')):
    # A compiler runs inside this Pod. Respect both affinity and quota.
    with contextlib.suppress(OSError, AttributeError):
        cpus = min(cpus, len(os.sched_getaffinity(0)))
    with contextlib.suppress(OSError, ValueError, ZeroDivisionError):
        quota, period = (cgroup / 'cpu.max').read_text().split()
        cpus = min(cpus, int(quota) // int(period))
    with contextlib.suppress(OSError, ValueError):
        memory = min(memory, int((cgroup / 'memory.max').read_text()))
    # Reserve headroom for the agent, linker and concurrent build scripts.
    return max(1, min(cpus, (memory // (1 << 30) - 1) // 2))


def set_cargo_jobs(command, env):
    if RUNNERS.get(command[0]) == 'cargo' and 'CARGO_BUILD_JOBS' not in env:
        env['CARGO_BUILD_JOBS'] = str(cargo_jobs(*node_capacity()))


def run(command):
    set_cargo_jobs(command, os.environ)
    address = os.environ.get('BUZZ_HEAVY_GATE', DEFAULT_GATE)
    events = JobEvents(os.environ)
    off = address in ('', 'off')
    if os.environ.get(HELD) or (off and not events.path):
        os.execvp(command[0], command)
    slot = events.acquire(address)
    env = os.environ.copy()
    env.pop(EVENT_SOCKET, None)
    if not off or events.isolated:
        env[HELD] = '1'
    outcome = 'errored'
    try:
        with events.executing():
            child = subprocess.Popen(command, env=env)
            for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                signal.signal(number, lambda received, _frame: child.send_signal(received))
            code = child.wait()
        outcome = 'passed' if code == 0 else 'failed'
    finally:
        if slot is not None:
            slot.close()
        events.finish(RUNNERS.get(command[0], 'heavy'), outcome)
    if off and code < 0:
        # With no gate we normally exec directly. Preserve waitpid's signal
        # status even though observation needed a parent to time the command.
        if -code != signal.SIGKILL:
            signal.signal(-code, signal.SIG_DFL)
        signal.raise_signal(-code)
    return 128 - code if code < 0 else code


def main(argv):
    if os.path.basename(argv[0]) == 'buzz-agent-gate':
        slots = (int(os.environ['BUZZ_HEAVY_SLOTS']) if 'BUZZ_HEAVY_SLOTS' in os.environ
                 else default_slots(*node_capacity()))
        port = int(os.environ.get('BUZZ_HEAVY_PORT', '7070'))
        if slots < 1:
            raise SystemExit('BUZZ_HEAVY_SLOTS must be at least 1')
        asyncio.run(serve(port, slots))
        return 0
    command = argv[1:]
    if command[:1] == ['--']:
        command = command[1:]
    if not command:
        raise SystemExit('usage: buzz-heavy [--] COMMAND [ARG...]')
    return run(command)


if __name__ == '__main__':
    sys.exit(main(sys.argv))
