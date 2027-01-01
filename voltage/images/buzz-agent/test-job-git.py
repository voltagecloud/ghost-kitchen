"""Offline integration test with a disposable signing key, private bare origin and isolated checkout."""
import contextlib
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch

source = Path(os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git')
if not source.exists():
    source = Path(__file__).with_name('job-git.py')
lib = runpy.run_path(str(source))
Forge, Refused = lib['Forge'], lib['Refused']


def refused(fn, *args):
    try:
        fn(*args)
    except Refused:
        return
    raise AssertionError('unsafe job accepted')


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], stderr=subprocess.DEVNULL)


@contextlib.contextmanager
def capture_job_git_sleeps():
    sleeps = []

    class TimeProxy:
        def sleep(self, seconds):
            sleeps.append(seconds)

        def __getattr__(self, name):
            return getattr(time, name)

    with patch.dict(Forge.confirm_push.__globals__, {'time': TimeProxy()}):
        yield sleeps


class Local(Forge):
    def git(self, *args, **kw):
        self.env.update(PATH=os.environ['PATH'], GIT_ALLOW_PROTOCOL='file')
        return super().git(*args, **kw)

    def api(self, path, body=None):
        self.live()
        if path == 'user':
            return {'id': 23}
        if body:
            assert path == 'repos/org/project/pulls' and body['draft'] and body['base'] == 'main'
            return {'number': 31}
        assert path == 'repos/org/project/pulls/31'
        return {'state': 'open', 'draft': True, 'number': 31, 'base': {'ref': 'main'},
                'user': {'id': 23}, 'head': {'repo': {'full_name': 'org/project'}, 'ref': self.branch,
                'sha': git(self.remote, 'rev-parse', self.branch).decode().strip()}}


def dispatch(forge, req, patch_bytes=b''):
    pack = tempfile.TemporaryFile()
    info = forge.dispatch(req, patch_bytes, pack)
    pack.seek(0)
    return info, pack


def checkout(forge, path, number=None):
    info, pack = dispatch(forge, {'action': 'checkout', 'pr': number})
    lib['install'](path, info, pack)
    assert git(path, 'rev-parse', 'HEAD').decode().strip() == info['head']
    assert not (path / 'key').exists()
    return info['head']


def publish(forge, path, parent, number=None):
    (path / 'sample').write_bytes(b'modified\0file' + parent.encode())
    git(path, 'add', 'sample')
    data = git(path, 'diff', '--cached', '--binary', 'HEAD')
    tree = git(path, 'write-tree').decode().strip()
    req = dict(action='publish', pr=number, parent=parent, message='test: verify changes', tree=tree, body='tests')
    refused(dispatch, forge, dict(req, tree='0' * 40), data)
    refused(dispatch, forge, dict(req, parent='0' * 40), data)
    info, _ = dispatch(forge, req, data)
    assert info['head'] == git(forge.remote, 'rev-parse', forge.branch).decode().strip()
    assert git(forge.remote, 'rev-parse', forge.branch + '^{tree}').decode().strip() == tree
    assert info['pr_url'] == 'https://github.com/org/project/pull/31'
    git(forge.remote, '-c', 'gpg.ssh.allowedSignersFile=' + str(signers), 'verify-commit', info['head'])
    assert b'Signed-off-by: Fixture <fixture@example.com>' in git(forge.remote, 'log', '-1', '--format=%B', info['head'])
    refused(dispatch, forge, req, data)
    return info


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)], check=True)
    signers = root / 'signers'
    signers.write_text('fixture@example.com ' + key.with_suffix('.pub').read_text())
    repo = root / 'source'
    repo.mkdir()
    git(repo, 'init', '-b', 'main')
    for i in range(2):
        (repo / 'sample').write_text(str(i))
        git(repo, 'add', 'sample')
        git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
            '-c', 'commit.gpgsign=false', 'commit', '-m', 'fixture')
    remote = root / 'origin'
    git(root, 'clone', '--bare', str(repo), str(remote))
    private = root / 'private'
    private.mkdir()
    forge = Local(private, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                 publish_policy=dict(base=git(remote, 'rev-parse', 'main').decode().strip(),
                                     protected_paths=['AGENTS.md', 'scripts/', 'Makefile']),
                 branch='order-up/pa-abcd-abcd', token='disposable-fixture', identity=dict(
                 name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    forge.remote = remote
    forge.url = remote.as_uri()
    original = checkout(forge, root / 'first')
    # Tools cannot opt out by passing a different policy in the publish request.
    work = root / 'first'
    for name in ('AGENTS.md', 'nested/AGENTS.md', 'scripts/check', 'scripts', 'Makefile/child'):
        path = work / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('incorrect change')
        git(work, 'add', name)
        req = dict(action='publish', parent=original, message='docs: update',
                   tree=git(work, 'write-tree').decode().strip(), body='', publish_policy={})
        with patch.object(forge, 'git', wraps=forge.git) as calls:
            refused(dispatch, forge, req, git(work, 'diff', '--cached', '--binary', 'HEAD'))
            assert not any(c.args[0] in ('commit-tree', 'push') for c in calls.call_args_list)
        git(work, 'reset', '--hard', 'HEAD')
    assert not git(remote, 'branch', '--list', forge.branch)
    (work / 'scripts-extra').write_text('allowed')
    git(work, 'add', 'scripts-extra')
    first = publish(forge, work, original)
    second = checkout(forge, root / 'second', 31)
    assert first['head'] == second
    # The draft endpoint can still show the old head after Git accepted the push.
    pull = forge.pull
    after_push = []

    def delayed_pull(number):
        branch, head = pull(number)
        if head != second:
            after_push.append(head)
            if len(after_push) == 1:
                return branch, second
        return branch, head

    with patch.object(forge, 'pull', delayed_pull):
        update = publish(forge, root / 'second', second, 31)
    assert after_push[:2] == [update['head'], update['head']]

    expected = (31, forge.branch, second, update['head'])
    with capture_job_git_sleeps() as sleeps, patch.object(forge, 'pull', return_value=(forge.branch, second)):
        refused(forge.confirm_push, *expected)
        assert sleeps == [0.5, 1, 2]
    for changed in [(forge.branch, original), ('order-up/other', second)]:
        with capture_job_git_sleeps() as sleeps, patch.object(forge, 'pull', return_value=changed):
            refused(forge.confirm_push, *expected)
            assert sleeps == []

    assert git(remote, 'rev-parse', 'main').decode().strip() == original
    pr = forge.api('repos/org/project/pulls/31')
    for bad in [dict(pr, draft=False), dict(pr, user={'id': 5}), dict(pr, state='closed'),
                dict(pr, head=dict(pr['head'], repo={'full_name': 'stranger/else'})),
                dict(pr, head=dict(pr['head'], ref='main'))]:
        with patch.object(forge, 'api', side_effect=[bad, {'id': 23}]):
            refused(forge.pull, 31)
    refused(forge.pull, '../other')

    # Controller-authorized open-PR revision: allows pushing to own open non-draft
    # PR on self.branch, still hardcodes draft=True for new PRs, and still refuses
    # foreign repo, different branch (even order-up/*), wrong base, foreign author,
    # or closed PR.
    bad_dir = root / 'bad-setting'
    bad_dir.mkdir()
    refused(Local, bad_dir, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
            branch='order-up/pa-abcd-abcd', token='disposable-fixture', allow_open_revision='yes',
            identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))

    rev_dir = root / 'private-open-rev'
    rev_dir.mkdir()

    class OpenPrLocal(Local):
        def api(self, path, body=None):
            res = super().api(path, body)
            if path == 'repos/org/project/pulls/31' and body is None:
                res['draft'] = False
            return res

    open_forge = OpenPrLocal(rev_dir, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                             branch='order-up/pa-abcd-abcd', token='disposable-fixture', allow_open_revision=True,
                             identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    open_forge.remote = remote
    open_forge.url = remote.as_uri()
    open_head = checkout(open_forge, root / 'third', 31)
    assert open_head == update['head']
    open_update = publish(open_forge, root / 'third', open_head, 31)
    assert open_update['head'] != open_head

    # Even with allow_open_revision=True, creating a new PR still passes draft=True
    # (asserted in Local.api when body is passed).
    new_branch_dir = root / 'private-new-draft'
    new_branch_dir.mkdir()
    new_draft_forge = Local(new_branch_dir, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                            branch='order-up/pa-ef01-ef01', token='disposable-fixture', allow_open_revision=True,
                            identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    new_draft_forge.remote = remote
    new_draft_forge.url = remote.as_uri()
    new_orig = checkout(new_draft_forge, root / 'fourth')
    publish(new_draft_forge, root / 'fourth', new_orig)

    open_pr = open_forge.api('repos/org/project/pulls/31')
    assert open_pr['draft'] is False
    for bad in [dict(open_pr, user={'id': 5}),
                dict(open_pr, state='closed'),
                dict(open_pr, base={'ref': 'other'}),
                dict(open_pr, head=dict(open_pr['head'], repo={'full_name': 'stranger/else'})),
                dict(open_pr, head=dict(open_pr['head'], ref='order-up/pa-9999-9999')),
                dict(open_pr, head=dict(open_pr['head'], ref='main'))]:
        with patch.object(open_forge, 'api', side_effect=[bad, {'id': 23}]):
            refused(open_forge.pull, 31)

    # A new revision run must use the exact previous PR selected by the manager.
    pin = dict(number=31, branch=open_forge.branch, head=open_update['head'])
    revision = dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                    branch='order-up/pa-9999-9999', token='disposable-fixture', allow_open_revision=True,
                    publish_policy=dict(base=original, protected_paths=['AGENTS.md']), revision=pin,
                    identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text()))
    pinned_dir = root / 'pinned'
    pinned_dir.mkdir()
    for invalid in (None, {}, dict(pin, number=True), dict(pin, branch='main'), dict(pin, head='bad')):
        refused(OpenPrLocal, pinned_dir, dict(revision, revision=invalid))
    refused(OpenPrLocal, pinned_dir, dict(revision, allow_open_revision=False))
    refused(OpenPrLocal, pinned_dir, dict(revision, publish_policy=dict(revision['publish_policy'], repair=pin)))
    pinned = OpenPrLocal(pinned_dir, revision)
    pinned.remote, pinned.url = remote, remote.as_uri()
    assert pinned.branch == open_forge.branch != revision['branch']
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, pinned, dict(action=action, pr=32, revision=dict(pin, number=32)))
        if action != 'status':
            refused(dispatch, pinned, dict(action=action))
        for bad in (dict(open_pr, head=dict(open_pr['head'], sha='f' * 40)),
                    dict(open_pr, draft=True, head=dict(open_pr['head'], ref=revision['branch']))):
            with patch.object(pinned, 'api', side_effect=[bad, {'id': 23}]):
                refused(dispatch, pinned, dict(action=action, pr=31))
    verified, _ = dispatch(pinned, dict(action='status', pr=31))
    assert verified['head'] == pin['head']
    start = checkout(pinned, root / 'continued', 31)
    # Simulate auto-deletion or a ref rewind between the last PR read and push.
    push_ref = 'refs/heads/' + pin['branch']
    # Keep the prior head reachable, as it would be after merging the PR.
    git(remote, 'update-ref', 'refs/heads/main', start, original)
    original_git = pinned.git
    for replacement in (None, original):
        def race(*args, **kwargs):
            if args[0] == 'push':
                if replacement is None:
                    git(remote, 'update-ref', '-d', push_ref, start)
                else:
                    git(remote, 'update-ref', push_ref, replacement, start)
            return original_git(*args, **kwargs)

        with patch.object(pinned, 'git', side_effect=race):
            refused(publish, pinned, root / 'continued', start, 31)
        assert git(remote, 'for-each-ref', '--format=%(objectname)', push_ref).decode().strip() == (replacement or '')
        git(remote, 'update-ref', push_ref, start)
    git(remote, 'update-ref', 'refs/heads/main', original, start)
    published = publish(pinned, root / 'continued', start, 31)
    assert published['branch'] == pin['branch'] and published['head'] != start
    # Original launch pin and policy base remain immutable; only the trusted
    # live expected tip advances after confirmation.
    assert dict(pinned.revision) == pin and pinned.revision['head'] == start
    assert pinned.policy_base == original and pinned.revision_head == published['head']
    try:
        pinned.revision['head'] = published['head']
    except TypeError:
        pass
    else:
        raise AssertionError('revision pin was mutable')

    # Independent fresh helper (daemon restart) with the original stale grant
    # still refuses every action once the remote head has moved.
    restarted_dir = root / 'pinned-restarted'
    restarted_dir.mkdir()
    restarted = OpenPrLocal(restarted_dir, revision)
    restarted.remote, restarted.url = remote, remote.as_uri()
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, restarted, dict(action=action, pr=31))

    # Stale local checkout (still at start) is refused on follow-up publish.
    (root / 'continued' / 'stale.txt').write_text('stale')
    git(root / 'continued', 'add', 'stale.txt')
    refused(dispatch, pinned, dict(action='publish', pr=31, parent=start,
            tree=git(root / 'continued', 'write-tree').decode().strip(),
            message='test: stale parent', body=''),
            git(root / 'continued', 'diff', '--cached', '--binary', 'HEAD'))
    assert git(remote, 'rev-parse', pin['branch']).decode().strip() == published['head']
    assert pinned.revision_head == published['head']

    # Wrong PR / missing PR / wrong branch remain refused after push 1 confirmed.
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, pinned, dict(action=action, pr=32))
        if action != 'status':
            refused(dispatch, pinned, dict(action=action))
        wrong_branch = dict(open_pr, head=dict(open_pr['head'], ref=revision['branch'], sha=published['head']))
        with patch.object(pinned, 'api', side_effect=[wrong_branch, {'id': 23}]):
            refused(dispatch, pinned, dict(action=action, pr=31))

    # Follow-up status and fresh-directory checkout see the first confirmed head.
    status_after_1, _ = dispatch(pinned, dict(action='status', pr=31))
    assert status_after_1['head'] == published['head']
    assert status_after_1['expected_head'] == published['head']
    assert status_after_1['head_matches'] is True
    assert status_after_1['write_lease']['expected_head'] == published['head']
    assert status_after_1['revision_assignment']['expected_head'] == published['head']
    second_start = checkout(pinned, root / 'continued-2', 31)
    assert second_start == published['head']

    # Protected path on a later push is still blocked against original policy_base.
    (root / 'continued-2' / 'AGENTS.md').write_text('forbidden later edit')
    git(root / 'continued-2', 'add', 'AGENTS.md')
    with patch.object(pinned, 'git', wraps=pinned.git) as calls:
        refused(dispatch, pinned, dict(action='publish', pr=31, parent=second_start,
                tree=git(root / 'continued-2', 'write-tree').decode().strip(),
                message='docs: forbidden', body=''),
                git(root / 'continued-2', 'diff', '--cached', '--binary', 'HEAD'))
        assert not any(c.args[0] in ('commit-tree', 'push') for c in calls.call_args_list)
    git(root / 'continued-2', 'reset', '--hard', 'HEAD')
    assert git(remote, 'rev-parse', pin['branch']).decode().strip() == published['head']

    # Lease race (deletion and rewind) on the follow-up push fails safely and
    # does not advance revision_head.
    git(remote, 'update-ref', 'refs/heads/main', second_start, original)
    for replacement in (None, start):
        def race2(*args, **kwargs):
            if args[0] == 'push':
                if replacement is None:
                    git(remote, 'update-ref', '-d', push_ref, second_start)
                else:
                    git(remote, 'update-ref', push_ref, replacement, second_start)
            return original_git(*args, **kwargs)

        with patch.object(pinned, 'git', side_effect=race2):
            refused(publish, pinned, root / 'continued-2', second_start, 31)
        assert git(remote, 'for-each-ref', '--format=%(objectname)', push_ref).decode().strip() == (replacement or '')
        assert pinned.revision_head == second_start
        git(remote, 'update-ref', push_ref, second_start)
    git(remote, 'update-ref', 'refs/heads/main', original, second_start)

    # Second sequential signed fast-forward publish in the same live revision.
    published_2 = publish(pinned, root / 'continued-2', second_start, 31)
    assert published_2['branch'] == pin['branch'] and published_2['head'] != second_start
    assert git(remote, 'rev-parse', published_2['head'] + '^').decode().strip() == published['head']
    assert git(remote, 'rev-parse', published['head'] + '^').decode().strip() == start
    assert git(remote, 'rev-parse', pin['branch']).decode().strip() == published_2['head']
    status_after_2, _ = dispatch(pinned, dict(action='status', pr=31))
    assert status_after_2['head'] == published_2['head']
    assert status_after_2['expected_head'] == published_2['head']
    assert status_after_2['head_matches'] is True
    assert dict(pinned.revision) == pin and pinned.policy_base == original

    # Ambiguous/failed confirmation after git push must NOT advance revision_head
    # or adopt the unconfirmed remote SHA on subsequent calls.
    third_start = checkout(pinned, root / 'continued-3', 31)
    assert third_start == published_2['head']
    (root / 'continued-3' / 'sample').write_bytes(b'ambiguous-confirm')
    git(root / 'continued-3', 'add', 'sample')
    ambig_req = dict(action='publish', pr=31, parent=third_start,
                     tree=git(root / 'continued-3', 'write-tree').decode().strip(),
                     message='test: ambiguous confirmation', body='')
    ambig_patch = git(root / 'continued-3', 'diff', '--cached', '--binary', 'HEAD')
    pinned_pull = pinned.pull

    def stale_after_push(number):
        branch, head = pinned_pull(number)
        if head != third_start:
            return branch, third_start
        return branch, head

    real_sleep = time.sleep
    with capture_job_git_sleeps() as sleeps, \
            patch.object(pinned, 'git', wraps=pinned.git) as git_calls, \
            patch.object(pinned, 'pull', stale_after_push):
        assert time.sleep is real_sleep
        # Unrelated subprocess.run(..., timeout=...) waits poll via stdlib time.sleep;
        # they must not pollute job-git's confirmation backoff recording.
        subprocess.run([sys.executable, '-I', '-c', 'import time; time.sleep(0.02)'], check=True, timeout=5)
        refused(dispatch, pinned, ambig_req, ambig_patch)
        assert sleeps == [0.5, 1, 2]
        assert [c.args[0] for c in git_calls.call_args_list].count('push') == 1
    unconfirmed_head = git(remote, 'rev-parse', pin['branch']).decode().strip()
    assert unconfirmed_head != third_start
    assert pinned.revision_head == third_start
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, pinned, dict(action=action, pr=31))
    # Restore branch to confirmed head before testing draft PR revision and external writer.
    git(remote, 'update-ref', push_ref, published_2['head'])

    # Existing draft PR in a pr-revise job also supports sequential signed updates,
    # and refuses another writer's commit or an expired grant.
    draft_pin = dict(number=31, branch=open_forge.branch, head=published_2['head'])
    draft_rev = dict(revision, revision=draft_pin)
    draft_pinned_dir = root / 'draft-pinned'
    draft_pinned_dir.mkdir()
    draft_pinned = Local(draft_pinned_dir, draft_rev)
    draft_pinned.remote, draft_pinned.url = remote, remote.as_uri()
    d1_start = checkout(draft_pinned, root / 'draft-rev-1', 31)
    assert d1_start == published_2['head']
    d1_pub = publish(draft_pinned, root / 'draft-rev-1', d1_start, 31)
    d2_start = checkout(draft_pinned, root / 'draft-rev-2', 31)
    assert d2_start == d1_pub['head']
    d2_pub = publish(draft_pinned, root / 'draft-rev-2', d2_start, 31)
    assert git(remote, 'rev-parse', d2_pub['head'] + '^').decode().strip() == d1_pub['head']
    assert git(remote, 'rev-parse', d1_pub['head'] + '^').decode().strip() == published_2['head']
    assert dict(draft_pinned.revision) == draft_pin and draft_pinned.revision_head == d2_pub['head']

    # Another writer pushes directly to the remote branch (even with same author).
    outsider = root / 'outsider'
    git(root, 'clone', '--branch', draft_pin['branch'], str(remote), str(outsider))
    (outsider / 'outside.txt').write_text('external write\n')
    git(outsider, 'add', 'outside.txt')
    git(outsider, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', 'outside commit')
    git(outsider, 'push', 'origin', draft_pin['branch'])
    outside_head = git(remote, 'rev-parse', draft_pin['branch']).decode().strip()
    assert outside_head != d2_pub['head']
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, draft_pinned, dict(action=action, pr=31))
    assert draft_pinned.revision_head == d2_pub['head']

    # Expired grant on a live revision is refused even when remote matches expected tip.
    git(remote, 'update-ref', push_ref, d2_pub['head'])
    draft_pinned.expires = 1
    for action in ('status', 'checkout', 'publish'):
        refused(dispatch, draft_pinned, dict(action=action, pr=31))

    # Simulate a draft created with the previous helper. Staging a different
    # file must not hide the protected edit. Restoring it must be possible.
    old = checkout(new_draft_forge, root / 'legacy', 31)
    (root / 'legacy' / 'AGENTS.md').write_text('unwanted')
    git(root / 'legacy', 'add', 'AGENTS.md')
    legacy = publish(new_draft_forge, root / 'legacy', old, 31)
    repair = root / 'repair'
    repair_dir = root / 'private-repair'
    repair_dir.mkdir()
    repair_forge = Local(repair_dir, dict(expires=int(time.time()) + 3600, repository='org/project',
                         base='main', branch=new_draft_forge.branch, token='disposable-fixture',
                         publish_policy=dict(base=original, protected_paths=['AGENTS.md'],
                                             repair=dict(number=31, branch=new_draft_forge.branch, head=legacy['head'])),
                         identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    repair_forge.url, repair_forge.remote = remote.as_uri(), remote
    parent = checkout(repair_forge, repair, 31)
    assert parent == legacy['head']
    (repair / 'docs.md').write_text('keep')
    git(repair, 'add', 'docs.md')
    refused(dispatch, repair_forge, dict(action='publish', pr=31, parent=parent,
            tree=git(repair, 'write-tree').decode().strip(), message='docs: update', body=''),
            git(repair, 'diff', '--cached', '--binary', 'HEAD'))
    git(repair, 'rm', 'AGENTS.md')
    for pr, moved in [(None, parent), (31, original)]:
        with patch.object(repair_forge, 'pull', return_value=(repair_forge.branch, moved)), \
                patch.object(repair_forge, 'fetch') as fetch:
            refused(dispatch, repair_forge, dict(action='publish', pr=pr))
            fetch.assert_not_called()
    fixed = publish(repair_forge, repair, parent, 31)
    assert not git(remote, 'diff', '--name-only', original, fixed['head'], '--', 'AGENTS.md')
    assert git(remote, 'show', fixed['head'] + ':docs.md') == b'keep'

    forge.expires = 1
    refused(dispatch, forge, {'action': 'status'})

    # Read-only cluster bare git mirror: validates settings, prefetches valid bare
    # mirror before remote delta fetch, refuses symlinks / traversal, and falls back
    # cleanly when mirror is absent or stale.
    for bad_mirror in ('', 'relative/path', '/tmp/../etc', 123):
        bad_m_dir = root / ('bad-mirror-' + str(abs(hash(str(bad_mirror)))))
        bad_m_dir.mkdir(exist_ok=True)
        refused(Local, bad_m_dir, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                branch='order-up/pa-abcd-abcd', token='disposable-fixture', mirror_dir=bad_mirror,
                identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))

    mirror_root = root / 'git-mirror'
    (mirror_root / 'org').mkdir(parents=True)
    mirror_bare = mirror_root / 'org' / 'project.git'
    git(root, 'clone', '--bare', str(remote), str(mirror_bare))
    # Advance remote main by one commit so mirror is behind origin (delta fetch path).
    advance = root / 'advance'
    git(root, 'clone', str(remote), str(advance))
    (advance / 'delta.txt').write_text('delta\n')
    git(advance, 'add', 'delta.txt')
    git(advance, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', 'delta commit')
    delta_head = git(advance, 'rev-parse', 'HEAD').decode().strip()
    git(remote, 'fetch', str(advance), 'HEAD:refs/heads/main')
    assert git(remote, 'rev-parse', 'main').decode().strip() == delta_head
    assert git(mirror_bare, 'rev-parse', 'main').decode().strip() == original

    mirror_priv = root / 'private-mirror'
    mirror_priv.mkdir()
    mirror_forge = Local(mirror_priv, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                         branch='order-up/pa-mirror-mirror', token='disposable-fixture', mirror_dir=str(mirror_root),
                         identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    mirror_forge.remote = remote
    mirror_forge.url = remote.as_uri()
    assert mirror_forge._mirror_repo() == mirror_bare
    checked_out = checkout(mirror_forge, root / 'mirror-checkout')
    assert checked_out == delta_head
    assert git(mirror_priv, 'rev-parse', 'refs/mirror/main').decode().strip() == original

    # Symlink mirror or missing mirror must be skipped cleanly and fall back to origin.
    sym_root = root / 'sym-mirror'
    (sym_root / 'org').mkdir(parents=True)
    (sym_root / 'org' / 'project.git').symlink_to(mirror_bare)
    sym_priv = root / 'private-sym'
    sym_priv.mkdir()
    sym_forge = Local(sym_priv, dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                      branch='order-up/pa-sym-sym', token='disposable-fixture', mirror_dir=str(sym_root),
                      identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    sym_forge.remote = remote
    sym_forge.url = remote.as_uri()
    assert sym_forge._mirror_repo() is None
    assert checkout(sym_forge, root / 'sym-checkout') == delta_head

    # Traversal in repo name is rejected by _mirror_repo.
    sym_forge.mirror_dir = mirror_root
    sym_forge.repo = 'org/../project'
    assert sym_forge._mirror_repo() is None

    print('PASS: signed draft, open-PR revision, delayed update, tree identity, replay, stale and divergent heads, scope, mirror, and expiry')
