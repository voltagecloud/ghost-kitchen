#!/usr/bin/python3 -I
"""Offline tests for two-phase isolated workflow proposals and trusted draft publication."""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from unittest.mock import patch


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


def make_forge(
    bare: Path,
    base_oid: str,
    *,
    proposal_opt_in=None,
    proposal_dir=None,
    expires_at=None,
    attempt=None,
    handoff=None,
):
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
        if handoff is not None:
            prop['handoff'] = handoff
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
        if attempt is not None:
            settings['attempt'] = attempt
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


def test_private_handoff_retention_teardown_collection_and_negative_cases():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work, bare, base_oid = init_fixture_repo(tmp)
        proposal_dir = tmp / 'ephemeral-proposal-dir'
        staging_dir = tmp / 'provider-staging'
        private_artifact_dir = tmp / 'controller-private-artifacts'
        staging_dir.mkdir(mode=0o700)
        os.chmod(staging_dir, 0o700)
        private_artifact_dir.mkdir(mode=0o700)
        os.chmod(private_artifact_dir, 0o700)

        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/ci.yml'],
            'approved_ci_tests': ['ci/tests/smoke.py'],
        }
        assignment = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='1',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
        )

        # 1. Disabled by default: stager, collector, and CLI all refuse when enabled=False.
        for fn in (
            lambda: WP.ProposalHandoffStager(staging_dir, assignment=assignment),
            lambda: WP.WorkflowProposalCollector(
                staging_root=staging_dir,
                private_artifact_dir=private_artifact_dir,
            ),
        ):
            try:
                fn()
                raise AssertionError('expected handoff_disabled refusal')
            except WP.PublisherRefusal as err:
                assert err.category == WP.FailureCategory.HANDOFF_DISABLED, err.category

        # Missing required trusted storage fails closed when handoff is enabled.
        try:
            make_forge(
                bare,
                base_oid,
                proposal_opt_in=opt_in,
                proposal_dir=proposal_dir,
                attempt='1',
                handoff={'enabled': True, 'staging_dir': str(tmp / 'nonexistent-staging')},
            )
            raise AssertionError('expected missing staging storage refusal')
        except JG.Refused as err:
            assert err.code == 'handoff_storage_unavailable', err.code

        # Non-decimal attempt fails closed when handoff is enabled.
        for bad_attempt in (None, '0', '01', 'attempt-1', '-1', '../1'):
            try:
                make_forge(
                    bare,
                    base_oid,
                    proposal_opt_in=opt_in,
                    proposal_dir=proposal_dir,
                    attempt=bad_attempt,
                    handoff={'enabled': True, 'staging_dir': str(staging_dir)},
                )
                raise AssertionError(f'expected attempt_mismatch for {bad_attempt!r}')
            except JG.Refused as err:
                assert err.code == 'attempt_mismatch', (bad_attempt, err.code)

        # Worker request cannot smuggle handoff/source/destination fields.
        forge = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir,
            attempt='1',
            handoff={'enabled': True, 'staging_dir': str(staging_dir)},
        )
        for bad_key in ('handoff', 'staging_dir', 'proposal_dir', 'private_artifact_dir', 'destination_dir'):
            try:
                forge.dispatch({'action': 'status', bad_key: str(tmp)}, b'', None)
                raise AssertionError(f'expected refusal for smuggled {bad_key}')
            except JG.Refused:
                pass

        # 2. Real proposal-only retention -> isolated staging -> sandbox teardown -> offline collection.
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
        pid = meta['proposal_id']
        assert WP.SHA256_RE.fullmatch(pid)
        assert 'attempt' not in meta
        assert_worker_propose_workflow_metadata_contract(json.dumps(meta).encode('utf-8'))
        assert 'patch' not in meta
        assert str(staging_dir) not in json.dumps(meta)

        orig_json_bytes = (proposal_dir / f'{pid}.json').read_bytes()
        orig_patch_bytes = (proposal_dir / f'{pid}.patch').read_bytes()
        assert orig_patch_bytes == patch_ok
        assert json.loads(orig_json_bytes.decode('utf-8'))['attempt'] == '1'

        # Verify staged files exist with private permissions BEFORE teardown.
        staged_dir = staging_dir / RUN_ID / '1'
        assert (staged_dir / f'{pid}.json').read_bytes() == orig_json_bytes
        assert json.loads((staged_dir / f'{pid}.json').read_bytes().decode('utf-8'))['attempt'] == '1'
        assert (staged_dir / f'{pid}.patch').read_bytes() == orig_patch_bytes
        assert (stat.S_IMODE(os.lstat(staged_dir).st_mode) & 0o077) == 0
        assert (stat.S_IMODE(os.lstat(staged_dir / f'{pid}.json').st_mode) & 0o077) == 0
        assert (stat.S_IMODE(os.lstat(staged_dir / f'{pid}.patch').st_mode) & 0o077) == 0

        # Simulate sandbox teardown: ephemeral /run/buzz-job ProposalStore is destroyed!
        shutil.rmtree(proposal_dir)
        assert not proposal_dir.exists()

        # Run offline CLI without --enabled -> fails closed.
        assignment_file = tmp / 'assignment.json'
        assignment_file.write_text(
            json.dumps({
                'run': RUN_ID,
                'attempt': '1',
                'repository': REPO,
                'base_ref': BASE_REF,
                'base': base_oid,
                'branch': BRANCH,
                'approved_paths': ['.github/workflows/ci.yml', 'ci/tests/smoke.py'],
            }),
            encoding='utf-8',
        )
        os.chmod(assignment_file, 0o600)
        cli_disabled = subprocess.run(
            [
                sys.executable,
                '-I',
                str(HERE / 'workflow_publisher.py'),
                'collect-proposal',
                '--staging-dir',
                str(staging_dir),
                '--private-artifact-dir',
                str(private_artifact_dir),
                '--assignment-file',
                str(assignment_file),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert cli_disabled.returncode == 1
        assert json.loads(cli_disabled.stderr)['category'] == 'handoff_disabled'

        # Run offline CLI WITH --enabled -> copies into Order Up #402 private_artifact_dir layout!
        cli_ok = subprocess.run(
            [
                sys.executable,
                '-I',
                str(HERE / 'workflow_publisher.py'),
                'collect-proposal',
                '--enabled',
                '--staging-dir',
                str(staging_dir),
                '--private-artifact-dir',
                str(private_artifact_dir),
                '--assignment-file',
                str(assignment_file),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert cli_ok.returncode == 0, cli_ok.stderr
        cli_out = json.loads(cli_ok.stdout)
        assert cli_out['status'] == 'collected'
        assert cli_out['count'] == 1
        assert cli_out['approval_granted'] is False
        assert cli_out['publish_access'] is False
        assert cli_out['collected'][0]['proposal_id'] == pid
        assert cli_out['collected'][0]['outcome'] == 'written'
        assert 'echo "updated"' not in cli_ok.stdout  # Never leaks raw patch content!

        dst_dir = private_artifact_dir / RUN_ID / '1'
        dst_json = dst_dir / f'{pid}.json'
        dst_patch = dst_dir / f'{pid}.patch'
        assert dst_json.read_bytes() == orig_json_bytes
        assert json.loads(dst_json.read_bytes().decode('utf-8'))['attempt'] == '1'
        assert dst_patch.read_bytes() == orig_patch_bytes
        assert (stat.S_IMODE(os.lstat(dst_dir).st_mode) & 0o077) == 0
        assert (stat.S_IMODE(os.lstat(dst_json).st_mode) & 0o077) == 0
        assert (stat.S_IMODE(os.lstat(dst_patch).st_mode) & 0o077) == 0

        # 3. Idempotent re-collection + late recovery after interrupted write.
        collector = WP.WorkflowProposalCollector(
            staging_root=staging_dir,
            private_artifact_dir=private_artifact_dir,
            enabled=True,
        )
        again = collector.collect_assignment(assignment)
        assert again['collected'][0]['outcome'] == 'idempotent'

        # Simulate interruption after .patch landed in destination before .json was exposed.
        dst_json.unlink()
        recovered = collector.collect_assignment(assignment)
        assert recovered['collected'][0]['outcome'] == 'recovered'
        assert dst_json.read_bytes() == orig_json_bytes

        # 4. Delivery confers NO approval or publish access.
        pub = WP.TrustedWorkflowPublisher(
            operator_opt_in=opt_in,
            authority=WP.PublisherAuthority(token='ghs_separate_scoped_token_12345'),
            proposals=WP.ProposalStore(dst_dir),
            replays=WP.ReplayStore(tmp / 'replays'),
            journal=WP.PublicationJournal(tmp / 'journal'),
            audit=WP.AuditLog(tmp / 'audit.jsonl'),
            git_fn=make_bare_git_fn(bare),
            sign_commit_fn=lambda *a: 'a' * 40,
            remote_branch_oid_fn=lambda *a: None,
            push_branch_fn=lambda *a: None,
            find_draft_pr_fn=lambda *a: None,
            create_draft_pr_fn=lambda **kw: {'pr_url': 'https://github.com/o/r/pull/1'},
            confirm_draft_pr_fn=lambda *a: {'draft': True, 'branch': BRANCH, 'head': 'a' * 40},
        )
        try:
            pub.publish(
                proposal_id=pid,
                authorization=None,
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: no approval',
                pr_body='body',
            )
            raise AssertionError('expected missing_authorization refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.MISSING_AUTHORIZATION

        # 5. Negative security cases: conflicts, incomplete pair, cross-attempt substitution,
        #    links (symlinks & hard links), bad permissions, tamper, and bounds.
        # 5a. Destination conflict: different .patch or orphaned .json fails closed!
        dst_patch.write_bytes(b'corrupted patch bytes')
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected handoff_conflict on differing destination patch')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_CONFLICT, err.category
        dst_patch.unlink()
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected handoff_conflict on orphaned destination json')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_CONFLICT, err.category
        dst_json.unlink()

        # 5b. Incomplete staged pair (.patch without .json) fails closed without exposing anything!
        (staged_dir / f'{pid}.json').unlink()
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected refusal on incomplete staged pair')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category
        assert not dst_patch.exists() and not dst_json.exists()
        # Restore complete staged pair.
        (staged_dir / f'{pid}.json').write_bytes(orig_json_bytes)
        os.chmod(staged_dir / f'{pid}.json', 0o600)

        # 5c. Cross-attempt substitution: copy attempt 1 pair into attempt 2 dir -> ATTEMPT_MISMATCH!
        attempt2_staged = staging_dir / RUN_ID / '2'
        attempt2_staged.mkdir(mode=0o700)
        os.chmod(attempt2_staged, 0o700)
        (attempt2_staged / f'{pid}.json').write_bytes(orig_json_bytes)
        (attempt2_staged / f'{pid}.patch').write_bytes(orig_patch_bytes)
        os.chmod(attempt2_staged / f'{pid}.json', 0o600)
        os.chmod(attempt2_staged / f'{pid}.patch', 0o600)
        assignment_a2 = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='2',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
        )
        try:
            collector.collect_assignment(assignment_a2)
            raise AssertionError('expected cross-attempt substitution refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.ATTEMPT_MISMATCH, err.category

        # 5d. Symlinks and hard links are rejected!
        sym_staging = tmp / 'sym-staging'
        os.symlink(staging_dir, sym_staging)
        try:
            WP.WorkflowProposalCollector(
                staging_root=sym_staging,
                private_artifact_dir=private_artifact_dir,
                enabled=True,
            )
            raise AssertionError('expected symlink staging_root refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_INVALID_PATH, err.category

        # Hard link on staged patch file -> rejected!
        hardlink_path = tmp / 'hardlinked-patch'
        os.link(staged_dir / f'{pid}.patch', hardlink_path)
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected hard link refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_INVALID_PATH, err.category
        hardlink_path.unlink()

        # Non-private permissions (0644 on file, 0755 on dir) -> rejected!
        os.chmod(staged_dir / f'{pid}.patch', 0o644)
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected non-private file permission refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_INVALID_PATH, err.category
        os.chmod(staged_dir / f'{pid}.patch', 0o600)

        os.chmod(staged_dir, 0o755)
        try:
            collector.collect_assignment(assignment)
            raise AssertionError('expected non-private dir permission refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_INVALID_PATH, err.category
        os.chmod(staged_dir, 0o700)

        # 5e. Same/overlapping staging_root and private_artifact_dir -> rejected!
        try:
            WP.WorkflowProposalCollector(
                staging_root=staging_dir,
                private_artifact_dir=staging_dir,
                enabled=True,
            )
            raise AssertionError('expected same-dir refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.HANDOFF_INVALID_PATH, err.category

        # 5f. Validation of derived proposal_id, patch digest, draft_only, unapproved paths, bounds!
        orig_meta = json.loads(orig_json_bytes.decode('utf-8'))
        for label, bad_meta, bad_patch, expected_cat in (
            ('draft_only_false', dict(orig_meta, draft_only=False), orig_patch_bytes, WP.FailureCategory.SCOPE_MISMATCH),
            ('wrong_base', dict(orig_meta, base='0' * 40), orig_patch_bytes, WP.FailureCategory.BASE_DRIFT),
            ('unapproved_path', dict(orig_meta, paths=['README.md']), orig_patch_bytes, WP.FailureCategory.UNAPPROVED_PATH),
            ('bad_patch_digest', orig_meta, orig_patch_bytes + b'\n', WP.FailureCategory.PATCH_MISMATCH),
            ('bad_derived_id', dict(orig_meta, proposal_id='a' * 64), orig_patch_bytes, WP.FailureCategory.INVALID_PROPOSAL),
        ):
            try:
                WP.validate_proposal_pair(
                    json.dumps(bad_meta, sort_keys=True).encode('utf-8'),
                    bad_patch,
                    assignment=assignment,
                )
                raise AssertionError(f'expected refusal for {label}')
            except WP.PublisherRefusal as err:
                assert err.category == expected_cat, (label, err.category, expected_cat)

        # Oversized bounds rejected.
        tiny_assignment = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='1',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
            max_patch_bytes=8,
        )
        try:
            collector.collect_assignment(tiny_assignment)
            raise AssertionError('expected oversized patch refusal')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category


def assert_worker_propose_workflow_metadata_contract(raw_json: bytes) -> dict:
    """Assert exact Order Up #402 WorkerProposeWorkflowMetadata contract (deny_unknown_fields + 64 KiB cap)."""
    assert 0 < len(raw_json) <= 64 * 1024, f'serialized worker JSON size out of bounds: {len(raw_json)}'
    parsed = json.loads(raw_json.decode('utf-8'))
    assert isinstance(parsed, dict)
    required = {
        'status',
        'proposal_id',
        'repository',
        'base_ref',
        'base',
        'branch',
        'run',
        'paths',
        'candidate_tree',
        'patch_sha256',
        'patch_bytes',
        'draft_only',
    }
    optional = {'created_at', 'reviews'}
    allowed = required | optional
    keys = set(parsed)
    assert required <= keys <= allowed, f'public keys violate #402 contract: extra={keys - allowed} missing={required - keys}'
    assert 'attempt' not in parsed
    assert parsed['status'] == 'proposed'
    assert parsed['draft_only'] is True
    assert WP.SHA256_RE.fullmatch(parsed['proposal_id'])
    assert WP.SHA256_RE.fullmatch(parsed['patch_sha256'])
    assert WP.OID_RE.fullmatch(parsed['base'])
    assert WP.OID_RE.fullmatch(parsed['candidate_tree'])
    assert isinstance(parsed['paths'], list) and len(parsed['paths']) >= 1
    assert type(parsed['patch_bytes']) is int and parsed['patch_bytes'] > 0
    return parsed


def run_client_propose_workflow(forge, work: Path, tmp: Path) -> bytes:
    """Exercise actual buzz-job-git propose-workflow client + handle() over an AF_UNIX socket."""
    sock_path = tmp / f'propose-{os.urandom(6).hex()}.sock'
    server = socket.socket(socket.AF_UNIX)
    server.bind(str(sock_path))
    server.listen(1)

    def serve_one():
        conn, _ = server.accept()
        with conn:
            with patch.object(JG, 'peer', lambda c, u: None):
                JG.handle(conn, forge)

    t = threading.Thread(target=serve_one)
    t.start()
    stdout_buf = io.StringIO()
    old_cwd = Path.cwd()
    try:
        os.chdir(work)
        with (
            patch.object(JG, 'CLIENT', str(sock_path)),
            patch.object(JG, 'peer', lambda c, u: None),
            patch.object(sys, 'argv', ['buzz-job-git', 'propose-workflow']),
            contextlib.redirect_stdout(stdout_buf),
        ):
            JG.client()
    finally:
        os.chdir(old_cwd)
        t.join(timeout=5)
        server.close()
        sock_path.unlink(missing_ok=True)
    out = stdout_buf.getvalue()
    assert out.endswith('\n')
    return out[:-1].encode('utf-8')


def test_order_up_402_public_contract_and_size_boundaries():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work, bare, base_oid = init_fixture_repo(tmp)
        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/ci.yml'],
            'approved_ci_tests': ['ci/tests/smoke.py'],
        }
        patch_ok, tree_ok = stage_and_diff(
            work,
            {
                '.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW,
                'ci/tests/smoke.py': 'assert 2 + 2 == 4\n',
            },
        )
        # Keep the changes staged in `work` for actual `buzz-job-git propose-workflow` CLI invocations.

        # 1. Handoff OFF with real attempt='1': initial + repeat emit exact #402 public keys, no attempt publicly,
        #    while retaining attempt='1' in the private stored record and rejecting cross-attempt repeats.
        proposal_dir_off = tmp / 'proposals-off'
        forge_off = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir_off,
            attempt='1',
        )
        raw_off_initial = run_client_propose_workflow(forge_off, work, tmp)
        pub_off_initial = assert_worker_propose_workflow_metadata_contract(raw_off_initial)
        pid = pub_off_initial['proposal_id']
        stored_off = json.loads((proposal_dir_off / f'{pid}.json').read_text(encoding='utf-8'))
        assert stored_off['attempt'] == '1'

        raw_off_repeat = run_client_propose_workflow(forge_off, work, tmp)
        pub_off_repeat = assert_worker_propose_workflow_metadata_contract(raw_off_repeat)
        assert pub_off_repeat['proposal_id'] == pid
        assert pub_off_repeat == pub_off_initial

        forge_off_a2 = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir_off,
            attempt='2',
        )
        try:
            run_client_propose_workflow(forge_off_a2, work, tmp)
            raise AssertionError('expected handoff_conflict for cross-attempt repeat')
        except JG.Refused as err:
            assert err.code == 'handoff_conflict', err.code

        # 2. Handoff ON with real attempt='1': initial + repeat emit exact #402 public keys, no attempt publicly,
        #    while retaining attempt='1' byte-identically in private store, staging, and collected private_artifact_dir.
        proposal_dir_on = tmp / 'proposals-on'
        staging_dir = tmp / 'staging-on'
        private_artifact_dir = tmp / 'private-artifacts-on'
        staging_dir.mkdir(mode=0o700)
        os.chmod(staging_dir, 0o700)
        private_artifact_dir.mkdir(mode=0o700)
        os.chmod(private_artifact_dir, 0o700)
        forge_on = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir_on,
            attempt='1',
            handoff={'enabled': True, 'staging_dir': str(staging_dir)},
        )
        raw_on_initial = run_client_propose_workflow(forge_on, work, tmp)
        pub_on_initial = assert_worker_propose_workflow_metadata_contract(raw_on_initial)
        assert pub_on_initial['proposal_id'] == pid
        orig_json_bytes = (proposal_dir_on / f'{pid}.json').read_bytes()
        orig_patch_bytes = (proposal_dir_on / f'{pid}.patch').read_bytes()
        assert json.loads(orig_json_bytes.decode('utf-8'))['attempt'] == '1'
        assert (staging_dir / RUN_ID / '1' / f'{pid}.json').read_bytes() == orig_json_bytes
        assert (staging_dir / RUN_ID / '1' / f'{pid}.patch').read_bytes() == orig_patch_bytes

        raw_on_repeat = run_client_propose_workflow(forge_on, work, tmp)
        pub_on_repeat = assert_worker_propose_workflow_metadata_contract(raw_on_repeat)
        assert pub_on_repeat == pub_on_initial
        assert (staging_dir / RUN_ID / '1' / f'{pid}.json').read_bytes() == orig_json_bytes
        assert (staging_dir / RUN_ID / '1' / f'{pid}.patch').read_bytes() == orig_patch_bytes

        assignment = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='1',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
        )
        assert WP.MAX_WORKER_PROPOSAL_JSON_BYTES == 64 * 1024
        assert WP.MAX_PROPOSAL_META_BYTES == 128 * 1024
        assert assignment.max_meta_bytes == 128 * 1024
        collector = WP.WorkflowProposalCollector(
            staging_root=staging_dir,
            private_artifact_dir=private_artifact_dir,
            enabled=True,
        )
        collected = collector.collect_assignment(assignment)
        assert collected['count'] == 1
        delivered_json_bytes = (private_artifact_dir / RUN_ID / '1' / f'{pid}.json').read_bytes()
        assert delivered_json_bytes == orig_json_bytes
        assert json.loads(delivered_json_bytes.decode('utf-8'))['attempt'] == '1'

        # 3. Exact 64 KiB serialized worker JSON boundary (65536 accepted, 65537 refused without truncation).
        base_review = {'path': '.github/workflows/ci.yml', 'passed': True, 'pad': ''}
        probe_store = WP.ProposalStore(tmp / 'probe-store')
        probe_pub = probe_store.retain(
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            run=RUN_ID,
            paths=['.github/workflows/ci.yml', 'ci/tests/smoke.py'],
            candidate_tree=tree_ok,
            patch_bytes=patch_ok,
            reviews=[base_review],
            attempt='1',
            now=1700000000,
        )
        base_pub_len = len(json.dumps(probe_pub).encode('utf-8'))
        pad_64k = 64 * 1024 - base_pub_len
        assert pad_64k > 0

        exact_64k_store = WP.ProposalStore(tmp / 'exact-64k-store')
        exact_64k_pub = exact_64k_store.retain(
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            run=RUN_ID,
            paths=['.github/workflows/ci.yml', 'ci/tests/smoke.py'],
            candidate_tree=tree_ok,
            patch_bytes=patch_ok,
            reviews=[{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': 'x' * pad_64k}],
            attempt='1',
            now=1700000000,
        )
        exact_64k_raw = json.dumps(exact_64k_pub).encode('utf-8')
        assert len(exact_64k_raw) == 64 * 1024
        assert_worker_propose_workflow_metadata_contract(exact_64k_raw)
        # Private record is > 64 KiB (includes attempt='1') and <= 128 KiB, so staging + collection succeed.
        exact_64k_private = (exact_64k_store.root / f'{pid}.json').read_bytes()
        assert len(exact_64k_private) > 64 * 1024
        assert len(exact_64k_private) <= 128 * 1024
        assert json.loads(exact_64k_private.decode('utf-8'))['attempt'] == '1'
        staging_64k = tmp / 'staging-64k'
        staging_64k.mkdir(mode=0o700)
        os.chmod(staging_64k, 0o700)
        WP.ProposalHandoffStager(staging_64k, assignment=assignment, enabled=True).stage_from_store(
            exact_64k_store, pid
        )

        # 64 KiB + 1 byte serialized worker JSON -> refused clearly, no files written!
        over_64k_store = WP.ProposalStore(tmp / 'over-64k-store')
        try:
            over_64k_store.retain(
                repository=REPO,
                base_ref=BASE_REF,
                base=base_oid,
                branch=BRANCH,
                run=RUN_ID,
                paths=['.github/workflows/ci.yml', 'ci/tests/smoke.py'],
                candidate_tree=tree_ok,
                patch_bytes=patch_ok,
                reviews=[{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': 'x' * (pad_64k + 1)}],
                attempt='1',
                now=1700000000,
            )
            raise AssertionError('expected invalid_proposal for 64 KiB + 1 worker JSON')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category
        assert list(over_64k_store.root.iterdir()) == []

        # Client also refuses 64 KiB + 1 worker JSON without silent truncation.
        oversized_payload = dict(exact_64k_pub)
        oversized_payload['reviews'] = [{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': 'x' * (pad_64k + 1)}]
        assert len(json.dumps(oversized_payload).encode('utf-8')) == 64 * 1024 + 1
        sock_over = tmp / 'over-64k-client.sock'
        srv_over = socket.socket(socket.AF_UNIX)
        srv_over.bind(str(sock_over))
        srv_over.listen(1)

        def serve_oversized():
            conn, _ = srv_over.accept()
            with conn:
                with conn.makefile('rwb') as stream:
                    req = JG.receive(stream)
                    stream.read(req.get('length', 0))
                    JG.send(stream, oversized_payload)

        t_over = threading.Thread(target=serve_oversized)
        t_over.start()
        old_cwd = Path.cwd()
        try:
            os.chdir(work)
            with (
                patch.object(JG, 'CLIENT', str(sock_over)),
                patch.object(JG, 'peer', lambda c, u: None),
                patch.object(sys, 'argv', ['buzz-job-git', 'propose-workflow']),
            ):
                try:
                    JG.client()
                    raise AssertionError('expected client invalid_proposal on 64 KiB + 1 response')
                except JG.Refused as err:
                    assert err.code == 'invalid_proposal', err.code
        finally:
            os.chdir(old_cwd)
            t_over.join(timeout=5)
            srv_over.close()
            sock_over.unlink(missing_ok=True)

        # 4. Exact 128 KiB private metadata boundary on the #402 handoff path (131072 accepted, 131073 refused).
        try:
            WP.TrustedProposalAssignment(
                run=RUN_ID,
                attempt='1',
                repository=REPO,
                base_ref=BASE_REF,
                base=base_oid,
                branch=BRANCH,
                approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
                max_meta_bytes=128 * 1024 + 1,
            )
            raise AssertionError('expected scope_mismatch for max_meta_bytes > 128 KiB')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.SCOPE_MISMATCH, err.category

        base_priv_record = json.loads(orig_json_bytes.decode('utf-8'))
        base_priv_record['reviews'] = [{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': ''}]
        base_priv_len = len(json.dumps(base_priv_record, sort_keys=True).encode('utf-8'))
        pad_128k = 128 * 1024 - base_priv_len
        assert pad_128k > 0

        priv_128k_record = dict(base_priv_record)
        priv_128k_record['reviews'] = [{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': 'y' * pad_128k}]
        priv_128k_bytes = json.dumps(priv_128k_record, sort_keys=True).encode('utf-8')
        assert len(priv_128k_bytes) == 128 * 1024

        validated_128k = WP.validate_proposal_pair(priv_128k_bytes, orig_patch_bytes, assignment=assignment)
        assert validated_128k['attempt'] == '1'

        # Cross-attempt check still enforced at the 128 KiB boundary!
        assignment_a2 = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='2',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', 'ci/tests/smoke.py'),
        )
        try:
            WP.validate_proposal_pair(priv_128k_bytes, orig_patch_bytes, assignment=assignment_a2)
            raise AssertionError('expected attempt_mismatch at 128 KiB boundary')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.ATTEMPT_MISMATCH, err.category

        staging_128k = tmp / 'staging-128k'
        artifacts_128k = tmp / 'artifacts-128k'
        staging_128k.mkdir(mode=0o700)
        os.chmod(staging_128k, 0o700)
        artifacts_128k.mkdir(mode=0o700)
        os.chmod(artifacts_128k, 0o700)
        stager_128k = WP.ProposalHandoffStager(staging_128k, assignment=assignment, enabled=True)
        stager_128k.stage_pair(priv_128k_bytes, orig_patch_bytes)
        collector_128k = WP.WorkflowProposalCollector(
            staging_root=staging_128k,
            private_artifact_dir=artifacts_128k,
            enabled=True,
        )
        res_128k = collector_128k.collect_assignment(assignment)
        assert res_128k['count'] == 1
        assert (artifacts_128k / RUN_ID / '1' / f'{pid}.json').read_bytes() == priv_128k_bytes

        # 128 KiB + 1 byte private metadata -> refused by validator, stager, collector, and ProposalStore.load_raw!
        priv_over_record = dict(base_priv_record)
        priv_over_record['reviews'] = [{'path': '.github/workflows/ci.yml', 'passed': True, 'pad': 'y' * (pad_128k + 1)}]
        priv_over_bytes = json.dumps(priv_over_record, sort_keys=True).encode('utf-8')
        assert len(priv_over_bytes) == 128 * 1024 + 1

        try:
            WP.validate_proposal_pair(priv_over_bytes, orig_patch_bytes, assignment=assignment)
            raise AssertionError('expected invalid_proposal for 128 KiB + 1 private metadata')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category

        try:
            stager_128k.stage_pair(priv_over_bytes, orig_patch_bytes)
            raise AssertionError('expected stager invalid_proposal for 128 KiB + 1 private metadata')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category

        # Even if placed directly in staging or ProposalStore, collector and load_raw refuse without truncating.
        staging_over = tmp / 'staging-over-128k'
        artifacts_over = tmp / 'artifacts-over-128k'
        staging_over.mkdir(mode=0o700)
        os.chmod(staging_over, 0o700)
        artifacts_over.mkdir(mode=0o700)
        os.chmod(artifacts_over, 0o700)
        over_attempt_dir = staging_over / RUN_ID / '1'
        over_attempt_dir.mkdir(parents=True, mode=0o700)
        os.chmod(staging_over / RUN_ID, 0o700)
        os.chmod(over_attempt_dir, 0o700)
        (over_attempt_dir / f'{pid}.json').write_bytes(priv_over_bytes)
        (over_attempt_dir / f'{pid}.patch').write_bytes(orig_patch_bytes)
        os.chmod(over_attempt_dir / f'{pid}.json', 0o600)
        os.chmod(over_attempt_dir / f'{pid}.patch', 0o600)
        try:
            WP.WorkflowProposalCollector(
                staging_root=staging_over,
                private_artifact_dir=artifacts_over,
                enabled=True,
            ).collect_assignment(assignment)
            raise AssertionError('expected collector invalid_proposal for 128 KiB + 1 staged metadata')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category
        assert not (artifacts_over / RUN_ID / '1' / f'{pid}.json').exists()

        try:
            WP.ProposalStore(over_attempt_dir).load_raw(pid)
            raise AssertionError('expected ProposalStore.load_raw invalid_proposal for 128 KiB + 1 metadata')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category


def test_oidc_deployment_workflow_review_only_retention_and_isolation():
    """Prove an existing deployment workflow requesting OIDC is retained only as review_only,
    recoverable after teardown through the distinct deny-only collector, and can never reach
    signing, push, or PR creation even with a valid owner-signed v2 approval.
    """
    oidc_base = f"""name: Deploy Staging
on:
  workflow_dispatch:
permissions:
  contents: read
  id-token: write
jobs:
  deploy:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@{PINNED_SHA}
      - uses: aws-actions/configure-aws-credentials@{PINNED_SHA}
        with:
          role-to-assume: arn:aws:iam::123456789012:role/staging-deploy
          aws-region: us-east-1
      - run: echo "deploy v1"
"""
    oidc_updated = oidc_base.replace('echo "deploy v1"', 'echo "deploy v2"')
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        work = tmp / 'work'
        work.mkdir()
        run_git(work, 'init', '-b', 'main')
        (work / '.github' / 'workflows').mkdir(parents=True)
        (work / '.github' / 'workflows' / 'deploy.yml').write_text(oidc_base, encoding='utf-8')
        (work / '.github' / 'workflows' / 'ci.yml').write_text(SAFE_BASE_WORKFLOW, encoding='utf-8')
        (work / 'README.md').write_text('hello\n', encoding='utf-8')
        run_git(work, 'add', '.')
        run_git(work, 'commit', '-m', 'base with oidc deploy workflow')
        base_oid = run_git(work, 'rev-parse', 'HEAD').decode('ascii').strip()
        bare = tmp / 'bare.git'
        run_git(tmp, 'clone', '--bare', str(work), str(bare))

        proposal_dir = tmp / 'private-proposals'
        staging_dir = tmp / 'private-staging'
        staging_dir.mkdir(mode=0o700)
        os.chmod(staging_dir, 0o700)
        private_artifacts = tmp / 'private-artifacts'
        private_artifacts.mkdir(mode=0o700)
        os.chmod(private_artifacts, 0o700)
        private_review = tmp / 'private-review'
        private_review.mkdir(mode=0o700)
        os.chmod(private_review, 0o700)

        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/deploy.yml', '.github/workflows/ci.yml'],
            'approved_ci_tests': [],
        }
        forge = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir,
            handoff={'enabled': True, 'staging_dir': str(staging_dir)},
            attempt='2',
        )

        # 1. Existing deployment workflow requesting OIDC -> retained as review_only (not hard-dropped).
        patch_bytes, cand_tree = stage_and_diff(
            work, {'.github/workflows/deploy.yml': oidc_updated}
        )
        public_meta = forge.propose_workflow(
            {'action': 'propose-workflow', 'parent': base_oid, 'tree': cand_tree, 'length': len(patch_bytes)},
            patch_bytes,
        )
        expected_sha = hashlib.sha256(patch_bytes).hexdigest()
        expected_pid = hashlib.sha256(
            f'{REPO}\0{base_oid}\0{cand_tree}\0{expected_sha}'.encode('ascii')
        ).hexdigest()

        assert public_meta['status'] == 'review_only'
        assert public_meta['proposal_id'] == expected_pid
        assert public_meta['draft_only'] is True
        assert 'attempt' not in public_meta
        assert public_meta['patch_sha256'] == expected_sha
        assert public_meta['patch_bytes'] == len(patch_bytes)
        assert public_meta['paths'] == ['.github/workflows/deploy.yml']
        assert public_meta['reviews'] == [{
            'path': '.github/workflows/deploy.yml',
            'passed': False,
            'reason': 'publication_policy_denied',
        }]
        serialized_public = json.dumps(public_meta)
        assert len(serialized_public.encode('utf-8')) <= WP.MAX_WORKER_PROPOSAL_JSON_BYTES
        for forbidden_leak in ('id-token', 'role-to-assume', 'configure-aws-credentials', 'deploy v2', 'findings'):
            assert forbidden_leak not in serialized_public, f'public metadata leaked {forbidden_leak}'

        # 2. Isolated storage: absent from publishable ProposalStore and normal staging dir.
        assert not (proposal_dir / f'{expected_pid}.json').exists()
        assert not (proposal_dir / f'{expected_pid}.patch').exists()
        assert not (staging_dir / RUN_ID / '2' / f'{expected_pid}.json').exists()
        assert (proposal_dir / 'review-only' / f'{expected_pid}.json').exists()
        assert (staging_dir / 'review-only' / RUN_ID / '2' / f'{expected_pid}.json').exists()

        assignment = WP.TrustedProposalAssignment(
            run=RUN_ID,
            attempt='2',
            repository=REPO,
            base_ref=BASE_REF,
            base=base_oid,
            branch=BRANCH,
            approved_paths=('.github/workflows/ci.yml', '.github/workflows/deploy.yml'),
        )

        # Normal publishable collector cannot see or collect review_only staged pairs.
        try:
            WP.WorkflowProposalCollector(
                staging_root=staging_dir,
                private_artifact_dir=private_artifacts,
                enabled=True,
            ).collect_assignment(assignment)
            raise AssertionError('normal WorkflowProposalCollector must not collect review_only pairs')
        except WP.PublisherRefusal:
            pass
        assert not (private_artifacts / RUN_ID / '2' / f'{expected_pid}.json').exists()

        # 3. Simulate sandbox teardown (delete sandbox-local proposal_dir completely).
        shutil.rmtree(proposal_dir)
        assert not proposal_dir.exists()

        # 4. Packaged CLI `collect-review-only`: disabled by default, recovers exact pair when --enabled.
        assign_file = tmp / 'assignment.json'
        assign_file.write_text(
            json.dumps({
                'run': RUN_ID,
                'attempt': '2',
                'repository': REPO,
                'base_ref': BASE_REF,
                'base': base_oid,
                'branch': BRANCH,
                'approved_paths': ['.github/workflows/ci.yml', '.github/workflows/deploy.yml'],
            }),
            encoding='utf-8',
        )
        os.chmod(assign_file, 0o600)

        denied_proc = subprocess.run(
            [
                sys.executable,
                str(HERE / 'workflow_publisher.py'),
                'collect-review-only',
                '--staging-dir',
                str(staging_dir),
                '--private-review-dir',
                str(private_review),
                '--assignment-file',
                str(assign_file),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert denied_proc.returncode == 1
        assert json.loads(denied_proc.stderr)['category'] == 'handoff_disabled'

        ok_proc = subprocess.run(
            [
                sys.executable,
                str(HERE / 'workflow_publisher.py'),
                'collect-review-only',
                '--enabled',
                '--staging-dir',
                str(staging_dir),
                '--private-review-dir',
                str(private_review),
                '--assignment-file',
                str(assign_file),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert ok_proc.returncode == 0, ok_proc.stderr
        collected = json.loads(ok_proc.stdout)
        assert collected['status'] == 'collected_review_only'
        assert collected['proposal_status'] == 'review_only'
        assert collected['review_only'] is True
        assert collected['publishable'] is False
        assert collected['approval_granted'] is False
        assert collected['publish_access'] is False
        assert collected['retry_convertible'] is False
        assert collected['count'] == 1

        rec_meta_path = private_review / 'review-only' / RUN_ID / '2' / f'{expected_pid}.json'
        rec_patch_path = private_review / 'review-only' / RUN_ID / '2' / f'{expected_pid}.patch'
        assert rec_meta_path.exists() and rec_patch_path.exists()
        rec_meta = json.loads(rec_meta_path.read_text(encoding='utf-8'))
        assert rec_meta['status'] == 'review_only'
        assert rec_meta['attempt'] == '2'
        assert rec_meta['draft_only'] is True
        assert rec_meta['reviews'] == [{
            'path': '.github/workflows/deploy.yml',
            'passed': False,
            'reason': 'publication_policy_denied',
        }]
        assert rec_patch_path.read_bytes() == patch_bytes

        # 5. Even with a valid owner-signed v2 approval AND manual copy into a ProposalStore,
        # TrustedWorkflowPublisher refuses before replay consumption, signing, push, or PR creation.
        evil_store_dir = tmp / 'evil-proposals'
        evil_store_dir.mkdir(mode=0o700)
        os.chmod(evil_store_dir, 0o700)
        shutil.copy2(rec_meta_path, evil_store_dir / f'{expected_pid}.json')
        shutil.copy2(rec_patch_path, evil_store_dir / f'{expected_pid}.patch')
        os.chmod(evil_store_dir / f'{expected_pid}.json', 0o600)
        os.chmod(evil_store_dir / f'{expected_pid}.patch', 0o600)

        calls = {'sign': 0, 'push': 0, 'pr': 0}

        def _sign(_tree, _base, _msg):
            calls['sign'] += 1
            return 'a' * 40

        def _push(_repo, _branch, _oid, _tok):
            calls['push'] += 1

        def _create_pr(_repo, _branch, _base_ref, _title, _body, _tok):
            calls['pr'] += 1
            return {'number': 999, 'html_url': 'https://example.invalid/pr/999', 'draft': True}

        replays = WP.ReplayStore(tmp / 'replays')
        pub = WP.TrustedWorkflowPublisher(
            operator_opt_in=opt_in,
            authority=WP.PublisherAuthority(
                token='ghs_scoped_publisher_token_only',
                ordinary_tokens=('ghs_ordinary',),
            ),
            proposals=WP.ProposalStore(evil_store_dir),
            replays=replays,
            journal=WP.PublicationJournal(tmp / 'journal'),
            audit=WP.AuditLog(tmp / 'audit.jsonl'),
            git_fn=make_bare_git_fn(bare),
            sign_commit_fn=_sign,
            remote_branch_oid_fn=lambda _r, _b, _t: None,
            push_branch_fn=_push,
            find_draft_pr_fn=lambda _r, _b, _t: None,
            create_draft_pr_fn=_create_pr,
            confirm_draft_pr_fn=lambda _r, _n, _b, _o, _t: True,
        )
        now = rec_meta['created_at'] + 10
        v2_auth = make_v2_auth(rec_meta, now=now)
        try:
            pub.publish(
                proposal_id=expected_pid,
                authorization=v2_auth,
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: attempt to publish review_only',
                pr_body='body',
                now=now,
            )
            raise AssertionError('review_only proposal must never publish even with owner approval')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.PRIVILEGE_ESCALATION, err.category
        assert calls == {'sign': 0, 'push': 0, 'pr': 0}

        # Defense-in-depth: even if metadata is tampered to status='proposed' + passed=True,
        # TrustedWorkflowPublisher still blocks via verify_candidate_diff before signing/push/PR!
        tampered = dict(rec_meta)
        tampered['status'] = 'proposed'
        tampered['reviews'] = [{'path': '.github/workflows/deploy.yml', 'passed': True}]
        (evil_store_dir / f'{expected_pid}.json').write_bytes(
            json.dumps(tampered, sort_keys=True).encode('utf-8')
        )
        try:
            pub.publish(
                proposal_id=expected_pid,
                authorization=v2_auth,
                expected_owner=OWNER,
                expected_repository=REPO,
                expected_base_ref=BASE_REF,
                expected_branch=BRANCH,
                expected_run=RUN_ID,
                commit_message='ci: tampered publish attempt',
                pr_body='body',
                now=now,
            )
            raise AssertionError('tampered OIDC workflow must never publish')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.PRIVILEGE_ESCALATION, err.category
        assert calls == {'sign': 0, 'push': 0, 'pr': 0}

        # 6. Cross-channel & mismatched metadata rejections (fail closed for unsupported peers).
        rec_meta_bytes = rec_meta_path.read_bytes()
        rec_patch_bytes = rec_patch_path.read_bytes()
        # Normal ProposalHandoffStager rejects review_only pair.
        try:
            WP.ProposalHandoffStager(staging_dir, assignment=assignment, enabled=True).stage_pair(
                rec_meta_bytes, rec_patch_bytes
            )
            raise AssertionError('ProposalHandoffStager must reject review_only pair')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category

        # ReviewOnlyHandoffStager rejects normal 'proposed' pair.
        safe_patch, safe_tree = stage_and_diff(work, {'.github/workflows/ci.yml': SAFE_UPDATED_WORKFLOW})
        proposal_dir2 = tmp / 'private-proposals-2'
        forge2 = make_forge(
            bare,
            base_oid,
            proposal_opt_in=opt_in,
            proposal_dir=proposal_dir2,
            handoff={'enabled': True, 'staging_dir': str(staging_dir)},
            attempt='2',
        )
        safe_public = forge2.propose_workflow(
            {'action': 'propose-workflow', 'parent': base_oid, 'tree': safe_tree, 'length': len(safe_patch)},
            safe_patch,
        )
        assert safe_public['status'] == 'proposed'
        safe_priv_bytes, safe_patch_bytes, _ = WP.ProposalStore(proposal_dir2).load_raw(safe_public['proposal_id'])
        try:
            WP.ReviewOnlyHandoffStager(staging_dir, assignment=assignment, enabled=True).stage_pair(
                safe_priv_bytes, safe_patch_bytes
            )
            raise AssertionError('ReviewOnlyHandoffStager must reject proposed pair')
        except WP.PublisherRefusal as err:
            assert err.category == WP.FailureCategory.INVALID_PROPOSAL, err.category

        # Mismatched attempt, base, extra findings key in reviews -> rejected.
        for mutate, expected_cat in [
            (lambda m: m.update({'attempt': '3'}), WP.FailureCategory.ATTEMPT_MISMATCH),
            (lambda m: m.update({'base': '0' * 40}), WP.FailureCategory.BASE_DRIFT),
            (lambda m: m['reviews'][0].update({'findings': ['raw secret']}), WP.FailureCategory.INVALID_PROPOSAL),
            (lambda m: m.update({'reviews': [{'path': '.github/workflows/deploy.yml', 'passed': True, 'checked_dimensions': ['oidc']}]}), WP.FailureCategory.INVALID_PROPOSAL),
        ]:
            bad = json.loads(rec_meta_bytes.decode('utf-8'))
            mutate(bad)
            try:
                WP.validate_review_only_pair(
                    json.dumps(bad, sort_keys=True).encode('utf-8'),
                    rec_patch_bytes,
                    assignment=assignment,
                )
                raise AssertionError(f'expected {expected_cat}')
            except WP.PublisherRefusal as err:
                assert err.category == expected_cat, (err.category, expected_cat)

        # 7. Hard rejections preserved: mixed unapproved path, new OIDC workflow, symlink, unsupported req field.
        mixed_patch, mixed_tree = stage_and_diff(
            work,
            {'.github/workflows/deploy.yml': oidc_updated, 'README.md': 'unapproved\n'},
        )
        try:
            forge2.propose_workflow(
                {'action': 'propose-workflow', 'parent': base_oid, 'tree': mixed_tree, 'length': len(mixed_patch)},
                mixed_patch,
            )
            raise AssertionError('mixed paths must remain hard-rejected')
        except JG.Refused as err:
            assert err.code == 'mixed_paths', err.code

        mode_patch, mode_tree = stage_and_diff(
            work,
            {'.github/workflows/deploy.yml': oidc_updated},
            modes={'.github/workflows/deploy.yml': 0o755},
        )
        try:
            forge2.propose_workflow(
                {'action': 'propose-workflow', 'parent': base_oid, 'tree': mode_tree, 'length': len(mode_patch)},
                mode_patch,
            )
            raise AssertionError('mode change on OIDC workflow must remain hard-rejected')
        except JG.Refused as err:
            assert err.code == 'unsafe_diff', err.code

        try:
            forge2.propose_workflow(
                {
                    'action': 'propose-workflow',
                    'parent': base_oid,
                    'tree': cand_tree,
                    'length': len(patch_bytes),
                    'force_review_only': True,
                },
                patch_bytes,
            )
            raise AssertionError('unsupported peer request field must fail closed')
        except JG.Refused:
            pass


if __name__ == '__main__':
    test_phase1_and_ordinary_worker_denials()
    test_workflow_safety_review_blocks_privilege_changes()
    test_phase2_trusted_publisher_and_recovery()
    test_golden_v2_fixture_matches_python_validator()
    test_private_handoff_retention_teardown_collection_and_negative_cases()
    test_order_up_402_public_contract_and_size_boundaries()
    test_oidc_deployment_workflow_review_only_retention_and_isolation()
    print('test-workflow-proposals.py: all tests passed')
