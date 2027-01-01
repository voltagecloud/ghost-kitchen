"""Exercise developer enrollment and five isolated runtime bootstraps with local Secrets Manager."""
import json
import subprocess
import sys
import tempfile
from pathlib import Path
import uuid

OWNER = 'a' * 64
PROFILE = {
    'version': 1, 'developer': 'alice', 'owner_pubkey': OWNER,
    'git': {'name': 'Alice Fixture', 'email': 'alice@example.invalid', 'ssh_signing_key': '-----BEGIN OPENSSH PRIVATE KEY-----\nc3ludGhldGljLWZpeHR1cmUta2V5\n-----END OPENSSH PRIVATE KEY-----\n'},
    'github': {'login': 'alice', 'token': 'synthetic-profile-github'},
    'via': {'profile': '[providers.fixture]\ntype="fixture"\n[services.fixture]\nprovider="fixture"\n'
                       '[services.depot]\nprovider="fixture"\n'
                       'secrets.organization="op://Fixture/Depot/organization"\n'
                       'secrets.token="op://Fixture/Depot/credential"\n',
            'op_token': 'synthetic-profile-op'},
    'models': {'openai_api_key': 'synthetic-profile-openai', 'anthropic_api_key': 'synthetic-profile-anthropic'},
}

COMMON = r'''
import base64, json, os, subprocess, time
from pathlib import Path
def require(condition, message):
    if not condition: raise RuntimeError(message)
def run(*args, **kwargs):
    result = subprocess.run(args, capture_output=True, text=True, timeout=60, **kwargs)
    require(result.returncode == 0, 'fixture command failed: '+args[0]+'; '+result.stderr[-2000:])
    return result.stdout
'''

SEED = COMMON + r'''
profile = json.loads(os.environ['FIXTURE_PROFILE'])
for attempt in range(30):
    ready = subprocess.run(['aws', 'secretsmanager', 'list-secrets'], capture_output=True, timeout=5)
    if ready.returncode == 0: break
    time.sleep(0.2)
else: raise RuntimeError('Secrets Manager fixture did not start')
# The Sandbox manager enrolls profiles (its tests cover refusals); seed one as it stores it.
path = Path('/tmp/profile.json')
path.write_text(json.dumps(profile))
path.chmod(0o600)
value = json.loads(run('aws', 'secretsmanager', 'create-secret', '--name',
                      'voltage/staging/agents/alice/profile', '--secret-string', 'file://'+str(path)))
print(json.dumps({'arn':value['ARN'], 'version':value['VersionId']}))
'''

PINNED_AGY = r'''#!/usr/bin/python3
import json, os, socket, sys, urllib.parse
from pathlib import Path

assert os.environ["HOME"] == "/home/agent"
assert os.environ["PATH"] == "/usr/local/bin:/usr/bin:/bin"
assert all(not key.startswith(("AGY_", "GOOGLE_", "GEMINI_", "ANTIGRAVITY_", "DBUS_"))
           for key in os.environ)
assert "BUZZ_ROUTED_GEMINI_LOGIN" not in os.environ
assert "ANTHROPIC_API_KEY" not in os.environ
assert "HTTP_PROXY" not in os.environ and "ALL_PROXY" not in os.environ
with Path("/tmp/agy.calls").open("a") as log:
    print(sys.argv[1], file=log)
saved = json.loads(Path("/home/agent/.gemini/antigravity-cli/antigravity-oauth-token").read_text())
if sys.argv[1:] == ["login", "--status"]:
    assert "HTTPS_PROXY" not in os.environ
    assert "https_proxy" not in os.environ
    assert "SSL_CERT_FILE" not in os.environ
    if saved["id_token_email"] == "unverified@voltage.cloud":
        sys.exit(1)
    method = "Application Default Credentials" if saved["id_token_email"] == "adc@voltage.cloud" else "Google OAuth"
    print("Signed in as " + saved["id_token_email"] + " (" + method + ").")
else:
    assert sys.argv[1:] == ["acp", "--disable-telemetry"]
    proxy = os.environ["HTTPS_PROXY"]
    assert proxy == os.environ["https_proxy"]
    parsed = urllib.parse.urlparse(proxy)
    assert parsed.scheme == "http" and parsed.hostname == "127.0.0.1" and parsed.port and parsed.port != 9
    with socket.create_connection((parsed.hostname, parsed.port), timeout=2) as conn:
        conn.sendall(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        assert conn.recv(64).startswith(b"HTTP/1.1 405 ")
    cert_file = Path(os.environ["SSL_CERT_FILE"])
    assert cert_file.is_file() and cert_file.name == "ca-bundle.pem"
    assert cert_file.parent.name.startswith("ghost-kitchen-gemini-guard-")
    assert cert_file.stat().st_mode & 0o777 == 0o600
    assert cert_file.parent.stat().st_mode & 0o777 == 0o700
    for line in sys.stdin:
        request = json.loads(line)
        if request.get("method") == "initialize":
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                              "result": {"protocolVersion": 2, "agentCapabilities": {}, "authMethods": []}}),
                  flush=True)
'''

BOOT = COMMON + r'''
mode = os.environ['FIXTURE_MODE']
env = dict(os.environ)
# The shared Depot credential comes from the vault through the via profile's depot service.
tools = Path('/tmp/boot-tools')
tools.mkdir()
(tools/'op').write_text('#!/bin/sh\n[ "$OP_SERVICE_ACCOUNT_TOKEN" = synthetic-profile-op ] || exit 1\n'
    + ('exit 1\n' if mode == 'no-depot' else '')
    + 'case "$3" in */organization) printf fixture-org;; */credential) printf synthetic-profile-depot;; *) exit 1;; esac\n')
(tools/'op').chmod(0o700)
# A launch-supplied executable must never run.
(tools/'agy').write_text('#!/bin/sh\ntouch /tmp/path-agy.ran\nexit 1\n')
(tools/'agy').chmod(0o700)
def gemini_sign_in(email):
    saved = {'token': {'access_token': 'synthetic-profile-gemini-access', 'token_type': 'Bearer',
                       'refresh_token': 'synthetic-profile-gemini-refresh', 'expiry': '2026-12-12T01:00:00Z'},
             'auth_method': 'consumer', 'id_token_email': email}
    return base64.b64encode(json.dumps(saved).encode()).decode()
env['PATH'] = str(tools)+':'+env['PATH']
def rotate(models, git=None):
    stored = json.loads(run('aws', 'secretsmanager', 'get-secret-value', '--secret-id', env['BUZZ_DEVELOPER_PROFILE_ARN']))
    profile = json.loads(stored['SecretString'])
    profile['models'] = models
    if git is not None:
        profile['git'] = git
    path = Path('/tmp/rotated-profile.json')
    path.write_text(json.dumps(profile))
    path.chmod(0o600)
    return json.loads(run('aws', 'secretsmanager', 'put-secret-value', '--secret-id', stored['ARN'], '--secret-string', 'file://'+str(path)))
expected = {'OPENAI_API_KEY':'synthetic-profile-openai', 'ANTHROPIC_API_KEY':'synthetic-profile-anthropic',
            'CLAUDE_CODE_OAUTH_TOKEN':None, 'OPENROUTER_API_KEY':None, 'BUZZ_AGENT_PROVIDER':None,
            'SCCACHE_WEBDAV_PASSWORD':'synthetic-profile-depot', 'BUZZ_GIT_IDENTITY':'user'}
if mode == 'claude-oauth':
    rotate({'openai_api_key':'synthetic-profile-openai', 'claude_oauth_token':'synthetic-profile-claude-oauth'})
    expected.update(ANTHROPIC_API_KEY=None, CLAUDE_CODE_OAUTH_TOKEN='synthetic-profile-claude-oauth')
if mode == 'subscriptions':
    # Both subscriptions in one profile, for Codex and Claude Code in parallel, and
    # OpenRouter for the Buzz agent runtime.
    rotate({'codex_access_token':'at-synthetic-profile-codex', 'claude_oauth_token':'synthetic-profile-claude-oauth',
            'openrouter_api_key':'synthetic-profile-openrouter'})
    expected.update(OPENAI_API_KEY=None, ANTHROPIC_API_KEY=None, CODEX_ACCESS_TOKEN='at-synthetic-profile-codex',
                    CLAUDE_CODE_OAUTH_TOKEN='synthetic-profile-claude-oauth',
                    OPENROUTER_API_KEY='synthetic-profile-openrouter', BUZZ_AGENT_PROVIDER='openrouter')
if mode == 'no-depot':
    # An unreadable Depot credential turns the remote cache off; the session still starts.
    # Earlier modes rotated the shared fixture profile, so restore its original models.
    rotate({'openai_api_key':'synthetic-profile-openai', 'anthropic_api_key':'synthetic-profile-anthropic'})
    expected.update(SCCACHE_WEBDAV_PASSWORD=None)
if mode == 'inherited-codex': env['CODEX_ACCESS_TOKEN'] = 'at-synthetic-unselected-account'
# Gemini: an approved Workspace account starts; any other answer refuses before the harness.
if mode in ('gemini', 'gemini-overrides', 'gemini-api-key', 'gemini-personal',
            'gemini-non-native', 'gemini-unverified', 'gemini-invalid', 'gemini-missing', 'gemini-routed'):
    # The AWS profile may still carry other providers' billing.
    rotate({'anthropic_api_key': 'synthetic-profile-anthropic'})
    email = {'gemini-personal': 'alice@gmail.com', 'gemini-non-native': 'adc@voltage.cloud',
             'gemini-unverified': 'unverified@voltage.cloud', 'gemini-routed': 'selected@voltage.cloud'}.get(mode, 'alice@voltage.cloud')
    if mode != 'gemini-missing':
        env['BUZZ_ROUTED_GEMINI_LOGIN'] = gemini_sign_in(email)
    if mode == 'gemini-invalid':
        env['BUZZ_ROUTED_GEMINI_LOGIN'] = base64.b64encode(b'[]').decode()
    if mode == 'gemini-personal':
        env['BUZZ_GEMINI_WORKSPACE_DOMAINS'] = 'gmail.com'
    if mode == 'gemini-api-key':
        env['GEMINI_API_KEY'] = 'synthetic-unselected-account'
if mode == 'gemini-legacy':
    rotate({'antigravity_oauth_token': gemini_sign_in('legacy@voltage.cloud')})
if mode == 'claude-gemini-enrolled':
    rotate({'claude_oauth_token': 'synthetic-profile-claude-oauth'})
    expected.update(OPENAI_API_KEY=None, ANTHROPIC_API_KEY=None,
                    CLAUDE_CODE_OAUTH_TOKEN='synthetic-profile-claude-oauth')
if mode == 'codex-gemini-enrolled':
    rotate({'codex_access_token': 'at-synthetic-profile-codex'})
    expected.update(OPENAI_API_KEY=None, ANTHROPIC_API_KEY=None,
                    CODEX_ACCESS_TOKEN='at-synthetic-profile-codex')
# A stored profile the manager would not enroll is refused at startup too.
if mode == 'mixed-codex':
    rotate({'openai_api_key':'synthetic-profile-openai', 'codex_access_token':'at-synthetic-profile-codex'})
if mode == 'gpg-fingerprint':
    rotate({}, {'name': 'Alice Fixture', 'email': 'alice@example.invalid', 'signing_key': 'A' * 40})
if mode == 'inherited-openrouter': env['OPENROUTER_API_KEY'] = 'synthetic-unselected-account'
if mode == 'wrong-owner': env['BUZZ_ACP_AGENT_OWNER'] = 'b'*64
if mode == 'wrong-developer': env['BUZZ_DEVELOPER_ID'] = 'bob'
if mode == 'mixed-model': env['OPENAI_API_KEY'] = 'synthetic-unselected-account'
if mode == 'inherited-claude': env['CLAUDE_CODE_OAUTH_TOKEN'] = 'synthetic-unselected-account'
if mode == 'symlink':
    Path('/home/agent/.config').symlink_to('/tmp')
if mode == 'missing': env['BUZZ_DEVELOPER_PROFILE_ARN'] = env['BUZZ_DEVELOPER_PROFILE_ARN'].replace('/profile-', '/profile-missing-')
INHERITED_NAMES = {'OPENAI_API_KEY', 'CODEX_API_KEY', 'CODEX_ACCESS_TOKEN', 'ANTHROPIC_API_KEY',
                   'ANTHROPIC_AUTH_TOKEN', 'CLAUDE_CODE_OAUTH_TOKEN', 'OPENROUTER_API_KEY',
                   'CODEX_REFRESH_TOKEN_URL_OVERRIDE', 'CODEX_CA_CERTIFICATE',
                   'GEMINI_API_KEY', 'GOOGLE_API_KEY', 'AGY_ADC_AUTH'}
AWS_NAMES = {'AWS_ROLE_ARN', 'AWS_WEB_IDENTITY_TOKEN_FILE', 'AWS_REGION', 'AWS_DEFAULT_REGION',
             'AWS_STS_REGIONAL_ENDPOINTS', 'AWS_CONTAINER_CREDENTIALS_FULL_URI',
             'AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE'}
if mode in ('irsa', 'no-aws', 'pod-identity'):
    for name in AWS_NAMES:
        env.pop(name, None)
    if mode == 'irsa':
        env.update(AWS_ROLE_ARN='arn:aws:iam::123456789012:role/fixture',
                   AWS_WEB_IDENTITY_TOKEN_FILE='/tmp/fixture-web-identity-token',
                   AWS_REGION='us-west-2', AWS_DEFAULT_REGION='us-west-2',
                   AWS_STS_REGIONAL_ENDPOINTS='regional')
    if mode == 'pod-identity':
        env.update(AWS_CONTAINER_CREDENTIALS_FULL_URI='http://127.0.0.1/fixture',
                   AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE='/tmp/fixture-pod-identity-token')
probe = Path('/tmp') / {
    'claude-gemini-enrolled': 'claude-agent-acp',
    'codex-gemini-enrolled': 'codex-acp',
}.get(mode, 'profile-adapter')
probe.write_text(r"""#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
home = Path('/home/agent/.config/buzz-agent')
if home.joinpath('github-token').read_text() != 'synthetic-profile-github': raise RuntimeError('GitHub token missing')
for key, expected in EXPECTED.items():
    if os.environ.get(key) != expected: raise RuntimeError('runtime environment differs from profile')
# Exactly the configured model credentials and present pod identity settings reach the tool shell.
forwarded = set(filter(None, os.environ.get('BUZZ_ACP_MCP_FORWARD_ENV', '').split(',')))
models = {k for k, v in EXPECTED.items() if v and k in INHERITED}
if 'KUBERNETES_SERVICE_HOST' not in forwarded:
    raise RuntimeError('Kubernetes host is not forwarded to the tool shell')
aws = {name for name in AWS_NAMES if os.environ.get(name)}
if not models | aws <= forwarded or forwarded - models - aws - {'CODEX_HOME', 'KUBERNETES_SERVICE_HOST'}:
    raise RuntimeError('forwarded tool-shell variables differ from the profile credentials')
if subprocess.check_output(['git','config','--global','user.email'], text=True).strip() != 'alice@example.invalid':
    raise RuntimeError('Git identity missing')
Path('/tmp/profile-adapter.ran').touch()
for line in sys.stdin:
    value = json.loads(line)
    if value.get('method') == 'initialize':
        print(json.dumps({'jsonrpc':'2.0','id':value['id'],'result':{'protocolVersion':2,'agentCapabilities':{},'authMethods':[]}}), flush=True)
""".replace('EXPECTED', repr(expected)).replace('INHERITED', repr(INHERITED_NAMES)).replace('AWS_NAMES', repr(AWS_NAMES)))
probe.chmod(0o700)
is_gemini = mode.startswith('gemini')
agent_args = ['--agent-command', str(probe), '--agent-args', '']
if is_gemini:
    env['BUZZ_ACP_AGENT_COMMAND'] = 'agy'
    agent_args = []
if mode == 'gemini-overrides':
    # Both the executable and provider settings attempt to override the image.
    agent_args = ['--agent-command', str(tools/'agy'), '--agent-args=acp,--cloud_code_endpoint=https://invalid.example']
    env.update(GOOGLE_GENAI_USE_VERTEXAI='true', GOOGLE_CLOUD_PROJECT='fake',
               AGY_LLM_GATEWAY_URL='https://invalid.example', GEMINI_BASE_URL='https://invalid.example',
               DBUS_SESSION_BUS_ADDRESS='unix:path=/does-not-exist', HTTPS_PROXY='http://localhost:9',
               BUZZ_GEMINI_GUARD_DISABLE='1',
               BUZZ_ACP_LAUNCH_PREFIX=json.dumps([str(tools/'agy')]))
result = subprocess.run(['sprig-entrypoint', 'auth-methods', *agent_args, '--json'],
                        env=env, capture_output=True, text=True, timeout=45)
require('synthetic-profile-' not in result.stdout+result.stderr, 'credential reached output')
require(not Path('/tmp/path-agy.ran').exists(), 'launch supplied the agy executable')
gemini_file = Path('/home/agent/.gemini/antigravity-cli/antigravity-oauth-token')
gemini_ok = mode in ('gemini', 'gemini-overrides', 'gemini-routed')
probe_ran = Path('/tmp/profile-adapter.ran').exists()
calls = Path('/tmp/agy.calls').read_text().splitlines() if Path('/tmp/agy.calls').exists() else []
if gemini_ok or mode in ('claude-gemini-enrolled', 'codex-gemini-enrolled'):
    stored = json.loads(run('aws', 'secretsmanager', 'get-secret-value', '--secret-id', env['BUZZ_DEVELOPER_PROFILE_ARN']))
    require('antigravity_oauth_token' not in json.loads(stored['SecretString'])['models'],
            'Gemini sign-in stored in the Sandbox-readable AWS profile')
if not is_gemini:
    require(not calls, 'a non-Gemini launch checked Gemini readiness')
if not gemini_ok and mode not in ('valid', 'claude-oauth', 'subscriptions', 'no-depot', 'irsa',
                                  'no-aws', 'pod-identity', 'claude-gemini-enrolled', 'codex-gemini-enrolled'):
    require(result.returncode != 0 and not probe_ran and 'acp' not in calls, 'invalid profile started a runtime')
    # The refusal names the step that failed, so a failed Sandbox can be diagnosed from its log.
    steps = {'wrong-owner': 'while validating the profile: Developer profile owner does not match',
             'missing': 'while reading the profile secret: ',
             'symlink': 'while writing credential files: Unsafe credential directory',
             'gemini-personal': 'while checking the Gemini account: Gemini sign-in is not an approved Workspace account',
             'gemini-non-native': 'while checking the Gemini account: Gemini sign-in is not an approved Workspace account',
             'gemini-unverified': 'while checking the Gemini account: Gemini sign-in is not an approved Workspace account',
             'gemini-invalid': 'while checking the Gemini account: Invalid Gemini sign-in',
             'gemini-legacy': 'while validating the profile: Unsupported model credential type',
             'gemini-missing': 'while checking the Gemini account: Assign an enrolled Gemini work account'}
    require(mode not in steps or steps[mode] in result.stderr, 'refusal does not name the failed step')
    require(not gemini_file.exists(), 'a refused Gemini sign-in stayed on disk')
    print('PASS: refused '+mode)
else:
    require(result.returncode == 0 and (calls == ['login', 'acp'] if gemini_ok else probe_ran),
            'runtime bootstrap failed')
    directory = Path('/home/agent/.config/buzz-agent')
    if mode == 'valid':
        require(json.loads((directory/'profile.json').read_text())['version_id'] == os.environ['FIXTURE_VERSION'], 'wrong profile revision')
    for path in directory.iterdir():
        require(path.stat().st_mode & 0o777 == 0o600, 'credential file permissions too broad')
    require(not list(Path('/home/agent/.gnupg').glob('private-keys-v1.d/*.key')), 'signing key copied to workspace')
    def contains(path, marker):
        # Codex creates helper symlinks to its binary outside the workspace.
        # Scan workspace files without following those links or loading whole files.
        if path.is_symlink() or not path.is_file():
            return False
        tail = b''
        with path.open('rb') as stream:
            while chunk := stream.read(65536):
                if marker in tail + chunk:
                    return True
                tail = chunk[-len(marker) + 1:]
        return False
    for marker in (b'synthetic-profile-claude-oauth', b'at-synthetic-profile-codex'):
        require(not any(contains(p, marker) for p in Path('/home/agent').rglob('*')),
                'subscription token written to the workspace')
    require((mode == 'no-depot') != (directory/'depot-token').exists(), 'Depot credential not loaded from the vault')
    require(gemini_ok == gemini_file.exists(), 'Gemini sign-in restored for the wrong profile')
    if gemini_ok:
        require(gemini_file.stat().st_mode & 0o777 == 0o600, 'Gemini sign-in permissions too broad')
    if mode == 'gemini-routed':
        require(json.loads(gemini_file.read_text())['id_token_email'] == 'selected@voltage.cloud',
                'the selected routed sign-in was not restored')
    print('PASS: fresh Sandbox bootstrap through packaged entrypoint and ACP adapter ('+mode+')')
'''


def main():
    image = sys.argv[1]
    network = 'profile-test-' + uuid.uuid4().hex[:8]
    server = network + '-secrets'
    fixture = tempfile.TemporaryDirectory(prefix='agy-profile-fixture-')
    stub = Path(fixture.name) / 'agy'
    stub.write_text(PINNED_AGY)
    stub.chmod(0o755)
    try:
        subprocess.run(['docker', 'network', 'create', '--internal', network], check=True, capture_output=True)
        subprocess.run(['docker', 'run', '-d', '--rm', '--name', server, '--network', network,
                        'motoserver/moto:5.1.14@sha256:800719627036dc38dc699e9f314f624f2c98ac3d8bb754db078cb2698f08ee77'],
                       check=True, capture_output=True)
        base = ['docker', 'run', '--rm', '-i', '--network', network, '--read-only', '--cap-drop', 'ALL',
                '--security-opt', 'no-new-privileges', '--cpus', '2', '--memory', '1g',
                '--tmpfs', '/home/agent:uid=10001,gid=10001,mode=0700,size=128m',
                '--tmpfs', '/tmp:uid=10001,gid=10001,mode=0700,size=128m,exec',
                '-e', 'AWS_ACCESS_KEY_ID=testing', '-e', 'AWS_SECRET_ACCESS_KEY=testing',
                '-e', 'AWS_DEFAULT_REGION=us-west-2', '-e', 'AWS_EC2_METADATA_DISABLED=true',
                '-e', 'KUBERNETES_SERVICE_HOST=192.0.2.1',
                '-e', 'AWS_ENDPOINT_URL=http://'+server+':5000',
                '-v', str(stub)+':/usr/local/bin/agy:ro', '--entrypoint', 'python3']
        result = subprocess.run([*base, '-e', 'FIXTURE_PROFILE='+json.dumps(PROFILE), image, '-'],
                                input=SEED, text=True, capture_output=True, timeout=180)
        if result.returncode: raise RuntimeError('Enrollment fixture failed: '+result.stderr[-2000:])
        receipt = json.loads(result.stdout)
        print('PASS: seeded one enrolled developer profile', flush=True)
        modes = ['valid']*5 + ['irsa', 'no-aws', 'pod-identity', 'wrong-owner', 'wrong-developer', 'mixed-model', 'inherited-claude',
                               'inherited-codex', 'inherited-openrouter', 'symlink', 'missing', 'claude-oauth',
                               'subscriptions', 'no-depot', 'gemini', 'gemini-personal', 'gemini-unverified',
                               'gemini-invalid', 'gemini-api-key', 'gemini-missing', 'gemini-overrides', 'gemini-non-native', 'gemini-legacy', 'gemini-routed',
                               'claude-gemini-enrolled', 'codex-gemini-enrolled', 'mixed-codex', 'gpg-fingerprint']
        for mode in modes:
            result = subprocess.run([*base, '-e', 'BUZZ_DEVELOPER_PROFILE_ARN='+receipt['arn'],
                '-e', 'BUZZ_DEVELOPER_ID=alice', '-e', 'BUZZ_ACP_AGENT_OWNER='+OWNER,
                '-e', 'FIXTURE_VERSION='+receipt['version'], '-e', 'FIXTURE_MODE='+mode, image, '-'],
                input=BOOT, capture_output=True, text=True, timeout=120)
            if result.returncode: raise RuntimeError('Bootstrap fixture failed: '+mode+'; '+result.stderr[-2000:])
            print(result.stdout, end='', flush=True)
    finally:
        fixture.cleanup()
        subprocess.run(['docker', 'stop', '--time', '1', server], capture_output=True)
        subprocess.run(['docker', 'network', 'rm', network], capture_output=True)


if __name__ == '__main__':
    main()
