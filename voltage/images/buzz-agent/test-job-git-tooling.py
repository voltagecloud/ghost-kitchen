"""Offline provider/client test for the opt-in Terraform Helm input delivery. Synthetic upstreams only."""
import contextlib
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from unittest.mock import patch

source = Path(os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git')
if os.environ.get('REQUIRE_PACKAGED_JOB_GIT') == '1':
    # Image run: the packaged program only, never a host fallback.
    assert source == Path('/usr/local/bin/buzz-job-git') and source.is_file(), 'packaged buzz-job-git missing'
elif not source.exists():
    source = Path(__file__).with_name('job-git.py')
lib = runpy.run_path(str(source))
Forge, Refused = lib['Forge'], lib['Refused']
G = lib['Forge'].dispatch.__globals__
ID = 'terraform-helm'

# The real checked-in installer is read beside this file, or from TERRAFORM_HELM_INSTALLER when the
# image test mounts the two files read-only at a test location. The image itself does not carry it.
INSTALLER = Path(os.environ.get('TERRAFORM_HELM_INSTALLER') or Path(__file__).with_name('terraform-helm.sh')).read_bytes()
ARCHIVE = bytes(range(256)) * 40
BODIES = {'/installer': INSTALLER, '/helm': ARCHIVE}


class Upstream(http.server.BaseHTTPRequestHandler):
    mode = {}
    seen = []

    def log_message(self, *args):
        pass

    def do_GET(self):
        Upstream.seen.append((self.path, dict(self.headers)))
        mode = Upstream.mode.get(self.path, 'ok')
        body = BODIES.get(self.path, b'x')
        if mode == 'redirect':
            self.send_response(302)
            self.send_header('Location', '/installer')
            self.end_headers()
            return
        if mode == 'missing':
            self.send_error(404)
            return
        if mode in ('hdrdrip', 'chunkdrip'):
            # Raw bytes dripped every 100 ms with no end: headers, or one chunk-size line's extension.
            try:
                if mode == 'hdrdrip':
                    self.wfile.write(b'HTTP/1.1 200 OK\r\n')
                    for index in range(100):
                        self.wfile.write(b'X-Drip-%d: 1\r\n' % index)
                        self.wfile.flush()
                        time.sleep(0.1)
                else:
                    self.wfile.write(b'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10;')
                    for index in range(100):
                        self.wfile.write(b'e')
                        self.wfile.flush()
                        time.sleep(0.1)
            except OSError:
                pass
            self.close_connection = True
            return
        if mode == 'tamper':
            body = bytes([body[0] ^ 1]) + body[1:]
        if mode == 'huge':
            body = body + b'z' * 70000
        self.send_response(200)
        if mode == 'short':
            self.send_header('Content-Length', str(len(body) + 100))
        elif mode != 'chunkless':
            self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        try:
            if mode == 'slow':
                for index in range(0, len(body), 64):
                    self.wfile.write(body[index:index + 64])
                    self.wfile.flush()
                    time.sleep(0.2)
            elif mode == 'hang':
                time.sleep(3)
            elif mode == 'dripstall':
                for index in range(3):  # a slow drip that eats part of the budget, then a stall
                    self.wfile.write(body[index * 64:(index + 1) * 64])
                    self.wfile.flush()
                    time.sleep(0.5)
                time.sleep(6)
            else:
                self.wfile.write(body)
        except OSError:
            pass
        self.close_connection = True


httpd = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
threading.Thread(target=httpd.serve_forever, daemon=True).start()
BASE = 'http://127.0.0.1:%d' % httpd.server_address[1]


def pinned():
    return (('terraform-helm.sh', BASE + '/installer', hashlib.sha256(INSTALLER).hexdigest(), 64 * 1024),
            ('helm-v3.17.3-linux-arm64.tar.gz', BASE + '/helm', hashlib.sha256(ARCHIVE).hexdigest(), 1 << 20))


def refused(fn, *args, reason=None, **kw):
    try:
        fn(*args, **kw)
    except Refused as error:
        assert reason is None or reason in str(error), (reason, str(error))
        return
    raise AssertionError('unsafe tooling request accepted')


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    key.write_text('not-a-real-key: this test never signs\n')
    home = root / 'home'
    (home / '.local').mkdir(parents=True)

    def make(name, **settings):
        private = root / ('private-' + name)
        private.mkdir()
        base = dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                    branch='order-up/pa-abcd-abcd', token='disposable-fixture',
                    identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text()))
        return Forge(private, dict(base, **settings))

    def deliver(forge, **extra):
        pack = tempfile.TemporaryFile()
        info = forge.dispatch(dict({'action': 'tooling', 'id': ID}, **extra), b'', pack)
        pack.seek(0)
        return info, pack

    patches = patch.dict(G, TOOLING_FILES=pinned(), TOOLING_SCHEME='http')
    patches.start()
    allowed = make('allowed', tooling=[ID])

    # Default deny: absent policy, a different ID, unknown fields and smuggled locations all refuse.
    status = allowed.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())
    assert status['tooling'] == [ID]
    for denied in (make('none'), make('null', tooling=None)):
        assert 'tooling' not in denied.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())
        refused(deliver, denied, reason='not approved')
    for index, bad in enumerate(([], [ID, ID], ['other'], 'terraform-helm', True)):
        refused(make, 'bad%d' % index, tooling=bad, reason='invalid tooling setting')
    for bad in (dict(id='other'), dict(url=BASE + '/x'), dict(sha256='0' * 64), dict(pr=1), dict(location='/etc')):
        refused(deliver, allowed, **bad)
    refused(allowed.dispatch, {'action': 'tooling'}, b'', tempfile.TemporaryFile(), reason='not approved')
    assert not Upstream.seen, 'a denied request reached the network'

    # Allowed delivery: anonymous, no redirects followed, exact bytes and sizes.
    info, pack = deliver(allowed)
    assert [m['name'] for m in info['files']] == [n for n, *_ in pinned()]
    assert info['size'] == len(INSTALLER) + len(ARCHIVE) == pack.seek(0, 2)
    pack.seek(0)
    assert pack.read() == INSTALLER + ARCHIVE
    assert [path for path, _ in Upstream.seen] == ['/installer', '/helm']
    for _, headers in Upstream.seen:
        lowered = {k.lower() for k in headers}
        assert not lowered & {'authorization', 'cookie', 'x-github-token'}, headers
    assert 'disposable-fixture' not in json.dumps(info)
    pack.seek(0)

    # Client install: read-only files, read-only directory, exact bytes.
    out = home / '.local' / 'helm-inputs'
    lib['install_tooling'](out, info, pack, home=home)
    assert (out / 'terraform-helm.sh').read_bytes() == INSTALLER
    assert (out / 'helm-v3.17.3-linux-arm64.tar.gz').read_bytes() == ARCHIVE
    assert sorted(p.name for p in out.iterdir()) == ['helm-v3.17.3-linux-arm64.tar.gz', 'terraform-helm.sh']
    assert (out.stat().st_mode & 0o222) == 0
    assert all((p.stat().st_mode & 0o777) == 0o444 for p in out.iterdir())
    out.chmod(0o755)

    def reinstall(target, mutate=None, data=None, **kw):
        info2, pack2 = deliver(allowed)
        raw = pack2.read() if data is None else data
        if mutate:
            raw = mutate(raw)
        info2 = dict(info2, **kw)
        existed = os.path.lexists(target)
        try:
            lib['install_tooling'](target, info2, io.BytesIO(raw), home=home)
        finally:
            # Something that was already there stays untouched; nothing new is left behind.
            assert os.path.lexists(target) == existed, 'partial install left behind or existing target removed'

    # Existing directory, existing link, links in the path, paths outside .local, inside Git: all refused.
    refused(reinstall, out)
    link = home / '.local' / 'link'
    link.symlink_to(root)
    refused(reinstall, link)
    refused(reinstall, link / 'inside')
    (home / '.local' / 'plain').mkdir()
    (home / '.local' / 'plain' / 'dangling').symlink_to(root / 'nowhere')
    for outside in (home / 'elsewhere', root / 'elsewhere', home / '.local', home / '.local' / '..' / 'up',
                    Path('/usr/local/bin/helm-inputs')):
        refused(reinstall, outside, reason='$HOME/.local' if '..' not in outside.parts else None)
    refused(reinstall, home / '.local' / 'plain' / 'dangling')
    assert not (root / 'nowhere').exists()
    refused(reinstall, home / '.local' / 'missing-parent' / 'child')
    repo = home / '.local' / 'repo'
    repo.mkdir()
    subprocess.run(['git', 'init', '-q', str(repo)], check=True)
    refused(reinstall, repo / 'inputs', reason='Git work tree')

    # Tampered, short, long, or misdescribed transfers are refused and leave nothing behind.
    target = home / '.local' / 'case'
    refused(reinstall, target, mutate=lambda b: b[:-1] + bytes([b[-1] ^ 1]), reason='checksum')
    refused(reinstall, target, mutate=lambda b: bytes([b[0] ^ 1]) + b[1:], reason='checksum')
    refused(reinstall, target, mutate=lambda b: b[:-5], reason='incomplete')
    refused(reinstall, target, mutate=lambda b: b + b'extra', reason='unexpected')
    refused(reinstall, target, data=b'', reason='incomplete')
    infos = deliver(allowed)[0]
    for field, value in (('id', 'other'), ('size', infos['size'] + 1), ('files', infos['files'][::-1]),
                         ('files', infos['files'][:1]),
                         ('files', [dict(infos['files'][0], name='../x')] + infos['files'][1:]),
                         ('files', [dict(infos['files'][0], sha256='0' * 64)] + infos['files'][1:]),
                         ('files', [dict(infos['files'][0], size=10**9)] + infos['files'][1:])):
        refused(reinstall, target, **{field: value}, reason='invalid tooling response')
    # A provider that lies about both size and checksum cannot widen the client's own pin.
    forged = dict(infos, files=[dict(infos['files'][0], sha256='1' * 64), infos['files'][1]])
    refused(reinstall, target, **{'files': forged['files']}, reason='invalid tooling response')

    # Upstream failures: nothing is released and no partial data crosses the boundary.
    def upstream_failure(path, mode, reason, **patch_values):
        Upstream.mode = {path: mode}
        with patch.dict(G, **patch_values):
            refused(deliver, allowed, reason=reason)
        Upstream.mode = {}

    for path in ('/installer', '/helm'):
        upstream_failure(path, 'redirect', 'unavailable')
        upstream_failure(path, 'missing', 'unavailable')
        upstream_failure(path, 'tamper', 'checksum')
        upstream_failure(path, 'short', 'incomplete')
    upstream_failure('/installer', 'huge', 'too large')
    upstream_failure('/helm', 'huge', 'too large', TOOLING_FILES=(pinned()[0], pinned()[1][:3] + (len(ARCHIVE) - 1,)))
    # No Content-Length: the byte bound still holds while streaming.
    Upstream.mode = {'/helm': 'chunkless'}
    with patch.dict(G, TOOLING_FILES=(pinned()[0], pinned()[1][:3] + (len(ARCHIVE) - 1,))):
        refused(deliver, allowed, reason='too large')
    Upstream.mode = {}
    upstream_failure('/helm', 'hang', 'unavailable', TOOLING_READ_SECONDS=1)
    upstream_failure('/helm', 'slow', 'timed out', TOOLING_FETCH_SECONDS=1)
    # A slow drip then a stall: the stalled receive is cut at the remaining fetch deadline,
    # not at the 15 second per-read timeout.
    Upstream.mode = {'/helm': 'dripstall'}
    started = time.time()
    with patch.dict(G, TOOLING_FETCH_SECONDS=2):
        refused(deliver, allowed)
    assert time.time() - started < 2.8, 'stalled receive outlived the fetch deadline'
    Upstream.mode = {}
    # The same stall is cut at grant expiry.
    Upstream.mode = {'/helm': 'dripstall'}
    lapse = make('lapse', tooling=[ID])
    lapse.expires = time.time() + 2.0
    started = time.time()
    refused(deliver, lapse)
    assert time.time() - started < 2.8, 'stalled receive outlived the grant'
    Upstream.mode = {}
    # Header drip then stall, and a chunk-extension drip: framing bytes arrive inside every
    # per-read limit, so only the absolute deadlines below HTTP parsing can cut them.
    for mode, kwargs, bound in (('hdrdrip', dict(TOOLING_FETCH_SECONDS=1), 1.8),
                                ('chunkdrip', dict(TOOLING_FETCH_SECONDS=1), 1.8)):
        Upstream.mode = {'/helm': mode}
        started = time.time()
        with patch.dict(G, **kwargs):
            refused(deliver, allowed, reason='timed out')
        assert time.time() - started < bound, mode + ' outlived the fetch deadline'
        Upstream.mode = {}
        Upstream.mode = {'/helm': mode}
        lapse = make('lapse-' + mode, tooling=[ID])
        lapse.expires = time.time() + 1.0
        started = time.time()
        refused(deliver, lapse, reason='expired')
        assert time.time() - started < bound, mode + ' outlived the grant'
        Upstream.mode = {}
    # Delayed connect, then a real TLS handshake that never completes. The whole connect plus
    # handshake stays inside the grant or fetch deadline, not the deadline again after connect.
    import types
    CONNECT_DELAY = 0.6

    class SlowConnect(socket.socket):
        def connect(self, address):
            time.sleep(CONNECT_DELAY)
            return super().connect(address)

    slow_socket = types.SimpleNamespace(**{k: v for k, v in vars(socket).items() if not k.startswith('__')})
    slow_socket.socket = SlowConnect
    stalled = socket.socket()
    stalled.bind(('127.0.0.1', 0))
    stalled.listen(8)
    stalled_in, stalled_conns = [], []

    def stall_server():
        while True:
            try:
                conn, _ = stalled.accept()
            except OSError:
                return
            stalled_conns.append(conn)  # reads the ClientHello, never answers
            conn.settimeout(3)
            try:
                stalled_in.append(conn.recv(65536))
            except OSError:
                pass
    threading.Thread(target=stall_server, daemon=True).start()
    stalled_files = (('terraform-helm.sh', 'https://127.0.0.1:%d/installer' % stalled.getsockname()[1],
                      hashlib.sha256(INSTALLER).hexdigest(), 64 * 1024), pinned()[1])
    for label, reason, forge, kwargs in (
            ('grant', 'expired', make('hs-grant', tooling=[ID]), dict(TOOLING_FETCH_SECONDS=60)),
            ('fetch', 'timed out', make('hs-fetch', tooling=[ID]), dict(TOOLING_FETCH_SECONDS=1.0))):
        if label == 'grant':
            forge.expires = time.time() + 1.0
        Upstream.seen.clear()
        stalled_in.clear()
        started = time.monotonic()
        with patch.dict(G, socket=slow_socket, TOOLING_SCHEME='https', TOOLING_FILES=stalled_files, **kwargs):
            refused(deliver, forge, reason=reason)
        elapsed = time.monotonic() - started
        print('handshake %s-limited: refused after %.2fs (budget 1.0s, connect delay %.1fs)' % (label, elapsed, CONNECT_DELAY))
        assert CONNECT_DELAY < elapsed < 1.3, (label, elapsed)
        assert not Upstream.seen and not any(b'GET ' in data for data in stalled_in)
    stalled.close()
    for conn in stalled_conns:
        conn.close()

    # Unreachable upstream (closed port).
    with patch.dict(G, TOOLING_FILES=(('terraform-helm.sh', 'http://127.0.0.1:9/installer', 'a' * 64, 1024),
                                      pinned()[1])):
        refused(deliver, allowed, reason='unavailable')
    # A non-HTTPS location is never fetched (the production scheme is https).
    Upstream.seen.clear()
    with patch.dict(G, TOOLING_SCHEME='https'):
        refused(deliver, allowed, reason='unavailable')
    assert not Upstream.seen

    # Expiry during the fetch.
    Upstream.mode = {'/helm': 'slow'}
    # Cross a whole second between Git init and config, then restore real time for delivery.
    real_git = Forge.git

    def setup_git(forge, *args, **kwargs):
        result = real_git(forge, *args, **kwargs)
        if args[0] == 'init':
            clock.return_value += 1
        return result

    with patch.object(time, 'time', return_value=int(time.time()) + 0.9) as clock, \
            patch.object(Forge, 'git', setup_git):
        short = make('short', tooling=[ID])
    Upstream.seen.clear()
    started = time.time()
    with patch.dict(G, TOOLING_FILES=(pinned()[0], pinned()[1][:3] + (len(ARCHIVE),))):
        short.expires = time.time() + 1.0
        refused(deliver, short, reason='expired')
    assert [path for path, _ in Upstream.seen] == ['/installer', '/helm']
    assert time.time() - started < 10
    Upstream.mode = {}
    # Expiry before the fetch even starts: nothing reaches the network.
    Upstream.seen.clear()
    expired = make('expired', tooling=[ID])
    expired.expires = time.time() - 1
    refused(deliver, expired, reason='expired')
    assert not Upstream.seen

    # Release-time recheck: an expiry between the fetch and the release is refused.
    gate = make('gate', tooling=[ID])
    real_fetch = gate.tooling_fetch
    fetched = []

    def fetch_then_expire(*args):
        size = real_fetch(*args)
        fetched.append(size)
        if len(fetched) == 2:
            gate.expires = time.time() - 1
        return size
    gate.tooling_fetch = fetch_then_expire
    refused(deliver, gate, reason='expired')

    # Expiry during transfer to the tools side: the socket reader stalls and the grant lapses.
    big = os.urandom(6 * 1024 * 1024)
    BODIES['/helm'] = big
    stall = make('stall', tooling=[ID])
    stall.expires = time.time() + 2
    big_files = (pinned()[0], ('helm-v3.17.3-linux-arm64.tar.gz', BASE + '/helm', hashlib.sha256(big).hexdigest(), 16 << 20))
    with patch.dict(G, TOOLING_FILES=big_files):
        info_big, pack_big = deliver(stall)
        left, right = socket.socketpair()
        right.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        started = time.time()
        refused(lib['send_source'], left, stall, info_big, pack_big)
        assert time.time() - started < 12
        left.close()
        right.close()
    BODIES['/helm'] = ARCHIVE

    # The real client and socket protocol, with the real handler.
    sock = root / 'job-git.sock'
    server = socket.socket(socket.AF_UNIX)
    server.bind(str(sock))
    server.listen(4)

    def serve_once(forge):
        conn, _ = server.accept()
        with conn:
            lib['handle'](conn, forge)

    def run_cli(*argv, forge=allowed):
        worker = threading.Thread(target=serve_once, args=(forge,), daemon=True)
        worker.start()
        buffer = io.StringIO()
        with patch.dict(lib['client'].__globals__, {'CLIENT': str(sock), 'peer': lambda *a: None}), \
                patch.dict(os.environ, {'HOME': str(home)}), \
                patch.object(sys, 'argv', ['buzz-job-git', *argv]), contextlib.redirect_stdout(buffer):
            try:
                lib['client']()
            finally:
                worker.join()
        return buffer.getvalue()

    cli = home / '.local' / 'cli-inputs'
    reply = json.loads(run_cli('tooling', ID, str(cli)))
    assert reply['id'] == ID and (cli / 'terraform-helm.sh').read_bytes() == INSTALLER
    assert (cli / 'helm-v3.17.3-linux-arm64.tar.gz').read_bytes() == ARCHIVE
    assert 'disposable-fixture' not in json.dumps(reply) and str(root) not in json.dumps(reply)
    assert json.loads(run_cli('status'))['tooling'] == [ID]
    # The unrelated run is denied end to end and discovery stays silent.
    denied_dir = home / '.local' / 'denied'
    refused(run_cli, 'tooling', ID, str(denied_dir), forge=make('cli-none'), reason='not approved')
    assert not denied_dir.exists()
    assert 'tooling' not in json.loads(run_cli('status', forge=make('cli-status')))
    # The command line cannot name another input.
    try:
        with patch.object(sys, 'argv', ['buzz-job-git', 'tooling', 'other', str(denied_dir)]), \
                contextlib.redirect_stderr(io.StringIO()):
            lib['client']()
    except SystemExit:
        pass
    else:
        raise AssertionError('arbitrary tooling name accepted')
    server.close()

    # The delivered installer still gates on its own pinned checksum (the synthetic archive is not Helm).
    mark = home / 'ran'
    run = subprocess.run(['sh', str(cli / 'terraform-helm.sh'), str(cli / 'helm-v3.17.3-linux-arm64.tar.gz'),
                          str(home / '.local' / 'helm')], env=dict(PATH=os.environ['PATH'], HOME=str(home)),
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    assert run.returncode != 0 and 'checksum mismatch' in run.stderr and not mark.exists()

    # No Helm anywhere except the explicit directories; cleanup of read-only directories works.
    assert sorted(p.name for p in (home / '.local').iterdir() if p.name.startswith(('helm', 'cli', 'case'))) == ['cli-inputs', 'helm-inputs']
    for leftover in (out, cli):
        leftover.chmod(0o755)
    patches.stop()
    shutil.rmtree(home)
print('PASS: tooling delivery default deny, pinned inputs, redirect/oversize/timeout/partial/tamper, expiry, client safety')
