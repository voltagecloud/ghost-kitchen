"""Check the packaged checkpoint secret rules against synthetic and repository keys.

Every tracked file that contains a Nostr rule keyword is passed whole to the
image, so a new fixture that the allowlist does not cover fails here rather
than blocking a Sandbox checkpoint later, even when its key is on a later line
than the variable name."""
import json
import secrets
import subprocess
import sys
import tempfile
from pathlib import Path

# The Nostr rules' keywords. Each fits on one line, so a line-based grep finds
# every file that gitleaks would check with those rules.
KEYWORDS = r'nsec1|(buzz(_acp)?|nostr)_private_key'

SCRIPT = r'''
import json, os, re, secrets, subprocess, sys, tempfile
from pathlib import Path

BECH32 = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l'

def findings(files):
    """Rule IDs gitleaks reports per file, with the checkpoint's configuration."""
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)/'scan'
        for name, content in files.items():
            (root/name).parent.mkdir(parents=True, exist_ok=True)
            (root/name).write_text(content)
        report = Path(temp)/'report.json'
        env = {k: v for k, v in os.environ.items() if not k.startswith('GITLEAKS_')}
        result = subprocess.run(['gitleaks', 'dir', str(root),
                                 '--config', '/opt/agent-tools/checkpoint-gitleaks.toml',
                                 '--gitleaks-ignore-path', '/dev/null', '--ignore-gitleaks-allow',
                                 '--no-banner', '--redact', '--log-level', 'error',
                                 '--report-format', 'json', '--report-path', str(report)],
                                env=env, capture_output=True, timeout=60)
        assert result.returncode in (0, 1), 'gitleaks failed to run'
        found = {}
        for finding in json.loads(report.read_text()):
            name = str(Path(finding['File']).relative_to(root))
            found.setdefault(name, set()).add(finding['RuleID'])
        return found

owner_file = 'github-owner-tokens.json'
assert owner_file in findings({owner_file: json.dumps({'example': 'github_pat_' + secrets.token_hex(41)})})

def nostr(found):
    return {name: rules for name, rules in found.items()
            if any(rule.startswith('nostr-') for rule in rules)}

nsec = 'nsec1' + ''.join(secrets.choice(BECH32) for _ in range(58))
key = secrets.token_hex(32)
found = findings({
    'leak.rs': 'let key = "' + nsec + '";\n',
    'upper.txt': nsec.upper() + '\n',
    'event.json': json.dumps({'content': 'key:\n' + nsec}) + '\n',
    'leak.env': 'BUZZ_PRIVATE_KEY=' + key + '\n',
    'leak.sh': 'export NOSTR_PRIVATE_KEY="' + key.upper() + '"\n',
    'mcp-env.json': json.dumps([{'name': 'BUZZ_PRIVATE_KEY', 'value': key}]) + '\n',
    'pretty.json': json.dumps({'name': 'BUZZ_PRIVATE_KEY', 'value': key}, indent=2) + '\n',
    'pod.yaml': '- name: NOSTR_PRIVATE_KEY\n  value: "' + key + '"\n',
    'legacy.env': 'BUZZ_ACP_PRIVATE_KEY=' + key + '\n',
    'kubectl.json': json.dumps({'spec': {'containers': [{'env': [
        {'name': 'BUZZ_PRIVATE_KEY', 'value': key}]}]}}, indent=4) + '\n',
    'folded.yaml': '              - name: NOSTR_PRIVATE_KEY\n                value: >-\n'
                   '                  ' + key + '\n',
    'wrapped.py': 'NOSTR_PRIVATE_KEY = (\n    "' + key + '"\n)\n',
    'hash.txt': 'sha256 ' + key + '\n',
})
assert found.get('leak.rs') == {'nostr-private-key-nsec'}, found
assert found.get('upper.txt') == {'nostr-private-key-nsec'}, found
assert found.get('event.json') == {'nostr-private-key-nsec'}, found
for name in ('leak.env', 'leak.sh', 'mcp-env.json', 'pretty.json', 'pod.yaml', 'legacy.env',
             'kubectl.json', 'folded.yaml', 'wrapped.py'):
    assert 'nostr-private-key-hex' in found.get(name, ()), (name, found)
assert 'hash.txt' not in found, found
print('PASS: a synthetic nsec or BUZZ_/NOSTR_PRIVATE_KEY hex key is refused; a bare hash is not')

repository = json.loads(sys.stdin.readline())
split = json.loads(sys.stdin.readline())
assert nostr(findings(split)) == {name: {'nostr-private-key-hex'} for name in split}, split.keys()
print('PASS: a selected fixture with its hex key on the line after the variable name is refused')

fixtures = sorted(set(re.findall(r'nsec1[qpzry9x8gf2tvdw0s3jn54khce6mua7l]{58}',
                                 ''.join(repository.values()))))
assert len(repository) >= 10 and fixtures, 'repository fixtures were not passed in'
assert nostr(findings(repository)) == {}, nostr(findings(repository))
# The allowlist matches whole values: one changed character is a new key.
changed = {}
for index, value in enumerate(fixtures):
    last = BECH32[(BECH32.index(value[-1]) + 1) % len(BECH32)]
    changed[f'changed-{index}.txt'] = value[:-1] + last + '\n'
changed['changed-hex.env'] = 'BUZZ_PRIVATE_KEY=' + '0'*63 + '2\n'
found = findings(changed)
assert set(found) == set(changed), found
print(f'PASS: {len(repository)} tracked fixture files pass; a fixture key with one character changed is refused')

found = findings({
    'claude.env': 'CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-' + 'SyntheticFixture'*6 + '\n',
    'anthropic.env': 'ANTHROPIC_API_KEY=sk-ant-api03-' + 'SyntheticFixture'*5 + 'abcdefghijklm' + 'AA\n',
})
assert found.get('claude.env') == {'claude-oauth-token'}, found
assert found.get('anthropic.env') == {'anthropic-api-key'}, found
print('PASS: the Claude OAuth and Anthropic API key rules still fire')
'''

def fixture_files(root):
    """Whole contents of the tracked text files that contain a Nostr rule keyword."""
    paths = subprocess.check_output(['git', '-C', str(root), 'grep', '-lzIiE', KEYWORDS],
                                    text=True).split('\0')[:-1]
    return {path: (Path(root)/path).read_text() for path in paths}

# A fixture whose key is on the line after its variable name must be selected.
with tempfile.TemporaryDirectory() as temp:
    subprocess.run(['git', 'init', '-q', temp], check=True)
    key = secrets.token_hex(32)
    Path(temp, 'split.yaml').write_text('env:\n  NOSTR_PRIVATE_KEY:\n    ' + key + '\n')
    Path(temp, 'notes.md').write_text('No key here.\n')
    subprocess.run(['git', '-C', temp, 'add', '.'], check=True)
    split = fixture_files(temp)
assert set(split) == {'split.yaml'}, set(split)

repository = fixture_files(Path(__file__).resolve().parents[3])
result = subprocess.run(['docker', 'run', '--rm', '-i', '--network', 'none',
                         '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges',
                         '--entrypoint', 'python3', sys.argv[1], '-c', SCRIPT],
                        input=json.dumps(repository) + '\n' + json.dumps(split) + '\n', text=True,
                        capture_output=True, timeout=180)
print(result.stdout, end='')
print(result.stderr, end='', file=sys.stderr)
sys.exit(result.returncode)
