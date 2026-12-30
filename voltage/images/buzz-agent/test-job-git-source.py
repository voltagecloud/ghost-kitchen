"""Offline client/provider test for read-only source snapshots. Synthetic repositories only."""
import email.message
import urllib.request
import urllib.response
import hashlib
import json
import os
from pathlib import Path
import io
import re
import runpy
import socket
import subprocess
import sys
import tempfile
import threading
import contextlib
import time
from unittest.mock import patch

source = Path(os.environ.get('JOB_GIT_UNDER_TEST') or '/usr/local/bin/buzz-job-git')
if not source.exists():
    source = Path(__file__).with_name('job-git.py')
lib = runpy.run_path(str(source))
Forge, Refused = lib['Forge'], lib['Refused']
parse_sources, install_source = lib['parse_sources'], lib['install_source']
IDENT = ['-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com', '-c', 'commit.gpgsign=false']


def refused(fn, *args, **kw):
    try:
        fn(*args, **kw)
    except Refused:
        return
    raise AssertionError('unsafe source request accepted')


def git(path, *args, data=None):
    return subprocess.run(['git', '-C', str(path), *args], input=data, check=True, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL).stdout


def sha(path, *args):
    return git(path, *args).decode().strip()


def commit(path, message):
    git(path, *IDENT, 'add', '-A')
    git(path, *IDENT, 'commit', '-q', '--allow-empty', '-m', message)
    return sha(path, 'rev-parse', 'HEAD')


def publish_bare(work, bare):
    git(work.parent, 'clone', '-q', '--bare', str(work), str(bare))
    git(bare, 'config', 'uploadpack.allowAnySHA1InWant', 'true')


class Local(Forge):
    """Real Git over file URLs. The GitHub API answers come from the synthetic bare repositories."""
    remotes = {}
    prs = {}

    def git(self, *args, **kw):
        self.env.update(PATH=os.environ['PATH'], GIT_ALLOW_PROTOCOL='file')
        return super().git(*args, **kw)

    def source_url(self, repo):
        return self.remotes[repo].as_uri()

    def api(self, path, body=None):
        self.live()
        parts = path.split('/')
        if path == 'user':
            return {'id': 23}
        if parts[:1] == ['repos'] and parts[3] == 'pulls':
            repo = parts[1] + '/' + parts[2]
            if body is not None:
                assert len(parts) == 4 and body['draft'] is True
                created_number = 9001
                self.prs[(repo, created_number)] = dict(
                    state='open', draft=True, merged=False, number=created_number,
                    user={'id': 23},
                    base={'ref': body['base'], 'repo': {'full_name': repo}},
                    head={'sha': sha(self.remotes[repo], 'rev-parse', 'refs/heads/' + body['head']),
                          'ref': body['head'], 'repo': {'full_name': repo}},
                )
                return {'number': created_number}
            return dict(self.prs[(repo, int(parts[4]))])
        if parts[:1] == ['repos'] and parts[3] == 'compare':
            repo, spec = parts[1] + '/' + parts[2], '/'.join(parts[4:])
            base, head = spec.split('...')
            bare = self.remotes[repo]
            base_ref = base if re.fullmatch(r'[a-f0-9]{40}', base) else 'refs/heads/' + base
            return dict(base_commit={'sha': sha(bare, 'rev-parse', base_ref)},
                        merge_base_commit={'sha': sha(bare, 'merge-base', base_ref, head)})
        raise AssertionError(path)


def pull_record(repo, number, head, base, **extra):
    record = dict(state='open', draft=False, number=number, merged=False, base={'ref': base, 'repo': {'full_name': repo}},
                  head={'sha': head, 'ref': 'feature', 'repo': {'full_name': repo}})
    record.update(extra)
    return record


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    key = root / 'sign'
    key.write_text('not-a-real-key: this test never signs\n')

    # Terraform stand-in: PR is behind master, master has unrelated newer commits, binary data and modes.
    tf = root / 'tf-work'
    tf.mkdir()
    git(tf, 'init', '-q', '-b', 'master')
    (tf / 'a.txt').write_text('one\n')
    (tf / 'run.sh').write_text('#!/bin/sh\n')
    (tf / 'gone.txt').write_text('remove me\n')
    (tf / 'blob.bin').write_bytes(bytes(range(256)) * 64)
    (tf / '.gitmodules').write_text('[submodule "dep"]\n\tpath = dep\n\turl = ' + (root / 'nowhere').as_uri() + '\n')
    (tf / 'dep').mkdir()
    git(tf, 'add', '-A')
    git(tf, 'update-index', '--add', '--cacheinfo', '160000,' + 'c' * 40 + ',dep')
    commit(tf, 'older history')
    (tf / 'a.txt').write_text('one\ntwo\n')
    merge_base = commit(tf, 'merge base')
    git(tf, 'checkout', '-q', '-b', 'feature')
    (tf / 'a.txt').write_text('one\ntwo\nthree\n')
    (tf / 'run.sh').chmod(0o755)
    (tf / 'gone.txt').unlink()
    (tf / 'blob.bin').write_bytes(bytes(reversed(range(256))) * 64)
    (tf / 'new.bin').write_bytes(b'\0\1\2\3' * 1000)
    commit(tf, 'pr one')
    (tf / 'a.txt').write_text('one\ntwo\nthree\nfour\n')
    pr_head = commit(tf, 'pr two')
    git(tf, 'checkout', '-q', 'master')
    (tf / 'unrelated.txt').write_text('newer master\n')
    commit(tf, 'master moves 1')
    (tf / 'other.txt').write_text('and again\n')
    master_tip = commit(tf, 'master moves 2')
    tf_bare = root / 'tf.git'
    publish_bare(tf, tf_bare)
    git(tf_bare, 'update-ref', 'refs/heads/feature', pr_head)

    buzz = root / 'buzz-work'
    buzz.mkdir()
    git(buzz, 'init', '-q', '-b', 'main')
    (buzz / 'x').write_text('x\n')
    commit(buzz, 'first')
    (buzz / 'x').write_text('y\n')
    buzz_commit = commit(buzz, 'second')
    git(buzz, *IDENT, 'tag', '-a', '-m', 'release', 'v1')
    tag_object = sha(buzz, 'rev-parse', 'v1')
    publish_bare(buzz, root / 'buzz.git')

    proj = root / 'proj-work'
    proj.mkdir()
    git(proj, 'init', '-q', '-b', 'main')
    (proj / 'sample').write_text('0')
    commit(proj, 'project')
    publish_bare(proj, root / 'proj.git')

    Local.remotes = {'org/tf': tf_bare, 'org/buzz': root / 'buzz.git', 'org/project': root / 'proj.git'}
    Local.prs = {('org/tf', 1344): pull_record('org/tf', 1344, pr_head, 'master')}
    sources = {
        'tf-pr': dict(repository='org/tf', pull=dict(number=1344, head=pr_head, base='master')),
        'tf-head': dict(repository='org/tf', commit=pr_head),
        'buzz': dict(repository='org/buzz', commit=buzz_commit),
    }

    def make(name, **settings):
        private = root / ('private-' + name)
        private.mkdir()
        base = dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                    branch='order-up/pa-abcd-abcd', token='disposable-fixture',
                    identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text()))
        forge = Local(private, dict(base, **settings))
        forge.url = Local.remotes['org/project'].as_uri()
        forge.remote = Local.remotes['org/project']
        return forge

    def fetch_source(forge, sid, target, **override):
        pack = tempfile.TemporaryFile()
        info = forge.dispatch({'action': 'source', 'id': sid}, b'', pack)
        pack.seek(0)
        info.update(override)
        install_source(target, info, pack)
        return info

    # Use real source and target fetches, checking the environment at the process boundary.
    Local.remotes['example-user/source'] = tf_bare
    grants = {'example-org': 'target-fixture', 'example-user': 'source-fixture'}
    mixed = make('mixed', repository='example-org/project', tokens=grants,
                 sources={'cross': dict(repository='example-user/source', commit=pr_head)})
    fetched = set()

    def checked_execute(args, env, cwd, *rest, **kwargs):
        if 'GH_TOKEN' in env:
            owner = 'example-user' if tf_bare.as_uri() in args else 'example-org'
            assert env['GH_TOKEN'] == grants[owner]
            assert 'credential.useHttpPath=true' in args
            assert sha(cwd, 'config', '--get', 'http.followRedirects') == 'false'
            fetched.add(owner)
        return lib['execute'](args, env, cwd, *rest, **kwargs)

    with patch.dict(Forge.git.__globals__, execute=checked_execute):
        fetch_source(mixed, 'cross', root / 'mixed-out')
        mixed.fetch('main')
    assert fetched == set(grants)

    # Simulate HTTPS below urllib's redirect handler. Even same-host redirects
    # must not replay the Authorization header against another repository.
    requests = []

    def respond(handler, request):
        owner = request.full_url.split('/')[4]
        requests.append(owner)
        assert request.get_header('Authorization') == 'Bearer ' + grants[owner]
        headers = email.message.Message()
        redirect = owner == 'example-org'
        if redirect:
            headers['Location'] = 'https://api.github.com/repos/example-user/source'
        response = urllib.response.addinfourl(io.BytesIO(b'{}'), headers, request.full_url,
                                              302 if redirect else 200)
        response.msg = 'Found' if redirect else 'OK'
        return response

    with patch.object(urllib.request.HTTPSHandler, 'https_open', respond):
        refused(Forge.api, mixed, 'repos/example-org/project')
        assert Forge.api(mixed, 'repos/example-user/source') == {}
    assert requests == ['example-org', 'example-user']

    forge = make('main', sources=sources)
    status = forge.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())
    assert status['sources'] == ['buzz', 'tf-head', 'tf-pr']

    # Default deny: no policy, an empty policy and a different ID all refuse.
    for denied in (make('none'), make('empty', sources={})):
        assert 'sources' not in denied.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())
        refused(fetch_source, denied, 'tf-pr', root / 'deny')
    assert not (root / 'deny').exists()

    # Pull request snapshot: shallow head alone is not enough, and nothing newer is shipped.
    out = root / 'pr'
    info = fetch_source(forge, 'tf-pr', out)
    assert info['kind'] == 'pull' and info['head'] == pr_head and info['merge_base'] == merge_base
    assert info['base_commit'] == master_tip and info['commits'] == 2
    assert sha(out, 'rev-parse', 'HEAD') == pr_head and sha(out, 'rev-parse', 'refs/source/merge-base') == merge_base
    assert sha(out, 'rev-list', '--count', '--all') == '3'
    for newer in (master_tip, sha(tf_bare, 'rev-parse', master_tip + '~1')):
        assert subprocess.run(['git', '-C', str(out), 'cat-file', '-e', newer], stderr=subprocess.DEVNULL).returncode
    assert sha(out, 'config', 'core.hooksPath') == '/dev/null'
    assert git(out, 'ls-files', '-s', 'dep').startswith(b'160000') and not any((out / 'dep').iterdir())
    assert not subprocess.run(['git', '-C', str(out), 'remote'], stdout=subprocess.PIPE).stdout
    diff = git(out, 'diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
               merge_base, pr_head)
    assert hashlib.sha256(diff).hexdigest() == info['diff_sha256'] and len(diff) == info['diff_bytes']
    assert b'new mode 100755' in diff and b'GIT binary patch' in diff and b'deleted file mode' in diff
    # Same bytes as the full-graph three-dot diff from the origin.
    assert git(tf_bare, 'diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
               master_tip + '...' + pr_head) == diff
    # Snapshot equivalence: the diff on the merge base is exactly the head tree.
    index = root / 'index'
    env = dict(os.environ, GIT_INDEX_FILE=str(index))
    for args, data in ((['read-tree', merge_base], None), (['apply', '--cached', '--binary'], diff)):
        subprocess.run(['git', '-C', str(out), *args], env=env, input=data, check=True)
    assert subprocess.run(['git', '-C', str(out), 'write-tree'], env=env, check=True,
                          stdout=subprocess.PIPE).stdout.decode().strip() == info['tree']
    # A replacement keeps unrelated newer master commits: apply the same diff to the current master.
    newer = root / 'replacement'
    git(root, 'clone', '-q', '--branch', 'master', str(tf_bare), str(newer))
    subprocess.run(['git', '-C', str(newer), 'apply', '--binary', '--index', '-'], input=diff, check=True)
    assert (newer / 'unrelated.txt').read_text() == 'newer master\n' and (newer / 'other.txt').exists()
    assert (newer / 'a.txt').read_text().endswith('four\n') and not (newer / 'gone.txt').exists()
    assert (newer / 'blob.bin').read_bytes() == bytes(reversed(range(256))) * 64
    assert git(newer, 'ls-files', '-s', 'run.sh').startswith(b'100755')

    # Exact commit pairs: tools and PR head, one private-repository stand-in, no history beyond the commit.
    head_dir = root / 'head'
    commit_info = fetch_source(forge, 'tf-head', head_dir)
    assert commit_info['kind'] == 'commit' and sha(head_dir, 'rev-parse', 'HEAD') == pr_head
    assert sha(head_dir, 'rev-list', '--count', '--all') == '1'
    other = root / 'buzz-out'
    fetch_source(forge, 'buzz', other)
    assert (other / 'x').read_text() == 'y\n' and sha(other, 'rev-parse', 'HEAD') == buzz_commit

    # Source objects never enter the signing repository, and scratch space is removed.
    for oid in (pr_head, buzz_commit, merge_base):
        assert subprocess.run(['git', '-C', str(forge.root), 'cat-file', '-e', oid],
                              stderr=subprocess.DEVNULL).returncode
    assert not [p for p in forge.root.iterdir() if p.name.startswith('tmp')]
    assert not (forge.root / 'key').read_text().startswith('disposable')

    # Malformed, unknown and extended requests.
    pack = tempfile.TemporaryFile()
    for bad in (None, 7, '', 'TF-PR', '../tf-pr', 'tf-pr ', 'tf-pr\n', 'unknown', 'a' * 64, ['tf-pr'], {'x': 1}):
        refused(forge.dispatch, {'action': 'source', 'id': bad}, b'', pack)
    refused(forge.dispatch, {'action': 'source'}, b'', pack)
    for extra in (dict(pr=31), dict(length=1), dict(parent=pr_head), dict(tree='0' * 40), dict(message='x'),
                  dict(repository='org/project'), dict(url='https://example.com/x.git')):
        refused(forge.dispatch, dict({'action': 'source', 'id': 'tf-pr'}, **extra), b'', pack)
    # A read grant cannot be used for publication or checkout of the assigned repository.
    for action in ('publish', 'checkout', 'status'):
        refused(forge.dispatch, {'action': action, 'id': 'tf-pr', 'pr': None, 'parent': pr_head,
                                 'tree': info['tree'], 'message': 'x', 'body': 'x'}, b'', pack)
    assert sha(forge.remote, 'for-each-ref', '--format=%(refname)') == 'refs/heads/main'

    # Policy validation: only exact shapes.
    good_pull = sources['tf-pr']
    for bad in ([], {'a': []}, {'A': good_pull}, {'../x': good_pull}, {'a': dict(good_pull, extra=1)},
                {'a': dict(repository='org/tf')}, {'a': dict(repository='org/tf', commit='abc')},
                {'a': dict(repository='org/tf', commit=pr_head, pull=good_pull['pull'])},
                {'a': dict(repository='https://evil.example/x', commit=pr_head)},
                {'a': dict(repository='org/..', commit=pr_head)}, {'a': dict(repository='../tf', commit=pr_head)},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], number='1344'))},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], number=True))},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], number=0))},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], head='abc'))},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], base='../x'))},
                {'a': dict(repository='org/tf', pull=dict(good_pull['pull'], base='-x'))},
                {'a': dict(repository='org/tf', pull={'number': 1, 'head': pr_head})},
                {str(i): good_pull for i in range(33)}):
        refused(parse_sources, bad)
    refused(make, 'bad-policy', sources={'a': dict(repository='org/tf')})
    assert parse_sources(None) == {} and parse_sources({}) == {}

    # Moved head, mismatched metadata and ambiguous base are refused.
    def one_off(record, policy=None, name='x'):
        saved = Local.prs[('org/tf', 1344)]
        Local.prs[('org/tf', 1344)] = record
        try:
            refused(fetch_source, make(name, sources={'tf-pr': policy or sources['tf-pr']}), 'tf-pr', root / name)
        finally:
            Local.prs[('org/tf', 1344)] = saved
        assert not (root / name).exists()

    moved = '1' * 40
    one_off(pull_record('org/tf', 1344, moved, 'master'), name='api-moved')
    one_off(pull_record('org/tf', 1344, pr_head, 'master'), dict(repository='org/tf', pull=dict(
        number=1344, head=moved, base='master')), name='policy-moved')
    one_off(pull_record('org/tf', 1344, pr_head, 'main'), name='wrong-base')
    one_off(pull_record('org/tf', 1344, pr_head, 'master', state='closed'), name='closed')
    one_off(pull_record('org/tf', 1344, pr_head, 'master', merged=True), name='merged')
    one_off(dict(pull_record('org/tf', 1344, pr_head, 'master'), number=1345), name='number')
    fork = pull_record('org/tf', 1344, pr_head, 'master')
    fork['head']['repo'] = {'full_name': 'stranger/tf'}
    one_off(fork, name='fork')
    gone = pull_record('org/tf', 1344, pr_head, 'master')
    gone['head']['repo'] = None
    one_off(gone, name='deleted-fork')
    # A draft PR is allowed, since it is read-only and the policy pins the exact head.
    fetch_source(make('draft', sources={'tf-pr': sources['tf-pr']}), 'tf-pr', root / 'draft-ok')
    # An annotated tag object is not an immutable commit.
    assert tag_object != buzz_commit
    refused(fetch_source, make('tag', sources={'t': dict(repository='org/buzz', commit=tag_object)}), 't', root / 'tag-out')
    # Nonexistent commit, moved remote branch and policy for an unrelated branch name.
    refused(fetch_source, make('nocommit', sources={'c': dict(repository='org/tf', commit='2' * 40)}), 'c', root / 'nocommit')
    refused(fetch_source, make('branch', sources={'t': dict(repository='org/tf', pull=dict(
        number=1344, head=pr_head, base='missing'))}), 't', root / 'branch')
    # The base advanced after the API answered.
    class Racy(Local):
        def api(self, path, body=None):
            result = super().api(path, body)
            if 'compare' in path:
                result['base_commit'] = {'sha': '3' * 40}
            return result
    racy = Racy(root / 'private-main', dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                branch='order-up/pa-abcd-abcd', token='disposable-fixture', sources={'tf-pr': sources['tf-pr']},
                identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    refused(fetch_source, racy, 'tf-pr', root / 'racy')

    # Ambiguous merge base: a criss-cross merge has two best common ancestors.
    cc = root / 'cc-work'
    cc.mkdir()
    git(cc, 'init', '-q', '-b', 'master')
    (cc / 'f').write_text('0\n')
    commit(cc, 'root')
    git(cc, 'checkout', '-q', '-b', 'feat')
    (cc / 'f1').write_text('1\n')
    commit(cc, 'feat a')
    git(cc, 'checkout', '-q', 'master')
    (cc / 'm1').write_text('1\n')
    commit(cc, 'master a')
    git(cc, 'branch', 'feat2', 'feat')
    git(cc, 'checkout', '-q', 'feat')
    git(cc, *IDENT, 'merge', '-q', '--no-ff', '-m', 'feat takes master a', 'master')
    git(cc, 'checkout', '-q', 'master')
    git(cc, *IDENT, 'merge', '-q', '--no-ff', '-m', 'master takes feat a', 'feat2')
    (cc / 'z').write_text('z\n')
    git(cc, 'checkout', '-q', 'feat')
    (cc / 'fz').write_text('z\n')
    commit(cc, 'feat later')
    cc_head = sha(cc, 'rev-parse', 'HEAD')
    publish_bare(cc, root / 'cc.git')
    assert len(sha(cc, 'merge-base', '--all', 'master', 'feat').split()) == 2
    Local.remotes['org/cc'] = root / 'cc.git'
    Local.prs[('org/cc', 7)] = pull_record('org/cc', 7, cc_head, 'master')
    refused(fetch_source, make('cc', sources={'cc': dict(repository='org/cc', pull=dict(
        number=7, head=cc_head, base='master'))}), 'cc', root / 'cc-out')

    # Deep history: the merge base is not a root and sits past the first depth cutoff on both sides.
    def deep_repo(name, side=63, base_extra=0, mutate=None):
        w = root / (name + '-work')
        w.mkdir()
        git(w, 'init', '-q', '-b', 'master')
        (w / 'f').write_text('0\n')
        commit(w, 'root')
        (w / 'f').write_text('1\n')
        mb = commit(w, 'base parent')
        (w / 'f').write_text('2\n')
        mb = commit(w, 'merge base')
        git(w, 'checkout', '-q', '-b', 'feature')
        for i in range(side):
            (w / 'p').write_text(str(i))
            commit(w, 'p%d' % i)
        head = sha(w, 'rev-parse', 'HEAD')
        git(w, 'checkout', '-q', 'master')
        for i in range(side + base_extra):
            (w / 'm').write_text(str(i))
            commit(w, 'm%d' % i)
        publish_bare(w, root / (name + '.git'))
        git(root / (name + '.git'), 'update-ref', 'refs/heads/feature', head)
        Local.remotes['org/' + name] = root / (name + '.git')
        Local.prs[('org/' + name, 9)] = pull_record('org/' + name, 9, head, 'master')
        return mb, head, dict(repository='org/' + name, pull=dict(number=9, head=head, base='master'))

    deep_base, deep_head, deep_policy = deep_repo('deep')
    deep_forge = make('deep', sources={'deep': deep_policy})
    deep_info = fetch_source(deep_forge, 'deep', root / 'deep-out')
    assert deep_info['merge_base'] == deep_base and deep_info['shallow'] == [deep_base]
    assert sha(root / 'deep-out', 'rev-list', '--count', '--all') == str(deep_info['commits'] + 1)

    # The PR advances after the first metadata read and during the fetch: the pack is not released.
    class Moving(Local):
        calls = 0

        def git(self, *args, **kw):
            if 'fetch' in args and self.calls == 0:
                self.calls += 1
                Local.prs[('org/tf', 1344)] = pull_record('org/tf', 1344, '7' * 40, 'master')
            return super().git(*args, **kw)
    moving = Moving(root / 'private-main', dict(expires=int(time.time()) + 3600, repository='org/project', base='main',
                    branch='order-up/pa-abcd-abcd', token='disposable-fixture', sources={'tf-pr': sources['tf-pr']},
                    identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=key.read_text())))
    saved_pr = Local.prs[('org/tf', 1344)]
    try:
        refused(fetch_source, moving, 'tf-pr', root / 'moving-out')
    finally:
        Local.prs[('org/tf', 1344)] = saved_pr
    assert moving.calls == 1 and not (root / 'moving-out').exists()

    # Unequal criss-cross: a second best base is hidden past the depth cutoff on a longer path.
    xc = root / 'xc-work'
    xc.mkdir()
    git(xc, 'init', '-q', '-b', 'master')
    (xc / 'f').write_text('0\n')
    r0 = commit(xc, 'root')
    git(xc, 'checkout', '-q', '-b', 'a')
    (xc / 'a').write_text('a\n')
    a1 = commit(xc, 'a1')
    git(xc, 'checkout', '-q', '-b', 'b', r0)
    (xc / 'b').write_text('b\n')
    b1 = commit(xc, 'b1')

    def chain(branch, start, count, label):
        git(xc, 'checkout', '-q', '-B', branch, start)
        for i in range(count):
            (xc / label).write_text(str(i))
            commit(xc, label + str(i))
        return sha(xc, 'rev-parse', 'HEAD')
    top_t = chain('tchain', b1, 100, 't')
    top_h = chain('hchain', b1, 100, 'h')
    git(xc, 'checkout', '-q', '-B', 'master', a1)
    git(xc, *IDENT, 'merge', '-q', '--no-ff', '-m', 'base merge', top_t)
    git(xc, 'checkout', '-q', '-B', 'feature', a1)
    git(xc, *IDENT, 'merge', '-q', '--no-ff', '-m', 'head merge', top_h)
    xc_head = sha(xc, 'rev-parse', 'HEAD')
    assert set(sha(xc, 'merge-base', '--all', 'master', 'feature').split()) == {a1, b1}
    publish_bare(xc, root / 'xc.git')
    Local.remotes['org/xc'] = root / 'xc.git'
    Local.prs[('org/xc', 3)] = pull_record('org/xc', 3, xc_head, 'master')
    xc_policy = dict(repository='org/xc', pull=dict(number=3, head=xc_head, base='master'))
    refused(fetch_source, make('xc', sources={'xc': xc_policy}), 'xc', root / 'xc-out')
    # With the depth ladder cut to the first rung the answer cannot be proven, so it is refused too.
    xc_forge = make('xc-short', sources={'xc': xc_policy})
    with patch.dict(xc_forge.source.__globals__, {'SOURCE_DEPTHS': (64,)}):
        refused(fetch_source, xc_forge, 'xc', root / 'xc-short-out')

    # The listing is written to a size-limited file, so an oversized commit list is refused while it is read.
    wide_forge = make('wide', sources=sources)
    with patch.dict(wide_forge.source.__globals__, {'MAX_BOUNDARY_BYTES': 100}):
        refused(fetch_source, wide_forge, 'tf-pr', root / 'wide-out')
    assert not (root / 'wide-out').exists()

    # Size bound and fetch bound.
    small = make('small', sources=sources)
    with patch.dict(small.source.__globals__, {'MAX_SOURCE_PACK': 1024}):
        refused(fetch_source, small, 'tf-head', root / 'small-out')
    with patch.dict(small.source.__globals__, {'MAX_SOURCE_DIFF': 10}):
        refused(fetch_source, small, 'tf-pr', root / 'small-diff')
    with patch.dict(small.source.__globals__, {'MAX_SOURCE_COMMITS': 1}):
        refused(fetch_source, small, 'tf-pr', root / 'too-many')
    refused(lib['transfer'], tempfile.TemporaryFile(), tempfile.TemporaryFile(), 2048, 1024)

    # Expired grant.
    expired = make('expired', sources=sources)
    expired.expires = 1
    refused(fetch_source, expired, 'tf-head', root / 'expired-out')

    # Client-side verification and placement refuse tampered or unsafe input.
    def fresh(sid, tail):
        pack = tempfile.TemporaryFile()
        info = forge.dispatch({'action': 'source', 'id': sid}, b'', pack)
        pack.seek(0)
        return info, pack

    # Expire during the last operation, after its own entry-time grant check.
    for sid in ('tf-head', 'tf-pr'):
        late = make('late-' + sid, sources=sources)
        original_git, original_api = late.git, late.api
        packed = False

        def finish_git(*args, **kwargs):
            global packed
            result = original_git(*args, **kwargs)
            if args[0] == 'pack-objects':
                packed = True
                if sid == 'tf-head':
                    late.expires = 0
            return result

        def finish_api(*args, **kwargs):
            result = original_api(*args, **kwargs)
            if packed:
                late.expires = 0
            return result

        late.git, late.api = finish_git, finish_api
        with tempfile.TemporaryFile() as pack:
            refused(late.dispatch, dict(action='source', id=sid), b'', pack)
            assert packed and late.expires == 0 and pack.tell() > 0

    # Simulate a slow reader and a reader that stops entirely. A short pack
    # must never leave even a .git directory on the client.
    for blocked in (False, True):
        slow = make('slow-' + str(blocked), sources=sources)
        info, pack = fresh('tf-head', 'slow')
        wire = io.BytesIO()

        class Reader:
            def setblocking(self, enabled):
                assert not enabled

            def send(self, data):
                if wire.tell() == 0:
                    return wire.write(data)
                if blocked:
                    raise BlockingIOError
                slow.expires = 0
                return wire.write(data[:8])

        def wait(read, write, errors, timeout):
            assert 0 < timeout <= 2
            slow.expires = 0
            return [], write, []

        slow.expires = time.time() + 2
        with patch('select.select', side_effect=wait) as poll:
            refused(lib['send_source'], Reader(), slow, info, pack)
            assert poll.call_count == int(blocked)
        wire.seek(0)
        assert lib['receive'](wire) == info
        assert len(wire.getbuffer()) - wire.tell() == (0 if blocked else 8)
        refused(install_source, root / 'partial', info, wire)
        assert not (root / 'partial').exists()

    # The same slow and blocked readers through the real request handler, so a
    # handler that bypasses send_source (ordinary buffered transfer) is caught.
    for blocked in (False, True):
        late = make('handled-' + str(blocked), sources=sources)
        late.expires = time.time() + 5
        client, served = socket.socketpair()
        sent = []

        class Proxy:
            def __getattr__(self, name):
                return getattr(served, name)

            def setblocking(self, enabled):
                assert not enabled

            def send(self, data):
                sent.append(len(data))
                if len(sent) == 1:
                    return served.send(data)
                if blocked:
                    raise BlockingIOError
                late.expires = 0
                return served.send(data[:8])

        def wait(read, write, errors, timeout):
            late.expires = 0
            return [], write, []

        request = json.dumps(dict(action='source', id='tf-head')).encode() + b'\n'
        client.sendall(request)
        with patch.dict(lib['handle'].__globals__, peer=lambda *a: None), \
                patch('select.select', side_effect=wait):
            refused(lib['handle'], Proxy(), late)
        served.close()
        with client, client.makefile('rb') as reply:
            head = lib['receive'](reply)
            assert 'error' not in head and head['size'] > 8
            tail = reply.read()
        assert len(tail) == (0 if blocked else 8) and len(sent) == 2, (blocked, sent)
        refused(install_source, root / 'handled-partial', head, io.BytesIO(tail))
        assert not (root / 'handled-partial').exists()

    shared = root / 'shared'
    shared.mkdir()
    git(shared, 'init', '-q')
    (shared / 'dir').mkdir()
    for i in range(32):
        (shared / 'dir' / str(i)).write_bytes(b'abc')
    shared_head = commit(shared, 'shared blob')
    data = git(shared, 'pack-objects', '--stdout', '--revs', data=(shared_head + '\n').encode())
    snapshot = dict(kind='commit', commit=shared_head, shallow=[shared_head], size=len(data),
                    tree=sha(shared, 'rev-parse', 'HEAD^{tree}'))
    target = root / 'bounded'
    for limits in (dict(MAX_CHECKOUT_BYTES=95), dict(MAX_CHECKOUT_ENTRIES=32), dict(MAX_TREE_LISTING=128)):
        with patch.dict(install_source.__globals__, limits):
            refused(install_source, target, snapshot, io.BytesIO(data))
            assert not target.exists()
    with patch.dict(install_source.__globals__, MAX_CHECKOUT_BYTES=96, MAX_CHECKOUT_ENTRIES=33):
        install_source(target, snapshot, io.BytesIO(data))
        assert sum(p.stat().st_size for p in (target / 'dir').iterdir()) == 96
    for invalid in (b'broken', b'bad\0', b'100644 blob ' + b'a' * 40 + b' -\tx\0',
                    b'100644 blob ' + b'a' * 40 + b' 1\t\0'):
        refused(lib['check_tree'], invalid)

    for field, value in (('tree', '4' * 40), ('diff_sha256', '5' * 64), ('commits', 9), ('merge_base_tree', '6' * 40)):
        info2, pack2 = fresh('tf-pr', field)
        refused(install_source, root / ('tamper-' + field), dict(info2, **{field: value}), pack2)
    info3, pack3 = fresh('tf-pr', 'incomplete')
    refused(install_source, root / 'tamper-size', dict(info3, size=info3['size'] + 10), pack3)
    subprocess.run(['git', 'init', '-q', str(root / 'work-tree')], check=True)
    info4, pack4 = fresh('tf-head', 'inside')
    refused(install_source, root / 'work-tree' / 'src', info4, pack4)
    assert not (root / 'work-tree' / 'src').exists()
    info5, pack5 = fresh('tf-head', 'exists')
    (root / 'exists').mkdir()
    try:
        install_source(root / 'exists', info5, pack5)
    except FileExistsError:
        pass
    else:
        raise AssertionError('existing directory reused')
    # The real client and socket protocol, including the command line.
    sock = root / 'job-git.sock'
    server = socket.socket(socket.AF_UNIX)
    server.bind(str(sock))
    server.listen(4)

    def serve_once(forge):
        conn, _ = server.accept()
        with conn:
            lib['handle'](conn, forge)

    def run_cli(*argv, forge=forge):
        worker = threading.Thread(target=serve_once, args=(forge,))
        worker.start()
        out = io.StringIO()
        with patch.dict(lib['client'].__globals__, {'CLIENT': str(sock), 'peer': lambda *a: None}), \
                patch.object(sys, 'argv', ['buzz-job-git', *argv]), contextlib.redirect_stdout(out):
            try:
                lib['client']()
            finally:
                worker.join()
        return out.getvalue()

    cli_dir = root / 'cli-pr'
    reply = json.loads(run_cli('source', 'tf-pr', str(cli_dir)))
    assert reply['merge_base'] == merge_base and sha(cli_dir, 'rev-parse', 'HEAD') == pr_head
    assert 'pr' not in reply and 'token' not in json.dumps(reply) and str(root) not in json.dumps(reply)
    assert json.loads(run_cli('status'))['sources'] == ['buzz', 'tf-head', 'tf-pr']
    try:
        run_cli('source', 'not-approved', str(root / 'cli-denied'))
    except Refused as error:
        assert 'not approved' in str(error)
    else:
        raise AssertionError('unapproved source served')
    assert not (root / 'cli-denied').exists()
    try:
        run_cli('source', 'tf-pr', str(root / 'cli-denied'), forge=make('cli-none'))
    except Refused:
        pass
    else:
        raise AssertionError('default deny failed')

    # --- General read-only PR import by number (`source-pr`) ---
    # Non-default target repo: voltagecloud/frontend-turbo with #2903 (teammate, non-OrderUp branch),
    # draft, closed unmerged, merged (true merge + squash merge), and deleted branch via refs/pull/<N>/head.
    ft_key = root / 'ft-sign'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(ft_key)], check=True)
    ft_signers = root / 'ft-signers'
    ft_signers.write_text('fixture@example.com ' + ft_key.with_suffix('.pub').read_text())

    ft = root / 'ft-work'
    ft.mkdir()
    git(ft, 'init', '-q', '-b', 'main')
    (ft / 'checkout.tsx').write_text('export const v = 0;\n')
    commit(ft, 'initial')
    (ft / 'checkout.tsx').write_text('export const v = 1;\n')
    ft_mb = commit(ft, 'base before 2903')
    # Teammate non-OrderUp branch for #2903
    git(ft, 'checkout', '-q', '-b', 'teammate/checkout-2903')
    (ft / 'checkout.tsx').write_text('export const v = 2;\nexport const pr2903 = true;\n')
    commit(ft, 'wip checkout')
    (ft / 'checkout.test.tsx').write_text('expect(pr2903).toBe(true);\n')
    pr2903_head = commit(ft, 'add checkout tests')
    # Draft PR #2904
    git(ft, 'checkout', '-q', '-b', 'alice/draft-2904', ft_mb)
    (ft / 'draft.txt').write_text('draft work\n')
    pr2904_head = commit(ft, 'draft commit')
    # Closed unmerged PR #2905 with deleted branch (only refs/pull/2905/head remains)
    git(ft, 'checkout', '-q', '-b', 'bob/closed-2905', ft_mb)
    (ft / 'closed.txt').write_text('closed work\n')
    pr2905_head = commit(ft, 'closed commit')
    # True-merged PR #2906 (head becomes ancestor of main, branch deleted, base.sha preserved)
    git(ft, 'checkout', '-q', '-b', 'carol/merged-2906', ft_mb)
    (ft / 'merged.txt').write_text('merged work\n')
    pr2906_head = commit(ft, 'merged commit')
    # Deleted branch PR #2907 where only exact object remains (no refs/pull/2907/head)
    git(ft, 'checkout', '-q', '-b', 'dave/obj-only-2907', ft_mb)
    (ft / 'objonly.txt').write_text('object only\n')
    pr2907_head = commit(ft, 'object-only commit')

    git(ft, 'checkout', '-q', 'main')
    git(ft, *IDENT, 'merge', '-q', '--no-ff', '-m', 'Merge PR #2906', 'carol/merged-2906')
    (ft / 'newer-main.txt').write_text('main advanced\n')
    ft_main_tip = commit(ft, 'newer main commit')

    ft_bare = root / 'ft.git'
    publish_bare(ft, ft_bare)
    # Set GitHub-style PR refs for #2903, #2904, #2905, #2906; delete head branches for #2905, #2906, #2907.
    git(ft_bare, 'update-ref', 'refs/pull/2903/head', pr2903_head)
    git(ft_bare, 'update-ref', 'refs/pull/2904/head', pr2904_head)
    git(ft_bare, 'update-ref', 'refs/pull/2905/head', pr2905_head)
    git(ft_bare, 'update-ref', 'refs/pull/2906/head', pr2906_head)
    for gone_branch in ('bob/closed-2905', 'carol/merged-2906', 'dave/obj-only-2907'):
        git(ft_bare, 'update-ref', '-d', 'refs/heads/' + gone_branch)
    # Ensure #2907 has neither branch nor refs/pull/2907/head (object-only fallback via allowAnySHA1InWant).
    assert not git(ft_bare, 'for-each-ref', 'refs/heads/dave/obj-only-2907', 'refs/pull/2907/head')

    ft_repo = 'voltagecloud/frontend-turbo'
    Local.remotes[ft_repo] = ft_bare
    def pr_record(number, head_sha, head_ref, *, state='open', draft=False, merged=False, user_id=99):
        return dict(
            state=state, draft=draft, merged=merged, number=number,
            user={'id': user_id},
            base={'ref': 'main', 'sha': ft_mb, 'repo': {'full_name': ft_repo}},
            head={'sha': head_sha, 'ref': head_ref, 'repo': {'full_name': ft_repo}},
        )

    Local.prs[(ft_repo, 2903)] = pr_record(2903, pr2903_head, 'teammate/checkout-2903', user_id=99)
    Local.prs[(ft_repo, 2904)] = pr_record(2904, pr2904_head, 'alice/draft-2904', draft=True, user_id=88)
    Local.prs[(ft_repo, 2905)] = pr_record(2905, pr2905_head, 'bob/closed-2905', state='closed', user_id=77)
    Local.prs[(ft_repo, 2906)] = pr_record(2906, pr2906_head, 'carol/merged-2906', state='closed', merged=True, user_id=66)
    Local.prs[(ft_repo, 2907)] = pr_record(2907, pr2907_head, 'dave/obj-only-2907', state='closed', user_id=55)
    # Unavailable objects case (deleted branch, no PR ref, missing SHA - uses #2903's real expected SHA).
    EXPECTED_2903_SHA = 'c32a70ef773d0795417683718ca7bc78c4d95ec4'
    Local.prs[(ft_repo, 2908)] = pr_record(2908, EXPECTED_2903_SHA, 'eve/gc-gone', state='closed', user_id=44)

    def make_ft(name, **settings):
        private = root / ('private-ft-' + name)
        private.mkdir()
        base = dict(expires=int(time.time()) + 3600, repository=ft_repo, base='main',
                    branch='order-up/pa-2903-2903', token='default-tok',
                    tokens={'voltagecloud': 'vc-fixture-tok'},
                    identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=ft_key.read_text()))
        f = Local(private, dict(base, **settings))
        f.url = ft_bare.as_uri()
        f.remote = ft_bare
        return f

    # No static `sources` entry required!
    ft_forge = make_ft('main')
    assert 'sources' not in ft_forge.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())
    assert 'source_prs' not in ft_forge.dispatch({'action': 'status'}, b'', tempfile.TemporaryFile())

    # 1. Wrong expected SHA fails closed before pinning (using the exact #2903 expected SHA against synthetic head).
    try:
        run_cli('source-pr', '2903', str(root / 'ft-2903-mismatch'), '--expected-sha', EXPECTED_2903_SHA, forge=ft_forge)
    except Refused as error:
        assert 'expected commit' in str(error)
    else:
        raise AssertionError('mismatched expected SHA accepted')
    assert not (root / 'ft-2903-mismatch').exists()
    assert 'source_prs' not in json.loads(run_cli('status', forge=ft_forge))

    # 2. Checkout #2903 via CLI with exact expected SHA -> pins for the entire job.
    pr2903_dir = root / 'ft-2903'
    r2903 = json.loads(run_cli('source-pr', '2903', str(pr2903_dir), '--expected-sha', pr2903_head, forge=ft_forge))
    assert r2903['repository'] == ft_repo and r2903['number'] == 2903 and r2903['head'] == pr2903_head
    assert r2903['base'] == 'main' and r2903['merge_base'] == ft_mb and r2903['state'] == 'open'
    assert r2903['draft'] is False and r2903['merged'] is False and r2903['pinned'] is False
    assert sha(pr2903_dir, 'rev-parse', 'HEAD') == pr2903_head
    assert sha(pr2903_dir, 'rev-parse', 'refs/source/merge-base') == ft_mb
    assert not git(pr2903_dir, 'remote')
    # Diff parity with full-graph three-dot diff.
    diff2903 = git(pr2903_dir, 'diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
                   'refs/source/merge-base', 'refs/source/head')
    assert hashlib.sha256(diff2903).hexdigest() == r2903['diff_sha256']
    assert git(ft_bare, 'diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
               ft_main_tip + '...' + pr2903_head) == diff2903
    # Status records the pin.
    ft_status = json.loads(run_cli('status', forge=ft_forge))
    assert ft_status['source_prs']['2903']['head'] == pr2903_head
    assert ft_status['source_prs']['2903']['state'] == 'open'

    # 3. Reusing the pin succeeds when unchanged; fails if PR moved, state changed, or expected_sha differs.
    pr2903_again = root / 'ft-2903-again'
    r2903_2 = json.loads(run_cli('source-pr', '2903', str(pr2903_again), forge=ft_forge))
    assert r2903_2['pinned'] is True and r2903_2['head'] == pr2903_head
    try:
        run_cli('source-pr', '2903', str(root / 'ft-2903-wrong-pin-sha'),
                '--expected-sha', EXPECTED_2903_SHA, forge=ft_forge)
    except Refused as error:
        assert 'pinned snapshot' in str(error)
    else:
        raise AssertionError('mismatched expected SHA against existing pin accepted')

    saved_2903 = Local.prs[(ft_repo, 2903)]
    for mutated in (
        dict(saved_2903, head=dict(saved_2903['head'], sha=pr2904_head)),
        dict(saved_2903, state='closed'),
        dict(saved_2903, draft=True),
        dict(saved_2903, base=dict(saved_2903['base'], ref='release')),
    ):
        Local.prs[(ft_repo, 2903)] = mutated
        try:
            try:
                run_cli('source-pr', '2903', str(root / 'ft-2903-moved'), forge=ft_forge)
            except Refused as error:
                assert 'moved or metadata changed' in str(error)
            else:
                raise AssertionError('moved/mutated pinned PR accepted')
            assert not (root / 'ft-2903-moved').exists()
        finally:
            Local.prs[(ft_repo, 2903)] = saved_2903

    # 4. Open, draft, closed (deleted branch via refs/pull/N/head), merged (true merge via base.sha),
    #    and object-only deleted branch all work read-only.
    r2904 = json.loads(run_cli('source-pr', '2904', str(root / 'ft-2904'), forge=ft_forge))
    assert r2904['state'] == 'draft' and r2904['draft'] is True and sha(root / 'ft-2904', 'rev-parse', 'HEAD') == pr2904_head

    r2905 = json.loads(run_cli('source-pr', '2905', str(root / 'ft-2905'), forge=ft_forge))
    assert r2905['state'] == 'closed' and r2905['merged'] is False and (root / 'ft-2905' / 'closed.txt').read_text() == 'closed work\n'

    r2906 = json.loads(run_cli('source-pr', '2906', str(root / 'ft-2906'), forge=ft_forge))
    assert r2906['state'] == 'merged' and r2906['merged'] is True and r2906['merge_base'] == ft_mb
    assert (root / 'ft-2906' / 'merged.txt').read_text() == 'merged work\n'

    r2907 = json.loads(run_cli('source-pr', '2907', str(root / 'ft-2907'), forge=ft_forge))
    assert r2907['state'] == 'closed' and (root / 'ft-2907' / 'objonly.txt').read_text() == 'object only\n'

    # 5. Unavailable objects (branch deleted, no PR ref, object absent) fail clearly with exact expected SHA match.
    try:
        run_cli('source-pr', '2908', str(root / 'ft-2908'), '--expected-sha', EXPECTED_2903_SHA, forge=ft_forge)
    except Refused as error:
        assert 'objects unavailable' in str(error)
    else:
        raise AssertionError('missing PR objects accepted')
    assert not (root / 'ft-2908').exists()
    assert '2908' not in json.loads(run_cli('status', forge=ft_forge))['source_prs']

    # 6. Mid-fetch movement is refused before release and does not record a pin.
    class MovingPr(Local):
        moved = False

        def git(self, *args, **kw):
            if 'fetch' in args and not self.moved:
                self.moved = True
                Local.prs[(ft_repo, 2903)] = dict(saved_2903, head=dict(saved_2903['head'], sha=pr2904_head))
            return super().git(*args, **kw)

    moving_pr_dir = root / 'private-moving-pr'
    moving_pr_dir.mkdir()
    moving_pr = MovingPr(moving_pr_dir, dict(
        expires=int(time.time()) + 3600, repository=ft_repo, base='main',
        branch='order-up/pa-move-move', token='default-tok',
        identity=dict(name='Fixture', email='fixture@example.com', ssh_signing_key=ft_key.read_text())))
    moving_pr.url, moving_pr.remote = ft_bare.as_uri(), ft_bare
    try:
        refused(moving_pr.dispatch, {'action': 'source_pr', 'number': 2903}, b'', tempfile.TemporaryFile())
    finally:
        Local.prs[(ft_repo, 2903)] = saved_2903
    assert moving_pr.moved and not moving_pr.pinned_prs

    # 7. Unauthorized inputs: forks, deleted forks, wrong base repo, bad PR numbers/SHAs, extra fields, expired grant.
    bad_forge = make_ft('unauth')
    for bad_record in (
        dict(saved_2903, head=dict(saved_2903['head'], repo={'full_name': 'stranger/frontend-turbo'})),
        dict(saved_2903, head=dict(saved_2903['head'], repo=None)),
        dict(saved_2903, base=dict(saved_2903['base'], repo={'full_name': 'other/frontend-turbo'})),
        dict(saved_2903, number=9999),
        dict(saved_2903, state='open', merged=True),
    ):
        Local.prs[(ft_repo, 2903)] = bad_record
        try:
            refused(bad_forge.dispatch, {'action': 'source_pr', 'number': 2903}, b'', tempfile.TemporaryFile())
        finally:
            Local.prs[(ft_repo, 2903)] = saved_2903

    for bad_req in (
        {'action': 'source_pr'},
        {'action': 'source_pr', 'number': 0},
        {'action': 'source_pr', 'number': -1},
        {'action': 'source_pr', 'number': True},
        {'action': 'source_pr', 'number': '2903'},
        {'action': 'source_pr', 'number': 2903, 'expected_sha': 'abc'},
        {'action': 'source_pr', 'number': 2903, 'expected_sha': EXPECTED_2903_SHA.upper()},
        {'action': 'source_pr', 'number': 2903, 'repository': 'org/other'},
        {'action': 'source_pr', 'number': 2903, 'url': 'https://example.com/x.git'},
        {'action': 'source_pr', 'number': 2903, 'pr': 2903},
        {'action': 'source_pr', 'number': 2903, 'id': 'tf-pr'},
        {'action': 'source_pr', 'number': 2903, 'length': 1},
        {'action': 'checkout', 'number': 2903},
        {'action': 'publish', 'number': 2903},
        {'action': 'status', 'number': 2903},
        {'action': 'status', 'expected_sha': pr2903_head},
    ):
        refused(bad_forge.dispatch, bad_req, b'', tempfile.TemporaryFile())

    bad_forge.expires = 1
    refused(bad_forge.dispatch, {'action': 'source_pr', 'number': 2903}, b'', tempfile.TemporaryFile())

    # 8. End-to-end isolation: carry #2903 onto current main, finish, and publish a NEW signed draft PR.
    #    Original #2903 branch/PR and signing repo remain completely isolated and untouched.
    pub_work = root / 'ft-publish-work'
    co_info = json.loads(run_cli('checkout', str(pub_work), forge=ft_forge))
    assert co_info['head'] == ft_main_tip
    # Cannot place a source-pr checkout inside the publish worktree.
    refused(run_cli, 'source-pr', '2903', str(pub_work / 'nested-pr'), forge=ft_forge)
    assert not (pub_work / 'nested-pr').exists()
    subprocess.run(['git', '-C', str(pub_work), 'apply', '--binary', '--index', '-'], input=diff2903, check=True)
    (pub_work / 'checkout.tsx').write_text('export const v = 3;\nexport const pr2903 = true;\nexport const finished = true;\n')
    git(pub_work, 'add', 'checkout.tsx')
    pr_body = root / 'pr-2903-body.md'
    pr_body.write_text('Continues #2903 on a new branch.\n')
    cwd_before = os.getcwd()
    try:
        os.chdir(pub_work)
        pub_reply = json.loads(run_cli('publish', '-m', 'feat: finish checkout #2903',
                                       '--body-file', str(pr_body), forge=ft_forge))
    finally:
        os.chdir(cwd_before)
    assert pub_reply['status'] == 'done' and pub_reply['branch'] == 'order-up/pa-2903-2903'
    assert pub_reply['pr_url'] == f'https://github.com/{ft_repo}/pull/9001'
    # New commit is signed, keeps newer main, carries #2903 + finishing edit.
    git(ft_bare, '-c', 'gpg.ssh.allowedSignersFile=' + str(ft_signers), 'verify-commit', pub_reply['head'])
    assert git(ft_bare, 'show', pub_reply['head'] + ':newer-main.txt') == b'main advanced\n'
    assert git(ft_bare, 'show', pub_reply['head'] + ':checkout.test.tsx') == b'expect(pr2903).toBe(true);\n'
    assert b'finished = true' in git(ft_bare, 'show', pub_reply['head'] + ':checkout.tsx')
    # Original PR #2903 branch, ref, and metadata are completely untouched.
    assert sha(ft_bare, 'rev-parse', 'refs/heads/teammate/checkout-2903') == pr2903_head
    assert sha(ft_bare, 'rev-parse', 'refs/pull/2903/head') == pr2903_head
    assert Local.prs[(ft_repo, 2903)] == saved_2903
    # Source-only objects (#2903, #2904, #2905, #2907) never entered the signing repo.
    for src_oid in (pr2903_head, pr2904_head, pr2905_head, pr2907_head):
        assert subprocess.run(['git', '-C', str(ft_forge.root), 'cat-file', '-e', src_oid],
                              stderr=subprocess.DEVNULL).returncode

    server.close()
    print('PASS: read-only source snapshots, pinned PR import, three-dot PR equivalence, default deny, scope, bounds and publication isolation')
