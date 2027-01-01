"""Exercise the Claude account sign-in runner and the runner preflight with a fake claude binary.

No Anthropic sign-in or model request: the fake records how it was called.
"""
import importlib.util
import json
import os
import signal
import socket
import stat
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


signin = load('claude_signin', 'claude-signin.py')
profile = load('agent_profile', 'profile.py')

FAKE = r'''#!/usr/bin/env python3
import json, os, sys
config = os.environ['CLAUDE_CONFIG_DIR']
with open(os.path.join(config, 'calls'), 'a') as calls:
    calls.write(' '.join(sys.argv[1:]) + '\n')
with open(os.path.join(config, 'env-' + sys.argv[2]), 'w') as dump:
    json.dump(sorted(os.environ), dump)
if sys.argv[1:] == ['auth', 'login']:
    if os.path.exists(os.path.join(config, 'hang')):
        import time
        time.sleep(3600)
    transcript = os.path.join(config, 'transcript')
    if os.path.exists(transcript):
        sys.stdout.buffer.write(open(transcript, 'rb').read())
    else:
        sys.stdout.write('Open https://claude.ai/oauth/authorize?fixture and paste the code: ')
    sys.stdout.flush()
    code = sys.stdin.readline().strip()
    with open(os.path.join(config, 'login'), 'w') as login:
        login.write(code)
    with open(os.path.join(config, '.credentials.json'), 'w') as credential:
        credential.write('credential-for-' + code)
    with open(os.path.join(config, '.claude.json'), 'w') as account:
        account.write('account-for-' + code)
elif sys.argv[1:] == ['auth', 'status']:
    # A staged browser login has no method file; the fixture root has one.
    if os.path.exists(os.path.join(os.path.dirname(config), 'status-garbage')):
        sys.exit(1)
    if os.path.exists(os.path.join(os.path.dirname(config), 'status-slow')):
        import time
        time.sleep(2)
    named = os.path.join(config, 'method')
    method = os.environ.get('FAKE_METHOD') or open(named if os.path.exists(named) else os.path.join(os.path.dirname(config), 'method')).read()
    logged = os.path.exists(os.path.join(config, 'login')) or method != 'none'
    print(json.dumps({'loggedIn': logged and method != 'none', 'authMethod': method,
                      'subscriptionType': 'max', 'email': 'owner@example.invalid',
                      'orgId': None, 'apiProvider': 'firstParty'}))
'''


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def free_port():
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


def fixture(method):
    root = Path(tempfile.mkdtemp(prefix='claude-signin-'))
    config = root / 'account'
    config.mkdir()
    (config / 'method').write_text(method)
    (root / 'method').write_text(method)
    (root / 'staging').mkdir()
    claude = root / 'claude'
    claude.write_text(FAKE)
    claude.chmod(stat.S_IRWXU)
    return root, config, str(claude)


def run_serve(config, claude, token, method, attempts):
    port = free_port()
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    result_path = config.parent / 'result'
    outcome = {}
    os.environ['ANTHROPIC_API_KEY'] = 'sk-ant-must-not-reach-claude'
    os.environ['FAKE_METHOD'] = ''
    server = threading.Thread(target=lambda: outcome.update(
        signin.serve(port, digest, str(config), claude, str(result_path))))
    server.start()
    time.sleep(0.3)
    transcript = b''
    for presented in attempts:
        with socket.create_connection(('127.0.0.1', port)) as connection:
            connection.sendall(presented.encode() + b'\n')
            connection.settimeout(10)
            if presented != token:
                transcript += connection.recv(4096)
                continue
            deadline = time.time() + 10
            while b'paste the code' not in transcript and time.time() < deadline:
                transcript += connection.recv(4096)
            connection.sendall(b'fixture-oauth-code\n')
            while True:
                data = connection.recv(4096)
                if not data:
                    break
                transcript += data
    server.join(15)
    require(not server.is_alive(), 'the sign-in runner did not finish')
    return outcome, json.loads(result_path.read_text()), transcript.decode('utf-8', 'replace')


def test_a_subscription_signin():
    _, config, claude = fixture('claude.ai')
    outcome, result, transcript = run_serve(config, claude, 'a' * 64, 'claude.ai', ['b' * 64, 'a' * 64])
    require('Connect token refused' in transcript, 'a wrong token was not refused')
    require(result == {'logged_in': True, 'auth_method': 'claude.ai', 'subscription_type': 'max'},
            'unexpected result: ' + json.dumps(result))
    require(signin.subscribed(outcome), 'a claude.ai login did not pass')
    require((config / 'login').read_text() == 'fixture-oauth-code', 'the code did not reach claude')
    require((config / 'calls').read_text() == 'auth login\nauth status\n',
            'the runner ran something other than claude auth login and status')
    for dump in ('env-login', 'env-status'):
        names = json.loads((config / dump).read_text())
        require('ANTHROPIC_API_KEY' not in names, 'an API key reached claude')
    require('Signed in with a Claude subscription' in transcript, 'no summary')
    require('owner@example.invalid' not in json.dumps(result), 'the result carries the email')


def test_an_api_key_login_is_not_a_subscription():
    _, config, claude = fixture('api_key')
    outcome, result, _ = run_serve(config, claude, 'c' * 64, 'api_key', ['c' * 64])
    require(not signin.subscribed(outcome), 'an API key login passed')
    require(result['auth_method'] == 'api_key', 'unexpected result')


def test_outcome_keeps_only_three_fields():
    shaped = signin.outcome(json.dumps({'loggedIn': True, 'authMethod': 'claude.ai',
                                        'email': 'x@example.invalid', 'orgId': 'o', 'token': 't'}))
    require(set(shaped) == {'logged_in', 'auth_method', 'subscription_type'}, 'extra fields kept')
    require(signin.outcome('not json')['logged_in'] is False, 'garbage counted as a login')
    require(signin.outcome('[1]')['logged_in'] is False, 'a list counted as a login')


def test_runner_preflight():
    _, config, claude = fixture('claude.ai')
    profile.CLAUDE_ACCOUNT_PATH = str(config)
    good = {'models': {}}
    env = {'CLAUDE_CONFIG_DIR': str(config), 'PATH': os.environ['PATH'],
           'BUZZ_ACP_AGENT_COMMAND': 'claude-agent-acp'}
    os.environ['FAKE_METHOD'] = ''
    profile.claude_runner_check(good, env, claude)

    def refused(profile_value, environment, method='claude.ai'):
        (config / 'method').write_text(method)
        try:
            profile.claude_runner_check(profile_value, environment, claude)
        except profile.Refused:
            return True
        finally:
            (config / 'method').write_text('claude.ai')
        return False

    require(refused(good, env, 'api_key'), 'an API key login passed the preflight')
    require(refused(good, env, 'none'), 'no login passed the preflight')
    require(refused({'models': {'anthropic_api_key': 'k'}}, env), 'a profile with models passed')
    require(refused({'models': {}, 'codex_login': {}}, env), 'a codex login passed')
    require(refused(good, {**env, 'BUZZ_ACP_AGENT_COMMAND': 'codex-acp'}), 'another harness passed')
    for key in profile.CLAUDE_RUNNER_FORBIDDEN:
        require(refused(good, {**env, key: '1'}), key + ' passed the preflight')
    require(refused(good, {**env, 'CLAUDE_CONFIG_DIR': '/tmp'}), 'another config directory passed')



def test_runner_reads_only_the_routed_profile():
    """The manager hands a Claude runner agents/<id>/routed-profile, the only
    profile its role can read. Other launches keep the developer profile.
    Patches only the subprocess, so the real ARN check runs."""
    from unittest.mock import patch
    prefix = 'arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/'
    routed, legacy = prefix + 'dev/routed-profile-AbCdEf', prefix + 'dev/profile-AbCdEf'
    owner = 'a' * 64
    stored = json.dumps({
        'version': 1, 'developer': 'dev', 'owner_pubkey': owner,
        'git': {'name': 'Dev Fixture', 'email': 'dev@example.invalid',
                'ssh_signing_key': '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n'},
        'github': {'login': 'dev', 'token': 'synthetic-github'},
        'via': {'profile': '[providers.f]\ntype="f"\n[services.f]\nprovider="f"\n', 'op_token': 'synthetic-op'},
        'models': {}})

    def load(arn, runner):
        calls = []

        def command(*args, **_):
            calls.append(args)
            return json.dumps({'SecretString': stored, 'ARN': arn, 'VersionId': 'v1'})
        env = {'BUZZ_DEVELOPER_ID': 'dev', 'BUZZ_DEVELOPER_PROFILE_ARN': arn, 'BUZZ_ACP_AGENT_OWNER': owner}
        if runner:
            env['BUZZ_CLAUDE_SUBSCRIPTION_RUNNER'] = '1'
        with patch.dict(os.environ, env, clear=True), patch.object(profile, 'command', command):
            try:
                profile.verified_profile()
            except profile.Refused:
                return False, calls
        return True, calls

    ok, calls = load(routed, runner=True)
    require(ok, 'a Claude runner refused its routed profile')
    require(calls[0][1:3] == ('--region', 'us-west-2') and routed in calls[0], 'the runner read another secret')
    require(load(legacy, runner=False)[0], 'a developer launch refused its own profile')
    for arn, runner, why in ((legacy, True, 'a runner read the profile with model credentials'),
                             (routed, False, 'a developer launch read the routed profile'),
                             (prefix + 'eve/routed-profile-AbCdEf', True, "a runner read another developer's profile"),
                             (routed.replace('staging/', 'prod/'), True, 'a runner read a prod secret'),
                             (routed + 'x', True, 'a runner read a malformed ARN')):
        ok, calls = load(arn, runner)
        require(not ok and not calls, why)


def test_runner_instructions_and_skills_go_to_the_account_directory():
    """Review B1: Claude Code reads CLAUDE_CONFIG_DIR, so the runner's Sandbox
    instructions and skills must be there, beside an untouched login."""
    root = Path(tempfile.mkdtemp(prefix='claude-runner-home-'))
    account = root / 'account'
    account.mkdir()
    login = account / '.credentials.json'
    login.write_text('{"fixture": "login"}')
    login.chmod(0o600)
    state = account / '.claude.json'
    state.write_text('{"fixture": "state"}')
    home = root / 'home-claude' / 'CLAUDE.md'
    skills = root / 'skills'
    (skills / 'review').mkdir(parents=True)
    (skills / 'review' / 'SKILL.md').write_text('fixture')
    profile.CLAUDE_ACCOUNT_PATH = str(account)
    profile.CLAUDE_INSTRUCTIONS = home
    env = {'BUZZ_CLAUDE_SUBSCRIPTION_RUNNER': '1', 'CLAUDE_CONFIG_DIR': str(account),
           'CODEX_HOME': str(root / 'codex')}
    profile.install_sandbox_instructions(env, primary=True)
    profile.install_sandbox_instructions(env, primary=True)
    text = (account / 'CLAUDE.md').read_text()
    require(text.count('BEGIN BUZZ SANDBOX INSTRUCTIONS') == 1, 'runner instructions missing or repeated')
    require(not home.exists(), 'runner instructions went to /home/agent/.claude')
    profile.install_skills(env, source=skills)
    require((account / 'skills' / 'review').is_symlink(), 'runner skills missing')
    require(login.read_text() == '{"fixture": "login"}' and state.read_text() == '{"fixture": "state"}',
            'the native login files changed')
    require(stat.S_IMODE(login.stat().st_mode) == 0o600, 'the login file mode changed')
    # Without the runner flag, the ordinary location is used.
    plain = {'CLAUDE_CONFIG_DIR': str(account), 'CODEX_HOME': str(root / 'codex')}
    profile.install_sandbox_instructions(plain, primary=True)
    require('BEGIN BUZZ SANDBOX INSTRUCTIONS' in home.read_text(), 'ordinary instructions missing')


def test_refused_tokens_write_no_result():
    """Every token refused: no result, so a ready account stays ready."""
    _, config, claude = fixture('claude.ai')
    port = free_port()
    result_path = config.parent / 'result'
    outcome = []
    server = threading.Thread(target=lambda: outcome.append(signin.serve(
        port, signin.hashlib.sha256(b'right').hexdigest(), str(config), claude, str(result_path))))
    server.start()
    time.sleep(0.3)
    for _ in range(signin.MAX_ATTEMPTS):
        with socket.create_connection(('127.0.0.1', port)) as connection:
            connection.sendall(b'wrong\n')
            connection.settimeout(10)
            connection.recv(4096)
    server.join(15)
    require(outcome == [None], 'refused tokens produced a result')
    require(not result_path.exists(), 'refused tokens wrote a result')
    require(not (config / 'calls').exists(), 'claude ran without a token')


def test_managed_settings_deny_the_runner_login_files():
    """Review S1: Claude Code's tools may not read or edit the login files
    on the account volume, and the image installs the settings as managed."""
    deny = json.loads((HERE / 'claude-managed-settings.json').read_text())['permissions']['deny']
    for name in ('.credentials.json', '.claude.json'):
        path = '/var/lib/buzz/claude-account/' + name
        for tool in ('Read', 'Edit'):
            require(f'{tool}(/{path})' in deny, f'{tool} of {name} is not denied')
    dockerfile = (HERE / 'Dockerfile').read_text()
    require('claude-managed-settings.json /etc/claude-code/managed-settings.json' in dockerfile,
            'the image does not install the managed settings')

RECORDED = (HERE / 'claude-auth-login.fixture').read_bytes()


def test_the_authorize_url_and_prompt_from_recorded_login_output():
    """Recorded `claude auth login` output (Claude Code 2.1.325, PKCE values
    replaced): an OSC 8 hyperlink, a colored copy, then the code prompt."""
    text = RECORDED.decode()
    url = signin.authorize_url(text)
    require(url is not None, 'no URL in the recorded output')
    require(url.startswith('https://claude.com/cai/oauth/authorize?code=true&'), url)
    require('code_challenge=FIXTURExCHALLENGE' in url and url.endswith('state=FIXTURExSTATExFIXTURExSTATExFIXTURExSTATEx'),
            'the URL lost a parameter: ' + url)
    require('\x1b' not in url and '\x07' not in url, 'an escape sequence is in the URL')
    require(signin.asks_for_code(text), 'the code prompt was not found')
    # Split anywhere, the output still yields the same URL once complete.
    login = signin.Login.__new__(signin.Login)
    login.lock, login.output, login.url, login.prompted, login.code_written = threading.Lock(), '', None, False, False
    for at in range(0, len(RECORDED), 37):
        login.read(RECORDED[at:at + 37])
    require(login.url == url and login.prompted, 'chunked output parsed differently')


SETUP_TOKEN = (HERE / 'claude-setup-token.fixture').read_bytes()


def test_the_authorize_url_and_prompt_from_recorded_setup_token_output():
    """Recorded `claude setup-token` output (Claude Code 2.1.325, 512 columns,
    PKCE values replaced). The renderer places each prompt word with a cursor
    escape (`\x1b[8G`) rather than a space."""
    text = SETUP_TOKEN.decode()
    require('\x1b[8Gcode' in text, 'the fixture lost its cursor-positioned prompt')
    url = signin.authorize_url(text)
    require(url is not None and url.startswith('https://claude.com/cai/oauth/authorize?code=true&'),
            'no URL in the recorded setup-token output: %r' % (url,))
    require(signin.asks_for_code(text), 'the cursor-positioned code prompt was not found')
    require(not signin.asks_for_code(text.replace('Paste', 'Waste')), 'a different prompt matched')


def redraw(old, new, row):
    """What a cell-diffing renderer sends to turn row `row` from `old` into
    `new`: a jump to each changed run, never the unchanged cells."""
    out, col = '\x1b[%dA' % row, 0
    while col < len(new):
        if col < len(old) and old[col] == new[col]:
            col += 1
            continue
        start = col
        while col < len(new) and not (col < len(old) and old[col] == new[col]):
            col += 1
        out += '\x1b[%dG' % (start + 1) + new[start:col]
    if len(old) > len(new):
        out += '\x1b[%dG\x1b[K' % (len(new) + 1)
    return out + '\x1b[%dB\r' % row


def test_a_setup_token_is_read_from_the_screen_not_the_skipped_output():
    token = 'sk-ant-oat01-' + 'Ab3_' * 20 + 'Zz9-xY'
    # The row that will hold the token first shows a line that shares some
    # cells with it, then the pasted code; the token redraw skips the shared cells.
    before = 'sk-ant-oat01-' + 'Ab3_' * 5 + 'Q' * 40 + ' > code#state'
    pre = '\x1b[2J\x1b[H' + 'Paste code here if prompted >\r\n' + before + '\r\n\r\n'
    post = redraw(before, token, 2)
    stripped = signin.extract_claude_setup_token(post)
    require(stripped != token, 'the fixture no longer drops skipped cells')
    screen = signin.Screen()
    for at in range(0, len(pre + post), 7):
        screen.feed((pre + post)[at:at + 7])
    require(signin.extract_claude_setup_token(post, screen.lines()) == token,
            'the token was not rebuilt from the screen: %r' % screen.lines())
    # A longer previous line must not leave characters after the token.
    longer = token + 'TRAILINGjunk'
    screen = signin.Screen()
    screen.feed('\x1b[H' + longer + '\r\n' + redraw(longer, token, 1))
    require(signin.extract_claude_setup_token('', screen.lines()) == token, 'trailing cells kept')


def test_the_runner_feeds_all_claude_output_to_one_screen():
    login = signin.UnifiedLogin.__new__(signin.UnifiedLogin)
    login.provider, login.lock = 'claude', threading.Lock()
    login.output = login.post_code_output = ''
    login.url = login.user_code = None
    login.prompted = login.code_written = login.ready_to_claim = False
    login.screen = signin.Screen()
    login.decoder = signin.codecs.getincrementaldecoder('utf-8')('replace')
    login.outcome = login.screen_token = None
    token = 'sk-ant-oat01-' + 'k' * 90
    before = 'sk-ant-oat01-' + 'k' * 30 + 'm' * 60
    login.read(('\x1b[H' + before + '\r\n').encode())
    login.code_written = True
    login.read(redraw(before, token, 1).encode())
    lines = login.take_screen_lines()
    require(signin.extract_claude_setup_token(login.take_post_code_output(), lines) == token,
            'pre-code cells were not kept on the screen')
    require(login.take_screen_lines() == [], 'the screen was not cleared after it was read')


def test_the_token_survives_a_read_split_at_every_point():
    """The recorded setup-token screen, then a cell-diffed redraw of its URL
    row into a token. Any split of the output into two reads, including
    inside the URL's OSC 8 hyperlink, must give the same token."""
    pre = SETUP_TOKEN.decode()
    screen = signin.Screen()
    screen.feed(pre)
    row = next(r for r, line in screen.cells.items()
               if 'https://' in ''.join(line.get(c, ' ') for c in range(max(line) + 1)))
    old = ''.join(screen.cells[row].get(c, ' ') for c in range(max(screen.cells[row]) + 1))
    token = 'sk-ant-oat01-' + ('xY_9-' * 19) + 'Ab'
    post, col = '', 0
    while col < len(token):
        if col < len(old) and old[col] == token[col]:
            col += 1
            continue
        start = col
        while col < len(token) and not (col < len(old) and old[col] == token[col]):
            col += 1
        post += '\x1b]8;;\x07\x1b[%d;%dH' % (row + 1, start + 1) + token[start:col]
    post += '\x1b[%d;%dH\x1b[K\x1b(B\x1b[>0q' % (row + 1, len(token) + 1)
    whole = pre + post
    for cut in range(1, len(whole)):
        screen = signin.Screen()
        screen.feed(whole[:cut])
        screen.feed(whole[cut:])
        got = signin.extract_claude_setup_token('', screen.lines())
        require(got == token, 'split at %d gave %r' % (cut, got))


def test_escape_sequences_never_become_cells():
    screen = signin.Screen()
    screen.feed('a\x1b(Bb\x1b[>0qc\x1b[38:2::1:2:3md\x1b]8;;http://x\x07e')
    require(screen.lines() == ['abcde'], repr(screen.lines()))
    # An unterminated OSC longer than the pending bound is dropped, not drawn.
    screen = signin.Screen()
    screen.feed('f\x1b]8;;' + 'u' * (signin.MAX_PENDING + 10))
    screen.feed('u' * 50 + '\x07g')
    require(screen.lines() == ['fg'], repr(screen.lines()))
    # Its ST may itself be split across reads.
    screen = signin.Screen()
    for chunk in ('f\x1b]52;c;' + 'x' * (signin.MAX_PENDING + 10), '\x1b', '\\g'):
        screen.feed(chunk)
    require(screen.lines() == ['fg'], repr(screen.lines()))


def test_no_token_on_the_screen_stores_nothing():
    require(signin.extract_claude_setup_token('sk-ant-oat01-' + 'a' * 40, ['no token here']) is None,
            'stripped output was used despite a screen')
    token = 'sk-ant-oat01-' + 'a' * 40
    require(signin.extract_claude_setup_token('', ['   ' + token + '  ']) == token, 'an indented token was refused')
    require(signin.extract_claude_setup_token('', [token + ' > code']) is None, 'a token sharing its line was accepted')


def test_only_anthropic_https_authorize_urls_are_relayed():
    for text in ('visit https://evil.example/oauth/authorize?x=1',
                 'visit http://claude.ai/oauth/authorize?x=1',
                 'visit https://claude.ai:8443/oauth/authorize?x=1',
                 'visit https://claude.ai.evil.example/oauth/authorize?x=1',
                 'visit https://claude.ai/login'):
        require(signin.authorize_url(text) is None, 'relayed: ' + text)
    require(signin.authorize_url('go https://console.anthropic.com/oauth/authorize?a=b now')
            == 'https://console.anthropic.com/oauth/authorize?a=b', 'console URL refused')
    require(signin.authorize_url('go https://claude.ai/oauth/authorize?a=b') is None,
            'an unterminated URL was relayed')


def call(port, token, method='GET', path='/status', body=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f'http://127.0.0.1:{port}{path}', data=data, method=method,
                                     headers={'Authorization': 'Bearer ' + token})
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())


def browser(config, claude, token, seconds=20):
    port = free_port()
    result_path = config.parent / 'result'
    outcome = []
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    server = threading.Thread(target=lambda: outcome.append(signin.browser_serve(
        port, digest, str(config), str(config.parent / 'staging'), claude, str(result_path), seconds)))
    server.start()
    return port, result_path, outcome, server


def wait_for(port, token, state, seconds=10):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            status, reply = call(port, token)
        except OSError:
            time.sleep(0.1)
            continue
        if reply.get('state') == state:
            return reply
        time.sleep(0.1)
    raise AssertionError('the runner never reached ' + state)


def test_a_browser_signin_relays_the_url_and_writes_one_code():
    _, config, claude = fixture('claude.ai')
    (config.parent / 'staging' / 'transcript').write_bytes(RECORDED)
    token = 'f' * 64
    port, result_path, outcome, server = browser(config, claude, token)
    reply = wait_for(port, token, 'waiting_for_code')
    require(reply['needs_code'] is True, 'the code field was not asked for')
    require(reply['url'].startswith('https://claude.com/cai/oauth/authorize?'), 'no URL')
    require(call(port, 'e' * 64)[0] == 403, 'a wrong control token was answered')
    require(call(port, token, 'POST', '/code', {'code': 'no spaces allowed'})[0] == 400,
            'an invalid code was accepted')
    require(not (config.parent / 'staging' / 'login').exists(), 'an invalid code reached claude')
    status, reply = call(port, token, 'POST', '/code', {'code': 'fixture-code#FIXTURExSTATE'})
    require(status == 200 and reply == {'state': 'verifying', 'url': None, 'needs_code': False},
            'unexpected reply to the code: ' + json.dumps(reply))
    server.join(15)
    require(not server.is_alive(), 'the browser runner did not finish')
    staging = config.parent / 'staging'
    require((staging / 'login').read_text() == 'fixture-code#FIXTURExSTATE', 'the code did not reach claude')
    result = json.loads(result_path.read_text())
    require(result == {'logged_in': True, 'auth_method': 'claude.ai', 'subscription_type': 'max',
                       'email': 'owner@example.invalid', 'inconclusive': False}, 'unexpected result: ' + json.dumps(result))
    require(outcome and signin.subscribed(outcome[0]), 'the login did not pass')
    require((staging / 'calls').read_text() == 'auth login\nauth status\n', 'unexpected claude calls')
    names = json.loads((staging / 'env-login').read_text())
    require('ANTHROPIC_API_KEY' not in names, 'an API key reached claude')


def test_a_code_is_written_once():
    login = signin.Login.__new__(signin.Login)
    login.lock, login.output, login.url, login.prompted = threading.Lock(), '', 'https://claude.ai/oauth/authorize?x', False
    login.code_written, login.code_at = False, None
    read, write = os.pipe()
    login.fd = write
    require(login.write_code('abcdefgh') is False, 'a code was written before claude asked for one')
    login.prompted = True
    require(login.write_code('abcdefgh') is True, 'the code was not written')
    require(login.write_code('ijklmnop') is False, 'a second code was written')
    require(os.read(read, 100) == b'abcdefgh\r', 'the terminal got something else')
    login.read(b'Paste code here if prompted > abcdefgh')
    require(login.output == '', 'output after the code was kept')
    os.close(read)
    os.close(write)


def test_enter_is_a_separate_write_after_a_pause():
    calls = []
    signin.submit_code(7, 'A' * 90 + '#' + 'B' * 43,
                       write=lambda fd, data: calls.append(('write', fd, data)),
                       pause=lambda seconds: calls.append(('pause', seconds)))
    require(calls == [('write', 7, ('A' * 90 + '#' + 'B' * 43).encode('ascii')),
                      ('pause', signin.PASTE_SETTLE_SECONDS),
                      ('write', 7, b'\r')],
            'Enter was not sent on its own after the code: ' + repr(calls))
    require(signin.PASTE_SETTLE_SECONDS > 0, 'there is no pause before Enter')


def test_an_abandoned_browser_signin_writes_no_result():
    _, config, claude = fixture('claude.ai')
    (config.parent / 'staging' / 'hang').write_text('')
    port, result_path, outcome, server = browser(config, claude, 'a' * 64, seconds=2)
    server.join(15)
    require(not server.is_alive(), 'the browser runner did not stop at its deadline')
    require(outcome == [None] and not result_path.exists(), 'an abandoned sign-in wrote a result')
    require(not (config / 'login').exists(), 'an abandoned sign-in reached the account volume')


def signed_in_browser(method, garbage=False):
    """A browser sign-in that completes with `method`, over an account
    volume that already holds a working login."""
    root, config, claude = fixture(method)
    (config / '.credentials.json').write_text('current-login')
    if garbage:
        (root / 'status-garbage').write_text('')
    (root / 'staging' / 'transcript').write_bytes(RECORDED)
    token = 'b' * 64
    port, result_path, outcome, server = browser(config, claude, token)
    wait_for(port, token, 'waiting_for_code')
    require(call(port, token, 'POST', '/code', {'code': 'fixture-code#STATE'})[0] == 200, 'code refused')
    server.join(15)
    require(not server.is_alive(), 'the browser runner did not finish')
    return config, json.loads(result_path.read_text())


def test_only_a_verified_browser_login_reaches_the_account_volume():
    config, result = signed_in_browser('claude.ai')
    require(result['logged_in'] and not result['inconclusive'], 'the login did not pass')
    require((config / '.credentials.json').read_text() == 'credential-for-fixture-code#STATE',
            'the verified login was not copied')
    require((config / '.claude.json').read_text() == 'account-for-fixture-code#STATE', 'account file missing')
    for incidental in ('login', 'transcript', 'calls', 'env-login', 'method'):
        require(not (config / incidental).exists() or incidental == 'method',
                incidental + ' reached the account volume')
    require(not list(config.glob('*.signin-partial')), 'a partial copy was left behind')
    config, result = signed_in_browser('api-key')
    require(not signin.subscribed(result) and not result['inconclusive'], 'an API key login passed')
    require((config / '.credentials.json').read_text() == 'current-login', 'the current login changed')


def test_a_promotion_that_stops_early_keeps_the_current_credential():
    root = Path(tempfile.mkdtemp(prefix='claude-promote-'))
    staging, config = root / 'staging', root / 'account'
    staging.mkdir()
    config.mkdir()
    (staging / '.claude.json').write_text('new-account')
    (staging / '.credentials.json').write_text('new-credential')
    (config / '.claude.json').write_text('old-account')
    (config / '.credentials.json').write_text('old-credential')
    real, copies = signin.shutil.copyfile, []

    def failing(source, target, follow_symlinks=True):
        copies.append(target)
        if len(copies) == 2:
            raise OSError('disk full')
        return real(source, target, follow_symlinks=follow_symlinks)
    signin.shutil.copyfile = failing
    try:
        signin.promote(str(staging), str(config))
        raise AssertionError('a failed copy was reported as promoted')
    except OSError:
        pass
    finally:
        signin.shutil.copyfile = real
    require((config / '.credentials.json').read_text() == 'old-credential', 'the credential changed')
    require((config / '.claude.json').read_text() == 'old-account', 'a file was replaced before every copy finished')
    require(not list(config.glob('*.signin-partial')), 'a partial copy was left behind')
    (staging / '.credentials.json').unlink()
    try:
        signin.promote(str(staging), str(config))
        raise AssertionError('a login without a credential was promoted')
    except OSError:
        pass


def test_status_output_is_bounded_while_it_runs():
    root = Path(tempfile.mkdtemp(prefix='claude-status-'))
    noisy = root / 'claude'
    noisy.write_text('#!/usr/bin/env python3\nimport sys\nwhile True:\n    sys.stdout.write("x" * 65536)\n')
    noisy.chmod(stat.S_IRWXU)
    started = time.monotonic()
    require(signin.bounded_status(str(root), str(noisy)) is None, 'an endless status was read')
    require(time.monotonic() - started < 10, 'the bound waited for the timeout')
    result = signin.browser_status(str(root), str(noisy))
    require(result['inconclusive'] and not result['logged_in'], 'an endless status was not inconclusive')


def test_an_unreadable_status_is_inconclusive_and_changes_nothing():
    config, result = signed_in_browser('claude.ai', garbage=True)
    require(result == {'logged_in': False, 'auth_method': None, 'subscription_type': None,
                       'email': None, 'inconclusive': True}, 'unexpected result: ' + json.dumps(result))
    require(not (config / 'login').exists(), 'an unverified login reached the account volume')
    require((config / '.credentials.json').read_text() == 'current-login', 'the current login changed')


def test_browser_outcome_adds_only_a_plausible_email():
    shaped = signin.browser_outcome(json.dumps({'loggedIn': True, 'authMethod': 'claude.ai',
                                                'email': 'a@example.invalid', 'orgId': 'o'}))
    require(set(shaped) == {'logged_in', 'auth_method', 'subscription_type', 'email'}, 'extra fields kept')
    require(shaped['email'] == 'a@example.invalid', 'the email was dropped')
    for email in ('no-at', 'a b@example.invalid', 'a@b@c', 'x' * 300 + '@e.invalid', 7, 'a\n@e.invalid'):
        require(signin.browser_outcome(json.dumps({'email': email}))['email'] is None, repr(email))
    require(signin.browser_outcome('nope')['email'] is None, 'garbage carried an email')


def test_cancel_during_verification_leaves_the_account_unchanged():
    root, config, claude = fixture('claude.ai')
    (config / '.credentials.json').write_text('current-login')
    (root / 'status-slow').write_text('')
    (root / 'staging' / 'transcript').write_bytes(RECORDED)
    token = 'c' * 64
    cancelled = threading.Event()
    port = free_port()
    result_path = root / 'result'
    outcome = []
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    server = threading.Thread(target=lambda: outcome.append(signin.browser_serve(
        port, digest, str(config), str(root / 'staging'), claude, str(result_path), 20, cancelled)))
    server.start()
    wait_for(port, token, 'waiting_for_code')
    require(call(port, token, 'POST', '/code', {'code': 'fixture-code#STATE'})[0] == 200, 'code refused')
    # Cancel sign-in while claude auth status runs.
    time.sleep(0.8)
    cancelled.set()
    server.join(15)
    require(not server.is_alive(), 'the runner did not finish')
    require(outcome == [None] and not result_path.exists(), 'a cancelled sign-in wrote a result')
    require((config / '.credentials.json').read_text() == 'current-login', 'a cancelled sign-in changed the login')
    require(not list(config.glob('*.signin-partial')), 'a partial copy was left behind')


def test_a_cancelled_promotion_renames_nothing():
    root = Path(tempfile.mkdtemp(prefix='claude-promote-cancel-'))
    staging, config = root / 'staging', root / 'account'
    staging.mkdir()
    config.mkdir()
    (staging / '.credentials.json').write_text('new')
    (config / '.credentials.json').write_text('old')
    commit = signin.Commit()
    commit.cancelled.set()
    try:
        signin.promote(str(staging), str(config), commit)
        raise AssertionError('a cancelled promotion completed')
    except OSError:
        pass
    require((config / '.credentials.json').read_text() == 'old', 'a cancelled promotion renamed')
    require(not list(config.glob('*.signin-partial')), 'a partial copy was left behind')


def test_sigterm_sets_the_cancel_event():
    previous = signal.getsignal(signal.SIGTERM)
    try:
        cancelled = signin.cancel_on_sigterm()
        os.kill(os.getpid(), signal.SIGTERM)
        time.sleep(0.1)
        require(cancelled.is_set(), 'SIGTERM did not cancel the sign-in')
    finally:
        signal.signal(signal.SIGTERM, previous)



def test_a_control_cancel_is_atomic_with_promotion():
    root = Path(tempfile.mkdtemp(prefix='claude-commit-'))
    staging, config = root / 'staging', root / 'account'
    staging.mkdir()
    config.mkdir()
    (staging / '.credentials.json').write_text('new')
    (config / '.credentials.json').write_text('old')
    commit = signin.Commit()
    signin.promote(str(staging), str(config), commit)
    require(commit.promoted and (config / '.credentials.json').read_text() == 'new', 'not promoted')
    require(commit.cancel() is False, 'a cancel after promotion was reported as cancelled')
    commit = signin.Commit()
    require(commit.cancel() is True and commit.cancelled.is_set(), 'a cancel before promotion failed')
    (staging / '.credentials.json').write_text('newer')
    try:
        signin.promote(str(staging), str(config), commit)
        raise AssertionError('a cancelled commit promoted')
    except OSError:
        pass
    require((config / '.credentials.json').read_text() == 'new', 'a cancelled commit renamed')


def test_cancel_over_the_control_port_before_and_after_promotion():
    for cancel_first in (True, False):
        root, config, claude = fixture('claude.ai')
        (config / '.credentials.json').write_text('current-login')
        (root / 'staging' / 'transcript').write_bytes(RECORDED)
        token = 'd' * 64
        port, result_path, outcome, server = browser(config, claude, token)
        wait_for(port, token, 'waiting_for_code')
        if cancel_first:
            status, _ = call(port, token, 'POST', '/cancel', {})
            require(status == 200, 'a cancel before the code was refused')
            server.join(15)
            require(outcome == [None] and not result_path.exists(), 'a cancelled sign-in wrote a result')
            require((config / '.credentials.json').read_text() == 'current-login', 'a cancel changed the login')
        else:
            require(call(port, token, 'POST', '/code', {'code': 'fixture-code#STATE'})[0] == 200, 'code refused')
            # Cancel as soon as the login is promoted, while the server still answers.
            deadline = time.time() + 15
            status = None
            while time.time() < deadline:
                if (config / '.credentials.json').read_text() != 'current-login':
                    try:
                        status, _ = call(port, token, 'POST', '/cancel', {})
                    except OSError:
                        status = 'closed'
                    break
                time.sleep(0.01)
            require(status in (409, 'closed'), 'a cancel after promotion was accepted: ' + repr(status))
            server.join(15)
            require(outcome and outcome[0] and signin.subscribed(outcome[0]), 'the promoted login lost its result')


def _jwt(claims):
    import base64
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip('=')
    return f'e30.{payload}.sig'


def _write_exe(path, content):
    path.write_text(content)
    path.chmod(stat.S_IRWXU)
    return str(path)


def test_unified_authorize_urls_are_provider_scoped():
    google_ok = 'Open https://accounts.google.com/o/oauth2/v2/auth?client_id=c&state=s now'
    require(signin.authorize_url_for('gemini', google_ok)
            == 'https://accounts.google.com/o/oauth2/v2/auth?client_id=c&state=s',
            'valid Google OAuth URL refused')
    require(signin.authorize_url_for('claude', google_ok) is None, 'Claude accepted Google URL')
    for bad in ('Open https://evil.example/o/oauth2/auth?x=1 ',
                'Open http://accounts.google.com/o/oauth2/auth?x=1 ',
                'Open https://accounts.google.com:8443/o/oauth2/auth?x=1 ',
                'Open https://accounts.google.com/o/oauth2/auth '):
        require(signin.authorize_url_for('gemini', bad) is None, 'Gemini accepted bad URL: ' + bad)
    require(signin.authorize_url_for('codex', 'Visit https://auth.openai.com/codex/device\n')
            == 'https://auth.openai.com/codex/device', 'valid Codex device URL refused')
    require(signin.authorize_url_for('codex', 'Visit https://evil.example/codex/device\n') is None,
            'Codex accepted evil URL')
    require(signin.codex_user_code('Enter \x1b[1mWXYZ-12345\x1b[0m now') == 'WXYZ-12345',
            'Codex user_code not extracted')


def test_unified_claude_setup_token_one_shot_result_and_no_secret_in_termination():
    root = Path(tempfile.mkdtemp(prefix='unified-claude-'))
    staging = root / 'staging'
    staging.mkdir()
    result_path = root / 'termination'
    secret_token = 'sk-ant-oat01-' + 'A9_z-' * 12
    fake_claude = _write_exe(root / 'claude', f'''#!/usr/bin/env python3
import os, sys
assert sys.argv[1:] == ['setup-token'], sys.argv
assert 'ANTHROPIC_API_KEY' not in os.environ
sys.stdout.write('Open https://claude.com/cai/oauth/authorize?code=true&state=s\\n')
sys.stdout.write('Paste code here if prompted > ')
sys.stdout.flush()
code = sys.stdin.readline().strip()
assert code == 'fixture-code#state', code
sys.stdout.write('Your token is:\\n{secret_token}\\n')
sys.stdout.flush()
''')
    os.environ['ANTHROPIC_API_KEY'] = 'sk-ant-must-not-leak'
    token = '1' * 64
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    port = free_port()
    outcome = []
    server = threading.Thread(target=lambda: outcome.append(signin.unified_serve(
        port, digest, 'claude', binary=fake_claude, staging_root=str(staging),
        result_path=str(result_path), seconds=20, claim_seconds=15)))
    server.start()
    reply = wait_for(port, token, 'waiting_for_code')
    require(reply['needs_code'] is True and reply['url'].startswith('https://claude.com/'), 'bad status')
    # /result before completion must be refused.
    require(call(port, token, 'POST', '/result', {})[0] == 409, '/result accepted before ready')
    require(call(port, '0' * 64, 'POST', '/result', {})[0] == 403, '/result accepted bad bearer')
    status, reply = call(port, token, 'POST', '/code', {'code': 'fixture-code#state'})
    require(status == 200 and reply['state'] == 'verifying', 'code refused')
    wait_for(port, token, 'ready_to_claim')
    status, claimed = call(port, token, 'POST', '/result', {})
    require(status == 200, f'/result failed: {status}')
    require(claimed == {'provider': 'claude', 'token': secret_token, 'email': None},
            'unexpected claimed payload: ' + json.dumps(claimed))
    # Second claim (if server still closing) must be refused; never return twice.
    try:
        second_status, _ = call(port, token, 'POST', '/result', {})
        require(second_status == 409, f'second /result returned {second_status}')
    except OSError:
        pass
    server.join(15)
    require(not server.is_alive(), 'unified claude runner did not exit')
    term_text = result_path.read_text()
    require(json.loads(term_text) == {'claimed': True, 'provider': 'claude'}, term_text)
    require(secret_token not in term_text, 'token leaked into termination log')
    require(not list(staging.iterdir()), 'scratch dir was not cleaned up')


def _unified_claude_after_code(after_code, verify_seconds=None):
    """Run the unified Claude runner against a fake `claude setup-token`
    that prints `after_code` once the code arrives and then never exits.
    Returns (claimed payload or None, termination dict or None, seconds)."""
    root = Path(tempfile.mkdtemp(prefix='unified-claude-hang-'))
    staging = root / 'staging'
    staging.mkdir()
    result_path = root / 'termination'
    fake_claude = _write_exe(root / 'claude', f'''#!/usr/bin/env python3
import sys, time
sys.stdout.write('Open https://claude.com/cai/oauth/authorize?code=true&state=s\\n')
sys.stdout.write('Paste code here if prompted > ')
sys.stdout.flush()
sys.stdin.readline()
sys.stdout.write({after_code!r})
sys.stdout.flush()
time.sleep(600)
''')
    token = '2' * 64
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    port = free_port()
    saved = signin.VERIFY_SECONDS
    if verify_seconds is not None:
        signin.VERIFY_SECONDS = verify_seconds
    try:
        server = threading.Thread(target=lambda: signin.unified_serve(
            port, digest, 'claude', binary=fake_claude, staging_root=str(staging),
            result_path=str(result_path), seconds=30, claim_seconds=10))
        started = time.monotonic()
        server.start()
        wait_for(port, token, 'waiting_for_code')
        call(port, token, 'POST', '/code', {'code': 'fixture-code#state'})
        claimed = None
        while server.is_alive() and time.monotonic() - started < 25:
            try:
                status, reply = call(port, token, 'GET', '/status')
            except OSError:
                break
            if status == 200 and reply.get('state') == 'ready_to_claim':
                claimed = call(port, token, 'POST', '/result', {})[1]
                break
            time.sleep(0.2)
        server.join(25)
        require(not server.is_alive(), 'the runner did not exit')
        elapsed = time.monotonic() - started
    finally:
        signin.VERIFY_SECONDS = saved
    text = result_path.read_text() if result_path.exists() else None
    return claimed, (json.loads(text) if text else None), elapsed


def test_a_token_on_screen_finishes_without_waiting_for_claude_to_exit():
    secret = 'sk-ant-oat01-' + 'Hq3_' * 20
    claimed, term, elapsed = _unified_claude_after_code(
        'Long-lived authentication token created successfully!\r\n'
        'Your OAuth token (valid for 1 year):\r\n\r\n' + secret + '\r\n\r\n'
        "Store this token securely. You won't be able to see it again.\r\n")
    require(claimed == {'provider': 'claude', 'token': secret, 'email': None}, repr(claimed))
    require(term == {'claimed': True, 'provider': 'claude'}, repr(term))
    require(elapsed < 15, 'waited for Claude Code to exit: %.1fs' % elapsed)


def test_a_token_row_without_the_rest_of_its_frame_is_not_taken():
    lines = ['Your OAuth token (valid for 1 year):', 'sk-ant-oat01-' + 'a' * 40]
    require(signin.claude_screen_outcome(lines) == (None, None), 'a possibly partial row was taken')
    require(signin.claude_screen_outcome(lines + ['Store this token securely.'])[0] == 'token', 'complete frame refused')


def test_a_refused_code_fails_fast_with_a_reason():
    claimed, term, elapsed = _unified_claude_after_code(
        "OAuth error: That code wasn't accepted. It may be incomplete, expired, already used, "
        'or from an earlier sign-in attempt. Press Enter to retry.\r\n')
    require(claimed is None, 'a refused code produced a credential')
    require(term == {'failed': True, 'provider': 'claude', 'reason': 'code_refused'}, repr(term))
    require(elapsed < 15, 'waited out the limit after a refusal: %.1fs' % elapsed)


def test_no_screen_result_reports_no_result():
    claimed, term, _ = _unified_claude_after_code('working...\r\n', verify_seconds=2)
    require(claimed is None, 'no screen result produced a credential')
    require(term == {'failed': True, 'provider': 'claude', 'reason': 'no_result'}, repr(term))


def test_the_redacted_screen_never_holds_a_code_or_token():
    lines = ['  Paste code here if prompted > AbCdEfGhIjKlMnOpQrStUv#WxYz0123456789  ',
             'sk-ant-oat01-' + 'z' * 60, 'OAuth error: That code was not accepted.']
    shown = signin.redacted_screen(lines)
    require(not any('AbCdEf' in l or 'zzzz' in l for l in shown), repr(shown))
    require(shown[-1] == 'OAuth error: That code was not accepted.', repr(shown))


def test_unified_codex_device_auth_and_validation():
    root = Path(tempfile.mkdtemp(prefix='unified-codex-'))
    staging = root / 'staging'
    staging.mkdir()
    result_path = root / 'termination'
    acct_id = 'acct_test_12345'
    id_tok = _jwt({'https://api.openai.com/auth': {'chatgpt_account_id': acct_id},
                   'email': 'dev@voltage.cloud'})
    acc_tok = _jwt({'exp': 1900000000})
    auth_doc = json.dumps({
        'auth_mode': 'chatgpt',
        'OPENAI_API_KEY': None,
        'tokens': {
            'id_token': id_tok,
            'access_token': acc_tok,
            'refresh_token': 'rt-fixture-secret',
            'account_id': acct_id,
        },
    })
    ready_flag = root / 'approve'
    fake_codex = _write_exe(root / 'codex', f'''#!/usr/bin/env python3
import os, sys, time
assert sys.argv[1:] == ['-c', 'cli_auth_credentials_store="file"', 'login', '--device-auth'], sys.argv
home = os.environ['CODEX_HOME']
assert 'cli_auth_credentials_store = "file"' in open(os.path.join(home, 'config.toml')).read()
assert 'OPENAI_API_KEY' not in os.environ
sys.stdout.write('1. Open https://auth.openai.com/codex/device\\n2. Enter ABCD-98765\\n')
sys.stdout.flush()
while not os.path.exists({str(ready_flag)!r}):
    time.sleep(0.05)
with open(os.path.join(home, 'auth.json'), 'w') as f:
    f.write({auth_doc!r})
''')
    os.environ['OPENAI_API_KEY'] = 'sk-must-not-leak'
    token = '2' * 64
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    port = free_port()
    outcome = []
    server = threading.Thread(target=lambda: outcome.append(signin.unified_serve(
        port, digest, 'codex', binary=fake_codex, staging_root=str(staging),
        result_path=str(result_path), seconds=20, claim_seconds=15)))
    server.start()
    reply = wait_for(port, token, 'waiting_for_browser')
    require(reply == {'state': 'waiting_for_browser',
                      'url': 'https://auth.openai.com/codex/device',
                      'user_code': 'ABCD-98765',
                      'needs_code': False}, 'unexpected codex status: ' + json.dumps(reply))
    # Codex never takes a pasted code.
    require(call(port, token, 'POST', '/code', {'code': 'abcdefghij'})[0] == 400,
            'codex accepted POST /code')
    ready_flag.write_text('ok')
    wait_for(port, token, 'ready_to_claim')
    status, claimed = call(port, token, 'POST', '/result', {})
    require(status == 200 and claimed['provider'] == 'codex', 'codex claim failed')
    require(claimed['tokens']['account_id'] == acct_id and claimed['email'] == 'dev@voltage.cloud',
            'unexpected codex tokens')
    server.join(15)
    require(not server.is_alive(), 'codex runner did not exit')
    term_text = result_path.read_text()
    require(json.loads(term_text) == {'claimed': True, 'provider': 'codex'}, term_text)
    require('rt-fixture-secret' not in term_text, 'codex refresh token leaked to termination log')

    # Mismatched chatgpt_account_id must fail cleanly without exposing tokens.
    bad_dir = root / 'bad-codex'
    bad_dir.mkdir()
    (bad_dir / 'auth.json').write_text(json.dumps({
        'auth_mode': 'chatgpt', 'OPENAI_API_KEY': None,
        'tokens': {'id_token': id_tok, 'access_token': acc_tok,
                   'refresh_token': 'rt', 'account_id': 'wrong_acct'},
    }))
    payload, reason = signin.extract_codex_result(str(bad_dir))
    require(payload is None and reason == 'invalid_auth', f'mismatched account accepted: {reason}')


def test_unified_gemini_login_and_domain_enforcement():
    for email, should_pass in (('alice@voltage.cloud', True), ('alice@gmail.com', False)):
        root = Path(tempfile.mkdtemp(prefix='unified-gemini-'))
        staging = root / 'staging'
        staging.mkdir()
        result_path = root / 'termination'
        token_json = json.dumps({
            'auth_method': 'consumer',
            'id_token_email': email,
            'token': {'access_token': 'ya29.fixture', 'refresh_token': '1//fixture'},
        })
        fake_agy = _write_exe(root / 'agy', f'''#!/usr/bin/env python3
import os, sys
assert 'GEMINI_API_KEY' not in os.environ and 'GOOGLE_API_KEY' not in os.environ
assert os.environ.get('AGY_UNIFIED_LOGIN') == 'false'
if sys.argv[1:] == ['login', '--no-browser']:
    sys.stdout.write('Open https://accounts.google.com/o/oauth2/v2/auth?client_id=agy&state=xyz\\n')
    sys.stdout.write('Paste authorization code: ')
    sys.stdout.flush()
    code = sys.stdin.readline().strip()
    assert code == '4/0AeanS0_fixture-code', code
    target = os.path.join(os.environ['HOME'], '.gemini', 'antigravity-cli')
    os.makedirs(target, exist_ok=True)
    with open(os.path.join(target, 'antigravity-oauth-token'), 'w') as f:
        f.write({token_json!r})
elif sys.argv[1:] == ['login', '--status']:
    print('Signed in as {email} (Google OAuth).')
else:
    sys.exit(2)
''')
        os.environ['GEMINI_API_KEY'] = 'AIza-must-not-leak'
        token = '3' * 64
        digest = signin.hashlib.sha256(token.encode()).hexdigest()
        port = free_port()
        outcome = []
        server = threading.Thread(target=lambda: outcome.append(signin.unified_serve(
            port, digest, 'gemini', binary=fake_agy, staging_root=str(staging),
            result_path=str(result_path), seconds=20, claim_seconds=15)))
        server.start()
        reply = wait_for(port, token, 'waiting_for_code')
        require(reply['needs_code'] is True
                and reply['url'].startswith('https://accounts.google.com/o/oauth2/'),
                'bad gemini status: ' + json.dumps(reply))
        # Google OAuth code containing `/` is accepted.
        status, reply = call(port, token, 'POST', '/code', {'code': '4/0AeanS0_fixture-code'})
        require(status == 200 and reply['state'] == 'verifying', 'gemini code refused')
        if should_pass:
            wait_for(port, token, 'ready_to_claim')
            status, claimed = call(port, token, 'POST', '/result', {})
            require(status == 200 and claimed['provider'] == 'gemini' and claimed['email'] == email,
                    'gemini claim failed')
            import base64
            require(json.loads(base64.b64decode(claimed['login']))['id_token_email'] == email,
                    'gemini login payload mismatch')
            server.join(15)
            require(json.loads(result_path.read_text()) == {'claimed': True, 'provider': 'gemini'},
                    'unexpected gemini termination')
        else:
            server.join(15)
            require(not server.is_alive(), 'rejected gemini runner did not exit')
            term = json.loads(result_path.read_text())
            require(term == {'failed': True, 'provider': 'gemini', 'reason': 'wrong_domain'},
                    'unexpected rejection termination: ' + json.dumps(term))
            require('ya29.fixture' not in result_path.read_text(), 'gemini token leaked')


def test_unified_grok_device_auth_and_validation():
    root = Path(tempfile.mkdtemp(prefix='unified-grok-'))
    staging = root / 'staging'
    staging.mkdir()
    result_path = root / 'termination'
    auth_doc = json.dumps({
        'https://auth.x.ai::user-1': {
            'key': 'xai-oauth-fixture-secret',
            'email': 'dev@voltage.cloud',
            'refresh_token': 'xai-rt-fixture-secret',
        },
    })
    ready_flag = root / 'approve'
    fake_grok = _write_exe(root / 'grok', f'''#!/usr/bin/env python3
import os, sys, time
assert sys.argv[1:] == ['login', '--device-auth'], sys.argv
grok_home = os.environ['GROK_HOME']
assert 'XAI_API_KEY' not in os.environ and 'GROK_API_KEY' not in os.environ
sys.stdout.write('Upgrade at https://grok.com/supergrok\\nOpen https://accounts.x.ai/oauth2/device?user_code=GROK-12345\\nEnter code GROK-12345\\n')
sys.stdout.flush()
while not os.path.exists({str(ready_flag)!r}):
    time.sleep(0.05)
os.makedirs(grok_home, exist_ok=True)
with open(os.path.join(grok_home, 'auth.json'), 'w') as f:
    f.write({auth_doc!r})
''')
    os.environ['XAI_API_KEY'] = 'xai-must-not-leak'
    token = '5' * 64
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    port = free_port()
    outcome = []
    server = threading.Thread(target=lambda: outcome.append(signin.unified_serve(
        port, digest, 'grok', binary=fake_grok, staging_root=str(staging),
        result_path=str(result_path), seconds=20, claim_seconds=15)))
    server.start()
    reply = wait_for(port, token, 'waiting_for_browser')
    require(reply == {'state': 'waiting_for_browser',
                      'url': 'https://accounts.x.ai/oauth2/device?user_code=GROK-12345',
                      'user_code': 'GROK-12345',
                      'needs_code': False}, 'unexpected grok status: ' + json.dumps(reply))
    # Grok device auth never takes a pasted code.
    require(call(port, token, 'POST', '/code', {'code': 'abcdefghij'})[0] == 400,
            'grok accepted POST /code')
    ready_flag.write_text('ok')
    wait_for(port, token, 'ready_to_claim')
    status, claimed = call(port, token, 'POST', '/result', {})
    require(status == 200 and claimed['provider'] == 'grok' and claimed['email'] == 'dev@voltage.cloud',
            'grok claim failed: ' + json.dumps(claimed))
    import base64
    decoded = json.loads(base64.b64decode(claimed['login']))
    require(decoded['https://auth.x.ai::user-1']['key'] == 'xai-oauth-fixture-secret',
            'grok login payload mismatch')
    server.join(15)
    require(not server.is_alive(), 'grok runner did not exit')
    term_text = result_path.read_text()
    require(json.loads(term_text) == {'claimed': True, 'provider': 'grok'}, term_text)
    require('xai-oauth-fixture-secret' not in term_text and 'xai-rt-fixture-secret' not in term_text,
            'grok secret leaked to termination log')

    # Empty, whitespace-only, or oversized auth.json fails cleanly without exposing tokens.
    bad_dir = root / 'bad-grok' / '.grok'
    bad_dir.mkdir(parents=True)
    for bad in ('{}', '{"access_token": "   "}', '{"k": "' + 'a' * 7000 + '"}'):
        (bad_dir / 'auth.json').write_text(bad)
        payload, reason = signin.extract_grok_result(str(bad_dir.parent))
        require(payload is None and reason == 'invalid_auth', f'bad grok auth accepted: {reason}')


def test_unified_cancel_before_claim_clears_vault_and_writes_no_termination():
    root = Path(tempfile.mkdtemp(prefix='unified-cancel-'))
    staging = root / 'staging'
    staging.mkdir()
    result_path = root / 'termination'
    secret_token = 'sk-ant-oat01-' + 'B8_y-' * 12
    fake_claude = _write_exe(root / 'claude', f'''#!/usr/bin/env python3
import sys
sys.stdout.write('Open https://claude.com/cai/oauth/authorize?code=true&state=s\\nPaste code here > ')
sys.stdout.flush()
sys.stdin.readline()
sys.stdout.write('{secret_token}\\n')
sys.stdout.flush()
''')
    token = '4' * 64
    digest = signin.hashlib.sha256(token.encode()).hexdigest()
    port = free_port()
    outcome = []
    server = threading.Thread(target=lambda: outcome.append(signin.unified_serve(
        port, digest, 'claude', binary=fake_claude, staging_root=str(staging),
        result_path=str(result_path), seconds=20, claim_seconds=15)))
    server.start()
    wait_for(port, token, 'waiting_for_code')
    require(call(port, token, 'POST', '/code', {'code': 'fixture-code#state'})[0] == 200, 'code refused')
    wait_for(port, token, 'ready_to_claim')
    status, _ = call(port, token, 'POST', '/cancel', {})
    require(status == 200, f'cancel before claim failed: {status}')
    server.join(15)
    require(not server.is_alive(), 'cancelled unified runner did not exit')
    require(outcome == [None] and not result_path.exists(), 'cancelled unified runner wrote termination log')
    require(not list(staging.iterdir()), 'scratch dir was not cleaned up')


if __name__ == '__main__':
    for name, test in sorted(globals().items()):
        if name.startswith('test_') and callable(test):
            test()
            print('ok', name)
    sys.exit(0)
