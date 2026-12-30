"""Offline synthetic tests for scoped owner-authorized workflow draft validation."""
import hashlib
import os
from pathlib import Path
import runpy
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
    except Refused as err:
        return str(err)
    raise AssertionError('unsafe workflow draft accepted')


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], stderr=subprocess.DEVNULL)


def commit_file(repo, rel, content, *, mode=None, message='fixture'):
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, bytes):
        target.write_bytes(content)
    else:
        target.write_text(content)
    if mode is not None:
        os.chmod(target, mode)
    git(repo, 'add', rel)
    git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
        '-c', 'commit.gpgsign=false', 'commit', '-m', message)
    return git(repo, 'rev-parse', 'HEAD').decode().strip()


class Local(Forge):
    def git(self, *args, **kw):
        self.env.update(PATH=os.environ['PATH'], GIT_ALLOW_PROTOCOL='file')
        return super().git(*args, **kw)

    def api(self, path, body=None):
        self.live()
        if path == 'user':
            return {'id': 23}
        if body:
            assert path == 'repos/org/project/pulls' and body['draft'] is True and body['base'] == 'main'
            assert 'auto_merge' not in body
            self.created_prs.append(dict(body))
            return {'number': 41}
        assert path == 'repos/org/project/pulls/41'
        return {'state': 'open', 'draft': True, 'number': 41, 'base': {'ref': 'main'},
                'user': {'id': 23}, 'head': {'repo': {'full_name': 'org/project'}, 'ref': self.branch,
                'sha': git(self.remote, 'rev-parse', self.branch).decode().strip()}}


def dispatch(forge, req, patch_bytes=b''):
    pack = tempfile.TemporaryFile()
    info = forge.dispatch(req, patch_bytes, pack)
    pack.seek(0)
    return info, pack


def checkout(forge, path):
    info, pack = dispatch(forge, {'action': 'checkout'})
    lib['install'](path, info, pack)
    assert git(path, 'rev-parse', 'HEAD').decode().strip() == info['head']
    return info['head']


def stage_publish_request(work, parent, extra=None):
    data = git(work, 'diff', '--cached', '--binary', '--no-ext-diff', '--no-textconv', '--no-renames', 'HEAD')
    tree = git(work, 'write-tree').decode().strip()
    req = dict(action='publish', parent=parent, message='ci: add authorized workflow draft',
               tree=tree, body='Human manual merge only.')
    if extra:
        req.update(extra)
    return req, data


def assert_refused_without_side_effects(forge, req, data, remote):
    before_branch = git(remote, 'branch', '--list', forge.branch)
    before_prs = len(forge.created_prs)
    with patch.object(forge, 'git', wraps=forge.git) as git_calls, \
            patch.object(forge, 'api', wraps=forge.api) as api_calls:
        reason = refused(dispatch, forge, req, data)
        assert not any(c.args and c.args[0] in ('commit-tree', 'push') for c in git_calls.call_args_list)
        api_calls.assert_not_called()
    assert git(remote, 'branch', '--list', forge.branch) == before_branch
    assert len(forge.created_prs) == before_prs
    return reason


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)], check=True)
    signers = root / 'signers'
    signers.write_text('fixture@example.com ' + key.with_suffix('.pub').read_text())
    identity = dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())

    template_bytes = (
        b'name: Build\n'
        b'on:\n'
        b'  pull_request:\n'
        b'permissions:\n'
        b'  contents: read\n'
        b'jobs:\n'
        b'  build:\n'
        b'    runs-on: ubuntu-latest\n'
        b'    steps:\n'
        b'      - run: echo ok\n'
    )
    template_sha = hashlib.sha256(template_bytes).hexdigest()
    updated_yaml_bytes = template_bytes + b'      - run: echo v2\n'
    updated_yaml_sha = hashlib.sha256(updated_yaml_bytes).hexdigest()

    repo = root / 'source'
    repo.mkdir()
    git(repo, 'init', '-b', 'main')
    commit_file(repo, 'README.md', 'hello\n')
    commit_file(repo, 'templates/ci-build.yml', template_bytes, mode=0o644)
    commit_file(repo, 'templates/exec-template.yml', template_bytes, mode=0o755)
    commit_file(repo, '.github/workflows/release.yaml', template_bytes, mode=0o644)
    commit_file(repo, '.github/workflows/exec-existing.yml', template_bytes, mode=0o755)
    commit_file(repo, '.github/workflows/EXISTING.yml', template_bytes, mode=0o644)
    base_oid = git(repo, 'rev-parse', 'HEAD').decode().strip()

    remote = root / 'origin'
    git(root, 'clone', '--bare', str(repo), str(remote))

    run_id = '11111111-aaaa-4111-8aaa-111111111111'
    branch = 'order-up/pa-11111111-11111111'
    owner_pubkey = 'a' * 64
    now = int(time.time())

    def make_scope(**overrides):
        scope = dict(
            repository='org/project',
            base_ref='main',
            base=base_oid,
            path='.github/workflows/build.yml',
            content_sha256=template_sha,
            template_path='templates/ci-build.yml',
            run=run_id,
            branch=branch,
            owner=owner_pubkey,
            expires=now + 1800,
            merge_mode='human_manual',
        )
        scope.update(overrides)
        return scope

    counter = [0]

    def make_forge(scope=None, *, branch_name=branch, extra_settings=None, include_policy=True):
        counter[0] += 1
        priv = root / f'priv-{counter[0]}'
        priv.mkdir()
        settings = dict(
            expires=now + 3600,
            repository='org/project',
            base='main',
            branch=branch_name,
            token='disposable-fixture',
            identity=identity,
        )
        if include_policy:
            settings['publish_policy'] = dict(
                base=base_oid,
                protected_paths=['.github/', 'AGENTS.md', 'scripts/'],
            )
        if scope is not None:
            settings['workflow_draft'] = scope
        if extra_settings:
            settings.update(extra_settings)
        forge = Local(priv, settings)
        forge.remote = remote
        forge.url = remote.as_uri()
        forge.created_prs = []
        return forge

    # 1. Ordinary jobs remain denied for .github/workflows/* and .gitmodules,
    #    and cannot self-authorize via socket request fields.
    normal = make_forge(scope=None, branch_name='order-up/pa-22222222-22222222')
    normal_work = root / 'normal-work'
    normal_head = checkout(normal, normal_work)
    (normal_work / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(normal_work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(normal_work, normal_head)
    assert_refused_without_side_effects(normal, req, data, remote)
    # Passing workflow_draft in the socket request is refused.
    req_smuggled, data = stage_publish_request(normal_work, normal_head, extra={'workflow_draft': make_scope()})
    assert_refused_without_side_effects(normal, req_smuggled, data, remote)
    git(normal_work, 'reset', '--hard', 'HEAD')
    (normal_work / '.gitmodules').write_text('[submodule "x"]\n')
    git(normal_work, 'add', '.gitmodules')
    req, data = stage_publish_request(normal_work, normal_head)
    assert_refused_without_side_effects(normal, req, data, remote)

    # 2. Scope schema, binding, single-owner merge_mode, and setting incompatibilities fail closed.
    bad_scopes = [
        'not-a-dict',
        {},
        dict(make_scope(), approved=True),
        dict(make_scope(), reviewer='b' * 64),
        dict(make_scope(), auto_merge=True),
        dict(make_scope(), repository='org/other'),
        dict(make_scope(), base_ref='release'),
        dict(make_scope(), base='b' * 40),
        dict(make_scope(), base='not-an-oid'),
        dict(make_scope(), path='.github/workflows/sub/build.yml'),
        dict(make_scope(), path='.github/workflows/build.YAML'),
        dict(make_scope(), path='.github/workflows/build.sh'),
        dict(make_scope(), path='.github/workflows/.hidden.yml'),
        dict(make_scope(), path='.github/workflows/a..b.yml'),
        dict(make_scope(), path='.github/CODEOWNERS'),
        dict(make_scope(), path='.gitmodules'),
        dict(make_scope(), content_sha256='not-sha'),
        dict(make_scope(), run='11111111'),
        dict(make_scope(), run='22222222-bbbb-4222-8bbb-222222222222'),
        dict(make_scope(), branch='order-up/pa-22222222-22222222'),
        dict(make_scope(), owner='not-a-pubkey'),
        dict(make_scope(), expires=True),
        dict(make_scope(), expires=0),
        dict(make_scope(), expires=now + 7200),
        dict(make_scope(), merge_mode='auto'),
        dict(make_scope(), merge_mode='two_human'),
        dict(make_scope(), template_path='/etc/passwd'),
        dict(make_scope(), template_path='../escape.yml'),
        dict(make_scope(), template_path='.github/workflows/release.yaml'),
        dict(make_scope(), template_path='.gitmodules'),
        dict(make_scope(), template_path=None),
    ]
    for bad in bad_scopes:
        refused(make_forge, bad)

    # Incompatible with allow_open_revision, revision, repair, or publish_policy smuggling.
    refused(make_forge, make_scope(), extra_settings={'allow_open_revision': True})
    refused(make_forge, make_scope(), extra_settings={
        'allow_open_revision': True,
        'revision': dict(number=41, branch=branch, head=base_oid),
    })
    refused(make_forge, make_scope(), extra_settings={
        'publish_policy': dict(base=base_oid, protected_paths=['.github/'],
                               repair=dict(number=41, branch=branch, head=base_oid)),
    })
    refused(make_forge, None, extra_settings={
        'publish_policy': dict(base=base_oid, protected_paths=['.github/'],
                               workflow_draft=make_scope()),
    })

    # 3. Positive: exact byte-identical copy of inert base template to .github/workflows/build.yml.
    wf_forge = make_forge(make_scope())
    status_info, _ = dispatch(wf_forge, {'action': 'status'})
    assert status_info['workflow_draft'] == {
        'path': '.github/workflows/build.yml',
        'base': base_oid,
        'merge_mode': 'human_manual',
    }
    # Revisions / existing PR operations are refused even before publish.
    refused(dispatch, wf_forge, {'action': 'status', 'pr': 41})
    refused(dispatch, wf_forge, {'action': 'checkout', 'pr': 41})

    work = root / 'wf-work'
    head = checkout(wf_forge, work)
    assert head == base_oid

    # 4. Negative checks before any side effects on this valid Forge:
    # 4a. Wrong content (1 byte changed).
    (work / '.github/workflows/build.yml').write_bytes(template_bytes + b' ')
    git(work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4b. Wrong workflow path.
    (work / '.github/workflows/other.yml').write_bytes(template_bytes)
    git(work, 'add', '.github/workflows/other.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4c. Mixed changes (authorized workflow + README.md).
    (work / '.github/workflows/build.yml').write_bytes(template_bytes)
    (work / 'README.md').write_text('mixed\n')
    git(work, 'add', '.github/workflows/build.yml', 'README.md')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4d. Mixed changes (authorized workflow + protected AGENTS.md).
    (work / '.github/workflows/build.yml').write_bytes(template_bytes)
    (work / 'AGENTS.md').write_text('injected\n')
    git(work, 'add', '.github/workflows/build.yml', 'AGENTS.md')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4e. Mixed changes (deleting template while copying it).
    (work / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(work, 'add', '.github/workflows/build.yml')
    git(work, 'rm', 'templates/ci-build.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4f. Executable mode 100755 rejected.
    wf_file = work / '.github/workflows/build.yml'
    wf_file.write_bytes(template_bytes)
    os.chmod(wf_file, 0o755)
    git(work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4g. Symlink (120000) rejected.
    os.symlink('../../templates/ci-build.yml', work / '.github/workflows/build.yml')
    git(work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4h. Gitlink (160000) rejected.
    git(work, 'update-index', '--add', '--cacheinfo', f'160000,{base_oid},.github/workflows/build.yml')
    req, data = stage_publish_request(work, head)
    assert_refused_without_side_effects(wf_forge, req, data, remote)
    git(work, 'reset', '--hard', 'HEAD')

    # 4i. Existing PR publish (--pr 41) rejected before side effects.
    (work / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(work, head, extra={'pr': 41})
    assert_refused_without_side_effects(wf_forge, req, data, remote)

    # 5. Now execute the valid single new draft publish!
    req, data = stage_publish_request(work, head)
    info, _ = dispatch(wf_forge, req, data)
    assert info['status'] == 'done'
    assert info['branch'] == branch
    assert info['pr_url'] == 'https://github.com/org/project/pull/41'
    assert len(wf_forge.created_prs) == 1 and wf_forge.created_prs[0]['draft'] is True
    assert git(remote, 'rev-parse', branch).decode().strip() == info['head']
    git(remote, '-c', 'gpg.ssh.allowedSignersFile=' + str(signers), 'verify-commit', info['head'])
    assert git(remote, 'show', info['head'] + ':.github/workflows/build.yml') == template_bytes

    # 6. Replay on the same Forge instance is refused before any side effects.
    assert_refused_without_side_effects(wf_forge, req, data, remote)

    # 7. Positive: exact regular 100644 update to existing .github/workflows/release.yaml (no template_path).
    run_upd = '33333333-cccc-4333-8ccc-333333333333'
    branch_upd = 'order-up/pa-33333333-33333333'
    upd_scope = make_scope(
        path='.github/workflows/release.yaml',
        content_sha256=updated_yaml_sha,
        run=run_upd,
        branch=branch_upd,
    )
    del upd_scope['template_path']
    upd_forge = make_forge(upd_scope, branch_name=branch_upd)
    upd_work = root / 'upd-work'
    upd_head = checkout(upd_forge, upd_work)

    # Deletion of existing workflow is refused.
    git(upd_work, 'rm', '.github/workflows/release.yaml')
    req, data = stage_publish_request(upd_work, upd_head)
    assert_refused_without_side_effects(upd_forge, req, data, remote)
    git(upd_work, 'reset', '--hard', 'HEAD')

    # Updating existing workflow with exact authorized bytes succeeds.
    (upd_work / '.github/workflows/release.yaml').write_bytes(updated_yaml_bytes)
    git(upd_work, 'add', '.github/workflows/release.yaml')
    req, data = stage_publish_request(upd_work, upd_head)
    upd_info, _ = dispatch(upd_forge, req, data)
    assert upd_info['status'] == 'done'
    assert git(remote, 'show', upd_info['head'] + ':.github/workflows/release.yaml') == updated_yaml_bytes

    # 8. Mode change on existing 100755 workflow (100755 -> 100644) is refused.
    run_mode = '44444444-dddd-4444-8ddd-444444444444'
    branch_mode = 'order-up/pa-44444444-44444444'
    mode_scope = make_scope(
        path='.github/workflows/exec-existing.yml',
        content_sha256=updated_yaml_sha,
        run=run_mode,
        branch=branch_mode,
    )
    del mode_scope['template_path']
    mode_forge = make_forge(mode_scope, branch_name=branch_mode)
    mode_work = root / 'mode-work'
    mode_head = checkout(mode_forge, mode_work)
    exec_wf = mode_work / '.github/workflows/exec-existing.yml'
    exec_wf.write_bytes(updated_yaml_bytes)
    os.chmod(exec_wf, 0o644)
    git(mode_work, 'add', '.github/workflows/exec-existing.yml')
    req, data = stage_publish_request(mode_work, mode_head)
    assert_refused_without_side_effects(mode_forge, req, data, remote)

    # 9. Non-100644 template in base (100755) or missing template in base is refused.
    for bad_tpl in ('templates/exec-template.yml', 'templates/missing.yml'):
        run_tpl = '55555555-eeee-4555-8eee-555555555555'
        branch_tpl = 'order-up/pa-55555555-55555555'
        tpl_forge = make_forge(make_scope(template_path=bad_tpl, run=run_tpl, branch=branch_tpl),
                               branch_name=branch_tpl)
        tpl_work = root / f'tpl-work-{counter[0]}'
        tpl_head = checkout(tpl_forge, tpl_work)
        (tpl_work / '.github/workflows/build.yml').write_bytes(template_bytes)
        git(tpl_work, 'add', '.github/workflows/build.yml')
        req, data = stage_publish_request(tpl_work, tpl_head)
        assert_refused_without_side_effects(tpl_forge, req, data, remote)

    # 10. Case-colliding workflow path (.github/workflows/existing.yml vs EXISTING.yml) is refused.
    run_case = '66666666-ffff-4666-8fff-666666666666'
    branch_case = 'order-up/pa-66666666-66666666'
    case_forge = make_forge(make_scope(path='.github/workflows/existing.yml', run=run_case, branch=branch_case),
                            branch_name=branch_case)
    case_work = root / 'case-work'
    case_head = checkout(case_forge, case_work)
    (case_work / '.github/workflows/existing.yml').write_bytes(template_bytes)
    git(case_work, 'add', '.github/workflows/existing.yml')
    req, data = stage_publish_request(case_work, case_head)
    reason = assert_refused_without_side_effects(case_forge, req, data, remote)
    assert 'ambiguous workflow path' in reason

    # 10b. Case-colliding directory under .github/workflows/ (BUILD.yml/notes.txt vs build.yml) is refused.
    dir_repo = root / 'dir-collision-source'
    dir_repo.mkdir()
    git(dir_repo, 'init', '-b', 'main')
    commit_file(dir_repo, 'templates/ci-build.yml', template_bytes, mode=0o644)
    commit_file(dir_repo, '.github/workflows/BUILD.yml/notes.txt', 'notes\n', mode=0o644)
    dir_base_oid = git(dir_repo, 'rev-parse', 'HEAD').decode().strip()
    dir_remote = root / 'dir-collision-origin'
    git(root, 'clone', '--bare', str(dir_repo), str(dir_remote))
    run_dir_case = '99999999-aaaa-4999-8aaa-999999999999'
    branch_dir_case = 'order-up/pa-99999999-99999999'
    dir_forge = make_forge(
        make_scope(base=dir_base_oid, path='.github/workflows/build.yml', run=run_dir_case, branch=branch_dir_case),
        branch_name=branch_dir_case,
        include_policy=False,
        extra_settings={
            'publish_policy': dict(
                base=dir_base_oid,
                protected_paths=['.github/', 'AGENTS.md', 'scripts/'],
            )
        },
    )
    dir_forge.remote = dir_remote
    dir_forge.url = dir_remote.as_uri()
    dir_work = root / 'dir-case-work'
    dir_head = checkout(dir_forge, dir_work)
    assert dir_head == dir_base_oid
    (dir_work / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(dir_work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(dir_work, dir_head)
    reason = assert_refused_without_side_effects(dir_forge, req, data, dir_remote)
    assert 'ambiguous workflow path' in reason

    # 11. Expired workflow_draft scope (while outer grant is still valid) is refused before fetch/commit/push.
    run_exp = '77777777-aaaa-4777-8aaa-777777777777'
    branch_exp = 'order-up/pa-77777777-77777777'
    exp_forge = make_forge(make_scope(expires=now - 10, run=run_exp, branch=branch_exp),
                           branch_name=branch_exp)
    exp_work = root / 'exp-work'
    exp_head = checkout(exp_forge, exp_work)
    (exp_work / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(exp_work, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(exp_work, exp_head)
    reason = assert_refused_without_side_effects(exp_forge, req, data, remote)
    assert 'expired' in reason

    # 12. Stale base (remote main advanced past pinned base) is refused before commit/push.
    run_stale = '88888888-bbbb-4888-8bbb-888888888888'
    branch_stale = 'order-up/pa-88888888-88888888'
    stale_forge = make_forge(make_scope(run=run_stale, branch=branch_stale), branch_name=branch_stale)
    stale_work = root / 'stale-work'
    stale_head = checkout(stale_forge, stale_work)
    # Advance remote main by one commit.
    adv = root / 'adv'
    git(root, 'clone', str(remote), str(adv))
    new_main = commit_file(adv, 'README.md', 'advanced\n')
    git(remote, 'fetch', str(adv), 'HEAD:refs/heads/main')
    assert git(remote, 'rev-parse', 'main').decode().strip() == new_main
    # Even if tools re-checkout new_main and stage the workflow, pinned base mismatch refuses it.
    stale_work2 = root / 'stale-work-2'
    stale_head2 = checkout(stale_forge, stale_work2)
    assert stale_head2 == new_main != base_oid
    (stale_work2 / '.github/workflows/build.yml').write_bytes(template_bytes)
    git(stale_work2, 'add', '.github/workflows/build.yml')
    req, data = stage_publish_request(stale_work2, stale_head2)
    reason = assert_refused_without_side_effects(stale_forge, req, data, remote)
    assert 'base moved' in reason

    print('PASS: scoped owner-authorized workflow draft validator, single-owner human manual merge semantics, template match, and fail-closed refusals')
