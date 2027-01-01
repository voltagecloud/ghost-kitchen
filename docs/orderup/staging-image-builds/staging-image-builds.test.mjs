import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  DISPATCH_CONTRACTS,
  OfflineStagingBuildController,
  buildDispatchPayload,
  evaluateScanHold,
  verifyEvidenceArtifact,
} from "./controller-fixture.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, "../../..");
const WORKFLOW_PATCH = path.join(HERE, "patches/images-workflow.patch");
const CLIENT_PATCH = path.join(HERE, "patches/paseo-daemon-client.patch");

const REQ_ID = "aaaaaaaa-1111-4111-8111-111111111111";
const REQ_ID_2 = "22222222-2222-4222-8222-222222222222";
const SHA_A = "a".repeat(40);
const SHA_B = "b".repeat(40);
const TREE_C = "c".repeat(40);
const DIGEST_1 = `sha256:${"1".repeat(64)}`;
const DIGEST_2 = `sha256:${"2".repeat(64)}`;
const PARENT_DIGEST = `sha256:${"d".repeat(64)}`;
const OWNER = "f".repeat(64);

function makeTempCopy(relPaths) {
  const dir = mkdtempSync(path.join(os.tmpdir(), "gk-staging-image-test-"));
  for (const rel of relPaths) {
    const src = path.join(REPO_ROOT, rel);
    const dst = path.join(dir, rel);
    mkdirSync(path.dirname(dst), { recursive: true });
    copyFileSync(src, dst);
  }
  return dir;
}

function applyPatchToTemp(tempDir, patchPath) {
  const res = spawnSync("git", ["apply", "--verbose", patchPath], {
    cwd: tempDir,
    encoding: "utf8",
  });
  assert.equal(res.status, 0, `git apply failed:\n${res.stderr}`);
}

function extractStepRunScript(yamlText, stepName) {
  const lines = yamlText.split("\n");
  const headerIdx = lines.findIndex(line => line.trim() === `- name: ${stepName}`);
  assert.notEqual(headerIdx, -1, `step "${stepName}" not found in patched workflow`);
  let runIdx = -1;
  for (let i = headerIdx + 1; i < lines.length; i++) {
    if (/^\s{6}- /.test(lines[i])) break;
    if (lines[i].trim() === "run: |") {
      runIdx = i;
      break;
    }
  }
  assert.notEqual(runIdx, -1, `run: | block not found for step "${stepName}"`);
  const body = [];
  for (let i = runIdx + 1; i < lines.length; i++) {
    const line = lines[i];
    if (line.trim() === "") {
      body.push("");
      continue;
    }
    if (!line.startsWith("          ")) break;
    body.push(line.slice(10));
  }
  return body.join("\n") + "\n";
}

function initTinyGitRepo(dir) {
  execFileSync("git", ["init", "-q"], { cwd: dir });
  execFileSync("git", ["config", "user.name", "Test"], { cwd: dir });
  execFileSync("git", ["config", "user.email", "test@example.invalid"], { cwd: dir });
  writeFileSync(path.join(dir, "README"), "fixture\n");
  execFileSync("git", ["add", "README"], { cwd: dir });
  execFileSync("git", ["commit", "-q", "-m", "fixture"], { cwd: dir });
  return execFileSync("git", ["rev-parse", "HEAD"], { cwd: dir, encoding: "utf8" }).trim();
}

function validEvidence(overrides = {}) {
  return {
    schema_version: 1,
    request_id: REQ_ID,
    kind: "buzz_agent",
    repository: "voltagecloud/ghost-kitchen",
    workflow: ".github/workflows/images.yml",
    ref: "refs/heads/main",
    sha: SHA_A,
    run_id: "987654321",
    run_attempt: 1,
    tag: `gk-${SHA_A}`,
    digest: DIGEST_1,
    ecr_digest: DIGEST_1,
    scan: {
      status: "complete",
      severity_counts: {
        critical: 0,
        high: 0,
        medium: 0,
        low: 0,
        informational: 0,
        undefined: 0,
      },
      requires_follow_up: false,
    },
    ...overrides,
  };
}

test("images-workflow.patch applies cleanly to temp copy without changing runner selection or AWS boundaries", () => {
  const original = readFileSync(path.join(REPO_ROOT, ".github/workflows/images.yml"), "utf8");
  const tempDir = makeTempCopy([".github/workflows/images.yml"]);
  try {
    applyPatchToTemp(tempDir, WORKFLOW_PATCH);
    const patched = readFileSync(path.join(tempDir, ".github/workflows/images.yml"), "utf8");

    // Runner selection lines must be byte-for-byte identical (no overlap with PA-6efc17cf).
    const runsOnLines = text => text.split("\n").filter(l => /^\s*runs-on:/.test(l));
    assert.deepEqual(runsOnLines(patched), runsOnLines(original));

    // Permissions blocks must remain unchanged (no broadening).
    const permLines = text => text.split("\n").filter(l => /^\s*(permissions:|contents:|pull-requests:|id-token:)/.test(l));
    assert.deepEqual(permLines(patched), permLines(original));

    // AWS credentials must stay exclusively in publish, after pre-build SHA guard and Build.
    const awsOccurrences = patched.match(/aws-actions\/configure-aws-credentials/g) ?? [];
    assert.equal(awsOccurrences.length, 1);
    const publishIdx = patched.indexOf("\n  publish:\n");
    const shaGuardIdx = patched.indexOf("Verify expected_sha before build and AWS credentials");
    const buildIdx = patched.indexOf("- name: Build", publishIdx);
    const awsIdx = patched.indexOf("aws-actions/configure-aws-credentials");
    const uploadIdx = patched.indexOf("Upload staging-image-build-v1 evidence artifact");
    assert(publishIdx > 0 && shaGuardIdx > publishIdx);
    assert(shaGuardIdx < buildIdx && buildIdx < awsIdx && awsIdx < uploadIdx);
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});

test("patched images.yml dispatch guard enforces buzz-agent only, explicit false on daemon, staging opt-ins, and expected_sha", () => {
  const tempDir = makeTempCopy([".github/workflows/images.yml"]);
  try {
    applyPatchToTemp(tempDir, WORKFLOW_PATCH);
    const patched = readFileSync(path.join(tempDir, ".github/workflows/images.yml"), "utf8");
    const changesGuard = extractStepRunScript(patched, "Guard OrderUp staging buzz-agent dispatch");
    const publishGuard = extractStepRunScript(patched, "Verify expected_sha before build and AWS credentials");

    const gitDir = path.join(tempDir, "git-fixture");
    mkdirSync(gitDir);
    const headSha = initTinyGitRepo(gitDir);

    const runGuard = (script, env) => spawnSync("bash", ["-c", script], {
      cwd: gitDir,
      env: { PATH: process.env.PATH, ...env },
      encoding: "utf8",
    });

    const baseGuardedEnv = {
      EVENT_NAME: "workflow_dispatch",
      REPOSITORY: "voltagecloud/ghost-kitchen",
      REF: "refs/heads/main",
      SHA: headSha,
      STAGING_PUBLISH: "true",
      REQUEST_ID: REQ_ID,
      EXPECTED_SHA: headSha,
      IN_PUBLISH: "true",
      IN_PASEO_OU: "false",
      IN_AGENT: "true",
      IN_PASEO: "false",
      IN_REAPER: "false",
      IN_FLEET: "false",
      IN_CI_RUST: "false",
      IN_CI_TEST_RUNNER: "false",
      IN_CI_ORDER_UP: "false",
      IN_REPUBLISH_SKILLS: "false",
    };

    // Valid guarded buzz_agent dispatch passes.
    assert.equal(runGuard(changesGuard, baseGuardedEnv).status, 0);

    // Existing manual operator dispatch (empty request_id & expected_sha) is preserved even with default-on daemon.
    assert.equal(runGuard(changesGuard, {
      ...baseGuardedEnv,
      REQUEST_ID: "",
      EXPECTED_SHA: "",
      IN_PASEO_OU: "true",
      IN_PUBLISH: "false",
      STAGING_PUBLISH: "false",
    }).status, 0);

    // Default-on paseo_daemon_order_up=true (or omitted) MUST fail guarded dispatch.
    for (const badVal of ["true", ""]) {
      const r = runGuard(changesGuard, { ...baseGuardedEnv, IN_PASEO_OU: badVal });
      assert.notEqual(r.status, 0, `expected failure when IN_PASEO_OU=${JSON.stringify(badVal)}`);
    }

    // Every other image/republish input must be explicitly false; buzz_agent must be true.
    for (const key of ["IN_PASEO", "IN_REAPER", "IN_FLEET", "IN_CI_RUST", "IN_CI_TEST_RUNNER", "IN_CI_ORDER_UP", "IN_REPUBLISH_SKILLS"]) {
      assert.notEqual(runGuard(changesGuard, { ...baseGuardedEnv, [key]: "true" }).status, 0, `expected failure for ${key}=true`);
    }
    assert.notEqual(runGuard(changesGuard, { ...baseGuardedEnv, IN_AGENT: "false" }).status, 0);

    // Staging opt-ins must remain enforced.
    assert.notEqual(runGuard(changesGuard, { ...baseGuardedEnv, IN_PUBLISH: "false" }).status, 0);
    assert.notEqual(runGuard(changesGuard, { ...baseGuardedEnv, STAGING_PUBLISH: "false" }).status, 0);

    // Wrong ref, wrong repo, wrong event, SHA drift, partial inputs, nil UUID all fail.
    for (const mutation of [
      { REF: "refs/heads/feature" },
      { REF: "refs/heads/master" },
      { REPOSITORY: "voltagecloud/other" },
      { EVENT_NAME: "pull_request" },
      { EXPECTED_SHA: SHA_B },
      { SHA: SHA_B },
      { EXPECTED_SHA: "" },
      { REQUEST_ID: "" },
      { REQUEST_ID: "00000000-0000-0000-0000-000000000000" },
      { REQUEST_ID: REQ_ID.toUpperCase() },
    ]) {
      assert.notEqual(runGuard(changesGuard, { ...baseGuardedEnv, ...mutation }).status, 0, `expected failure for ${JSON.stringify(mutation)}`);
    }

    // Publish-job pre-build SHA guard checks matrix image, ref, and SHA before build/AWS.
    const basePublishEnv = {
      MATRIX_IMAGE: "buzz-agent",
      REQUEST_ID: REQ_ID,
      EXPECTED_SHA: headSha,
      REF: "refs/heads/main",
      SHA: headSha,
    };
    assert.equal(runGuard(publishGuard, basePublishEnv).status, 0);
    assert.notEqual(runGuard(publishGuard, { ...basePublishEnv, MATRIX_IMAGE: "paseo-daemon-order-up" }).status, 0);
    assert.notEqual(runGuard(publishGuard, { ...basePublishEnv, EXPECTED_SHA: SHA_B }).status, 0);
    assert.notEqual(runGuard(publishGuard, { ...basePublishEnv, REF: "refs/heads/other" }).status, 0);
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});

test("patched images.yml evidence script generates staging-image-build-v1.json and holds incomplete/flagged/missing scans", () => {
  const tempDir = makeTempCopy([".github/workflows/images.yml"]);
  try {
    applyPatchToTemp(tempDir, WORKFLOW_PATCH);
    const patched = readFileSync(path.join(tempDir, ".github/workflows/images.yml"), "utf8");
    const evidenceScript = extractStepRunScript(patched, "Collect ECR scan status and write staging-image-build-v1 evidence");

    const binDir = path.join(tempDir, "bin");
    const runnerTemp = path.join(tempDir, "runner-temp");
    mkdirSync(binDir);
    mkdirSync(runnerTemp);
    const awsStub = path.join(binDir, "aws");
    writeFileSync(awsStub, `#!/usr/bin/env bash
if [ "\${FAKE_AWS_FAIL:-0}" = "1" ]; then
  echo "ScanNotFoundException" >&2
  exit 1
fi
if [ -n "\${FAKE_AWS_SCAN_JSON:-}" ]; then
  printf '%s' "$FAKE_AWS_SCAN_JSON"
else
  printf '{}'
fi
`);
    chmodSync(awsStub, 0o755);

    const runEvidence = (extraEnv = {}) => {
      const outJson = path.join(runnerTemp, "staging-image-build-v1/staging-image-build-v1.json");
      rmSync(outJson, { force: true });
      const res = spawnSync("bash", ["-c", evidenceScript], {
        cwd: tempDir,
        env: {
          PATH: `${binDir}:${process.env.PATH}`,
          RUNNER_TEMP: runnerTemp,
          REQUEST_ID: REQ_ID,
          EXPECTED_SHA: SHA_A,
          REPOSITORY: "voltagecloud/ghost-kitchen",
          REF: "refs/heads/main",
          SHA: SHA_A,
          RUN_ID: "424242",
          RUN_ATTEMPT: "2",
          TAG: `gk-${SHA_A}`,
          ECR_REPO: "staging/buzz-agent",
          DIGEST: DIGEST_1,
          ECR_DIGEST: DIGEST_1,
          ...extraEnv,
        },
        encoding: "utf8",
      });
      return {
        status: res.status,
        stderr: res.stderr,
        json: res.status === 0 ? JSON.parse(readFileSync(outJson, "utf8")) : null,
      };
    };

    // Clean COMPLETE scan clears requires_follow_up.
    const clean = runEvidence({
      FAKE_AWS_SCAN_JSON: JSON.stringify({
        imageScanStatus: { status: "COMPLETE" },
        imageScanFindings: { findingSeverityCounts: { LOW: 2, MEDIUM: 1 } },
      }),
    });
    assert.equal(clean.status, 0, clean.stderr);
    assert.equal(clean.json.schema_version, 1);
    assert.equal(clean.json.request_id, REQ_ID);
    assert.equal(clean.json.kind, "buzz_agent");
    assert.equal(clean.json.run_id, "424242");
    assert.equal(clean.json.run_attempt, 2);
    assert.equal(clean.json.scan.status, "complete");
    assert.equal(clean.json.scan.severity_counts.low, 2);
    assert.equal(clean.json.scan.severity_counts.medium, 1);
    assert.equal(clean.json.scan.requires_follow_up, false);

    // Flagged HIGH/CRITICAL findings keep requires_follow_up=true.
    const flagged = runEvidence({
      FAKE_AWS_SCAN_JSON: JSON.stringify({
        imageScanStatus: { status: "COMPLETE" },
        imageScanFindings: { findingSeverityCounts: { HIGH: 1 } },
      }),
    });
    assert.equal(flagged.status, 0, flagged.stderr);
    assert.equal(flagged.json.scan.requires_follow_up, true);

    // Incomplete or unavailable scans keep requires_follow_up=true.
    for (const scanEnv of [
      { FAKE_AWS_SCAN_JSON: JSON.stringify({ imageScanStatus: { status: "IN_PROGRESS" } }) },
      { FAKE_AWS_SCAN_JSON: JSON.stringify({ imageScanStatus: { status: "PENDING" } }) },
      { FAKE_AWS_SCAN_JSON: JSON.stringify({ imageScanStatus: { status: "FAILED" } }) },
      { FAKE_AWS_FAIL: "1" },
    ]) {
      const r = runEvidence(scanEnv);
      assert.equal(r.status, 0, r.stderr);
      assert.equal(r.json.scan.requires_follow_up, true);
    }

    // Digest mismatch fails the evidence script outright.
    assert.notEqual(runEvidence({ ECR_DIGEST: DIGEST_2 }).status, 0);
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});

test("paseo-daemon-client.patch applies cleanly to temp copy and enforces narrow, disabled-by-default client contract", async () => {
  const tempDir = makeTempCopy([
    "voltage/images/paseo-daemon/order-up.mjs",
    "voltage/images/paseo-daemon/tools.mjs",
  ]);
  try {
    applyPatchToTemp(tempDir, CLIENT_PATCH);
    const toolsText = readFileSync(path.join(tempDir, "voltage/images/paseo-daemon/tools.mjs"), "utf8");

    // Disabled by default behind explicit env opt-in + origin proof; no approval or generic dispatch op.
    assert(toolsText.includes('process.env.ORDER_UP_STAGING_IMAGE_BUILDS === "1"'));
    assert(toolsText.includes('...(stagingImageBuilds ? ["staging_image_build_status"] : [])'));
    assert(toolsText.includes('...(stagingImageBuilds ? ["build_staging_image"] : [])'));
    assert(toolsText.includes('status !== "dispatch_uncertain"'));
    assert(toolsText.includes("without automatic redispatch"));
    assert(!toolsText.includes("approve_staging_image"));
    assert(!toolsText.includes("dispatch_workflow"));

    const mod = await import(pathToFileURL(path.join(tempDir, "voltage/images/paseo-daemon/order-up.mjs")).href);
    const { stagingImageBuildRequest, stagingImageBuildStatus } = mod;

    // buzz_agent request maps ONLY to POST /v1/staging-image-builds with 3 fields.
    assert.deepEqual(
      stagingImageBuildRequest("build_staging_image", [], JSON.stringify({
        request_id: REQ_ID,
        kind: "buzz_agent",
        expected_sha: SHA_A,
      })),
      {
        method: "POST",
        path: "/v1/staging-image-builds",
        body: { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A },
      },
    );

    // private_worker requires expected_worker_tree and expected_parent_digest.
    assert.deepEqual(
      stagingImageBuildRequest("build_staging_image", [], JSON.stringify({
        request_id: REQ_ID,
        kind: "private_worker",
        expected_sha: SHA_A,
        expected_worker_tree: TREE_C,
        expected_parent_digest: PARENT_DIGEST,
      })),
      {
        method: "POST",
        path: "/v1/staging-image-builds",
        body: {
          request_id: REQ_ID,
          kind: "private_worker",
          expected_sha: SHA_A,
          expected_worker_tree: TREE_C,
          expected_parent_digest: PARENT_DIGEST,
        },
      },
    );

    // Status read maps ONLY to GET /v1/staging-image-builds/{request_id}.
    assert.deepEqual(
      stagingImageBuildRequest("staging_image_build_status", [REQ_ID]),
      { method: "GET", path: `/v1/staging-image-builds/${REQ_ID}` },
    );

    // Reject wrong refs/inputs, extra keys, private pins on buzz_agent, missing private pins, approval ops.
    for (const badPayload of [
      { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A, ref: "main" },
      { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A, approved: true },
      { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A, expected_worker_tree: TREE_C, expected_parent_digest: PARENT_DIGEST },
      { request_id: REQ_ID, kind: "private_worker", expected_sha: SHA_A },
      { request_id: REQ_ID, kind: "other", expected_sha: SHA_A },
      { request_id: "00000000-0000-0000-0000-000000000000", kind: "buzz_agent", expected_sha: SHA_A },
      { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A.toUpperCase() },
      { request_id: REQ_ID, kind: "private_worker", expected_sha: SHA_A, expected_worker_tree: TREE_C, expected_parent_digest: "md5:1234" },
    ]) {
      assert.throws(() => stagingImageBuildRequest("build_staging_image", [], JSON.stringify(badPayload)));
    }
    assert.throws(() => stagingImageBuildRequest("approve_staging_image_build", [REQ_ID]));
    assert.throws(() => stagingImageBuildRequest("staging_image_build_status", [REQ_ID], "{}"));
    assert.throws(() => stagingImageBuildRequest("staging_image_build_status", ["../other"]));

    // Status validation: accepts valid clean success for buzz_agent and private_worker.
    const clearStatus = {
      request_id: REQ_ID,
      kind: "buzz_agent",
      status: "succeeded",
      approval_state: "approved",
      hold: false,
      hold_reasons: [],
      evidence: validEvidence(),
    };
    const parsedClear = JSON.parse(stagingImageBuildStatus(JSON.stringify(clearStatus), REQ_ID, "buzz_agent", { expected_sha: SHA_A }));
    assert.equal(parsedClear.hold, false);
    assert.equal(parsedClear.status, "succeeded");
    assert.equal(parsedClear.evidence.ecr_digest, DIGEST_1);
    assert.deepEqual(parsedClear.evidence.scan.severity_counts, {
      critical: 0,
      high: 0,
      medium: 0,
      low: 0,
      informational: 0,
      undefined: 0,
    });

    const privClearStatus = {
      request_id: REQ_ID_2,
      kind: "private_worker",
      status: "succeeded",
      approval_state: "approved",
      hold: false,
      hold_reasons: [],
      evidence: validEvidence({
        request_id: REQ_ID_2,
        kind: "private_worker",
        repository: "voltagecloud/voltage-terraform",
        workflow: ".github/workflows/build-private-staging-worker.yml",
        ref: "refs/heads/master",
        sha: SHA_B,
        worker_tree: TREE_C,
        parent_digest: PARENT_DIGEST,
      }),
    };
    const parsedPrivClear = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(privClearStatus),
      REQ_ID_2,
      "private_worker",
      { expected_sha: SHA_B, expected_worker_tree: TREE_C, expected_parent_digest: PARENT_DIGEST },
    ));
    assert.equal(parsedPrivClear.hold, false);
    assert.equal(parsedPrivClear.evidence.worker_tree, TREE_C);
    assert.equal(parsedPrivClear.evidence.parent_digest, PARENT_DIGEST);

    // Truthful uncertain dispatch stays held, preserves request_id and sanitized hold_reasons for reconciliation.
    const uncertainStatus = {
      request_id: REQ_ID,
      kind: "buzz_agent",
      status: "dispatch_uncertain",
      approval_state: "approved",
      hold: true,
      hold_reasons: ["dispatch_uncertain", "github_dispatch_timeout"],
      evidence: null,
    };
    const parsedUncertain = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(uncertainStatus),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedUncertain.request_id, REQ_ID);
    assert.equal(parsedUncertain.status, "dispatch_uncertain");
    assert.equal(parsedUncertain.hold, true);
    assert.deepEqual(parsedUncertain.hold_reasons, ["dispatch_uncertain", "github_dispatch_timeout"]);
    assert.equal(parsedUncertain.evidence, null);

    // Pending build statuses without evidence stay held.
    for (const pendingState of ["pending_approval", "queued", "dispatched", "running"]) {
      const pendingRes = JSON.parse(stagingImageBuildStatus(
        JSON.stringify({
          request_id: REQ_ID,
          kind: "buzz_agent",
          status: pendingState,
          approval_state: pendingState === "pending_approval" ? "pending" : "approved",
          hold: true,
          hold_reasons: ["evidence_pending"],
          evidence: null,
        }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
      assert.equal(pendingRes.hold, true);
      assert.equal(pendingRes.status, pendingState);
    }

    // Bounded incomplete scan evidence is accepted ONLY as held, without inferring missing zeroes.
    const incompleteScanCases = [
      {
        name: "null severity_counts",
        scan: { status: "pending", severity_counts: null, requires_follow_up: true },
        expectedStatus: "pending",
        expectedCounts: null,
      },
      {
        name: "omitted severity_counts",
        scan: { status: "in_progress", requires_follow_up: true },
        expectedStatus: "in_progress",
        expectedCounts: null,
      },
      {
        name: "empty severity_counts",
        scan: { status: "complete", severity_counts: {}, requires_follow_up: false },
        expectedStatus: "complete",
        expectedCounts: {},
      },
      {
        name: "sparse severity_counts (missing keys never inferred as 0)",
        scan: { status: "complete", severity_counts: { critical: 0, high: 0 }, requires_follow_up: false },
        expectedStatus: "complete",
        expectedCounts: { critical: 0, high: 0 },
      },
      {
        name: "null count value (never inferred as 0)",
        scan: {
          status: "complete",
          severity_counts: { critical: 0, high: 0, medium: null, low: 0, informational: 0, undefined: 0 },
          requires_follow_up: false,
        },
        expectedStatus: "complete",
        expectedCounts: { critical: 0, high: 0, medium: null, low: 0, informational: 0, undefined: 0 },
      },
      {
        name: "access_denied scan status",
        scan: { status: "access_denied", severity_counts: null, requires_follow_up: true },
        expectedStatus: "access_denied",
        expectedCounts: null,
      },
      {
        name: "unknown scan status",
        scan: { status: "unknown", severity_counts: null, requires_follow_up: true },
        expectedStatus: "unknown",
        expectedCounts: null,
      },
      {
        name: "malformed literal scan status",
        scan: { status: "malformed", severity_counts: null, requires_follow_up: true },
        expectedStatus: "malformed",
        expectedCounts: null,
      },
      {
        name: "bounded malformed scan status string sanitized to malformed",
        scan: { status: "AWS_UNEXPECTED_STATE!", severity_counts: {}, requires_follow_up: true },
        expectedStatus: "malformed",
        expectedCounts: {},
      },
      {
        name: "empty scan status string sanitized to malformed",
        scan: { status: "", severity_counts: null, requires_follow_up: true },
        expectedStatus: "malformed",
        expectedCounts: null,
      },
    ];
    for (const tc of incompleteScanCases) {
      const heldPayload = {
        request_id: REQ_ID,
        kind: "buzz_agent",
        status: "held",
        approval_state: "approved",
        hold: true,
        hold_reasons: ["scan_incomplete"],
        evidence: validEvidence({ scan: tc.scan }),
      };
      const parsedHeld = JSON.parse(stagingImageBuildStatus(
        JSON.stringify(heldPayload),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
      assert.equal(parsedHeld.hold, true, tc.name);
      assert.equal(parsedHeld.status, "held", tc.name);
      assert.equal(parsedHeld.evidence.scan.status, tc.expectedStatus, tc.name);
      assert.deepEqual(parsedHeld.evidence.scan.severity_counts, tc.expectedCounts, tc.name);

      // Same incomplete scan MUST be rejected if claiming succeeded or hold=false.
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify({ ...clearStatus, evidence: validEvidence({ scan: tc.scan }) }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ), `expected false success rejection for ${tc.name}`);
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify({ ...heldPayload, hold: false }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ), `expected unheld rejection for ${tc.name}`);
    }

    // Finding regressions across ALL six canonical severities: accepted only as held, rejected as succeeded/unheld.
    for (const sev of ["critical", "high", "medium", "low", "informational", "undefined"]) {
      const findingScan = {
        status: "complete",
        severity_counts: { ...validEvidence().scan.severity_counts, [sev]: 1 },
        requires_follow_up: false,
      };
      const heldFinding = JSON.parse(stagingImageBuildStatus(
        JSON.stringify({
          request_id: REQ_ID,
          kind: "buzz_agent",
          status: "held",
          approval_state: "approved",
          hold: true,
          hold_reasons: [`scan_${sev}_findings`],
          evidence: validEvidence({ scan: findingScan }),
        }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
      assert.equal(heldFinding.hold, true);
      assert.equal(heldFinding.evidence.scan.severity_counts[sev], 1);

      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify({ ...clearStatus, evidence: validEvidence({ scan: findingScan }) }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ), `expected finding regression rejection for ${sev}=1`);
    }

    // Reject digest mismatch, identity/schema/ref/pin drift, and malformed/unbounded fields.
    for (const badEvidence of [
      validEvidence({ ecr_digest: DIGEST_2 }),
      validEvidence({ sha: SHA_B }),
      validEvidence({ ref: "refs/heads/other" }),
      validEvidence({ repository: "voltagecloud/other" }),
      validEvidence({ workflow: ".github/workflows/other.yml" }),
      validEvidence({ request_id: REQ_ID_2 }),
      validEvidence({ extra_field: "nope" }),
      validEvidence({ scan: null }),
      validEvidence({ scan: { status: "complete", severity_counts: validEvidence().scan.severity_counts, requires_follow_up: false, extra: 1 } }),
      validEvidence({ scan: { status: "a".repeat(65), severity_counts: null, requires_follow_up: true } }),
      validEvidence({ scan: { status: 123, severity_counts: null, requires_follow_up: true } }),
      validEvidence({ scan: { status: "complete", severity_counts: { unknown_sev: 0 }, requires_follow_up: false } }),
      validEvidence({ scan: { status: "complete", severity_counts: { critical: -1 }, requires_follow_up: false } }),
      validEvidence({ scan: { status: "complete", severity_counts: { critical: "0" }, requires_follow_up: false } }),
      validEvidence({ scan: { status: "complete", severity_counts: [], requires_follow_up: false } }),
    ]) {
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify({
          request_id: REQ_ID,
          kind: "buzz_agent",
          status: "held",
          approval_state: "approved",
          hold: true,
          hold_reasons: ["test"],
          evidence: badEvidence,
        }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
    }

    // Reject false success and contradictory unheld outcomes.
    for (const badStatus of [
      { ...clearStatus, hold: true },
      { ...clearStatus, evidence: null },
      { ...clearStatus, hold_reasons: ["residual_hold"] },
      { ...clearStatus, approval_state: "missing" },
      { ...clearStatus, approval_state: "pending" },
      { ...clearStatus, approval_state: "expired" },
      { ...clearStatus, approval_state: "revoked" },
      { ...clearStatus, evidence: validEvidence({ scan: { ...validEvidence().scan, status: "in_progress", requires_follow_up: true } }) },
      { ...clearStatus, evidence: validEvidence({ scan: { ...validEvidence().scan, requires_follow_up: true } }) },
      { ...clearStatus, status: "dispatch_uncertain", hold: false },
      { ...clearStatus, status: "held", hold: false },
      { ...clearStatus, status: "failed", hold: false },
      { ...clearStatus, status: "rejected", hold: false },
      { ...clearStatus, status: "dispatched", hold: false },
      { ...clearStatus, status: "running", hold: false },
      { ...clearStatus, status: "queued", hold: false },
      { ...clearStatus, status: "pending_approval", hold: false },
      { ...uncertainStatus, hold: false },
      { ...uncertainStatus, hold_reasons: ["unsanitized prose with spaces"] },
      { ...uncertainStatus, hold_reasons: Array.from({ length: 17 }, (_, i) => `r_${i}`) },
    ]) {
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify(badStatus),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ), `expected rejection for ${JSON.stringify({ status: badStatus.status, hold: badStatus.hold, approval: badStatus.approval_state })}`);
    }
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});

test("controller fixture: disabled by default, missing/revoked/expired approval, no approval route in worker", () => {
  const req = { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A };

  // Disabled by default.
  const disabled = new OfflineStagingBuildController();
  assert.equal(disabled.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req }).status, 404);

  const ctrl = new OfflineStagingBuildController({ enabled: true, now: () => 1000 });

  // No approval, dispatch, or promotion routes exist on the worker surface.
  for (const forbidden of [
    ["POST", `/v1/staging-image-builds/${REQ_ID}/approve`],
    ["POST", "/v1/workflows/dispatch"],
    ["POST", `/v1/staging-image-builds/${REQ_ID}/promote`],
  ]) {
    assert.equal(ctrl.handle(forbidden[0], forbidden[1], { owner: OWNER, body: req }).status, 404);
  }

  // Missing owner approval -> 403, zero dispatches.
  const missing = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req });
  assert.equal(missing.status, 403);
  assert.equal(missing.body.approval_state, "missing");
  assert.equal(ctrl.dispatches.length, 0);

  // Expired approval -> 403.
  ctrl.recordOwnerApproval({ owner: OWNER, request: req, expiresAt: 1000 });
  assert.equal(ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req }).status, 403);

  // Revoked approval -> 403.
  ctrl.recordOwnerApproval({ owner: OWNER, request: req, expiresAt: 2000 });
  ctrl.revokeApproval(REQ_ID);
  assert.equal(ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req }).status, 403);
  assert.equal(ctrl.dispatches.length, 0);
});

test("controller fixture: exact dispatch payload, one-repo GitHub App token, and duplicate/conflict handling", () => {
  const ctrl = new OfflineStagingBuildController({ enabled: true, now: () => 1000 });
  const req = { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A };
  ctrl.recordOwnerApproval({ owner: OWNER, request: req, expiresAt: 2000 });

  const first = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req });
  assert.equal(first.status, 202);
  assert.equal(first.body.hold, true);
  assert.equal(ctrl.dispatches.length, 1);

  // Verify fixed buzz_agent dispatch payload and one-repo GitHub App token.
  const { dispatch, token } = ctrl.dispatches[0];
  assert.equal(dispatch.repository, "voltagecloud/ghost-kitchen");
  assert.equal(dispatch.workflow, ".github/workflows/images.yml");
  assert.equal(dispatch.ref, "main");
  assert.deepEqual(dispatch.inputs, {
    ...DISPATCH_CONTRACTS.buzz_agent.fixedInputs,
    request_id: REQ_ID,
    expected_sha: SHA_A,
  });
  assert.equal(dispatch.inputs.paseo_daemon_order_up, false);
  assert.deepEqual(token.repositories, ["voltagecloud/ghost-kitchen"]);

  // Duplicate identical request replays idempotently without re-dispatching.
  const replay = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req });
  assert.equal(replay.status, 200);
  assert.equal(ctrl.dispatches.length, 1);

  // Conflicting duplicate request_id with different SHA is rejected (409).
  const conflict = ctrl.handle("POST", "/v1/staging-image-builds", {
    owner: OWNER,
    body: { ...req, expected_sha: SHA_B },
  });
  assert.equal(conflict.status, 409);
  assert.equal(ctrl.dispatches.length, 1);

  // private_worker dispatches only to voltage-terraform master with pinned worker_tree and parent_digest.
  const privReq = {
    request_id: REQ_ID_2,
    kind: "private_worker",
    expected_sha: SHA_B,
    expected_worker_tree: TREE_C,
    expected_parent_digest: PARENT_DIGEST,
  };
  ctrl.recordOwnerApproval({ owner: OWNER, request: privReq, expiresAt: 2000 });
  const privRes = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: privReq });
  assert.equal(privRes.status, 202);
  const privDispatch = ctrl.dispatches[1];
  assert.equal(privDispatch.dispatch.repository, "voltagecloud/voltage-terraform");
  assert.equal(privDispatch.dispatch.workflow, ".github/workflows/build-private-staging-worker.yml");
  assert.equal(privDispatch.dispatch.ref, "master");
  assert.deepEqual(privDispatch.token.repositories, ["voltagecloud/voltage-terraform"]);
  assert.deepEqual(buildDispatchPayload(privReq), privDispatch.dispatch);
});

test("controller fixture: digest mismatch and scan holds never clear hold", () => {
  const ctrl = new OfflineStagingBuildController({ enabled: true, now: () => 1000 });
  const req = { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A };
  ctrl.recordOwnerApproval({ owner: OWNER, request: req, expiresAt: 2000 });
  assert.equal(ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req }).status, 202);

  // Digest mismatch rejects evidence and keeps hold=true.
  const mismatch = ctrl.ingestEvidence(REQ_ID, validEvidence({ ecr_digest: DIGEST_2 }));
  assert.equal(mismatch.ok, false);
  assert.equal(mismatch.reason, "digest_mismatch");
  const afterMismatch = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
  assert.equal(afterMismatch.status, 200);
  assert.equal(afterMismatch.body.status, "rejected");
  assert.equal(afterMismatch.body.hold, true);

  // Malformed evidence (null scan or unknown top-level key) is rejected and keeps hold=true without storing raw evidence.
  assert.equal(evaluateScanHold(null).hold, true);
  for (const invalidArtifact of [
    validEvidence({ scan: null }),
    validEvidence({ unexpected_key: true }),
  ]) {
    const rejected = ctrl.ingestEvidence(REQ_ID, invalidArtifact);
    assert.equal(rejected.ok, false);
    const statusAfterReject = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    assert.equal(statusAfterReject.body.status, "rejected");
    assert.equal(statusAfterReject.body.hold, true);
    assert.equal(statusAfterReject.body.evidence, null);
  }

  // Incomplete, sparse, null-count, access_denied, unknown, malformed, or any-severity flagged scans never clear hold.
  for (const scan of [
    { status: "in_progress", severity_counts: validEvidence().scan.severity_counts, requires_follow_up: true },
    { status: "pending", severity_counts: null, requires_follow_up: true },
    { status: "pending", severity_counts: {}, requires_follow_up: false },
    { status: "complete", severity_counts: { critical: 0, high: 0 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, low: null }, requires_follow_up: false },
    { status: "failed", severity_counts: validEvidence().scan.severity_counts, requires_follow_up: false },
    { status: "unavailable", severity_counts: validEvidence().scan.severity_counts, requires_follow_up: false },
    { status: "access_denied", severity_counts: null, requires_follow_up: true },
    { status: "unknown", severity_counts: null, requires_follow_up: true },
    { status: "malformed", severity_counts: null, requires_follow_up: true },
    { status: "UNEXPECTED_VENDOR_STATE", severity_counts: null, requires_follow_up: true },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, critical: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, high: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, medium: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, low: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, informational: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: { ...validEvidence().scan.severity_counts, undefined: 1 }, requires_follow_up: false },
    { status: "complete", severity_counts: validEvidence().scan.severity_counts, requires_follow_up: true },
  ]) {
    assert.equal(evaluateScanHold(scan).hold, true);
    const res = ctrl.ingestEvidence(REQ_ID, validEvidence({ scan }));
    assert.equal(res.ok, true);
    assert.equal(res.hold, true);
    const status = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    assert.equal(status.body.status, "held");
    assert.equal(status.body.hold, true);
  }

  // Only a complete, unflagged scan with matching digests clears the hold (still no promotion).
  const ok = ctrl.ingestEvidence(REQ_ID, validEvidence());
  assert.equal(ok.ok, true);
  assert.equal(ok.hold, false);
  const finalStatus = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
  assert.equal(finalStatus.body.status, "succeeded");
  assert.equal(finalStatus.body.hold, false);

  // private_worker evidence rejects worker_tree or parent_digest mismatch.
  const privReq = {
    request_id: REQ_ID_2,
    kind: "private_worker",
    expected_sha: SHA_B,
    expected_worker_tree: TREE_C,
    expected_parent_digest: PARENT_DIGEST,
  };
  const privEvidence = validEvidence({
    request_id: REQ_ID_2,
    kind: "private_worker",
    repository: "voltagecloud/voltage-terraform",
    workflow: ".github/workflows/build-private-staging-worker.yml",
    ref: "refs/heads/master",
    sha: SHA_B,
    worker_tree: TREE_C,
    parent_digest: PARENT_DIGEST,
  });
  assert.equal(verifyEvidenceArtifact(privReq, privEvidence).ok, true);
  assert.equal(verifyEvidenceArtifact(privReq, { ...privEvidence, worker_tree: SHA_A }).ok, false);
  assert.equal(verifyEvidenceArtifact(privReq, { ...privEvidence, parent_digest: DIGEST_2 }).ok, false);
});

test("controller fixture + patched client: uncertain dispatch stays held for reconciliation without automatic redispatch", async () => {
  const tempDir = makeTempCopy([
    "voltage/images/paseo-daemon/order-up.mjs",
    "voltage/images/paseo-daemon/tools.mjs",
  ]);
  try {
    applyPatchToTemp(tempDir, CLIENT_PATCH);
    const { stagingImageBuildStatus } = await import(
      pathToFileURL(path.join(tempDir, "voltage/images/paseo-daemon/order-up.mjs")).href
    );

    const ctrl = new OfflineStagingBuildController({ enabled: true, now: () => 1000, uncertainDispatch: true });
    const req = { request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A };
    ctrl.recordOwnerApproval({ owner: OWNER, request: req, expiresAt: 2000 });

    const first = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req });
    assert.equal(first.status, 202);
    assert.equal(ctrl.dispatches.length, 1);

    const parsedFirst = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(first.body),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedFirst.request_id, REQ_ID);
    assert.equal(parsedFirst.status, "dispatch_uncertain");
    assert.equal(parsedFirst.hold, true);
    assert.deepEqual(parsedFirst.hold_reasons, ["dispatch_uncertain"]);
    assert.equal(parsedFirst.evidence, null);

    // Replaying the same request_id returns the held uncertain status without automatic redispatch.
    const replay = ctrl.handle("POST", "/v1/staging-image-builds", { owner: OWNER, body: req });
    assert.equal(replay.status, 200);
    assert.equal(ctrl.dispatches.length, 1);
    const parsedReplay = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(replay.body),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedReplay.status, "dispatch_uncertain");
    assert.equal(parsedReplay.hold, true);

    // Conflicting request_id is still rejected (409) without redispatch.
    const conflict = ctrl.handle("POST", "/v1/staging-image-builds", {
      owner: OWNER,
      body: { ...req, expected_sha: SHA_B },
    });
    assert.equal(conflict.status, 409);
    assert.equal(ctrl.dispatches.length, 1);

    // Polling GET preserves uncertain dispatch state until reconciled with verified evidence.
    const polled = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    assert.equal(polled.status, 200);
    assert.equal(JSON.parse(stagingImageBuildStatus(JSON.stringify(polled.body), REQ_ID, "buzz_agent", { expected_sha: SHA_A })).hold, true);

    // Reconciling with incomplete scan keeps hold=true and does not infer missing zeroes.
    ctrl.ingestEvidence(REQ_ID, validEvidence({
      scan: { status: "access_denied", severity_counts: null, requires_follow_up: true },
    }));
    const afterIncomplete = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    const parsedIncomplete = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(afterIncomplete.body),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedIncomplete.status, "held");
    assert.equal(parsedIncomplete.hold, true);
    assert.equal(parsedIncomplete.evidence.scan.status, "access_denied");
    assert.equal(parsedIncomplete.evidence.scan.severity_counts, null);

    // Reconciling with a clean complete scan (all 6 canonical severities = 0) clears hold.
    ctrl.ingestEvidence(REQ_ID, validEvidence());
    const afterClean = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    const parsedClean = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(afterClean.body),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedClean.status, "succeeded");
    assert.equal(parsedClean.hold, false);
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});
