// node test-usage-recovery.mjs /path/to/node_modules/@getpaseo/server
// Drives the patched Paseo AgentManager completion hook (the real code path)
// with an exclusive SQLite lock held beyond the ledger's 2s write timeout.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { mkdtemp, readFile, readdir, rm } from "node:fs/promises";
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
});

console.warn = warn;
console.log("PASS hosted usage write recovery through the Paseo completion hook");
process.exit(0);
