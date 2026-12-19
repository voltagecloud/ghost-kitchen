"""Exercise the actual Codex worker bootstrap with synthetic workspace tokens."""
import importlib.util
import json
import os
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('profile', Path(__file__).with_name('profile.py'))
profile = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profile)

TOKEN = 'at-synthetic.Workspace-1'
RUNNER = {'BUZZ_CODEX_SUBSCRIPTION_RUNNER': '1', 'BUZZ_ROUTED_CODEX_TOKEN': TOKEN,
          'BUZZ_ACP_AGENT_COMMAND': 'codex-acp'}


class CodexWorker(unittest.TestCase):
    def test_launch(self):
        saved = {'models': {}, 'developer': 'test', 'git': {'name': 'a', 'email': 'a@b', 'ssh_signing_key': ''},
                 'github': {'token': ''}, 'via': {'op_token': '', 'profile': ''}}

        def verify():
            self.assertNotIn('BUZZ_ROUTED_CODEX_TOKEN', os.environ)
            self.assertNotIn('CODEX_ACCESS_TOKEN', os.environ)
            return saved, '1'

        with patch.dict(os.environ, RUNNER, clear=True), patch('sys.argv', ['profile', 'run']), \
                patch.object(profile, 'verified_profile', verify), patch.object(profile, 'write_file'), \
                patch.object(profile, 'depot', return_value=None), patch.object(profile, 'command') as helper, \
                patch.object(profile, 'install_cluster_access'), patch.object(profile, 'install_sandbox_instructions'), \
                patch.object(profile, 'install_skills'), patch('os.execvpe') as start:
            profile.main()
            env = start.call_args.args[-1]
            self.assertEqual(env['CODEX_ACCESS_TOKEN'], TOKEN)
            self.assertNotIn('BUZZ_ROUTED_CODEX_TOKEN', env)
            self.assertNotIn('CODEX_ACCESS_TOKEN', env['BUZZ_ACP_MCP_FORWARD_ENV'])
            self.assertEqual(saved['models'], {})

    def test_missing_mixed_or_overridden_launch(self):
        for extra in [{'BUZZ_CODEX_SUBSCRIPTION_RUNNER': ''}, {'BUZZ_ROUTED_CODEX_TOKEN': ''},
                      {'BUZZ_ROUTED_CODEX_TOKEN': 'sk-invalid'}, {'BUZZ_ACP_SHARING_MANAGER': 'x'},
                      {'BUZZ_ROUTED_GEMINI_LOGIN': 'x'}, {'BUZZ_ACP_LAUNCH_PREFIX': 'x'}]:
            with patch.dict(os.environ, {**RUNNER, **extra}, clear=True), self.assertRaises(profile.Refused):
                profile.codex_runner_token('codex-acp', [])
        for command, args in [('agy', []), ('codex-acp', ['--agent-command=other'])]:
            with patch.dict(os.environ, RUNNER, clear=True), self.assertRaises(profile.Refused):
                profile.codex_runner_token(command, args)
        for saved in [{'models': {'openai_api_key': 'synthetic'}}, {'models': {}, 'codex_login': {}}]:
            with patch.dict(os.environ, RUNNER, clear=True), \
                    patch.object(profile, 'verified_profile', return_value=(saved, '1')), self.assertRaises(profile.Refused):
                profile.bootstrap(gemini=False)


CLAUDE_TOKEN = 'sk-ant-oat01-synthetic_Setup-Token_123'
CLAUDE_RUNNER = {'BUZZ_CLAUDE_SUBSCRIPTION_RUNNER': '1', 'BUZZ_ROUTED_CLAUDE_TOKEN': CLAUDE_TOKEN,
                 'BUZZ_ACP_AGENT_COMMAND': 'claude-agent-acp'}


class ClaudeTokenWorker(unittest.TestCase):
    def test_launch_delivers_subscription_token_without_pvc(self):
        saved = {'models': {}, 'developer': 'test', 'git': {'name': 'a', 'email': 'a@b', 'ssh_signing_key': ''},
                 'github': {'token': ''}, 'via': {'op_token': '', 'profile': ''}}

        def verify():
            self.assertNotIn('BUZZ_ROUTED_CLAUDE_TOKEN', os.environ)
            self.assertNotIn('CLAUDE_CODE_OAUTH_TOKEN', os.environ)
            return saved, '1'

        with patch.dict(os.environ, CLAUDE_RUNNER, clear=True), patch('sys.argv', ['profile', 'run']), \
                patch.object(profile, 'verified_profile', verify), patch.object(profile, 'write_file'), \
                patch.object(profile, 'depot', return_value=None), patch.object(profile, 'command'), \
                patch.object(profile, 'install_cluster_access'), patch.object(profile, 'install_sandbox_instructions'), \
                patch.object(profile, 'install_skills'), patch.object(profile, 'apply_tool_isolation'), \
                patch('os.execvpe') as start:
            profile.main()
            env = start.call_args.args[-1]
            self.assertEqual(env['CLAUDE_CODE_OAUTH_TOKEN'], CLAUDE_TOKEN)
            self.assertNotIn('BUZZ_ROUTED_CLAUDE_TOKEN', env)
            self.assertNotIn('CLAUDE_CODE_OAUTH_TOKEN', env['BUZZ_ACP_MCP_FORWARD_ENV'])

    def test_refuses_api_key_or_mixed_provider(self):
        for extra in [{'BUZZ_CLAUDE_SUBSCRIPTION_RUNNER': ''},
                      {'BUZZ_ROUTED_CLAUDE_TOKEN': ''},
                      {'BUZZ_ROUTED_CLAUDE_TOKEN': 'sk-ant-api03-not-a-subscription'},
                      {'BUZZ_CODEX_SUBSCRIPTION_RUNNER': '1'},
                      {'BUZZ_ROUTED_GEMINI_LOGIN': 'x'},
                      {'ANTHROPIC_BASE_URL': 'https://evil.invalid'}]:
            with patch.dict(os.environ, {**CLAUDE_RUNNER, **extra}, clear=True), self.assertRaises(profile.Refused):
                profile.claude_runner_token('claude-agent-acp', [])
        for command, args in [('codex-acp', []), ('claude-agent-acp', ['--agent-command=other'])]:
            with patch.dict(os.environ, CLAUDE_RUNNER, clear=True), self.assertRaises(profile.Refused):
                profile.claude_runner_token(command, args)
        for saved in [{'models': {'anthropic_api_key': 'synthetic'}}, {'models': {}, 'codex_login': {}}]:
            with patch.dict(os.environ, CLAUDE_RUNNER, clear=True), \
                    patch.object(profile, 'verified_profile', return_value=(saved, '1')), self.assertRaises(profile.Refused):
                profile.bootstrap(gemini=False, claude_token=CLAUDE_TOKEN)


GRANT = {
    'url': 'https://codex-refresh.buzz-sandbox-manager.svc.cluster.local:8443/oauth/token',
    'ca_certificate': '-----BEGIN CERTIFICATE-----\nsynthetic-ca\n-----END CERTIFICATE-----\n',
    'refresh_token': 'wa_' + 'a' * 26 + '.' + 'b' * 32 + '.seed',
}
GRANT_RUNNER = {
    'BUZZ_CODEX_SUBSCRIPTION_RUNNER': '1',
    'BUZZ_ROUTED_CODEX_GRANT': json.dumps(GRANT),
    'BUZZ_ACP_AGENT_COMMAND': 'codex-acp',
}


class CodexGrantWorker(unittest.TestCase):
    def test_launch_delivers_broker_grant_through_configure_codex_login(self):
        saved = {'models': {}, 'developer': 'test', 'git': {'name': 'a', 'email': 'a@b', 'ssh_signing_key': ''},
                 'github': {'token': ''}, 'via': {'op_token': '', 'profile': ''}}

        def verify():
            self.assertNotIn('BUZZ_ROUTED_CODEX_GRANT', os.environ)
            self.assertNotIn('CODEX_ACCESS_TOKEN', os.environ)
            return saved, '1'

        def fake_configure(grant, env):
            self.assertEqual(grant, GRANT)
            env.update(
                CODEX_HOME='/home/agent/.codex',
                CODEX_CONFIG='{"cli_auth_credentials_store":"file"}',
                CODEX_REFRESH_TOKEN_URL_OVERRIDE=grant['url'],
                CODEX_CA_CERTIFICATE='/home/agent/.config/buzz-agent/codex-ca.pem',
            )

        with patch.dict(os.environ, GRANT_RUNNER, clear=True), patch('sys.argv', ['profile', 'run']), \
                patch.object(profile, 'verified_profile', verify), patch.object(profile, 'write_file'), \
                patch.object(profile, 'depot', return_value=None), patch.object(profile, 'command'), \
                patch.object(profile, 'configure_codex_login', side_effect=fake_configure) as configure, \
                patch.object(profile, 'install_cluster_access'), patch.object(profile, 'install_sandbox_instructions'), \
                patch.object(profile, 'install_skills'), patch.object(profile, 'apply_tool_isolation'), \
                patch('os.execvpe') as start:
            profile.main()
            configure.assert_called_once()
            env = start.call_args.args[-1]
            self.assertEqual(env['CODEX_REFRESH_TOKEN_URL_OVERRIDE'], GRANT['url'])
            self.assertEqual(env['CODEX_HOME'], '/home/agent/.codex')
            self.assertNotIn('BUZZ_ROUTED_CODEX_GRANT', env)
            self.assertNotIn('CODEX_ACCESS_TOKEN', env)

    def test_refuses_invalid_mixed_or_overridden_grant(self):
        bad_refresh = json.dumps({**GRANT, 'refresh_token': 'alice.' + 'b' * 32 + '.seed'})
        bad_url = json.dumps({**GRANT, 'url': 'https://attacker.invalid/oauth/token'})
        for extra in [
            {'BUZZ_CODEX_SUBSCRIPTION_RUNNER': ''},
            {'BUZZ_ROUTED_CODEX_GRANT': ''},
            {'BUZZ_ROUTED_CODEX_GRANT': '{not-json'},
            {'BUZZ_ROUTED_CODEX_GRANT': bad_refresh},
            {'BUZZ_ROUTED_CODEX_GRANT': bad_url},
            {'BUZZ_ROUTED_CODEX_TOKEN': TOKEN},
            {'BUZZ_ACP_SHARING_MANAGER': 'x'},
            {'BUZZ_ROUTED_GEMINI_LOGIN': 'x'},
            {'BUZZ_ROUTED_CLAUDE_TOKEN': 'sk-ant-oat01-x'},
        ]:
            with patch.dict(os.environ, {**GRANT_RUNNER, **extra}, clear=True), self.assertRaises(profile.Refused):
                profile.codex_runner_grant('codex-acp', [])
        for command, args in [('agy', []), ('codex-acp', ['--agent-command=other'])]:
            with patch.dict(os.environ, GRANT_RUNNER, clear=True), self.assertRaises(profile.Refused):
                profile.codex_runner_grant(command, args)
        with patch.dict(os.environ, {**CLAUDE_RUNNER, 'BUZZ_ROUTED_CODEX_GRANT': json.dumps(GRANT)}, clear=True), \
                self.assertRaises(profile.Refused):
            profile.claude_runner_token('claude-agent-acp', [])
        with patch.dict(os.environ, GRANT_RUNNER, clear=True), patch('sys.argv', ['profile', 'work']), \
                self.assertRaises(profile.Refused):
            profile.main()


if __name__ == '__main__':
    unittest.main()
