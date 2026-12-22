"""Offline test for terraform-helm.sh: checksum gate before extraction or execution."""
import hashlib
import os
import re
import subprocess
import tarfile
import tempfile
from pathlib import Path

script = Path(__file__).with_name('terraform-helm.sh')
text = script.read_text()
sums = re.findall(r'SUM=([0-9a-f]{64})', text)
assert len(sums) == 2 and '3.17.3' in text


def run(path, *args, home):
    return subprocess.run(['sh', str(path), *args], env=dict(PATH=os.environ['PATH'], HOME=str(home), TMPDIR=str(home)),
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp) / 'home'
    home.mkdir()
    arch = 'arm64' if os.uname().machine in ('aarch64', 'arm64') else 'amd64'
    marker = home / 'ran'
    tarball = home / 'fixture.tar.gz'
    stage = Path(tmp) / 'stage'
    (stage / f'linux-{arch}').mkdir(parents=True)
    fake = stage / f'linux-{arch}' / 'helm'
    fake.write_text(f'#!/bin/sh\ntouch {marker}\necho v3.17.3+gfixture\n')
    fake.chmod(0o755)
    with tarfile.open(tarball, 'w:gz') as tar:
        tar.add(fake, arcname=f'linux-{arch}/helm')
    digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
    dest = home / '.local/helm'

    # Pinned official sums reject the fixture: nothing extracted, nothing run.
    result = run(script, str(tarball), str(dest), home=home)
    assert result.returncode != 0 and 'checksum mismatch' in result.stderr
    assert not dest.exists() and not marker.exists()

    # Same gate on corrupt input (valid tarball bytes flipped) and missing input.
    patched = Path(tmp) / 'patched.sh'
    patched.write_text(re.sub(r'SUM=[0-9a-f]{64}', 'SUM=' + digest, text))
    corrupt = home / 'corrupt.tar.gz'
    corrupt.write_bytes(tarball.read_bytes()[:-8] + b'corrupt!')
    for bad in (corrupt, home / 'absent.tar.gz', home):
        result = run(patched, str(bad), str(dest), home=home)
        assert result.returncode != 0 and not dest.exists() and not marker.exists(), bad
    link = home / 'link.tar.gz'
    link.symlink_to(tarball)
    assert run(patched, str(link), str(dest), home=home).returncode != 0 and not dest.exists()
    # Destination must be inside HOME, and usage is strict.
    assert run(patched, str(tarball), '/usr/local/bin', home=home).returncode != 0
    assert run(patched, str(tarball), str(home / '..' / 'x'), home=home).returncode != 0
    assert run(patched, str(tarball), home=home).returncode != 0
    assert not marker.exists() and not dest.exists()

    outside = Path(tmp) / 'outside'
    outside.mkdir()
    sentinel = outside / 'original'
    sentinel.write_text('unchanged')

    def unsafe(directory):
        assert run(patched, str(tarball), str(directory), home=home).returncode != 0
        assert not marker.exists() and list(outside.iterdir()) == [sentinel]
        assert sentinel.read_text() == 'unchanged' and not os.access(sentinel, os.X_OK)

    dest.parent.symlink_to(outside)
    unsafe(dest)
    dest.parent.unlink()
    dest.parent.mkdir()
    dest.symlink_to(outside)
    unsafe(dest / 'nested')
    dest.unlink()
    dest.mkdir()
    target = dest / 'helm'
    target.mkdir()
    unsafe(dest)
    assert not list(target.iterdir())
    target.rmdir()
    for link in (sentinel, outside, outside / 'missing'):
        target.symlink_to(link)
        unsafe(dest)
        assert target.is_symlink()
        target.unlink()
    os.link(sentinel, target)
    unsafe(dest)
    target.unlink()

    # A matching artifact extracts only the helm binary under the destination and runs it.
    ok = run(patched, str(tarball), str(dest), home=home)
    assert ok.returncode == 0 and ok.stdout.strip() == 'v3.17.3+gfixture', ok.stderr
    assert marker.exists() and [p.name for p in dest.iterdir()] == ['helm']
    assert not [p for p in home.iterdir() if p.name.startswith('terraform-helm.')]
    print('PASS: terraform-helm checksum gate, missing/corrupt/unsafe inputs, scoped install')
