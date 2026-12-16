"""Offline test for tool-isolation.py and the profile.py Codex settings. Synthetic only."""
import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class ToolIsolation(unittest.TestCase):
    def setUp(self):
        self.mod = load('tool_isolation', 'tool-isolation.py')
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.env = {'HOME': self.dir.name, 'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'}

    def settings(self):
        return json.loads((Path(self.dir.name) / '.claude/settings.json').read_text())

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


class CodexSettings(unittest.TestCase):
    def test_codex_config_disables_builtin_tools_only_when_isolated(self):
        profile = load('agent_profile', 'profile.py')
        plain = profile.codex_config({})
        self.assertEqual(plain, 'cli_auth_credentials_store = "file"\n')
        isolated = profile.codex_config({'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'})
        for key in ('shell_tool = false', 'unified_exec = false', 'apply_patch_freeform = false',
                    'inherit = "none"', 'cli_auth_credentials_store = "file"'):
            self.assertIn(key, isolated)

    def test_private_mount_root_is_accepted_by_the_credential_directory_check(self):
        profile = load('agent_profile', 'profile.py')
        self.assertTrue(hasattr(profile, 'is_provider_private_mount'))
        self.assertFalse(profile.is_provider_private_mount(Path('/home/agent')))


if __name__ == '__main__':
    unittest.main()
