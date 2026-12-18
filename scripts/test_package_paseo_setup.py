"""Verify the native-plugin release layout and executable binding."""
import hashlib
import json
import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest


class PackageTest(unittest.TestCase):
    def test_bundle_binds_the_binary_and_preserves_executable_mode(self):
        script = pathlib.Path(__file__).with_name('package-paseo-setup.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            binary = root / 'fixture'
            binary.write_bytes(b'non-secret binary fixture')
            output = root / 'bundle.tar.gz'
            subprocess.run([sys.executable, str(script), '--binary', str(binary),
                            '--revision', 'a' * 40, '--platform', 'linux',
                            '--arch', 'arm64', '--output', str(output)], check=True)
            with tarfile.open(output) as archive:
                metadata = json.load(archive.extractfile('buzz-setup/shared/release.json'))
                self.assertEqual(metadata['binarySha256'], hashlib.sha256(binary.read_bytes()).hexdigest())
                self.assertEqual(metadata['sourceRevision'], 'a' * 40)
                self.assertEqual(metadata['platform'], 'linux')
                self.assertEqual(metadata['arch'], 'arm64')
                self.assertEqual(archive.getmember('buzz-setup/bin/buzz').mode & 0o777, 0o755)
                self.assertEqual(archive.extractfile('buzz-setup/bin/buzz').read(), binary.read_bytes())
                # Keep existing Paseo installations addressable after the rename.
                plugin = json.load(archive.extractfile('buzz-setup/paseo-plugin.json'))
                self.assertEqual(plugin['id'], 'buzz-setup')
                self.assertEqual(plugin['name'], 'Ghost Kitchen Setup')
                self.assertEqual(plugin['requirements']['app'], '>=0.19.0')
                self.assertEqual(plugin['requirements']['paseo'], '>=0.19.0 <0.22.0')
                self.assertIn('buzz-setup/index.server.ts', archive.getnames())
                self.assertIn('buzz-setup/index.client.tsx', archive.getnames())
                installer = archive.extractfile('buzz-setup/install.sh').read().splitlines()
                self.assertIn(b'REPO="${BUZZ_SETUP_REPO:-voltagecloud/ghost-kitchen}"', installer)
                self.assertFalse(any(name.startswith('buzz-setup/test-') for name in archive.getnames()))

    def test_optional_sign_in_helper_is_digest_bound_with_notices(self):
        script = pathlib.Path(__file__).with_name('package-paseo-setup.py')
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            binary = root / 'buzz'
            helper = root / 'codex'
            binary.write_bytes(b'buzz fixture')
            helper.write_bytes(b'codex fixture')
            (root / 'CODEX_LICENSE').write_text('fixture license')
            (root / 'CODEX_NOTICE').write_text('fixture notice')
            output = root / 'bundle.tar.gz'
            subprocess.run([sys.executable, str(script), '--binary', str(binary),
                            '--codex', str(helper), '--revision', 'b' * 40,
                            '--platform', 'linux', '--arch', 'arm64', '--output', str(output)], check=True)
            with tarfile.open(output) as archive:
                metadata = json.load(archive.extractfile('buzz-setup/shared/release.json'))
                self.assertEqual(metadata['codexSha256'], hashlib.sha256(helper.read_bytes()).hexdigest())
                self.assertEqual(metadata['codexVersion'], 'rust-v0.174.0')
                self.assertEqual(archive.getmember('buzz-setup/bin/codex').mode & 0o777, 0o755)
                self.assertIn('buzz-setup/CODEX_LICENSE', archive.getnames())
                self.assertIn('buzz-setup/CODEX_NOTICE', archive.getnames())


if __name__ == '__main__':
    unittest.main()
