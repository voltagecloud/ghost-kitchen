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
