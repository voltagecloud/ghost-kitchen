"""A deny-only Sandbox boots without write or data credentials (synthetic values only).

voltage/paseo-public-workspaces.md, Decision 4 step 1: an agent that non-owners
can wake gets no GitHub token, no via or 1Password credentials, no SSH signing
key and no Depot cache, and refuses a profile that carries any of them.
"""
import importlib.util
import json
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('agent_profile', Path(__file__).with_name('profile.py'))
profile = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profile)
spec = importlib.util.spec_from_file_location('agent_checkpoint', Path(__file__).with_name('checkpoint.py'))
checkpoint = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checkpoint)

OWNER = 'a' * 64
ARN = 'arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/alice/deny-only-profile-AbCdEf'
DENY_ONLY = {
    'version': 1, 'developer': 'alice', 'owner_pubkey': OWNER, 'deny_only': True,
    'git': {'name': 'Alice Fixture', 'email': 'alice@example.invalid'},
    'models': {'anthropic_api_key': 'synthetic-anthropic'},
}
FULL_ONLY = {
    'github': {'login': 'alice', 'token': 'synthetic-github'},
    'via': {'profile': '[providers.f]\ntype="f"\n[services.f]\nprovider="f"\n', 'op_token': 'synthetic-op'},
}
ENV = {'BUZZ_DENY_ONLY': '1', 'BUZZ_DEVELOPER_ID': 'alice', 'BUZZ_DEVELOPER_PROFILE_ARN': ARN,
       'BUZZ_ACP_AGENT_OWNER': OWNER}


class DenyOnlyTests(unittest.TestCase):
    def test_read_restricts_the_profile_arn_before_invoking_aws(self):
        result = {'ARN': ARN, 'SecretString': json.dumps(DENY_ONLY), 'VersionId': 'v1'}
        with patch.dict(os.environ, ENV, clear=True), patch.object(profile, 'command', return_value=json.dumps(result)) as call:
            self.assertEqual(profile.verified_profile(), (DENY_ONLY, 'v1'))
            call.assert_called_once()
            self.assertIn(ARN, call.call_args.args)
            call.reset_mock()
            for arn in (ARN.replace('/alice/', '/bob/'), ARN.replace('deny-only-', ''),
                        ARN.replace('deny-only-', 'routed-')):
                with self.subTest(arn=arn), self.assertRaises(profile.Refused):
                    os.environ['BUZZ_DEVELOPER_PROFILE_ARN'] = arn
                    profile.verified_profile()
            call.assert_not_called()
            self.assertRaises(profile.Refused, profile.secret_region, ARN, 'alice', True)
        with patch.dict(os.environ, {}, clear=True):
            self.assertRaises(profile.Refused, profile.secret_region, ARN, 'alice')
            self.assertRaises(profile.Refused, profile.secret_region, ARN, 'alice', True)

    def boot(self, stored):
        written = []
        with patch.dict(os.environ, ENV, clear=True), \
                patch.object(profile, 'write_file', lambda path, value: written.append(path.name)), \
                patch.object(profile, 'aws', return_value={'SecretString': json.dumps(stored), 'ARN': ARN,
                                                           'VersionId': 'v1'}), \
                patch.object(profile, 'command') as command:
            env = profile.bootstrap(gemini=False)
            return env, sorted(written), command

    def test_boot_writes_no_credential_file_and_configures_no_signing(self):
        env, files, command = self.boot(DENY_ONLY)
        self.assertEqual(files, ['profile.json'])
        self.assertNotIn('BUZZ_GIT_SIGNING_KEY', env)
        self.assertNotIn('BUZZ_GIT_IDENTITY', env)
        self.assertEqual(env['ANTHROPIC_API_KEY'], 'synthetic-anthropic')
        command.assert_not_called()

    def test_harness_receives_an_explicit_flag_and_keeps_the_checkpoint_marker(self):
        with patch.dict(os.environ, ENV, clear=True), \
                patch.object(sys, 'argv', ['profile', 'run', '--', '--lazy-pool']), \
                patch.object(profile, 'apply_tool_isolation'), patch.object(profile, 'restore_checkpoint'), \
                patch.object(profile, 'bootstrap', return_value=ENV.copy()), patch.object(os, 'umask'), \
                patch.object(profile, 'install_sandbox_instructions'), patch.object(profile, 'install_skills'), \
                patch.object(os, 'execvpe') as run:
            profile.main()
            _, args, env = run.call_args.args
            self.assertEqual(args[2:], ['--deny-only', '--lazy-pool'])
            self.assertEqual(env['BUZZ_DENY_ONLY'], '1')

    def test_a_profile_with_any_write_or_data_credential_is_refused(self):
        cases = [dict(DENY_ONLY, github=FULL_ONLY['github']), dict(DENY_ONLY, via=FULL_ONLY['via']),
                 dict(DENY_ONLY, git=dict(DENY_ONLY['git'], ssh_signing_key='-----BEGIN OPENSSH PRIVATE KEY-----\nx\n-----END OPENSSH PRIVATE KEY-----\n')),
                 dict(DENY_ONLY, deny_only=False)]
        full = {k: v for k, v in DENY_ONLY.items() if k != 'deny_only'}
        cases.append(dict(full, **FULL_ONLY))
        for case in cases:
            with self.subTest(fields=sorted(case)), self.assertRaises(profile.Refused):
                self.boot(case)

    def test_the_full_profile_path_still_refuses_a_deny_only_profile(self):
        self.assertRaises(profile.Refused, profile.validate, DENY_ONLY)


GENERATION = '0123456789abcdef0123456789abcdef'
ARCHIVE = '6f9619ff-8b86-d011-b42d-00cf4fc964ff.tar.gz'
STORAGE = {'BUZZ_CHECKPOINT_BUCKET': 'agent-checkpoints', 'BUZZ_MANAGED_AGENT_START_NONCE': GENERATION}


class Reached(Exception):
    pass


class DenyOnlyCheckpointTests(unittest.TestCase):
    """A deny-only session uses only `<developer>/deny-only/` (synthetic values)."""

    def env(self, prefix, deny_only):
        env = dict(STORAGE, BUZZ_CHECKPOINT_PREFIX=prefix)
        if deny_only:
            env['BUZZ_DENY_ONLY'] = '1'
        return patch.dict(os.environ, env, clear=True)

    def restores(self, prefix, deny_only, key):
        # Validation passes when the first S3 call is reached.
        with self.env(prefix, deny_only), patch.object(checkpoint, 'run', side_effect=Reached):
            try:
                checkpoint.recover(key, Path('/nonexistent'))
            except Reached:
                return True
            except ValueError:
                return False
        raise AssertionError('recover returned without reading the checkpoint')

    def test_a_deny_only_session_saves_only_under_its_own_prefix(self):
        with self.env('alice/deny-only/', True):
            self.assertEqual(checkpoint.storage(), ('agent-checkpoints', f'alice/deny-only/{GENERATION}/'))
        with self.env('alice/', True), self.assertRaises(ValueError):
            checkpoint.storage()
        with self.env('alice/', False):
            self.assertEqual(checkpoint.storage(), ('agent-checkpoints', f'alice/{GENERATION}/'))

    def test_a_thread_restores_its_own_earlier_deny_only_checkpoint_and_nothing_else(self):
        deny_key = f'alice/deny-only/{GENERATION}/{ARCHIVE}'
        full_key = f'alice/{GENERATION}/{ARCHIVE}'
        self.assertTrue(self.restores('alice/deny-only/', True, deny_key))
        self.assertTrue(self.restores('alice/deny-only/', True, f'alice/deny-only/{GENERATION}/quarantine/{ARCHIVE}'))
        self.assertFalse(self.restores('alice/deny-only/', True, full_key))
        self.assertTrue(self.restores('alice/', False, full_key))
        self.assertFalse(self.restores('alice/', False, deny_key))


if __name__ == '__main__':
    # The packaged-tool loop passes the image name; this test needs only the source.
    unittest.main(argv=sys.argv[:1])
