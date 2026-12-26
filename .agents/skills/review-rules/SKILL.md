---
name: review-rules
description: Defects reviewers find most often, with concrete failure patterns. Read before writing or reviewing code that handles failures, async results, persistence, queues, boundary decoders, Paseo plugin UI, or regression tests.
---

# Review rules (detail)

`AGENTS.md#review-rules` lists the nine rules. This file holds the patterns
behind them. For each rule, ask the check question before you write code.

## 1. Failures leave a durable record or propagate
Check: if this call fails, what persists so a retry happens?
- Never catch, log, and return success. A log line is not a record.
- If two stores can fail together (for example SQLite and a spool file on a
  full volume), track the lost coverage in memory at once, persist it when
  possible, and show it in the report. Write markers by temp file plus rename;
  a torn plain write reads back as null.
- A torn or unreadable queue line is quarantined and counted, not skipped.
- Separate "preparation failed, nothing was written" from "write outcome
  unknown". Only the second consumes an effect claim; the first allows a safe
  retry.
- Adapter failures (timeout, access denied) become typed, sanitized failure
  steps. Keep prior dated evidence (links, rollback pins) next to the new
  failure; never replace the report and lose it.
- Check known failures before any pending or propose result. An early return
  on "pending" must not mask a failed pin, or a later healthy read bypasses
  the failure freeze.

## 2. Fence async results by generation
Check: could an older result land after a newer one?
- Reserve a generation before observing. Reject stale results before they
  claim an effect or write state.
- Read pending state before reading local rows, or retry the snapshot when
  recovery changed it. Comparing only before/after counts misses a drain plus
  an equal number of new enqueues; compare a spool identity (size, mtime) too.
- Completed runs stay terminal: replay returns the terminal report and
  requires a new run to act.
- Track success evidence per item (image and digest), not one global flag.
- Replaying expired observations still advances any stored high-water mark
  without adding current usage.
- Refresh and retry actions that join a pending refresh must wait for it and
  then re-check; do not accept a pre-press result.
- A host API missing a field (for example no cwd) must not fall back to
  comparing a stored value with itself. Capture the value at the start of
  the action.

## 3. Regression tests bind the production seam
See "Review-proven test standards" in [TESTING.md](../../../TESTING.md).
- Remove the guard; the test must fail. Assert the thing exists before
  comparing positions (a search returning -1 passes ordering checks).
- Run the real path: a routed Pod, not a fixture that supplies its own
  receipt; both hosts, not placeholder components.
- Reproduce the race itself. A test that reads rows and pending state before
  the delay passes either way.
- Cover each branch that grants or withholds a secret or capability with one
  explicit test (for example a manager-started task gets no coder secret).
- Layout claims (phone width, clipped text) need a real viewport check; do not
  force wrapping or sizes in fixture CSS.
- Patches to upstream code that assert only "needle appears once" cannot show
  the variables are in scope; add a check for the injected scope or fail
  loudly, never silently drop the feature inside a try.

## 4. Bound every resource
Check: what happens after a day-long outage?
- Cap stored size and replay batch size; yield between batches so recovery
  cannot hold the event loop.
- Cap upstream-supplied delays (Retry-After, cooldowns) and make them
  clearable by Refresh.
- Set a busy timeout or retry once on read-only SQLite opens that race a
  writer.
- When a cap truncates data, say so in the output ("at least").
- Dedup keys must include whatever distinguishes distinct items (turn
  sequence, timestamp) or document why the id is unique.
- Capacity checks added in an upgrade must not break journals that already
  sat near the old limits.

## 6. A guard must not hide the only way to recover
Check: if the assumed state is wrong, where does the user click next?
- Name the actual fix. An expired grant needs "renew enrollment", not
  "enable permission"; distinguish absent grant from missing permission end
  to end (server error, client text, test).
- Point to the control that exists in that state (hosted vs personal host
  labels). Verify the label in the UI before you write it in text or tests.
- Drop dead branches left by the guard; branch on typed variants, not
  message text.

## 7. Accessibility
One owner per actionable label; keep doc comments on the function they
describe.

## 8. Every input modality is a first-class path
Keyboard, pointer and hotkey paths must not diverge. After Space/Enter,
assert the active element and that it is still in the viewport.

## 9. Preserve exact boundary decoders and wire output
Check: did unifying into a shared enum widen an exact-match boundary, re-parse
the same string, or alter emitted output?
- Separate strict exact-match wire/saved-state decoders from permissive or
  normalized parsers (case-folding, executable-path basename stripping,
  aliases). Never route a legacy-detection boundary through a normalized parser
  that silently accepts previously unknown values: for example, saved-launch
  decoding in `crates/buzz-cli/src/commands/paseo/agent_settings.rs` must keep
  aliases and path forms unknown so `Save` still requires `replace_unknown`
  confirmation, and persona runtime-ID matching in
  `crates/buzz-persona/src/resolve.rs` must match exact IDs rather than
  normalizing variants that previously fell through to `GOOSE_*`.
- Parse untrusted input once at the boundary and thread the typed value (such
  as a parsed `ModelRef`) into downstream projection helpers instead of
  re-parsing the raw string; preserve existing distinctions between blank and
  absent fields.
- Preserve runtime- and wire-specific emission ordering when consolidating
  projections (for example `BUZZ_AGENT_MODEL` before `BUZZ_AGENT_PROVIDER` in
  `buzz pack inspect`). Pin exact ordering and rejected alias inputs with
  regression tests.

## Area skills
- Paseo Setup UI, onboarding guide, journey tests:
  [paseo-setup-ui](../paseo-setup-ui/SKILL.md)
- buzz-agent job-git and tooling scripts:
  [buzz-agent-job-git](../buzz-agent-job-git/SKILL.md)

## Scope and base (all PRs)
- Draft PRs must target the approved base SHA. A PR on an old base that drops
  newer pins, headers, or assertions is a blocker.
- Descriptions must match the candidate behavior; correct predicates the
  code does not implement.
