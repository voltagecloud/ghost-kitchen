#!/usr/bin/env python3
"""Exercise intermediate checkpointing, unchanged/unsafe workspaces, failed saves,
and fresh-session recovery directly against checkpoint.py and gitleaks."""
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile


SCRIPT_FILE = globals().get('__file__')
SCRIPT_DIR = Path(SCRIPT_FILE).resolve().parent if SCRIPT_FILE and SCRIPT_FILE != '<stdin>' else None


def resolve_checkpoint_path():
    configured = os.environ.get('BUZZ_CHECKPOINT_BIN')
    if configured:
        return Path(configured)
    if SCRIPT_DIR is not None:
        local = SCRIPT_DIR / 'checkpoint.py'
        if local.is_file():
            return local
    return Path('/usr/local/bin/buzz-agent-checkpoint')


def resolve_gitleaks_config():
    configured = os.environ.get('BUZZ_CHECKPOINT_GITLEAKS_CONFIG')
    if configured:
        return Path(configured)
    packaged = Path('/opt/agent-tools/checkpoint-gitleaks.toml')
    if packaged.is_file():
        return packaged
    if SCRIPT_DIR is not None:
        return SCRIPT_DIR / 'checkpoint-gitleaks.toml'
    return packaged


CHECKPOINT_PATH = resolve_checkpoint_path()
GITLEAKS_CONFIG = resolve_gitleaks_config()


def load_checkpoint():
    loader = importlib.machinery.SourceFileLoader('checkpoint', str(CHECKPOINT_PATH))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def git(repo, *args):
    return subprocess.check_output(
        ['git', '-c', 'commit.gpgsign=false', '-C', str(repo), *args],
        stderr=subprocess.DEVNULL,
    ).decode().strip()


FAKE_AWS = r'''#!/usr/bin/env python3
import base64, hashlib, json, os, shutil, sys
from pathlib import Path

store = Path(os.environ['FAKE_S3_DIR'])
fail_mode = os.environ.get('FAKE_S3_FAIL', '')
args = sys.argv[1:]
if args[:2] != ['s3api', 'put-object'] and args[:2] != ['s3api', 'head-object'] and args[:2] != ['s3api', 'get-object']:
    sys.exit(2)
op = args[1]
if fail_mode == op or fail_mode == 'all':
    sys.exit(1)

def arg(flag):
    idx = args.index(flag)
    return args[idx + 1]

bucket = arg('--bucket')
key = arg('--key')
target = store / bucket / key
meta = store / bucket / (key + '.meta.json')

if op == 'put-object':
    body = Path(arg('--body'))
    checksum = arg('--checksum-sha256')
    if target.exists():
        sys.exit(1)
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(body, target)
    actual = base64.b64encode(hashlib.sha256(target.read_bytes()).digest()).decode()
    if actual != checksum:
        sys.exit(1)
    meta.write_text(json.dumps({'ChecksumSHA256': actual, 'ContentLength': target.stat().st_size}))
    print(json.dumps({'ETag': '"fake"'}))
elif op == 'head-object':
    if not meta.exists():
        sys.exit(1)
    print(meta.read_text())
elif op == 'get-object':
    dest = Path(args[-1])
    if not target.exists():
        sys.exit(1)
    shutil.copyfile(target, dest)
    print(meta.read_text())
'''


def init_repo(repo, origin='ssh://git@ssh.github.com:443/example/order-up-fixture.git'):
    repo.mkdir(parents=True, exist_ok=True)
    git(repo, 'init', '-b', 'main')
    git(repo, 'config', 'user.name', 'Checkpoint Fixture')
    git(repo, 'config', 'user.email', 'fixture@example.invalid')
    git(repo, 'remote', 'add', 'origin', origin)
    (repo / 'tracked.rs').write_text('pub fn answer() -> u32 { 1 }\n')
    (repo / '.gitignore').write_text('target/\n')
    git(repo, 'add', '.')
    git(repo, 'commit', '-m', 'feat: initial fixture')
    head = git(repo, 'rev-parse', 'HEAD')
    # Simulate a fetched remote-tracking ref matching HEAD (as buzz-job-git checkout produces).
    git(repo, 'update-ref', 'refs/remotes/origin/main', head)
    return head


def run_cli(env, *args):
    command = [str(CHECKPOINT_PATH), *args] if os.access(CHECKPOINT_PATH, os.X_OK) else [sys.executable, str(CHECKPOINT_PATH), *args]
    return subprocess.run(
        command,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )


def main():
    assert CHECKPOINT_PATH.is_file(), f'missing {CHECKPOINT_PATH}'
    assert GITLEAKS_CONFIG.is_file(), f'missing {GITLEAKS_CONFIG}'
    assert shutil.which('gitleaks'), 'missing gitleaks binary'
    checkpoint = load_checkpoint()
    with tempfile.TemporaryDirectory(prefix='test-intermediate-') as temp:
        root = Path(temp)
        bin_dir = root / 'bin'
        bin_dir.mkdir()
        fake_aws = bin_dir / 'aws'
        fake_aws.write_text(FAKE_AWS)
        fake_aws.chmod(0o755)
        s3_dir = root / 's3'
        s3_dir.mkdir()

        env = dict(os.environ)
        env['PATH'] = f"{bin_dir}:{env.get('PATH', '')}"
        env['FAKE_S3_DIR'] = str(s3_dir)
        env['BUZZ_CHECKPOINT_BUCKET'] = 'agent-checkpoints-test'
        env['BUZZ_CHECKPOINT_PREFIX'] = 'dev01/'
        env['BUZZ_MANAGED_AGENT_START_NONCE'] = 'a' * 32

        workspace = root / 'workspace'
        workspace.mkdir()

        # 1. Empty workspace (before checkout) skips cleanly with zero uploads.
        res = run_cli(env, 'save', '--intermediate', '--workspace', str(workspace))
        assert res.returncode == 0, res.stderr
        body = json.loads(res.stdout)
        assert body['skipped'] is True and body['reason'] == 'unchanged', body
        assert not list(s3_dir.rglob('*.tar.gz'))

        # 2. Clean checkout (HEAD == origin/main, no edits) skips cleanly with zero uploads.
        repo = workspace / 'ghost-kitchen'
        init_repo(repo)
        res = run_cli(env, 'save', '--intermediate', '--workspace', str(workspace))
        assert res.returncode == 0, res.stderr
        body = json.loads(res.stdout)
        assert body['skipped'] is True and body['reason'] == 'unchanged', body
        assert not list(s3_dir.rglob('*.tar.gz'))

        # 3. Synthetic tracked edit + new untracked file + build artifact + excluded credential files:
        #    saves verified archive, excludes target/, .env, and .config/, and does NOT write
        #    .config/buzz-agent/checkpoint.json.
        (repo / 'tracked.rs').write_text('pub fn answer() -> u32 { 42 }\n')
        (repo / 'new_file.rs').write_text('pub const RECOVERED: &str = "in-flight";\n')
        (repo / '.env').write_text('DO-NOT-CHECKPOINT-ACCOUNT-CREDENTIAL\n')
        (workspace / '.config/buzz-agent').mkdir(parents=True, exist_ok=True)
        (workspace / '.config/buzz-agent/github-token').write_text('DO-NOT-CHECKPOINT-ACCOUNT-CREDENTIAL\n')
        (repo / 'target' / 'debug').mkdir(parents=True)
        (repo / 'target' / 'debug' / 'build.o').write_bytes(b'\x00' * 4096)

        res = run_cli(env, 'save', '--intermediate', '--workspace', str(workspace))
        assert res.returncode == 0, res.stderr
        receipt = json.loads(res.stdout)
        assert not receipt.get('skipped'), receipt
        assert receipt['key'].startswith('dev01/' + 'a' * 32 + '/'), receipt
        assert 'quarantine/' not in receipt['key'], receipt
        assert len(receipt['fingerprint']) == 64, receipt
        assert not (workspace / '.config/buzz-agent/checkpoint.json').exists()
        uploaded = list(s3_dir.rglob('*.tar.gz'))
        assert len(uploaded) == 1
        with tarfile.open(uploaded[0]) as archive:
            names = archive.getnames()
            assert not any('/target/' in n or n.endswith('/.env') or '/.config/' in n for n in names)

        # 4. Unchanged workspace (even while compilation churns target/) skips with zero extra uploads.
        (repo / 'target' / 'debug' / 'more.o').write_bytes(b'\x01' * 8192)
        res = run_cli(
            env, 'save', '--intermediate', '--workspace', str(workspace),
            '--if-changed-from', receipt['fingerprint'],
        )
        assert res.returncode == 0, res.stderr
        body = json.loads(res.stdout)
        assert body['skipped'] is True and body['reason'] == 'unchanged', body
        assert len(list(s3_dir.rglob('*.tar.gz'))) == 1

        # 5. Fresh session restores the intermediate checkpoint with tracked + new files intact.
        fresh_ws = root / 'fresh-session'
        fresh_ws.mkdir()
        fresh_env = dict(env, BUZZ_MANAGED_AGENT_START_NONCE='b' * 32)
        res = run_cli(
            fresh_env, 'restore-once', '--key', receipt['key'], '--workspace', str(fresh_ws),
        )
        assert res.returncode == 0, res.stderr
        assert (fresh_ws / 'ghost-kitchen/tracked.rs').read_text() == 'pub fn answer() -> u32 { 42 }\n'
        assert (fresh_ws / 'ghost-kitchen/new_file.rs').read_text() == 'pub const RECOVERED: &str = "in-flight";\n'
        assert not (fresh_ws / 'ghost-kitchen/target').exists()
        assert not (fresh_ws / 'ghost-kitchen/.env').exists()
        assert not (fresh_ws / '.config/buzz-agent/github-token').exists()
        res = run_cli(
            fresh_env, 'restore-once', '--key', receipt['key'], '--workspace', str(fresh_ws),
        )
        assert res.returncode == 0, res.stderr
        assert json.loads(res.stdout).get('skipped') is True

        # 6. Foreign developer prefix is refused on restore.
        foreign_ws = root / 'foreign-session'
        foreign_ws.mkdir()
        foreign_env = dict(fresh_env, BUZZ_CHECKPOINT_PREFIX='other-dev/')
        res = run_cli(
            foreign_env, 'restore-once', '--key', receipt['key'], '--workspace', str(foreign_ws),
        )
        assert res.returncode == 14, res.returncode
        assert not (foreign_ws / 'ghost-kitchen').exists()

        # 7. Failed save: secrets (default gitleaks rule + packaged custom rule) are refused (exit 11),
        #    with no upload and no quarantine.
        for synthetic_secret in (
            'github_token = "ghp_' + 'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6' + '"\n',
            'CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-' + 'SyntheticFixture' * 6 + '\n',
        ):
            (repo / 'leak.txt').write_text(synthetic_secret)
            res = run_cli(
                env, 'save', '--intermediate', '--workspace', str(workspace),
                '--if-changed-from', receipt['fingerprint'],
            )
            assert res.returncode == 11, res.returncode
            assert len(list(s3_dir.rglob('*.tar.gz'))) == 1
            assert not list(s3_dir.rglob('*quarantine*'))
        (repo / 'leak.txt').unlink()

        # 8. Failed save: S3 upload outage fails (exit 13) without quarantining.
        (repo / 'new_file.rs').write_text('pub const RECOVERED: &str = "v2";\n')
        fail_env = dict(env, FAKE_S3_FAIL='put-object')
        res = run_cli(
            fail_env, 'save', '--intermediate', '--workspace', str(workspace),
            '--if-changed-from', receipt['fingerprint'],
        )
        assert res.returncode == 13, res.returncode
        assert len(list(s3_dir.rglob('*.tar.gz'))) == 1
        assert not list(s3_dir.rglob('*quarantine*'))

        # 9. Unsafe workspaces fail closed (exit 12) with zero uploads.
        # 9a. External symlink inside repository.
        outside = root / 'outside-secret.txt'
        outside.write_text('outside\n')
        (repo / 'escape-link').symlink_to(outside)
        res = run_cli(env, 'save', '--intermediate', '--workspace', str(workspace))
        assert res.returncode == 12, res.returncode
        (repo / 'escape-link').unlink()

        # 9b. Symlinked .git entry.
        unsafe_ws = root / 'unsafe-ws'
        unsafe_repo = unsafe_ws / 'bad'
        unsafe_repo.mkdir(parents=True)
        (unsafe_repo / '.git').symlink_to(repo / '.git')
        res = run_cli(env, 'save', '--intermediate', '--workspace', str(unsafe_ws))
        assert res.returncode == 12, res.returncode

        # 9c. Missing origin.
        no_origin_ws = root / 'no-origin-ws'
        no_origin_repo = no_origin_ws / 'local'
        init_repo(no_origin_repo)
        git(no_origin_repo, 'remote', 'remove', 'origin')
        res = run_cli(env, 'save', '--intermediate', '--workspace', str(no_origin_ws))
        assert res.returncode == 12, res.returncode

        # 10. Mid-pack workspace mutation skips cleanly without uploading partial state.
        # Monkeypatch checkpoint.pack to mutate the workspace before returning.
        orig_pack = checkpoint.pack
        def mutating_pack(ws, out, *, scanned=True):
            manifest = orig_pack(ws, out, scanned=scanned)
            (ws / 'ghost-kitchen' / 'new_file.rs').write_text('pub const RECOVERED: &str = "mutated-mid-pack";\n')
            return manifest
        checkpoint.pack = mutating_pack
        old_env = dict(os.environ)
        try:
            os.environ.update(env)
            mutated = checkpoint.save_intermediate(workspace, if_changed_from=receipt['fingerprint'])
            assert mutated == {'version': 1, 'skipped': True, 'reason': 'mutated'}, mutated
            assert len(list(s3_dir.rglob('*.tar.gz'))) == 1
        finally:
            checkpoint.pack = orig_pack
            os.environ.clear()
            os.environ.update(old_env)

    print('PASS: intermediate checkpointing verified (empty, clean, dirty, unchanged, mutated, secret scan, upload failure, unsafe workspaces, fresh-session restore)')


if __name__ == '__main__':
    main()
