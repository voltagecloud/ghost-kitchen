import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import http from "node:http";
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
    assert(toolsText.includes('status !== "uncertain"'));
    assert(!toolsText.includes('status !== "dispatch_uncertain"'));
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
      hold_cleared: true,
      promoted: false,
      hold_reasons: [],
      evidence: validEvidence(),
    };
    const parsedClear = JSON.parse(stagingImageBuildStatus(JSON.stringify(clearStatus), REQ_ID, "buzz_agent", { expected_sha: SHA_A }));
    assert.equal(parsedClear.hold, false);
    assert.equal(parsedClear.hold_cleared, true);
    assert.equal(parsedClear.promoted, false);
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
      hold_cleared: true,
      promoted: false,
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
    assert.equal(parsedPrivClear.hold_cleared, true);
    assert.equal(parsedPrivClear.promoted, false);
    assert.equal(parsedPrivClear.evidence.worker_tree, TREE_C);
    assert.equal(parsedPrivClear.evidence.parent_digest, PARENT_DIGEST);

    // Exact OrderUp #401 (f17038f8) controller literal vectors, independent of OfflineStagingBuildController.
    const uncertainStatus = {
      request_id: REQ_ID,
      kind: "buzz_agent",
      status: "uncertain",
      hold_reasons: ["dispatch_uncertain"],
      hold: true,
      hold_cleared: false,
      approval_state: "approved",
      promoted: false,
      evidence: null,
    };
    const parsedUncertain = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(uncertainStatus),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedUncertain.request_id, REQ_ID);
    assert.equal(parsedUncertain.status, "uncertain");
    assert.equal(parsedUncertain.hold, true);
    assert.equal(parsedUncertain.hold_cleared, false);
    assert.equal(parsedUncertain.promoted, false);
    assert.deepEqual(parsedUncertain.hold_reasons, ["dispatch_uncertain"]);
    assert.equal(parsedUncertain.evidence, null);

    // Pending build statuses without evidence stay held (including dispatching & dispatched with evidence_pending).
    for (const pendingState of ["pending_approval", "queued", "dispatching", "dispatched", "running"]) {
      const pendingRes = JSON.parse(stagingImageBuildStatus(
        JSON.stringify({
          request_id: REQ_ID,
          kind: "buzz_agent",
          status: pendingState,
          approval_state: pendingState === "pending_approval" ? "pending" : "approved",
          hold: true,
          hold_cleared: false,
          promoted: false,
          hold_reasons: ["evidence_pending"],
          evidence: null,
        }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
      assert.equal(pendingRes.hold, true);
      assert.equal(pendingRes.hold_cleared, false);
      assert.equal(pendingRes.promoted, false);
      assert.equal(pendingRes.status, pendingState);
      assert.deepEqual(pendingRes.hold_reasons, ["evidence_pending"]);
    }

    // Controller status held with scan field OMITTED (serde skip_serializing_if None) stays held without indicating clean or inferring zero.
    const evidenceWithoutScan = validEvidence();
    delete evidenceWithoutScan.scan;
    const heldScanMissing = {
      request_id: REQ_ID,
      kind: "buzz_agent",
      status: "held",
      hold: true,
      hold_cleared: false,
      hold_reasons: ["scan_missing"],
      approval_state: "approved",
      promoted: false,
      evidence: evidenceWithoutScan,
    };
    const parsedScanMissing = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(heldScanMissing),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedScanMissing.status, "held");
    assert.equal(parsedScanMissing.hold, true);
    assert.equal(parsedScanMissing.hold_cleared, false);
    assert.equal(parsedScanMissing.promoted, false);
    assert.deepEqual(parsedScanMissing.hold_reasons, ["scan_missing"]);
    assert.equal(Object.hasOwn(parsedScanMissing.evidence, "scan"), false);
    assert.equal(parsedScanMissing.evidence.scan, undefined);
    assert.equal(parsedScanMissing.evidence.ecr_digest, DIGEST_1);

    // Omitted scan on private_worker with valid pins is accepted as held; mismatched pins or digest are rejected.
    const privEvidenceWithoutScan = validEvidence({
      request_id: REQ_ID_2,
      kind: "private_worker",
      repository: "voltagecloud/voltage-terraform",
      workflow: ".github/workflows/build-private-staging-worker.yml",
      ref: "refs/heads/master",
      sha: SHA_B,
      worker_tree: TREE_C,
      parent_digest: PARENT_DIGEST,
    });
    delete privEvidenceWithoutScan.scan;
    const parsedPrivScanMissing = JSON.parse(stagingImageBuildStatus(
      JSON.stringify({
        request_id: REQ_ID_2,
        kind: "private_worker",
        status: "held",
        hold: true,
        hold_cleared: false,
        hold_reasons: ["scan_missing"],
        approval_state: "approved",
        promoted: false,
        evidence: privEvidenceWithoutScan,
      }),
      REQ_ID_2,
      "private_worker",
      { expected_sha: SHA_B, expected_worker_tree: TREE_C, expected_parent_digest: PARENT_DIGEST },
    ));
    assert.equal(parsedPrivScanMissing.status, "held");
    assert.equal(parsedPrivScanMissing.hold, true);
    assert.equal(Object.hasOwn(parsedPrivScanMissing.evidence, "scan"), false);

    // Missing scan on success MUST still be rejected, and invalid identity/schema/pins/digest with omitted scan MUST still be rejected.
    assert.throws(() => stagingImageBuildStatus(
      JSON.stringify({ ...clearStatus, evidence: evidenceWithoutScan }),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    for (const badOmitted of [
      { ...evidenceWithoutScan, ecr_digest: DIGEST_2 },
      { ...evidenceWithoutScan, sha: SHA_B },
      { ...evidenceWithoutScan, schema_version: 2 },
      { ...evidenceWithoutScan, request_id: REQ_ID_2 },
      { ...evidenceWithoutScan, repository: "voltagecloud/other" },
      { ...evidenceWithoutScan, extra_field: "nope" },
    ]) {
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify({ ...heldScanMissing, evidence: badOmitted }),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ));
    }
    assert.throws(() => stagingImageBuildStatus(
      JSON.stringify({
        request_id: REQ_ID_2,
        kind: "private_worker",
        status: "held",
        hold: true,
        hold_cleared: false,
        hold_reasons: ["scan_missing"],
        approval_state: "approved",
        promoted: false,
        evidence: { ...privEvidenceWithoutScan, worker_tree: SHA_A },
      }),
      REQ_ID_2,
      "private_worker",
      { expected_sha: SHA_B, expected_worker_tree: TREE_C, expected_parent_digest: PARENT_DIGEST },
    ));
    assert.throws(() => stagingImageBuildStatus(
      JSON.stringify({
        request_id: REQ_ID_2,
        kind: "private_worker",
        status: "held",
        hold: true,
        hold_cleared: false,
        hold_reasons: ["scan_missing"],
        approval_state: "approved",
        promoted: false,
        evidence: { ...privEvidenceWithoutScan, parent_digest: DIGEST_2 },
      }),
      REQ_ID_2,
      "private_worker",
      { expected_sha: SHA_B, expected_worker_tree: TREE_C, expected_parent_digest: PARENT_DIGEST },
    ));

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

    // Reject false success, invalid legacy status, empty reasons on uncertain/held, and contradictory flags.
    for (const badStatus of [
      { ...clearStatus, hold: true },
      { ...clearStatus, hold_cleared: false },
      { ...clearStatus, hold_cleared: "true" },
      { ...clearStatus, hold_cleared: null },
      { ...clearStatus, promoted: true },
      { ...clearStatus, promoted: "false" },
      { ...clearStatus, evidence: null },
      { ...clearStatus, hold_reasons: ["residual_hold"] },
      { ...clearStatus, approval_state: "missing" },
      { ...clearStatus, approval_state: "pending" },
      { ...clearStatus, approval_state: "expired" },
      { ...clearStatus, approval_state: "revoked" },
      { ...clearStatus, evidence: validEvidence({ scan: { ...validEvidence().scan, status: "in_progress", requires_follow_up: true } }) },
      { ...clearStatus, evidence: validEvidence({ scan: { ...validEvidence().scan, requires_follow_up: true } }) },
      { ...uncertainStatus, status: "dispatch_uncertain" },
      { ...clearStatus, status: "dispatch_uncertain", hold: false },
      { ...clearStatus, status: "uncertain", hold: false },
      { ...clearStatus, status: "held", hold: false },
      { ...clearStatus, status: "failed", hold: false },
      { ...clearStatus, status: "rejected", hold: false },
      { ...clearStatus, status: "dispatching", hold: false },
      { ...clearStatus, status: "dispatched", hold: false },
      { ...clearStatus, status: "running", hold: false },
      { ...clearStatus, status: "queued", hold: false },
      { ...clearStatus, status: "pending_approval", hold: false },
      { ...uncertainStatus, hold: false },
      { ...uncertainStatus, hold_cleared: true },
      { ...uncertainStatus, hold_cleared: "false" },
      { ...uncertainStatus, promoted: true },
      { ...uncertainStatus, hold_reasons: [] },
      { ...heldScanMissing, hold_cleared: true },
      { ...heldScanMissing, promoted: true },
      { ...heldScanMissing, hold_reasons: [] },
      { ...uncertainStatus, hold_reasons: ["unsanitized prose with spaces"] },
      { ...uncertainStatus, hold_reasons: Array.from({ length: 17 }, (_, i) => `r_${i}`) },
    ]) {
      assert.throws(() => stagingImageBuildStatus(
        JSON.stringify(badStatus),
        REQ_ID,
        "buzz_agent",
        { expected_sha: SHA_A },
      ), `expected rejection for ${JSON.stringify({ status: badStatus.status, hold: badStatus.hold, hold_cleared: badStatus.hold_cleared, promoted: badStatus.promoted, hold_reasons: badStatus.hold_reasons?.length, approval: badStatus.approval_state })}`);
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

  // Valid pinned evidence with scan field OMITTED (serde skip_serializing_if None) is held with scan_missing.
  const omittedScanArtifact = validEvidence();
  delete omittedScanArtifact.scan;
  const omittedRes = ctrl.ingestEvidence(REQ_ID, omittedScanArtifact);
  assert.equal(omittedRes.ok, true);
  assert.equal(omittedRes.hold, true);
  assert.deepEqual(omittedRes.hold_reasons, ["scan_missing"]);
  const omittedStatus = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
  assert.equal(omittedStatus.status, 200);
  assert.equal(omittedStatus.body.status, "held");
  assert.equal(omittedStatus.body.hold, true);
  assert.equal(omittedStatus.body.hold_cleared, false);
  assert.equal(omittedStatus.body.promoted, false);
  assert.deepEqual(omittedStatus.body.hold_reasons, ["scan_missing"]);
  assert.equal(Object.hasOwn(omittedStatus.body.evidence, "scan"), false);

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
    assert.equal(parsedFirst.status, "uncertain");
    assert.equal(parsedFirst.hold, true);
    assert.equal(parsedFirst.hold_cleared, false);
    assert.equal(parsedFirst.promoted, false);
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
    assert.equal(parsedReplay.request_id, REQ_ID);
    assert.equal(parsedReplay.status, "uncertain");
    assert.equal(parsedReplay.hold, true);
    assert.equal(parsedReplay.hold_cleared, false);
    assert.equal(parsedReplay.promoted, false);
    assert.deepEqual(parsedReplay.hold_reasons, ["dispatch_uncertain"]);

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
    const parsedPolled = JSON.parse(stagingImageBuildStatus(JSON.stringify(polled.body), REQ_ID, "buzz_agent", { expected_sha: SHA_A }));
    assert.equal(parsedPolled.request_id, REQ_ID);
    assert.equal(parsedPolled.status, "uncertain");
    assert.equal(parsedPolled.hold, true);
    assert.equal(parsedPolled.hold_cleared, false);
    assert.equal(parsedPolled.promoted, false);
    assert.deepEqual(parsedPolled.hold_reasons, ["dispatch_uncertain"]);
    assert.equal(ctrl.dispatches.length, 1);

    // Reconciling with omitted scan keeps hold=true with scan_missing and omits scan without inferring zeroes.
    const omittedEvidence = validEvidence();
    delete omittedEvidence.scan;
    ctrl.ingestEvidence(REQ_ID, omittedEvidence);
    const afterOmitted = ctrl.handle("GET", `/v1/staging-image-builds/${REQ_ID}`, { owner: OWNER });
    const parsedOmitted = JSON.parse(stagingImageBuildStatus(
      JSON.stringify(afterOmitted.body),
      REQ_ID,
      "buzz_agent",
      { expected_sha: SHA_A },
    ));
    assert.equal(parsedOmitted.status, "held");
    assert.equal(parsedOmitted.hold, true);
    assert.equal(parsedOmitted.hold_cleared, false);
    assert.deepEqual(parsedOmitted.hold_reasons, ["scan_missing"]);
    assert.equal(Object.hasOwn(parsedOmitted.evidence, "scan"), false);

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
    assert.equal(parsedIncomplete.hold_cleared, false);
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
    assert.equal(parsedClean.hold_cleared, true);
    assert.equal(parsedClean.promoted, false);
  } finally {
    rmSync(tempDir, { recursive: true, force: true });
  }
});

test("patched tools.mjs handler exercises stub HTTP offline (202/5xx single postProcess, timeout, bounded errors, omitted scan, feature gate)", async () => {
  const tempDir = makeTempCopy([
    "voltage/images/paseo-daemon/order-up.mjs",
    "voltage/images/paseo-daemon/tools.mjs",
  ]);
  const daemonDir = path.join(tempDir, "voltage/images/paseo-daemon");
  const srcDaemonDir = path.join(REPO_ROOT, "voltage/images/paseo-daemon");
  for (const sibling of ["channels", "github-child.mjs", "memory-tools.mjs", "swarm-tools.mjs"]) {
    symlinkSync(path.join(srcDaemonDir, sibling), path.join(daemonDir, sibling));
  }

  let nextReply = () => ({ status: 500, body: "unconfigured" });
  const received = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", chunk => chunks.push(chunk));
    req.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      received.push({ method: req.method, url: req.url, body: rawBody ? JSON.parse(rawBody) : null });
      const reply = nextReply(req, res);
      if (reply === null) return;
      res.writeHead(reply.status, { "Content-Type": "application/json" });
      res.end(typeof reply.body === "string" ? reply.body : JSON.stringify(reply.body));
    });
  });

  try {
    applyPatchToTemp(tempDir, CLIENT_PATCH);
    await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    const baseUrl = `http://127.0.0.1:${port}`;
    const apiToken = "order-up-test-token-do-not-leak";
    const originContext = Buffer.from(JSON.stringify({
      v: 1,
      owner: "tee8z",
      server_id: "srv_test",
      agent_id: "11111111-1111-4111-8111-111111111111",
    })).toString("base64url");
    const originProof = "0".repeat(64);

    // Harness script runs inside a fresh child Node process using module.registerHooks to stub
    // only the container-only @getpaseo/server MCP SDK imports while executing the unmodified patched tools.mjs.
    const runnerPath = path.join(tempDir, "run-tools-harness.mjs");
    writeFileSync(runnerPath, `
import Module, { registerHooks, syncBuiltinESMExports } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

const mcpServerUrl = "file:///stub-mcp/server.mjs";
const mcpStdioUrl = "file:///stub-mcp/stdio.mjs";
const origCreateRequire = Module.createRequire;
Module.createRequire = (filename) => {
  if (String(filename).includes("@getpaseo/server")) {
    const fake = () => {};
    fake.resolve = () => "/stub-mcp/server.mjs";
    return fake;
  }
  return origCreateRequire(filename);
};
syncBuiltinESMExports();

const orderUpPath = path.resolve(process.env.TEST_ORDER_UP_PATH);
const orderUpUrl = pathToFileURL(orderUpPath).href;

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.includes("@getpaseo/server") && specifier.includes("stdio.js")) {
      return { url: mcpStdioUrl, shortCircuit: true };
    }
    if (specifier === mcpServerUrl || specifier.endsWith("/stub-mcp/server.mjs")) {
      return { url: mcpServerUrl, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url === mcpServerUrl) {
      return {
        format: "module",
        shortCircuit: true,
        source: \`
          export class Server {
            constructor() { this.handlers = new Map(); globalThis.__mcpServer = this; }
            setRequestHandler(name, fn) { this.handlers.set(name, fn); }
            async connect() {}
          }
        \`,
      };
    }
    if (url === mcpStdioUrl) {
      return {
        format: "module",
        shortCircuit: true,
        source: "export class ReadBuffer { append(){} readMessage(){ return null; } clear(){} } export const serializeMessage = (m) => JSON.stringify(m);",
      };
    }
    if (url === orderUpUrl) {
      const loaded = nextLoad(url, context);
      const src = typeof loaded.source === "string" ? loaded.source : Buffer.from(loaded.source).toString("utf8");
      return {
        format: "module",
        shortCircuit: true,
        source: src.replace(
          "export function stagingImageBuildStatus(",
          "function __origStagingImageBuildStatus(",
        ) + \`
export function stagingImageBuildStatus(...args) {
  globalThis.__statusCalls = (globalThis.__statusCalls ?? 0) + 1;
  return __origStagingImageBuildStatus(...args);
}
\`,
      };
    }
    return nextLoad(url, context);
  },
});

await import(pathToFileURL(process.env.TEST_TOOLS_PATH).href);
const srv = globalThis.__mcpServer;
const mode = process.env.TEST_MODE;

if (mode === "list") {
  const res = await srv.handlers.get("tools/list")({});
  process.stdout.write(JSON.stringify(res));
} else if (mode === "call") {
  const payload = JSON.parse(process.env.TEST_CALL_JSON);
  globalThis.__statusCalls = 0;
  const res = await srv.handlers.get("tools/call")({ params: payload }, {});
  process.stdout.write(JSON.stringify({ res, statusCalls: globalThis.__statusCalls }));
}
`);

    const runHarness = (mode, { enabled = true, callPayload = null } = {}) => new Promise((resolve, reject) => {
      const env = {
        PATH: process.env.PATH,
        HOME: tempDir,
        BUZZ_PRIVATE_KEY: "a".repeat(64),
        BUZZ_PASEO_OWNER: OWNER,
        ORDER_UP_SERVER_API: baseUrl,
        ORDER_UP_API_TOKEN: apiToken,
        ORDER_UP_ORIGIN_CONTEXT: originContext,
        ORDER_UP_ORIGIN_PROOF: originProof,
        TEST_TOOLS_PATH: path.join(daemonDir, "tools.mjs"),
        TEST_ORDER_UP_PATH: path.join(daemonDir, "order-up.mjs"),
        TEST_MODE: mode,
        ...(enabled ? { ORDER_UP_STAGING_IMAGE_BUILDS: "1" } : {}),
        ...(callPayload ? { TEST_CALL_JSON: JSON.stringify(callPayload) } : {}),
      };
      const child = spawn(process.execPath, [runnerPath], { env, stdio: ["ignore", "pipe", "pipe"] });
      const out = [];
      const err = [];
      child.stdout.on("data", chunk => out.push(chunk));
      child.stderr.on("data", chunk => err.push(chunk));
      child.on("error", reject);
      child.on("close", code => {
        if (code !== 0) {
          reject(new Error(`harness exited ${code}: ${Buffer.concat(err).toString("utf8")}`));
          return;
        }
        resolve(JSON.parse(Buffer.concat(out).toString("utf8")));
      });
    });

    // 1. Disabled by default when ORDER_UP_STAGING_IMAGE_BUILDS is unset.
    const disabledList = await runHarness("list", { enabled: false });
    const disabledRead = disabledList.tools.find(t => t.name === "order_up_read");
    const disabledWrite = disabledList.tools.find(t => t.name === "order_up_write");
    assert(!disabledRead.inputSchema.properties.operation.enum.includes("staging_image_build_status"));
    assert(!disabledWrite.inputSchema.properties.operation.enum.includes("build_staging_image"));

    // 2. Enabled behind explicit opt-in + origin proof.
    const enabledList = await runHarness("list", { enabled: true });
    assert(enabledList.tools.find(t => t.name === "order_up_read").inputSchema.properties.operation.enum.includes("staging_image_build_status"));
    assert(enabledList.tools.find(t => t.name === "order_up_write").inputSchema.properties.operation.enum.includes("build_staging_image"));

    const buildCall = {
      name: "order_up_write",
      arguments: {
        operation: "build_staging_image",
        arguments: [],
        text: JSON.stringify({ request_id: REQ_ID, kind: "buzz_agent", expected_sha: SHA_A }),
      },
    };
    const uncertainBody = {
      request_id: REQ_ID,
      kind: "buzz_agent",
      status: "uncertain",
      hold_reasons: ["dispatch_uncertain"],
      hold: true,
      hold_cleared: false,
      approval_state: "approved",
      promoted: false,
      evidence: null,
    };

    // 3. POST 202 uncertain response succeeds with single postProcess.
    nextReply = () => ({ status: 202, body: uncertainBody });
    const r202 = await runHarness("call", { callPayload: buildCall });
    assert.equal(r202.res.isError, undefined);
    assert.equal(r202.statusCalls, 1);
    const body202 = JSON.parse(r202.res.content[0].text);
    assert.equal(body202.status, "uncertain");
    assert.equal(body202.hold, true);
    assert.equal(body202.hold_cleared, false);
    assert.equal(body202.promoted, false);
    assert.deepEqual(body202.hold_reasons, ["dispatch_uncertain"]);

    // 4. POST 502 structured uncertain response succeeds AND calls postProcess ONLY ONCE (no double postProcess).
    nextReply = () => ({ status: 502, body: uncertainBody });
    const r502 = await runHarness("call", { callPayload: buildCall });
    assert.equal(r502.res.isError, undefined);
    assert.equal(r502.statusCalls, 1);
    const body502 = JSON.parse(r502.res.content[0].text);
    assert.equal(body502.status, "uncertain");
    assert.equal(body502.hold, true);

    // 5. POST 504 with invalid legacy status "dispatch_uncertain" fails with bounded error.
    nextReply = () => ({ status: 504, body: { ...uncertainBody, status: "dispatch_uncertain" } });
    const r504Legacy = await runHarness("call", { callPayload: buildCall });
    assert.equal(r504Legacy.res.isError, true);
    assert.match(r504Legacy.res.content[0].text, /HTTP 504/);
    assert(r504Legacy.res.content[0].text.length < 256);

    // 6. POST 500 with huge upstream error body containing token stays bounded and never echoes raw body/token.
    nextReply = () => ({ status: 500, body: `upstream stack ${apiToken} ${"X".repeat(16384)}` });
    const r500Huge = await runHarness("call", { callPayload: buildCall });
    assert.equal(r500Huge.res.isError, true);
    assert.match(r500Huge.res.content[0].text, /HTTP 500/);
    assert(r500Huge.res.content[0].text.length < 256);
    assert(!r500Huge.res.content[0].text.includes(apiToken));
    assert(!r500Huge.res.content[0].text.includes("XXXX"));

    // 7. POST 403 / 409 fail with bounded error.
    for (const code of [403, 409]) {
      nextReply = () => ({ status: code, body: { error: "blocked", detail: "Y".repeat(4096) } });
      const rErr = await runHarness("call", { callPayload: buildCall });
      assert.equal(rErr.res.isError, true);
      assert.match(rErr.res.content[0].text, new RegExp(`HTTP ${code}`));
      assert(rErr.res.content[0].text.length < 256);
    }

    // 8. POST transport drop / timeout fails with bounded error and never auto-redispatches.
    const countBeforeDrop = received.length;
    nextReply = (_req, res) => {
      res.destroy();
      return null;
    };
    const rDrop = await runHarness("call", { callPayload: buildCall });
    assert.equal(rDrop.res.isError, true);
    assert.match(rDrop.res.content[0].text, /transport failed.*request_id/);
    assert(rDrop.res.content[0].text.length < 256);
    assert.equal(received.length, countBeforeDrop + 1);

    // 9. GET 200 held with scan omitted returns held status without indicating clean or inferring zeroes.
    const omittedEv = validEvidence();
    delete omittedEv.scan;
    nextReply = () => ({
      status: 200,
      body: {
        request_id: REQ_ID,
        kind: "buzz_agent",
        status: "held",
        hold: true,
        hold_cleared: false,
        hold_reasons: ["scan_missing"],
        approval_state: "approved",
        promoted: false,
        evidence: omittedEv,
      },
    });
    const getCall = {
      name: "order_up_read",
      arguments: { operation: "staging_image_build_status", arguments: [REQ_ID] },
    };
    const rGetHeld = await runHarness("call", { callPayload: getCall });
    assert.equal(rGetHeld.res.isError, undefined);
    assert.equal(rGetHeld.statusCalls, 1);
    const bodyGetHeld = JSON.parse(rGetHeld.res.content[0].text);
    assert.equal(bodyGetHeld.status, "held");
    assert.equal(bodyGetHeld.hold, true);
    assert.equal(bodyGetHeld.hold_cleared, false);
    assert.deepEqual(bodyGetHeld.hold_reasons, ["scan_missing"]);
    assert.equal(Object.hasOwn(bodyGetHeld.evidence, "scan"), false);

    // 10. GET 500 does NOT use POST 5xx uncertain fallback; returns bounded HTTP 500 error.
    nextReply = () => ({ status: 500, body: uncertainBody });
    const rGet500 = await runHarness("call", { callPayload: getCall });
    assert.equal(rGet500.res.isError, true);
    assert.match(rGet500.res.content[0].text, /HTTP 500/);
    assert(rGet500.res.content[0].text.length < 256);
    assert.equal(rGet500.statusCalls, 0);
  } finally {
    await new Promise(resolve => server.close(resolve));
    rmSync(tempDir, { recursive: true, force: true });
  }
});
