---
name: order-up-review
description: Procedure and pre-review gates for Order Up candidates, task intake, PR descriptions, retries, structured reviews, and Setup UI phone verification. Read when coding, preparing, reviewing, or retrying an Order Up run.
---

# Order Up review gates

## Before coding
- Check the pinned server has the routes and request types the task needs, the
  workflow inputs exist, and you may edit every file involved. Report an
  upstream prerequisite instead of building against a guessed contract.
- If the task needs a live or staging run, plan it now. A fixture-only test is
  not a substitute: record the result, or the exact blocker, in the PR.
- Keep a short checklist of the acceptance criteria.

## Ending a run
If the run prompt asks for an `order-up-result` block, end with it on every
outcome, including errors, in the shape the prompt gives. For a remote session
success needs the pushed branch and the 40-hex commit SHA. A progress note or a
"waiting" message ends the attempt without a result.

## Retries
Start from the previous head SHA, open findings, remaining criteria, check
results, and the existing draft PR number. Read the incremental diff first, then
surrounding code as needed.

## Test output
Run Rust tests with `BUZZ_*` and `NOSTR_*` unset (Sandbox values break config
tests). Save full logs to a temporary file; return totals, failing test names,
and short excerpts.

## PR description
Rewrite it whenever the candidate changes; check it at the review head
(`gh pr view`).
- Test names and counts match the last verifier or test run.
- Say when no production code changed, or when the work found no gap.
- List what was not tested live, and why.
- Do not claim behavior or predicates the code does not implement.
- Do what the task asks of PR metadata (assignee, required statements).

## Before dispatching review
1. Confirm the candidate is based on the expected base commit and the PR
   targets the approved base; an old base that drops newer pins, headers, or
   assertions is a blocker. Build the file list from the merge base and exact
   review SHAs, listing later `main` commits separately. Supply the incremental diff next to the full
   integration diff so new recovery logic is separable from inherited work.
2. Setup UI changes that require phone verification: confirm viewport size
   (390x844) and recovery evidence exist before review. Use disposable
   fixtures, grant permission, refresh successfully, and exercise hosted and
   personal hosts.
3. Treat `scripts/`, `.github/`, and verifier configuration as protected
   unless the task explicitly allows the edit. Also read the task's and
   verifier's protected list (for example the setup release workflow and
   packaging script); a candidate that edits a protected path stops at
   needs_you.
4. Do not remove a test or add a skip; the gate rejects it.
5. Do not request another revision review on an unchanged head; require a
   new candidate SHA after a code-fix retry.
6. Say when a PR is a partial delivery; check every requested file change
   exists before asking for acceptance review.
7. Area procedures: [paseo-setup-ui](../paseo-setup-ui/SKILL.md),
   [buzz-agent-job-git](../buzz-agent-job-git/SKILL.md).

## Structured review output
Use only the fields of the Order Up review schema: `verdict`,
`findings` (`severity`, `file`, `line`, `summary`, `rule_ref`,
`repeat_violation`, `deterministic_check_candidate`, `lens`), `test_integrity`,
`within_task_scope`, `decisions_honored`, `browser_criteria`, `efficiency`,
`assumptions`. Unknown fields (`agentId`, `detail`) fail the review. Validate
locally; on an invalid severity retry only the formatting.

## Blocked drafts
Keep a draft blocked while a required piece (release routes, verified
approval feed, workflow guard such as `expected_sha`) is missing in the
pinned server; state the blocker instead of claiming the flow works. Requests
that must work from Buzz bind the authenticated owner, agent, and original
thread to the same controller run.
