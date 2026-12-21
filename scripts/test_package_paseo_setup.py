"""Offline tests for Setup bundle packaging: bindings, tamper and mismatch cases."""
import hashlib
import importlib.util
import io
import json
import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name('package-paseo-setup.py')
SAMPLE = pathlib.Path(__file__).with_name('paseo-setup-manifest.sample.json')
spec = importlib.util.spec_from_file_location('packager', SCRIPT)
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)

TARGET = {'relay': 'wss://relay.fixture.test', 'manager': 'ab' * 32}
OTHER = {'relay': 'wss://other.fixture.test', 'manager': 'ab' * 32}
ELF_ARM64 = b'\x7fELF\x02\x01\x01' + b'\0' * 11 + (0xB7).to_bytes(2, 'little')
ELF_X64 = b'\x7fELF\x02\x01\x01' + b'\0' * 11 + (0x3E).to_bytes(2, 'little')
MACHO_ARM64 = b'\xcf\xfa\xed\xfe' + (0x0100000C).to_bytes(4, 'little')


def cli(header, target):
    """A non-secret CLI fixture: an executable header plus the compiled target bytes."""
    return header + b'\0fixture\0' + json.dumps(target, separators=(',', ':')).encode() + b'\0'


def tar_bytes(files):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o755
            archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


class Fixture:
    def __init__(self, root, status='approved', target=TARGET):
        self.root = root
        self.helper = ELF_ARM64 + b'codex fixture'
        self.archive = root / 'codex-aarch64-unknown-linux-musl.tar.gz'
        self.archive.write_bytes(tar_bytes({'codex-aarch64-unknown-linux-musl': self.helper}))
        self.notices = root / 'notices'
        self.notices.mkdir()
        (self.notices / 'CODEX_LICENSE').write_text('fixture license')
        (self.notices / 'CODEX_NOTICE').write_text('fixture notice')
        self.manifest = self.write_manifest(status, target)
        self.binary = root / 'buzz'
        self.binary.write_bytes(cli(ELF_ARM64, target))
        self.output = root / 'out/buzz-setup-linux-aarch64.tar.gz'

    def write_manifest(self, status, target, version='rust-v0.174.0', name='manifest.json'):
        digest = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()  # noqa: E731
        path = self.root / name
        path.write_text(json.dumps({
            'schema': 1, 'status': status, 'target': target,
            'codex': {
                'version': version,
                'archives': {'linux-arm64': {'target': 'aarch64-unknown-linux-musl', 'sha256': digest(self.archive)}},
                'notices': {'LICENSE': digest(self.notices / 'CODEX_LICENSE'), 'NOTICE': digest(self.notices / 'CODEX_NOTICE')},
            },
        }))
        return path

    def package(self, *extra, helper=True, manifest=None, binary=None, platform='linux', arch='arm64'):
        argv = ['package', '--manifest', str(manifest or self.manifest), '--binary', str(binary or self.binary),
                '--revision', 'b' * 40, '--platform', platform, '--arch', arch, '--output', str(self.output), *extra]
        if helper:
            argv += ['--codex-archive', str(self.archive), '--codex-notices', str(self.notices)]
        return run(argv)

    def verify(self, *extra, manifest=None):
        return run(['verify', '--manifest', str(manifest or self.manifest), '--archive', str(self.output), *extra])

    def rewrite(self, name, data):
        """Replace one bundle file and refresh the .sha256 file, as an attacker with write access could."""
        with tarfile.open(self.output) as archive:
            files = {m.name: (m, archive.extractfile(m).read() if m.isfile() else None) for m in archive.getmembers()}
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
            for member_name, (member, content) in files.items():
                if member_name == f'buzz-setup/{name}':
                    content = data
                    member.size = len(data)
                archive.addfile(member, io.BytesIO(content) if content is not None else None)
        self.output.write_bytes(buffer.getvalue())
        self.output.with_name(self.output.name + '.sha256').write_text(
            f'{hashlib.sha256(buffer.getvalue()).hexdigest()}  {self.output.name}\n')


    def append(self, member, data=b''):
        """Append a raw member and refresh the .sha256 file."""
        with tarfile.open(self.output) as archive:
            files = [(m, archive.extractfile(m).read() if m.isfile() else None) for m in archive.getmembers()]
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
            for existing, content in files:
                archive.addfile(existing, io.BytesIO(content) if content is not None else None)
            member.size = len(data) if member.isfile() else 0
            archive.addfile(member, io.BytesIO(data) if member.isfile() else None)
        self.output.write_bytes(buffer.getvalue())
        self.output.with_name(self.output.name + '.sha256').write_text(
            f'{hashlib.sha256(buffer.getvalue()).hexdigest()}  {self.output.name}\n')

    def release(self):
        with tarfile.open(self.output) as archive:
            return json.loads(archive.extractfile('buzz-setup/shared/release.json').read())


def run(argv):
    return subprocess.run([sys.executable, str(SCRIPT), *argv], capture_output=True, text=True)


class PackageTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temporary.name)
        self.fixture = Fixture(self.root)

    def tearDown(self):
        self.temporary.cleanup()

    def assertRefused(self, result, message):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(message, result.stderr)

    def test_approved_bundle_binds_target_cli_helper_and_notices(self):
        result = self.fixture.package()
        self.assertEqual(result.returncode, 0, result.stderr)
        with tarfile.open(self.fixture.output) as archive:
            read = lambda name: archive.extractfile(f'buzz-setup/{name}').read()  # noqa: E731
            release = json.loads(read('shared/release.json'))
            self.assertEqual(release, {
                'sourceRevision': 'b' * 40,
                'binarySha256': hashlib.sha256(self.fixture.binary.read_bytes()).hexdigest(),
                'platform': 'linux', 'arch': 'arm64',
                'codexSha256': hashlib.sha256(self.fixture.helper).hexdigest(),
                'codexVersion': 'rust-v0.174.0',
                'manifestStatus': 'approved',
            })
            self.assertEqual(json.loads(read('shared/chatgpt-target.json')), TARGET)
            self.assertEqual(read('bin/codex'), self.fixture.helper)
            self.assertEqual(read('CODEX_NOTICE'), b'fixture notice')
            for name in ['bin/buzz', 'bin/codex']:
                self.assertEqual(archive.getmember(f'buzz-setup/{name}').mode & 0o777, 0o755)
            # Keep existing Paseo installations addressable after the rename.
            plugin = json.loads(read('paseo-plugin.json'))
            self.assertEqual((plugin['id'], plugin['name']), ('buzz-setup', 'Ghost Kitchen Setup'))
            self.assertEqual(plugin['requirements']['app'], '>=0.19.0')
            self.assertEqual(plugin['requirements']['paseo'], '>=0.19.0 <0.22.0')
            self.assertIn('buzz-setup/index.client.tsx', archive.getnames())
            self.assertIn(b'REPO="${BUZZ_SETUP_REPO:-voltagecloud/ghost-kitchen-releases}"', read('install.sh').splitlines())
            self.assertIn('buzz-setup/index.server.ts', archive.getnames())
            self.assertFalse(any(name.startswith('buzz-setup/test-') for name in archive.getnames()))
        sidecar = self.fixture.output.with_name(self.fixture.output.name + '.sha256').read_text()
        self.assertEqual(sidecar, f'{hashlib.sha256(self.fixture.output.read_bytes()).hexdigest()}  buzz-setup-linux-aarch64.tar.gz\n')
        verified = self.fixture.verify('--revision', 'b' * 40, '--platform', 'linux', '--arch', 'arm64',
                                       '--require-approved', '--codex-archive', str(self.fixture.archive))
        self.assertEqual(verified.returncode, 0, verified.stderr)
        self.assertIn('helper=rust-v0.174.0 manifest=approved', verified.stdout)

    def test_helper_inputs_are_pinned_to_release_paths(self):
        bad = self.fixture.write_manifest('approved', TARGET, version='../other', name='bad.json')
        self.assertRefused(run(['target', '--manifest', str(bad)]), 'expected a Codex release tag')
        manifest = json.loads(self.fixture.manifest.read_text())
        manifest['codex']['archives']['linux-arm64']['target'] = 'aarch64-apple-darwin'
        bad.write_text(json.dumps(manifest))
        self.assertRefused(run(['target', '--manifest', str(bad)]), 'unexpected helper target')

    def test_target_prints_the_exact_cli_build_value(self):
        result = run(['target', '--manifest', str(self.fixture.manifest)])
        self.assertEqual(result.stdout, '{"relay":"wss://relay.fixture.test","manager":"' + 'ab' * 32 + '"}\n')

    def test_checked_in_sample_matches_plugin_and_cli_defaults(self):
        manifest = packager.load_manifest(SAMPLE)
        self.assertEqual(manifest['status'], 'sample')
        plugin = pathlib.Path(__file__).resolve().parents[1] / 'voltage/paseo-setup/shared/chatgpt-target.json'
        self.assertEqual(manifest['target'], json.loads(plugin.read_text()))
        source = pathlib.Path(__file__).resolve().parents[1] / 'crates/buzz-cli/src/commands/paseo/device_login.rs'
        self.assertIn(f'r#"{packager.compiled_target(manifest)}"#', source.read_text())

    def test_sample_manifest_never_enables_sign_in(self):
        (self.root / 'sample').mkdir()
        sample = Fixture(self.root / 'sample', status='sample', target=json.loads(SAMPLE.read_text())['target'])
        self.assertRefused(sample.package(), 'sample manifest keeps ChatGPT sign-in disabled')
        result = sample.package(helper=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sample.verify().returncode, 0)
        self.assertRefused(sample.verify('--require-approved'), 'not approved')
        bad = sample.write_manifest('sample', TARGET, name='bad.json')
        self.assertRefused(run(['target', '--manifest', str(bad)]), 'only a sample manifest may use an .invalid relay')
        plain = sample.write_manifest('approved', {**TARGET, 'relay': 'ws://relay.fixture.test'}, name='plain.json')
        self.assertRefused(run(['target', '--manifest', str(plain)]), 'must use wss://')
        # A helper slipped into a sample bundle, with a consistent digest, is still refused.
        release = sample.release()
        release['codexSha256'] = hashlib.sha256(sample.helper).hexdigest()
        sample.rewrite('shared/release.json', json.dumps(release).encode())
        info = tarfile.TarInfo('buzz-setup/bin/codex')
        info.mode = 0o755
        sample.append(info, sample.helper)
        self.assertRefused(sample.verify(), 'sample manifest keeps ChatGPT sign-in disabled')

    def test_release_rejects_ambiguous_or_sample_destinations(self):
        for relay in ('wss://relay.example.INVALID.', 'wss://user@relay.test', 'wss://relay.test:bad',
                      'wss://relay.test?query', 'wss://relay.test#fragment', 'wss://relay%2einvalid'):
            with self.subTest(relay=relay):
                bad = self.fixture.write_manifest('proposed', {**TARGET, 'relay': relay}, name='bad.json')
                self.assertNotEqual(run(['target', '--manifest', str(bad)]).returncode, 0)

    def test_proposed_manifest_builds_only_for_review_and_never_publishes(self):
        proposed = self.fixture.write_manifest('proposed', TARGET, name='proposed.json')
        self.assertRefused(self.fixture.package(manifest=proposed), 'manifest status is proposed')
        self.assertEqual(self.fixture.package('--allow-unapproved', manifest=proposed).returncode, 0)
        self.assertRefused(self.fixture.verify('--require-approved', manifest=proposed), 'not approved')
        # An approved manifest cannot adopt a review build.
        self.assertRefused(self.fixture.verify(), 'different manifest status')

    def test_cli_built_for_another_target_is_refused(self):
        other = self.root / 'other-buzz'
        other.write_bytes(cli(ELF_ARM64, OTHER))
        self.assertRefused(self.fixture.package(binary=other), 'not built for the manifest target')
        # The CLI is right, but the manifest names another destination.
        self.assertRefused(self.fixture.package(manifest=self.fixture.write_manifest('approved', OTHER, name='o.json')),
                           'not built for the manifest target')

    def test_platform_mismatches_are_refused(self):
        x64 = self.root / 'buzz-x64'
        x64.write_bytes(cli(ELF_X64, TARGET))
        self.assertRefused(self.fixture.package(binary=x64), 'not a linux-arm64 executable')
        mac = self.root / 'buzz-mac'
        mac.write_bytes(cli(MACHO_ARM64, TARGET))
        self.assertRefused(self.fixture.package(binary=mac), 'not a linux-arm64 executable')
        self.assertRefused(self.fixture.package(binary=mac, platform='darwin'), 'approves no sign-in helper for darwin-arm64')
        self.assertEqual(self.fixture.package(binary=mac, platform='darwin', helper=False).returncode, 0)
        self.assertRefused(self.fixture.verify('--platform', 'linux', '--arch', 'arm64'), 'not linux-arm64')

    def test_helper_for_another_platform_is_refused(self):
        x64 = ELF_X64 + b'codex fixture'
        self.fixture.archive.write_bytes(tar_bytes({'codex-aarch64-unknown-linux-musl': x64}))
        approved = self.fixture.write_manifest('approved', TARGET, name='x64.json')
        self.assertRefused(self.fixture.package(manifest=approved), 'sign-in helper is not a linux-arm64 executable')
        # Same check after packaging, with release.json rewritten to match.
        self.fixture.archive.write_bytes(tar_bytes({'codex-aarch64-unknown-linux-musl': self.fixture.helper}))
        self.fixture.manifest = self.fixture.write_manifest('approved', TARGET)
        self.assertEqual(self.fixture.package().returncode, 0)
        release = self.fixture.release()
        release['codexSha256'] = hashlib.sha256(x64).hexdigest()
        self.fixture.rewrite('bin/codex', x64)
        self.fixture.rewrite('shared/release.json', json.dumps(release).encode())
        self.assertRefused(self.fixture.verify(), 'sign-in helper does not match the bundle platform')

    def test_aliased_linked_or_extra_members_are_refused(self):
        self.assertEqual(self.fixture.package().returncode, 0)
        good = self.fixture.output.read_bytes()
        link = tarfile.TarInfo('buzz-setup/bin/extra')
        link.type, link.linkname = tarfile.SYMTYPE, '/etc/passwd'
        cases = [
            (tarfile.TarInfo('buzz-setup/./bin/codex'), 'unexpected path'),
            (tarfile.TarInfo('buzz-setup//bin/buzz'), 'unexpected path'),
            (tarfile.TarInfo('buzz-setup/../escape'), 'unexpected path'),
            (tarfile.TarInfo('other/file'), 'unexpected path'),
            (tarfile.TarInfo('buzz-setup/bin/codex'), 'duplicate path'),
            (tarfile.TarInfo('buzz-setup/Bin/Codex'), 'duplicate path'),
            (tarfile.TarInfo('buzz-setup/server/extra.ts'), 'unexpected bundle file'),
            (link, 'links are not allowed'),
            (tarfile.TarInfo('buzz-setup/test-fixture.mjs'), 'bundle contains source tests'),
        ]
        for member, message in cases:
            with self.subTest(name=member.name):
                self.fixture.output.write_bytes(good)
                self.fixture.append(member, ELF_ARM64 + b'shadow')
                self.assertRefused(self.fixture.verify(), message)

    def test_publish_checks_the_official_archive(self):
        self.assertEqual(self.fixture.package().returncode, 0)
        self.assertRefused(self.fixture.verify('--require-approved'), 'requires --codex-archive')
        release = self.fixture.release()
        helper = ELF_ARM64 + b'other fixture'
        release['codexSha256'] = hashlib.sha256(helper).hexdigest()
        self.fixture.rewrite('bin/codex', helper)
        self.fixture.rewrite('shared/release.json', json.dumps(release).encode())
        self.assertRefused(self.fixture.verify('--require-approved', '--codex-archive', str(self.fixture.archive)),
                           'differs from the approved archive')

    def test_helper_tampering_and_wrong_version_are_refused(self):
        original = self.fixture.archive.read_bytes()
        self.fixture.archive.write_bytes(tar_bytes({'codex-aarch64-unknown-linux-musl': ELF_ARM64 + b'patched'}))
        self.assertRefused(self.fixture.package(), 'does not match the approved rust-v0.174.0 linux-arm64 digest')
        self.fixture.archive.write_bytes(original)
        (self.fixture.notices / 'CODEX_NOTICE').write_text('edited notice')
        self.assertRefused(self.fixture.package(), 'CODEX_NOTICE does not match the approved digest')
        (self.fixture.notices / 'CODEX_NOTICE').write_text('fixture notice')
        self.assertEqual(self.fixture.package().returncode, 0)
        newer = self.fixture.write_manifest('approved', TARGET, version='rust-v9.9.9', name='newer.json')
        self.assertRefused(self.fixture.verify(manifest=newer), 'not the approved version')

    def test_bundle_tampering_after_packaging_is_refused(self):
        self.assertEqual(self.fixture.package().returncode, 0)
        good = self.fixture.output.read_bytes()
        sidecar = self.fixture.output.with_name(self.fixture.output.name + '.sha256')
        self.fixture.output.write_bytes(good + b'\0')
        self.assertRefused(self.fixture.verify(), 'does not match its .sha256 file')
        cases = [
            ('index.server.ts', b'edited', 'plugin file differs'),
            ('paseo-plugin.json', b'{}', 'plugin manifest does not match'),
            ('bin/buzz', cli(ELF_ARM64, TARGET) + b'patch', 'bin/buzz does not match release.json'),
            ('bin/codex', ELF_ARM64 + b'patch', 'bin/codex does not match release.json'),
            ('shared/chatgpt-target.json', json.dumps(OTHER).encode(), 'enrollment target does not match'),
            ('CODEX_LICENSE', b'edited', 'CODEX_LICENSE does not match the approved digest'),
            ('SOURCE_REVISION', b'c' * 40 + b'\n', 'SOURCE_REVISION does not match release.json'),
        ]
        for name, data, message in cases:
            with self.subTest(name=name):
                self.fixture.output.write_bytes(good)
                self.fixture.rewrite(name, data)
                self.assertRefused(self.fixture.verify(), message)
        # A consistent rewrite of the CLI and its digest still fails the target binding.
        self.fixture.output.write_bytes(good)
        rebound = cli(ELF_ARM64, OTHER)
        with tarfile.open(fileobj=io.BytesIO(good)) as archive:
            release = json.loads(archive.extractfile('buzz-setup/shared/release.json').read())
        release['binarySha256'] = hashlib.sha256(rebound).hexdigest()
        self.fixture.rewrite('bin/buzz', rebound)
        self.fixture.rewrite('shared/release.json', json.dumps(release).encode())
        self.assertRefused(self.fixture.verify(), 'not built for the manifest target')
        sidecar.unlink()
        self.assertRefused(self.fixture.verify(), 'checksum file not found')


if __name__ == '__main__':
    unittest.main()
