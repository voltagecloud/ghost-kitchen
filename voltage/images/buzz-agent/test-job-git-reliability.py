"""Regression tests for P0 job-git reliability: read-only review mode, authoritative PR status, and structured diagnostics."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
from unittest.mock import patch

source = Path(os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git')
if not source.exists():
    source = Path(__file__).with_name('job-git.py')
lib = runpy.run_path(str(source))
Forge, Refused = lib['Forge'], lib['Refused']


def expect_refused(fn, *args, code=None, retryable=None):
    try:
        fn(*args)
    except Refused as err:
        if code is not None:
            assert err.code == code, f'expected code={code}, got code={err.code} ({err})'
        if retryable is not None:
            assert err.retryable is retryable, f'expected retryable={retryable}, got {err.retryable} ({err})'
        return err
    raise AssertionError(f'expected Refused(code={code})')


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], stderr=subprocess.DEVNULL)


class RichLocal(Forge):
    def __init__(self, root, settings, *, pr_overrides=None):
        self.pr_overrides = pr_overrides or {}
        super().__init__(root, settings)

    def git(self, *args, **kw):
        self.env.update(PATH=os.environ['PATH'], GIT_ALLOW_PROTOCOL='file')
        return super().git(*args, **kw)

    def source_url(self, repo):
        return self.remote.as_uri()

    def api(self, path, body=None):
        self.live()
        if path == 'user':
            return {'id': 23}
        if body:
            return {'number': 31}
        if path.startswith('repos/org/project/compare/'):
            spec = path.split('/compare/', 1)[1]
            left, right = spec.split('...', 1)
            left_sha = git(self.remote, 'rev-parse', left).decode().strip()
            mb = git(self.remote, 'merge-base', left_sha, right).decode().strip()
            return {'merge_base_commit': {'sha': mb}, 'base_commit': {'sha': left_sha}}
        assert path == 'repos/org/project/pulls/31'
        base_sha = git(self.remote, 'rev-parse', 'main').decode().strip()
        head_sha = git(self.remote, 'rev-parse', self.branch).decode().strip()
        pr = {
            'state': 'open',
            'draft': True,
            'merged': False,
            'number': 31,
            'base': {'ref': 'main', 'sha': base_sha, 'repo': {'full_name': 'org/project'}},
            'user': {'id': 23},
            'auto_merge': None,
            'labels': [{'name': 'preview-enabled'}, {'name': 'area:backend'}],
            'mergeable_state': 'clean',
            'head': {
                'repo': {'full_name': 'org/project'},
                'ref': self.branch,
                'sha': head_sha,
            },
        }
        pr.update(self.pr_overrides)
        return pr


def dispatch(forge, req, patch_bytes=b''):
    pack = tempfile.TemporaryFile()
    info = forge.dispatch(req, patch_bytes, pack)
    pack.seek(0)
    return info, pack


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)], check=True)
    repo = root / 'source'
    repo.mkdir()
    git(repo, 'init', '-b', 'main')
    (repo / 'app.py').write_text('print("v1")\n')
    git(repo, 'add', 'app.py')
    git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', 'init')
    base_sha = git(repo, 'rev-parse', 'HEAD').decode().strip()
    git(repo, 'checkout', '-b', 'order-up/pa-abcd-abcd')
    (repo / 'app.py').write_text('print("v2")\n')
    git(repo, 'add', 'app.py')
    git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', 'draft commit')
    pr_head = git(repo, 'rev-parse', 'HEAD').decode().strip()
    remote = root / 'origin'
    git(root, 'clone', '--bare', str(repo), str(remote))

    # 1. Read-only review sandbox: no signing key needed, cannot combine with write leases,
    #    exposes authoritative PR metadata, and strictly refuses checkout and publish.
    ro_dir = root / 'ro-private'
    ro_dir.mkdir()
    ro_settings = dict(
        expires=int(time.time()) + 3600,
        repository='org/project',
        base='main',
        branch='order-up/pa-abcd-abcd',
        token='ro-token',
        read_only=True,
    )
    expect_refused(RichLocal, ro_dir, dict(ro_settings, allow_open_revision=True), code='policy_denied')
    ro_forge = RichLocal(ro_dir, ro_settings)
    ro_forge.remote = remote
    ro_forge.url = remote.as_uri()

    ro_status, _ = dispatch(ro_forge, {'action': 'status'})
    assert ro_status['write_lease']['mode'] == 'read_only'
    assert ro_status['write_lease']['active'] is False
    assert ro_status['permitted_actions'] == ['source_pr', 'status']
    assert ro_status['denied_actions']['publish']['code'] == 'read_only_sandbox'
    assert ro_status['denied_actions']['checkout']['code'] == 'read_only_sandbox'

    ro_pr_status, _ = dispatch(ro_forge, {'action': 'status', 'pr': 31})
    assert ro_pr_status['repository'] == 'org/project'
    assert ro_pr_status['pr_number'] == 31
    assert ro_pr_status['state'] == 'open'
    assert ro_pr_status['draft'] is True
    assert ro_pr_status['merged'] is False
    assert ro_pr_status['base_branch'] == 'main'
    assert ro_pr_status['base_sha'] == base_sha
    assert ro_pr_status['observed_head'] == pr_head
    assert ro_pr_status['auto_merge'] is False
    assert ro_pr_status['labels'] == ['area:backend', 'preview-enabled']
    assert ro_pr_status['mergeable_state'] == 'clean'
    assert ro_pr_status['observation_source'] == 'github_api'
    assert re.fullmatch(r'\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z', ro_pr_status['observed_at'])
    assert 'publish' not in ro_pr_status['permitted_actions']
    assert ro_pr_status['denied_actions']['publish']['code'] == 'read_only_sandbox'

    # Read-only worker can never obtain write authority.
    expect_refused(dispatch, ro_forge, {'action': 'checkout', 'pr': 31}, code='read_only_sandbox', retryable=False)
    expect_refused(dispatch, ro_forge, {'action': 'publish', 'pr': 31}, code='read_only_sandbox', retryable=False)

    # 2. Writable revision sandbox: authoritative status + head_drift detection.
    rw_dir = root / 'rw-private'
    rw_dir.mkdir()
    pin = {'number': 31, 'branch': 'order-up/pa-abcd-abcd', 'head': pr_head}
    rw_settings = dict(
        expires=int(time.time()) + 3600,
        repository='org/project',
        base='main',
        branch='order-up/pa-9999-9999',
        token='rw-token',
        allow_open_revision=True,
        publish_policy={'base': base_sha, 'protected_paths': ['AGENTS.md']},
        revision=pin,
        identity={'name': 'Fixture', 'email': 'fixture@example.com', 'ssh_signing_key': key.read_text()},
    )
    rw_forge = RichLocal(rw_dir, rw_settings)
    rw_forge.remote = remote
    rw_forge.url = remote.as_uri()
    rw_status, _ = dispatch(rw_forge, {'action': 'status', 'pr': 31})
    assert rw_status['head_matches'] is True
    assert rw_status['expected_head'] == pr_head
    assert rw_status['observed_head'] == pr_head
    assert rw_status['revision_assignment'] == {
        'number': 31,
        'branch': 'order-up/pa-abcd-abcd',
        'expected_head': pr_head,
        'head_matches': True,
    }
    assert 'publish' in rw_status['permitted_actions']
    assert rw_status['denied_actions'] == {}

    # Unknown auto_merge key distinguishes 'unknown' from False/True.
    (root / 'rw-unk').mkdir(exist_ok=True)
    rw_forge_unknown = RichLocal(root / 'rw-unk', rw_settings)
    rw_forge_unknown.remote = remote
    rw_forge_unknown.url = remote.as_uri()
    orig_api = rw_forge_unknown.api

    def api_no_automerge(path, body=None):
        res = orig_api(path, body)
        if path.startswith('repos/'):
            res.pop('auto_merge', None)
        return res

    with patch.object(rw_forge_unknown, 'api', side_effect=api_no_automerge):
        unk_status, _ = dispatch(rw_forge_unknown, {'action': 'status', 'pr': 31})
        assert unk_status['auto_merge'] == 'unknown'

    # Head drift invalidates write authorization with structured error code.
    drifted_pr = rw_forge.api('repos/org/project/pulls/31')
    drifted_pr['head'] = dict(drifted_pr['head'], sha='f' * 40)
    with patch.object(rw_forge, 'api', side_effect=[drifted_pr, {'id': 23}]):
        err = expect_refused(dispatch, rw_forge, {'action': 'status', 'pr': 31},
                             code='head_drift', retryable=False)
        assert err.extra['expected_head'] == pr_head
        assert err.extra['observed_head'] == 'f' * 40

    # 3. Pre-socket body-file validation and missing-socket structured diagnostics (P0 #6).
    missing_file = root / 'does-not-exist.md'
    expect_refused(lib['read_body_file'], missing_file, code='missing_body_file', retryable=False)
    expect_refused(lib['read_body_file'], root, code='invalid_body_file', retryable=False)
    oversized = root / 'huge.md'
    oversized.write_text('x' * (lib['MAX_BODY'] + 1))
    expect_refused(lib['read_body_file'], oversized, code='invalid_body_file', retryable=False)
    good_body = root / 'body.md'
    good_body.write_text('## Summary\n\nRich PR description.\n')
    assert lib['read_body_file'](good_body) == '## Summary\n\nRich PR description.\n'

    # Missing socket produces missing_socket instead of opaque error.
    with patch.dict(lib, {'CLIENT': str(root / 'no-such.sock')}), \
            patch.object(sys, 'argv', ['buzz-job-git', 'status']):
        expect_refused(lib['client'], code='missing_socket', retryable=False)

    # Protected path and signing_unavailable error codes.
    work = root / 'work'
    info, pack = dispatch(rw_forge, {'action': 'checkout', 'pr': 31})
    lib['install'](work, info, pack)
    (work / 'AGENTS.md').write_text('blocked\n')
    git(work, 'add', 'AGENTS.md')
    bad_req = dict(
        action='publish',
        pr=31,
        parent=pr_head,
        tree=git(work, 'write-tree').decode().strip(),
        message='docs: forbidden',
        body='body',
    )
    expect_refused(dispatch, rw_forge, bad_req, git(work, 'diff', '--cached', '--binary', 'HEAD'),
                   code='protected_path', retryable=False)
    git(work, 'reset', '--hard', 'HEAD')

    (work / 'app.py').write_text('print("v3")\n')
    git(work, 'add', 'app.py')
    good_patch = git(work, 'diff', '--cached', '--binary', 'HEAD')
    good_tree = git(work, 'write-tree').decode().strip()
    good_req = dict(
        action='publish',
        pr=31,
        parent=pr_head,
        tree=good_tree,
        message='fix: update app',
        body='inline body',
    )
    orig_git = rw_forge.git

    def fail_sign(*args, **kwargs):
        if args and args[0] == 'commit-tree':
            raise Refused('Git operation failed', code='git_failed', retryable=True)
        return orig_git(*args, **kwargs)

    with patch.object(rw_forge, 'git', side_effect=fail_sign):
        expect_refused(dispatch, rw_forge, good_req, good_patch,
                       code='signing_unavailable', retryable=True)

    # 4. Ambiguous push recovery: if push times out AFTER landing on remote, do not re-push
    #    and finish cleanly via confirm_push.
    push_calls = [0]

    def timeout_after_land(*args, **kwargs):
        if args and args[0] == 'push':
            push_calls[0] += 1
            orig_git(*args, **kwargs)
            raise Refused('Git operation timed out', code='timeout', retryable=True)
        return orig_git(*args, **kwargs)

    with patch.object(rw_forge, 'git', side_effect=timeout_after_land):
        published, _ = dispatch(rw_forge, good_req, good_patch)
        assert published['status'] == 'done'
        assert push_calls[0] == 1

    # 5. HTTP error classification in api() (403 -> github_denied, 404 -> repository_inaccessible,
    #    503 -> github_unavailable retryable).
    def fake_opener(status):
        class _Opener:
            def open(self, req, timeout=30):
                raise urllib.error.HTTPError(req.full_url, status, 'err', {}, io.BytesIO(b''))
        return _Opener()

    for status, expected_code, expected_retry in [
        (403, 'github_denied', False),
        (404, 'repository_inaccessible', False),
        (503, 'github_unavailable', True),
        (429, 'github_unavailable', True),
    ]:
        with patch.object(urllib.request, 'build_opener', return_value=fake_opener(status)):
            expect_refused(Forge.api, rw_forge, 'repos/org/project/pulls/31',
                           code=expected_code, retryable=expected_retry)

    # 6. Socket handle() returns structured error_code, retryable, and correlation_id.
    sock_path = root / 'diag.sock'
    server = socket.socket(socket.AF_UNIX)
    server.bind(str(sock_path))
    server.listen(1)

    def serve_one():
        conn, _ = server.accept()
        with conn:
            with patch.dict(lib['handle'].__globals__, {'peer': lambda c, u: None}):
                lib['handle'](conn, ro_forge)

    t = threading.Thread(target=serve_one)
    t.start()
    with socket.socket(socket.AF_UNIX) as cli:
        cli.connect(str(sock_path))
        with cli.makefile('rwb') as stream:
            lib['send'](stream, {'action': 'publish', 'pr': 31})
            resp = lib['receive'](stream)
    t.join(timeout=5)
    server.close()
    assert resp['error_code'] == 'read_only_sandbox'
    assert resp['retryable'] is False
    assert re.fullmatch(r'[0-9a-f]{12}', resp['correlation_id'])

    # 7. CLI error formatter includes code, retryable, cid, and optional push_confirmed.
    formatted = lib['_format_cli_error'](
        Refused('body missing', code='missing_body_file', retryable=False,
                extra={'correlation_id': 'abcdef012345', 'push_confirmed': False})
    )
    assert formatted == 'body missing [code=missing_body_file retryable=false cid=abcdef012345 push_confirmed=false]'

    # 8. Pinned read-only review_pr: enforces PR number + expected SHA, rejects wrong PR / stale SHA / writes,
    #    and delivers an expected-SHA source-pr checkout over a real UNIX socket.
    current_head = git(remote, 'rev-parse', ro_settings['branch']).decode().strip()
    expect_refused(RichLocal, ro_dir, dict(ro_settings, read_only=False,
                                           identity=dict(name='Fixture', email='fixture@example.com',
                                                         ssh_signing_key=key.read_text()),
                                           review_pr={'number': 31, 'expected_sha': current_head}),
                   code='policy_denied')
    pinned_dir = root / 'ro-pinned'
    pinned_dir.mkdir()
    pinned_forge = RichLocal(pinned_dir, dict(ro_settings, review_pr={'number': 31, 'expected_sha': current_head}))
    pinned_forge.remote = remote
    pinned_forge.url = remote.as_uri()

    # Seed refs/pull/31/head in the bare fixture origin so source_pr can fetch it.
    git(remote, 'update-ref', 'refs/pull/31/head', current_head)

    p_status, _ = dispatch(pinned_forge, {'action': 'status'})
    assert p_status['write_lease']['mode'] == 'read_only'
    assert p_status['write_lease']['active'] is False
    assert p_status['write_lease']['assigned_pr'] == 31
    assert p_status['write_lease']['expected_head'] == current_head
    assert p_status['review_assignment'] == {'number': 31, 'expected_head': current_head, 'head_matches': None}

    p_pr_status, _ = dispatch(pinned_forge, {'action': 'status', 'pr': 31})
    assert p_pr_status['head_matches'] is True
    expect_refused(dispatch, pinned_forge, {'action': 'status', 'pr': 32}, code='policy_denied')
    expect_refused(dispatch, pinned_forge, {'action': 'source_pr', 'number': 32, 'expected_sha': current_head},
                   code='policy_denied')
    expect_refused(dispatch, pinned_forge, {'action': 'source_pr', 'number': 31, 'expected_sha': '0' * 40},
                   code='head_drift')
    expect_refused(dispatch, pinned_forge, {'action': 'checkout'}, code='read_only_sandbox')
    expect_refused(dispatch, pinned_forge, {'action': 'publish', 'pr': 31}, code='read_only_sandbox')

    # Full UNIX socket round-trip for status + source-pr import with expected-sha.
    ro_sock = root / 'ro-review.sock'
    ro_server = socket.socket(socket.AF_UNIX)
    ro_server.bind(str(ro_sock))
    ro_server.listen(4)

    def serve_n(count):
        for _ in range(count):
            conn, _ = ro_server.accept()
            with conn:
                with patch.dict(lib['handle'].__globals__, {'peer': lambda c, u: None}):
                    lib['handle'](conn, pinned_forge)

    srv_thread = threading.Thread(target=serve_n, args=(2,))
    srv_thread.start()
    review_dest = root / 'review-checkout'
    with patch.dict(lib['client'].__globals__, {'CLIENT': str(ro_sock), 'peer': lambda c, u: None}):
        out_status = io.StringIO()
        with patch.object(sys, 'argv', ['buzz-job-git', 'status']), contextlib.redirect_stdout(out_status):
            lib['client']()
        status_json = json.loads(out_status.getvalue())
        assert status_json['write_lease']['mode'] == 'read_only'
        assert status_json['review_assignment']['number'] == 31

        out_src = io.StringIO()
        with patch.object(sys, 'argv', ['buzz-job-git', 'source-pr', '31', str(review_dest),
                                        '--expected-sha', current_head]), contextlib.redirect_stdout(out_src):
            lib['client']()
        src_json = json.loads(out_src.getvalue())
        assert src_json['head'] == current_head
    srv_thread.join(timeout=10)
    ro_server.close()
    assert git(review_dest, 'rev-parse', 'HEAD').decode().strip() == current_head
    assert git(review_dest, 'rev-parse', 'refs/source/head').decode().strip() == current_head

    # Drifted live PR head is rejected even when caller omits --expected-sha.
    drifted_dir = root / 'ro-drifted'
    drifted_dir.mkdir()
    drifted_forge = RichLocal(drifted_dir, dict(ro_settings, review_pr={'number': 31, 'expected_sha': 'f' * 40}))
    drifted_forge.remote = remote
    drifted_forge.url = remote.as_uri()
    expect_refused(dispatch, drifted_forge, {'action': 'source_pr', 'number': 31}, code='head_drift')

print('PASS: read-only review mode, authoritative PR status, head drift, body validation, ambiguous push recovery, and structured diagnostics')
