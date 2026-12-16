#!/usr/bin/env python3
"""Fetch the pinned official Codex helper and notices for private setup bundles."""
import argparse
import hashlib
import pathlib
import shutil
import tarfile
import tempfile
import urllib.request

VERSION = 'rust-v0.174.0'
DIGESTS = {
    'aarch64-apple-darwin': '129aec211a2fcaffc7292fca4b7d9a413daa87b1cb562b83b31ed3058bb222d0',
    'aarch64-unknown-linux-musl': '0e9d1672dababe7ff0acdb78126d44faefaba7481805e7f1adad6f96e371275f',
    'x86_64-unknown-linux-musl': 'f724403204e9c42ce4d4f7d4a3de15b1d7aadb267cd0dd86e1f8d6e6da54aca1',
}
NOTICES = {
    'LICENSE': 'd17f227e4df5da1600391338865ce0f3055211760a36688f816941d58232d8dc',
    'NOTICE': '9d71575ecfd9a843fc1677b0efb08053c6ba9fd686a0de1a6f5382fd3c220915',
}

def fetch(url, destination, expected, limit):
    digest = hashlib.sha256()
    size = 0
    with urllib.request.urlopen(url, timeout=60) as response, destination.open('wb') as output:
        while chunk := response.read(1024 * 1024):
            size += len(chunk)
            if size > limit:
                raise ValueError('Pinned helper download exceeds its size limit')
            digest.update(chunk)
            output.write(chunk)
    if digest.hexdigest() != expected:
        raise ValueError('Pinned helper download digest mismatch')

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--target', choices=DIGESTS, required=True)
parser.add_argument('--output', type=pathlib.Path, required=True)
args = parser.parse_args()
args.output.parent.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory() as temporary:
    archive = pathlib.Path(temporary) / 'codex.tar.gz'
    filename = f'codex-{args.target}'
    fetch(f'https://github.com/openai/codex/releases/download/{VERSION}/{filename}.tar.gz', archive, DIGESTS[args.target], 150 * 1024 * 1024)
    with tarfile.open(archive) as source:
        member = source.getmember(filename)
        if not member.isfile() or member.size > 512 * 1024 * 1024:
            raise ValueError('Unexpected pinned helper archive layout')
        with source.extractfile(member) as binary, args.output.open('wb') as output:
            shutil.copyfileobj(binary, output)
    args.output.chmod(0o755)
    for name, digest in NOTICES.items():
        fetch(f'https://raw.githubusercontent.com/openai/codex/{VERSION}/{name}', args.output.parent / f'CODEX_{name}', digest, 1024 * 1024)
