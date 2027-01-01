#!/usr/bin/python3 -I
"""Offline tests for two-phase isolated workflow proposals and trusted draft publication."""

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent.parent


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


WP = load_module('workflow_publisher', HERE / 'workflow_publisher.py')
JG = load_module('job_git', Path(os.environ.get('JOB_GIT_UNDER_TEST', str(HERE / 'job-git.py'))))
PROFILE = load_module('profile_mod', HERE / 'profile.py')


OWNER = '4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa'
RUN_ID = 'd37c716d-e5dc-4178-8bb1-1cddaaa3e383'
BRANCH = f'order-up/pa-{RUN_ID[:8]}-{RUN_ID[:8]}'
REPO = 'voltagecloud/ghost-kitchen'
BASE_REF = 'main'
PINNED_SHA = '1111111111111111111111111111111111111111'

SAFE_BASE_WORKFLOW = f"""name: CI
on:
  pull_request:
    branches: [main]
permissions:
  contents: read
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@{PINNED_SHA}
      - run: echo "base"
"""

SAFE_UPDATED_WORKFLOW = f"""name: CI
on:
  pull_request:
    branches: [main]
permissions:
  contents: read
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@{PINNED_SHA}
      - run: echo "updated"
"""


def run_git(repo, *args, data=None, env=None):
    merged_env = {
        'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
        'GIT_AUTHOR_NAME': 'Test',
        'GIT_AUTHOR_EMAIL': 'test@example.invalid',
        'GIT_COMMITTER_NAME': 'Test',
        'GIT_COMMITTER_EMAIL': 'test@example.invalid',
        'GIT_CONFIG_GLOBAL': '/dev/null',
        'GIT_CONFIG_NOSYSTEM': '1',
    }
    if env:
        merged_env.update(env)
    proc = subprocess.run(
        ['git', *args],
        cwd=str(repo),
        input=data,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=merged_env,
        check=True,
    )
    return proc.stdout


def init_fixture_repo(tmp: Path):
    """Create a working repo with base commit and a bare mirror for Forge/Publisher."""
    work = tmp / 'work'
    work.mkdir()
    run_git(work, 'init', '-b', 'main')
    (work / '.github' / 'workflows').mkdir(parents=True)
    (work / 'ci' / 'tests').mkdir(parents=True)
    (work / '.github' / 'workflows' / 'ci.yml').write_text(SAFE_BASE_WORKFLOW, encoding='utf-8')
    (work / 'ci' / 'tests' / 'smoke.py').write_text('assert True\n', encoding='utf-8')
    (work / 'README.md').write_text('hello\n', encoding='utf-8')
    run_git(work, 'add', '.')
    run_git(work, 'commit', '-m', 'base')
    base_oid = run_git(work, 'rev-parse', 'HEAD').decode('ascii').strip()

    bare = tmp / 'bare.git'
    run_git(tmp, 'clone', '--bare', str(work), str(bare))
    return work, bare, base_oid


def stage_and_diff(work: Path, updates: dict[str, str | bytes | None], *, modes=None, symlinks=None):
    """Apply file updates on worktree, stage them, return (patch_bytes, candidate_tree)."""
    run_git(work, 'reset', '--hard', 'HEAD')
    run_git(work, 'clean', '-fdx')
    for rel, content in updates.items():
        p = work / rel
        if content is None:
            if p.exists():
                p.unlink()
            run_git(work, 'rm', '-f', rel)
        else:
            p.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, bytes):
                p.write_bytes(content)
            else:
                p.write_text(content, encoding='utf-8')
            if modes and rel in modes:
                os.chmod(p, modes[rel])
            run_git(work, 'add', rel)
    if symlinks:
        for rel, target in symlinks.items():
            p = work / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            if p.exists() or p.is_symlink():
                p.unlink()
            os.symlink(target, p)
            run_git(work, 'add', rel)
    patch = run_git(work, 'diff', '--binary', '--cached', '--no-ext-diff', '--no-textconv', '--no-renames', 'HEAD')
    tree = run_git(work, 'write-tree').decode('ascii').strip()
    return patch, tree


def make_bare_git_fn(bare: Path):
    index_file = bare / 'tmp-proposal.index'

    def git_fn(*args, data=None, output=None):
        env = {'GIT_DIR': str(bare), 'GIT_INDEX_FILE': str(index_file)}
        out = run_git(bare, *args, data=data, env=env)
        if output is not None:
            output.write(out)
            return b''
        return out

    return git_fn


def make_forge(bare: Path, base_oid: str, *, proposal_opt_in=None, proposal_dir=None, expires_at=None):
    exp = int(time.time()) + 3600 if expires_at is None else expires_at
    if proposal_opt_in is not None:
        wf = sorted(proposal_opt_in.get('approved_workflows', []))
        ci = sorted(proposal_opt_in.get('approved_ci_tests', []))
        paths = sorted(set(wf) | set(ci))
        prop = {
            'enabled': proposal_opt_in.get('enabled', True),
            'proposal_only': True,
            'base': base_oid,
            'paths': paths,
            'approved_workflows': wf,
            'approved_ci_tests': ci,
            'expires_at': exp,
        }
        if proposal_dir is not None:
            prop['proposal_dir'] = str(proposal_dir)
        settings = {
            'repository': REPO,
            'base': BASE_REF,
            'branch': BRANCH,
            'expires': exp,
            'token': '',  # No GitHub credentials needed for Phase 1 proposal!
            'allow_open_revision': False,
            'read_only': False,
            'workflow_proposal_only': True,
            'workflow_proposal': prop,
            'run': RUN_ID,
        }
    else:
        settings = {
            'repository': REPO,
            'base': BASE_REF,
            'branch': BRANCH,
            'expires': exp,
            'identity': {'name': 'Test', 'email': 'test@example.invalid', 'ssh_signing_key': 'unused'},
            'token': '',
            'allow_open_revision': False,
            'publish_policy': {
                'base': base_oid,
                'protected_paths': ['.github', '.order-up.toml', 'scripts'],
            },
            'run': RUN_ID,
        }
    forge = JG.Forge(bare, settings)
    forge.git = make_bare_git_fn(bare)
    return forge


def make_v2_auth(proposal_meta, *, now, event_id=None, overrides=None):
    auth = {
        'version': 2,
        'purpose': WP.PURPOSE_V2,
        'repository': proposal_meta['repository'],
        'base_ref': proposal_meta['base_ref'],
        'base': proposal_meta['base'],
        'paths': list(proposal_meta['paths']),
        'candidate_tree': proposal_meta['candidate_tree'],
        'patch_sha256': proposal_meta['patch_sha256'],
        'draft_only': True,
        'run': RUN_ID,
        'branch': BRANCH,
        'owner': OWNER,
        'expires': now + 1800,
        'merge_mode': 'human_manual',
        'event_id': event_id or hashlib.sha256(f'ev-{now}'.encode()).hexdigest(),
        'created_at': proposal_meta['created_at'] + 5,
    }
    if overrides:
        auth.update(overrides)
    return auth


def test_phase1_and_ordinary_worker_denials():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work, bare, base_oid = init_fixture_repo(tmp)
        proposal_dir = tmp / 'private-proposals'

        # 1. Default OFF: propose_workflow is refused when operator opt-in is absent.
        forge_default = make_forge(bare, base_oid, proposal_opt_in=None)
        patch, tree = stage_and_diff(work, {'.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW})
        try:
            forge_default.dispatch(
                {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree, 'length': len(patch)},
                patch,
                None,
            )
            raise AssertionError('expected default-off refusal')
        except JG.Refused as err:
            assert err.code == 'operator_opt_in_required', err.code

        # 2. Worker input cannot smuggle workflow_proposal or workflow_draft in request or publish policy.
        try:
            forge_default.dispatch(
                {'action': 'status', 'workflow_proposal': {'enabled': True}},
                b'',
                None,
            )
            raise AssertionError('expected smuggled workflow_proposal refusal')
        except JG.Refused:
            pass

        try:
            PROFILE._validate_publish_policy(
                json.dumps({'base': base_oid, 'protected_paths': ['.github'], 'workflow_proposal': {'enabled': True}})
            )
            raise AssertionError('expected publish_policy smuggling refusal')
        except PROFILE.Refused:
            pass

        # 3. Ordinary publish still denies .github/workflows/ on ordinary jobs, AND
        # proposal-only jobs refuse publish/commit even for unrelated files (README.md),
        # while permitting only status, pinned checkout, and propose-workflow.
        try:
            forge_default.commit(base_oid, {'message': 'ci: edit workflow', 'body': 'body', 'tree': tree}, patch)
            raise AssertionError('ordinary publish must still deny .github/workflows/')
        except JG.Refused as err:
            assert err.code == 'protected_path', err.code

        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/ci.yml'],
            'approved_ci_tests': ['ci/tests/smoke.py'],
        }
        forge = make_forge(bare, base_oid, proposal_opt_in=opt_in, proposal_dir=proposal_dir)

        status_info = forge.dispatch({'action': 'status'}, b'', None)
        assert status_info['write_lease']['mode'] == 'workflow_proposal_only'
        assert status_info['write_lease']['active'] is False
        assert status_info['permitted_actions'] == ['checkout', 'propose_workflow', 'status']
        assert status_info['denied_actions']['publish']['code'] == 'proposal_only'
        assert status_info['pinned_base'] == base_oid

        # Pinned checkout succeeds offline against the exact base commit (and refuses --pr).
        with tempfile.TemporaryFile() as pack:
            checkout_info = forge.dispatch({'action': 'checkout'}, b'', pack)
            assert checkout_info['head'] == base_oid
            assert checkout_info['size'] > 0
        try:
            forge.dispatch({'action': 'checkout', 'pr': 311}, b'', None)
            raise AssertionError('expected --pr refusal on proposal-only checkout')
        except JG.Refused as err:
            assert err.code == 'proposal_only', err.code

        # Proposal-only publish/commit is refused even for unrelated non-workflow files!
        patch_readme, tree_readme = stage_and_diff(work, {'README.md': 'unrelated edit\n'})
        for action_req in (
            {'action': 'publish', 'parent': base_oid, 'tree': tree_readme, 'length': len(patch_readme),
             'message': 'docs: update readme', 'body': 'body'},
            {'action': 'source', 'id': 'ref'},
            {'action': 'source_pr', 'number': 311},
            {'action': 'tooling', 'id': 'terraform-helm'},
        ):
            try:
                forge.dispatch(action_req, patch_readme if action_req['action'] == 'publish' else b'', None)
                raise AssertionError(f"expected proposal_only refusal for {action_req['action']}")
            except JG.Refused as err:
                assert err.code == 'proposal_only', (action_req['action'], err.code)
        try:
            forge.commit(base_oid, {'message': 'docs: update', 'body': 'body', 'tree': tree_readme}, patch_readme)
            raise AssertionError('proposal-only commit must be refused')
        except JG.Refused as err:
            assert err.code == 'proposal_only', err.code

        # Changed base fails closed with base_drift.
        try:
            forge.dispatch(
                {'action': 'propose_workflow', 'parent': '0' * 40, 'tree': tree, 'length': len(patch)},
                patch,
                None,
            )
            raise AssertionError('expected base_drift refusal')
        except JG.Refused as err:
            assert err.code == 'base_drift', err.code

        # 4. Positive Phase 1 submission (approved existing workflow + named CI test, NO GitHub credentials).
        patch_ok, tree_ok = stage_and_diff(
            work,
            {
                '.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW,
                'ci/tests/smoke.py': 'assert 1 + 1 == 2\n',
            },
        )
        meta = forge.dispatch(
            {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_ok, 'length': len(patch_ok)},
            patch_ok,
            None,
        )
        assert meta['status'] == 'proposed'
        assert meta['draft_only'] is True
        assert meta['paths'] == ['.github/workflows/ci.yml', 'ci/tests/smoke.py']
        assert meta['candidate_tree'] == tree_ok
        assert meta['patch_sha256'] == hashlib.sha256(patch_ok).hexdigest()
        assert 'patch' not in meta and 'token' not in meta
        # Verify retained privately on disk with 0700 dir and 0600 files.
        assert (proposal_dir.stat().st_mode & 0o777) == 0o700
        assert ((proposal_dir / f"{meta['proposal_id']}.patch").stat().st_mode & 0o777) == 0o600

        # 5. Mixed paths (approved workflow + unapproved README.md) fail closed with mixed_paths.
        patch_mix, tree_mix = stage_and_diff(
            work,
            {'.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW, 'README.md': 'modified\n'},
        )
        try:
            forge.dispatch(
                {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_mix, 'length': len(patch_mix)},
                patch_mix,
                None,
            )
            raise AssertionError('expected mixed_paths refusal')
        except JG.Refused as err:
            assert err.code == 'mixed_paths', err.code

        # 6. Deletions, mode changes, symlinks, and unapproved new workflows fail closed.
        patch_del, tree_del = stage_and_diff(work, {'.github/workflows/ci.yml': None})
        try:
            forge.dispatch(
                {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_del, 'length': len(patch_del)},
                patch_del,
                None,
            )
            raise AssertionError('expected deletion refusal')
        except JG.Refused as err:
            assert err.code == 'unsafe_diff', err.code

        patch_mode, tree_mode = stage_and_diff(
            work, {'.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW}, modes={'.github/workflows/ci.yml': 0o755}
        )
        try:
            forge.dispatch(
                {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_mode, 'length': len(patch_mode)},
                patch_mode,
                None,
            )
            raise AssertionError('expected mode change refusal')
        except JG.Refused as err:
            assert err.code == 'unsafe_diff', err.code

        patch_sym, tree_sym = stage_and_diff(work, {}, symlinks={'ci/tests/smoke.py': '../README.md'})
        try:
            forge.dispatch(
                {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_sym, 'length': len(patch_sym)},
                patch_sym,
                None,
            )
            raise AssertionError('expected symlink refusal')
        except JG.Refused as err:
            assert err.code == 'unsafe_diff', err.code


def test_workflow_safety_review_blocks_privilege_changes():
    bad_cases = {
        'permissions_write_all': SAFE_BASE_WORKFLOW.replace('contents: read', 'write-all'),
        'permissions_contents_write': SAFE_BASE_WORKFLOW.replace('contents: read', 'contents: write'),
        'trigger_pull_request_target': SAFE_BASE_WORKFLOW.replace('pull_request:', 'pull_request_target:'),
        'trigger_workflow_run': SAFE_BASE_WORKFLOW.replace('pull_request:', 'workflow_run:'),
        'trigger_added': SAFE_BASE_WORKFLOW.replace('pull_request:', 'pull_request:\n  workflow_dispatch:'),
        'runner_self_hosted': SAFE_BASE_WORKFLOW.replace('ubuntu-latest', 'self-hosted'),
        'runner_changed': SAFE_BASE_WORKFLOW.replace('ubuntu-latest', 'macos-14'),
        'unpinned_action': SAFE_BASE_WORKFLOW.replace(f'@{PINNED_SHA}', '@v4'),
        'reusable_secrets_inherit': SAFE_BASE_WORKFLOW + '  call:\n    uses: ./.github/workflows/other.yml\n    secrets: inherit\n',
        'oidc_id_token': SAFE_BASE_WORKFLOW.replace('contents: read', 'id-token: write'),
        'oidc_aws_action': SAFE_BASE_WORKFLOW + f'      - uses: aws-actions/configure-aws-credentials@{PINNED_SHA}\n        with:\n          role-to-assume: arn:aws:iam::123:role/x\n',
        'environment_added': SAFE_BASE_WORKFLOW.replace('runs-on: ubuntu-latest', 'runs-on: ubuntu-latest\n    environment: production'),
        'pr_title_injection': SAFE_BASE_WORKFLOW.replace('echo "base"', 'echo "${{ github.event.pull_request.title }}"'),
        'unsafe_checkout_ref': SAFE_BASE_WORKFLOW.replace(
            f'- uses: actions/checkout@{PINNED_SHA}',
            f'- uses: actions/checkout@{PINNED_SHA}\n        with:\n          ref: ${{{{ github.event.pull_request.head.sha }}}}',
        ),
    }
    for name, bad_yaml in bad_cases.items():
        try:
            WP.review_workflow_yaml('.github/workflows/ci.yml', SAFE_BASE_WORKFLOW, bad_yaml)
            raise AssertionError(f'expected privilege_escalation refusal for {name}')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.PRIVILEGE_ESCALATION, (name, err.category)


def test_phase2_trusted_publisher_and_recovery():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work, bare, base_oid = init_fixture_repo(tmp)
        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/ci.yml'],
            'approved_ci_tests': ['ci/tests/smoke.py'],
        }
        proposal_dir = tmp / 'proposals'
        forge = make_forge(bare, base_oid, proposal_opt_in=opt_in, proposal_dir=proposal_dir)
        patch_ok, tree_ok = stage_and_diff(
            work,
            {
                '.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW,
                'ci/tests/smoke.py': 'assert 2 + 2 == 4\n',
            },
        )
        meta = forge.dispatch(
            {'action': 'propose_workflow', 'parent': base_oid, 'tree': tree_ok, 'length': len(patch_ok)},
            patch_ok,
            None,
        )

        # Mock remote GitHub state.
        remote_branches: dict[str, str] = {}
        remote_prs: dict[str, dict] = {}
        signed_counter = [0]
        push_fail_mode = [None]
        pr_fail_mode = [None]

        publisher_token = 'ghs_separate_scoped_workflow_publisher_secret_999'
        ordinary_token = 'ghs_ordinary_worker_token_111'

        def sign_commit_fn(tree, base, message):
            signed_counter[0] += 1
            return hashlib.sha1(f'{tree}:{base}:{message}:{signed_counter[0]}'.encode()).hexdigest()

        def remote_branch_oid_fn(repo, branch, token):
            assert token == publisher_token
            return remote_branches.get(branch)

        def push_branch_fn(repo, branch, oid, token):
            assert token == publisher_token
            if push_fail_mode[0] == 'landed_then_timeout':
                remote_branches[branch] = oid
                raise RuntimeError(f'connection reset with Bearer {publisher_token}')
            if push_fail_mode[0] == 'failed_clean':
                raise RuntimeError(f'network down with Bearer {publisher_token}')
            remote_branches[branch] = oid

        def find_draft_pr_fn(repo, branch, token):
            assert token == publisher_token
            return remote_prs.get(branch)

        def create_draft_pr_fn(*, repository, head, base, title, body, draft, token):
            assert token == publisher_token
            assert draft is True
            pr_url = f'https://github.com/{repository}/pull/999'
            if pr_fail_mode[0] == 'created_then_timeout':
                remote_prs[head] = {'pr_url': pr_url, 'draft': True, 'head': remote_branches[head], 'base': base, 'branch': head}
                raise RuntimeError(f'502 gateway timeout Bearer {publisher_token}')
            if pr_fail_mode[0] == 'not_created':
                raise RuntimeError('503 unavailable')
            remote_prs[head] = {'pr_url': pr_url, 'draft': True, 'head': remote_branches[head], 'base': base, 'branch': head}
            return {'pr_url': pr_url}

        def confirm_draft_pr_fn(repo, pr_url, token):
            assert token == publisher_token
            for pr in remote_prs.values():
                if pr['pr_url'] == pr_url:
                    return pr
            raise RuntimeError('not found')

        def make_publisher(subdir, *, pub_opt_in=opt_in, token=publisher_token):
            root = tmp / subdir
            return WP.TrustedWorkflowPublisher(
                operator_opt_in=pub_opt_in,
                authority=WP.PublisherAuthority(token=token, ordinary_tokens=(ordinary_token,)),
                proposals=WP.ProposalStore(proposal_dir),
                replays=WP.ReplayStore(root / 'replays'),
                journal=WP.PublicationJournal(root / 'journal'),
                audit=WP.AuditLog(root / 'audit.jsonl', secrets=(publisher_token, ordinary_token)),
                git_fn=make_bare_git_fn(bare),
                sign_commit_fn=sign_commit_fn,
                remote_branch_oid_fn=remote_branch_oid_fn,
                push_branch_fn=push_branch_fn,
                find_draft_pr_fn=find_draft_pr_fn,
                create_draft_pr_fn=create_draft_pr_fn,
                confirm_draft_pr_fn=confirm_draft_pr_fn,
            )

        now = meta['created_at'] + 10

        # A. Negative authorization & authority matrix.
        pub_neg = make_publisher('neg')
        neg_cases = [
            ('missing_auth', None, WP.FailureCategory.MISSING_AUTHORIZATION),
            ('expired', make_v2_auth(meta, now=now, overrides={'expires': now}), WP.FailureCategory.EXPIRED_AUTHORIZATION),
            ('pre_proposal', make_v2_auth(meta, now=now, overrides={'created_at': meta['created_at'] - 1}), WP.FailureCategory.SCOPE_MISMATCH),
            ('repo_mismatch', make_v2_auth(meta, now=now, overrides={'repository': 'other/repo'}), WP.FailureCategory.REPOSITORY_MISMATCH),
            ('branch_mismatch', make_v2_auth(meta, now=now, overrides={'branch': 'order-up/pa-00000000-00000000'}), WP.FailureCategory.BRANCH_MISMATCH),
            ('changed_tree', make_v2_auth(meta, now=now, overrides={'candidate_tree': 'a' * 40}), WP.FailureCategory.CHANGED_AUTHORIZATION),
            ('changed_patch', make_v2_auth(meta, now=now, overrides={'patch_sha256': 'f' * 64}), WP.FailureCategory.CHANGED_AUTHORIZATION),
            ('changed_paths', make_v2_auth(meta, now=now, overrides={'paths': ['.github/workflows/ci.yml']}), WP.FailureCategory.CHANGED_AUTHORIZATION),
            ('draft_false', make_v2_auth(meta, now=now, overrides={'draft_only': False}), WP.FailureCategory.SCOPE_MISMATCH),
            ('wrong_owner', make_v2_auth(meta, now=now, overrides={'owner': '0' * 64}), WP.FailureCategory.SCOPE_MISMATCH),
            ('unknown_field', make_v2_auth(meta, now=now, overrides={'extra': 1}), WP.FailureCategory.SCOPE_MISMATCH),
        ]
        for label, auth, expected_cat in neg_cases:
            try:
                pub_neg.publish(
                    proposal_id=meta['proposal_id'],
                    authorization=auth,
                    expected_owner=OWNER,
                    expected_repository=REPO,
                    expected_base_ref=BASE_REF,
                    expected_branch=BRANCH,
                    expected_run=RUN_ID,
                    commit_message='ci: update workflow',
                    pr_body='body',
                    now=now,
                )
                raise AssertionError(f'expected refusal for {label}')
            except WP.PublisherRefusal as err:
                assert err.category == expected_cat, (label, err.category, expected_cat)

        # Fallback to ordinary worker token is refused!
        pub_fallback = make_publisher('fallback', token=ordinary_token)
        try:
            pub_fallback.publish(
                proposal_id=meta['proposal_id'],
                authorization=make_v2_auth(meta, now=now),
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: update workflow',
                pr_body='body',
                now=now,
            )
            raise AssertionError('expected fallback token refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.MISSING_PUBLISHER_AUTHORITY

        # Operator opt-in disabled is refused!
        pub_disabled = make_publisher('disabled', pub_opt_in={'enabled': False})
        try:
            pub_disabled.publish(
                proposal_id=meta['proposal_id'],
                authorization=make_v2_auth(meta, now=now),
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: update workflow',
                pr_body='body',
                now=now,
            )
            raise AssertionError('expected opt-in disabled refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.OPERATOR_OPT_IN_REQUIRED

        # B. Positive mock flow + replay denial!
        pub_ok = make_publisher('pos')
        ev_id = hashlib.sha256(b'unique-owner-event-1').hexdigest()
        auth_ok = make_v2_auth(meta, now=now, event_id=ev_id)
        result = pub_ok.publish(
            proposal_id=meta['proposal_id'],
            authorization=auth_ok,
            expected_owner=OWNER,
            expected_repository=REPO,
            expected_base_ref=BASE_REF,
            expected_branch=BRANCH,
            expected_run=RUN_ID,
            commit_message='ci: update workflow and smoke test',
            pr_body='Owner-reviewed draft PR',
            now=now,
        )
        assert result['status'] == 'published'
        assert result['branch'] == BRANCH
        assert result['pr_url'] == f'https://github.com/{REPO}/pull/999'

        # Replaying the exact same event_id (even after clearing remote branch) fails with REPLAYED_AUTHORIZATION.
        remote_branches.clear()
        remote_prs.clear()
        try:
            pub_ok.publish(
                proposal_id=meta['proposal_id'],
                authorization=auth_ok,
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: replay attempt',
                pr_body='body',
                now=now,
            )
            raise AssertionError('expected replay refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.REPLAYED_AUTHORIZATION

        # C. Uncertain publication recovery: push fails ambiguously after landing + PR creation fails after creating.
        pub_rec = make_publisher('rec')
        push_fail_mode[0] = 'landed_then_timeout'
        pr_fail_mode[0] = 'created_then_timeout'
        try:
            pub_rec.publish(
                proposal_id=meta['proposal_id'],
                authorization=make_v2_auth(meta, now=now, event_id=hashlib.sha256(b'ev-rec-1').hexdigest()),
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: recover uncertain publication',
                pr_body='body',
                now=now,
            )
            raise AssertionError('expected uncertain_publication refusal on ambiguous PR creation')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.UNCERTAIN_PUBLICATION
            assert err.extra.get('push_confirmed') is True
            # Bearer material MUST NOT appear in error message or audit log!
            assert publisher_token not in str(err)
            assert ordinary_token not in str(err)

        push_fail_mode[0] = None
        pr_fail_mode[0] = None
        reconciled = pub_rec.reconcile(proposal_id=meta['proposal_id'], now=now + 5)
        assert reconciled['status'] == 'published'
        assert reconciled['reconciled'] is True
        assert reconciled['pr_url'] == f'https://github.com/{REPO}/pull/999'

        # Reconciling again is idempotent and terminal.
        reconciled_again = pub_rec.reconcile(proposal_id=meta['proposal_id'], now=now + 10)
        assert reconciled_again == reconciled

        # Check audit log never leaked bearer material.
        audit_text = (tmp / 'rec' / 'audit.jsonl').read_text(encoding='utf-8')
        assert publisher_token not in audit_text
        assert ordinary_token not in audit_text
        assert '[REDACTED]' in audit_text

        # D. Push failed cleanly (remote branch absent) -> reconcile marks push_failed_clean.
        remote_branches.clear()
        remote_prs.clear()
        pub_clean = make_publisher('clean')
        push_fail_mode[0] = 'failed_clean'
        try:
            pub_clean.publish(
                proposal_id=meta['proposal_id'],
                authorization=make_v2_auth(meta, now=now, event_id=hashlib.sha256(b'ev-clean-1').hexdigest()),
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: clean fail',
                pr_body='body',
                now=now,
            )
            raise AssertionError('expected uncertain_publication')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.UNCERTAIN_PUBLICATION
            assert err.extra.get('push_confirmed') is False
            assert publisher_token not in str(err)
        journal_state = WP.PublicationJournal(tmp / 'clean' / 'journal').read(meta['proposal_id'])
        assert journal_state['status'] == 'push_failed_clean'


def test_golden_v2_fixture_matches_python_validator():
    fixture_path = REPO_ROOT / 'crates' / 'buzz-sdk' / 'tests' / 'fixtures' / 'workflow_draft_v2.golden.json'
    doc = json.loads(fixture_path.read_text(encoding='utf-8'))
    norm = doc['normalized']
    ev = doc['event']
    launch = doc['expected_launch']
    proposal_meta = {
        'repository': norm['repository'],
        'base_ref': norm['base_ref'],
        'base': norm['base'],
        'branch': norm['branch'],
        'paths': norm['paths'],
        'candidate_tree': norm['candidate_tree'],
        'patch_sha256': norm['patch_sha256'],
        'created_at': ev['created_at'] - 10,
    }
    auth = dict(norm, event_id=ev['id'], created_at=ev['created_at'])
    validated = WP.validate_v2_authorization(
        auth,
        expected_owner=launch['owner'],
        expected_repository=launch['repository'],
        expected_base_ref=norm['base_ref'],
        expected_branch=norm['branch'],
        expected_run=launch['scope']['run'],
        proposal_meta=proposal_meta,
        now=doc['now'],
    )
    assert validated['version'] == 2
    assert validated['purpose'] == 'buzz:workflow-draft:v2'
    assert validated['draft_only'] is True


if __name__ == '__main__':
    test_phase1_and_ordinary_worker_denials()
    test_workflow_safety_review_blocks_privilege_changes()
    test_phase2_trusted_publisher_and_recovery()
    test_golden_v2_fixture_matches_python_validator()
    print('test-workflow-proposals.py: all tests passed')
