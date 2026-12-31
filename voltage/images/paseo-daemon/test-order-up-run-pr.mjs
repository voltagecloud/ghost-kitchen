import assert from "node:assert/strict";
import { runPrResult } from "./order-up.mjs";

const runId = "22222222-2222-4222-8222-222222222222";
const head = "b".repeat(40);

// Authoritative /pr-status response passes through policy and action fields,
// while stripping untrusted/private fields such as instructions.
const rich = JSON.parse(runPrResult(JSON.stringify({
  id: runId,
  identifier: "PA-22222222",
  attempt: 1,
  stage: "pr_open",
  head,
  pr_url: "https://github.com/voltagecloud/backend/pull/2524",
  target_id: "backend",
  repository: "voltagecloud/backend",
  github_status: "ok",
  pr: { number: 2524, state: "open", draft: true, observed_head: head, head_matches: true },
  repository_policy: { merge_mode: "manual", auto_open_pr: false, draft_only: true },
  permitted_actions: ["revise_draft", "verify_pr"],
  denied_actions: {
    publish_pr: { code: "draft_only_repository", bound: "auto_open_pr=false", required_actor: "human_owner", next_action: "verify_pr_or_promote_manually_on_github" },
    merge_pr: { code: "draft_only_repository", bound: "auto_open_pr=false", required_actor: "human_owner", next_action: "verify_pr_or_promote_manually_on_github" },
  },
  observed_at: "2026-12-31T21:00:00Z",
  source: "controller",
  instructions: "private prompt must never leak",
  extra_untrusted: "must be stripped",
}), runId));

assert.equal(rich.id, runId);
assert.equal(rich.repository, "voltagecloud/backend");
assert.deepEqual(rich.permitted_actions, ["revise_draft", "verify_pr"]);
assert.equal(rich.denied_actions.merge_pr.code, "draft_only_repository");
assert.equal(rich.instructions, undefined);
assert.equal(rich.extra_untrusted, undefined);

// Legacy GET /api/v1/runs/{id} fallback still extracts safe run fields and strips instructions.
const legacy = JSON.parse(runPrResult(JSON.stringify({
  run: { id: runId, head, stage: "ready", instructions: "private" },
}), runId));
assert.deepEqual(legacy, { id: runId, head, stage: "ready" });

// Mismatched run ID fails closed.
assert.throws(() => runPrResult(JSON.stringify({ id: "33333333-3333-4333-8333-333333333333" }), runId), /unexpected Order Up run/);
assert.throws(() => runPrResult(JSON.stringify({ run: { id: "33333333-3333-4333-8333-333333333333" } }), runId), /unexpected Order Up run/);

console.log("PASS: run_pr authoritative status whitelist and legacy fallback");
