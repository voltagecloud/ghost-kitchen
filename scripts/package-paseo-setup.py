#!/usr/bin/env python3
"""Package a revision-matched native plugin and CLI for a private release."""
import argparse
import hashlib
import json
import pathlib
import shutil
import tarfile
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--binary', type=pathlib.Path, required=True)
parser.add_argument('--codex', type=pathlib.Path)
parser.add_argument('--revision', required=True)
parser.add_argument('--platform', choices=['darwin', 'linux'], required=True)
parser.add_argument('--arch', choices=['arm64', 'x64'], required=True)
parser.add_argument('--output', type=pathlib.Path, required=True)
args = parser.parse_args()
if len(args.revision) != 40 or any(c not in '0123456789abcdef' for c in args.revision):
    parser.error('revision must be a full Git SHA')
source = pathlib.Path(__file__).resolve().parents[1] / 'voltage/paseo-setup'
with tempfile.TemporaryDirectory() as temporary:
    root = pathlib.Path(temporary) / 'buzz-setup'
    # Source tests include synthetic credentials and belong only in the checkout.
    shutil.copytree(source, root, ignore=shutil.ignore_patterns(
        "node_modules", ".git", "__pycache__", "test-*.mjs", "test-install.sh",
    ))
    (root / 'bin').mkdir()
    shutil.copyfile(args.binary, root / 'bin/buzz')
    (root / 'bin/buzz').chmod(0o755)
    if args.codex:
        shutil.copyfile(args.codex, root / 'bin/codex')
        (root / 'bin/codex').chmod(0o755)
        for name in ['CODEX_LICENSE', 'CODEX_NOTICE']:
            shutil.copyfile(args.codex.parent / name, root / name)
    (root / 'shared/release.json').write_text(json.dumps({
        'sourceRevision': args.revision,
        'codexSha256': hashlib.sha256(args.codex.read_bytes()).hexdigest() if args.codex else None,
        'codexVersion': 'rust-v0.174.0' if args.codex else None,
        'binarySha256': hashlib.sha256(args.binary.read_bytes()).hexdigest(),
        'platform': args.platform, 'arch': args.arch,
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
