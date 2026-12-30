import { accessSync, constants, readFileSync } from "node:fs";

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const SHA_PATTERN = /^[0-9a-f]{40}$/;

export function parseConversationOrigin(context, proof) {
  if (typeof proof === "string" && /^[0-9a-f]{64}$/.test(proof) && typeof context === "string" && context) {
    try {
      const origin = JSON.parse(Buffer.from(context, "base64url").toString("utf8"));
      if (origin?.v === 1 && [origin.owner, origin.server_id, origin.agent_id].every(
        value => typeof value === "string" && value.trim(),
      )) return origin;
    } catch {}
  }
  throw new Error("Order Up conversation binding unavailable. Reopen the original conversation.");
}

export function updateBranchRequest(args, text, uuidPattern = UUID_PATTERN) {
  if (!Array.isArray(args) || args.length !== 2 || text !== undefined ||
      typeof args[0] !== "string" || !uuidPattern.test(args[0]) ||
      typeof args[1] !== "string" || !SHA_PATTERN.test(args[1])) {
    throw new Error("update_branch requires [original run UUID, full lowercase commit SHA] without text");
  }
  return { action: "update_branch", run_id: args[0], head: args[1] };
}

export function updateBranchResponse(raw, status = 200, expectedHead, expectedRunId) {
  const invalid = () => {
    throw new Error("Invalid update_branch response. Recheck run_pr before retrying.");
  };
  const refused = () => {
    throw new Error("Order Up update_branch refused. Recheck run_pr before retrying.");
  };
  if ((status !== 200 && status !== 202) ||
      typeof expectedHead !== "string" || !SHA_PATTERN.test(expectedHead) ||
      (expectedRunId !== undefined && (typeof expectedRunId !== "string" || !UUID_PATTERN.test(expectedRunId))) ||
      typeof raw !== "string") {
    invalid();
  }
  let parsed;
  try { parsed = JSON.parse(raw); } catch { invalid(); }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) invalid();
  if (parsed.ok === false ||
      (parsed.error !== undefined && parsed.error !== null) ||
      (parsed.errors !== undefined && parsed.errors !== null)) {
    refused();
  }
  if (parsed.ok !== undefined && parsed.ok !== true) invalid();
  if (parsed.action !== undefined && parsed.action !== "update_branch") invalid();
  if (parsed.operation !== undefined && parsed.operation !== "update_branch") invalid();
  if (parsed.run_id !== undefined) {
    if (typeof parsed.run_id !== "string" || !UUID_PATTERN.test(parsed.run_id) ||
        (expectedRunId !== undefined && parsed.run_id !== expectedRunId)) {
      invalid();
    }
  }
  if (parsed.head !== undefined && parsed.head !== null &&
      (typeof parsed.head !== "string" || !SHA_PATTERN.test(parsed.head))) {
    invalid();
  }
  if (parsed.draft !== undefined && typeof parsed.draft !== "boolean") invalid();
  const hasStatus = parsed.status !== undefined;
  const hasState = parsed.state !== undefined;
  if (hasStatus && (typeof parsed.status !== "string" || !parsed.status.trim())) invalid();
  if (hasState && (typeof parsed.state !== "string" || !parsed.state.trim())) invalid();
  if (hasStatus && hasState && parsed.status !== parsed.state) invalid();
  const outcome = hasStatus ? parsed.status : parsed.state;
  const runId = parsed.run_id;

  const pendingResult = () => JSON.stringify({
    ok: true,
    action: "update_branch",
    ...(runId ? { run_id: runId } : {}),
    status: "pending",
    message: "Update branch request accepted and pending; recheck run_pr to confirm the branch head.",
  });

  if (status === 202) {
    if (outcome !== undefined && outcome !== "pending" && outcome !== "accepted") invalid();
    if (outcome === undefined && parsed.ok !== true) invalid();
    if (parsed.head !== undefined && parsed.head !== null && parsed.head !== expectedHead) invalid();
    return pendingResult();
  }

  if (outcome === "pending" || outcome === "accepted") {
    if (parsed.head !== undefined && parsed.head !== null && parsed.head !== expectedHead) invalid();
    return pendingResult();
  }
  if (outcome === "updated") {
    if (typeof parsed.head !== "string" || parsed.head === expectedHead) invalid();
    return JSON.stringify({
      ok: true,
      action: "update_branch",
      ...(runId ? { run_id: runId } : {}),
      status: "updated",
      head: parsed.head,
      ...(parsed.draft !== undefined ? { draft: parsed.draft } : {}),
    });
  }
  if (outcome === "up_to_date") {
    if (parsed.head !== expectedHead) invalid();
    return JSON.stringify({
      ok: true,
      action: "update_branch",
      ...(runId ? { run_id: runId } : {}),
      status: "up_to_date",
      head: parsed.head,
      ...(parsed.draft !== undefined ? { draft: parsed.draft } : {}),
    });
  }
  invalid();
}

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
