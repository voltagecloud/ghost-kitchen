// One writer in the hosted daemon. The plugin only reads aggregate counts.
// Persist event identifiers as digests, never prompts, aliases or credentials.
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { appendFileSync, closeSync, openSync, readFileSync, readSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";

const valid = n => Number.isSafeInteger(n) && n >= 0;
const digest = parts => createHash("sha256").update(JSON.stringify(parts)).digest("hex");
const day = 86400000;
const writeWaitMs = 2000;

function file(env) {
  if (!/^[a-f0-9]{64}$/.test(env.BUZZ_PASEO_OWNER ?? "") || !env.PASEO_HOME) return null;
  return join(env.PASEO_HOME, "usage-" + digest([env.BUZZ_PASEO_OWNER]) + ".sqlite");
}

// A write the database refuses (a long lock, a full disk, a damaged file) is
// kept in an owner-private spool beside the ledger, in arrival order, and
// retried until it lands. The spool holds only digests, a provider name, the
// attributed account id and counts: never prompts, aliases, credentials or
// raw thread ids. Replay is idempotent (the turn key is unique in the
// ledger), keeps each entry's original time and account, and runs in order
// so a Codex thread's counter advances exactly as it did live.
//
// Everything is bounded. The spool never exceeds `maxSpoolBytes`; a completion
// only stats it (no scan), a synchronous catch-up replays at most `syncBatch`
// entries and backs off while the ledger stays blocked, and the background
// timer replays `timerBatch` entries per pass until the backlog is gone. A turn
// that cannot be kept at all (spool full or unwritable) is never silent: it
// marks the affected time as incomplete coverage, which reports show until the
// rolling window has moved past it.
const spoolFile = env => { const path = file(env); return path && path.replace(/\.sqlite$/, ".pending.jsonl"); };
const gapFile = env => { const path = file(env); return path && path.replace(/\.sqlite$/, ".gap.json"); };
const maxSpoolBytes = 128 * 1024;
const syncBatch = 16;
const timerBatch = 100;
const retryTimers = new Map();
const retryDelayMs = attempt => Math.min(60000, 5000 * 2 ** Math.min(attempt, 4));
const warn = message => console.warn("[hosted-usage] " + message);

// Consecutive blocked catch-ups per spool: after the second, completions only
// append (no replay attempt, no database wait) until the backoff has passed.
const blocks = new Map();
const blockedState = spool => { let state = blocks.get(spool); if (!state) blocks.set(spool, state = { count: 0, until: 0 }); return state; };
const noteBlocked = spool => { const state = blockedState(spool); state.count++; state.until = state.count <= 1 ? 0 : Date.now() + Math.min(5000, 250 * 2 ** (state.count - 2)); };
const noteClear = spool => blocks.delete(spool);

// Turns whose measurement could not be kept at all. Persisted when the volume
// allows and always held in memory, so reports surface it immediately.
const gaps = new Map();
function readGapFile(path) {
  try {
    const gap = JSON.parse(readFileSync(path, "utf8"));
    return valid(gap?.from) && valid(gap?.to) && gap.from <= gap.to ? { from: gap.from, to: gap.to } : null;
  } catch { return null; }
}
const joinGaps = parts => {
  const known = parts.filter(Boolean);
  return known.length ? { from: Math.min(...known.map(g => g.from)), to: Math.max(...known.map(g => g.to)) } : null;
};
function markGap(env, at, reason) {
  const path = gapFile(env);
  if (!path) return;
  const before = joinGaps([gaps.get(path), readGapFile(path)]);
  const next = joinGaps([before, { from: at, to: at }]);
  gaps.set(path, next);
  try { writeFileSync(path, JSON.stringify(next), { mode: 0o600 }); } catch { /* memory still reports it */ }
  if (!before || before.to < at - 60000) warn(reason + "; usage coverage is incomplete");
}

/** The span of hosted turns that were lost, while it still affects the rolling 24h report; otherwise null. */
export function coverageGap(env = process.env, now = Date.now()) {
  const path = gapFile(env);
  if (!path) return null;
  const gap = joinGaps([gaps.get(path), readGapFile(path)]);
  return gap && gap.to >= now - day ? gap : null;
}

function readSpool(path) {
  let text;
  try { text = readFileSync(path, "utf8"); } catch (error) {
    if (error.code === "ENOENT") return [];
    throw error;
  }
  return text.split("\n").filter(Boolean).map(line => {
    try {
      const entry = JSON.parse(line);
      const ok = entry && typeof entry.key === "string" && typeof entry.account === "string" &&
        [entry.at, entry.tokens].every(valid) && ["claude", "codex", "gemini", "grok"].includes(entry.provider) &&
        (entry.provider !== "codex" || (typeof entry.counter === "string" && valid(entry.last)));
      return { line, entry: ok ? entry : null };
    } catch { return { line, entry: null }; }
  });
}

function writeSpool(path, lines) {
  if (!lines.length) { rmSync(path, { force: true }); return; }
  const temp = path + "." + process.pid + ".tmp";
  writeFileSync(temp, lines.join("\n") + "\n", { mode: 0o600 });
  renameSync(temp, path);
}

/** Readable entries still waiting to be counted. Unreadable lines are set aside, see `drain`. */
export function pendingTurns(env = process.env) {
  const path = spoolFile(env);
  return path ? readSpool(path).filter(item => item.entry).length : 0;
}

/** O(1): is anything queued? Any doubt counts as yes. */
function hasBacklog(spool) {
  try { return statSync(spool).size > 0; } catch (error) { return error.code !== "ENOENT"; }
}

function endsWithNewline(path, size) {
  const fd = openSync(path, "r");
  try {
    const last = Buffer.alloc(1);
    readSync(fd, last, 0, 1, size - 1);
    return last[0] === 10;
  } finally { closeSync(fd); }
}

/** Append to the spool in O(1). Returns false when the spool is full. */
function enqueue(spool, entry) {
  let size = 0;
  try { size = statSync(spool).size; } catch (error) { if (error.code !== "ENOENT") throw error; }
  // A torn last line (full disk, crash) must not swallow this entry: start it on a fresh line.
  const prefix = size > 0 && !endsWithNewline(spool, size) ? "\n" : "";
  const line = prefix + JSON.stringify(entry) + "\n";
  if (size + Buffer.byteLength(line) > maxSpoolBytes) return false;
  appendFileSync(spool, line, { mode: 0o600 });
  return true;
}

// One transaction per entry. Replays of a landed entry change nothing.
function commit(path, entry, waitMs, clock) {
  const db = new DatabaseSync(path);
  try {
    db.exec(`PRAGMA busy_timeout = ${waitMs}`);
    db.exec(`BEGIN IMMEDIATE;
      CREATE TABLE IF NOT EXISTS turns (id TEXT PRIMARY KEY, at INTEGER, provider TEXT, account TEXT, tokens INTEGER);
      CREATE TABLE IF NOT EXISTS counters (id TEXT PRIMARY KEY, high INTEGER, account TEXT);`);
    db.prepare("DELETE FROM turns WHERE at < ?").run(clock - 2 * day);
    if (db.prepare("SELECT 1 FROM turns WHERE id=?").get(entry.key)) { db.exec("ROLLBACK"); return; }
    // Older than the ledger keeps rows: outside every window, so nothing is counted. A Codex
    // counter still advances, or the next entry would count this expired usage as its own.
    const expired = entry.at < clock - 2 * day;
    let count = entry.tokens;
    let attributed = entry.account;
    if (entry.provider === "codex") {
      // Codex reports a thread total and the last request (which includes
      // cached input). A thread this daemon started (fresh) holds only this
      // daemon's usage, so its first observation counts the whole total, even
      // when the turn made several requests. Any other first observation may
      // resume an older conversation, so it counts only the last request.
      const prior = db.prepare("SELECT high, account FROM counters WHERE id=?").get(entry.counter);
      if (prior && entry.tokens <= prior.high) { db.exec("ROLLBACK"); return; }
      count = prior ? entry.tokens - prior.high : entry.fresh === true ? entry.tokens : entry.last;
      if (prior && prior.account !== entry.account) attributed = "unknown";
      db.prepare("INSERT OR REPLACE INTO counters VALUES(?,?,?)").run(entry.counter, entry.tokens, entry.account);
    }
    if (!expired) db.prepare("INSERT INTO turns VALUES(?,?,?,?,?)").run(entry.key, entry.at, entry.provider, attributed, count);
    db.exec("COMMIT");
  } finally {
    db.close();
  }
}

/**
 * Replay up to `batch` spool entries in order; stops at the first entry that
 * still cannot be written so later entries never overtake it. `remaining` is
 * how many readable entries are still queued, `progressed` whether any line left the spool.
 */
function drain(env, clock, waitMs, batch = timerBatch) {
  const path = file(env);
  const spool = spoolFile(env);
  if (!path || !spool) return { remaining: 0, progressed: false };
  const items = readSpool(spool);
  if (!items.length) return { remaining: 0, progressed: false };
  const finished = new Set();
  const bad = [];
  let tried = 0;
  for (const item of items) {
    if (tried >= batch) break;
    tried++;
    if (!item.entry) { bad.push(item.line); finished.add(item.line); continue; }
    try { commit(path, item.entry, waitMs, clock); finished.add(item.line); } catch { break; }
  }
  // A line this process did not finish stays. Re-read just before rewriting so a
  // line appended meanwhile (by an overlapping daemon) is kept, not replaced.
  if (finished.size) {
    // Unreadable lines are kept apart for inspection; they are not retried and not reported as pending.
    // Their turns are lost, so reports say the coverage is incomplete.
    if (bad.length) {
      markGap(env, clock, "an unreadable queued measurement was set aside");
      const rejected = spool.replace(/\.pending\.jsonl$/, ".rejected.jsonl");
      try {
        let size = 0;
        try { size = statSync(rejected).size; } catch { /* none yet */ }
        if (size < maxSpoolBytes) appendFileSync(rejected, bad.join("\n") + "\n", { mode: 0o600 });
      } catch { /* inspection copy only */ }
    }
    const seen = new Set();
    writeSpool(spool, readSpool(spool).map(item => item.line).filter(line => {
      if (!finished.has(line) || seen.has(line)) return true;
      seen.add(line);
      return false;
    }));
  }
  const remaining = items.filter(item => item.entry && !finished.has(item.line)).length;
  return { remaining, progressed: finished.size > 0 };
}

function scheduleRecovery(env, attempt = 0, delayMs = retryDelayMs(attempt)) {
  const spool = spoolFile(env);
  if (!spool || retryTimers.has(spool)) return;
  const timer = setTimeout(() => {
    retryTimers.delete(spool);
    try {
      const { remaining, progressed } = drain(env, Date.now(), 250);
      if (remaining > 0) {
        // Progress keeps going at once, batch after batch. A blocked ledger backs off.
        if (progressed) { noteClear(spool); scheduleRecovery(env, 0, 250); } else scheduleRecovery(env, attempt + 1);
      } else noteClear(spool);
    } catch { scheduleRecovery(env, attempt + 1); }
  }, delayMs);
  timer.unref?.();
  retryTimers.set(spool, timer);
}

/** At daemon start: count anything a previous process could not write. */
export function recoverPending(env = process.env, clock = Date.now()) {
  try {
    const spool = spoolFile(env);
    if (!spool || !hasBacklog(spool)) return;
    const { remaining, progressed } = drain(env, clock, 250);
    if (remaining > 0) scheduleRecovery(env, 0, progressed ? 250 : undefined);
  } catch { scheduleRecovery(env); }
}

export function recordTurn(agent, turn, measurement, env = process.env, now = Date.now()) {
  if (!measurement || !turn || !agent.id) return;
  const { provider, tokens, session, result, last, fresh } = measurement;
  const work = /^wa-[a-z2-7]{26}$/.test(agent.provider);
  if (!work && agent.provider !== provider) return;
  if (!["claude", "codex", "gemini", "grok"].includes(provider) || !valid(tokens)) return;
  if ((provider === "gemini" || provider === "grok") && !work) return;
  if (provider === "codex" && (!session || !valid(last) || last > tokens)) return;
  const path = file(env);
  if (!path) return;
  // A provider's own result id is unique. Otherwise a turn id alone can be reused (after a
  // restart or by a provider that numbers turns per process), so the observation's own
  // identity joins it: replays repeat all of it, a new turn changes the total or tokens.
  const key = digest([provider, result || [agent.id, turn, session ?? null, tokens]]);
  const account = work ? agent.provider : "profile-" + env.BUZZ_USAGE_EPOCH;
  const entry = { key, at: now, provider, account, tokens };
  if (provider === "codex") Object.assign(entry, { counter: digest([provider, session]), last, fresh: fresh === true });
  const spool = spoolFile(env);
  let backedOff = false;
  try {
    // Older entries first. While any wait, a new turn queues behind them. The
    // check is a stat, the catch-up is short and bounded, and a blocked ledger
    // is not retried on every completion.
    if (hasBacklog(spool)) {
      if (Date.now() < blockedState(spool).until) { backedOff = true; throw new Error("older usage is still pending"); }
      const { remaining } = drain(env, Math.max(now, Date.now()), 100, syncBatch);
      if (remaining > 0) throw new Error("older usage is still pending");
    }
    commit(path, entry, writeWaitMs, now);
    noteClear(spool);
    return;
  } catch (error) {
    if (!backedOff) noteBlocked(spool);
    // Keep the measurement. If even that fails, say the coverage is incomplete and let the caller log it.
    let queued;
    try { queued = enqueue(spool, entry); } catch (queueError) {
      markGap(env, now, "a token measurement could not be written or queued");
      throw queueError;
    }
    if (!queued) { markGap(env, now, "the usage recovery queue is full"); scheduleRecovery(env); return; }
    warn("a token measurement could not be written and was queued for recovery");
    scheduleRecovery(env);
  }
}

// `waitMs` is short: a writer's commit is brief, and callers retry a busy read.
export function recorded(env, now, waitMs = 100) {
  const path = file(env);
  if (!path) return [];
  const db = new DatabaseSync(path, { readOnly: true });
  try {
    db.exec(`PRAGMA busy_timeout = ${Math.max(0, Math.trunc(waitMs))}`);
    return db.prepare(`SELECT provider, account, sum(tokens) AS tokens FROM turns
      WHERE at BETWEEN ? AND ? GROUP BY provider, account`).all(now - day, now);
  } finally { db.close(); }
}
