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

if __name__ == '__main__':
    for name, test in sorted(globals().items()):
        if name.startswith('test_') and callable(test):
            test()
            print('ok', name)
    sys.exit(0)
