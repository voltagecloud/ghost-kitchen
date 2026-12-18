#!/usr/bin/env python3
"""Package and verify a Ghost Kitchen Setup bundle against a reviewed release manifest.

  target   print the CLI build value for GHOST_KITCHEN_CHATGPT_TARGET
  package  bind the plugin, a matched CLI and the optional sign-in helper
  verify   check a packaged bundle offline before publishing or installing

The manifest names the one enrollment destination and the approved Codex
helper (version, archive digest per platform, notice digests). It is
nonsecret; see scripts/paseo-setup-manifest.sample.json and
voltage/paseo-setup/README.md. Every check runs offline.
"""
import argparse
import hashlib
import io
import json
import os
import pathlib
import re
import shutil
import sys
import tarfile
import tempfile
from urllib.parse import urlsplit

SOURCE = pathlib.Path(__file__).resolve().parents[1] / 'voltage/paseo-setup'
STATUSES = ('sample', 'proposed', 'approved')
PLATFORMS = {
    ('darwin', 'arm64'): 'aarch64-apple-darwin',
    ('linux', 'arm64'): 'aarch64-unknown-linux-musl',
    ('linux', 'x64'): 'x86_64-unknown-linux-musl',
}
IGNORE = shutil.ignore_patterns('node_modules', '.git', '__pycache__', 'test-*.mjs', 'test-install.sh')
HELPER_LIMIT = 512 * 1024 * 1024
ARCHIVE_LIMIT = 150 * 1024 * 1024
NOTICE_LIMIT = 1024 * 1024
HEX64 = re.compile(r'[0-9a-f]{64}')


class ReleaseError(Exception):
    """A release input or bundle failed a check."""


def require(condition, message):
    if not condition:
        raise ReleaseError(message)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def load_manifest(path):
    try:
        manifest = json.loads(pathlib.Path(path).read_text())
    except (OSError, ValueError) as error:
        raise ReleaseError(f'cannot read manifest: {error}') from None
    require(isinstance(manifest, dict) and manifest.get('schema') == 1, 'manifest schema must be 1')
    require(manifest.get('status') in STATUSES, f'manifest status must be one of {STATUSES}')
    target = manifest.get('target')
    require(isinstance(target, dict) and set(target) == {'relay', 'manager'}, 'manifest target needs exactly relay and manager')
    relay, manager = target['relay'], target['manager']
    require(isinstance(relay, str) and re.fullmatch(r'wss?://[^\s/]+(/[^\s]*)?', relay), 'manifest relay must be a ws:// or wss:// URL')
    require(isinstance(manager, str) and HEX64.fullmatch(manager), 'manifest manager must be 64 lowercase hex characters')
    # The sample is unreachable by design and must never become a login build.
    try:
        parsed = urlsplit(relay)
        host = parsed.hostname
        port = parsed.port
    except ValueError:
        raise ReleaseError('invalid relay URL') from None
    require(host and port != 0 and parsed.username is None and not any(c in relay for c in '?#\\%'),
            'relay must have a host and no credentials, escapes, query or fragment')
    is_sample = host.rstrip('.').endswith('.invalid')
    require(is_sample == (manifest['status'] == 'sample'), 'only a sample manifest may use an .invalid relay, and it must')
    # Sign-in sends a ChatGPT credential to this relay; never over plain ws://.
    require(is_sample or relay.startswith('wss://'), 'a release target relay must use wss://')
    codex = manifest.get('codex')
    require(isinstance(codex, dict) and isinstance(codex.get('version'), str) and codex['version'], 'manifest codex.version is required')
    require(re.fullmatch(r'rust-v[0-9]+[.][0-9]+[.][0-9]+(?:-[a-zA-Z0-9.-]+)?', codex['version']),
            'expected a Codex release tag')
    archives = codex.get('archives')
    require(isinstance(archives, dict) and archives, 'manifest codex.archives is required')
    for key, entry in archives.items():
        require(tuple(key.split('-', 1)) in PLATFORMS, f'unknown helper platform {key}')
        require(isinstance(entry, dict) and isinstance(entry.get('target'), str) and HEX64.fullmatch(str(entry.get('sha256'))), f'helper archive {key} needs target and sha256')
        require(entry['target'] == PLATFORMS[tuple(key.split('-', 1))], 'unexpected helper target')
    notices = codex.get('notices')
    require(isinstance(notices, dict) and set(notices) == {'LICENSE', 'NOTICE'} and all(HEX64.fullmatch(str(d)) for d in notices.values()), 'manifest codex.notices needs LICENSE and NOTICE digests')
    return manifest


def compiled_target(manifest):
    """The exact JSON the CLI compiles in; the packager finds these bytes in the binary."""
    target = manifest['target']
    return json.dumps({'relay': target['relay'], 'manager': target['manager']}, separators=(',', ':'))


def executable_platform(data):
    """Return (platform, arch) for a 64-bit ELF or thin Mach-O executable."""
    if data[:4] == b'\x7fELF' and len(data) >= 20 and data[4] == 2 and data[5] == 1:
        return 'linux', {0xB7: 'arm64', 0x3E: 'x64'}.get(int.from_bytes(data[18:20], 'little'))
    if data[:4] == b'\xcf\xfa\xed\xfe' and len(data) >= 8:
        return 'darwin', {0x0100000C: 'arm64', 0x01000007: 'x64'}.get(int.from_bytes(data[4:8], 'little'))
    return None, None


def check_cli(binary, manifest, platform, arch):
    require(executable_platform(binary) == (platform, arch), f'CLI binary is not a {platform}-{arch} executable')
    require(compiled_target(manifest).encode() in binary,
            'CLI binary was not built for the manifest target; build it with GHOST_KITCHEN_CHATGPT_TARGET from `package-paseo-setup.py target`')


def helper_entry(manifest, platform, arch):
    entry = manifest['codex']['archives'].get(f'{platform}-{arch}')
    require(entry is not None, f'manifest approves no sign-in helper for {platform}-{arch}')
    return entry


def read_helper_archive(path, manifest, platform, arch):
    """Verify the official helper archive and return the helper executable."""
    entry = helper_entry(manifest, platform, arch)
    data = pathlib.Path(path).read_bytes()
    require(len(data) <= ARCHIVE_LIMIT, 'sign-in helper archive exceeds its size limit')
    require(sha256(data) == entry['sha256'], f"sign-in helper archive does not match the approved {manifest['codex']['version']} {platform}-{arch} digest")
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        try:
            member = archive.getmember(f"codex-{entry['target']}")
        except KeyError:
            raise ReleaseError('unexpected sign-in helper archive layout') from None
        require(member.isfile() and member.size <= HELPER_LIMIT, 'unexpected sign-in helper archive layout')
        helper = archive.extractfile(member).read()
    require(executable_platform(helper) == (platform, arch), f'sign-in helper is not a {platform}-{arch} executable')
    return helper


def read_notices(directory, manifest):
    notices = {}
    for name, digest in manifest['codex']['notices'].items():
        path = pathlib.Path(directory) / f'CODEX_{name}'
        require(path.is_file() and path.stat().st_size <= NOTICE_LIMIT, f'missing sign-in helper notice CODEX_{name}')
        data = path.read_bytes()
        require(sha256(data) == digest, f'sign-in helper notice CODEX_{name} does not match the approved digest')
        notices[f'CODEX_{name}'] = data
    return notices


def package(args):
    manifest = load_manifest(args.manifest)
    require(manifest['status'] == 'approved' or args.allow_unapproved or manifest['status'] == 'sample',
            f"manifest status is {manifest['status']}; package it only with --allow-unapproved for review builds")
    require(re.fullmatch(r'[0-9a-f]{40}', args.revision), 'revision must be a full Git SHA')
    binary = args.binary.read_bytes()
    check_cli(binary, manifest, args.platform, args.arch)
    helper = notices = None
    if args.codex_archive:
        require(manifest['status'] != 'sample', 'the sample manifest keeps ChatGPT sign-in disabled; omit --codex-archive')
        require(args.codex_notices, '--codex-notices is required with --codex-archive')
        helper = read_helper_archive(args.codex_archive, manifest, args.platform, args.arch)
        notices = read_notices(args.codex_notices, manifest)
    with tempfile.TemporaryDirectory() as temporary:
        root = pathlib.Path(temporary) / 'buzz-setup'
        # Source tests include synthetic credentials and belong only in the checkout.
        shutil.copytree(SOURCE, root, ignore=IGNORE)
        (root / 'bin').mkdir()
        (root / 'bin/buzz').write_bytes(binary)
        (root / 'bin/buzz').chmod(0o755)
        if helper is not None:
            (root / 'bin/codex').write_bytes(helper)
            (root / 'bin/codex').chmod(0o755)
            for name, data in notices.items():
                (root / name).write_bytes(data)
        (root / 'shared/chatgpt-target.json').write_text(json.dumps(manifest['target'], indent=2) + '\n')
        (root / 'shared/release.json').write_text(json.dumps({
            'sourceRevision': args.revision,
            'binarySha256': sha256(binary),
            'platform': args.platform, 'arch': args.arch,
            'codexSha256': sha256(helper) if helper is not None else None,
            'codexVersion': manifest['codex']['version'] if helper is not None else None,
            'manifestStatus': manifest['status'],
        }, indent=2) + '\n')
        (root / 'SOURCE_REVISION').write_text(args.revision + '\n')
        args.output.parent.mkdir(parents=True, exist_ok=True)
        with tarfile.open(args.output, 'w:gz') as archive:
            def metadata(info):
                info.uid = info.gid = 0
                info.uname = info.gname = ''
                info.mtime = 0
                return info
            archive.add(root, arcname='buzz-setup', filter=metadata)
    pathlib.Path(f'{args.output}.sha256').write_text(f'{sha256(args.output.read_bytes())}  {args.output.name}\n')
    verify_bundle(args.output, manifest, args.revision, args.platform, args.arch)


def verify_bundle(path, manifest, revision=None, platform=None, arch=None, require_approved=False, codex_archive=None):
    """Check every binding in a packaged bundle; raise ReleaseError on the first failure."""
    path = pathlib.Path(path)
    sidecar = pathlib.Path(f'{path}.sha256')
    require(sidecar.is_file(), f'checksum file not found: {sidecar}')
    data = path.read_bytes()
    require(sidecar.read_text().split()[:1] == [sha256(data)], 'bundle does not match its .sha256 file')
    if require_approved:
        require(manifest['status'] == 'approved', f"manifest status is {manifest['status']}, not approved")
    files = {}
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        seen = set()
        for member in archive.getmembers():
            # Exactly the names this packager writes: no aliases such as ./, //, .. or repeats,
            # which extraction would resolve onto a file verified under another name.
            parts = member.name.split('/')
            require(parts[0] == 'buzz-setup' and all(part not in ('', '.', '..') for part in parts),
                    f'unexpected path {member.name}')
            require(member.name.casefold() not in seen, f'duplicate path {member.name}')
            seen.add(member.name.casefold())
            require(member.isdir() or member.isfile(), f'links are not allowed: {member.name}')
            if member.isfile():
                files[member.name[len('buzz-setup/'):]] = (member, archive.extractfile(member).read())

    def content(name):
        require(name in files, f'bundle is missing {name}')
        return files[name][1]

    require(content('paseo-plugin.json') == (SOURCE / 'paseo-plugin.json').read_bytes(),
            'plugin manifest does not match the source checkout')
    release = json.loads(content('shared/release.json'))
    require(not any(name.startswith('test-') for name in files), 'bundle contains source tests')
    require(release.get('manifestStatus') == manifest['status'], 'bundle was packaged from a different manifest status')
    require(json.loads(content('shared/chatgpt-target.json')) == manifest['target'], 'bundle enrollment target does not match the manifest')
    require(content('SOURCE_REVISION').decode().strip() == release.get('sourceRevision'), 'SOURCE_REVISION does not match release.json')
    if revision:
        require(release.get('sourceRevision') == revision, 'bundle does not come from the expected revision')
    bundle_platform = (release.get('platform'), release.get('arch'))
    require(bundle_platform in PLATFORMS, 'release.json names no supported platform')
    if platform or arch:
        require(bundle_platform == (platform, arch), f'bundle is for {bundle_platform[0]}-{bundle_platform[1]}, not {platform}-{arch}')
    binary = content('bin/buzz')
    require(files['bin/buzz'][0].mode & 0o777 == 0o755, 'bin/buzz is not executable')
    require(sha256(binary) == release.get('binarySha256'), 'bin/buzz does not match release.json')
    check_cli(binary, manifest, *bundle_platform)
    if 'bin/codex' in files or release.get('codexSha256') is not None:
        require(manifest['status'] != 'sample', 'the sample manifest keeps ChatGPT sign-in disabled')
        helper = content('bin/codex')
        require(files['bin/codex'][0].mode & 0o777 == 0o755, 'bin/codex is not executable')
        require(sha256(helper) == release.get('codexSha256'), 'bin/codex does not match release.json')
        require(release.get('codexVersion') == manifest['codex']['version'], 'sign-in helper version is not the approved version')
        require(executable_platform(helper) == bundle_platform, 'sign-in helper does not match the bundle platform')
        helper_entry(manifest, *bundle_platform)
        if require_approved:
            require(codex_archive is not None, 'publishing requires --codex-archive')
        if codex_archive is not None:
            require(helper == read_helper_archive(codex_archive, manifest, *bundle_platform),
                    'sign-in helper differs from the approved archive')
        for name, digest in manifest['codex']['notices'].items():
            require(sha256(content(f'CODEX_{name}')) == digest, f'CODEX_{name} does not match the approved digest')
    else:
        require(not require_approved and codex_archive is None, 'expected a bundled sign-in helper')
        require(release.get('codexVersion') is None, 'release.json names a helper the bundle does not carry')
    # The plugin runs alongside the helper. Verify its code against the pinned checkout.
    generated = {'shared/release.json', 'shared/chatgpt-target.json', 'SOURCE_REVISION', 'bin/buzz'}
    if 'bin/codex' in files:
        generated.update({'bin/codex', 'CODEX_LICENSE', 'CODEX_NOTICE'})
    expected = set()
    for directory, dirs, names in os.walk(SOURCE):
        ignored = IGNORE(directory, dirs + names)
        dirs[:] = [name for name in dirs if name not in ignored]
        for name in set(names) - ignored:
            source = pathlib.Path(directory) / name
            relative = source.relative_to(SOURCE).as_posix()
            if relative not in generated:
                expected.add(relative)
                require(content(relative) == source.read_bytes(), 'plugin file differs from source checkout')
    require(set(files) == expected | generated, 'unexpected bundle file')
    return release


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    target = commands.add_parser('target', help='print GHOST_KITCHEN_CHATGPT_TARGET for the CLI build')
    target.add_argument('--manifest', type=pathlib.Path, required=True)
    build = commands.add_parser('package', help='package and verify a bundle')
    build.add_argument('--manifest', type=pathlib.Path, required=True)
    build.add_argument('--binary', type=pathlib.Path, required=True)
    build.add_argument('--codex-archive', type=pathlib.Path, help='official helper archive from fetch-codex-login.py')
    build.add_argument('--codex-notices', type=pathlib.Path, help='directory holding CODEX_LICENSE and CODEX_NOTICE')
    build.add_argument('--revision', required=True)
    build.add_argument('--platform', choices=['darwin', 'linux'], required=True)
    build.add_argument('--arch', choices=['arm64', 'x64'], required=True)
    build.add_argument('--output', type=pathlib.Path, required=True)
    build.add_argument('--allow-unapproved', action='store_true', help='package a proposed manifest for review; never publish it')
    check = commands.add_parser('verify', help='verify a packaged bundle')
    check.add_argument('--manifest', type=pathlib.Path, required=True)
    check.add_argument('--archive', type=pathlib.Path, required=True)
    check.add_argument('--revision')
    check.add_argument('--platform', choices=['darwin', 'linux'])
    check.add_argument('--arch', choices=['arm64', 'x64'])
    check.add_argument('--codex-archive', type=pathlib.Path, help='official helper archive for comparison')
    check.add_argument('--require-approved', action='store_true', help='fail unless the manifest is approved (publishing)')
    args = parser.parse_args(argv)
    try:
        if args.command == 'target':
            print(compiled_target(load_manifest(args.manifest)))
        elif args.command == 'package':
            package(args)
        else:
            release = verify_bundle(args.archive, load_manifest(args.manifest), args.revision,
                                    args.platform, args.arch, args.require_approved, args.codex_archive)
            print(f"verified {args.archive.name}: {release['platform']}-{release['arch']} "
                  f"{release['sourceRevision'][:12]} helper={release['codexVersion'] or 'none'} "
                  f"manifest={release['manifestStatus']}")
    except (ReleaseError, OSError, ValueError, tarfile.TarError) as error:
        print(f'package-paseo-setup: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
