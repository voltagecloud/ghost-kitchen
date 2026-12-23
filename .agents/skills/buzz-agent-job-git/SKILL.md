---
name: buzz-agent-job-git
description: Deadline, size and policy rules for voltage/images/buzz-agent (job-git.py, profile.py, terraform-helm.sh, README). Read before changing the job Git provider or tools-image scripts.
---

# buzz-agent job-git and tooling

All of these are review rule 4 (bound every resource) or rule 1 applied here.

## Deadlines
- Every phase honors the grant and fetch deadline: connect, TLS handshake
  (`wrap_socket` inherits the pre-connect timeout; set it again), status and
  headers, chunk framing (`read1` may receive repeatedly), and body.
- Shrink the socket timeout to `remaining()` before each read; DNS is not
  covered by it.
- Recheck `forge.live()` immediately before sending source metadata and
  after pack-objects; an expired grant must not release the pack.
- Test with a loopback deadline matrix: dripping headers, dripping chunk
  extensions, stalled body, slow connect then stalled handshake. Keep timing
  bounds wide enough for loaded runners. Derive refusal reasons from which
  deadline fired, not from sleeps.
- The source-path tests must go through the real source branch; delete it in
  a scratch copy and confirm a test fails.

## Size and history limits
- Bound traversal itself (read at most cap+1 commits; bound boundary output
  before decoding). `RLIMIT_FSIZE` does not bound pipes.
- Bound expanded checkout bytes and file/entry count, counting each path.
- Merge base: always mark it shallow on export; handle criss-cross history
  by deepening until unseen ancestry cannot change the answer, or refuse at
  the limit. Test unequal path lengths and 63+ commits each side.
- Revalidate the open PR, repository, base and current head before releasing
  the pack; test a head change during fetch.
- Use `shutil.rmtree(path, ignore_errors=True)` in cleanup so it cannot mask
  the original refusal.

## Tooling scripts
- Resolve and validate the destination before creating directories; reject
  symlink escapes. HOME must be a real path (document it).
- Gate extraction and execution on a successful pinned-checksum check; test
  the missing and mismatched cases. Do not assume files the image lacks.
- A malformed per-project tooling entry fails every run in that project
  (fail closed); document it as intended.
- Support `JOB_GIT_UNDER_TEST` in every host test so the verifier pins the
  candidate path.
- Release claims name a published digest; if none is verifiable, say so.
