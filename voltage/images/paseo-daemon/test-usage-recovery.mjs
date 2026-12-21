// node test-usage-recovery.mjs /path/to/node_modules/@getpaseo/server
// Drives the patched Paseo AgentManager completion hook (the real code path)
// with an exclusive SQLite lock held beyond the ledger's 2s write timeout.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, readdir, rm, stat } from "node:fs/promises";
import { DatabaseSync } from "node:sqlite";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = path.resolve(process.argv[2] ?? "");
const server = path.join(root, "dist/server/server");
const managerSource = await readFile(path.join(server, "agent/agent-manager.js"), "utf8");
const ledgerPath = /import \{ recordTurn(?:, recoverPending)? \} from "([^"]+)"/.exec(managerSource)?.[1];
assert.ok(ledgerPath, "the Paseo agent manager is patched with the hosted usage ledger");
const ledger = await import(pathToFileURL(ledgerPath));
const { AgentManager } = await import(pathToFileURL(path.join(server, "agent/agent-manager.js")));

const owner = "a".repeat(64);
const digest = value => createHash("sha256").update(JSON.stringify(value)).digest("hex");
const logs = [];
const manager = { dispatchStreamEventByType() {}, timeline: { stampTurnMetrics() {} },
  logger: { warn: m => logs.push(["warn", m]), error: (_, m) => logs.push(["error", m]) } };
const warn = console.warn; console.warn = () => {};

async function scenario(name, run) {
  const home = await mkdtemp("/tmp/usage-recovery-");
  Object.assign(process.env, { BUZZ_PASEO_OWNER: owner, PASEO_HOME: home, BUZZ_USAGE_EPOCH: name });
  try { await run(home); } finally { await rm(home, { recursive: true, force: true }); }
}
const complete = (agent, uuid, hostedMeasurement) => AgentManager.prototype.recordStreamEvent.call(manager, {
  agent, eventTurnId: uuid, event: { type: "turn_completed", provider: agent.provider, turnId: uuid, hostedMeasurement },
});
const claude = (agent, n) => complete(agent, "turn-" + n, { provider: "claude", result: "message-" + n, tokens: 10 });
const total = (env = process.env) => ledger.recorded(env, Date.now() + 1000).reduce((sum, r) => sum + r.tokens, 0);
const sqlite = home => path.join(home, "usage-" + digest([owner]) + ".sqlite");
const holdLock = home => { const db = new DatabaseSync(sqlite(home)); db.exec("BEGIN EXCLUSIVE"); return db; };
const agent = { id: "agent-1", provider: "claude", config: {} };
const summaryUrl = pathToFileURL(path.join(path.dirname(ledgerPath), "summary.mjs"));
const fetchReport = async (env = process.env, extra = {}) => (await import(summaryUrl)).createRecordedSource({
  env, readAccounts: async () => [], readWorkers: async () => null, ...extra }).fetch();
const dayMs = 86400000;

// 1. Same process: the lock outlasts the 2s write timeout during turn 2.
await scenario("live", async home => {
  await claude(agent, 1);
  const first = Date.now();
  assert.equal(total(), 10);
  const lock = holdLock(home);
  const before = Date.now();
  await claude(agent, 2);
  const queuedAt = [before, Date.now()];
  assert.ok(queuedAt[1] - before >= 1900, "the write really waited out its timeout");
  assert.equal(ledger.pendingTurns(), 1, "the failed write is queued, not lost");
  assert.deepEqual(logs.filter(([level]) => level === "error"), [], "chat is not failed or reported as an error");
  lock.exec("COMMIT"); lock.close();
  await claude(agent, 2); // duplicate retry of the same completion
  await claude(agent, 3);
  assert.equal(total(), 30, "exactly three turns once the lock is released");
  assert.equal(ledger.pendingTurns(), 0);
  await claude(agent, 2); await claude(agent, 3);
  assert.equal(total(), 30, "duplicate retries add nothing");
  const db = new DatabaseSync(sqlite(home), { readOnly: true });
  const at = db.prepare("SELECT at FROM turns WHERE id=?").get(digest(["claude", "message-2"])).at;
  db.close();
  assert.ok(at >= queuedAt[0] && at <= queuedAt[1], "the recovered row keeps the turn's own time");
  assert.ok(at >= first, "and sits in the rolling window by that time");
});

// 2. Restart: turns 2 and 3 are queued, the daemon exits, a new process recovers them.
await scenario("restart", async home => {
  await claude(agent, 1);
  const lock = holdLock(home);
  await claude(agent, 2);
  await claude(agent, 2); // a duplicate queued while locked
  await claude(agent, 3);
  assert.equal(ledger.pendingTurns(), 3);
  const spool = (await readdir(home)).filter(n => n.endsWith(".pending.jsonl"));
  assert.equal(spool.length, 1);
  const text = await readFile(path.join(home, spool[0]), "utf8");
  for (const secret of ["message-2", "turn-2", "agent-1", owner, "thread"]) assert.equal(text.includes(secret), false, "the queue holds no event identifiers");
  lock.exec("COMMIT"); lock.close();
  assert.equal(total(), 10, "nothing but turn 1 is counted before recovery");
  const child = spawnSync(process.execPath, ["--input-type=module", "-e",
    `import(${JSON.stringify(pathToFileURL(ledgerPath).href)}).then(m => { m.recoverPending(); process.exit(m.pendingTurns() === 0 ? 0 : 3); })`],
  { env: { PATH: process.env.PATH, BUZZ_PASEO_OWNER: owner, PASEO_HOME: home, BUZZ_USAGE_EPOCH: "restart" }, encoding: "utf8" });
  assert.equal(child.status, 0, child.stderr);
  assert.equal(total(), 30, "the restarted process recovers exactly 30");
  await claude(agent, 2); await claude(agent, 3);
  assert.equal(total(), 30, "a duplicate retry after recovery adds nothing");
  // Another owner never sees this owner's queue or rows.
  const other = { ...process.env, BUZZ_PASEO_OWNER: "b".repeat(64) };
  assert.equal(ledger.pendingTurns(other), 0);
  assert.throws(() => ledger.recorded(other, Date.now()), "another owner has no ledger of this owner");
});

// 3. A Codex thread: a queued total is replayed in order, never double counted.
await scenario("codex", async home => {
  const codex = { id: "agent-2", provider: "codex", config: {} };
  const turn = (n, tokens, last) => complete(codex, "c" + n, { provider: "codex", session: "thread", tokens, last, fresh: true });
  await turn(1, 100, 100);
  const lock = holdLock(home);
  await turn(2, 250, 150);
  await turn(3, 400, 150);
  lock.exec("COMMIT"); lock.close();
  ledger.recoverPending();
  assert.equal(total(), 400, "queued codex totals advance the counter in order");
  await turn(2, 250, 150); await turn(3, 400, 150);
  assert.equal(total(), 400);
});

// 4. If recovery cannot work, the report says so instead of showing a clean total.
await scenario("report", async home => {
  const lock = holdLock(home);
  await claude(agent, 1);
  const { createRecordedSource } = await import(pathToFileURL(path.join(path.dirname(ledgerPath), "summary.mjs")));
  const report = await createRecordedSource({ env: process.env, readAccounts: async () => [], readWorkers: async () => null, readRows: () => [] }).fetch();
  assert.match(report.planLabel, /Recovery pending/);
  assert.match(report.details.find(d => d.id === "pending").value, /1 recorded turn not counted yet/);
  lock.exec("COMMIT"); lock.close();
});

// 5. A torn last line neither swallows the next entry nor stays pending forever.
await scenario("torn", async home => {
  const { appendFile } = await import("node:fs/promises");
  const lock = holdLock(home);
  await claude(agent, 1);
  const spool = path.join(home, (await readdir(home)).find(n => n.endsWith(".pending.jsonl")));
  await appendFile(spool, '{"key":"torn'); // crash mid-append
  await claude(agent, 2);
  assert.equal(ledger.pendingTurns(), 2);
  lock.exec("COMMIT"); lock.close();
  ledger.recoverPending();
  assert.equal(total(), 20, "both complete entries counted");
  assert.equal(ledger.pendingTurns(), 0, "the torn line is set aside, not pending");
  assert.ok((await readdir(home)).some(n => n.endsWith(".rejected.jsonl")));
  const { createRecordedSource } = await import(summaryUrl);
  const report = await createRecordedSource({ env: process.env, readAccounts: async () => [], readWorkers: async () => null, readRows: () => [] }).fetch();
  assert.match(report.planLabel, /Incomplete coverage/, "the quarantined turn is reported as incomplete coverage");
  assert.ok(report.details.some(d => d.id === "incomplete"));
});

// 6. SQLite and the queue both fail (a full volume): the report says so at once, and chat is not failed.
for (const [name, persisted] of [["full-volume", true], ["full-volume-memory-only", false]]) {
  await scenario(name, async home => {
    const lock = holdLock(home);
    await mkdir(sqlite(home).replace(/\.sqlite$/, ".pending.jsonl")); // the queue cannot be written
    if (!persisted) await mkdir(sqlite(home).replace(/\.sqlite$/, ".gap.json")); // nor can the marker
    const before = Date.now();
    await claude(agent, 1); // the hook catches and logs; it must not throw
    assert.ok(logs.some(([level]) => level === "error"), "the failure is logged, not thrown into chat");
    const gap = ledger.coverageGap(process.env, Date.now());
    assert.ok(gap && gap.from >= before - 5, "the lost turn's time is recorded as incomplete coverage");
    const report = await fetchReport(process.env, { readRows: () => [] });
    assert.match(report.planLabel, /Incomplete coverage/);
    const detail = report.details.find(d => d.id === "incomplete");
    assert.ok(detail, "an owner-scoped incomplete-coverage detail");
    for (const secret of ["message-1", "turn-1", "agent-1", owner, home]) assert.equal(JSON.stringify(report).includes(secret), false, "no private data in the report");
    assert.equal(ledger.coverageGap({ ...process.env, BUZZ_PASEO_OWNER: "c".repeat(64) }, Date.now()), null, "another owner sees nothing");
    assert.equal(ledger.coverageGap(process.env, Date.now() + dayMs + 60000), null, "it clears once the window has moved past it");
    if (persisted) {
      const stored = JSON.parse(await readFile(sqlite(home).replace(/\.sqlite$/, ".gap.json"), "utf8"));
      assert.deepEqual(Object.keys(stored).sort(), ["from", "to"], "persisted as times only");
    }
    logs.length = 0;
    lock.exec("COMMIT"); lock.close();
  });
}

// 7. Expired Codex records advance the counter in order without counting their usage.
await scenario("expired", async home => {
  const codex = { id: "agent-3", provider: "codex", config: {} };
  const observe = (n, tokens, last, at) => ledger.recordTurn(codex, "e" + n, { provider: "codex", session: "thread", tokens, last, fresh: true }, process.env, at);
  await claude(agent, 0);
  observe(1, 100, 100, Date.now());
  const lock = holdLock(home);
  observe(2, 250, 150, Date.now() - 3 * dayMs); // queued, and expired by the time it replays
  assert.equal(ledger.pendingTurns(), 1);
  lock.exec("COMMIT"); lock.close();
  observe(3, 300, 50, Date.now());
  const codexTotal = () => ledger.recorded(process.env, Date.now() + 1000).filter(r => r.provider === "codex").reduce((sum, r) => sum + r.tokens, 0);
  assert.equal(codexTotal(), 150, "prior 100 + current 300 over an expired 250 counts only 50 more");
  assert.equal(ledger.pendingTurns(), 0);
});
await scenario("expired-account", async home => {
  const work = { id: "agent-4", provider: "wa-" + "a".repeat(26), config: {} };
  const profile = { id: "agent-5", provider: "codex", config: {} };
  const observe = (who, n, tokens, last, at) => ledger.recordTurn(who, "x" + n, { provider: "codex", session: "thread", tokens, last, fresh: true }, process.env, at);
  const byAccount = () => Object.fromEntries(ledger.recorded(process.env, Date.now() + 1000).map(r => [r.account, r.tokens]));
  observe(profile, 1, 100, 100, Date.now());
  const lock = holdLock(home);
  observe(work, 2, 250, 150, Date.now() - 3 * dayMs); // a different account saw the expired total
  lock.exec("COMMIT"); lock.close();
  observe(profile, 3, 300, 50, Date.now());
  assert.deepEqual(byAccount(), { ["profile-" + "expired-account"]: 100, unknown: 50 },
    "the thread changed accounts through the expired record, so the 50 is unattributed, never the expired 150");
  observe(work, 4, 400, 100, Date.now());
  assert.equal(byAccount().unknown, 150, "the account change keeps being tracked in order");
});

// 8. Reports never pair a stale total with no pending warning when a drain interleaves.
await scenario("snapshot", async () => {
  const env = { ...process.env };
  const rows = tokens => [{ provider: "claude", account: "profile-snapshot", tokens }];
  // A drain lands during a delayed worker lookup.
  let pending = 1, stored = 10;
  let report = await fetchReport(env, { readPending: () => pending, readRows: () => rows(stored), readGap: () => null,
    readWorkers: async () => { await new Promise(r => setTimeout(r, 30)); pending = 0; stored = 30; return null; } });
  assert.ok(/Recovery pending/.test(report.planLabel) || /^30 /.test(report.planLabel), "stale rows are never shown without the warning");
  // A drain lands while the rows are being read: retry to a consistent snapshot.
  pending = 1; stored = 10;
  report = await fetchReport(env, { readPending: () => pending, readGap: () => null, readRows: () => { const seen = rows(stored); pending = 0; stored = 30; return seen; } });
  assert.match(report.planLabel, /^30 /, "re-read after the drain");
  assert.doesNotMatch(report.planLabel, /Recovery pending/);
  // A drain that keeps interleaving is reported conservatively.
  let flip = 0;
  report = await fetchReport(env, { readPending: () => ++flip % 2, readRows: () => rows(10), readGap: () => null });
  assert.match(report.planLabel, /Recovery pending/);
});

// 9. A long outage: bounded queue, no per-completion backlog scans, explicit overflow, progress after recovery.
await scenario("outage", async home => {
  await claude(agent, 0);
  const lock = holdLock(home);
  const started = Date.now();
  const spool = sqlite(home).replace(/\.sqlite$/, ".pending.jsonl");
  const turns = 1500;
  for (let n = 1; n <= turns; n++) await claude(agent, n);
  assert.ok(Date.now() - started < 12000, "completions during an outage do not each wait on the blocked database or rescan the queue");
  const size = (await stat(spool)).size;
  assert.ok(size <= 128 * 1024, "the queue is bounded, was " + size);
  const queued = ledger.pendingTurns();
  assert.ok(queued > 0 && queued < turns, "some turns queued, the rest overflowed");
  assert.ok(ledger.coverageGap(process.env, Date.now()), "overflow is incomplete coverage, not silence");
  assert.match((await fetchReport(process.env, { readRows: () => [] })).planLabel, /Incomplete coverage/);
  lock.exec("COMMIT"); lock.close();
  // Recovery makes progress in bounded batches.
  let passes = 0;
  while (ledger.pendingTurns() > 0 && passes < 100) { ledger.recoverPending(); passes++; }
  assert.equal(ledger.pendingTurns(), 0);
  assert.ok(passes > 1 && passes <= 20, "a backlog is replayed in bounded batches, not one scan: " + passes);
  assert.equal(total(), (queued + 1) * 10, "every queued turn counted exactly once");
  await claude(agent, turns + 1);
  assert.equal(total(), (queued + 2) * 10, "counting continues after recovery");
});

console.warn = warn;
console.log("PASS hosted usage write recovery through the Paseo completion hook");
process.exit(0);
