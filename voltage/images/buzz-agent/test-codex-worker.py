"""Exercise the actual Codex worker bootstrap with synthetic workspace tokens."""
import importlib.util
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


if __name__ == '__main__':
    unittest.main()
