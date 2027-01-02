"""Offline test for tool-isolation.py and the profile.py Codex settings. Synthetic only."""
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

HERE = Path(__file__).parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class GitHubAccount(unittest.TestCase):
    def test_only_named_grants_require_path_and_disable_redirects(self):
        account = load('account', 'account.py')
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            file = home / '.config/buzz-agent/github-token'
            file.parent.mkdir(parents=True)
            env = dict(HOME=directory, PATH='/usr/bin:/bin', GIT_CONFIG_NOSYSTEM='1',
                       BUZZ_GIT_IDENTITY='user', BUZZ_GIT_NAME='Fixture',
                       BUZZ_GIT_EMAIL='fixture@example.invalid', BUZZ_GIT_SIGNING_KEY='fixture')
            with patch.dict(os.environ, env, clear=True), patch.object(account.buzz_env, 'provider_home', return_value=home):
                for raw, named in [(None, False), ('default-fixture', False),
                                   (json.dumps({'example-org': 'named-fixture'}), True),
                                   (json.dumps({'': 'default-fixture'}), False)]:
                    if raw:
                        file.write_text(raw)
                    account.initialize()
                    for key, value in [('http.https://github.com.followRedirects', 'false'),
                                       ('credential.https://github.com.useHttpPath', 'true')]:
                        result = subprocess.run(['git', 'config', '--global', '--get', key],
                                                capture_output=True, text=True, check=False)
                        self.assertEqual(result.returncode, 0 if named else 1)
                        self.assertEqual(result.stdout.strip(), value if named else '')

                # Preserve order and duplicate values across repeated initialization.
                for key, original in [('http.https://github.com.followRedirects', ['initial']),
                                      ('http.https://github.com.followRedirects', ['false', 'true', 'initial']),
                                      ('credential.https://github.com.useHttpPath', ['true', 'false'])]:
                    for value in original:
                        account.run('git', 'config', '--global', '--add', key, value)
                    file.write_text(json.dumps({'example-org': 'named-fixture'}))
                    account.initialize()
                    account.initialize()
                    expected = 'false' if key.startswith('http.') else 'true'
                    self.assertEqual(account.run('git', 'config', '--global', '--get', key), expected)
                    file.write_text('default-fixture')
                    account.initialize()
                    self.assertEqual(account.run('git', 'config', '--global', '--get-all', key).splitlines(), original)
                    account.run('git', 'config', '--global', '--unset-all', key)


class ToolIsolation(unittest.TestCase):
    def setUp(self):
        self.mod = load('tool_isolation', 'tool-isolation.py')
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.env = {'HOME': self.dir.name, 'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}

    def test_isolated_review_stops_before_git_or_provider(self):
        review = load('agent_review', 'review.py')
        with patch.object(review.os.path, 'ismount', side_effect=lambda p: p == '/run/buzz-tools-observations'), \
                patch.dict(os.environ, {'HOME': self.dir.name}), \
                patch.object(review, 'run') as run:
            with self.assertRaisesRegex(review.Refused, 'independent review to Order Up'):
                review.main(['--base', 'origin/main', '--role', 'independent'])
            self.assertFalse((Path(self.dir.name) / '.config' / 'buzz-agent').exists())
            with self.assertRaisesRegex(review.Refused, 'independent review to Order Up'):
                review.review(None)
            run.assert_not_called()

    def test_managed_git_requires_the_pinned_controller_and_original_scope(self):
        profile = load('agent_profile', 'profile.py')
        owner = 'c' * 64
        run = '12345678-abcd-1234-abcd-123456789012'
        fields = f'v=1&kitchen=k&run={run}&session=s&attempt=1&projects=p&exp=2000000000'
        events = dict(BUZZ_JOB_EVENT_OWNER=owner,
                      BUZZ_JOB_EVENT_SCOPE=json.dumps(dict(project='p', kitchen='k', run=run, session='s', attempt='1')),
                      BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
                      BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', owner, fields, 'sig']))
        record = dict(developer='fixture', git={}, github={'token': 'fixture-value'}, models={'other': 'private'})
        policy = Path(self.dir.name) / 'pin.json'
        policy.write_text(json.dumps({'fixture': dict(controller=owner, projects={'p': dict(
            repository='org/project', base='main')})}))
        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}), \
                patch.object(profile.subprocess, 'Popen') as spawn:
            with patch.object(profile.os.path, 'ismount', return_value=False):
                profile.start_job_git(record, events, policy)
            profile.start_job_git(dict(record, developer='other'), events, policy)
            for invalid in [dict(events, BUZZ_JOB_EVENT_SOCKET='/other'),
                            dict(events, BUZZ_JOB_EVENT_OWNER='a'*64),
                            dict(events, BUZZ_JOB_EVENT_GRANT=json.dumps(['scope',owner,fields+'x','sig'])),
                            dict(events, BUZZ_JOB_EVENT_SCOPE=events['BUZZ_JOB_EVENT_SCOPE'].replace(run, run[::-1])),
                            dict(events, BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION='true')]:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, invalid, policy)
            spawn.assert_not_called()
            spawn.return_value.stdout.readline.return_value = b'ready\n'
            profile.start_job_git(record, events, policy)
            launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
            self.assertEqual(launch['repository'], 'org/project')
            self.assertEqual(launch['branch'], 'order-up/pa-12345678-12345678')
            self.assertIs(launch['allow_open_revision'], False)
            self.assertNotIn('publish_policy', launch)
            rules = dict(base='a' * 40, protected_paths=['AGENTS.md', 'scripts/'])
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(rules)}):
                profile.start_job_git(record, events, policy)
                settings = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertEqual(settings['publish_policy'], rules)
            self.assertNotIn('models', launch)
            self.assertNotIn('fixture-value', str(spawn.call_args))
            profile.start_job_git(record, dict(events, BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION='1'), policy)
            rev_launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
            self.assertIs(rev_launch['allow_open_revision'], True)
            pin = dict(number=31, branch='order-up/previous', head='b' * 40)
            pinned = dict(events, BUZZ_JOB_EVENT_REPOSITORY='org/project', BUZZ_JOB_EVENT_REVISION=json.dumps(pin))
            with self.assertRaises(profile.Refused):
                profile.start_job_git(record, pinned, policy)
            pinned['BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION'] = '1'
            with self.assertRaises(profile.Refused):
                profile.start_job_git(record, dict(pinned, BUZZ_JOB_EVENT_REPOSITORY='org/other'), policy)
            profile.start_job_git(record, pinned, policy)
            self.assertEqual(json.loads(spawn.return_value.stdin.write.call_args.args[0])['revision'], pin)
            self.assertNotIn('mirror_dir', rev_launch)
            self.assertNotIn('sources', launch)
            sources = {'tf': dict(repository='org/other', commit='b' * 40)}
            policy.write_text(json.dumps({'fixture': dict(controller=owner, projects={'p': dict(
                repository='org/project', base='main', sources=sources)})}))
            profile.start_job_git(record, events, policy)
            self.assertEqual(json.loads(spawn.return_value.stdin.write.call_args.args[0])['sources'], sources)
            # A request-time environment cannot add sources or change the assigned repository.
            with patch.dict(os.environ, {'BUZZ_JOB_SOURCES': json.dumps({'x': {}})}):
                profile.start_job_git(record, events, policy)
            self.assertEqual(json.loads(spawn.return_value.stdin.write.call_args.args[0])['sources'], sources)
            with patch.dict(os.environ, {'BUZZ_GIT_MIRROR_DIR': '/var/lib/buzz-git-mirror'}):
                profile.start_job_git(record, events, policy)
            mirror_launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
            self.assertEqual(mirror_launch['mirror_dir'], '/var/lib/buzz-git-mirror')

    def test_isolated_job_instructions_document_source_pr_import(self):
        profile = load('agent_profile', 'profile.py')
        home = Path(self.dir.name)
        claude = home / '.claude/CLAUDE.md'
        codex_home = home / '.codex'
        env = {'HOME': self.dir.name, 'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
               'CODEX_HOME': str(codex_home)}
        with patch.object(profile, 'CLAUDE_INSTRUCTIONS', claude), \
                patch.object(profile.os.path, 'ismount', side_effect=lambda p: p == '/run/buzz-observations'), \
                patch.object(profile.Path, 'is_file', return_value=True):
            profile.install_sandbox_instructions(env, primary=True)
        for target in (claude, codex_home / 'AGENTS.md'):
            text = target.read_text()
            self.assertIn('buzz-job-git source-pr NUMBER DIR [--expected-sha SHA]', text)
            self.assertIn('refs/source/merge-base', text)
            self.assertIn('without modifying the source PR', text)

    def test_tooling_is_opt_in_and_only_for_exact_signed_runs(self):
        profile = load('agent_profile', 'profile.py')
        owner = 'c' * 64
        # Synthetic IDs only. The private policy lists full run UUIDs, never a prefix.
        run_a = '11111111-aaaa-4111-8aaa-111111111111'
        run_b = '22222222-bbbb-4222-8bbb-222222222222'
        near = run_a[:8] + run_b[8:]
        record = dict(developer='fixture', git={}, github={'token': 'fixture-value'}, models={'other': 'private'})
        policy = Path(self.dir.name) / 'tooling.json'

        def events(run, project='p'):
            fields = f'v=1&kitchen=k&run={run}&session=s&attempt=1&projects={project}&exp=2000000000'
            return dict(BUZZ_JOB_EVENT_OWNER=owner,
                        BUZZ_JOB_EVENT_SCOPE=json.dumps(dict(project=project, kitchen='k', run=run, session='s', attempt='1')),
                        BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
                        BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', owner, fields, 'sig']))

        def write(projects, developer='fixture', controller=owner):
            policy.write_text(json.dumps({developer: dict(controller=controller, projects=projects)}))

        def tooling(run, **kw):
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, events(run, **kw), policy)
                spawn.assert_called_once()
                return json.loads(spawn.return_value.stdin.write.call_args.args[0]).get('tooling')

        project = dict(repository='org/project', base='main')
        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}):
            # Missing policy and an existing source-only policy keep tooling denied.
            write(dict(p=project))
            self.assertIsNone(tooling(run_a))
            write(dict(p=dict(project, sources={'tf': dict(repository='org/other', commit='b' * 40)})))
            self.assertIsNone(tooling(run_a))
            write(dict(p=dict(project, tooling={})))
            self.assertIsNone(tooling(run_a))
            allowed = dict(project, tooling={'terraform-helm': {'runs': [run_a, run_b]}})
            write(dict(p=allowed, q=project))
            # Exactly the two listed full run IDs.
            self.assertEqual(tooling(run_a), ['terraform-helm'])
            self.assertEqual(tooling(run_b), ['terraform-helm'])
            # Same prefix, another run, another project, an unlisted project: denied.
            self.assertIsNone(tooling(near))
            self.assertIsNone(tooling('33333333-cccc-4333-8ccc-333333333333'))
            self.assertIsNone(tooling(run_a, project='q'))
            # Environment claims from tools, branches and request arguments authorize nothing.
            with patch.dict(os.environ, {'BUZZ_JOB_TOOLING': 'terraform-helm', 'ORDER_UP_TOOLING': run_a,
                                         'BUZZ_JOB_EVENT_TOOLING': run_a}):
                self.assertIsNone(tooling(near))
            self.assertIsNone(tooling(near, project='p'))
            # Wrong developer or controller never reaches the provider.
            for bad in (dict(developer='other'), dict(controller='d' * 64)):
                write(dict(p=allowed), **bad)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    try:
                        profile.start_job_git(record, events(run_a), policy)
                    except profile.Refused:
                        pass
                    spawn.assert_not_called()
            # A malformed grant of authority fails closed instead of widening.
            for bad in ({'terraform-helm': {'runs': [run_a[:8]]}}, {'terraform-helm': {'runs': ['*']}},
                        {'terraform-helm': {'runs': [run_a.upper()]}}, {'terraform-helm': {'runs': []}},
                        {'terraform-helm': {'runs': run_a}}, {'terraform-helm': {'runs': [run_a], 'all': True}},
                        {'terraform-helm': True}, {'other': {'runs': [run_a]}}, []):
                write(dict(p=dict(project, tooling=bad)))
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, events(run_a), policy)
                    spawn.assert_not_called()

    def test_workflow_draft_stays_disabled_until_trusted_integration(self):
        profile = load('agent_profile', 'profile.py')
        controller = 'c' * 64
        dev_owner = 'a' * 64
        run = '12345678-abcd-1234-abcd-123456789012'
        now = int(__import__('time').time())
        grant_exp = now + 3600
        fields = f'v=1&kitchen=k&run={run}&session=s&attempt=1&projects=p&exp={grant_exp}'
        events = dict(BUZZ_JOB_EVENT_OWNER=controller,
                      BUZZ_JOB_EVENT_SCOPE=json.dumps(dict(project='p', kitchen='k', run=run, session='s', attempt='1')),
                      BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
                      BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', controller, fields, 'sig']))
        record = dict(developer='fixture', owner_pubkey=dev_owner, git={},
                      github={'token': 'fixture-value'}, models={'other': 'private'})
        policy = Path(self.dir.name) / 'workflow-disabled-pin.json'
        base_project = dict(repository='org/project', base='main')
        publish_policy = dict(base='d' * 40, protected_paths=['.github/', 'AGENTS.md'])
        candidate_scope = dict(
            repository='org/project', base_ref='main', base='d' * 40,
            path='.github/workflows/ci.yml', content_sha256='e' * 64,
            run=run, branch='order-up/pa-12345678-12345678',
            owner=dev_owner, expires=now + 1800, merge_mode='human_manual',
        )

        def write_policy(project_entry):
            policy.write_text(json.dumps({'fixture': dict(controller=controller, projects={'p': project_entry})}))

        write_policy(base_project)
        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
                                        'ORDER_UP_PUBLISH_POLICY': json.dumps(publish_policy),
                                        'ORDER_UP_WORKFLOW_DRAFT': json.dumps(candidate_scope),
                                        'BUZZ_JOB_WORKFLOW_DRAFT': json.dumps(candidate_scope),
                                        'ORDER_UP_WORKFLOW_PROPOSAL': json.dumps({'enabled': True}),
                                        'BUZZ_JOB_WORKFLOW_PROPOSAL': json.dumps({'enabled': True})}):
            # Default project policy keeps both workflow_draft and workflow_proposal off
            # even when untrusted environment variables attempt to enable them.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('workflow_draft', launch)
                self.assertNotIn('workflow_proposal', launch)

            # Explicit disabled opt-in keeps both off on ordinary jobs.
            write_policy(dict(base_project, workflow_draft={'enabled': False},
                              workflow_proposal={'enabled': False}))
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('workflow_draft', launch)
                self.assertNotIn('workflow_proposal', launch)

            # Without trusted operator opt-in, a workflow draft event fails closed before spawning.
            wf_events = dict(events, BUZZ_JOB_EVENT_WORKFLOW_DRAFT=json.dumps(candidate_scope))
            for denied_project in (base_project, dict(base_project, workflow_draft={'enabled': False})):
                write_policy(denied_project)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, wf_events, policy)
                    spawn.assert_not_called()

            # Smuggling workflow_draft or workflow_proposal through ORDER_UP_PUBLISH_POLICY fails closed.
            write_policy(base_project)
            for smuggled in (
                dict(publish_policy, workflow_draft=candidate_scope),
                dict(publish_policy, workflow_proposal={'enabled': True}),
            ):
                with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(smuggled)}), \
                        patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, events, policy)
                    spawn.assert_not_called()

    def test_workflow_draft_default_deny_and_ordinary_jobs(self):
        profile = load('agent_profile', 'profile.py')
        controller = 'c' * 64
        dev_owner = 'a' * 64
        run = '12345678-abcd-1234-abcd-123456789012'
        now = int(__import__('time').time())
        grant_exp = now + 3600
        fields = f'v=1&kitchen=k&run={run}&session=s&attempt=1&projects=p&exp={grant_exp}'
        events = dict(BUZZ_JOB_EVENT_OWNER=controller,
                      BUZZ_JOB_EVENT_SCOPE=json.dumps(dict(project='p', kitchen='k', run=run, session='s', attempt='1')),
                      BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
                      BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', controller, fields, 'sig']))
        record = dict(developer='fixture', owner_pubkey=dev_owner, git={},
                      github={'token': 'fixture-value'}, models={'other': 'private'})
        policy = Path(self.dir.name) / 'workflow-pin.json'
        base_project = dict(repository='org/project', base='main')
        publish_policy = dict(base='d' * 40, protected_paths=['.github/', 'AGENTS.md'])
        valid_scope = dict(
            repository='org/project', base_ref='main', base='d' * 40,
            path='.github/workflows/ci.yml', content_sha256='e' * 64,
            run=run, branch='order-up/pa-12345678-12345678',
            owner=dev_owner, expires=now + 1800, merge_mode='human_manual',
        )

        def write_policy(project_entry):
            policy.write_text(json.dumps({'fixture': dict(controller=controller, projects={'p': project_entry})}))

        write_policy(base_project)
        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
                                        'ORDER_UP_PUBLISH_POLICY': json.dumps(publish_policy),
                                        'ORDER_UP_WORKFLOW_DRAFT': json.dumps(valid_scope),
                                        'BUZZ_JOB_WORKFLOW_DRAFT': json.dumps(valid_scope)}):
            # Ordinary job without opt-in: untrusted env vars confer no authority.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('workflow_draft', launch)
                self.assertNotIn('workflow_proposal', launch)
            # Ordinary job WITH operator opt-in alone: still ordinary, no workflow_draft enabled.
            for opt_in in ({'enabled': True}, {'enabled': False},
                           {'enabled': True, 'paths': ['.github/workflows/ci.yml']}):
                write_policy(dict(base_project, workflow_draft=opt_in))
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    spawn.return_value.stdout.readline.return_value = b'ready\n'
                    profile.start_job_git(record, events, policy)
                    launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                    self.assertNotIn('workflow_draft', launch)
            # Smuggling workflow_draft or workflow_proposal via ORDER_UP_PUBLISH_POLICY fails closed.
            for smuggled in (
                dict(publish_policy, workflow_draft=valid_scope),
                dict(publish_policy, workflow_proposal={'enabled': True}),
            ):
                with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(smuggled)}), \
                        patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, events, policy)
                    spawn.assert_not_called()
            # Malformed operator opt-in fails closed even on ordinary jobs.
            for bad_opt in (True, False, {}, {'enabled': 'true'}, {'enabled': 1},
                            {'enabled': True, 'extra': 1}, {'enabled': True, 'paths': []},
                            {'enabled': True, 'paths': ['../escape.yml']},
                            {'enabled': True, 'paths': ['.github/workflows/sub/ci.yml']},
                            {'enabled': False, 'paths': ['bad']}):
                write_policy(dict(base_project, workflow_draft=bad_opt))
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, events, policy)
                    spawn.assert_not_called()
            # Verified event without operator opt-in (absent, disabled, or path not allowed) fails closed.
            wf_events = dict(events, BUZZ_JOB_EVENT_WORKFLOW_DRAFT=json.dumps(valid_scope))
            for denied_proj in (base_project,
                                dict(base_project, workflow_draft={'enabled': False}),
                                dict(base_project, workflow_draft={'enabled': True, 'paths': ['.github/workflows/other.yml']})):
                write_policy(denied_proj)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, wf_events, policy)
                    spawn.assert_not_called()
            # Valid operator opt-in + verified v1 event forwards normalized workflow_draft.
            write_policy(dict(base_project, workflow_draft={'enabled': True, 'paths': ['.github/workflows/ci.yml']}))
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, wf_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertEqual(launch['workflow_draft']['path'], '.github/workflows/ci.yml')
                self.assertEqual(launch['workflow_draft']['owner'], dev_owner)
            # Malformed workflow-draft event payloads (including `{}`) fail closed without spawning.
            for bad_event in ('{}', 'not-json', '[]', json.dumps({'path': '.github/workflows/ci.yml'})):
                bad_wf_events = dict(events, BUZZ_JOB_EVENT_WORKFLOW_DRAFT=bad_event)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, bad_wf_events, policy)
                    spawn.assert_not_called()
            # v2 event is refused on the worker-side launcher (requires external trusted publisher).
            v2_events = dict(events, BUZZ_JOB_EVENT_WORKFLOW_DRAFT=json.dumps({
                'version': 2, 'purpose': 'buzz:workflow-draft:v2', 'draft_only': True,
            }))
            with patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaisesRegex(profile.Refused, 'external trusted publisher'):
                    profile.start_job_git(record, v2_events, policy)
                spawn.assert_not_called()

    def test_workflow_proposal_only_launch_and_isolation(self):
        profile = load('agent_profile', 'profile.py')
        controller = 'c' * 64
        dev_owner = 'a' * 64
        agent_pk = 'b' * 64
        channel_id = '11111111-2222-3333-4444-555555555555'
        thread_root = 'd' * 64
        run = 'd37c716d-e5dc-4178-8bb1-1cddaaa3e383'
        branch = f'order-up/pa-{run[:8]}-{run[:8]}'
        base_oid = '47e023a88d035bd9bf4f27ce70b028a05bcb6451'
        now = int(__import__('time').time())
        scope = dict(project='ghost-kitchen', kitchen='kitchen-1', run=run, session='s1', attempt='a1')
        grant_exp = now + 3600
        fields = f'v=1&kitchen=kitchen-1&run={run}&session=s1&attempt=a1&projects=ghost-kitchen&exp={grant_exp}'
        ordinary_events = dict(
            BUZZ_JOB_EVENT_OWNER=controller,
            BUZZ_JOB_EVENT_SCOPE=json.dumps(scope),
            BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
            BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', controller, fields, 'sig']),
        )
        valid_proposal = dict(
            developer='fixture',
            owner=dev_owner,
            agent=agent_pk,
            channel_id=channel_id,
            thread_root=thread_root,
            scope=scope,
            repository='voltagecloud/ghost-kitchen',
            branch=branch,
            base=base_oid,
            paths=['.github/workflows/ci.yml', 'ci/tests/smoke.py'],
            expires_at=now + 1800,
        )
        # Direct HTTP ingest proposal-only events (no Nostr grant synthesized).
        proposal_events = dict(
            BUZZ_JOB_EVENT_SCOPE=json.dumps(scope),
            BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
            BUZZ_JOB_EVENT_INGEST_URL='http://order-up-server.buzz-paseo.svc.cluster.local:8741/api/v1/job-events',
            BUZZ_JOB_EVENT_INGEST_TOKEN_FILE='/run/buzz-job-ingest/token',
            BUZZ_JOB_EVENT_REPOSITORY='voltagecloud/ghost-kitchen',
            BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL=json.dumps(valid_proposal),
        )
        record = dict(
            developer='fixture', owner_pubkey=dev_owner,
            git={'name': 'Agent', 'email': 'agent@example.invalid', 'ssh_signing_key': 'ssh-ed25519 AAAAC3...'},
            github={'token': 'ghs_fixture_token'},
            via={'op_token': 'op_secret', 'profile': 'via-profile'},
            models={},
        )
        policy = Path(self.dir.name) / 'workflow-proposal-pin.json'
        opt_in = {
            'enabled': True,
            'approved_workflows': ['.github/workflows/ci.yml', '.github/workflows/release.yml'],
            'approved_ci_tests': ['ci/tests/smoke.py'],
        }
        base_project = dict(
            repository='voltagecloud/ghost-kitchen',
            base='main',
            sources={'ref': {'repository': 'org/other', 'commit': 'e' * 40}},
            tooling={'terraform-helm': {'runs': [run]}},
        )

        def write_policy(project_entry):
            policy.write_text(json.dumps({'fixture': dict(controller=controller, projects={'ghost-kitchen': project_entry})}))

        write_policy(dict(base_project, workflow_proposal=opt_in))

        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}, clear=False):
            # 1. Ordinary job on an opted-in project MUST NOT receive workflow_proposal settings.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, ordinary_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('workflow_proposal', launch)
                self.assertNotIn('workflow_proposal_only', launch)

            # 2. Positive #402-shaped direct HTTP ingest launch succeeds in strict proposal-only mode
            # with NO signing identity, NO publish_policy, NO sources, NO tooling, and exact per-job paths.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, proposal_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertTrue(launch['workflow_proposal_only'])
                self.assertNotIn('identity', launch)
                self.assertNotIn('publish_policy', launch)
                self.assertNotIn('sources', launch)
                self.assertNotIn('tooling', launch)
                self.assertFalse(launch['allow_open_revision'])
                self.assertFalse(launch['read_only'])
                self.assertEqual(launch['workflow_proposal']['base'], base_oid)
                self.assertEqual(launch['workflow_proposal']['paths'], ['.github/workflows/ci.yml', 'ci/tests/smoke.py'])
                self.assertEqual(launch['workflow_proposal']['approved_workflows'], ['.github/workflows/ci.yml'])
                self.assertEqual(launch['workflow_proposal']['approved_ci_tests'], ['ci/tests/smoke.py'])

            # 3. Missing direct HTTP ingest mount fails closed explicitly.
            with patch.object(profile.os.path, 'ismount', side_effect=lambda p: p != '/run/buzz-job-ingest'), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, proposal_events, policy)
                spawn.assert_not_called()

            # 4. Missing/disabled opt-in or unauthorized path/repo/project fails closed.
            for denied_proj in (
                base_project,
                dict(base_project, workflow_proposal={'enabled': False}),
                dict(base_project, workflow_proposal={'enabled': True, 'approved_workflows': ['.github/workflows/other.yml']}),
            ):
                write_policy(denied_proj)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, proposal_events, policy)
                    spawn.assert_not_called()

            # 5. Expired, malformed, changed base/paths, wrong repo, or mixed modes fail closed.
            write_policy(dict(base_project, workflow_proposal=opt_in))
            for bad_payload in (
                '{}',
                'not-json',
                json.dumps(dict(valid_proposal, expires_at=now)),
                json.dumps(dict(valid_proposal, base='UPPER' + '0' * 35)),
                json.dumps(dict(valid_proposal, paths=['.github/workflows/ci.yml', 'README.md'])),
                json.dumps(dict(valid_proposal, repository='other/repo')),
                json.dumps(dict(valid_proposal, extra=1)),
            ):
                bad_ev = dict(proposal_events, BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL=bad_payload)
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, bad_ev, policy)
                    spawn.assert_not_called()

            # 6. Opt-in private handoff: disabled by default, fails closed when staging storage
            #    is unmounted/missing/non-private or attempt is non-decimal, and stays off on ordinary jobs.
            staging_dir = Path(self.dir.name) / 'handoff-staging'
            staging_dir.mkdir(mode=0o700)
            os.chmod(staging_dir, 0o700)
            handoff_opt_in = dict(opt_in, handoff={'enabled': True, 'staging_dir': str(staging_dir)})
            write_policy(dict(base_project, workflow_proposal=handoff_opt_in))

            # Ordinary job on a handoff-enabled project MUST remain completely unchanged.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, ordinary_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('workflow_proposal', launch)
                self.assertNotIn('workflow_proposal_only', launch)
                self.assertNotIn('attempt', launch)

            # Non-decimal attempt ("attempt-1") fails closed when handoff is enabled.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, proposal_events, policy)
                spawn.assert_not_called()

            # Decimal attempt ("2") with mounted private 0700 staging dir succeeds and wires handoff!
            dec_scope = dict(scope, attempt='2')
            dec_proposal = dict(valid_proposal, scope=dec_scope)
            dec_events = dict(
                proposal_events,
                BUZZ_JOB_EVENT_SCOPE=json.dumps(dec_scope),
                BUZZ_JOB_EVENT_WORKFLOW_PROPOSAL=json.dumps(dec_proposal),
            )
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, dec_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertEqual(launch['attempt'], '2')
                self.assertEqual(
                    launch['workflow_proposal']['handoff'],
                    {'enabled': True, 'staging_dir': str(staging_dir)},
                )

            # Unmounted staging dir fails closed when handoff is enabled.
            with patch.object(profile.os.path, 'ismount', side_effect=lambda p: p != str(staging_dir)), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, dec_events, policy)
                spawn.assert_not_called()

            # Non-private staging dir (0755) fails closed when handoff is enabled.
            os.chmod(staging_dir, 0o755)
            try:
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, dec_events, policy)
                    spawn.assert_not_called()
            finally:
                os.chmod(staging_dir, 0o700)

            for mixed_key, mixed_val in (
                ('BUZZ_JOB_EVENT_READ_ONLY', '1'),
                ('BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION', '1'),
                ('BUZZ_JOB_EVENT_REVISION', json.dumps({'number': 311, 'branch': branch, 'head': base_oid})),
                ('BUZZ_JOB_EVENT_PARENT_PR', json.dumps({'number': 280, 'expected_sha': base_oid})),
                ('BUZZ_JOB_EVENT_WORKFLOW_DRAFT', '{}'),
            ):
                mixed_ev = dict(proposal_events)
                mixed_ev[mixed_key] = mixed_val
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, mixed_ev, policy)
                    spawn.assert_not_called()

            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps({'base': base_oid, 'protected_paths': ['.github/']})}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, proposal_events, policy)
                spawn.assert_not_called()

            # 6. bootstrap() for proposal-only writes NO reusable credentials (only profile.json)
            # and does NOT configure commit signing or Lific.
            cred_dir = Path(self.dir.name) / 'proposal-creds'
            cred_dir.mkdir()
            with patch.object(profile, 'verified_profile', return_value=(record, 'ver-1')), \
                    patch.object(profile.buzz_env, 'credential_dir', return_value=cred_dir), \
                    patch.object(profile, 'configure_models', side_effect=lambda p, e, g, sign=True, **kw: (self.assertFalse(sign), e)[1]), \
                    patch.object(profile, 'start_job_git') as mock_job_git:
                env_out = profile.bootstrap(gemini=False, job_events=proposal_events)
                mock_job_git.assert_called_once_with(record, proposal_events)
                self.assertEqual(sorted(p.name for p in cred_dir.iterdir()), ['profile.json'])
                self.assertNotIn('BUZZ_GIT_SIGNING_KEY', env_out)
                self.assertNotIn(profile.LIFIC_CONFIG_VARIABLE, env_out)

    def test_parent_pr_opt_in_and_fail_closed(self):
        profile = load('agent_profile', 'profile.py')
        owner = 'd' * 64
        run = '7ef97d08-d2d5-4106-a84a-1441aa47e98a'
        sha = '0123456789abcdef0123456789abcdef01234567'
        fields = f'v=1&kitchen=k&run={run}&session=s&attempt=1&projects=p&exp=2000000000'
        events = dict(BUZZ_JOB_EVENT_OWNER=owner,
                      BUZZ_JOB_EVENT_SCOPE=json.dumps(dict(project='p', kitchen='k', run=run, session='s', attempt='1')),
                      BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
                      BUZZ_JOB_EVENT_GRANT=json.dumps(['scope', owner, fields, 'sig']),
                      BUZZ_JOB_EVENT_REPOSITORY='org/project')
        parent_pin = dict(number=101, expected_sha=sha)
        parent_events = dict(events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps(parent_pin))
        valid_policy = dict(base='a' * 40, protected_paths=['AGENTS.md', 'scripts/'])
        record = dict(developer='fixture', git={}, github={'token': 'fixture-value'}, models={'other': 'private'})
        policy = Path(self.dir.name) / 'parent-pr-pin.json'
        base_project = dict(repository='org/project', base='main')
        policy.write_text(json.dumps({'fixture': dict(controller=owner, projects={'p': base_project})}))

        with patch.object(profile.os.path, 'ismount', return_value=True), \
                patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
                                        'ORDER_UP_PARENT_PR': json.dumps(parent_pin)}):
            # Untrusted worker env vars cannot enable parent_pr on ordinary jobs,
            # and ordinary jobs still work without ORDER_UP_PUBLISH_POLICY.
            with patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertNotIn('parent_pr', launch)
                self.assertNotIn('publish_policy', launch)

            # Disabled by default: fails closed with no silent fallback to default.
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(valid_policy)}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaisesRegex(profile.Refused, 'disabled for this project'):
                    profile.start_job_git(record, parent_events, policy)
                spawn.assert_not_called()

            # Non-bool allow_parent_pr fails closed even for ordinary jobs.
            policy.write_text(json.dumps({'fixture': dict(controller=owner, projects={
                'p': dict(base_project, allow_parent_pr='yes')})}))
            with patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, events, policy)
                spawn.assert_not_called()

            # Enabled opt-in still fails closed when ORDER_UP_PUBLISH_POLICY is missing, null, empty, or malformed.
            policy.write_text(json.dumps({'fixture': dict(controller=owner, projects={
                'p': dict(base_project, allow_parent_pr=True, allow_open_revision=True)})}))
            with patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaisesRegex(profile.Refused, 'requires a valid publish policy'):
                    profile.start_job_git(record, parent_events, policy)
                spawn.assert_not_called()

            child_branch = f'order-up/pa-{run[:8]}-{run[:8]}'
            for bad_raw in (
                '',
                'null',
                '{}',
                '{not-json',
                '[]',
                json.dumps({'protected_paths': ['AGENTS.md']}),
                json.dumps({'base': None, 'protected_paths': ['AGENTS.md']}),
                json.dumps({'base': 'main', 'protected_paths': ['AGENTS.md']}),
                json.dumps({'base': 'A' * 40, 'protected_paths': ['AGENTS.md']}),
                json.dumps({'base': 'a' * 39, 'protected_paths': ['AGENTS.md']}),
                json.dumps({'base': 'a' * 40}),
                json.dumps({'base': 'a' * 40, 'protected_paths': None}),
                json.dumps({'base': 'a' * 40, 'protected_paths': []}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['']}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['///']}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['/scripts']}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['a\0b']}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['AGENTS.md'],
                            'repair': {'number': 101, 'branch': child_branch, 'head': sha}}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['AGENTS.md'],
                            'repair': {'number': 502, 'branch': 'order-up/pa-other-other', 'head': sha}}),
                json.dumps({'base': 'a' * 40, 'protected_paths': ['AGENTS.md'],
                            'repair': {'number': 0, 'branch': child_branch, 'head': sha}}),
            ):
                with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': bad_raw}), \
                        patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, parent_events, policy)
                    spawn.assert_not_called()

            # Malformed ORDER_UP_PUBLISH_POLICY also fails closed on ordinary jobs before spawning.
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps({'base': 'a' * 40, 'protected_paths': []})}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, events, policy)
                spawn.assert_not_called()

            # Enabled opt-in with valid publish_policy: launches with parent_pr, publish_policy,
            # and forces allow_open_revision=False.
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(valid_policy)}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, parent_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertEqual(launch['parent_pr'], parent_pin)
                self.assertEqual(launch['publish_policy'], valid_policy)
                self.assertIs(launch['allow_open_revision'], False)

            # Enabled opt-in with valid stacked draft repair policy launches cleanly.
            repair_policy = dict(valid_policy, repair=dict(number=502, branch=child_branch, head='c' * 40))
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(repair_policy)}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                spawn.return_value.stdout.readline.return_value = b'ready\n'
                profile.start_job_git(record, parent_events, policy)
                launch = json.loads(spawn.return_value.stdin.write.call_args.args[0])
                self.assertEqual(launch['publish_policy'], repair_policy)

            # Smuggling parent_pr via ORDER_UP_PUBLISH_POLICY fails closed.
            smuggled = dict(base='a' * 40, protected_paths=['AGENTS.md'], parent_pr=parent_pin)
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(smuggled)}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, events, policy)
                spawn.assert_not_called()

            # Mismatched repo, open revision, revision pin, or malformed parent_pr fail closed.
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': json.dumps(valid_policy)}):
                for invalid in (
                    dict(parent_events, BUZZ_JOB_EVENT_REPOSITORY='org/other'),
                    {k: v for k, v in parent_events.items() if k != 'BUZZ_JOB_EVENT_REPOSITORY'},
                    dict(parent_events, BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION='1'),
                    dict(parent_events, BUZZ_JOB_EVENT_REVISION=json.dumps({'number': 1, 'branch': 'order-up/x', 'head': sha})),
                    dict(events, BUZZ_JOB_EVENT_PARENT_PR='{not-json'),
                    dict(events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps({'number': 101, 'expected_sha': sha, 'ref': 'feat/x'})),
                    dict(events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps({'number': 101, 'expected_sha': sha.upper()})),
                    dict(events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps({'number': 0, 'expected_sha': sha})),
                    dict(events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps({'number': True, 'expected_sha': sha})),
                ):
                    with patch.object(profile.subprocess, 'Popen') as spawn:
                        with self.assertRaises(profile.Refused):
                            profile.start_job_git(record, invalid, policy)
                        spawn.assert_not_called()

    def test_profile_start_job_git_read_only_review_scope(self):
        import io
        import time
        from unittest.mock import patch
        profile = load('agent_profile', 'profile.py')
        controller = 'a' * 64
        run_id = 'd73e186b-1111-2222-3333-444444444444'
        sha = 'fdba639bda96b0c1437da623a25c7f5eba4db8b9'
        scope = dict(kitchen='k', run=run_id, session='s', attempt='1', project='frontend-turbo')
        fields = (f'v=1&kitchen=k&run={run_id}&session=s&attempt=1&projects=frontend-turbo'
                  f'&exp={int(time.time()) + 120}')
        grant = json.dumps(['scope', controller, fields, 'sig'])
        events = dict(
            BUZZ_JOB_EVENT_SOCKET='/run/buzz-job/private/events.sock',
            BUZZ_JOB_EVENT_OWNER=controller,
            BUZZ_JOB_EVENT_GRANT=grant,
            BUZZ_JOB_EVENT_SCOPE=json.dumps(scope),
            BUZZ_JOB_EVENT_REPOSITORY='voltagecloud/frontend-turbo',
            BUZZ_JOB_EVENT_READ_ONLY='1',
        )
        review_pin = {'number': 2928, 'expected_sha': sha}
        pinned_events = dict(events, BUZZ_JOB_EVENT_REVIEW_PR=json.dumps(review_pin))
        record = dict(
            developer='dev',
            git={'name': 'A', 'email': 'a@b', 'ssh_signing_key': 'secret-signing-key'},
            github={'token': 'ro-github-token'},
        )
        policy = Path(self.dir.name) / 'job-repositories-ro.json'
        # Even if the project policy enables allow_open_revision, read_only forces it False.
        policy.write_text(json.dumps({
            'dev': {
                'controller': controller,
                'projects': {
                    'frontend-turbo': {
                        'repository': 'voltagecloud/frontend-turbo',
                        'base': 'main',
                        'allow_open_revision': True,
                    },
                },
            },
        }))

        def spawn_recorder():
            sent = []

            class Child:
                def __init__(self, argv, **kw):
                    self.stdin = io.BytesIO()
                    self.stdin.close = lambda: sent.append(json.loads(self.stdin.getvalue()))
                    self.stdout = io.BytesIO(b'ready\n')
                    self.kill = lambda: None
                    self.wait = lambda: 0

            return Child, sent

        with patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}, clear=True), \
                patch.object(profile.os.path, 'ismount',
                             side_effect=lambda p: p in ('/run/buzz-observations', '/run/buzz-job')):
            Child, sent = spawn_recorder()
            with patch.object(profile.subprocess, 'Popen', side_effect=Child):
                profile.start_job_git(record, pinned_events, policy)
            self.assertEqual(len(sent), 1)
            self.assertIs(sent[0]['read_only'], True)
            self.assertIs(sent[0]['allow_open_revision'], False)
            self.assertEqual(sent[0]['review_pr'], review_pin)
            self.assertNotIn('identity', sent[0])

            # Invalid read_only flags, missing/wrong repo, write leases, or malformed review_pr fail closed.
            for invalid in (
                dict(events, BUZZ_JOB_EVENT_READ_ONLY='true'),
                dict(events, BUZZ_JOB_EVENT_READ_ONLY='0'),
                dict(pinned_events, BUZZ_JOB_EVENT_REPOSITORY='voltagecloud/other'),
                {k: v for k, v in pinned_events.items() if k != 'BUZZ_JOB_EVENT_REPOSITORY'},
                dict(pinned_events, BUZZ_JOB_EVENT_ALLOW_OPEN_REVISION='1'),
                dict(pinned_events, BUZZ_JOB_EVENT_REVISION=json.dumps({'number': 1, 'branch': 'order-up/x', 'head': sha})),
                dict(pinned_events, BUZZ_JOB_EVENT_PARENT_PR=json.dumps({'number': 1, 'expected_sha': sha})),
                dict(events, BUZZ_JOB_EVENT_REVIEW_PR='{not-json'),
                dict(events, BUZZ_JOB_EVENT_REVIEW_PR=json.dumps({'number': 2928, 'expected_sha': sha, 'ref': 'x'})),
                dict(events, BUZZ_JOB_EVENT_REVIEW_PR=json.dumps({'number': 2928, 'expected_sha': sha.upper()})),
                dict(events, BUZZ_JOB_EVENT_REVIEW_PR=json.dumps({'number': 0, 'expected_sha': sha})),
                {k: v for k, v in pinned_events.items() if k != 'BUZZ_JOB_EVENT_READ_ONLY'},
            ):
                with patch.object(profile.subprocess, 'Popen') as spawn:
                    with self.assertRaises(profile.Refused):
                        profile.start_job_git(record, invalid, policy)
                    spawn.assert_not_called()

            # Read-only review jobs also reject ORDER_UP_PUBLISH_POLICY.
            with patch.dict(os.environ, {'ORDER_UP_PUBLISH_POLICY': '{}'}), \
                    patch.object(profile.subprocess, 'Popen') as spawn:
                with self.assertRaises(profile.Refused):
                    profile.start_job_git(record, pinned_events, policy)
                spawn.assert_not_called()

            # Read-only instructions omit checkout/publish guidance.
            ro_home = Path(self.dir.name) / 'ro-home'
            claude = ro_home / '.claude/CLAUDE.md'
            codex_home = ro_home / '.codex'
            ro_env = {
                'HOME': str(ro_home),
                'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
                'CODEX_HOME': str(codex_home),
            }
            with patch.object(profile, 'CLAUDE_INSTRUCTIONS', claude), \
                    patch.object(profile.Path, 'is_file', return_value=True):
                profile.install_sandbox_instructions(ro_env, primary=True, read_only=True)
            for target_file in (claude, codex_home / 'AGENTS.md'):
                text = target_file.read_text()
                self.assertIn('read-only review sandbox', text)
                self.assertIn('buzz-job-git source-pr', text)
                self.assertNotIn('buzz-job-git publish', text)

    def settings(self):
        return json.loads((Path(self.dir.name) / '.claude/settings.json').read_text())

    def test_isolated_profile_keeps_only_the_pod_bridge_forward(self):
        profile = load('agent_profile', 'profile.py')
        models = {'models': {'anthropic_api_key': 'synthetic-provider-value'}}
        for socket_path in (self.env['BUZZ_TOOLS_SOCKET'], '/custom/tools.sock'):
            for sign in (True, False):
                with self.subTest(socket_path=socket_path, sign=sign), patch.object(profile, 'command'):
                    env = dict(self.env, BUZZ_TOOLS_SOCKET=socket_path,
                               BUZZ_ACP_MCP_FORWARD_ENV='BUZZ_TOOLS_SOCKET',
                               AWS_REGION='synthetic-region', KUBERNETES_SERVICE_HOST='example.invalid')
                    configured = profile.configure_models(models, env, None, sign=sign)
                    self.assertEqual(configured['BUZZ_TOOLS_SOCKET'], socket_path)
                    self.assertEqual(configured['BUZZ_ACP_MCP_FORWARD_ENV'], 'BUZZ_TOOLS_SOCKET')
                    self.assertEqual(configured['ANTHROPIC_API_KEY'], 'synthetic-provider-value')

    def test_isolated_profile_preserves_workspace_umask_and_separates_credentials(self):
        profile = load('agent_profile', 'profile.py')
        buzz_env = load('buzz_env', 'buzz_env.py')
        self.assertEqual(buzz_env.credential_dir({'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}),
                         Path('/home/agent-provider/.config/buzz-agent'))
        self.assertEqual(buzz_env.credential_dir({}), Path('/home/agent/.config/buzz-agent'))
        self.assertEqual(buzz_env.workspace_umask({'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}), 0o002)
        self.assertEqual(buzz_env.workspace_umask({}), 0o022)
        # Private writes are idempotent across restarts and restore caller umask (002).
        root = Path(self.dir.name)
        cred = root / '.config/buzz-agent/github-token'
        previous = os.umask(0o002)
        try:
            buzz_env.write_private_file(cred, 'token-v1', root=root, env={})
            buzz_env.write_private_file(cred, 'token-v2', root=root, env={})
            self.assertEqual(cred.read_text(), 'token-v2')
            self.assertEqual(cred.stat().st_mode & 0o777, 0o600)
            self.assertEqual(cred.parent.stat().st_mode & 0o777, 0o700)
            after = os.umask(0o002)
            self.assertEqual(after, 0o002)
        finally:
            os.umask(previous)
        # Symlink target or ancestor is refused without following.
        link = root / '.config/buzz-agent/symlink-token'
        link.symlink_to(root / 'outside')
        with self.assertRaises(ValueError):
            buzz_env.write_private_file(link, 'nope', root=root, env={})

    def test_profile_main_restores_group_writable_umask_before_exec(self):
        profile = load('agent_profile', 'profile.py')
        observed_umasks = []

        def fake_execvpe(_file, _args, _env):
            current = os.umask(0o022)
            os.umask(current)
            observed_umasks.append(current)

        previous = os.umask(0o077)
        try:
            with patch.dict(os.environ, {'HOME': self.dir.name, 'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'},
                            clear=True), \
                    patch('sys.argv', ['profile', 'run']), \
                    patch.object(profile, 'bootstrap', side_effect=lambda **kw: os.environ.copy()), \
                    patch.object(profile, 'restore_checkpoint'), patch.object(profile, 'install_cluster_access'), \
                    patch.object(profile, 'install_skills'), patch.object(profile, 'install_sandbox_instructions'), \
                    patch('os.execvpe', side_effect=fake_execvpe):
                profile.main()
            self.assertEqual(observed_umasks, [0o002])
            self.assertIn('Read', self.settings()['permissions']['deny'])
        finally:
            os.umask(previous)

    def test_claude_runner_check_rejects_cli_and_env_command_overrides(self):
        profile = load('agent_profile', 'profile.py')
        account = Path(self.dir.name) / 'claude-account'
        account.mkdir(mode=0o700)
        good_profile = {'models': {}}
        base_env = {'CLAUDE_CONFIG_DIR': str(account), 'BUZZ_ACP_AGENT_COMMAND': 'claude-agent-acp', 'PATH': os.environ['PATH']}
        with patch.object(profile, 'CLAUDE_ACCOUNT_PATH', str(account)):
            for cmd, args, extra in [
                ('/tmp/evil/claude-agent-acp', [], {}),
                ('claude-agent-acp', ['--agent-command=/tmp/evil'], {}),
                ('claude-agent-acp', ['--agent-args', '--evil'], {}),
                ('claude-agent-acp', [], {'BUZZ_ACP_AGENT_ARGS': '--evil'}),
                ('claude-agent-acp', [], {'BUZZ_ACP_LAUNCH_PREFIX': '["/bin/sh"]'}),
            ]:
                with self.assertRaises(profile.Refused):
                    profile.claude_runner_check(good_profile, {**base_env, **extra},
                                                command_name=cmd, arguments=args)

    def test_local_profile_keeps_model_and_pod_identity_forwarding(self):
        profile = load('agent_profile', 'profile.py')
        models = {'models': {'anthropic_api_key': 'synthetic-provider-value'}}
        env = {'AWS_REGION': 'synthetic-region', 'KUBERNETES_SERVICE_HOST': 'example.invalid'}
        configured = profile.configure_models(models, env, None, sign=False)
        self.assertEqual(set(configured['BUZZ_ACP_MCP_FORWARD_ENV'].split(',')),
                         {'ANTHROPIC_API_KEY', 'AWS_REGION', 'KUBERNETES_SERVICE_HOST'})

    def test_not_isolated_changes_nothing(self):
        self.assertIsNone(self.mod.apply({'HOME': self.dir.name}))
        self.assertFalse((Path(self.dir.name) / '.claude').exists())

    def test_denies_native_file_and_shell_tools(self):
        path = self.mod.apply(self.env)
        deny = self.settings()['permissions']['deny']
        for tool in ('Read', 'Write', 'Edit', 'Glob', 'Grep', 'NotebookEdit', 'Bash', 'EnterWorktree', 'ExitWorktree'):
            self.assertIn(tool, deny)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)

    def test_bash_shim_is_an_explicit_opt_in(self):
        self.mod.apply({**self.env, 'BUZZ_TOOLS_CLAUDE_BASH': 'shim'})
        deny = self.settings()['permissions']['deny']
        self.assertNotIn('Bash', deny)
        self.assertIn('Read', deny)
        self.assertIn('EnterWorktree', deny)

    def test_merges_existing_settings_and_is_idempotent(self):
        path = Path(self.dir.name) / '.claude/settings.json'
        path.parent.mkdir()
        path.write_text(json.dumps({'model': 'x', 'permissions': {'deny': ['WebFetch'], 'allow': ['Read(*)', 'Bash(ls)']}}))
        self.mod.apply(self.env)
        self.mod.apply(self.env)
        data = self.settings()
        self.assertEqual(data['model'], 'x')
        self.assertEqual(data['permissions']['deny'].count('Read'), 1)
        self.assertIn('WebFetch', data['permissions']['deny'])
        self.assertEqual(data['permissions']['allow'], [])

    def test_unreadable_settings_are_replaced_not_trusted(self):
        path = Path(self.dir.name) / '.claude/settings.json'
        path.parent.mkdir()
        path.write_text('not json')
        self.mod.apply(self.env)
        self.assertIn('Read', self.settings()['permissions']['deny'])

    def test_claude_config_dir_wins(self):
        account = Path(self.dir.name) / 'account'
        self.mod.apply({**self.env, 'CLAUDE_CONFIG_DIR': str(account)})
        self.assertTrue((account / 'settings.json').exists())

    def test_non_isolated_session_restores_persistent_claude_account_settings(self):
        account = Path(self.dir.name) / 'claude-account'
        account.mkdir(mode=0o700)
        settings = account / 'settings.json'
        settings.write_text(json.dumps({
            'model': 'sonnet',
            'permissions': {'deny': ['WebFetch'], 'allow': ['Read(*)', 'Bash(ls)']},
        }))
        isolated_env = {'CLAUDE_CONFIG_DIR': str(account), 'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}
        # Isolated launch adds native tool deny rules and hides matching allow rules.
        self.mod.apply(isolated_env)
        self.mod.apply(isolated_env)
        mid = json.loads(settings.read_text())
        self.assertIn('Read', mid['permissions']['deny'])
        self.assertIn('WebFetch', mid['permissions']['deny'])
        self.assertEqual(mid['permissions']['allow'], [])
        # Subsequent non-isolated interactive launch restores prior settings without dropping WebFetch.
        self.mod.apply({'CLAUDE_CONFIG_DIR': str(account)})
        restored = json.loads(settings.read_text())
        self.assertEqual(restored['model'], 'sonnet')
        self.assertEqual(restored['permissions']['deny'], ['WebFetch'])
        self.assertEqual(restored['permissions']['allow'], ['Read(*)', 'Bash(ls)'])
        self.assertFalse((account / self.mod.STATE_FILENAME).exists())


class CodexSettings(unittest.TestCase):
    def test_codex_config_disables_builtin_tools_only_when_isolated(self):
        profile = load('agent_profile', 'profile.py')
        plain = profile.codex_config({})
        self.assertEqual(
            plain,
            'cli_auth_credentials_store = "file"\n\n[analytics]\nenabled = false\n\n[feedback]\nenabled = false\n',
        )
        isolated = profile.codex_config({'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'})
        for key in ('shell_tool = false', 'unified_exec = false', 'apply_patch_freeform = false',
                    'inherit = "none"', 'cli_auth_credentials_store = "file"'):
            self.assertIn(key, isolated)

    def test_private_mount_root_is_accepted_by_the_credential_directory_check(self):
        profile = load('agent_profile', 'profile.py')
        self.assertTrue(hasattr(profile, 'is_provider_private_mount'))
        self.assertFalse(profile.is_provider_private_mount(Path('/home/agent')))

    def test_isolated_gemini_uses_provider_home(self):
        import base64
        from unittest.mock import patch
        profile = load('agent_profile', 'profile.py')
        buzz_gemini = load('buzz_gemini', 'buzz_gemini.py')
        self.assertEqual(buzz_gemini.runtime_env({})['HOME'], '/home/agent')
        self.assertEqual(
            buzz_gemini.runtime_env({'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'})['HOME'],
            '/home/agent-provider',
        )
        # Bundled Playwright and walkthrough caches are pinned even when unset or spoofed,
        # while credentials and proxy/loader overrides stay filtered out.
        for raw_env in (
            {},
            {
                'PLAYWRIGHT_BROWSERS_PATH': '/tmp/spoofed-browsers',
                'WALKTHROUGH_CACHE': '/tmp/spoofed-walkthrough',
                'OPENAI_API_KEY': 'synthetic-secret',
                'HTTPS_PROXY': 'http://spoof.invalid:8080',
                'LD_PRELOAD': '/tmp/evil.so',
            },
        ):
            filtered = buzz_gemini.runtime_env(raw_env)
            self.assertEqual(filtered['PLAYWRIGHT_BROWSERS_PATH'], '/opt/playwright-browsers')
            self.assertEqual(filtered['WALKTHROUGH_CACHE'], '/opt/walkthrough-video')
            for forbidden in ('OPENAI_API_KEY', 'HTTPS_PROXY', 'LD_PRELOAD'):
                self.assertNotIn(forbidden, filtered)
        encoded = base64.b64encode(json.dumps({
            'token': {'access_token': 'synthetic'},
            'id_token_email': 'dev@voltage.cloud',
            'auth_method': 'consumer',
        }).encode()).decode()
        with tempfile.TemporaryDirectory() as tmp:
            provider = Path(tmp)
            seen = {}

            def fake_run(cmd, *, env, **kwargs):
                seen['cmd'] = cmd
                seen['env'] = env
                return subprocess.CompletedProcess(cmd, 0, 'Signed in as dev@voltage.cloud (Google OAuth).\n', '')

            with patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}), \
                 patch.object(profile.buzz_env, 'PROVIDER_HOME', provider), \
                 patch.dict(sys.modules, {'buzz_gemini': buzz_gemini}), \
                 patch.object(profile.subprocess, 'run', side_effect=fake_run):
                profile.configure_gemini(encoded)
            token_file = provider / '.gemini/antigravity-cli/antigravity-oauth-token'
            self.assertTrue(token_file.is_file())
            self.assertEqual(token_file.stat().st_mode & 0o777, 0o600)
            self.assertEqual(seen['env']['HOME'], str(provider))

    def test_isolated_grok_uses_provider_home_and_validates_credentials(self):
        import base64
        from unittest.mock import patch
        profile = load('agent_profile', 'profile.py')
        buzz_grok = load('buzz_grok', 'buzz_grok.py')

        # runtime_env switches HOME/GROK_HOME under BUZZ_TOOLS_SOCKET, forwards only XAI_API_KEY,
        # and scrubs unrelated credentials and proxy/loader overrides.
        plain_env = buzz_grok.runtime_env({'XAI_API_KEY': 'xai-synthetic'})
        self.assertEqual(plain_env['HOME'], '/home/agent')
        self.assertEqual(plain_env['GROK_HOME'], '/home/agent/.grok')
        self.assertEqual(plain_env['XAI_API_KEY'], 'xai-synthetic')

        iso_env = buzz_grok.runtime_env({
            'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
            'XAI_API_KEY': 'xai-synthetic',
            'OPENAI_API_KEY': 'sk-must-drop',
            'HTTPS_PROXY': 'http://spoof.invalid:8080',
            'LD_PRELOAD': '/tmp/evil.so',
            'GROK_HOME': '/tmp/spoof-grok',
        })
        self.assertEqual(iso_env['HOME'], '/home/agent-provider')
        self.assertEqual(iso_env['GROK_HOME'], '/home/agent-provider/.grok')
        self.assertEqual(iso_env['XAI_API_KEY'], 'xai-synthetic')
        self.assertEqual(iso_env['DISABLE_TELEMETRY'], '1')
        self.assertEqual(iso_env['DISABLE_ERROR_REPORTING'], '1')
        self.assertEqual(iso_env['GROK_TELEMETRY_ENABLED'], 'false')
        self.assertEqual(iso_env['GROK_TELEMETRY_TRACE_UPLOAD'], 'false')
        self.assertEqual(iso_env['GROK_TELEMETRY_MIXPANEL_ENABLED'], 'false')
        self.assertEqual(iso_env['GROK_DISABLE_EXPERIMENTS'], '1')
        for forbidden in ('OPENAI_API_KEY', 'HTTPS_PROXY', 'LD_PRELOAD'):
            self.assertNotIn(forbidden, iso_env)
        self.assertNotIn('XAI_API_KEY', buzz_grok.runtime_env({}))

        # grok_sign_in enforces 6144-byte raw / 8192-byte canonical base64, UTF-8, and non-whitespace tokens.
        valid_json = json.dumps({'https://auth.x.ai::u': {'key': 'xai-tok', 'email': 'dev@voltage.cloud'}})
        encoded = base64.b64encode(valid_json.encode()).decode('ascii')
        self.assertEqual(profile.grok_sign_in(encoded), valid_json)
        for bad in (
            '',
            'not-base64!!!',
            base64.b64encode(b'{}').decode('ascii'),
            base64.b64encode(b'{"access_token": "   "}').decode('ascii'),
            base64.b64encode(valid_json.encode('utf-16')).decode('ascii'),
            base64.b64encode(json.dumps({'access_token': 'x' * 6200}).encode()).decode('ascii'),
            encoded + '\n',
        ):
            with self.assertRaises(profile.Refused):
                profile.grok_sign_in(bad)

        # configure_grok writes 0600 auth.json under provider_home()/.grok.
        with tempfile.TemporaryDirectory() as tmp:
            provider = Path(tmp)
            with patch.dict(os.environ, {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}), \
                 patch.object(profile.buzz_env, 'PROVIDER_HOME', provider):
                profile.configure_grok(encoded)
            auth_file = provider / '.grok/auth.json'
            self.assertTrue(auth_file.is_file())
            self.assertEqual(auth_file.stat().st_mode & 0o777, 0o600)
            self.assertEqual(auth_file.read_text(), valid_json)

        # INHERITED_MODEL_VARIABLES includes XAI_API_KEY, GROK_API_KEY, GROK_TOKEN and bootstrap refuses them.
        stub_profile = lambda: {
            'version': 1, 'developer': 'dev', 'owner_pubkey': 'a' * 64,
            'git': {'name': 'Dev', 'email': 'dev@voltage.cloud', 'ssh_signing_key': 'k'},
            'github': {'login': 'dev', 'token': 'ghp_x'},
            'via': {'op_token': 'ops_x', 'profile': 'version = 1\n'},
            'models': {'xai_api_key': 'xai-profile-key'},
        }
        for var in ('XAI_API_KEY', 'GROK_API_KEY', 'GROK_TOKEN'):
            self.assertIn(var, profile.INHERITED_MODEL_VARIABLES)
            with patch.dict(os.environ, {var: 'leaked-secret'}, clear=False), \
                 patch.object(profile, 'verified_profile', return_value=(stub_profile(), 'v1')):
                with self.assertRaises(profile.Refused):
                    profile.bootstrap(gemini=False, grok=True)

        # bootstrap refuses BUZZ_ROUTED_GROK_LOGIN on non-Grok launches, and clears profile['models'] on Grok launches.
        with patch.dict(os.environ, {'BUZZ_ROUTED_GROK_LOGIN': encoded}, clear=False):
            with self.assertRaises(profile.Refused):
                profile.bootstrap(gemini=False, grok=False)

        with tempfile.TemporaryDirectory() as tmp:
            provider = Path(tmp)
            with patch.dict(os.environ, {
                'BUZZ_ROUTED_GROK_LOGIN': encoded,
                'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock',
            }, clear=False), \
                 patch.object(profile.buzz_env, 'PROVIDER_HOME', provider), \
                 patch.object(profile, 'verified_profile', return_value=(stub_profile(), 'v1')), \
                 patch.object(profile, 'depot', return_value=None), \
                 patch.object(profile, 'command'):
                env_out = profile.bootstrap(gemini=False, grok=True)
            self.assertNotIn('XAI_API_KEY', env_out)
            auth_file = provider / '.grok/auth.json'
            self.assertTrue(auth_file.is_file())
            self.assertEqual(auth_file.stat().st_mode & 0o777, 0o600)
            self.assertEqual(auth_file.read_text(), valid_json)

        # Unrouted configure_models exports xai_api_key as XAI_API_KEY and clears any stale auth.json.
        with tempfile.TemporaryDirectory() as tmp:
            provider = Path(tmp)
            stale_auth = provider / '.grok/auth.json'
            stale_auth.parent.mkdir(parents=True, exist_ok=True)
            stale_auth.write_text(valid_json)
            model_env = {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}
            with patch.object(profile.buzz_env, 'PROVIDER_HOME', provider):
                profile.configure_models({'models': {'xai_api_key': 'xai-dev-key'}}, model_env, None, sign=False)
            self.assertEqual(model_env['XAI_API_KEY'], 'xai-dev-key')
            self.assertFalse(stale_auth.exists())

        # Symlinked .grok directory is never traversed when clearing stale auth.json.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / 'outside'
            outside.mkdir()
            victim = outside / 'auth.json'
            victim.write_text('keep-me')
            provider = root / 'provider'
            provider.mkdir()
            (provider / '.grok').symlink_to(outside)
            model_env = {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}
            with patch.object(profile.buzz_env, 'PROVIDER_HOME', provider):
                profile.configure_models({'models': {'xai_api_key': 'xai-dev-key'}}, model_env, None, sign=False)
            self.assertTrue(victim.exists())

        # codex_config disables analytics and feedback telemetry in both plain and isolated modes.
        for cfg_text in (profile.codex_config({}), profile.codex_config({'BUZZ_TOOLS_SOCKET': '/run/sock'})):
            self.assertIn('[analytics]\nenabled = false', cfg_text)
            self.assertIn('[feedback]\nenabled = false', cfg_text)

        # work action refuses BUZZ_ROUTED_GROK_LOGIN.
        with patch.dict(os.environ, {'BUZZ_ROUTED_GROK_LOGIN': encoded}, clear=False), \
             patch.object(sys, 'argv', ['profile', 'work']):
            with self.assertRaises(profile.Refused):
                profile.main()


class JobEnvironment(unittest.TestCase):
    socket = {'BUZZ_JOB_EVENT_SOCKET': '/fixture/events.sock'}
    settings = dict(socket, BUZZ_JOB_EVENT_OWNER='', BUZZ_JOB_EVENT_GRANT='grant', BUZZ_JOB_EVENT_SCOPE='scope')

    @staticmethod
    def events(env):
        return {key: value for key, value in env.items() if key.startswith('BUZZ_JOB_EVENT_')}

    def test_entrypoint_keeps_job_settings_out_of_setup_commands(self):
        with tempfile.TemporaryDirectory() as directory:
            script = (HERE / 'entrypoint.sh').read_text().replace('/usr/local/bin/', directory + '/')
            for helper in ('tool-isolation', 'account', 'checkpoint', 'cache', 'profile'):
                probe = Path(directory) / ('buzz-agent-' + helper)
                probe.write_text(f'#!{sys.executable}\n' + """
import json, os
with open('calls', 'a') as log:
    print(json.dumps([os.path.basename(__file__), {k: v for k, v in os.environ.items()
                                                  if k.startswith('BUZZ_JOB_EVENT_')}]), file=log)
""")
                probe.chmod(0o700)
            for extra, expected in [
                ({}, ['tool-isolation', 'account', 'checkpoint', 'cache']),
                ({'BUZZ_DEVELOPER_ID': 'test'}, ['profile']),
                ({'BUZZ_DEVELOPER_PROFILE_FILE': '/run/buzz-profile/profile.json'}, ['profile']),
            ]:
                env = dict(self.settings, PATH=os.environ['PATH'], BUZZ_TOOLS_SOCKET='tools',
                           BUZZ_CHECKPOINT_RESTORE_KEY='fixture', **extra)
                calls = Path(directory) / 'calls'
                calls.write_text('')
                subprocess.run(['bash', '-c', script], cwd=directory, env=env, check=True, timeout=10)
                self.assertEqual([json.loads(line) for line in calls.read_text().splitlines()],
                                 [['buzz-agent-' + name, self.settings if name == expected[-1] else {}]
                                  for name in expected])

    def test_profile_strips_job_settings_before_in_process_tool_isolation(self):
        profile = load('agent_profile', 'profile.py')
        seen = []

        def fake_apply(env):
            seen.append(dict(env))

        with patch.dict(os.environ, self.settings | {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}, clear=True), \
                patch('sys.argv', ['profile', 'run']), \
                patch.object(profile, 'apply_tool_isolation', side_effect=fake_apply), \
                patch.object(profile, 'bootstrap', side_effect=lambda **kw: os.environ.copy()), \
                patch.object(profile, 'restore_checkpoint'), patch.object(profile, 'install_cluster_access'), \
                patch.object(profile, 'install_skills'), patch.object(profile, 'install_sandbox_instructions'), \
                patch('os.execvpe') as launch:
            profile.main()
            self.assertEqual(len(seen), 1)
            self.assertEqual(self.events(seen[0]), {})
            self.assertEqual(self.events(launch.call_args.args[-1]), self.settings)

    def test_profile_only_restores_authorization_for_the_harness(self):
        profile = load('agent_profile', 'profile.py')
        jobs = Mock()
        jobs.Job.return_value.repo = 'https://github.com/example-org/project'
        jobs.record.return_value = None
        jobs.Job.return_value.remaining.return_value = 60
        denied = {'BUZZ_DENY_ONLY': '1'}
        build = {'BUZZ_WORKER_JOB_REPO': 'fixture'}
        for action, extra, expected in [('run', {}, self.settings), ('run', denied, self.settings),
                                        ('work', {}, self.socket), ('work', build, self.socket),
                                        ('work', denied, {}), ('work', build | denied, {})]:
            with self.subTest(action=action, extra=extra), patch.dict(os.environ, self.settings | extra, clear=True), \
                    patch('sys.argv', ['profile', action]), patch.dict(sys.modules, buzz_job=jobs), \
                    patch.object(profile, 'bootstrap', side_effect=lambda **kw: os.environ.copy()), \
                    patch.object(profile, 'verified_profile', return_value=({'github': {'token': 'test'}}, '1')), \
                    patch.object(profile, 'restore_checkpoint'), patch.object(profile, 'install_cluster_access'), \
                    patch.object(profile, 'install_skills'), patch.object(profile, 'install_sandbox_instructions'), \
                    patch('os.execve') as direct, patch('os.execvpe') as cached:
                profile.main()
                self.assertEqual(self.events(os.environ), {})
                launch = direct if 'BUZZ_WORKER_JOB_REPO' in extra else cached
                self.assertEqual(self.events(launch.call_args.args[-1]), expected)
                if action == 'run':
                    self.assertEqual(self.events(profile.install_skills.call_args.args[0]), {})


class ProjectedProfileFile(unittest.TestCase):
    OWNER = 'a' * 64
    PROFILE = {
        'version': 1, 'developer': 'alice', 'owner_pubkey': OWNER,
        'git': {'name': 'Alice Fixture', 'email': 'alice@example.invalid',
                'ssh_signing_key': '-----BEGIN OPENSSH PRIVATE KEY-----\nc3ludGhldGljLWtleQ==\n-----END OPENSSH PRIVATE KEY-----\n'},
        'github': {'login': 'alice', 'token': 'synthetic-profile-github'},
        'via': {'profile': '[providers.f]\ntype="f"\n[services.f]\nprovider="f"\n', 'op_token': 'synthetic-op'},
        'models': {'anthropic_api_key': 'synthetic-anthropic'},
    }

    def setUp(self):
        self.profile = load('agent_profile', 'profile.py')
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.mount = Path(self.tmp.name).resolve() / 'buzz-profile'
        self.mount.mkdir(mode=0o700)
        self.base_env = {'BUZZ_DEVELOPER_ID': 'alice', 'BUZZ_ACP_AGENT_OWNER': self.OWNER}

    def write_secret(self, name, content, mode=0o400):
        path = self.mount / name
        path.write_text(content)
        path.chmod(mode)
        return path

    def test_loads_envelope_and_raw_profile_without_spawning_aws(self):
        envelope_path = self.write_secret('envelope.json', json.dumps({'profile': self.PROFILE, 'version_id': 'v42'}), 0o400)
        raw_path = self.write_secret('raw.json', json.dumps(self.PROFILE), 0o600)
        with patch.object(self.profile, 'PROFILE_MOUNT_DIR', self.mount), \
                patch.object(self.profile, 'aws', side_effect=AssertionError('aws must not be called')):
            with patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_FILE': str(envelope_path)}, clear=True):
                loaded, version = self.profile.verified_profile()
                self.assertEqual(loaded['developer'], 'alice')
                self.assertEqual(version, 'v42')
            with patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_FILE': str(raw_path),
                                         'BUZZ_DEVELOPER_PROFILE_VERSION': 'v99'}, clear=True):
                loaded, version = self.profile.verified_profile()
                self.assertEqual(loaded['developer'], 'alice')
                self.assertEqual(version, 'v99')

    def test_falls_back_to_aws_when_profile_file_unset(self):
        arn = 'arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/alice/profile-AbCdEf'
        with patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_ARN': arn}, clear=True), \
                patch.object(self.profile, 'aws', return_value={
                    'SecretString': json.dumps(self.PROFILE), 'ARN': arn, 'VersionId': 'aws-v1'
                }) as mock_aws:
            loaded, version = self.profile.verified_profile()
            mock_aws.assert_called_once()
            self.assertEqual(loaded['developer'], 'alice')
            self.assertEqual(version, 'aws-v1')

    def test_refuses_symlinks_outside_mount_broad_mode_oversize_untrusted_uid_and_mismatch(self):
        outside = Path(self.tmp.name).resolve() / 'outside.json'
        outside.write_text(json.dumps(self.PROFILE))
        outside.chmod(0o400)
        symlink_file = self.mount / 'link.json'
        symlink_file.symlink_to(outside)
        symlink_dir = self.mount / 'sub'
        symlink_dir.symlink_to(Path(self.tmp.name).resolve())
        broad_group = self.write_secret('group.json', json.dumps(self.PROFILE), 0o640)
        broad_other = self.write_secret('other.json', json.dumps(self.PROFILE), 0o604)
        oversized = self.write_secret('big.json', 'x' * (self.profile.MAX_BYTES + 1), 0o400)
        bad_envelope = self.write_secret('extra.json', json.dumps({'profile': self.PROFILE, 'extra': 1}), 0o400)
        valid = self.write_secret('valid.json', json.dumps(self.PROFILE), 0o400)

        with patch.object(self.profile, 'PROFILE_MOUNT_DIR', self.mount), \
                patch.object(self.profile, 'aws', side_effect=AssertionError('aws must not be called')):
            for bad_path in [
                '', str(outside), str(self.mount / '../outside.json'), str(self.mount),
                str(symlink_file), str(symlink_dir / 'outside.json'),
                str(broad_group), str(broad_other), str(oversized), str(bad_envelope),
                str(self.mount / 'missing.json'),
            ]:
                with self.subTest(bad_path=bad_path), \
                        patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_FILE': bad_path}, clear=True), \
                        self.assertRaises(self.profile.Refused):
                    self.profile.verified_profile()

            # Wrong owner / developer refused.
            with patch.dict(os.environ, {**self.base_env, 'BUZZ_ACP_AGENT_OWNER': 'b' * 64,
                                         'BUZZ_DEVELOPER_PROFILE_FILE': str(valid)}, clear=True), \
                    self.assertRaises(self.profile.Refused):
                self.profile.verified_profile()

            # Untrusted UID refused; UID 0 accepted.
            # The offline runner can itself be the tools user.
            untrusted = 10002 if os.getuid() != 10002 else 10003
            real_fstat = os.fstat

            def fake_fstat(uid):
                def _inner(fd):
                    st = real_fstat(fd)
                    return os.stat_result((st.st_mode, st.st_ino, st.st_dev, st.st_nlink,
                                           uid, st.st_gid, st.st_size, st.st_atime, st.st_mtime, st.st_ctime))
                return _inner

            with patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_FILE': str(valid)}, clear=True), \
                    patch.object(self.profile.os, 'fstat', side_effect=fake_fstat(untrusted)), \
                    self.assertRaises(self.profile.Refused):
                self.profile.verified_profile()
            with patch.dict(os.environ, {**self.base_env, 'BUZZ_DEVELOPER_PROFILE_FILE': str(valid)}, clear=True), \
                    patch.object(self.profile.os, 'fstat', side_effect=fake_fstat(0)):
                loaded, version = self.profile.verified_profile()
                self.assertEqual(loaded['developer'], 'alice')
                self.assertEqual(version, 'projected')


if __name__ == '__main__':
    unittest.main()
