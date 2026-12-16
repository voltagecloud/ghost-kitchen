# Contributing to Ghost Kitchen

This guide covers setup, the PR workflow, and the recipes for common changes.
AI agents also follow [AGENTS.md](AGENTS.md), which adds the review checklist
and the rules reviewers check against.

Report security problems privately; see [SECURITY.md](SECURITY.md).

## Set up

You need Docker and [Hermit](https://cashapp.github.io/hermit/). Hermit pins
Rust, Node, pnpm, `just`, lefthook, and the other tools in `bin/`, and
downloads each on first use.

```bash
git clone git@github.com:voltagecloud/ghost-kitchen.git && cd ghost-kitchen
. ./bin/activate-hermit   # once per shell
just setup
```

`just setup` copies `.env.example` to `.env` if needed, fetches the tools,
starts the Docker services, runs the migrations, installs the web
dependencies, and installs the Git hooks.

| Service | Port | Used for |
|---|---|---|
| Postgres | 5432 | Event store |
| Redis | 6379 | Pub/sub, presence |
| MinIO | 9000 | Media storage |
| Keycloak | 8180 | Local OAuth/OIDC tests |
| Adminer | 8082 | Database browser |
| Prometheus | 9090 | Metrics |

```bash
just relay   # relay at ws://localhost:3000
just down    # stop the services, keep data
just reset   # wipe local data and recreate it
```

## Make a change

1. **Branch from `main`.** One logical change per PR. Split a bug fix from a
   refactor.
2. **Write the test with the change.** A bug fix includes a regression test
   that fails without the fix. If a test is impractical, say why in the PR.
3. **Run `just ci`.** It runs formatting, clippy, the static checks, the Rust
   unit tests, and the web build. `just fix-all` fixes formatting. Run
   `just test` too if you touched `buzz-relay`, `buzz-db`, or `buzz-auth`.
4. **Commit signed.** Sign each commit (`-S`) so its authorship is verifiable:

   ```bash
   git commit -S -s -m "fix(relay): reject expired NIP-42 challenges"
   ```

   Use [Conventional Commits](https://www.conventionalcommits.org/). The type
   (`feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `ci`, `perf`) is
   required; the scope is optional. The `-s` sign-off is a convention, and the
   `commit-msg` hook adds it; `git rebase` and `git cherry-pick` need
   `--signoff`.
5. **Open a draft PR.** The PR title becomes the squash commit on `main`, so
   it follows the same format. The description says what problem it solves,
   the key decisions, how you tested it, and any deferred follow-up. Link the
   Linear issue.
6. **Get an independent review.** Ask an agent session that did not write
   the change, such as another Ghost Kitchen agent or a separate Claude Code or Codex
   session, to review the PR and post its findings as a comment. Fix or
   explicitly decline each blocker.
7. **Merge** when both gates in
   [AGENTS.md](AGENTS.md#before-merging-a-pr) hold for the head commit: tests,
   lint, and CI pass, and the independent review's blockers are resolved. No
   human approval is required. Squash-merge.
8. **Ship it.** Image builds and deployment are separate from merging.
   Operators can build and promote pinned digests as described in
   [voltage/images/README.md](voltage/images/README.md#deploying-a-digest).

Dependent PRs can form a GitHub stack. Merge a stack with
`gh stack merge <top-pr> --squash --yes`; `gh pr merge` fails on stacked PRs.

### Reading CI Result

The [Order Up guide](docs/order-up.md) covers project enrollment, verifier checks and the worker handoff.

[`CI Result`](.github/workflows/ci.yml) summarizes the jobs in the CI workflow,
including both PostgreSQL lanes. A docs-only change can pass with the Rust jobs
skipped. If a job fails or gets cancelled, open the **Check job results** step
to find it. Check separate workflows, such as the verifier image test, before merging.

When you add a job to the CI workflow, include its ID in `result.needs`.
GitHub only includes direct dependencies in the results that this step reads.

## Code style

- `rustfmt` defaults, and clippy with warnings as errors
  (`cargo clippy --all-targets --all-features -- -D warnings`). If a warning
  is a false positive, add a targeted `#[allow(...)]` with a comment.
- No `unsafe` code.
- `thiserror` for library errors, `anyhow` in binaries. No `unwrap()` or
  `expect()` in production paths; tests may use them.
- `tracing` for instrumentation, with structured fields:
  `tracing::info!(channel_id = %id, event_kind = kind, "event ingested")`.
- New public API has doc comments.

## Design rules

- **The relay is the single source of truth.** Crates communicate through the
  database and Redis pub/sub, not through calls across crate boundaries
  (except shared `buzz-core` types).
- **Event kinds are the only switch.** A new feature is a new event kind, not
  a new endpoint or a change to an existing kind's meaning.
- **Follow [VISION.md](VISION.md).** Paseo is the front end; do not add
  features that need a Ghost Kitchen desktop, mobile, or web client.

[ARCHITECTURE.md](ARCHITECTURE.md) describes the relay in depth.

## Add an event kind

1. **Define the constant** in `crates/buzz-core/src/kind.rs`, in the
   documented sub-range that fits, and add it to `ALL_KINDS`. Check that
   array for collisions.

   ```rust
   /// My feature: what this event represents.
   pub const KIND_MY_FEATURE: u32 = 4XXXX;
   ```

2. **Define the payload type** in `crates/buzz-core/src/` if the content is
   structured JSON.
3. **Register the required scope** in `required_scope_for_kind()` in
   `crates/buzz-relay/src/handlers/ingest.rs`. It decides which auth scope a
   caller needs to submit the event.
4. **Add side effects** in `handle_side_effects()` in
   `crates/buzz-relay/src/handlers/side_effects.rs`. It runs after the event
   is stored: notifications, cache invalidation, derived data.
5. **Persist and query** in `crates/buzz-db/src/` if the event needs more than
   the generic event store.
6. **Search.** Postgres FTS indexes stored events through the generated
   `events.search_tsv` column. To keep a private kind out of search, add it to
   the exclusion in that column's definition; read
   [docs/database.md](docs/database.md) first.
7. **Test.** A unit test for the payload in `buzz-core`, and an integration
   test in `crates/buzz-test-client/tests/` that sends the kind and checks the
   behavior.
8. **Document** the kind in its spec under `docs/nips/`, or add a spec there
   if the kind starts a new protocol.

The audit log captures every event; it needs no change.

## Add an HTTP endpoint

Prefer a signed event over a new endpoint. The relay's HTTP surface is
deliberately narrow: NIP-11 and NIP-05 metadata, `/events`, `/query`,
`/count`, `/hooks/{id}`, Blossom media, git smart HTTP, git policy hooks, and
health probes. If you still need one:

1. Add the handler under `crates/buzz-relay/src/api/`. Resolve the request's
   community before any auth or data lookup, use NIP-98 for user credentials,
   and keep community scoping explicit.
2. Register the narrowest route in `crates/buzz-relay/src/router.rs`.
3. Return errors with `api_error()`, `internal_error()`, and `not_found()`
   from `crates/buzz-relay/src/api/mod.rs`.
4. Test auth, community scoping, and the success path with the
   `buzz-test-client` harness.
5. Document the endpoint in [ARCHITECTURE.md](ARCHITECTURE.md).

## Add a CLI command

Agent-facing features start in `crates/buzz-cli`: add the subcommand, then
wire the REST or WebSocket call in `client.rs`. Follow the output contract in
[crates/buzz-cli/README.md](crates/buzz-cli/README.md): JSON arrays for reads,
`{event_id, accepted, message}` for writes, and the documented exit codes.

## License

By submitting a new contribution, you agree to offer your original work
under both the [MIT License](LICENSE-MIT) and the [Apache License 2.0](LICENSE).
Recipients may choose either license (`MIT OR Apache-2.0`).

Keep existing copyright and license notices when editing or importing code.
Identify third-party sources and their licenses in your PR. Apply the dual
license only to material you have the right to offer under both terms.
See [License](README.md#license) for how this applies to inherited code.
