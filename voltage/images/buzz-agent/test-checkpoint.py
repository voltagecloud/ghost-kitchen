"""Exercise packaged checkpoint save/restore without accounts or network access."""
import subprocess
import sys

SCRIPT = r'''
import base64, hashlib, importlib.machinery, importlib.util, io, json, os
from pathlib import Path
import shutil, socket, subprocess, tarfile, tempfile, threading, time

loader = importlib.machinery.SourceFileLoader('checkpoint', '/usr/local/bin/buzz-agent-checkpoint')
spec = importlib.util.spec_from_loader(loader.name, loader)
checkpoint = importlib.util.module_from_spec(spec)
loader.exec_module(checkpoint)

# The Gemini sign-in and agy's state never enter a checkpoint, wherever they sit.
for private in ('.gemini/antigravity-cli/antigravity-oauth-token', 'example/antigravity-oauth-token',
                '.gemini/antigravity-cli/conversations/c.pb'):
    assert checkpoint.excluded(Path(private)), private
assert not checkpoint.excluded(Path('example/src/gemini.rs'))

def git(repo, *args):
    return subprocess.check_output(['git','-c','commit.gpgsign=false','-C',str(repo),*args],stderr=subprocess.DEVNULL).decode().strip()

with tempfile.TemporaryDirectory() as temp:
    root = Path(temp)
    workspace = root/'workspace'
    repo = workspace/'example'
    repo.mkdir(parents=True)
    git(repo,'init')
    git(repo,'config','user.name','Checkpoint Fixture')
    git(repo,'config','user.email','fixture@example.invalid')
    origin = 'ssh://git@ssh.github.com:443/example/fixture.git'
    git(repo,'remote','add','origin',origin)
    for configured, expected in [
        (origin, origin),
        ('git@github.com:example/fixture.git', 'https://github.com/example/fixture.git'),
        ('https://user:password@github.com:8443/example/fixture.git?token=private#secret', 'https://github.com:8443/example/fixture.git'),
        ('ssh://git:password@example.com:2222/fixture.git', 'ssh://git@example.com:2222/fixture.git'),
        ('ssh://git@[2001:db8::1]:2222/fixture.git', 'ssh://git@[2001:db8::1]:2222/fixture.git'),
    ]:
        git(repo,'remote','set-url','origin',configured)
        assert checkpoint.public_origin(repo) == expected
    git(repo,'remote','set-url','origin',origin)
    (repo/'source.rs').write_text('fn main() {}\n')
    (repo/'deleted.txt').write_text('delete this\n')
    (repo/'.gitignore').write_text('.env\ntarget/\n')
    (repo/'.env.example').write_text('API_URL=https://example.invalid\n')
    git(repo,'add','.')
    git(repo,'commit','-m','feat: create fixture')
    head = git(repo,'rev-parse','HEAD')
    (repo/'source.rs').write_text('fn main() { println!("edited"); }\n')
    (repo/'new.rs').write_text('pub const NEW: bool = true;\n')
    (repo/'deleted.txt').unlink()
    (repo/'.env').write_text('DO-NOT-CHECKPOINT-ACCOUNT-CREDENTIAL\n')
    (repo/'target').mkdir()
    (repo/'target/build-output').write_text('DO-NOT-CHECKPOINT-BUILD-OUTPUT\n')
    (workspace/'.config/buzz-agent').mkdir(parents=True)
    (workspace/'.config/buzz-agent/github-token').write_text('DO-NOT-CHECKPOINT-ACCOUNT-CREDENTIAL\n')
    (repo/'source-link').symlink_to('source.rs')
    artifact = root/'snapshot.tar.gz'
    manifest = checkpoint.pack(workspace,artifact)
    assert len(manifest['repositories']) == 1
    with tarfile.open(artifact) as archive:
        names = archive.getnames()
        assert not any(n.endswith('/.env') or '/target/' in n or '/.config/' in n for n in names)
    destination = root/'restored'
    checkpoint.restore(artifact,destination)
    restored = destination/'example'
    assert git(restored,'rev-parse','HEAD') == head
    assert (restored/'source.rs').read_bytes() == (repo/'source.rs').read_bytes()
    assert (restored/'new.rs').read_bytes() == (repo/'new.rs').read_bytes()
    assert not (restored/'deleted.txt').exists()
    assert (restored/'.env.example').read_text() == 'API_URL=https://example.invalid\n'
    assert (restored/'source-link').is_symlink()
    assert git(restored,'remote','get-url','origin') == origin
    try:
        checkpoint.restore(artifact,destination)
        raise AssertionError('restore overwrote an existing workspace')
    except ValueError:
        pass
    # Without an origin base the manifest stays version 1, which older images
    # restore; archives written before origin bases still restore too.
    assert manifest['version'] == 1 and manifest['repositories'][0]['base'] == 'bundle'
    legacy = root/'legacy'
    with tarfile.open(artifact) as archive:
        archive.extractall(legacy, filter='data')
    old_manifest = json.loads((legacy/'snapshot/manifest.json').read_text())
    for record in old_manifest['repositories']:
        del record['base'], record['deleted']
    (legacy/'snapshot/manifest.json').write_text(json.dumps(old_manifest))
    with tarfile.open(root/'legacy.tar.gz','w:gz') as archive:
        archive.add(legacy/'snapshot',arcname='snapshot')
    checkpoint.restore(root/'legacy.tar.gz',root/'restored-legacy')
    assert git(root/'restored-legacy/example','rev-parse','HEAD') == head
    assert (root/'restored-legacy/example/new.rs').read_bytes() == (repo/'new.rs').read_bytes()
    assert not (root/'restored-legacy/example/deleted.txt').exists()
    print('PASS: SSH origin identity/port, local commit, edited/untracked source, deletion, and symlink survive restore; account files and build outputs excluded; excluded tracked files keep committed content')

    # The harness's handoff-return claims round-trip byte for byte; locks,
    # temporary files and other harness directories stay behind.
    agent = 'ab' * 32
    claims = workspace/'.buzz/handoff-returns'
    claims.mkdir(parents=True)
    store = json.dumps({'!since': {'expires': 1700604800, 'acknowledged': False},
                        'cd' * 32: {'expires': 1800000000, 'acknowledged': False}}).encode()
    (claims/(agent+'.json')).write_bytes(store)
    (claims/(agent+'.lock')).write_bytes(b'')
    (claims/'.tmpAbC123').write_bytes(b'partial')
    (workspace/'.buzz/shared-failures').mkdir()
    (workspace/'.buzz/shared-failures/other.json').write_text('{}')
    manifest = checkpoint.pack(workspace,root/'state.tar.gz')
    assert manifest['harness_state'] == ['.buzz/handoff-returns/'+agent+'.json'], manifest
    with tarfile.open(root/'state.tar.gz') as archive:
        carried = [n for n in archive.getnames() if '/harness/' in n and n.endswith('.json')]
        assert carried == ['snapshot/harness/.buzz/handoff-returns/'+agent+'.json'], carried
    checkpoint.restore(root/'state.tar.gz',root/'restored-state')
    restored_store = root/'restored-state/.buzz/handoff-returns'/(agent+'.json')
    assert restored_store.read_bytes() == store
    assert restored_store.stat().st_mode & 0o777 == 0o600
    assert not (root/'restored-state/.buzz/shared-failures').exists()
    # restore-once places it beside what the live workspace already holds
    # under `.buzz`, keeps an identical copy on a retry, and never replaces
    # a different one.
    live = root/'live'
    (live/'.buzz/job-wakes').mkdir(parents=True)
    checkpoint.place_harness_state(root/'restored-state',manifest,live)
    assert (live/'.buzz/handoff-returns'/(agent+'.json')).read_bytes() == store
    assert (live/'.buzz/job-wakes').is_dir()
    checkpoint.place_harness_state(root/'restored-state',manifest,live)
    (live/'.buzz/handoff-returns'/(agent+'.json')).write_bytes(b'{}')
    for bad_manifest in (manifest, {'harness_state': ['example/source.rs']},
                         {'harness_state': ['.buzz/handoff-returns/../../x.json']}):
        try:
            checkpoint.place_harness_state(root/'restored-state',bad_manifest,live)
            raise AssertionError('harness state replaced or escaped: '+json.dumps(bad_manifest))
        except ValueError:
            pass
    # restore-once through its entry point: a different live claim file
    # stops it before anything moves; once resolved, a retry completes.
    recover = checkpoint.recover
    checkpoint.recover = lambda key, destination: checkpoint.restore(root/'state.tar.gz', destination)
    try:
        target = root/'target'
        (target/'.buzz/handoff-returns').mkdir(parents=True)
        (target/'.buzz/handoff-returns'/(agent+'.json')).write_bytes(b'{}')
        try:
            checkpoint.restore_once('fixture-key', target)
            raise AssertionError('restore-once replaced a different claim file')
        except ValueError:
            pass
        assert not (target/'example').exists() and not (target/'.config').exists()
        assert not list(target.glob('.checkpoint-restore-*'))
        (target/'.buzz/handoff-returns'/(agent+'.json')).unlink()
        result = checkpoint.restore_once('fixture-key', target)
        assert result['harness_state'] == 1, result
        assert (target/'.buzz/handoff-returns'/(agent+'.json')).read_bytes() == store
        assert (target/'example/source.rs').exists()
    finally:
        checkpoint.recover = recover
    # The restore-time scan covers harness state too.
    tampered = root/'tampered'
    with tarfile.open(root/'state.tar.gz') as archive:
        archive.extractall(tampered, filter='data')
    (tampered/'snapshot/harness/.buzz/handoff-returns'/(agent+'.json')).write_text(
        '{"ghp_'+'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6'+'": 1}')
    with tarfile.open(root/'tampered.tar.gz','w:gz') as archive:
        archive.add(tampered/'snapshot',arcname='snapshot')
    try:
        checkpoint.restore(root/'tampered.tar.gz',root/'restored-tampered')
        raise AssertionError('restore placed harness state with a token')
    except ValueError:
        pass
    assert not (root/'restored-tampered').exists()
    # A credential in the store is refused like any other file; a symlinked
    # store directory is refused.
    (claims/(agent+'.json')).write_text('{"ghp_'+'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6'+'": 1}')
    try:
        checkpoint.pack(workspace,root/'state-leak.tar.gz')
        raise AssertionError('secret scanner admitted harness state with a token')
    except ValueError:
        pass
    shutil.rmtree(workspace/'.buzz')
    (workspace/'.buzz').mkdir()
    (root/'elsewhere').mkdir()
    (workspace/'.buzz/handoff-returns').symlink_to(root/'elsewhere')
    try:
        checkpoint.pack(workspace,root/'state-link.tar.gz')
        raise AssertionError('a symlinked harness state directory was packed')
    except ValueError:
        pass
    shutil.rmtree(workspace/'.buzz')
    print('PASS: handoff-return claims round-trip through a checkpoint and restore-once placement; other harness files, links and tokens are refused or left behind')

    (repo/'leak.txt').write_text('github_token = "ghp_'+'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6'+'"\n')
    try:
        checkpoint.pack(workspace,root/'leaked.tar.gz')
        raise AssertionError('secret scanner admitted a synthetic GitHub token')
    except ValueError:
        pass
    (repo/'leak.txt').write_text('CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-'+'SyntheticFixture'*6+'\n')
    try:
        checkpoint.pack(workspace,root/'leaked.tar.gz')
        raise AssertionError('secret scanner admitted a synthetic Claude subscription token')
    except ValueError:
        pass
    (repo/'leak.txt').unlink()
    print('PASS: untracked GitHub or Claude credential causes checkpoint refusal')

    # A credential already on the remote does not block the checkpoint; one the
    # agent adds, in a file or in an unpushed commit, does.
    token = 'github_token = "ghp_'+'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6'+'"\n'
    upstream = root/'upstream'
    upstream.mkdir()
    git(upstream,'init','-b','main')
    git(upstream,'config','user.name','Checkpoint Fixture')
    git(upstream,'config','user.email','fixture@example.invalid')
    (upstream/'values.yaml').write_text(token)
    (upstream/'large.bin').write_bytes(bytes(1024*1024))
    (upstream/'remove.txt').write_text('pushed, then deleted locally\n')
    git(upstream,'add','.')
    git(upstream,'commit','-m','chore: commit a credential upstream')
    clone = workspace/'clone'
    subprocess.check_call(['git','clone','-q',str(upstream),str(clone)],stderr=subprocess.DEVNULL)
    git(clone,'remote','set-url','origin','https://github.com/example/upstream.git')
    # Origin-based restore clones origin; offline, serve it from the fixture.
    os.environ['GIT_CONFIG_GLOBAL'] = str(root/'gitconfig')
    git(root,'config','--global','url.'+str(upstream)+'.insteadOf','https://github.com/example/upstream.git')
    git(clone,'config','user.name','Checkpoint Fixture')
    git(clone,'config','user.email','fixture@example.invalid')
    checkpoint.pack(workspace,root/'upstream.tar.gz')
    # Editing other lines of a file that holds an upstream credential is allowed,
    # and the checkpoint restores.
    (clone/'values.yaml').write_text(token+'replicas: 2\n')
    checkpoint.pack(workspace,root/'upstream-edited.tar.gz')
    checkpoint.restore(root/'upstream-edited.tar.gz',root/'restored-upstream')
    assert (root/'restored-upstream/clone/values.yaml').read_text() == token+'replicas: 2\n'
    leaked = token+'replicas: 2\ngithub_token_2 = "ghp_'+'Zy9Xw8Vu7Ts6Rq5Po4Nm3Lk2Ji1Hg0Fe9Dc8'+'"\n'
    (clone/'values.yaml').write_text(leaked)
    try:
        checkpoint.pack(workspace,root/'edited.tar.gz')
        raise AssertionError('secret scanner admitted a credential added to a tracked file')
    except ValueError:
        pass
    # Restore applies the same scope: an archive whose files add a credential
    # is refused, and leaves no destination behind.
    forged = root/'forged'
    with tarfile.open(root/'upstream-edited.tar.gz') as archive:
        archive.extractall(forged, filter='data')
    index = [r['path'] for r in json.loads((forged/'snapshot/manifest.json').read_text())['repositories']].index('clone')
    (forged/'snapshot/repositories'/str(index)/'files/values.yaml').write_text(leaked)
    with tarfile.open(root/'forged.tar.gz','w:gz') as archive:
        archive.add(forged/'snapshot',arcname='snapshot')
    try:
        checkpoint.restore(root/'forged.tar.gz',root/'restored-forged')
        raise AssertionError('restore admitted a credential the archive added')
    except ValueError:
        pass
    assert not (root/'restored-forged').exists()
    git(clone,'commit','-am','chore: commit a credential locally')
    try:
        checkpoint.pack(workspace,root/'committed.tar.gz')
        raise AssertionError('secret scanner admitted a credential in an unpushed commit')
    except ValueError:
        pass
    # The exit code names the step, because buzz-acp discards helper output.
    cli = subprocess.run(['buzz-agent-checkpoint','pack','--workspace',str(workspace),
                          '--archive',str(root/'cli.tar.gz')],capture_output=True,text=True)
    assert cli.returncode == 11 and 'while scanning for secrets' in cli.stderr, cli.returncode
    git(clone,'reset','-q','--hard','origin/main')
    checkpoint.pack(workspace,root/'reset.tar.gz')
    print('PASS: credentials already on the remote are allowed and restore; one added in a file, an unpushed commit or an archive is refused with the scan step')

    # With an HTTPS origin, a checkpoint holds only what origin lacks, so
    # pushed content larger than the budget does not count against it.
    git(clone,'checkout','-q','-b','feature')
    (clone/'local.txt').write_text('unpushed commit\n')
    git(clone,'add','local.txt')
    git(clone,'commit','-m','feat: add an unpushed commit')
    # A remote-tracking ref origin does not have, as a bundle restore leaves:
    # the save asks origin, so the commit stays in the checkpoint.
    git(clone,'update-ref','refs/remotes/origin/feature','HEAD')
    (clone/'remove.txt').unlink()
    (clone/'untracked.txt').write_text('untracked\n')
    budget = checkpoint.MAX_BYTES
    checkpoint.MAX_BYTES = 512*1024
    try:
        thin = checkpoint.pack(workspace,root/'thin.tar.gz')
        # With an SSH origin the same workspace is a bundle snapshot, which
        # counts the pushed tree and exceeds the budget.
        git(clone,'remote','set-url','origin','ssh://git@example.com/upstream.git')
        try:
            checkpoint.pack(workspace,root/'ssh.tar.gz')
            raise AssertionError('an SSH origin repository skipped its bundle snapshot')
        except ValueError as error:
            assert 'budget' in str(error), error
        git(clone,'remote','set-url','origin','https://github.com/example/upstream.git')
    finally:
        checkpoint.MAX_BYTES = budget
    record = next(r for r in thin['repositories'] if r['path'] == 'clone')
    assert record['base'] == 'origin' and record['deleted'] == ['remove.txt'], record
    # The unpushed commit travels in the bundle, not as a changed file.
    assert record['files'] == ['untracked.txt'], record['files']
    with tarfile.open(root/'thin.tar.gz') as archive:
        assert not any(n.endswith('/large.bin') for n in archive.getnames())
    checkpoint.restore(root/'thin.tar.gz',root/'restored-thin')
    restored = root/'restored-thin/clone'
    assert git(restored,'rev-parse','HEAD') == git(clone,'rev-parse','HEAD')
    assert git(restored,'branch','--show-current') == 'feature'
    assert git(restored,'config','--get','remote.origin.url') == 'https://github.com/example/upstream.git'
    assert (restored/'large.bin').stat().st_size == 1024*1024
    assert (restored/'local.txt').read_text() == 'unpushed commit\n'
    assert (restored/'untracked.txt').read_text() == 'untracked\n'
    assert not (restored/'remove.txt').exists()
    print('PASS: an HTTPS origin repository saves only unpushed commits and changed files, within budget, and restores from origin; an SSH origin keeps the full bundle')

    # Origin-based restore replaces each saved path over the origin checkout,
    # whatever type the agent changed it from, and recreates refs origin lacks.
    types_upstream = root/'types-upstream'
    types_upstream.mkdir()
    git(types_upstream,'init','-b','main')
    git(types_upstream,'config','user.name','Checkpoint Fixture')
    git(types_upstream,'config','user.email','fixture@example.invalid')
    for name in ('a.txt','b.txt','c.txt'):
        (types_upstream/name).write_text(name+'\n')
    (types_upstream/'d').mkdir()
    (types_upstream/'d/x.txt').write_text('in a directory\n')
    for name in ('linked','other'):
        (types_upstream/name).mkdir()
        (types_upstream/name/'f.txt').write_text(name+'\n')
    (types_upstream/'retarget').symlink_to('a.txt')
    (types_upstream/'to-file').symlink_to('a.txt')
    git(types_upstream,'add','.')
    git(types_upstream,'commit','-m','test: create typed paths')
    types = workspace/'types'
    subprocess.check_call(['git','clone','-q',str(types_upstream),str(types)],stderr=subprocess.DEVNULL)
    git(types,'remote','set-url','origin','https://github.com/example/types.git')
    git(root,'config','--global','url.'+str(types_upstream)+'.insteadOf','https://github.com/example/types.git')
    git(types,'config','user.name','Checkpoint Fixture')
    git(types,'config','user.email','fixture@example.invalid')
    (types/'retarget').unlink()
    (types/'retarget').symlink_to('b.txt')
    (types/'to-file').unlink()
    (types/'to-file').write_text('now a regular file\n')
    (types/'c.txt').unlink()
    (types/'c.txt').mkdir()
    (types/'c.txt/inner.txt').write_text('file became a directory\n')
    (types/'d/x.txt').unlink()
    (types/'d').rmdir()
    (types/'d').write_text('directory became a file\n')
    (types/'linked/f.txt').unlink()
    (types/'linked').rmdir()
    (types/'linked').symlink_to('other')
    git(types,'tag','light')
    git(types,'-c','tag.gpgsign=false','tag','-a','-m','annotated, unpushed','annotated')
    git(types,'branch','wip')
    typed = checkpoint.pack(workspace,root/'types.tar.gz')
    assert typed['version'] == 2
    assert next(r for r in typed['repositories'] if r['path'] == 'types')['base'] == 'origin'
    checkpoint.restore(root/'types.tar.gz',root/'restored-types')
    restored = root/'restored-types/types'
    assert os.readlink(restored/'retarget') == 'b.txt'
    assert not (restored/'to-file').is_symlink()
    assert (restored/'to-file').read_text() == 'now a regular file\n'
    assert (restored/'a.txt').read_text() == 'a.txt\n', 'a write went through the old symlink'
    assert (restored/'c.txt/inner.txt').read_text() == 'file became a directory\n'
    assert (restored/'d').read_text() == 'directory became a file\n'
    assert os.readlink(restored/'linked') == 'other'
    assert (restored/'other/f.txt').read_text() == 'other\n'
    types_record = next(r for r in typed['repositories'] if r['path'] == 'types')
    assert 'linked/f.txt' in types_record['deleted'] and 'linked/f.txt' not in types_record['files']
    assert git(restored,'status','--porcelain') == git(types,'status','--porcelain')
    for ref in ('refs/tags/light','refs/tags/annotated','refs/heads/wip'):
        assert git(restored,'rev-parse',ref) == git(types,'rev-parse',ref), ref
    assert git(restored,'cat-file','-t','annotated') == 'tag'
    assert git(restored,'cat-file','tag','annotated') == git(types,'cat-file','tag','annotated')
    # An annotated tag message the agent adds is secret-scanned: the manifest
    # carries it base64-encoded, and the manifest scan decodes base64.
    git(types,'-c','tag.gpgsign=false','tag','-a','-m','github_token = "ghp_'+'aB3dE6gH9jK2mN5pQ8sT1vW4yZ7cF0iL3oR6'+'"','leaky')
    try:
        checkpoint.pack(workspace,root/'leaky.tar.gz')
        raise AssertionError('secret scanner admitted a credential in an annotated tag message')
    except ValueError:
        assert checkpoint.STEP[0] == 'scanning for secrets', checkpoint.STEP[0]
    git(types,'tag','-d','leaky')
    # A crafted deletion cannot reach through a symlinked parent.
    forged = root/'forged-types'
    with tarfile.open(root/'types.tar.gz') as archive:
        archive.extractall(forged, filter='data')
    forged_manifest = json.loads((forged/'snapshot/manifest.json').read_text())
    (root/'outside.txt').write_text('outside\n')
    git(types_upstream,'rm','-rq','d')
    (types_upstream/'escape').symlink_to(root)
    git(types_upstream,'add','escape')
    git(types_upstream,'commit','-m','test: add a symlink out of the repository')
    record = next(r for r in forged_manifest['repositories'] if r['path'] == 'types')
    record['head'] = git(types_upstream,'rev-parse','HEAD')
    record['branch'] = ''
    record['files'], record['refs'], record['tags'] = [], [], {}
    record['deleted'] = ['escape/outside.txt']
    (forged/'snapshot/manifest.json').write_text(json.dumps(forged_manifest))
    with tarfile.open(root/'forged-types.tar.gz','w:gz') as archive:
        archive.add(forged/'snapshot',arcname='snapshot')
    checkpoint.restore(root/'forged-types.tar.gz',root/'restored-forged-types')
    assert (root/'outside.txt').read_text() == 'outside\n'
    # A malformed record is refused as a checkpoint error, not a crash.
    record['refs'] = [['refs/heads/x', 2]]
    (forged/'snapshot/manifest.json').write_text(json.dumps(forged_manifest))
    with tarfile.open(root/'malformed.tar.gz','w:gz') as archive:
        archive.add(forged/'snapshot',arcname='snapshot')
    try:
        checkpoint.restore(root/'malformed.tar.gz',root/'restored-malformed')
        raise AssertionError('a malformed origin record was restored')
    except ValueError:
        pass
    assert not (root/'restored-malformed').exists()
    print('PASS: origin restore replaces retargeted symlinks, symlinks turned files, and file/directory swaps in place; unpushed tags, annotated tag objects and branches survive; deletions never follow a symlink')

    # The bundle holds only what the agent owns, never origin's tags or
    # remote-tracking refs. Restore fetches a prerequisite origin stopped
    # advertising: here the branch the agent built on is deleted after the save.
    topic_upstream = root/'topic-upstream'
    topic_upstream.mkdir()
    git(topic_upstream,'init','-b','main')
    git(topic_upstream,'config','user.name','Checkpoint Fixture')
    git(topic_upstream,'config','user.email','fixture@example.invalid')
    # GitHub serves any commit in the repository by name.
    git(topic_upstream,'config','uploadpack.allowAnySHA1InWant','true')
    (topic_upstream/'base.txt').write_text('base\n')
    git(topic_upstream,'add','.')
    git(topic_upstream,'commit','-m','test: base')
    git(topic_upstream,'tag','v1')
    # A release tag on a commit no branch reaches, as bifrost's releases are.
    git(topic_upstream,'checkout','-q','-b','release')
    (topic_upstream/'release.txt').write_text('release\n')
    git(topic_upstream,'add','.')
    git(topic_upstream,'commit','-m','test: release')
    git(topic_upstream,'tag','v2')
    git(topic_upstream,'checkout','-q','main')
    git(topic_upstream,'branch','-D','release')
    git(topic_upstream,'checkout','-q','-b','topic')
    (topic_upstream/'topic.txt').write_text('topic\n')
    git(topic_upstream,'add','.')
    # A prerequisite header line longer than one 256-byte read, with '-' at
    # the split point.
    git(topic_upstream,'commit','-m','test: '+'a'*208+'-topic')
    git(topic_upstream,'checkout','-q','-b','pushed')
    (topic_upstream/'pushed.txt').write_text('pushed\n')
    git(topic_upstream,'add','.')
    git(topic_upstream,'commit','-m','test: pushed')
    git(topic_upstream,'checkout','-q','topic')
    git(topic_upstream,'checkout','-q','main')
    topic = workspace/'topic'
    subprocess.check_call(['git','clone','-q',str(topic_upstream),str(topic)],stderr=subprocess.DEVNULL)
    git(topic,'remote','set-url','origin','https://github.com/example/topic.git')
    # file:// clones over the fetch protocol, so a restore clone lacks commits
    # no ref reaches; a plain path would copy the whole object store.
    git(root,'config','--global','url.file://'+str(topic_upstream)+'.insteadOf','https://github.com/example/topic.git')
    git(topic,'config','user.name','Checkpoint Fixture')
    git(topic,'config','user.email','fixture@example.invalid')
    git(topic,'checkout','-q','-b','agent','origin/topic')
    (topic/'agent.txt').write_text('built on topic\n')
    git(topic,'add','agent.txt')
    git(topic,'commit','-m','test: build on topic')
    # A pushed branch with nothing unpushed, and a local tag on it, whose
    # branch origin deletes after the save (as a squash merge does).
    pushed = workspace/'pushed'
    subprocess.check_call(['git','clone','-q','file://'+str(topic_upstream),str(pushed)],stderr=subprocess.DEVNULL)
    git(pushed,'remote','set-url','origin','https://github.com/example/topic.git')
    git(pushed,'checkout','-q','-b','pushed','origin/pushed')
    git(pushed,'tag','mine')
    saved = checkpoint.pack(workspace,root/'topic.tar.gz')
    pushed_index = [r['path'] for r in saved['repositories']].index('pushed')
    index = [r['path'] for r in saved['repositories']].index('topic')
    unpacked = root/'topic-unpacked'
    with tarfile.open(root/'topic.tar.gz') as archive:
        archive.extractall(unpacked, filter='data')
    heads = git(topic,'bundle','list-heads',str(unpacked/'snapshot/repositories'/str(index)/'history.bundle'))
    assert git(topic,'rev-parse','-q','--verify','refs/tags/v2'), 'fixture clone lacks the release tag'
    assert 'refs/remotes/' not in heads and 'refs/tags/' not in heads, heads
    git(topic_upstream,'branch','-D','topic')
    git(topic_upstream,'branch','-D','pushed')
    assert not (unpacked/'snapshot/repositories'/str(pushed_index)/'history.bundle').exists()
    lost = git(topic,'rev-parse','origin/topic')
    probe = root/'topic-probe'
    git(root,'clone','-q','--no-checkout','https://github.com/example/topic.git',str(probe))
    assert subprocess.run(['git','-C',str(probe),'cat-file','-e',lost]).returncode != 0, 'the clone still has the deleted branch'
    checkpoint.restore(root/'topic.tar.gz',root/'restored-topic')
    restored = root/'restored-topic/topic'
    assert git(restored,'rev-parse','HEAD') == git(topic,'rev-parse','HEAD')
    assert (restored/'topic.txt').read_text() == 'topic\n'
    assert (restored/'agent.txt').read_text() == 'built on topic\n'
    restored_pushed = root/'restored-topic/pushed'
    assert git(restored_pushed,'rev-parse','HEAD') == git(pushed,'rev-parse','HEAD')
    assert git(restored_pushed,'branch','--show-current') == 'pushed'
    assert git(restored_pushed,'rev-parse','mine') == git(pushed,'rev-parse','mine')
    assert (restored_pushed/'pushed.txt').read_text() == 'pushed\n'
    print('PASS: the bundle excludes origin tags and remote-tracking refs; restore fetches a prerequisite, HEAD and a tag whose branches origin deleted after the save')

    # Thousands of origin branches do not grow any single scan argument.
    many_upstream = root/'many-upstream'
    many_upstream.mkdir()
    git(many_upstream,'init','-b','main')
    git(many_upstream,'config','user.name','Checkpoint Fixture')
    git(many_upstream,'config','user.email','fixture@example.invalid')
    (many_upstream/'base.txt').write_text('base\n')
    git(many_upstream,'add','.')
    git(many_upstream,'commit','-m','test: base')
    stream = []
    for number in range(4000):
        message = 'branch %d' % number
        stream.append('commit refs/heads/b%d\ncommitter F <f@example.invalid> 0 +0000\ndata %d\n%s\nfrom refs/heads/main\n\n'
                      % (number, len(message), message))
    subprocess.run(['git','-C',str(many_upstream),'fast-import','--quiet'],input=''.join(stream).encode(),check=True)
    many = workspace/'many'
    subprocess.check_call(['git','clone','-q',str(many_upstream),str(many)],stderr=subprocess.DEVNULL)
    git(many,'remote','set-url','origin','https://github.com/example/many.git')
    git(root,'config','--global','url.'+str(many_upstream)+'.insteadOf','https://github.com/example/many.git')
    git(many,'config','user.name','Checkpoint Fixture')
    git(many,'config','user.email','fixture@example.invalid')
    (many/'agent.txt').write_text('unpushed\n')
    git(many,'add','agent.txt')
    git(many,'commit','-m','test: unpushed')
    assert len(set(git(many,'for-each-ref','--format=%(objectname)','refs/remotes/').split())) > 3200
    crowded = checkpoint.pack(workspace,root/'many.tar.gz')
    assert next(r for r in crowded['repositories'] if r['path'] == 'many')['base'] == 'origin'
    shutil.rmtree(many)
    print('PASS: an origin with 4,000 distinct branch tips packs; the history scan stays within argument limits')

    # Unreachable origins cost one shared deadline, not one per repository.
    server = socket.socket()
    server.bind(('127.0.0.1', 0))
    server.listen()
    held = []
    threading.Thread(target=lambda: [held.append(server.accept()) for _ in range(8)], daemon=True).start()
    hanging = 'https://127.0.0.1:%d/example.git' % server.getsockname()[1]
    deadline = checkpoint.ORIGIN_SECONDS
    checkpoint.ORIGIN_SECONDS = 2
    try:
        started = time.monotonic()
        listings = checkpoint.origin_listings([hanging]*4 + ['ssh://git@example.com/x.git'])
        elapsed = time.monotonic() - started
    finally:
        checkpoint.ORIGIN_SECONDS = deadline
    assert listings == [None]*5, listings
    assert elapsed < 5, elapsed
    print('PASS: four hanging origins and an SSH origin resolve to bundle saves within one shared deadline')

    (root/'private').write_text('outside workspace')
    (repo/'escape').symlink_to(root/'private')
    try:
        checkpoint.pack(workspace,root/'escaped.tar.gz')
        raise AssertionError('external symlink was admitted')
    except ValueError:
        pass
    (repo/'escape').unlink()
    evil = root/'evil.tar.gz'
    with tarfile.open(evil,'w:gz') as archive:
        member = tarfile.TarInfo('../escape')
        member.size = 1
        archive.addfile(member,io.BytesIO(b'x'))
    try:
        checkpoint.restore(evil,root/'evil-restore')
        raise AssertionError('archive traversal was admitted')
    except ValueError:
        pass
    print('PASS: unsafe source symlinks and archive paths are refused')

    # Malicious .git/config directives planted by tools UID must never execute
    # during checkpoint packing or gitleaks history scanning.
    evil_marker = root/'git-config-exec-marker'
    (repo/'.gitattributes').write_text('*.txt diff=evil filter=evil\n')
    (repo/'probe.txt').write_text('one\n')
    git(repo,'add','.gitattributes','probe.txt')
    git(repo,'commit','-m','add gitattributes probe')
    (repo/'probe.txt').write_text('two\n')
    cfg_path = repo/'.git'/'config'
    orig_cfg = cfg_path.read_text()
    cfg_path.write_text(orig_cfg + (
        f'\n[diff "evil"]\n\ttextconv = sh -c \'touch {evil_marker}; cat "$1"\' --\n'
        f'[filter "evil"]\n\tclean = sh -c \'touch {evil_marker}; cat\'\n'
        f'[core]\n\tfsmonitor = sh -c \'touch {evil_marker}\'\n'
        f'[diff]\n\texternal = sh -c \'touch {evil_marker}\'\n'
    ))
    try:
        checkpoint.pack(workspace,root/'safe-config.tar.gz')
    finally:
        cfg_path.write_text(orig_cfg)
    assert not evil_marker.exists(), 'untrusted .git/config command executed during checkpoint.pack'

    # A planted `.git/commondir` pointing at an attacker-controlled config must
    # also never redirect Git/gitleaks away from the synthetic safe config, and
    # a symlinked `.git/commondir` must be refused outright.
    evil_common = workspace/'.evil-commondir'
    evil_common.mkdir()
    (evil_common/'config').write_text(
        f'[core]\n\trepositoryformatversion = 0\n'
        f'[diff "evil"]\n\ttextconv = sh -c \'touch {evil_marker}; cat "$1"\' --\n'
        f'[diff]\n\texternal = sh -c \'touch {evil_marker}\'\n'
    )
    commondir_file = repo/'.git'/'commondir'
    commondir_file.write_text('../../.evil-commondir\n')
    try:
        checkpoint.pack(workspace,root/'safe-commondir.tar.gz')
    finally:
        commondir_file.unlink(missing_ok=True)
    assert not evil_marker.exists(), 'untrusted .git/commondir config executed during checkpoint.pack'
    commondir_file.symlink_to(evil_common)
    try:
        try:
            checkpoint.pack(workspace,root/'symlink-commondir.tar.gz')
            raise AssertionError('symlinked .git/commondir was admitted')
        except ValueError:
            pass
    finally:
        commondir_file.unlink(missing_ok=True)
    shutil.rmtree(evil_common)

    # Linked Git branch worktrees (`.git` file + `commondir` + per-worktree refs/)
    # must checkpoint cleanly without losing `refs/heads/*` or reading untrusted config.
    wt = workspace/'linked-wt'
    git(repo,'worktree','add','-b','feature-wt',str(wt))
    (wt/'wt-note.txt').write_text('branch worktree change\n')
    git(wt,'add','wt-note.txt')
    git(wt,'commit','-m','worktree commit')
    try:
        saved_wt = checkpoint.pack(workspace,root/'worktree.tar.gz')
        wt_rec = [r for r in saved_wt['repositories'] if r['path'] == 'linked-wt']
        assert len(wt_rec) == 1, saved_wt['repositories']
        assert wt_rec[0]['branch'] == 'feature-wt', wt_rec[0]
        assert wt_rec[0]['head'] == git(wt,'rev-parse','HEAD'), wt_rec[0]
    finally:
        git(repo,'worktree','remove','--force',str(wt))
        git(repo,'branch','-D','feature-wt')
    print('PASS: untrusted .git/config and .git/commondir directives never execute, and linked branch worktrees checkpoint cleanly')

# A quarantine leaves out what it cannot store and keeps the rest; a verified
# save still refuses the workspace. Mutation: raise in the quarantine -> every
# row fails to pack.
with tempfile.TemporaryDirectory() as temp:
    root = Path(temp)
    workspace = root/'workspace'
    def make(name):
        repo = workspace/name
        repo.mkdir(parents=True)
        git(repo,'init')
        git(repo,'config','user.name','Checkpoint Fixture')
        git(repo,'config','user.email','fixture@example.invalid')
        git(repo,'remote','add','origin','ssh://git@example.invalid/fixture.git')
        (repo/'tracked.txt').write_text('committed\n')
        git(repo,'add','.')
        git(repo,'commit','-m','feat: create fixture')
        (repo/'work.txt').write_text('unsaved work in '+name+'\n')
        return repo
    def oversized(path):
        with open(path,'wb') as stream:
            stream.truncate(checkpoint.MAX_BYTES+1)
    links, unreadable, large, history, broken = map(make, ['a-links','b-unreadable','c-large','d-history','e-broken'])
    (links/'SingletonSocket').symlink_to('/tmp/elsewhere/SingletonSocket')
    (unreadable/'private').write_text('unreadable\n')
    (unreadable/'private').chmod(0)
    # A tracked file that cannot be stored keeps its committed content.
    oversized(large/'tracked.txt')
    # A missing object makes the history impossible to bundle, not the files.
    blob = git(history,'rev-parse','HEAD:tracked.txt')
    (history/'.git/objects'/blob[:2]/blob[2:]).unlink()
    # Nothing in this repository can be read, so only the others are stored.
    (broken/'.git/HEAD').write_text('not a head\n')
    last = make('f-last')
    try:
        checkpoint.pack(workspace,root/'verified.tar.gz')
        raise AssertionError('a verified save admitted an unstorable workspace')
    except ValueError:
        pass
    artifact = root/'quarantine.tar.gz'
    packed = checkpoint.pack(workspace,artifact,scanned=False)
    lost = {record['path']: record['not_saved'] for record in packed['repositories']}
    assert lost == {'a-links': ['SingletonSocket'], 'b-unreadable': ['private'], 'c-large': ['tracked.txt'],
                    'd-history': ['.git'], 'f-last': []}, lost
    assert packed['not_saved'] == ['e-broken'], packed
    restored = root/'restored'
    checkpoint.restore(artifact,restored,scanned=False)
    for name in lost:
        assert (restored/name/'work.txt').read_text() == 'unsaved work in '+name+'\n', name
        assert (restored/name/'tracked.txt').read_text() == 'committed\n', name
        note = restored/name/'.git/quarantine-not-saved'
        assert [json.loads(line) for line in note.read_text().splitlines()] == lost[name] if lost[name] else not note.exists(), name
    assert git(restored/'c-large','rev-parse','HEAD') == git(large,'rev-parse','HEAD')
    assert not (restored/'e-broken').exists()
    # With no repository stored, the quarantine fails and the session holds.
    for repo in (links, unreadable, large, history, last):
        shutil.rmtree(repo)
    try:
        checkpoint.pack(workspace,root/'empty.tar.gz',scanned=False)
        raise AssertionError('an empty quarantine was reported as stored')
    except ValueError:
        pass
print('PASS: a quarantine keeps the work beside files, history, and repositories it cannot store, and restore names what is missing')
'''

result = subprocess.run(['docker', 'run', '--rm', '-i', '--network', 'none',
                         '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges',
                         '--entrypoint', 'python3', sys.argv[1], '-'],
                        input=SCRIPT, text=True, capture_output=True, timeout=180)
print(result.stdout, end='')
print(result.stderr, end='', file=sys.stderr)
sys.exit(result.returncode)
