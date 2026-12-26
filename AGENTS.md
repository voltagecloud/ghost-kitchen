# AGENTS.md — guide for AI agents working on Ghost Kitchen

Ghost Kitchen includes the relay, the `buzz` CLI, the agent
harness, the Sandbox manager, and the images and Paseo plugins that run
Voltage's remote agents. [README.md](README.md) shows what runs where.
[CONTRIBUTING.md](CONTRIBUTING.md) covers setup and the PR workflow for
everyone; this file adds what agents need.

---

## Product contract

Before you plan or review a non-trivial change:

1. Read [VISION.md](VISION.md). It states Voltage's direction: Paseo is the
   front end, the relay is the record, and the relay is the only way into a
   Sandbox.
2. Read [TESTING.md](TESTING.md) and any `TESTING.md` in the crates you touch.
3. For any change to `migrations/`, `schema/`, or a `buzz-db` query that
   depends on schema shape, read [docs/database.md](docs/database.md): no new
   triggers, functions, or foreign keys; no data backfills in migrations;
   update every schema location; keep every migration compatible with the
   relay that is deployed in prod.
4. For remote agents, the Sandbox manager, or Paseo, read
   [voltage/remote-agents.md](voltage/remote-agents.md) and the spec in
   [docs/remote-agents.md](docs/remote-agents.md).
5. For Paseo Setup UI or `voltage/onboarding.md`, read
   [.agents/skills/paseo-setup-ui/SKILL.md](.agents/skills/paseo-setup-ui/SKILL.md);
   user-visible changes need desktop and phone walkthroughs through first
   reply, not only component fixtures.
6. Check that the design advances VISION.md, or at least does not contradict
   it. Call out any intentional tension.

The code describes the product today; VISION.md describes where it is going.
A locally correct change can still be wrong if it works against that
direction. Exercise the real workflow for user-visible or integration
behavior; green CI and runtime evidence answer different questions.

---

## Working with Order Up

Use target `ghost-kitchen` for `voltagecloud/ghost-kitchen`. Follow the
[agent handoff](docs/order-up.md#agent-handoff) before opening a branch.

## Before merging a PR

Open work in progress as a draft PR. A PR may be marked ready and
squash-merged only when both gates hold for its current head commit. No human
approval is required, and there is no CodeRabbit.

1. **Tests, lint, and CI pass.** Run `just ci` before you push (formatting,
   clippy, static checks, unit tests, web build), plus `just test` or the
   image's test script when your change needs them. Every CI check on the head
   commit passes; a skipped check counts as passing.
2. **Another agent session reviewed it.** The reviewer is an agent session
   that did not write or direct the change: for example another Ghost Kitchen agent
   (Forseti, Heimdall, or a teammate's agent), or a separate Claude Code or
   Codex session. It starts from the PR itself (the diff, description, and
   linked issue), not from the author's conversation, so a fork of the
   author's session does not count. It reviews as described under
   [Reviewing](#reviewing) and posts the review on the PR as a comment that
   names the reviewing agent and the commit it reviewed. The author fixes or
   explicitly declines each blocker. When fixes change behavior, the reviewer,
   or another independent session, checks them before merge. Commits after the
   review that go beyond its fixes need a new review.

   `buzz-subagent review` inside a Sandbox is a good check before you
   publish, but it does not post to the PR, so it does not satisfy this gate.

Also exercise the changed behavior when you can: a local relay for relay
changes, the affected command or flow for CLI and Paseo changes, the image's
test script for image changes. Documentation-only changes need content, link,
and diff checks instead.

The agent that merges confirms both gates first: `gh pr checks <pr>` is green
for the head commit, and the PR has an independent review comment whose
blockers are resolved.

PRs linked as a GitHub stack cannot be merged one at a time with
`gh pr merge`. Use `gh stack merge <top-pr> --squash --yes`, then confirm the
commits landed on `main` before you restack anything.

## Reviewing

- Before you review, read [VISION.md](VISION.md) and the PR's stated goal and
  linked Linear issue. Review the change against what it is trying to do.
- Check the change against the [review rules](#review-rules).
- Judge minimalism, elegance, and correctness, aiming for 9/10 on each. A
  score below 9 names the concrete defect and the fix.
- Recommend blocking only for a concrete correctness, security, or
  agreed-contract defect with a realistic failure scenario: state the defect,
  how it fails, and the fix. Label everything else (nits, wording,
  speculative hardening, out-of-scope improvements) as optional.
- Put all findings in the first review. Later reviews check earlier blockers
  and defects that the fixes introduced; reopen other areas only on new
  evidence of a material defect.
- Post reviews as PR comments, never as Request Changes. Start the comment
  with the reviewing agent and the commit reviewed. The PR author decides
  which findings to fix, and declines a blocker only with a stated reason.

---

## Repository structure

```
crates/
  # Relay and storage
  buzz-relay              WebSocket relay: NIP-01/29/42, HTTP bridge, git, media, workflows
  buzz-core               Event types, verification, filter matching, kind registry (kind.rs)
  buzz-db                 Postgres event store and data access
  buzz-auth               NIP-42 / NIP-98 / NIP-OA authentication and authorization
  buzz-pubsub             Redis fan-out, presence, typing
  buzz-search             Postgres full-text search, scoped by community
  buzz-audit              Hash-chain audit log
  buzz-media              Blossom media on S3, validation, thumbnails
  buzz-workflow           YAML workflow engine (evalexpr conditions)
  buzz-pair-relay         Sidecar relay for NIP-AB device pairing
  buzz-admin              Operator CLI (members, migrations, keys)
  # Remote agents
  buzz-sandbox-reaper     Sandbox manager (`serve`) and reaper (`reconcile`)
  buzz-backend-kubernetes Kubernetes provider for agent Sandboxes
  buzz-backend-relay      Provider that runs Sandbox sessions through the manager over the relay
  buzz-session-control    Kind 24210 session-control events between provider and manager
  buzz-remote-sessions    Client for provider binaries and thread-bound Sandbox sessions
  buzz-acp                ACP harness that bridges Ghost Kitchen threads to Claude Code, Codex, or buzz-agent
  buzz-agent              Minimal ACP agent (the "Ghost Kitchen agent" harness option)
  buzz-dev-mcp            Shell and file-edit MCP tools for buzz-agent
  sprig                   One binary bundling buzz-acp, buzz-agent, and buzz-dev-mcp
  buzz-persona            Persona pack parser (.persona.md)
  # Clients and integrations
  buzz-cli                The `buzz` CLI, including `buzz paseo` and the Paseo ACP bridge
  buzz-ingest             GitHub, Linear, and Slack webhooks published as Ghost Kitchen threads
  buzz-sdk                Typed Nostr event builders
  buzz-ws-client          Shared NIP-42 WebSocket client
  git-sign-nostr          Sign git commits with a Nostr key (NIP-GS)
  git-credential-nostr    NIP-98 git credential helper for the relay's git server
  # Testing and verification
  buzz-test-client        Integration and E2E tests, load generator
  buzz-conformance        Trace replay checker for the multi-tenant TLA+ model
  buzz-datastore-tracing  Datastore tracing policy macros
  buzz-deletion           Community deletion engine (no deletion jobs run in prod)
  buzz-relay-mesh         Inter-relay QUIC mesh (opt-in with BUZZ_MESH=on; off in prod)

voltage/
  images/                 Dockerfiles and tests: buzz-agent, buzz-sandbox-reaper, paseo-daemon, buzz-ingest
  paseo-setup/            "Ghost Kitchen Setup" Paseo plugin
  onboarding.md           Developer onboarding
  remote-agents.md        Operator guide and reference for the agent stack

deploy/charts/buzz/       Relay Helm chart (what prod deploys)
docs/                     Protocol specs (docs/nips), relay design and operations notes
migrations/, schema/      SQL migrations and the declarative schema
web/, admin-web/          Static bundles served by the relay
```

---

## Getting started

```bash
. ./bin/activate-hermit   # pinned toolchain (Rust, Node, pnpm, just, lefthook)
just setup                # .env, tools, Docker services, migrations, Git hooks
just relay                # relay at ws://localhost:3000
just ci                   # run before any PR
```

---

## Quality gates

Run `just ci` before every PR. It runs formatting, lint, and static checks;
Rust unit tests; and the web build. Clippy passing does not mean fmt passes;
run both.

Run `just test` for integration tests if you touched `buzz-relay`, `buzz-db`,
or `buzz-auth`. It needs Postgres and Redis (`just setup` starts them).

Run the image's own test script if you touched `voltage/images/<name>/`; see
[voltage/images/README.md](voltage/images/README.md#build-and-test-locally).

`just setup` installs lefthook hooks. Pre-commit fixes formatting and
re-stages it; unfixable lint blocks the commit. Pre-push runs the file-size
gate and the Rust unit tests, scoped to the files this branch changed against
`origin/main` (`git diff origin/main...HEAD`). Run `just fix-all` to fix all
formatting at once.

Activate Hermit (`. ./bin/activate-hermit`) before you run Git or hooks, so
the pinned toolchain wins over Homebrew. The hooks pin it themselves through
`bin/.lefthookrc`.

**Sign your commits** with `git commit -S -s`. Branch protection requires
signatures on `main`; squash merges satisfy it because GitHub signs the merge
commit, so signing your branch commits is a convention that keeps authorship
verifiable. The `-s` sign-off is also a convention; the `commit-msg` hook adds
it to commits you create, but `git rebase` and `git cherry-pick` need
`--signoff`.

Also:
- No `unsafe` code.
- No new `unwrap()` or `expect()` in production paths; use `?` and proper
  error types.
- New public API needs doc comments.

---

## Review rules

Reviewers check these first. Patterns and examples:
[.agents/skills/review-rules/SKILL.md](.agents/skills/review-rules/SKILL.md).
Order Up gates: [.agents/skills/order-up-review/SKILL.md](.agents/skills/order-up-review/SKILL.md).
Area procedures: [Paseo Setup UI](.agents/skills/paseo-setup-ui/SKILL.md)
(walkthrough evidence, journey tests, copy) and
[buzz-agent job-git](.agents/skills/buzz-agent-job-git/SKILL.md) (deadlines,
size limits, tooling scripts).

1. **Every caught failure leaves a durable retry record or propagates.** Never
   catch, log, and return success; never turn a failure into success or an
   empty result; never delete the journal before the retry succeeds.
2. **Fence async results by generation; clear derived metadata on every
   removal path.** Check the result is still the newest before writing.
   Backfill and live subscriptions must overlap.
3. **Regression tests bind the production seam and can fail.** If removing
   the guard fails no test, it protects nothing. See "Review-proven test
   standards" in [TESTING.md](TESTING.md).
4. **Bound every resource, loop, and process tree.** Cap output, storage, and
   replay batches. Retry loops need backoff and a terminal state.
5. **One user action is one atomic persist.** Persist one snapshot, or order
   writes so every prefix is consistent and the rest retries durably (rule 1).
6. **A guard must not hide the only way to recover.** If the state it assumes
   goes wrong, the user must still be able to get back.
7. **New UI has explicit accessibility semantics.** One owner per actionable
   label, no duplicate screen-reader stops.
8. **Every input modality is a first-class path.** Keyboard, pointer, and
   hotkey paths must not diverge; test the non-primary ones.
9. **Preserve exact boundary decoders and wire output when unifying types.**
   Keep strict exact-match decoders separate from permissive/normalized parsers
   so unknown legacy inputs still trigger confirmation or fallback paths; parse
   once at the boundary and preserve emitted field and env ordering.

---

## Key patterns

**Wrapped enums and consuming typestates.** Prefer strong algebraic types over
raw `serde_json::Value` probing, stringly-typed discriminants, option bags, or
multi-boolean state flags. Model domain variants, commands, protocol messages,
and runtime states as wrapped-struct enums (`Variant(VariantStruct)` or
`Box<VariantStruct>`): each inner struct owns its variant-specific fields,
invariants, and `impl` methods, while the outer enum owns shared logic, wire
framing, and exhaustive `match` dispatch. For critical multi-step control flow,
authorization proofs, outbox/queue retirement, and destructive lifecycle
actions, use linear consuming typestates (`self -> NextState` with
`compile_fail` doctests and validator-bound proofs) so illegal states and
transitions cannot compile. Parse untrusted JSON and SQL rows once at the
boundary, keep strict wire/legacy decoders separate from normalized parsers,
and isolate malformed display fields from safety-critical decisions (see review
rule 9).

**Prefer Nostr events over new HTTP endpoints.** The relay's primary API is
NIP-29 over WebSocket. Model a new operation as an event kind (add it to
`crates/buzz-core/src/kind.rs` first, then handle it in `buzz-relay`). You get
real-time fan-out, channel scoping, and the auth pipeline for free. HTTP is
for things that need it: Blossom media, webhooks, git smart HTTP, NIP-11 and
NIP-05 metadata, health probes, and the generic bridge endpoints
(`POST /events`, `POST /query`, `POST /count`; NIP-50 `search` filters on
`/query` go to `buzz-search`). Every HTTP path keeps the host-derived
community boundary. Protocol reference: https://github.com/nostr-protocol/nips

**Keep Paseo out of the relay.** Paseo integration lives in the CLI
(`crates/buzz-cli/src/commands/paseo*`, `acp_bridge/`), the daemon image and
its plugins (`voltage/images/paseo-daemon/`), and the setup plugin
(`voltage/paseo-setup/`). The relay sees ordinary signed events from the
daemon's gateway key.

**Agent-facing operations go in `buzz-cli`.** Add a subcommand there first,
then wire the REST or WebSocket call in `client.rs`. `buzz-dev-mcp` (shell
and file tools for `buzz-agent`) is separate.

**Channel scoping.** Events inside a channel carry its id in an `h` tag
(NIP-29), not an `e` tag; filters and queries within a channel scope by `h`.
Addressable events that describe a channel carry its id in their `d` tag
instead: kind 39000 (metadata), 39001, 39002 (membership). `get_channels`
resolves a user's channels from the `d` tag of their kind 39002 events. The
relay leaves system channels out of these reads unless the filter asks for
them (see `docs/nips/NIP-CL.md`).

**Workflow conditions.** `buzz-workflow` evaluates conditions with
[evalexpr](https://docs.rs/evalexpr). Keep expressions simple and testable.

**Thread counters.** `reply_count` and `descendant_count` are materialized on
thread roots. Code that inserts replies must update them; follow the existing
reply handlers.

---

## Agent CLI (`buzz`)

The ACP harness injects `BUZZ_RELAY_URL`, `BUZZ_PRIVATE_KEY`, and
`BUZZ_AUTH_TAG` into agent processes. In development, set `BUZZ_PRIVATE_KEY`
and `BUZZ_RELAY_URL` yourself. Build with `cargo build --release -p buzz-cli`;
the binary is `./target/release/buzz`.

`buzz://message?channel=<uuid>&id=<hex>` links name a message. Pass one
directly:

```bash
buzz --format compact messages thread --link '<buzz://message?...>'
```

The message ID is authoritative: `messages thread` checks its channel and
derives its thread root. An optional `thread` parameter is accepted only when
it matches that root. `--channel <uuid> --event <hex>` also works.

Event reads return JSON arrays with the seven signed Nostr event fields
(`id`, `pubkey`, `kind`, `content`, `created_at`, `tags`, `sig`). Writes return
`{event_id, accepted, message}`; creates add the entity ID. Exit codes:
0 ok, 1 input error, 2 network or relay, 3 auth, 4 other, 5 write conflict
(NIP-33 last-write-wins).

`--format` is a global flag and goes before the subcommand:
`buzz --format compact channels list`. Without it the CLI reads
`BUZZ_OUTPUT_FORMAT` (unknown values mean `json`). `buzz-acp` sets `agent` for
agent processes: event reads drop `sig`, trim the NIP-OA `auth` tag to
`["auth", <owner>]`, and fold NIP-10 `root`/`reply` tags into `reply_to` (plus
`thread_root` on nested replies).

[crates/buzz-cli/TESTING.md](crates/buzz-cli/TESTING.md) is the live-testing
runbook.

---

## Testing

```bash
just test-unit    # unit tests, no infrastructure
just test         # unit and integration tests (Postgres and Redis)
```

E2E tests live in `crates/buzz-test-client/tests/` (for example
`e2e_relay.rs`, `e2e_media.rs`, `e2e_nostr_interop.rs`, `e2e_git.rs`).
[TESTING.md](TESTING.md) covers the live relay and live-agent walkthroughs.

## Common gotchas

1. **Channel metadata is kind 39000, not 41.** Kind 41 is unused NIP-01. All
   kinds are in `crates/buzz-core/src/kind.rs`.
2. **Relay queries must name `kinds`.** Omitting `kinds` trips the p-gate
   (403).
3. **`messages search` picks its own kinds.** Do not add a `--kinds` option.
   Raw relay filters still need explicit kinds.
4. **Worktrees: `cd` in the same command.** The shell's working directory does
   not persist between tool calls: `cd /path && cargo build`.
5. **`pgschema` skips seed rows and some storage parameters.**
   `schema/schema.sql` is an ordered `\i` manifest: each
   `schema/tables/public/<table>.sql` holds only that table's `CREATE TABLE`
   and `CREATE INDEX`; types, functions, partitions, triggers, and seed rows
   live in sibling `schema/` directories. `./bin/pgschema apply` does not run
   `INSERT`s or keep every storage parameter, so put each such invariant in
   `scripts/reconcile-schema-after-pgschema.sql` as an idempotent statement
   plus a live assertion. Every `pgschema apply` caller must run that script,
   from the repository root so it reads `.pgschemaignore`; from elsewhere a
   re-apply plans to drop the partitions the relay created at runtime.
6. **Name the cluster in every `kubectl` command.** The agent stack runs in
   staging; pass `--context agent-cluster`, because a default context may
   point at prod.

---

## See also

- [CONTRIBUTING.md](CONTRIBUTING.md): setup, PR workflow, adding event kinds and endpoints
- [TESTING.md](TESTING.md): tests and live walkthroughs
- [ARCHITECTURE.md](ARCHITECTURE.md): relay design
- [voltage/remote-agents.md](voltage/remote-agents.md): the agent stack
- [docs/README.md](docs/README.md): specs and design notes
