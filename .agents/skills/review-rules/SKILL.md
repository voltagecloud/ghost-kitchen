---
name: review-rules
description: Defects reviewers find most often, with concrete failure patterns. Read before writing or reviewing code that handles failures, async results, persistence, queues, Paseo plugin UI, or regression tests.
---

# Review rules (detail)

`AGENTS.md#review-rules` lists the eight rules. This file holds the patterns
behind them. For each rule, ask the check question before you write code.

## 1. Failures leave a durable record or propagate
Check: if this call fails, what persists so a retry happens?
- Never catch, log, and return success. A log line is not a record.
- If a partial failure can orphan committed state (a row, grant, or resource
  with no owner), schedule its cleanup durably.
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

## 2. Old data never overwrites new
Check: could an older result or save land after a newer one?
- When one save advances a revision, every editor still open on that object
  must pick it up. Test: save setting A while editor B is open, then save B.
- List every removal path that must clear derived metadata; test each one.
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

## 3. Tests go through the shipped code and can fail
Canonical text: "Review-proven test standards" in
[TESTING.md](../../../TESTING.md). Before you hand in a test, answer each:
- **Does it call production code?** A test helper or fake that builds the
  expected reply, receipt, or tag itself proves only the fake. Run a routed
  Pod, both real hosts, the shipped send path.
- **Does the flow connect?** If the feature imports or creates a session and
  then uses it, use that same session. A second test that opens a fresh
  fixture does not cover it. Keep the cold-open case too.
- **Can the fixture show the bug?** For a filter or permission, supply both
  the item that must pass and the item that must not (for example a private
  owner workspace with private activity beside a shared one). Empty lists and
  endpoints the stub never serves cannot fail.
- **Can each assertion fail?** `count >= before` on a count that never drops
  is vacuous; use `equal`. A search that returns -1 passes ordering checks, so
  assert the item exists first.
- **Did you remove the guard and see it fail?**
- **Does anything run it?** `git grep <test file name>` must show CI, a
  `test-image.sh`, or the `Justfile`.
- **Is timing safe on a loaded runner?** A one-second or whole-second expiry
  can leave milliseconds for setup. Give setup a wide budget and test expiry
  on its own.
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
- A containment failure (a process, path, or sandbox boundary that did not
  hold) is an error, not a warning.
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

## 5. One user action is one atomic persist
Check: if the process stops between two writes, is what remains consistent?
- Prefer one snapshot write. Otherwise order writes so each prefix is valid and
  the rest retries durably (rule 1).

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

## Area skills
- Paseo Setup UI, onboarding guide, journey tests:
  [paseo-setup-ui](../paseo-setup-ui/SKILL.md)
- buzz-agent job-git and tooling scripts:
  [buzz-agent-job-git](../buzz-agent-job-git/SKILL.md)
- PR base and description checks:
  [order-up-review](../order-up-review/SKILL.md).
