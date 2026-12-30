"""Offline tests for pinned parent PRs and draft-only stacked child branches."""
import os
from pathlib import Path
import runpy
import socket
import struct
import subprocess
import tempfile
import time
from unittest.mock import patch

source = Path(os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git')
if not source.exists():
    source = Path(__file__).with_name('job-git.py')
lib = runpy.run_path(str(source))
Forge, Refused = lib['Forge'], lib['Refused']


def refused(fn, *args, **kwargs):
    try:
        fn(*args, **kwargs)
    except Refused:
        return
    raise AssertionError('unsafe stacked parent PR operation accepted')


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], stderr=subprocess.DEVNULL)


def commit_file(repo, rel, content, message='commit'):
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content)
    git(repo, 'add', rel)
    git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', message)
    return git(repo, 'rev-parse', 'HEAD').decode().strip()


class StackedLocal(Forge):
    def git(self, *args, **kw):
        self.env.update(PATH=os.environ['PATH'], GIT_ALLOW_PROTOCOL='file')
        return super().git(*args, **kw)

    def api(self, path, body=None):
        self.live()
        if path == 'user':
            return {'id': 23}
        if path == 'repos/org/project/pulls' and body is not None:
            self.created_pulls.append(dict(body))
            assert body['draft'] is True
            assert body['base'] == self.expected_create_base
            assert body['head'] == self.branch
            number = self.next_pr_number
            self.next_pr_number += 1
            self.pulls[number] = {
                'number': number,
                'state': 'open',
                'draft': True,
                'merged': False,
                'user': {'id': 23},
                'base': {'ref': body['base'], 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                'head': {
                    'ref': body['head'],
                    'sha': git(self.remote, 'rev-parse', body['head']).decode().strip(),
                    'repo': {'id': 1, 'full_name': 'org/project', 'fork': False},
                },
            }
            return {'number': number}
        if path.startswith('repos/org/project/pulls/'):
            number = int(path.rsplit('/', 1)[1])
            pr = self.pulls[number]
            if callable(pr):
                return pr()
            copy = {
                **pr,
                'base': dict(pr['base']),
                'head': dict(pr['head']),
            }
            if pr.get('_live_head'):
                copy['head']['sha'] = git(self.remote, 'rev-parse', copy['head']['ref']).decode().strip()
            return copy
        if path.startswith('repos/org/project/compare/'):
            spec = path.split('compare/', 1)[1]
            base_ref, head_sha = spec.split('...', 1)
            base_sha = git(self.remote, 'rev-parse', f'refs/heads/{base_ref}').decode().strip()
            merge_base = git(self.remote, 'merge-base', base_sha, head_sha).decode().strip()
            return {
                'base_commit': {'sha': base_sha},
                'merge_base_commit': {'sha': merge_base},
            }
        raise AssertionError(f'unexpected API call: {path}')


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
    return info


def stage_publish(work, rel, content, parent_sha, pr=None, extra=None):
    target = work / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content)
    git(work, 'add', rel)
    data = git(work, 'diff', '--cached', '--binary', 'HEAD')
    tree = git(work, 'write-tree').decode().strip()
    req = dict(action='publish', pr=pr, parent=parent_sha, message='feat: stacked child change',
               tree=tree, body='stacked child draft')
    if extra:
        req.update(extra)
    return req, data, tree


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)], check=True)
    signers = root / 'signers'
    signers.write_text('fixture@example.com ' + key.with_suffix('.pub').read_text())

    # Build source repo with main + parent PR branch (and advance main so parent is diverged).
    repo = root / 'source'
    repo.mkdir()
    git(repo, 'init', '-b', 'main')
    base_commit = commit_file(repo, 'app.txt', 'base\n', 'base')
    git(repo, 'checkout', '-b', 'feat/parent-stack')
    parent_sha = commit_file(repo, 'parent.txt', 'parent change\n', 'parent commit')
    git(repo, 'checkout', 'main')
    main_tip = commit_file(repo, 'unrelated.txt', 'main moved\n', 'advance main')

    # Create an orphan branch with no common ancestor to main.
    git(repo, 'checkout', '--orphan', 'orphan-branch')
    git(repo, 'rm', '-rf', '.')
    orphan_sha = commit_file(repo, 'orphan.txt', 'orphan\n', 'orphan')

    # Create a parent branch that touches .github/workflows/ relative to main.
    git(repo, 'checkout', '-b', 'feat/parent-with-workflow', base_commit)
    parent_wf_sha = commit_file(repo, '.github/workflows/evil.yml', 'name: evil\n', 'parent wf')

    # Create a parent branch that touches a protected path (scripts/check) relative to main.
    git(repo, 'checkout', '-b', 'feat/parent-with-protected', base_commit)
    parent_prot_sha = commit_file(repo, 'scripts/check', 'modified\n', 'parent protected')

    remote = root / 'origin'
    git(root, 'clone', '--bare', str(repo), str(remote))

    def make_forge(name, parent_pr, *, extra=None, policy_base=main_tip, pulls=None):
        priv = root / f'priv-{name}'
        priv.mkdir(exist_ok=True)
        settings = dict(
            expires=int(time.time()) + 3600,
            repository='org/project',
            base='main',
            branch='order-up/pa-7ef97d08-7ef97d08',
            token='disposable-fixture',
            identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text()),
            parent_pr=parent_pr,
        )
        if policy_base is not None:
            settings['publish_policy'] = dict(
                base=policy_base,
                protected_paths=['AGENTS.md', 'scripts/', 'Makefile'],
            )
        if extra:
            settings.update(extra)
        forge = StackedLocal(priv, settings)
        forge.remote = remote
        forge.url = remote.as_uri()
        forge.created_pulls = []
        forge.next_pr_number = 500
        forge.expected_create_base = 'feat/parent-stack'
        forge.pulls = dict(pulls or {
            101: {
                'number': 101,
                'state': 'open',
                'draft': False,
                'merged': False,
                'user': {'id': 99},
                'base': {'ref': 'main', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                'head': {'ref': 'feat/parent-stack', 'sha': parent_sha,
                         'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
            },
        })
        return forge

    # 1. Invalid parent_pr settings and incompatible combinations fail closed at startup.
    good_pin = {'number': 101, 'expected_sha': parent_sha}
    for bad_pin in (
        '101',
        {},
        {'number': 101},
        {'expected_sha': parent_sha},
        {'number': 101, 'expected_sha': parent_sha, 'ref': 'feat/parent-stack'},
        {'number': 101, 'expected_sha': parent_sha, 'branch': 'feat/parent-stack'},
        {'number': 0, 'expected_sha': parent_sha},
        {'number': -5, 'expected_sha': parent_sha},
        {'number': True, 'expected_sha': parent_sha},
        {'number': 101, 'expected_sha': parent_sha.upper()},
        {'number': 101, 'expected_sha': 'a' * 39},
        {'number': 101, 'expected_sha': 'g' * 40},
    ):
        refused(make_forge, 'bad-pin', bad_pin)

    refused(make_forge, 'open-rev', good_pin, extra={'allow_open_revision': True})
    refused(make_forge, 'with-rev', good_pin, extra={
        'allow_open_revision': True,
        'revision': {'number': 500, 'branch': 'order-up/pa-7ef97d08-7ef97d08', 'head': parent_sha},
    })
    refused(make_forge, 'smuggled-policy', good_pin, extra={
        'publish_policy': {'base': main_tip, 'protected_paths': ['AGENTS.md'], 'parent_pr': good_pin},
    })
    refused(make_forge, 'repair-parent', good_pin, extra={
        'publish_policy': {
            'base': main_tip,
            'protected_paths': ['AGENTS.md'],
            'repair': {'number': 101, 'branch': 'order-up/pa-7ef97d08-7ef97d08', 'head': parent_sha},
        },
    })

    # 2. Positive flow: status -> checkout -> publish new draft child -> revise draft child.
    forge = make_forge('happy', good_pin)
    status, _ = dispatch(forge, {'action': 'status'})
    assert status['base'] == 'main'
    assert status['target_base'] == 'feat/parent-stack'
    assert status['branch'] == 'order-up/pa-7ef97d08-7ef97d08'
    assert status['parent_pr'] == {
        'number': 101,
        'branch': 'feat/parent-stack',
        'head': parent_sha,
        'base': 'main',
    }

    # Request smuggling of parent_pr in socket request is refused.
    refused(dispatch, forge, {'action': 'status', 'parent_pr': good_pin})

    work = root / 'work-child'
    co = checkout(forge, work)
    assert co['head'] == parent_sha
    assert co['source'] == 'feat/parent-stack'
    assert co['target_base'] == 'feat/parent-stack'
    assert git(work, 'symbolic-ref', '--short', 'HEAD').decode().strip() == 'order-up/pa-7ef97d08-7ef97d08'
    assert (work / 'parent.txt').read_text() == 'parent change\n'

    # Protected paths are enforced against trusted default policy_base before commit-tree/push.
    for protected_file in ('AGENTS.md', 'nested/AGENTS.md', 'scripts/check', '.github/workflows/ci.yml', '.gitmodules'):
        bad_req, bad_data, _ = stage_publish(work, protected_file, 'blocked\n', parent_sha)
        with patch.object(forge, 'git', wraps=forge.git) as calls:
            refused(dispatch, forge, bad_req, bad_data)
            assert not any(c.args[0] in ('commit-tree', 'push') for c in calls.call_args_list)
        git(work, 'reset', '--hard', 'HEAD')
        git(work, 'clean', '-fd')

    # Publish valid child draft targeting feat/parent-stack (never main, never pushing to parent).
    req, data, tree = stage_publish(work, 'child.txt', 'child change\n', parent_sha)
    pub, _ = dispatch(forge, req, data)
    assert pub['status'] == 'done'
    assert pub['target_base'] == 'feat/parent-stack'
    assert pub['pr_url'] == 'https://github.com/org/project/pull/500'
    assert len(forge.created_pulls) == 1
    assert forge.created_pulls[0]['draft'] is True
    assert forge.created_pulls[0]['base'] == 'feat/parent-stack'
    assert forge.created_pulls[0]['head'] == 'order-up/pa-7ef97d08-7ef97d08'
    child_head_1 = pub['head']
    assert git(remote, 'rev-parse', 'refs/heads/order-up/pa-7ef97d08-7ef97d08').decode().strip() == child_head_1
    assert git(remote, 'rev-parse', 'refs/heads/feat/parent-stack').decode().strip() == parent_sha
    assert git(remote, 'rev-parse', 'refs/heads/main').decode().strip() == main_tip
    git(remote, '-c', 'gpg.ssh.allowedSignersFile=' + str(signers), 'verify-commit', child_head_1)

    # Cannot target parent PR number with --pr.
    refused(dispatch, forge, {'action': 'status', 'pr': 101})
    refused(dispatch, forge, {'action': 'checkout', 'pr': 101})
    refused(dispatch, forge, {'action': 'publish', 'pr': 101})

    # Child draft revision: checkout --pr 500 -> publish --pr 500.
    forge.pulls[500]['_live_head'] = True
    work_rev = root / 'work-child-rev'
    co_rev = checkout(forge, work_rev, number=500)
    assert co_rev['head'] == child_head_1
    rev_req, rev_data, _ = stage_publish(work_rev, 'child2.txt', 'second commit\n', child_head_1, pr=500)
    pub_rev, _ = dispatch(forge, rev_req, rev_data)
    assert pub_rev['status'] == 'done'
    assert pub_rev['head'] != child_head_1
    assert git(remote, 'rev-parse', 'refs/heads/feat/parent-stack').decode().strip() == parent_sha

    # 3. Child PR state/base/draft/author/branch rejections.
    child_pr = forge.pulls[500]
    for bad_child in (
        {**child_pr, 'draft': False},
        {**child_pr, 'state': 'closed'},
        {**child_pr, 'merged': True},
        {**child_pr, 'user': {'id': 999}},
        {**child_pr, 'base': {'ref': 'main', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}}},
        {**child_pr, 'base': {'ref': 'feat/parent-stack', 'repo': {'id': 2, 'full_name': 'other/project', 'fork': False}}},
        {**child_pr, 'head': {**child_pr['head'], 'ref': 'order-up/pa-other-other'}},
        {**child_pr, 'head': {**child_pr['head'], 'repo': {'id': 2, 'full_name': 'stranger/project', 'fork': True}}},
    ):
        saved = forge.pulls[500]
        forge.pulls[500] = {**bad_child, '_live_head': False}
        try:
            refused(dispatch, forge, {'action': 'status', 'pr': 500})
        finally:
            forge.pulls[500] = saved

    # 4. Parent PR metadata rejections (closed, merged, retargeted, fork, mismatched repo, SHA mismatch, bad branch).
    base_parent = forge.pulls[101]
    for bad_parent in (
        {**base_parent, 'state': 'closed'},
        {**base_parent, 'merged': True},
        {**base_parent, 'base': {**base_parent['base'], 'ref': 'develop'}},
        {**base_parent, 'base': {'ref': 'main', 'repo': {'id': 2, 'full_name': 'other/project', 'fork': False}}},
        {**base_parent, 'head': {**base_parent['head'], 'repo': {'id': 2, 'full_name': 'stranger/project', 'fork': True}}},
        {**base_parent, 'head': {**base_parent['head'], 'repo': None}},
        {**base_parent, 'head': {**base_parent['head'], 'repo': {'id': 99, 'full_name': 'org/project', 'fork': True}}},
        {**base_parent, 'head': {**base_parent['head'], 'sha': 'b' * 40}},
        {**base_parent, 'head': {**base_parent['head'], 'ref': 'main'}},
        {**base_parent, 'head': {**base_parent['head'], 'ref': 'order-up/pa-7ef97d08-7ef97d08'}},
        {**base_parent, 'head': {**base_parent['head'], 'ref': '../escape'}},
    ):
        f_bad = make_forge('bad-parent', good_pin, pulls={101: bad_parent})
        refused(dispatch, f_bad, {'action': 'status'})
        refused(dispatch, f_bad, {'action': 'checkout'})

    # 5. Mid-flight race: parent PR closes between commit and push -> refused, zero push!
    f_race = make_forge('race', good_pin, extra={'branch': 'order-up/pa-11111111-11111111'})
    work_race = root / 'work-race'
    checkout(f_race, work_race)
    race_req, race_data, _ = stage_publish(work_race, 'race.txt', 'race\n', parent_sha)
    calls_seen = {'count': 0}

    def closing_parent():
        calls_seen['count'] += 1
        # Close parent right before the post-commit revalidation check.
        state = 'closed' if calls_seen['count'] >= 2 else 'open'
        return {**base_parent, 'state': state}

    f_race.pulls[101] = closing_parent
    with patch.object(f_race, 'git', wraps=f_race.git) as git_calls:
        refused(dispatch, f_race, race_req, race_data)
        assert not any(c.args[0] == 'push' for c in git_calls.call_args_list)
    assert not git(remote, 'branch', '--list', 'order-up/pa-11111111-11111111')

    # 6. Orphan parent branch (no common ancestor with trusted default) fails ancestry check.
    f_orphan = make_forge('orphan', {'number': 102, 'expected_sha': orphan_sha}, pulls={
        102: {
            'number': 102,
            'state': 'open',
            'draft': False,
            'merged': False,
            'user': {'id': 99},
            'base': {'ref': 'main', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
            'head': {'ref': 'orphan-branch', 'sha': orphan_sha,
                     'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
        },
    })
    refused(dispatch, f_orphan, {'action': 'checkout'})

    # 7. Parent PR with protected path or workflow edit relative to trusted default fails child publish.
    f_prot = make_forge('parent-prot', {'number': 103, 'expected_sha': parent_prot_sha},
                        extra={'branch': 'order-up/pa-22222222-22222222'},
                        pulls={
                            103: {
                                'number': 103, 'state': 'open', 'draft': False, 'merged': False,
                                'user': {'id': 99},
                                'base': {'ref': 'main', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                                'head': {'ref': 'feat/parent-with-protected', 'sha': parent_prot_sha,
                                         'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                            },
                        })
    work_prot = root / 'work-prot'
    checkout(f_prot, work_prot)
    prot_req, prot_data, _ = stage_publish(work_prot, 'clean.txt', 'ok\n', parent_prot_sha)
    refused(dispatch, f_prot, prot_req, prot_data)

    f_wf = make_forge('parent-wf', {'number': 104, 'expected_sha': parent_wf_sha},
                      policy_base=None,
                      extra={'branch': 'order-up/pa-33333333-33333333'},
                      pulls={
                          104: {
                              'number': 104, 'state': 'open', 'draft': False, 'merged': False,
                              'user': {'id': 99},
                              'base': {'ref': 'main', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                              'head': {'ref': 'feat/parent-with-workflow', 'sha': parent_wf_sha,
                                       'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                          },
                      })
    work_wf = root / 'work-wf'
    checkout(f_wf, work_wf)
    wf_req, wf_data, _ = stage_publish(work_wf, 'clean.txt', 'ok\n', parent_wf_sha)
    refused(dispatch, f_wf, wf_req, wf_data)

    # 8. Child draft branch that does not descend from pinned parent fails ancestry check.
    git(remote, 'branch', 'order-up/pa-44444444-44444444', main_tip)
    f_div = make_forge('diverged-child', good_pin,
                       extra={'branch': 'order-up/pa-44444444-44444444'},
                       pulls={
                           101: base_parent,
                           501: {
                               'number': 501, 'state': 'open', 'draft': True, 'merged': False,
                               'user': {'id': 23},
                               'base': {'ref': 'feat/parent-stack', 'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                               'head': {'ref': 'order-up/pa-44444444-44444444', 'sha': main_tip,
                                        'repo': {'id': 1, 'full_name': 'org/project', 'fork': False}},
                           },
                       })
    refused(dispatch, f_div, {'action': 'checkout', 'pr': 501})

    # 9. Expired grant fails closed.
    forge.expires = 1
    refused(dispatch, forge, {'action': 'status'})

    # 10. Unsupported socket peer UID fails closed.
    class FakeSock:
        def getsockopt(self, level, opt, size):
            return struct.pack('3i', 1, 99999, 99999)

    refused(lib['peer'], FakeSock(), 10002)

print('PASS: pinned parent PR resolution, ancestry, draft-only child publish/revise, and fail-closed rejections')
