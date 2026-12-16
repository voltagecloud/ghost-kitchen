#!/usr/bin/env python3
"""Sign a hosted Claude account runner in with Anthropic's own flow.

`serve` runs on the account's sign-in runner. It accepts one terminal
connection that presents the one-time connect token, runs the unmodified
`claude auth login` in a pseudo-terminal for it, then `claude auth status`.
It has no shell and runs no other program. The login stays in
CLAUDE_CONFIG_DIR on the account's volume. The Pod reports only
`{logged_in, auth_method, subscription_type}` as its termination message.

`connect` runs in the owner's Paseo terminal. It asks for the token without
echo and joins the terminal to the runner. Nothing here reads, prints, or
sends the Claude credential; the OAuth URL and code pass only between the
owner's terminal and the claude process.

With BUZZ_CLAUDE_SIGNIN_FLOW=browser, `serve` instead starts
`claude auth login` unattended and answers only the Sandbox manager on a
control port (`browser_serve`): the authorize URL and progress, and one
authorization code written to the login's terminal. PKCE keeps the URL safe
to relay: its verifier never leaves the claude process. The code is never
logged, stored, or kept after it is written. The browser login is staged
outside the account volume and copied onto it only after `claude auth
status` confirms a Claude subscription, so a cancelled, expired, failed or
unverifiable sign-in leaves the account's current login untouched.
"""
import argparse
import getpass
import hashlib
import hmac
import http.server
import json
import os
import pty
import re
import shutil
import select
import signal
import socket
import struct
import subprocess
import sys
import termios
import threading
import time
import tty
import urllib.parse

RESULT_PATH = '/dev/termination-log'
TOKEN_BYTES = 64
MAX_ATTEMPTS = 5
HANDSHAKE_SECONDS = 30
STATUS_SECONDS = 20
MAX_STATUS_BYTES = 32768
# Only these reach the claude process: nothing can select an API key,
# another provider, or another config directory.
PASSED_VARIABLES = ('PATH', 'LANG', 'LC_ALL', 'CLAUDE_CONFIG_DIR')
ROWS, COLUMNS = 40, 120
# Browser flow. The runner gives up a little before the manager's Pod
# deadline, so an abandoned sign-in ends here, without a result.
BROWSER_SECONDS = 840
# After the code is written, claude must finish within this time.
VERIFY_SECONDS = 90
MAX_OUTPUT_BYTES = 65536
MAX_REQUEST_BYTES = 2048
MAX_URL_BYTES = 4096
MAX_REFUSALS = 20
MAX_EMAIL_BYTES = 254
# Only Anthropic's own authorize pages are relayed.
AUTHORIZE_HOSTS = ('claude.com', 'claude.ai', 'platform.claude.com', 'console.anthropic.com')
ESCAPES = re.compile(r'\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[@-_]')
# A URL counts only once something ends it, so output split mid-URL is
# never read as a shorter URL.
AUTHORIZE_URL = re.compile(
    r'https://[A-Za-z0-9.-]+/[^\s"\'<>\x07\x1b]*oauth/authorize\?[^\s"\'<>\x07\x1b]+(?=[\s"\'<>\x07\x1b])')
CODE_PROMPT = 'paste code here'
# An authorization code as Claude's callback page shows it (`code#state`).
CODE = re.compile(r'[A-Za-z0-9._~#-]{8,1024}')


def claude_env(config_dir):
    env = {key: os.environ[key] for key in PASSED_VARIABLES if key in os.environ}
    env.update(CLAUDE_CONFIG_DIR=config_dir, HOME=config_dir, TERM='xterm-256color')
    return env


def outcome(stdout):
    """The fixed-shape result of `claude auth status` output. Nothing else."""
    try:
        status = json.loads(stdout)
    except ValueError:
        return {'logged_in': False, 'auth_method': None, 'subscription_type': None}
    if not isinstance(status, dict):
        status = {}
    method = status.get('authMethod')
    plan = status.get('subscriptionType')
    return {
        'logged_in': status.get('loggedIn') is True,
        'auth_method': method if isinstance(method, str) and len(method) <= 32 else None,
        'subscription_type': plan if isinstance(plan, str) and len(plan) <= 32 else None,
    }


def browser_outcome(stdout):
    """`outcome` plus the account's email, for the browser flow only: the
    manager that starts it uses the email as a default account name."""
    result = outcome(stdout)
    try:
        status = json.loads(stdout)
    except ValueError:
        status = None
    email = status.get('email') if isinstance(status, dict) else None
    valid = (isinstance(email, str) and 3 <= len(email) <= MAX_EMAIL_BYTES
             and email.count('@') == 1 and email.isprintable() and ' ' not in email)
    result['email'] = email if valid else None
    return result


def subscribed(result):
    return result['logged_in'] and result['auth_method'] == 'claude.ai'


def auth_status(config_dir, claude='claude', shape=outcome):
    try:
        done = subprocess.run([claude, 'auth', 'status'], env=claude_env(config_dir),
                              capture_output=True, timeout=STATUS_SECONDS, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return shape('')
    return shape(done.stdout[:MAX_STATUS_BYTES].decode('utf-8', 'replace'))


def conclusive(stdout):
    """Whether `claude auth status` output is a status at all: a JSON object
    that states loggedIn. Anything else (no output, a crash, a timeout)
    says nothing about the login."""
    try:
        status = json.loads(stdout)
    except ValueError:
        return False
    return isinstance(status, dict) and isinstance(status.get('loggedIn'), bool)


def bounded_status(config_dir, claude):
    """`claude auth status` stdout, read with a byte bound while it runs.
    Stderr is discarded. None if it overflows, times out, or cannot run."""
    try:
        child = subprocess.Popen([claude, 'auth', 'status'], env=claude_env(config_dir),
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL)
    except OSError:
        return None
    deadline = time.monotonic() + STATUS_SECONDS
    output = b''
    try:
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            ready, _, _ = select.select([child.stdout], [], [], left)
            if not ready:
                continue
            data = os.read(child.stdout.fileno(), 4096)
            if not data:
                break
            output += data
            if len(output) > MAX_STATUS_BYTES:
                return None
        child.wait(timeout=max(deadline - time.monotonic(), 0.1))
    except (OSError, subprocess.TimeoutExpired):
        return None
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        child.stdout.close()
    return output.decode('utf-8', 'replace')


def browser_status(config_dir, claude='claude'):
    """`browser_outcome` of the staged login, with `inconclusive` set when
    the check did not produce a status."""
    stdout = bounded_status(config_dir, claude) or ''
    result = browser_outcome(stdout)
    result['inconclusive'] = not conclusive(stdout)
    if result['inconclusive']:
        result.update(logged_in=False, auth_method=None, subscription_type=None, email=None)
    return result


# The login's files, in commit order: the credential last, so a copy that
# stops early leaves the current credential in place. Nothing else that
# claude writes during sign-in reaches the account volume.
LOGIN_FILES = ('.claude.json', '.credentials.json')


class Commit:
    """The one decision between a cancel and the login reaching the account
    volume. A control-port cancel and the renames in `promote` take the same
    lock, so a cancel either stops the promotion or learns it already
    happened. SIGTERM only sets `cancelled`: a signal handler takes no lock."""

    def __init__(self, cancelled=None):
        self.lock = threading.Lock()
        self.cancelled = cancelled or threading.Event()
        self.promoted = False

    def cancel(self):
        """Cancel unless the login was already promoted. True if cancelled."""
        with self.lock:
            if self.promoted:
                return False
            self.cancelled.set()
            return True


def promote(staging, config_dir, commit=None):
    """Copy the staged login onto the account volume. Every file is copied
    beside its target first; only then, unless `commit` was cancelled, is
    each renamed over it, the credential last, under the commit lock.
    Raises OSError, after removing any partial copy."""
    commit = commit or Commit()
    staged = os.path.join(staging, '.credentials.json')
    if not os.path.isfile(staged) or os.path.islink(staged):
        raise OSError('the staged login has no credential')
    prepared = []
    try:
        for name in LOGIN_FILES:
            source = os.path.join(staging, name)
            if not os.path.isfile(source) or os.path.islink(source):
                continue
            partial = os.path.join(config_dir, name + '.signin-partial')
            shutil.copyfile(source, partial, follow_symlinks=False)
            os.chmod(partial, 0o600)
            prepared.append((partial, os.path.join(config_dir, name)))
        with commit.lock:
            if commit.cancelled.is_set():
                raise OSError('the sign-in was cancelled')
            for partial, target in prepared:
                os.replace(partial, target)
            commit.promoted = True
    finally:
        for partial, _ in prepared:
            try:
                os.unlink(partial)
            except FileNotFoundError:
                pass


def handshake(connection, digest):
    """Read one token line and compare its hash in constant time."""
    connection.settimeout(HANDSHAKE_SECONDS)
    line = b''
    while not line.endswith(b'\n') and len(line) <= TOKEN_BYTES + 2:
        chunk = connection.recv(1)
        if not chunk:
            break
        line += chunk
    connection.settimeout(None)
    presented = hashlib.sha256(line.strip()).hexdigest()
    return hmac.compare_digest(presented, digest)


def bridge(connection, fd, pid):
    """Join the connection to the child's terminal until the child exits."""
    while True:
        try:
            ready, _, _ = select.select([connection, fd], [], [], 1.0)
        except InterruptedError:
            continue
        if fd in ready:
            try:
                data = os.read(fd, 4096)
            except OSError:
                data = b''
            if not data:
                break
            connection.sendall(data)
        if connection in ready:
            data = connection.recv(4096)
            if not data:
                os.kill(pid, signal.SIGTERM)
                break
            os.write(fd, data)
        finished, _ = os.waitpid(pid, os.WNOHANG)
        if finished:
            break
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass


def login(connection, config_dir, claude):
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe(claude, [claude, 'auth', 'login'], claude_env(config_dir))
    import fcntl
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', ROWS, COLUMNS, 0, 0))
    bridge(connection, fd, pid)
    os.close(fd)


def serve(port, digest, config_dir, claude='claude', result_path=RESULT_PATH):
    listener = socket.create_server(('0.0.0.0', port))
    # Only a completed `claude auth status` is reported. A runner that ends
    # without one (abandoned, stopped, or refused every token) writes no
    # result, so the account keeps its status.
    result = None
    try:
        for _ in range(MAX_ATTEMPTS):
            connection, _ = listener.accept()
            with connection:
                try:
                    accepted = handshake(connection, digest)
                except (OSError, socket.timeout):
                    accepted = False
                if not accepted:
                    try:
                        connection.sendall(b'Connect token refused.\r\n')
                    except OSError:
                        pass
                    continue
                try:
                    login(connection, config_dir, claude)
                except OSError:
                    pass
                # The login's own result decides, whatever happened to the terminal.
                result = auth_status(config_dir, claude)
                summary = ('Signed in with a Claude subscription. Return to Ghost Kitchen Setup.'
                           if subscribed(result) else
                           'Not signed in with a Claude subscription. Start sign-in again in Ghost Kitchen Setup.')
                try:
                    connection.sendall(b'\r\n' + summary.encode() + b'\r\n')
                except OSError:
                    pass
                break
    finally:
        listener.close()
        if result is not None:
            with open(result_path, 'w', encoding='utf-8') as handle:
                handle.write(json.dumps(result, separators=(',', ':')))
    return result


def authorize_url(text):
    """The first Anthropic authorize URL in terminal output, or None."""
    for match in AUTHORIZE_URL.finditer(ESCAPES.sub('', text)):
        url = match.group(0)
        parsed = urllib.parse.urlsplit(url)
        if len(url) <= MAX_URL_BYTES and parsed.hostname in AUTHORIZE_HOSTS and not parsed.port:
            return url
    return None


def asks_for_code(text):
    return CODE_PROMPT in ESCAPES.sub('', text).lower()


class Login:
    """`claude auth login` in a pseudo-terminal, read without a person.

    Output is kept, bounded, only until the code is written: from then on
    the terminal echoes the code, so output is read and dropped.
    """

    def __init__(self, config_dir, claude):
        self.lock = threading.Lock()
        self.output = ''
        self.url = None
        self.prompted = False
        self.code_written = False
        self.code_at = None
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.execvpe(claude, [claude, 'auth', 'login'], claude_env(config_dir))
        import fcntl
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack('HHHH', ROWS, COLUMNS, 0, 0))

    def state(self):
        with self.lock:
            if self.code_written:
                return {'state': 'verifying', 'url': None, 'needs_code': False}
            if self.url is None:
                return {'state': 'starting', 'url': None, 'needs_code': False}
            return {'state': 'waiting_for_code' if self.prompted else 'waiting_for_browser',
                    'url': self.url, 'needs_code': self.prompted}

    def read(self, data):
        with self.lock:
            if self.code_written:
                return
            self.output = (self.output + data.decode('utf-8', 'replace'))[-MAX_OUTPUT_BYTES:]
            if self.url is None:
                self.url = authorize_url(self.output)
            self.prompted = self.prompted or asks_for_code(self.output)

    def write_code(self, code):
        """Write one code to the login's terminal. Single use."""
        with self.lock:
            if self.code_written or not self.prompted:
                return False
            self.code_written = True
            self.code_at = time.monotonic()
            self.output = ''
        os.write(self.fd, code.encode('ascii') + b'\r')
        return True

    def run(self, deadline, cancelled=None):
        """Read until claude exits. False if it was stopped for time or
        `cancelled`."""
        while True:
            now = time.monotonic()
            with self.lock:
                verify_by = self.code_at + VERIFY_SECONDS if self.code_at else None
            if (now >= deadline or (verify_by is not None and now >= verify_by)
                    or (cancelled is not None and cancelled.is_set())):
                self.stop()
                return False
            try:
                ready, _, _ = select.select([self.fd], [], [], 1.0)
            except InterruptedError:
                continue
            if self.fd in ready:
                try:
                    data = os.read(self.fd, 4096)
                except OSError:
                    data = b''
                if not data:
                    break
                self.read(data)
            finished, _ = os.waitpid(self.pid, os.WNOHANG)
            if finished:
                self.pid = None
                break
        self.stop()
        return True

    def stop(self):
        if self.pid is not None:
            try:
                os.kill(self.pid, signal.SIGTERM)
                os.waitpid(self.pid, 0)
            except (ProcessLookupError, ChildProcessError):
                pass
            self.pid = None
        try:
            os.close(self.fd)
        except OSError:
            pass


def control_handler(login, digest, commit=None):
    """The manager's control endpoint: GET /status, POST /code, and POST
    /cancel, which answers 409 once the login has reached the account
    volume. Every request presents the control token; its hash must match."""
    commit = commit or Commit()
    refusals = [0]

    class Control(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            # Nothing about a request is logged: a code may be in its body.
            pass

        def reply(self, status, body):
            data = json.dumps(body, separators=(',', ':')).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def allowed(self):
            if refusals[0] >= MAX_REFUSALS:
                return False
            presented = self.headers.get('Authorization', '')
            token = presented[7:] if presented.startswith('Bearer ') else ''
            if hmac.compare_digest(hashlib.sha256(token.encode()).hexdigest(), digest):
                return True
            refusals[0] += 1
            return False

        def do_GET(self):
            if not self.allowed():
                return self.reply(403, {'error': 'refused'})
            if self.path != '/status':
                return self.reply(404, {'error': 'not found'})
            self.reply(200, login.state())

        def do_POST(self):
            if not self.allowed():
                return self.reply(403, {'error': 'refused'})
            if self.path == '/cancel':
                if not commit.cancel():
                    return self.reply(409, {'error': 'already promoted'})
                return self.reply(200, login.state())
            if self.path != '/code':
                return self.reply(404, {'error': 'not found'})
            try:
                length = int(self.headers.get('Content-Length', '0'))
            except ValueError:
                length = -1
            if not 0 < length <= MAX_REQUEST_BYTES:
                return self.reply(400, {'error': 'invalid'})
            try:
                code = json.loads(self.rfile.read(length)).get('code')
            except (ValueError, AttributeError):
                code = None
            if not isinstance(code, str) or not CODE.fullmatch(code.strip()):
                return self.reply(400, {'error': 'invalid'})
            written = login.write_code(code.strip())
            if not written:
                return self.reply(409, {'error': 'not waiting for a code'})
            self.reply(200, login.state())

    return Control


def browser_serve(port, digest, config_dir, staging, claude='claude', result_path=RESULT_PATH,
                  seconds=BROWSER_SECONDS, cancelled=None):
    """Run the browser sign-in in `staging`, an empty directory off the
    account volume. Writes a result only when claude finished on its own;
    a timed-out sign-in writes none. A confirmed subscription is copied onto
    `config_dir` before its result is written; a status check that produced
    nothing, or a failed copy, is reported as `inconclusive`. Once
    `cancelled` is set (the Pod is being deleted: Cancel sign-in), nothing
    reaches the account volume and no result is written."""
    commit = Commit(cancelled)
    cancelled = commit.cancelled
    login = Login(staging, claude)
    server = http.server.ThreadingHTTPServer(('0.0.0.0', port), control_handler(login, digest, commit))
    server.daemon_threads = True
    serving = threading.Thread(target=server.serve_forever, daemon=True)
    serving.start()
    result = None
    try:
        finished = login.run(time.monotonic() + seconds, cancelled)
        if finished and not cancelled.is_set():
            result = browser_status(staging, claude)
            if subscribed(result) and not cancelled.is_set():
                try:
                    promote(staging, config_dir, commit)
                except OSError:
                    result.update(logged_in=False, auth_method=None, subscription_type=None,
                                  email=None, inconclusive=True)
            if cancelled.is_set():
                result = None
    finally:
        server.shutdown()
        server.server_close()
        if result is not None:
            with open(result_path, 'w', encoding='utf-8') as handle:
                handle.write(json.dumps(result, separators=(',', ':')))
    return result


def cancel_on_sigterm():
    """An event set when the Pod is deleted. The runner is PID 1, which the
    kernel spares default-action signals, so SIGTERM needs a handler."""
    cancelled = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: cancelled.set())
    return cancelled


def connect(address, port, token):
    with socket.create_connection((address, port), timeout=HANDSHAKE_SECONDS) as connection:
        connection.settimeout(None)
        connection.sendall(token.encode() + b'\n')
        interactive = sys.stdin.isatty()
        saved = termios.tcgetattr(sys.stdin) if interactive else None
        try:
            if interactive:
                tty.setraw(sys.stdin)
            while True:
                ready, _, _ = select.select([connection, sys.stdin], [], [])
                if connection in ready:
                    data = connection.recv(4096)
                    if not data:
                        break
                    os.write(sys.stdout.fileno(), data)
                if sys.stdin in ready:
                    data = os.read(sys.stdin.fileno(), 4096)
                    if not data:
                        connection.shutdown(socket.SHUT_WR)
                        continue
                    connection.sendall(data)
        finally:
            if saved is not None:
                termios.tcsetattr(sys.stdin, termios.TCSADRAIN, saved)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    actions = parser.add_subparsers(dest='action', required=True)
    actions.add_parser('serve', help='Run on the sign-in runner')
    connector = actions.add_parser('connect', help='Join a sign-in runner from a terminal')
    connector.add_argument('address')
    connector.add_argument('--port', type=int, default=7681)
    args = parser.parse_args()
    if args.action == 'serve' and os.environ.get('BUZZ_CLAUDE_SIGNIN_FLOW') == 'browser':
        digest = os.environ['BUZZ_CLAUDE_SIGNIN_CONTROL_SHA256']
        port = int(os.environ.get('BUZZ_CLAUDE_SIGNIN_CONTROL_PORT', '7682'))
        result = browser_serve(port, digest, os.environ['CLAUDE_CONFIG_DIR'],
                               os.environ['BUZZ_CLAUDE_SIGNIN_STAGING'],
                               cancelled=cancel_on_sigterm())
        sys.exit(0 if result is not None and subscribed(result) else 1)
    if args.action == 'serve':
        digest = os.environ['BUZZ_CLAUDE_SIGNIN_TOKEN_SHA256']
        port = int(os.environ.get('BUZZ_CLAUDE_SIGNIN_PORT', '7681'))
        config_dir = os.environ['CLAUDE_CONFIG_DIR']
        result = serve(port, digest, config_dir)
        sys.exit(0 if result is not None and subscribed(result) else 1)
    token = getpass.getpass('Connect token from Ghost Kitchen Setup: ').strip()
    connect(args.address, args.port, token)


if __name__ == '__main__':
    main()
