#!/usr/bin/env python3
"""Fetch the manifest-approved official Codex helper archive and notices.

Writes codex-<target>.tar.gz, CODEX_LICENSE and CODEX_NOTICE to --output-dir.
package-paseo-setup.py verifies them again, offline, before it packages them.
"""
import argparse
import hashlib
import importlib.util
import pathlib
import sys
import urllib.request

spec = importlib.util.spec_from_file_location('packager', pathlib.Path(__file__).with_name('package-paseo-setup.py'))
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)


def fetch(url, destination, expected, limit):
    digest = hashlib.sha256()
    size = 0
    try:
        with urllib.request.urlopen(url, timeout=60) as response, destination.open('wb') as output:
            while chunk := response.read(1024 * 1024):
                size += len(chunk)
                if size > limit:
                    raise ValueError(f'{url} exceeds its size limit')
                digest.update(chunk)
                output.write(chunk)
        if digest.hexdigest() != expected:
            raise ValueError(f'{url} does not match the approved digest')
    except BaseException:
        # Never leave an unverified download where the packager could pick it up.
        destination.unlink(missing_ok=True)
        raise


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--manifest', type=pathlib.Path, required=True)
parser.add_argument('--platform', choices=['darwin', 'linux'], required=True)
parser.add_argument('--arch', choices=['arm64', 'x64'], required=True)
parser.add_argument('--output-dir', type=pathlib.Path, required=True)
args = parser.parse_args()
try:
    manifest = packager.load_manifest(args.manifest)
    entry = packager.helper_entry(manifest, args.platform, args.arch)
except packager.ReleaseError as error:
    sys.exit(f'fetch-codex-login: {error}')
version = manifest['codex']['version']
args.output_dir.mkdir(parents=True, exist_ok=True)
name = f"codex-{entry['target']}.tar.gz"
fetch(f'https://github.com/openai/codex/releases/download/{version}/{name}',
      args.output_dir / name, entry['sha256'], packager.ARCHIVE_LIMIT)
for notice, digest in manifest['codex']['notices'].items():
    fetch(f'https://raw.githubusercontent.com/openai/codex/{version}/{notice}',
          args.output_dir / f'CODEX_{notice}', digest, packager.NOTICE_LIMIT)
print(args.output_dir / name)
