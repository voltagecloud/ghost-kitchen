#!/usr/bin/env node
// Synthetic OrderUp linked runs for the harness (`start.mjs --linked`).
// Nothing here is live: a local stand-in serves GET /api/v1/runs/{id} on
// 127.0.0.1:8741 and a temp grant file stands in for the hosted publisher.
//
//   node linked.mjs <harness work dir> <phase>
//
// Phases: decision (two runs on the thread's root, one waits on your
// decision), resolved (that decision answered at a newer revision), retry
// (attempt 2 with a new decision), revoked (the publisher withdrew the grant
// and the relay denies the read), none (no grant file at all).
import { createServer } from "node:http";
import { readFile, rename, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const ORIGIN = "https://logbook.example.invalid";
const RUN_A = "7a1d0c4e-0000-4000-8000-00000000000a";
const RUN_B = "7a1d0c4e-0000-4000-8000-00000000000b";
const UPDATED = "2026-12-15T21:40:00Z";

export const files = (work) => ({
  grant: path.join(work, "linked-runs.json"),
  runs: path.join(work, "order-up-runs.json"),
  revoked: path.join(work, "linked-revoked"),
  state: path.join(work, "state.json"),
});

const atomic = async (file, value) => {
  await writeFile(file + ".tmp", JSON.stringify(value, null, 2));
  await rename(file + ".tmp", file);
};

/** Write the grant and native run rows for `phase` against the harness's opened thread. */
export async function writeLinked(work, phase) {
  const f = files(work);
  const { agentId, channel, root } = JSON.parse(await readFile(f.state, "utf8"));
  const { viewer } = JSON.parse(await readFile(path.join(work, "fixtures", JSON.parse(await readFile(f.state, "utf8")).scenario, "activity.json"), "utf8"));
  await rm(f.revoked, { force: true });
  if (phase === "none") { await rm(f.grant, { force: true }); return; }
  if (phase === "revoked") {
    await writeFile(f.revoked, "");
    await rm(f.grant, { force: true });
    return;
  }
  const a = {
    decision: { attempt: 1, revision: 3, stage: "needs_you", blocker: "Waiting on a release window",
      decision: { id: "window-1", assignee: viewer, question: "Ship the sample release at 14:00 UTC Friday?" } },
    resolved: { attempt: 1, revision: 4, stage: "coding" },
    retry: { attempt: 2, revision: 6, stage: "needs_you", blocker: "Checks failed on attempt 1",
      decision: { id: "window-2", assignee: viewer, question: "Retry with the flaky test quarantined?" } },
  }[phase];
  if (!a) throw new Error("unknown phase " + phase);
  const base = { parentId: agentId, channel, root, updated: UPDATED, open: true };
  const links = [
    { ...base, childId: "child-release", handoffId: "a".repeat(63) + "1", runId: RUN_A, goal: "Prepare the sample release", ...a },
    { ...base, childId: "child-docs", handoffId: "a".repeat(63) + "2", runId: RUN_B, goal: "Update the release notes",
      attempt: 1, revision: 2, stage: "done", outcome: "Release notes merged", open: false },
  ];
  await atomic(f.runs, Object.fromEntries(links.map((l) => [l.runId,
    { id: l.runId, stage: l.stage, attempt: l.attempt, updated: l.updated, summary: "PRIVATE native summary" }])));
  await atomic(f.grant, { version: 1, viewer, expiresAt: Date.now() + 24 * 3600 * 1000, links });
}

/** The local OrderUp stand-in. Only the run readback the linked read uses. */
export function serveOrderUp(work) {
  const server = createServer(async (req, res) => {
    const match = /^\/api\/v1\/runs\/([0-9a-f-]{36})$/.exec(req.url ?? "");
    if (req.method !== "GET" || !match || req.headers["x-order-up-local"] !== "1") { res.writeHead(404).end(); return; }
    const runs = JSON.parse(await readFile(files(work).runs, "utf8").catch(() => "{}"));
    const run = runs[match[1]];
    if (!run) { res.writeHead(404).end(); return; }
    res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ run, transitions: ["PRIVATE log line"] }));
  });
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(8741, "127.0.0.1", () => resolve(server));
  });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [work, phase] = process.argv.slice(2);
  if (!work || !phase) throw new Error("usage: node linked.mjs <work> <phase>");
  await writeLinked(path.resolve(work), phase);
  console.log(`linked: ${phase}`);
}
