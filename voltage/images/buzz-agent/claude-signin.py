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
import base64
import codecs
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
import tempfile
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
UNIFIED_PASSED_VARIABLES = ('PATH', 'LANG', 'LC_ALL')
ROWS, COLUMNS = 40, 120
UNIFIED_COLUMNS = 512
# Browser flow. The runner gives up a little before the manager's Pod
# deadline, so an abandoned sign-in ends here, without a result.
BROWSER_SECONDS = 840
# After the code is written, the CLI must finish within this time.
VERIFY_SECONDS = 90
# After verification succeeds, wait this long for the manager's one-shot POST /result.
CLAIM_SECONDS = 120
MAX_OUTPUT_BYTES = 65536
MAX_REQUEST_BYTES = 2048
MAX_URL_BYTES = 4096
MAX_REFUSALS = 20
MAX_EMAIL_BYTES = 254
MAX_TOKEN_BYTES = 8192
MAX_AUTH_FILE_BYTES = 16384
MAX_GEMINI_TOKEN_BYTES = 6144
MAX_GROK_AUTH_BYTES = 6144
PROVIDERS = ('claude', 'codex', 'gemini', 'grok')
# Only Anthropic's own authorize pages are relayed for Claude.
AUTHORIZE_HOSTS = ('claude.com', 'claude.ai', 'platform.claude.com', 'console.anthropic.com')
GROK_DEVICE_HOSTS = ('accounts.x.ai', 'auth.x.ai')
ESCAPES = re.compile(r'\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[@-_]')
# A URL counts only once something ends it, so output split mid-URL is
# never read as a shorter URL.
AUTHORIZE_URL = re.compile(
    r'https://[A-Za-z0-9.-]+/[^\s"\'<>\x07\x1b]*oauth/authorize\?[^\s"\'<>\x07\x1b]+(?=[\s"\'<>\x07\x1b])')
GEMINI_AUTHORIZE_URL = re.compile(
    r'https://accounts\.google\.com/o/oauth2/[^\s"\'<>\x07\x1b]+(?=[\s"\'<>\x07\x1b])')
GROK_DEVICE_URL_RE = re.compile(
    r'https://(?:accounts|auth)\.x\.ai/oauth2/device(?:/[^\s"\'<>\x07\x1b]*)?(?:\?[^\s"\'<>\x07\x1b]+)?(?=[\s"\'<>\x07\x1b])')
CODEX_DEVICE_URL = 'https://auth.openai.com/codex/device'
CODEX_DEVICE_URL_RE = re.compile(
    r'https://auth\.openai\.com/codex/device(?=[/\s"\'<>\x07\x1b]|$)')
CODEX_USER_CODE_RE = re.compile(r'(?<![A-Za-z0-9-])([A-Z0-9]{4,5}-[A-Z0-9]{4,6})(?![A-Za-z0-9-])')
CODE_PROMPT = 'paste code here'
GEMINI_CODE_PROMPTS = ('paste', 'authorization code', 'enter code', 'verification code', 'code:')
# An authorization code as Claude's callback page shows it (`code#state`).
CODE = re.compile(r'[A-Za-z0-9._~#-]{8,1024}')
# Google OAuth authorization codes include `/` (e.g. `4/0A...`).
GEMINI_CODE = re.compile(r'[A-Za-z0-9._~#/%+=-]{8,1024}')
CLAUDE_SETUP_TOKEN = re.compile(r'sk-ant-oat01-[A-Za-z0-9_-]{16,8000}')
AGY_SIGNED_IN = re.compile(
    r'Signed in as ([A-Za-z0-9._%+-]{1,64}@([a-z0-9-]{1,63}(?:\.[a-z0-9-]{1,63})+)) \(Google OAuth\)\.')
GEMINI_DOMAINS = ('voltage.cloud',)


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



# Claude Code reads a long burst of input as a paste and keeps a carriage
# return inside the burst as part of the pasted text, so the code is never
# submitted. Enter goes in a separate write after a short pause.
PASTE_SETTLE_SECONDS = 0.5


def submit_code(fd, code, write=os.write, pause=time.sleep):
    """Type `code` into the terminal at `fd`, then press Enter."""
    write(fd, code.encode('ascii'))
    pause(PASTE_SETTLE_SECONDS)
    write(fd, b'\r')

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


def authorize_url_for(provider, text):
    """The first provider-appropriate authorize or device URL in output."""
    if provider == 'claude':
        return authorize_url(text)
    plain = ESCAPES.sub('', text)
    if provider == 'gemini':
        for match in GEMINI_AUTHORIZE_URL.finditer(plain):
            url = match.group(0)
            parsed = urllib.parse.urlsplit(url)
            if (len(url) <= MAX_URL_BYTES and parsed.scheme == 'https'
                    and parsed.hostname == 'accounts.google.com' and not parsed.port
                    and parsed.path.startswith('/o/oauth2/') and parsed.query):
                return url
        return None
    if provider == 'codex':
        if CODEX_DEVICE_URL_RE.search(plain):
            return CODEX_DEVICE_URL
        return None
    if provider == 'grok':
        for match in GROK_DEVICE_URL_RE.finditer(plain):
            url = match.group(0)
            parsed = urllib.parse.urlsplit(url)
            if (len(url) <= MAX_URL_BYTES and parsed.scheme == 'https'
                    and parsed.hostname in GROK_DEVICE_HOSTS
                    and (parsed.path == '/oauth2/device' or parsed.path.startswith('/oauth2/device/'))
                    and not parsed.port and not parsed.username
                    and not parsed.password and not parsed.fragment):
                return url
        return None
    return None


def codex_user_code(text):
    """The device user code from `codex login --device-auth` output, or None."""
    plain = ESCAPES.sub('', text)
    match = CODEX_USER_CODE_RE.search(plain)
    return match.group(1) if match else None


def asks_for_code(text, provider='claude'):
    # Claude Code's full-screen renderer (`setup-token`) positions each word
    # with a cursor escape instead of printing spaces, so an escape counts as
    # a word break here.
    plain = ' '.join(ESCAPES.sub(' ', text).lower().split())
    if provider == 'claude':
        return CODE_PROMPT in plain
    if provider == 'gemini':
        return any(prompt in plain for prompt in GEMINI_CODE_PROMPTS)
    return False


def valid_code(provider, code):
    if not isinstance(code, str):
        return False
    if provider == 'claude':
        return CODE.fullmatch(code) is not None
    if provider == 'gemini':
        return GEMINI_CODE.fullmatch(code) is not None
    return False


def valid_email(value):
    return (isinstance(value, str) and 3 <= len(value) <= MAX_EMAIL_BYTES
            and value.count('@') == 1 and value.isprintable() and ' ' not in value)


def valid_token(value):
    return (isinstance(value, str) and 0 < len(value) <= MAX_TOKEN_BYTES
            and not any(ch.isspace() or ord(ch) < 32 for ch in value))


def jwt_claims(bearer):
    """Decode the payload JSON of a JWT without logging it. None if invalid."""
    if not valid_token(bearer):
        return None
    parts = bearer.split('.')
    if len(parts) != 3 or not parts[1]:
        return None
    padded = parts[1] + '=' * (-len(parts[1]) % 4)
    try:
        data = base64.urlsafe_b64decode(padded.encode('ascii'))
        claims = json.loads(data)
    except (ValueError, UnicodeError):
        return None
    return claims if isinstance(claims, dict) else None


def provider_env(provider, scratch):
    """Clean environment for one unified volume-less sign-in CLI."""
    env = {key: os.environ[key] for key in UNIFIED_PASSED_VARIABLES if key in os.environ}
    env['HOME'] = scratch
    env['TERM'] = 'xterm-256color'
    if provider == 'claude':
        env['CLAUDE_CONFIG_DIR'] = scratch
    elif provider == 'codex':
        env['CODEX_HOME'] = scratch
    elif provider == 'gemini':
        # agy 1.6.5's unified login prompts for a plan and writes a different
        # token file. Hosted accounts use the single-code Google OAuth flow.
        env['AGY_UNIFIED_LOGIN'] = 'false'
    elif provider == 'grok':
        env['GROK_HOME'] = os.path.join(scratch, '.grok')
    return env


def bounded_read_file(path, limit):
    """Read a regular non-symlink file up to `limit` bytes, or None."""
    try:
        st = os.lstat(path)
    except OSError:
        return None
    if not os.path.isfile(path) or os.path.islink(path) or st.st_size > limit:
        return None
    try:
        with open(path, 'rb') as handle:
            raw = handle.read(limit + 1)
    except OSError:
        return None
    return raw if len(raw) <= limit else None


def bounded_command_stdout(argv, env, limit=MAX_STATUS_BYTES, timeout=STATUS_SECONDS):
    """Run a command with DEVNULL stdin/stderr and bounded stdout read."""
    try:
        child = subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except OSError:
        return None, None
    deadline = time.monotonic() + timeout
    output = b''
    try:
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return None, None
            ready, _, _ = select.select([child.stdout], [], [], left)
            if not ready:
                continue
            data = os.read(child.stdout.fileno(), 4096)
            if not data:
                break
            output += data
            if len(output) > limit:
                return None, None
        code = child.wait(timeout=max(deadline - time.monotonic(), 0.1))
    except (OSError, subprocess.TimeoutExpired):
        return None, None
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        child.stdout.close()
    return code, output.decode('utf-8', 'replace')


# CSI: parameter bytes 0x30-0x3F, intermediates 0x20-0x2F, final 0x40-0x7E.
CSI = re.compile(r'\x1b\[([0-?]*)[ -/]*([@-~])')
# OSC: ended by BEL or ST.
OSC = re.compile(r'\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)')
# ESC with intermediates, such as a character set designation (`\x1b(B`).
ESC_SEQUENCE = re.compile(r'\x1b[ -/]+[0-~]')
MAX_PENDING = 8192


class Screen:
    """The cells a terminal would show after `feed`, kept in memory only.

    Claude Code's renderer redraws only cells that change and jumps over
    unchanged ones with cursor escapes, so a line can be read correctly only
    from the screen it leaves behind, not from its output with escapes removed.
    An escape sequence split across reads waits in `pending` until it ends;
    one longer than MAX_PENDING is dropped, never drawn. Bounded to MAX_ROWS
    by the PTY's width.
    """

    MAX_ROWS = 512
    MAX_COLUMNS = UNIFIED_COLUMNS

    def __init__(self, rows=ROWS):
        self.height = rows
        self.cells = {}
        self.row = self.col = self.bottom = 0
        self.saved = (0, 0)
        self.pending = ''
        self.discarding = False

    def _top(self):
        return max(0, self.bottom - self.height + 1)

    def _move(self, row, col):
        self.row = min(max(0, row), self.MAX_ROWS - 1)
        self.col = min(max(0, col), self.MAX_COLUMNS)
        self.bottom = max(self.bottom, self.row)

    def _put(self, char):
        if self.col < self.MAX_COLUMNS:
            self.cells.setdefault(self.row, {})[self.col] = char
        self._move(self.row, self.col + 1)

    def _erase_line(self, mode):
        line = self.cells.get(self.row, {})
        for col in list(line):
            if mode == 2 or (mode == 0 and col >= self.col) or (mode == 1 and col <= self.col):
                del line[col]

    def _csi(self, params, final):
        if params[:1] in ('<', '=', '>', '?') and final not in 'hl':
            return  # private sequences do not move the cursor
        fields = params.lstrip('<=>?').split(';') if params else []
        args = [int(f) if f.isdigit() else 0 for f in fields]
        n = args[0] if args and args[0] else 1
        if final == 'G':
            self._move(self.row, n - 1)
        elif final in 'Hf':
            col = args[1] if len(args) > 1 and args[1] else 1
            self._move(self._top() + n - 1, col - 1)
        elif final == 'C':
            self._move(self.row, self.col + n)
        elif final == 'D':
            self._move(self.row, self.col - n)
        elif final == 'A':
            self._move(self.row - n, self.col)
        elif final == 'B':
            self._move(self.row + n, self.col)
        elif final == 'E':
            self._move(self.row + n, 0)
        elif final == 'F':
            self._move(self.row - n, 0)
        elif final == 'K':
            self._erase_line(args[0] if args else 0)
        elif final == 'J':
            mode = args[0] if args else 0
            for row in list(self.cells):
                if mode == 2 or (mode == 0 and row > self.row) or (mode == 1 and row < self.row):
                    del self.cells[row]
            if mode != 2:
                self._erase_line(mode)

    def _escape(self, text, at):
        """Handle the escape at `at`. Returns the index after it, or None if
        it is incomplete (the caller keeps the rest in `pending`)."""
        if at + 1 >= len(text):
            return None
        kind = text[at + 1]
        if kind == ']':
            match = OSC.match(text, at)
            return match.end() if match else None
        if kind == '[':
            match = CSI.match(text, at)
            if match:
                self._csi(match.group(1), match.group(2))
                return match.end()
            # Incomplete only if every byte so far could still be a CSI.
            return None if re.fullmatch(r'\x1b\[[0-?]*[ -/]*', text[at:]) else at + 2
        if ' ' <= kind <= '/':
            match = ESC_SEQUENCE.match(text, at)
            if match:
                return match.end()
            return None if re.fullmatch(r'\x1b[ -/]+', text[at:]) else at + 2
        if kind == '7':
            self.saved = (self.row, self.col)
        elif kind == '8':
            self._move(*self.saved)
        return at + 2

    def feed(self, text):
        if self.discarding:
            # Drop an over-long sequence until it ends (BEL, ST or a final byte).
            text, self.pending = self.pending + text, ''
            ends = [i for i in (text.find('\x07'), text.find('\x1b\\')) if i >= 0]
            if not ends:
                # Keep a trailing ESC: it may begin an ST split across reads.
                self.pending = '\x1b' if text.endswith('\x1b') else ''
                return
            cut = min(ends)
            text = text[cut + (1 if text[cut] == '\x07' else 2):]
            self.discarding = False
        text, self.pending = self.pending + text, ''
        at = 0
        while at < len(text):
            char = text[at]
            if char == '\x1b':
                after = self._escape(text, at)
                if after is None:
                    rest = text[at:]
                    if len(rest) > MAX_PENDING:
                        self.discarding = rest[1:2] == ']'
                    else:
                        self.pending = rest
                    return
                at = after
                continue
            if char == '\r':
                self._move(self.row, 0)
            elif char == '\n':
                self._move(self.row + 1, self.col)
            elif char == '\b':
                self._move(self.row, self.col - 1)
            elif char >= ' ':
                self._put(char)
            at += 1

    def lines(self):
        out = []
        for row in sorted(self.cells):
            line = self.cells[row]
            if line:
                width = max(line) + 1
                out.append(''.join(line.get(col, ' ') for col in range(width)))
        return out


def extract_claude_setup_token(text, screen_lines=None):
    """Extract a `claude setup-token` (`sk-ant-oat01-...`) from PTY output.

    With `screen_lines` (the unified flow), read only the rendered screen:
    escape-stripped output can drop the token's characters that the renderer
    skipped because the screen already showed them.
    """
    if screen_lines is not None:
        # Never fall back to stripped output: if the screen holds no token,
        # stripped output is exactly what yields a truncated one.
        # Claude Code renders the token as its own text element, so it fills
        # a line by itself. Anything else on the line means the screen
        # drifted, and a partial match could be a truncated or padded token.
        for line in screen_lines:
            candidate = line.strip()
            if CLAUDE_SETUP_TOKEN.fullmatch(candidate):
                return candidate if len(candidate) <= MAX_TOKEN_BYTES else None
        return None
    plain = ESCAPES.sub('', text)
    # Rejoin soft-wrapped lines only if needed; 512-col PTY keeps tokens intact.
    match = CLAUDE_SETUP_TOKEN.search(plain)
    if not match:
        return None
    token = match.group(0)
    return token if len(token) <= MAX_TOKEN_BYTES else None


# What Claude Code shows when it refuses the pasted code. It then offers a
# retry and keeps running, so without this the runner waits out its limit.
CLAUDE_CODE_REFUSED = ('oauth error', "code wasn't accepted", 'invalid code',
                       'failed to exchange authorization code')
# Drawn below the token in the same frame: once visible, the token row is complete.
CLAUDE_TOKEN_SHOWN = 'store this token securely'


def claude_screen_outcome(lines):
    """('token', token), ('refused', None) or (None, None) for the screen
    after the code was written."""
    plain = [' '.join(line.split()) for line in lines]
    lower = [line.lower() for line in plain]
    for at, line in enumerate(plain):
        if CLAUDE_SETUP_TOKEN.fullmatch(line) and any(CLAUDE_TOKEN_SHOWN in later for later in lower[at + 1:]):
            return ('token', line) if len(line) <= MAX_TOKEN_BYTES else ('refused', None)
    if any(phrase in line for line in lower for phrase in CLAUDE_CODE_REFUSED):
        return 'refused', None
    return None, None


SECRET_LIKE = re.compile(r'[A-Za-z0-9_#~.-]{20,}')


def redacted_screen(lines, limit=12):
    """The last non-empty screen lines with anything token- or code-shaped
    removed, for a diagnostic log line. Never includes a credential."""
    shown = [' '.join(line.split()) for line in lines if line.strip()][-limit:]
    return [SECRET_LIKE.sub('<redacted>', line)[:160] for line in shown]


def extract_codex_result(scratch):
    """Verify `auth.json` from `codex login --device-auth` in memory only."""
    raw = bounded_read_file(os.path.join(scratch, 'auth.json'), MAX_AUTH_FILE_BYTES)
    if raw is None:
        return None, 'invalid_auth'
    try:
        saved = json.loads(raw)
    except ValueError:
        return None, 'invalid_auth'
    if not isinstance(saved, dict):
        return None, 'invalid_auth'
    if saved.get('auth_mode') != 'chatgpt' or saved.get('OPENAI_API_KEY') is not None:
        return None, 'not_subscription'
    tokens = saved.get('tokens')
    if not isinstance(tokens, dict):
        return None, 'invalid_auth'
    extracted = {}
    for field in ('id_token', 'access_token', 'refresh_token', 'account_id'):
        value = tokens.get(field)
        if not valid_token(value):
            return None, 'invalid_auth'
        extracted[field] = value
    id_claims = jwt_claims(extracted['id_token'])
    access_claims = jwt_claims(extracted['access_token'])
    if id_claims is None or access_claims is None:
        return None, 'invalid_auth'
    auth_claim = id_claims.get('https://api.openai.com/auth')
    if not isinstance(auth_claim, dict) or auth_claim.get('chatgpt_account_id') != extracted['account_id']:
        return None, 'invalid_auth'
    exp = access_claims.get('exp')
    if not isinstance(exp, int) or isinstance(exp, bool):
        return None, 'invalid_auth'
    email = id_claims.get('email')
    if not valid_email(email):
        profile_claim = id_claims.get('https://api.openai.com/profile')
        candidate = profile_claim.get('email') if isinstance(profile_claim, dict) else None
        email = candidate if valid_email(candidate) else None
    return {'provider': 'codex', 'tokens': extracted, 'email': email}, None


def extract_gemini_result(scratch, agy='agy'):
    """Verify `agy login --status` is `@voltage.cloud` and read token JSON."""
    env = provider_env('gemini', scratch)
    code, stdout = bounded_command_stdout([agy, 'login', '--status'], env)
    if code != 0 or stdout is None:
        return None, 'invalid_auth'
    match = AGY_SIGNED_IN.fullmatch(stdout.strip()[:256])
    if not match:
        return None, 'invalid_auth'
    email, domain = match.group(1), match.group(2)
    if domain not in GEMINI_DOMAINS:
        return None, 'wrong_domain'
    token_path = os.path.join(scratch, '.gemini', 'antigravity-cli', 'antigravity-oauth-token')
    raw = bounded_read_file(token_path, MAX_GEMINI_TOKEN_BYTES)
    if raw is None:
        return None, 'invalid_auth'
    try:
        saved = json.loads(raw)
    except ValueError:
        return None, 'invalid_auth'
    if (not isinstance(saved, dict)
            or saved.get('auth_method') != 'consumer'
            or not isinstance(saved.get('token'), dict)
            or not saved['token']):
        return None, 'invalid_auth'
    cached_email = saved.get('id_token_email')
    if not isinstance(cached_email, str) or '@' not in cached_email:
        return None, 'invalid_auth'
    user, _, cached_domain = cached_email.rpartition('@')
    if not user or '@' in user or cached_domain not in GEMINI_DOMAINS:
        return None, 'wrong_domain'
    encoded = base64.b64encode(raw).decode('ascii')
    return {'provider': 'gemini', 'login': encoded, 'email': email if valid_email(email) else None}, None


def extract_grok_result(scratch):
    """Verify `$GROK_HOME/auth.json` from `grok login --device-auth` in memory only."""
    auth_path = os.path.join(scratch, '.grok', 'auth.json')
    raw = bounded_read_file(auth_path, MAX_GROK_AUTH_BYTES)
    if raw is None:
        return None, 'invalid_auth'
    try:
        saved = json.loads(raw)
    except ValueError:
        return None, 'invalid_auth'
    if not isinstance(saved, dict):
        return None, 'invalid_auth'
    token = None
    email = None
    top = saved.get('access_token')
    if isinstance(top, str) and top.strip():
        token = top
    for value in saved.values():
        if not isinstance(value, dict):
            continue
        key = value.get('key')
        if token is None and isinstance(key, str) and key.strip():
            token = key
        candidate = value.get('email')
        if email is None and valid_email(candidate):
            email = candidate
    if not token:
        return None, 'invalid_auth'
    encoded = base64.b64encode(raw).decode('ascii')
    if len(encoded) > MAX_TOKEN_BYTES:
        return None, 'invalid_auth'
    return {'provider': 'grok', 'login': encoded, 'email': email}, None


class ResultVault:
    """In-memory one-shot credential handoff for `POST /result`, synchronized
    with `Commit` so a cancel and a claim never race."""

    def __init__(self, commit):
        self.commit = commit
        self.payload = None
        self.ready = False
        self.claimed = False
        self.claimed_event = threading.Event()

    def store(self, payload):
        with self.commit.lock:
            if self.commit.cancelled.is_set() or self.claimed:
                return False
            self.payload = payload
            self.ready = True
            return True

    def claim(self):
        with self.commit.lock:
            if not self.ready or self.claimed or self.payload is None or self.commit.cancelled.is_set():
                return None
            payload = self.payload
            self.payload = None
            self.claimed = True
            self.commit.promoted = True
            self.claimed_event.set()
            return payload

    def cancel(self):
        with self.commit.lock:
            if self.claimed or self.commit.promoted:
                return False
            self.payload = None
            self.ready = False
            self.commit.cancelled.set()
            self.claimed_event.set()
            return True

    def clear(self):
        with self.commit.lock:
            self.payload = None
            self.ready = False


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
        submit_code(self.fd, code)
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


class UnifiedLogin:
    """Volume-less sign-in CLI under a PTY for `claude`, `codex`, or `gemini`."""

    def __init__(self, provider, scratch, binary=None):
        if provider not in PROVIDERS:
            raise ValueError('unsupported sign-in provider')
        self.provider = provider
        self.scratch = scratch
        self.lock = threading.Lock()
        self.output = ''
        self.post_code_output = ''
        # Claude's token is read from the rendered screen (see Screen).
        self.screen = Screen() if provider == 'claude' else None
        # Set from the screen once the code is written (see claude_screen_outcome).
        self.outcome, self.screen_token = None, None
        self.decoder = codecs.getincrementaldecoder('utf-8')('replace')
        self.url = None
        self.user_code = None
        self.prompted = False
        self.code_written = False
        self.code_at = None
        self.ready_to_claim = False
        self.exit_code = None
        if provider == 'codex':
            config_path = os.path.join(scratch, 'config.toml')
            with open(config_path, 'w', encoding='utf-8') as handle:
                handle.write('cli_auth_credentials_store = "file"\n')
            os.chmod(config_path, 0o600)
        argv = self._argv(provider, binary)
        env = provider_env(provider, scratch)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            try:
                os.execvpe(argv[0], argv, env)
            except OSError:
                os._exit(127)
        import fcntl
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack('HHHH', ROWS, UNIFIED_COLUMNS, 0, 0))

    @staticmethod
    def _argv(provider, binary):
        if provider == 'claude':
            cmd = binary or 'claude'
            return [cmd, 'setup-token']
        if provider == 'codex':
            cmd = binary or 'codex'
            return [cmd, '-c', 'cli_auth_credentials_store="file"', 'login', '--device-auth']
        if provider == 'grok':
            cmd = binary or 'grok'
            return [cmd, 'login', '--device-auth']
        cmd = binary or 'agy'
        return [cmd, 'login', '--no-browser']

    def set_ready_to_claim(self):
        with self.lock:
            self.ready_to_claim = True
            self.output = ''
            self.post_code_output = ''
            if self.screen is not None:
                self.screen = Screen()

    def take_post_code_output(self):
        with self.lock:
            text = self.post_code_output
            self.post_code_output = ''
            return text

    def take_screen_lines(self):
        """The rendered screen's lines, once; the screen is then cleared."""
        with self.lock:
            if self.screen is None:
                return []
            lines, self.screen = self.screen.lines(), Screen()
            return lines

    def state(self):
        with self.lock:
            if self.ready_to_claim:
                return {'state': 'ready_to_claim', 'url': None, 'needs_code': False}
            if self.code_written:
                return {'state': 'verifying', 'url': None, 'needs_code': False}
            if self.provider in ('codex', 'grok'):
                if self.url is None or self.user_code is None:
                    return {'state': 'starting', 'url': None, 'needs_code': False}
                return {'state': 'waiting_for_browser', 'url': self.url,
                        'user_code': self.user_code, 'needs_code': False}
            if self.url is None:
                return {'state': 'starting', 'url': None, 'needs_code': False}
            return {'state': 'waiting_for_code' if self.prompted else 'waiting_for_browser',
                    'url': self.url, 'needs_code': self.prompted}

    def read(self, data):
        # A multibyte character split across reads must not become
        # replacement characters, which would shift the screen.
        text = self.decoder.decode(data)
        with self.lock:
            if self.screen is not None:
                self.screen.feed(text)
            if self.code_written:
                if self.provider == 'claude':
                    # Only claude setup-token prints its token after the code.
                    self.post_code_output = (self.post_code_output + text)[-MAX_OUTPUT_BYTES:]
                    if self.outcome is None and self.screen is not None:
                        self.outcome, self.screen_token = claude_screen_outcome(self.screen.lines())
                return
            self.output = (self.output + text)[-MAX_OUTPUT_BYTES:]
            if self.url is None:
                self.url = authorize_url_for(self.provider, self.output)
            if self.provider in ('codex', 'grok'):
                if self.user_code is None:
                    self.user_code = codex_user_code(self.output)
            else:
                self.prompted = self.prompted or asks_for_code(self.output, self.provider)

    def write_code(self, code):
        """Write one code to the login's terminal. Single use."""
        with self.lock:
            if self.provider in ('codex', 'grok') or self.code_written or not self.prompted:
                return False
            self.code_written = True
            self.code_at = time.monotonic()
            self.output = ''
        submit_code(self.fd, code)
        return True

    def _drain_fd(self):
        for _ in range(32):
            try:
                ready, _, _ = select.select([self.fd], [], [], 0.05)
            except (OSError, ValueError, InterruptedError):
                break
            if not ready:
                break
            try:
                data = os.read(self.fd, 4096)
            except OSError:
                break
            if not data:
                break
            self.read(data)

    def run(self, deadline, cancelled=None):
        """Read until the CLI exits. False if stopped for time or `cancelled`."""
        while True:
            now = time.monotonic()
            with self.lock:
                verify_by = self.code_at + VERIFY_SECONDS if self.code_at else None
            if (now >= deadline or (verify_by is not None and now >= verify_by)
                    or (cancelled is not None and cancelled.is_set())):
                self.stop()
                return False
            try:
                ready, _, _ = select.select([self.fd], [], [], 0.5)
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
            finished, status = os.waitpid(self.pid, os.WNOHANG)
            if finished:
                self.pid = None
                self.exit_code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else -1
                self._drain_fd()
                break
            with self.lock:
                outcome = self.outcome
            if outcome is not None:
                # The screen settled it: don't wait for Claude Code to exit
                # (it may wait on its own work, or offer a retry forever).
                self.stop()
                self.exit_code = 0 if outcome == 'token' else 1
                return True
        if self.pid is not None:
            try:
                _, status = os.waitpid(self.pid, 0)
                self.exit_code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else -1
            except ChildProcessError:
                pass
            self.pid = None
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


def control_handler(login, digest, commit=None, vault=None, provider='claude'):
    """The manager's control endpoint: GET /status, POST /code, POST /cancel,
    and (when `vault` is set) one-time POST /result. Every request presents
    the control token; its hash must match."""
    commit = commit or Commit()
    refusals = [0]

    class Control(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            # Nothing about a request is logged: a code or credential may be in its body.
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
                ok = vault.cancel() if vault is not None else commit.cancel()
                if not ok:
                    return self.reply(409, {'error': 'already promoted'})
                return self.reply(200, login.state())
            if self.path == '/result':
                if vault is None:
                    return self.reply(404, {'error': 'not found'})
                payload = vault.claim()
                if payload is None:
                    return self.reply(409, {'error': 'not ready'})
                return self.reply(200, payload)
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
            if not isinstance(code, str) or not valid_code(provider, code.strip()):
                return self.reply(400, {'error': 'invalid'})
            written = login.write_code(code.strip())
            if not written:
                return self.reply(409, {'error': 'not waiting for a code'})
            self.reply(200, login.state())

    return Control


def unified_serve(port, digest, provider, binary=None, staging_root=None,
                  result_path=RESULT_PATH, seconds=BROWSER_SECONDS,
                  claim_seconds=CLAIM_SECONDS, cancelled=None):
    """Run a volume-less browser/device sign-in for `claude`, `codex`, or
    `gemini` in an ephemeral scratch directory. Holds the verified credential
    in memory only until one manager-authenticated `POST /result` claims it,
    then clears memory and exits cleanly. Never writes credentials to logs or
    `result_path`."""
    if provider not in PROVIDERS:
        raise ValueError('unsupported sign-in provider')
    commit = Commit(cancelled)
    cancelled = commit.cancelled
    vault = ResultVault(commit)
    parent = staging_root if staging_root and os.path.isdir(staging_root) else None
    scratch_dir = tempfile.TemporaryDirectory(prefix=f'buzz-signin-{provider}-', dir=parent)
    os.chmod(scratch_dir.name, 0o700)
    login = UnifiedLogin(provider, scratch_dir.name, binary=binary)
    server = http.server.ThreadingHTTPServer(
        ('0.0.0.0', port),
        control_handler(login, digest, commit, vault=vault, provider=provider),
    )
    server.daemon_threads = True
    serving = threading.Thread(target=server.serve_forever, daemon=True)
    serving.start()
    termination = None
    deadline = time.monotonic() + seconds
    try:
        finished = login.run(deadline, cancelled)
        if not finished and not cancelled.is_set() and provider == 'claude' and login.code_at:
            # The code was written but the screen settled nothing in time:
            # report it, with what Claude Code showed (credentials removed).
            print(json.dumps({'signin': 'no_result',
                              'screen': redacted_screen(login.take_screen_lines())}),
                  file=sys.stderr, flush=True)
            termination = {'failed': True, 'provider': provider, 'reason': 'no_result'}
        if finished and not cancelled.is_set():
            payload, reason = None, None
            if provider == 'claude' and login.outcome == 'refused':
                reason = 'code_refused'
                print(json.dumps({'signin': 'code_refused',
                                  'screen': redacted_screen(login.take_screen_lines())}),
                      file=sys.stderr, flush=True)
            elif provider == 'claude' and login.outcome == 'token':
                payload = {'provider': 'claude', 'token': login.screen_token, 'email': None}
                login.screen_token = None
            elif login.exit_code != 0:
                reason = 'failed'
            elif provider == 'claude':
                token = extract_claude_setup_token(login.take_post_code_output(),
                                                   login.take_screen_lines())
                if token is None:
                    reason = 'not_subscription'
                else:
                    payload = {'provider': 'claude', 'token': token, 'email': None}
            elif provider == 'codex':
                payload, reason = extract_codex_result(scratch_dir.name)
            elif provider == 'gemini':
                payload, reason = extract_gemini_result(scratch_dir.name, agy=binary or 'agy')
            elif provider == 'grok':
                payload, reason = extract_grok_result(scratch_dir.name)
            if payload is not None and not cancelled.is_set():
                if vault.store(payload):
                    payload = None
                    login.set_ready_to_claim()
                    wait_for = max(0.0, min(claim_seconds, deadline - time.monotonic()))
                    vault.claimed_event.wait(timeout=wait_for)
                    # Give the HTTP handler a brief moment to flush the 200 response.
                    if vault.claimed:
                        time.sleep(0.05)
                        termination = {'claimed': True, 'provider': provider}
            elif reason is not None and not cancelled.is_set():
                termination = {'failed': True, 'provider': provider, 'reason': reason}
    finally:
        vault.clear()
        login.take_post_code_output()
        login.take_screen_lines()
        login.screen_token = None
        server.shutdown()
        server.server_close()
        scratch_dir.cleanup()
        if termination is not None:
            with open(result_path, 'w', encoding='utf-8') as handle:
                handle.write(json.dumps(termination, separators=(',', ':')))
    return termination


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
        provider = os.environ.get('BUZZ_SIGNIN_PROVIDER', 'claude')
        mode = os.environ.get('BUZZ_CLAUDE_SIGNIN_MODE', 'setup_token')
        if mode == 'volume' and provider == 'claude':
            result = browser_serve(port, digest, os.environ['CLAUDE_CONFIG_DIR'],
                                   os.environ['BUZZ_CLAUDE_SIGNIN_STAGING'],
                                   cancelled=cancel_on_sigterm())
            sys.exit(0 if result is not None and subscribed(result) else 1)
        result = unified_serve(port, digest, provider,
                               staging_root=os.environ.get('BUZZ_CLAUDE_SIGNIN_STAGING'),
                               cancelled=cancel_on_sigterm())
        sys.exit(0 if result is not None and result.get('claimed') is True else 1)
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
