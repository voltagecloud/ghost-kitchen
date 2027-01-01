import { accessSync, constants, readFileSync } from "node:fs";

export function orderUpPlugins(enabled, path = "/opt/paseo-buzz/order-up", binary = "/usr/local/bin/order-up-server") {
  if (!enabled) return {};
  accessSync(binary, constants.X_OK);
  const { id } = JSON.parse(readFileSync(`${path}/paseo-plugin.json`, "utf8"));
  if (typeof id !== "string" || !/^[a-z][a-z0-9-]*$/.test(id) || id.startsWith("buzz-") || id === "constructor") {
    throw new Error("Invalid OrderUp plugin ID");
  }
  return { [id]: { source: "directory", path, enabled: true } };
}

export function stagingRequest(operation, args, text) {
  const [run, sha, ...images] = args;
  const submit = operation === "release_staging";
  if ((!submit && operation !== "release_status") || text !== undefined ||
      !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(run) ||
      (!submit && args.length !== 1)) {
    throw new Error("Expected a dedicated release UUID without text");
  }
  const path = `/api/v1/releases/ghost-kitchen/staging/${run}`;
  if (!submit) return { method: "GET", path };
  if (!/^[a-f0-9]{40}$/.test(sha) || !images.length ||
      images.some(image => !["buzz-agent", "buzz-sandbox-reaper"].includes(image)) ||
      new Set(images).size !== images.length) {
    throw new Error("Expected full lowercase SHA and distinct staging images");
  }
  return {
    method: "POST", path,
    body: { repository: "voltagecloud/ghost-kitchen", environment: "staging", sha, images: images.sort() },
  };
}

export function stagingStatus(raw, expectedRun, expectedOwner) {
  const invalid = () => { throw new Error("Invalid staging status. Reconcile the same release UUID."); };
  let status;
  try { status = JSON.parse(raw); } catch { invalid(); }
  const { run, approver, publication, deployment, verification, step, recovery, workflows, prs } = status ?? {};
  const summary = value => typeof value === "string" && /^[a-zA-Z0-9 _.,/-]{1,160}$/.test(value);
  const links = (values, pattern) => Array.isArray(values) &&
    values.every(value => typeof value === "string" && pattern.test(value));
  if (run !== expectedRun || approver !== expectedOwner ||
      !["pending", "partial or failed", "verified"].includes(publication) ||
      !["pending", "failed", "healthy"].includes(deployment) ||
      !["pending", "verified"].includes(verification) ||
      !summary(step) || !(recovery === null || summary(recovery)) ||
      (verification === "verified") !== (step === "complete") ||
      (step === "complete" && (publication !== "verified" || deployment !== "healthy" || recovery !== null)) ||
      !links(workflows, /^https:\/\/github\.com\/voltagecloud\/ghost-kitchen\/actions\/runs\/[1-9][0-9]*$/) ||
      !links(prs, /^https:\/\/github\.com\/voltagecloud\/(cd|voltage-terraform)\/pull\/[1-9][0-9]*$/)) invalid();
  return JSON.stringify({ run, approver, publication, deployment, verification, step, recovery, workflows, prs });
}

// The controller resolves the repository, PR and conversation from the bound runs.
export function draftRequest(operation, args, text, uuidPattern) {
  const [run_id, ref, attempt] = args;
  if (!uuidPattern.test(run_id)) throw new Error("Expected a run UUID");
  if (operation === "link_replacement") {
    if (args.length !== 3 || text !== undefined || !uuidPattern.test(ref) || ref === run_id ||
        !/^[1-9][0-9]*$/.test(attempt) || !Number.isSafeInteger(Number(attempt))) {
      throw new Error("link_replacement requires [stopped run UUID, replacement run UUID, stopped attempt]");
    }
    return { action: operation, run_id, replacement_run_id: ref, attempt: Number(attempt) };
  }
  if (args.length !== 2 || !/^[0-9a-f]{40}$/.test(ref)) throw new Error("Expected a full lowercase commit SHA");
  const request = { action: operation, run_id, head: ref };
  if (operation === "draft_description" && text === undefined) return request;
  if (operation !== "edit_draft_description" || !text) throw new Error("Unexpected draft action or text");
  let edit;
  try { edit = JSON.parse(text); } catch { throw new Error("Expected a JSON description edit"); }
  if (!edit || typeof edit !== "object" || Object.keys(edit).length !== 3 ||
      typeof edit.body_sha256 !== "string" || !/^[0-9a-f]{64}$/.test(edit.body_sha256) ||
      typeof edit.old_text !== "string" || !edit.old_text.trim() ||
      typeof edit.new_text !== "string" || edit.old_text === edit.new_text) {
    throw new Error("Expected body_sha256, unique old_text and different new_text");
  }
  return { ...request, body_sha256: edit.body_sha256, old_text: edit.old_text, new_text: edit.new_text };
}

const lowercaseUuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const lowercaseSha = /^[0-9a-f]{40}$/;

export function updateBranchResult(raw, expectedRunId, expectedHead, statusCode = 200) {
  if (typeof expectedRunId !== "string" || !lowercaseUuid.test(expectedRunId) ||
      expectedRunId === "00000000-0000-0000-0000-000000000000" ||
      typeof expectedHead !== "string" || !lowercaseSha.test(expectedHead)) {
    throw new Error("Invalid Order Up update_branch request state.");
  }
  if (!Number.isInteger(statusCode) || statusCode < 200 || statusCode >= 300) {
    const code = Number.isInteger(statusCode) ? statusCode : "unknown";
    throw new Error(`Order Up update_branch failed (HTTP ${code}). Check PR state with run_pr before retrying.`);
  }
  if (statusCode !== 200) {
    throw new Error(`Order Up update_branch returned unconfirmed HTTP ${statusCode}. Check PR state with run_pr before retrying.`);
  }
  const invalid = () => {
    throw new Error("Invalid Order Up update_branch response. Check PR state with run_pr before retrying.");
  };
  let parsed;
  try { parsed = JSON.parse(raw); } catch { invalid(); }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) invalid();
  const has = (key) => Object.hasOwn(parsed, key);
  const {
    ok, action, run_id, is_draft, confirmed, changed,
    head, previous_head, new_head,
    requires_fresh_ci, requires_fresh_review, approvals_invalidated,
  } = parsed;
  if (ok !== true || action !== "update_branch" || run_id !== expectedRunId ||
      typeof is_draft !== "boolean" ||
      typeof confirmed !== "boolean" || typeof changed !== "boolean" ||
      typeof requires_fresh_ci !== "boolean" ||
      typeof requires_fresh_review !== "boolean" ||
      typeof approvals_invalidated !== "boolean" ||
      (has("error") && parsed.error !== null) ||
      (has("errors") && parsed.errors !== null) ||
      (has("operation") && parsed.operation !== "update_branch") ||
      (has("draft") && parsed.draft !== is_draft)) {
    invalid();
  }
  const checkStatus = (expected) => {
    if (!has("status") || parsed.status !== expected) invalid();
    if (has("state") && parsed.state !== expected) invalid();
  };
  if (!confirmed && !changed) {
    checkStatus("pending");
    if (head !== expectedHead ||
        !has("previous_head") || previous_head !== expectedHead ||
        !has("new_head") || new_head !== null ||
        requires_fresh_ci !== true ||
        requires_fresh_review !== true ||
        approvals_invalidated !== false) {
      invalid();
    }
    throw new Error("Order Up update_branch is pending confirmation. Check PR state with run_pr before retrying; do not repeat the write.");
  }
  if (confirmed && !changed) {
    checkStatus("up_to_date");
    if (head !== expectedHead ||
        !has("new_head") || new_head !== expectedHead ||
        has("previous_head") ||
        requires_fresh_ci !== false ||
        requires_fresh_review !== false ||
        approvals_invalidated !== false) {
      invalid();
    }
    return JSON.stringify({
      ok: true,
      action: "update_branch",
      run_id: expectedRunId,
      confirmed: true,
      changed: false,
      head: expectedHead,
      new_head: expectedHead,
      is_draft,
      requires_fresh_ci: false,
      requires_fresh_review: false,
      approvals_invalidated: false,
    });
  }
  if (confirmed && changed) {
    checkStatus("updated");
    if (typeof head !== "string" || !lowercaseSha.test(head) || head === expectedHead ||
        !has("new_head") || new_head !== head ||
        !has("previous_head") || previous_head !== expectedHead ||
        requires_fresh_ci !== true ||
        requires_fresh_review !== true ||
        approvals_invalidated !== true) {
      invalid();
    }
    return JSON.stringify({
      ok: true,
      action: "update_branch",
      run_id: expectedRunId,
      confirmed: true,
      changed: true,
      head,
      previous_head: expectedHead,
      new_head: head,
      is_draft,
      requires_fresh_ci: true,
      requires_fresh_review: true,
      approvals_invalidated: true,
    });
  }
  invalid();
}

const runPrAllowedFields = [
  "id",
  "identifier",
  "attempt",
  "stage",
  "head",
  "pr_url",
  "target_id",
  "repository",
  "published_branch",
  "github_status",
  "pr",
  "land_queue",
  "repository_policy",
  "active_revision_owner",
  "auto_merge_routing",
  "permitted_actions",
  "denied_actions",
  "observed_at",
  "source",
];

// Whitelist authoritative PR status and policy fields returned by either
// GET /api/v1/runs/{id}/pr-status or the legacy GET /api/v1/runs/{id} fallback.
// Never pass through untrusted prompt/instructions text or unrelated fields.
export function runPrResult(raw, expectedRunId) {
  const parsed = JSON.parse(raw);
  const record = parsed?.run && typeof parsed.run === "object" ? parsed.run : parsed;
  if (!record || typeof record !== "object" || record.id !== expectedRunId) {
    throw new Error("unexpected Order Up run");
  }
  const out = {};
  for (const key of runPrAllowedFields) {
    if (Object.hasOwn(record, key)) {
      out[key] = record[key];
    }
  }
  return JSON.stringify(out);
}

// Only return controller-confirmed outcomes for the exact request. Never echo upstream prose.
export function closePrResult(raw, runId, head, statusCode) {
  const invalid = () => {
    throw new Error(`Order Up close_pr unconfirmed (HTTP ${statusCode}). Check controller support and run_pr. Do not repeat the write.`);
  };
  if (statusCode !== 200) invalid();
  let result;
  try { result = JSON.parse(raw); } catch { invalid(); }
  if (result?.ok !== true || result.action !== "close_pr" || result.run_id !== runId ||
      result.head !== head || result.confirmed !== true || result.merged !== false ||
      typeof result.changed !== "boolean" ||
      result.status !== (result.changed ? "closed" : "already_closed") ||
      result.error != null || result.errors != null ||
      ("state" in result && result.state !== "closed") ||
      ("closed" in result && result.closed !== true) ||
      ("operation" in result && result.operation !== "close_pr")) {
    invalid();
  }
  return JSON.stringify({
    ok: true, action: "close_pr", run_id: runId, head, confirmed: true,
    status: result.status, changed: result.changed, merged: false,
  });
}
