---
name: order-up-review
description: Procedure and pre-review gates for Order Up candidates, structured reviews, and Setup UI phone verification. Read when preparing, reviewing, or retrying an Order Up run.
---

# Order Up review gates

## Before dispatching review
1. Confirm the candidate is based on the expected base commit and the PR
   targets the approved base. Supply the incremental diff next to the full
   integration diff so new recovery logic is separable from inherited work.
2. Setup UI changes that require phone verification: confirm viewport size
   (390x844) and recovery evidence exist before review. Use disposable
   fixtures, grant permission, refresh successfully, and exercise hosted and
   personal hosts.
3. Do not edit paths the task or verifier lists as protected (it names them;
   for example the setup release workflow and packaging script); a candidate
   that does stops at needs_you. Read the actual list rather than assuming.
4. Do not remove a test, rename away a required test case, or add a skip; the
   `TEST_INTEGRITY` gate rejects it. Check that separately named regression
   tests and their original assertions remain intact before verification, and
   report only missing or changed cases.
5. Do not request another revision review on an unchanged head; require a
   new candidate SHA after a code-fix retry.
6. Say when a PR is a partial delivery; check every requested file change
   exists before asking for acceptance review.
7. Area procedures: [paseo-setup-ui](../paseo-setup-ui/SKILL.md),
   [buzz-agent-job-git](../buzz-agent-job-git/SKILL.md).

## Efficient hand-in and retries
- Keep edited Rust files `rustfmt`-clean before hand-in (run `rustfmt` on
  touched files when available, or match workspace formatting). Quick-stage
  `fmt` diffs are the most common avoidable verification retry.
- When recovering from a supplied reference patch, materialize it once,
  normalize leading tabs mechanically if needed, run `git apply --check`
  before editing, and verify the resulting tree hash. Limit follow-up reads to
  the incremental diff and affected consumer windows rather than reloading
  full files or artifacts across attempts.
- Use focused line ranges and incremental diffs on subsequent inspections
  instead of re-reading unchanged source sections.
- Never repeat an identical failing file edit; re-read the target line range
  and adjust the edit before retrying so loop guards do not halt the run.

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
