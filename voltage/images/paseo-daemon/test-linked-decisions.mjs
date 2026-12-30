// One actionable push per (run, decision, recipient), driven by the real
// linked read with synthetic grants, CLI decisions and native run replies.
import assert from "node:assert/strict";
import { mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { createLinkedDecisions } from "./channels/server/linked-decisions.mjs";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";

const owner = "a".repeat(64);
const other = "e".repeat(64);
const channel = "11111111-1111-4111-8111-111111111111";
const root = "b".repeat(64);

function world(t) {
  const runs = new Map();
  const link = (n, extra = {}) => {
    const runId = `2222222${n}-2222-4222-8222-222222222222`;
    runs.set(runId, { id: runId, stage: "needs_you", attempt: 1, updated: "2026-01-01T01:00:00Z", summary: "PRIVATE" });
    return { parentId: "parent", channel, root, handoffId: String(n).repeat(64), childId: "child-" + n, goal: "Goal " + n,
      runId, attempt: 1, revision: 1, stage: "needs_you", updated: "2026-01-01T01:00:00Z",
      decision: { id: "d1", assignee: owner, question: "PRIVATE question?" }, ...extra };
  };
  const w = { grant: { version: 1, viewer: owner, expiresAt: Date.now() + 600000, links: [] }, runs, link, allowed: true,
    sent: [], status: "sent", prepared: 0,
    activity: { viewer: owner, refreshedAt: Date.now(), status: "live", marker: { epoch: "e" }, channels: [{ channel, canPost: true }] } };
  w.read = createLinkedRuns({
    owner, read: async () => JSON.stringify(w.grant),
    env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
    feed: { current: () => w.activity },
    cli: async (args) => ({ code: 0, stdout: JSON.stringify({ owner, channel, allowed: w.allowed,
      request: args[6].slice("--request=".length) }) }),
    speakers: { freshScope: async () => ({ channel, root }) },
    request: async (url) => {
      const run = runs.get(url.split("/").at(-1));
      return run ? Response.json({ run }) : new Response("", { status: 404 });
    },
  });
  w.make = (overrides = {}) => createLinkedDecisions({
    owner, read: w.read, granted: w.read.grantedDecisions, stateFile: w.stateFile, intervalMs: 3_600_000,
    prepare: async () => { w.prepared++; },
    notifications: { send: async (input) => {
      if (w.status === "throw") throw new Error("offline");
      w.sent.push(input);
      return { status: w.status };
    } },
    ...overrides,
  });
  return w;
}

async function setup(t) {
  const dir = await mkdtemp(path.join(tmpdir(), "linked-decisions-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const w = world(t);
  w.stateFile = path.join(dir, "state.json");
  return w;
}

const pass = async (notifier) => {
  notifier.attach({});
  await notifier.tick();
};

test("two runs on one root each push once, without private text, across reconnects and restarts", async (t) => {
  const w = await setup(t);
  w.grant.links = [w.link(1), w.link(2)];
  const first = w.make();
  t.after(() => first.close());
  await pass(first);
  await first.tick();
  first.attach({}); // A reconnect only refreshes the API.
  await first.tick();
  assert.equal(w.sent.length, 2);
  assert.deepEqual(w.sent.map((s) => s.data.runId).sort(), [...w.runs.keys()].sort());
  for (const sent of w.sent) {
    assert.equal(sent.title, "Your decision");
    // Paseo rejects longer keys (found against the stock 0.21.3 daemon).
    assert.match(sent.key, /^buzz-decision:[0-9a-f]{64}$/);
    assert.equal(sent.open.agentId, "parent");
    assert.equal(sent.data.kind, "buzz-decision");
    assert.equal(sent.data.decisionId, "d1");
    assert.ok(!JSON.stringify(sent).includes("PRIVATE"));
    assert.ok(Buffer.byteLength(JSON.stringify(sent.data)) <= 1024);
  }
  assert.ok(first.covers("child-1") && first.covers("child-2"));
  await first.close();
  const restarted = w.make();
  t.after(() => restarted.close());
  await pass(restarted);
  assert.equal(w.sent.length, 2);
  assert.ok(restarted.covers("child-1"));
  const saved = JSON.parse(await readFile(w.stateFile, "utf8"));
  assert.ok(!JSON.stringify(saved).includes("PRIVATE"));
});

test("resolution clears the open entry; a retry attempt with a new decision pushes once more", async (t) => {
  const w = await setup(t);
  const l = w.link(1);
  w.grant.links = [l];
  const n = w.make();
  t.after(() => n.close());
  await pass(n);
  assert.equal(w.sent.length, 1);
  // Resolved at a newer revision: the run moves on and the decision is gone.
  Object.assign(l, { stage: "coding", revision: 2 });
  delete l.decision;
  Object.assign(w.runs.get(l.runId), { stage: "coding" });
  await n.tick();
  assert.equal(n.covers("child-1"), false);
  // Same decision ID reappearing in the same attempt never pushes again.
  Object.assign(l, { stage: "needs_you", revision: 3, decision: { id: "d1", assignee: owner } });
  w.runs.get(l.runId).stage = "needs_you";
  await n.tick();
  assert.equal(w.sent.length, 1);
  // Retry: a newer attempt with its own decision is a new actionable notice.
  Object.assign(l, { attempt: 2, revision: 4, decision: { id: "d2", assignee: owner } });
  w.runs.get(l.runId).attempt = 2;
  await n.tick();
  await n.tick();
  assert.equal(w.sent.length, 2);
  assert.equal(w.sent[1].data.decisionId, "d2");
});

test("revocation, another assignee, a stale feed or a missing provider push nothing", async (t) => {
  const w = await setup(t);
  w.grant.links = [w.link(1)];
  w.allowed = false;
  const n = w.make();
  t.after(() => n.close());
  await pass(n);
  w.allowed = true;
  w.activity.status = "stale";
  await n.tick();
  w.activity.status = "live";
  w.grant.links[0].decision.assignee = other;
  await n.tick();
  assert.equal(w.sent.length, 0);
  // The feed is refreshed only when a route has a decision to check.
  assert.equal(w.prepared, 2);
  const none = w.make({ notifications: undefined });
  t.after(() => none.close());
  w.grant.links[0].decision.assignee = owner;
  await pass(none);
  assert.equal(none.covers("child-1"), false);
  // A missing OrderUp server reads nothing and refreshes nothing.
  const off = createLinkedDecisions({ owner, read: w.read, granted: async () => [], stateFile: w.stateFile,
    prepare: async () => { throw new Error("no refresh when OrderUp is off"); }, notifications: { send: async () => assert.fail() } });
  t.after(() => off.close());
  await pass(off);
});

test("a failed read keeps coverage while the grant names the decision; revocation ends it without a resend", async (t) => {
  const w = await setup(t);
  const l = w.link(1);
  w.grant.links = [l];
  const n = w.make();
  t.after(() => n.close());
  await pass(n);
  // A denied relay decision, a stale feed and a run newer than the grant are failed reads.
  w.allowed = false;
  await n.tick();
  assert.ok(n.covers("child-1"));
  w.allowed = true;
  w.activity.status = "stale";
  await n.tick();
  w.activity.status = "live";
  w.runs.get(l.runId).updated = "2026-01-01T02:00:00Z";
  await n.tick();
  assert.ok(n.covers("child-1"), "no gap that would release a held #443 push");
  // The publisher withdraws the grant: coverage ends.
  w.grant.links = [];
  await n.tick();
  assert.equal(n.covers("child-1"), false);
  // Granted again and still current: coverage returns without a second push.
  w.runs.get(l.runId).updated = l.updated;
  w.grant.links = [l];
  await n.tick();
  assert.equal(w.sent.length, 1);
  assert.ok(n.covers("child-1"));
});

test("saved coverage applies at startup and a pass stopped by shutdown keeps its sent keys", async (t) => {
  const w = await setup(t);
  // Two parents on the same root are two routes.
  w.grant.links = [w.link(1), w.link(2, { parentId: "parent-2" })];
  const n = w.make();
  n.attach({});
  // Close after the first push: the pass stops at the next route but still saves.
  let closing;
  const original = w.sent.push.bind(w.sent);
  w.sent.push = (x) => { const r = original(x); closing ??= n.close(); return r; };
  await n.tick();
  await closing;
  w.sent.push = original;
  assert.equal(w.sent.length, 1);
  const restarted = w.make();
  t.after(() => restarted.close());
  // Before any pass or attach.
  for (let i = 0; i < 20 && !restarted.covers("child-1"); i++) await new Promise((r) => setTimeout(r, 5));
  assert.ok(restarted.covers("child-1"));
  await pass(restarted);
  assert.equal(w.sent.length, 2, "only the route the stopped pass skipped is pushed");
});

test("rate limits and failures retry; focus suppression counts as delivered", async (t) => {
  const w = await setup(t);
  w.grant.links = [w.link(1)];
  const n = w.make();
  t.after(() => n.close());
  w.status = "rate_limited";
  await pass(n);
  w.status = "throw";
  await n.tick();
  assert.equal(n.covers("child-1"), false);
  w.status = "suppressed";
  await n.tick();
  await n.tick();
  assert.equal(w.sent.length, 2);
  assert.ok(n.covers("child-1"));
});

test("concurrent ticks share one pass", async (t) => {
  const w = await setup(t);
  w.grant.links = [w.link(1)];
  const n = w.make();
  t.after(() => n.close());
  n.attach({});
  await Promise.all([n.tick(), n.tick(), n.tick()]);
  assert.equal(w.sent.length, 1);
});

test("a pending failed read does not hold another thread's decision", async (t) => {
  const w = await setup(t);
  const slow = w.link(1, { root: "f".repeat(64) });
  w.grant.links.push(slow, w.link(2));
  const pending = Promise.withResolvers();
  const delivered = Promise.withResolvers();
  const n = w.make({ notifications: { send: async (notice) => {
    w.sent.push(notice);
    delivered.resolve();
    return { status: "sent" };
  } }, read: async (route, ...args) =>
    route.root === slow.root ? pending.promise : w.read(route, ...args) });
  const running = pass(n);
  try {
    await Promise.race([delivered.promise, new Promise((resolve) => setTimeout(resolve, 2000).unref())]);
    assert.equal(w.sent.length, 1);
  } finally {
    pending.resolve(null);
    await running;
    await n.close();
  }
  assert.equal(w.sent.length, 1);
  assert.ok(n.covers("child-2"));
});

test("missing and removed grant mounts stay idle until a fresh attachment", async (t) => {
  const w = await setup(t);
  const file = w.stateFile + ".grant";
  const read = createLinkedRuns({ owner, env: {
    ORDER_UP_SERVER_API: "http://127.0.0.1:8741", ORDER_UP_LINKED_RUNS_FILE: file,
  } });
  let reads = 0;
  const probe = t.mock.fn(read.sourceAvailable);
  const n = w.make({ read, sourceAvailable: probe, intervalMs: 10, granted: async () => {
    reads++;
    return read.grantedDecisions();
  } });
  t.after(() => n.close());
  t.mock.timers.enable({ apis: ["setInterval"] });
  n.attach({});
  t.mock.timers.tick(80);
  await n.tick();
  assert.equal(probe.mock.callCount(), 1);
  assert.equal(reads, 0);
  await writeFile(file, JSON.stringify(w.grant));
  t.mock.timers.tick(80);
  assert.equal(reads, 0);
  await pass(n);
  assert.equal(reads, 1);
  await rm(file);
  probe.mock.resetCalls();
  t.mock.timers.tick(80);
  assert.equal(probe.mock.callCount(), 1);
  await n.tick();
  assert.equal(reads, 1);
  await writeFile(file, JSON.stringify(w.grant));
  t.mock.timers.tick(80);
  await n.tick();
  assert.equal(reads, 1);
  await pass(n);
  assert.equal(reads, 2);
});

test("a grant read error preserves coverage until a successful retry confirms withdrawal", async (t) => {
  const w = await setup(t);
  w.grant.links = [w.link(1)];
  let failed = false;
  const logs = [];
  const n = w.make({
    granted: async () => {
      if (failed) throw new Error("EIO");
      return w.read.grantedDecisions();
    },
    read: async (...args) => failed ? null : w.read(...args),
    log: (message) => logs.push(message),
  });
  t.after(() => n.close());
  await pass(n);
  assert.ok(n.covers("child-1"));
  failed = true;
  await n.tick();
  assert.ok(n.covers("child-1"));
  assert.match(logs.join("\n"), /EIO/);
  failed = false;
  w.grant.links = [];
  await n.tick();
  assert.equal(n.covers("child-1"), false);
  assert.equal(w.sent.length, 1);
});

test("overlapping startup load reads once, propagates transient read errors, and cleans failed temp files", async (t) => {
  const w = await setup(t);
  const link1 = w.link(1);
  const link2 = w.link(2);
  w.grant.links = [link1, link2];
  const existingKey = JSON.stringify([link1.runId, "d1", owner]);
  const badKey = "not-json-array";
  const savedPayload = JSON.stringify({
    sent: [existingKey, badKey],
    open: [
      { key: existingKey, route: JSON.stringify(["parent", channel, root]), childId: "child-1" },
      { key: badKey, route: JSON.stringify(["parent", channel, root]), childId: "child-bad" },
    ],
  });
  await writeFile(w.stateFile, savedPayload);

  // 1. Controlled delayed read proves startup void load() and immediate attach()/pass()
  //    share a single loadPromise, keeping persisted coverage intact and dropping bad keys.
  let readCalls = 0;
  let releaseRead;
  const firstRead = new Promise((resolve) => { releaseRead = resolve; });
  const n1 = w.make({
    stateFile: w.stateFile,
    readState: async () => {
      readCalls += 1;
      return firstRead;
    },
  });
  t.after(() => n1.close());
  n1.attach({});
  const inFlightPass = n1.tick();
  assert.equal(readCalls, 1, "overlapping startup load and pass must invoke readState exactly once");
  releaseRead(savedPayload);
  await inFlightPass;
  assert.equal(readCalls, 1);
  assert.equal(n1.covers("child-bad"), false, "corrupt non-JSON open key must be dropped on load");
  assert.equal(n1.covers("child-1"), true, "persisted open coverage must survive overlapping attach");
  assert.equal(n1.covers("child-2"), true);
  assert.equal(w.sent.length, 1, "already-sent link1 must not duplicate; only link2 pushes");
  assert.equal(w.sent[0].data.runId, link2.runId);
  await n1.close();

  // 2. Non-ENOENT read error (EIO) fails closed instead of collapsing state to empty,
  //    preserves disk history, and retries cleanly on the next pass.
  const logs = [];
  let failRead = true;
  let retryReadCalls = 0;
  const n2 = w.make({
    stateFile: w.stateFile,
    log: (message) => logs.push(message),
    readState: async (file) => {
      retryReadCalls += 1;
      if (failRead) {
        const err = new Error("simulated EIO");
        err.code = "EIO";
        throw err;
      }
      return readFile(file, "utf8");
    },
  });
  t.after(() => n2.close());
  await pass(n2);
  assert.equal(w.sent.length, 1, "transient EIO must not treat state as empty or duplicate notifications");
  assert.match(logs.join("\n"), /simulated EIO/);
  failRead = false;
  await n2.tick();
  assert.ok(retryReadCalls >= 2, "rejected loadPromise must reset so the next pass retries");
  assert.equal(w.sent.length, 1, "recovered load preserves persisted sent history");
  assert.equal(n2.covers("child-1"), true);
  assert.equal(n2.covers("child-2"), true);
  await n2.close();

  // 3. Nested state dir creation succeeds and failed rename cleans up its randomized .tmp file.
  const nestedStateFile = path.join(path.dirname(w.stateFile), "nested", "state.json");
  const n3 = w.make({ stateFile: nestedStateFile });
  t.after(() => n3.close());
  await pass(n3);
  const savedNested = JSON.parse(await readFile(nestedStateFile, "utf8"));
  assert.equal(savedNested.open.length, 2);
  await n3.close();

  const failingDir = path.join(path.dirname(w.stateFile), "fail-dir");
  const dirAsFile = path.join(failingDir, "state.json");
  await mkdir(dirAsFile, { recursive: true });
  const failLogs = [];
  const n4 = w.make({ stateFile: dirAsFile, log: (m) => failLogs.push(m), readState: async () => "{}" });
  t.after(() => n4.close());
  await pass(n4);
  assert.ok(failLogs.length > 0, "rename onto directory must log save error");
  const leftovers = (await readdir(failingDir)).filter((name) => name.endsWith(".tmp"));
  assert.deepEqual(leftovers, [], "failed atomic save must remove its temporary file");
});
