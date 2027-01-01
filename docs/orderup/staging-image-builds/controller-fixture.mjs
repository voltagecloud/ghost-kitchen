// Offline reference model for the proposed OrderUp staging image build controller.
// Exercises POST /v1/staging-image-builds and GET /v1/staging-image-builds/{request_id}
// against immutable owner approvals, fixed dispatch payloads, and staging-image-build-v1
// evidence verification. Uses no live GitHub, AWS, ECR, or OrderUp services.

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const NIL_UUID = "00000000-0000-0000-0000-000000000000";
const SHA_RE = /^[0-9a-f]{40}$/;
const DIGEST_RE = /^sha256:[0-9a-f]{64}$/;
const DECIMAL_RE = /^[1-9][0-9]{0,19}$/;
const TAG_RE = /^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$/;
const SCAN_STATUSES = new Set([
  "complete",
  "in_progress",
  "pending",
  "failed",
  "unsupported",
  "unavailable",
  "access_denied",
  "unknown",
  "malformed",
]);
const SCAN_ALLOWED_KEYS = new Set(["status", "severity_counts", "requires_follow_up"]);
const SEVERITY_KEYS = ["critical", "high", "medium", "low", "informational", "undefined"];

export const DISPATCH_CONTRACTS = Object.freeze({
  buzz_agent: Object.freeze({
    repository: "voltagecloud/ghost-kitchen",
    workflow: ".github/workflows/images.yml",
    ref: "main",
    fullRef: "refs/heads/main",
    fixedInputs: Object.freeze({
      publish: true,
      buzz_agent: true,
      paseo_daemon_order_up: false,
      paseo_daemon: false,
      buzz_sandbox_reaper: false,
      order_up_fleet: false,
      ci_rust: false,
      ci_test_runner: false,
      ci_order_up: false,
      republish_skills: false,
    }),
  }),
  private_worker: Object.freeze({
    repository: "voltagecloud/voltage-terraform",
    workflow: ".github/workflows/build-private-staging-worker.yml",
    ref: "master",
    fullRef: "refs/heads/master",
    fixedInputs: Object.freeze({}),
  }),
});

export function isCanonicalUuid(value) {
  return typeof value === "string" && UUID_RE.test(value) && value !== NIL_UUID;
}

export function buildDispatchPayload(request) {
  const contract = Object.hasOwn(DISPATCH_CONTRACTS, request?.kind)
    ? DISPATCH_CONTRACTS[request.kind]
    : null;
  if (!contract) throw new Error("unsupported kind");
  if (!isCanonicalUuid(request.request_id)) throw new Error("invalid request_id");
  if (typeof request.expected_sha !== "string" || !SHA_RE.test(request.expected_sha)) {
    throw new Error("invalid expected_sha");
  }
  const inputs = {
    ...contract.fixedInputs,
    request_id: request.request_id,
    expected_sha: request.expected_sha,
  };
  if (request.kind === "private_worker") {
    if (typeof request.expected_worker_tree !== "string" || !SHA_RE.test(request.expected_worker_tree)) {
      throw new Error("invalid expected_worker_tree");
    }
    if (typeof request.expected_parent_digest !== "string" || !DIGEST_RE.test(request.expected_parent_digest)) {
      throw new Error("invalid expected_parent_digest");
    }
    inputs.expected_worker_tree = request.expected_worker_tree;
    inputs.expected_parent_digest = request.expected_parent_digest;
  }
  return {
    repository: contract.repository,
    workflow: contract.workflow,
    ref: contract.ref,
    inputs,
  };
}

export function evaluateScanHold(scan) {
  if (!scan || typeof scan !== "object" || Array.isArray(scan)) {
    return { hold: true, reasons: ["scan_missing"] };
  }
  const reasons = [];
  if (typeof scan.status !== "string" || Buffer.byteLength(scan.status) > 64 || !SCAN_STATUSES.has(scan.status)) {
    reasons.push("scan_status:malformed");
  } else if (scan.status !== "complete") {
    reasons.push(`scan_status:${scan.status}`);
  }
  const counts = scan.severity_counts;
  if (counts === null || counts === undefined) {
    reasons.push("scan_counts_missing");
  } else if (typeof counts !== "object" || Array.isArray(counts)) {
    reasons.push("scan_counts_invalid");
  } else {
    let missingOrNull = false;
    for (const key of SEVERITY_KEYS) {
      if (!Object.hasOwn(counts, key) || counts[key] === null) {
        missingOrNull = true;
      } else if (!Number.isSafeInteger(counts[key]) || counts[key] < 0) {
        reasons.push(`scan_count_invalid:${key}`);
      } else if (counts[key] > 0) {
        reasons.push(`scan_${key}_findings`);
      }
    }
    if (missingOrNull) reasons.push("scan_counts_incomplete");
  }
  if (scan.requires_follow_up !== false) reasons.push("scan_requires_follow_up");
  return { hold: reasons.length > 0, reasons };
}

export function verifyEvidenceArtifact(request, artifact) {
  const contract = Object.hasOwn(DISPATCH_CONTRACTS, request?.kind)
    ? DISPATCH_CONTRACTS[request.kind]
    : null;
  if (!contract) return { ok: false, reason: "unsupported_kind" };
  if (!artifact || typeof artifact !== "object" || Array.isArray(artifact)) {
    return { ok: false, reason: "evidence_missing" };
  }
  const allowedKeys = new Set([
    "schema_version", "request_id", "kind", "repository", "workflow", "ref",
    "sha", "run_id", "run_attempt", "tag", "digest", "ecr_digest", "scan",
    ...(request.kind === "private_worker" ? ["worker_tree", "parent_digest"] : []),
  ]);
  for (const key of Object.keys(artifact)) {
    if (!allowedKeys.has(key)) return { ok: false, reason: "unexpected_field" };
  }
  if (artifact.schema_version !== 1) return { ok: false, reason: "schema_version_mismatch" };
  if (artifact.request_id !== request.request_id) return { ok: false, reason: "request_id_mismatch" };
  if (artifact.kind !== request.kind) return { ok: false, reason: "kind_mismatch" };
  if (artifact.repository !== contract.repository) return { ok: false, reason: "repository_mismatch" };
  if (artifact.workflow !== contract.workflow) return { ok: false, reason: "workflow_mismatch" };
  if (artifact.ref !== contract.fullRef) return { ok: false, reason: "ref_mismatch" };
  if (artifact.sha !== request.expected_sha) return { ok: false, reason: "sha_mismatch" };
  if (typeof artifact.run_id !== "string" || !DECIMAL_RE.test(artifact.run_id)) {
    return { ok: false, reason: "invalid_run_id" };
  }
  if (!Number.isSafeInteger(artifact.run_attempt) || artifact.run_attempt < 1) {
    return { ok: false, reason: "invalid_run_attempt" };
  }
  if (typeof artifact.tag !== "string" || !TAG_RE.test(artifact.tag)) {
    return { ok: false, reason: "invalid_tag" };
  }
  if (typeof artifact.digest !== "string" || !DIGEST_RE.test(artifact.digest)) {
    return { ok: false, reason: "invalid_digest" };
  }
  if (typeof artifact.ecr_digest !== "string" || !DIGEST_RE.test(artifact.ecr_digest)) {
    return { ok: false, reason: "invalid_ecr_digest" };
  }
  if (artifact.digest !== artifact.ecr_digest) {
    return { ok: false, reason: "digest_mismatch" };
  }
  if (request.kind === "private_worker") {
    if (artifact.worker_tree !== request.expected_worker_tree) {
      return { ok: false, reason: "worker_tree_mismatch" };
    }
    if (artifact.parent_digest !== request.expected_parent_digest) {
      return { ok: false, reason: "parent_digest_mismatch" };
    }
  }
  if (!Object.hasOwn(artifact, "scan")) {
    const scanCheck = evaluateScanHold(undefined);
    return { ok: true, hold: scanCheck.hold, hold_reasons: scanCheck.reasons };
  }
  const scan = artifact.scan;
  if (!scan || typeof scan !== "object" || Array.isArray(scan)) {
    return { ok: false, reason: "invalid_scan" };
  }
  for (const key of Object.keys(scan)) {
    if (!SCAN_ALLOWED_KEYS.has(key)) return { ok: false, reason: "invalid_scan_fields" };
  }
  if (!Object.hasOwn(scan, "status") || typeof scan.status !== "string" || Buffer.byteLength(scan.status) > 64) {
    return { ok: false, reason: "invalid_scan_status" };
  }
  if (typeof scan.requires_follow_up !== "boolean") {
    return { ok: false, reason: "invalid_scan_requires_follow_up" };
  }
  if (scan.severity_counts !== null && scan.severity_counts !== undefined) {
    if (typeof scan.severity_counts !== "object" || Array.isArray(scan.severity_counts)) {
      return { ok: false, reason: "invalid_scan_severity_counts" };
    }
    for (const key of Object.keys(scan.severity_counts)) {
      if (!SEVERITY_KEYS.includes(key)) return { ok: false, reason: "unexpected_severity_key" };
      const val = scan.severity_counts[key];
      if (val !== null && (!Number.isSafeInteger(val) || val < 0)) {
        return { ok: false, reason: `invalid_severity_count:${key}` };
      }
    }
  }
  const scanCheck = evaluateScanHold(scan);
  return { ok: true, hold: scanCheck.hold, hold_reasons: scanCheck.reasons };
}

function canonicalRequestKey(body) {
  return JSON.stringify(
    body.kind === "private_worker"
      ? [body.request_id, body.kind, body.expected_sha, body.expected_worker_tree, body.expected_parent_digest]
      : [body.request_id, body.kind, body.expected_sha],
  );
}

// Simulates the proposed OrderUp controller with:
// - Disabled-by-default feature gate
// - Authenticated explicit owner approval table (written ONLY by owner approval service, never by worker routes)
// - Dedicated one-repo short-lived GitHub App token minting restricted to the two allowed repos
// - Immutable request deduplication and conflict rejection
// - No approval route and no promotion route
export class OfflineStagingBuildController {
  constructor({ enabled = false, now = () => 1_800_000_000, uncertainDispatch = false } = {}) {
    this.enabled = enabled;
    this.now = now;
    this.uncertainDispatch = uncertainDispatch;
    this.approvals = new Map();
    this.requests = new Map();
    this.dispatches = [];
    this.mintedTokens = [];
  }

  // Simulates the separate authenticated owner approval service (NOT exposed on worker routes).
  recordOwnerApproval({ owner, request, expiresAt, revoked = false }) {
    this.approvals.set(request.request_id, {
      owner,
      fingerprint: canonicalRequestKey(request),
      expiresAt,
      revoked,
    });
  }

  revokeApproval(requestId) {
    const entry = this.approvals.get(requestId);
    if (entry) entry.revoked = true;
  }

  // Simulates minting a one-repo short-lived GitHub App token via the trusted dispatcher.
  mintDispatcherToken(repository) {
    const allowedRepos = new Set([
      "voltagecloud/ghost-kitchen",
      "voltagecloud/voltage-terraform",
    ]);
    if (!allowedRepos.has(repository)) {
      throw new Error(`repository ${repository} is outside the dedicated GitHub App scope`);
    }
    const token = {
      repository,
      repositories: [repository],
      permissions: { actions: "write", contents: "read" },
      expires_at: this.now() + 300,
    };
    this.mintedTokens.push(token);
    return token;
  }

  // Worker-accessible routes: ONLY POST /v1/staging-image-builds and GET /v1/staging-image-builds/{request_id}.
  handle(method, path, { owner, body } = {}) {
    if (!this.enabled) {
      return { status: 404, body: { error: "staging_image_builds_disabled" } };
    }
    if (!owner || typeof owner !== "string") {
      return { status: 401, body: { error: "unauthenticated" } };
    }
    // Explicitly reject any approval or generic dispatch route on the worker surface.
    if (path.includes("approve") || path.includes("dispatch") || path.includes("promote")) {
      return { status: 404, body: { error: "route_not_found" } };
    }
    if (method === "GET") {
      const match = /^\/v1\/staging-image-builds\/([0-9a-f-]{36})$/.exec(path);
      if (!match || !isCanonicalUuid(match[1])) {
        return { status: 400, body: { error: "invalid_request_id" } };
      }
      const record = this.requests.get(match[1]);
      if (!record || record.owner !== owner) {
        return { status: 404, body: { error: "not_found" } };
      }
      return { status: 200, body: this.projectStatus(record) };
    }
    if (method === "POST" && path === "/v1/staging-image-builds") {
      return this.submit(owner, body);
    }
    return { status: 404, body: { error: "route_not_found" } };
  }

  submit(owner, body) {
    if (!body || typeof body !== "object" || Array.isArray(body)) {
      return { status: 400, body: { error: "invalid_body" } };
    }
    const contract = Object.hasOwn(DISPATCH_CONTRACTS, body.kind)
      ? DISPATCH_CONTRACTS[body.kind]
      : null;
    if (!contract) {
      return { status: 400, body: { error: "invalid_kind" } };
    }
    const allowedKeys = body.kind === "private_worker"
      ? ["request_id", "kind", "expected_sha", "expected_worker_tree", "expected_parent_digest"]
      : ["request_id", "kind", "expected_sha"];
    const keys = Object.keys(body);
    if (keys.length !== allowedKeys.length || keys.some(k => !allowedKeys.includes(k))) {
      return { status: 400, body: { error: "unexpected_or_missing_fields" } };
    }
    let dispatch;
    try {
      dispatch = buildDispatchPayload(body);
    } catch {
      return { status: 400, body: { error: "invalid_request_fields" } };
    }

    const fingerprint = canonicalRequestKey(body);
    const existing = this.requests.get(body.request_id);
    if (existing) {
      if (existing.owner !== owner || existing.fingerprint !== fingerprint) {
        return { status: 409, body: { error: "conflicting_duplicate_request_id" } };
      }
      // Idempotent replay of the exact immutable request never re-dispatches.
      return { status: 200, body: this.projectStatus(existing) };
    }

    const approval = this.approvals.get(body.request_id);
    if (!approval || approval.owner !== owner || approval.fingerprint !== fingerprint) {
      return { status: 403, body: { error: "owner_approval_required", approval_state: "missing" } };
    }
    if (approval.revoked) {
      return { status: 403, body: { error: "owner_approval_revoked", approval_state: "revoked" } };
    }
    if (approval.expiresAt <= this.now()) {
      return { status: 403, body: { error: "owner_approval_expired", approval_state: "expired" } };
    }

    const token = this.mintDispatcherToken(dispatch.repository);
    this.dispatches.push({ request_id: body.request_id, dispatch, token, uncertain: this.uncertainDispatch });
    const record = this.uncertainDispatch
      ? {
          owner,
          fingerprint,
          request: { ...body },
          status: "uncertain",
          approval_state: "approved",
          hold: true,
          hold_reasons: ["dispatch_uncertain"],
          evidence: null,
        }
      : {
          owner,
          fingerprint,
          request: { ...body },
          status: "dispatched",
          approval_state: "approved",
          hold: true,
          hold_reasons: ["evidence_pending"],
          evidence: null,
        };
    this.requests.set(body.request_id, record);
    return { status: 202, body: this.projectStatus(record) };
  }

  ingestEvidence(requestId, artifact) {
    const record = this.requests.get(requestId);
    if (!record) throw new Error("unknown request_id");
    const check = verifyEvidenceArtifact(record.request, artifact);
    if (!check.ok) {
      record.status = "rejected";
      record.hold = true;
      record.hold_reasons = [check.reason];
      record.evidence = null;
      return check;
    }
    record.evidence = artifact;
    record.hold = check.hold;
    record.hold_reasons = check.hold_reasons;
    record.status = check.hold ? "held" : "succeeded";
    return check;
  }

  projectStatus(record) {
    return {
      request_id: record.request.request_id,
      kind: record.request.kind,
      status: record.status,
      approval_state: record.approval_state,
      hold: record.hold,
      hold_cleared: !record.hold,
      promoted: false,
      hold_reasons: [...record.hold_reasons],
      evidence: record.evidence,
    };
  }
}
