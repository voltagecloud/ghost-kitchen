// One writer in the hosted daemon. The plugin only reads aggregate counts.
// Persist event identifiers as digests, never prompts, aliases or credentials.
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { appendFileSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";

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
const spoolFile = env => { const path = file(env); return path && path.replace(/\.sqlite$/, ".pending.jsonl"); };
const retryTimers = new Map();
const retryDelayMs = attempt => Math.min(60000, 5000 * 2 ** Math.min(attempt, 4));
const warn = message => console.warn("[hosted-usage] " + message);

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
        [entry.at, entry.tokens].every(valid) && ["claude", "codex", "gemini"].includes(entry.provider) &&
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

/** Readable entries still waiting to be counted. Unreadable lines are set aside, see `quarantine`. */
export function pendingTurns(env = process.env) {
  const path = spoolFile(env);
  return path ? readSpool(path).filter(item => item.entry).length : 0;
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
    db.prepare("INSERT INTO turns VALUES(?,?,?,?,?)").run(entry.key, entry.at, entry.provider, attributed, count);
    db.exec("COMMIT");
  } finally {
    db.close();
  }
}

/**
 * Replay the spool in order; stops at the first entry that still cannot be
 * written so later entries never overtake it. Returns how many readable entries remain blocked.
 */
function drain(env, clock, waitMs) {
  const path = file(env);
  const spool = spoolFile(env);
  if (!path || !spool) return 0;
  const items = readSpool(spool);
  if (!items.length) return 0;
  const finished = new Set();
  const bad = [];
  let failure = null;
  for (const item of items) {
    if (!item.entry) { bad.push(item.line); finished.add(item.line); continue; }
    // Older than the ledger keeps rows: outside every window, nothing to count.
    if (item.entry.at < clock - 2 * day) { finished.add(item.line); continue; }
    try { commit(path, item.entry, waitMs, clock); finished.add(item.line); } catch (error) { failure = error; break; }
  }
  // A line this process did not finish stays. Re-read just before rewriting so a
  // line appended meanwhile (by an overlapping daemon) is kept, not replaced.
  if (finished.size) {
    // Unreadable lines are kept apart for inspection; they are not retried and not reported as pending.
    if (bad.length) appendFileSync(spool.replace(/\.pending\.jsonl$/, ".rejected.jsonl"), bad.join("\n") + "\n", { mode: 0o600 });
    const seen = new Set();
    writeSpool(spool, readSpool(spool).map(item => item.line).filter(line => {
      if (!finished.has(line) || seen.has(line)) return true;
      seen.add(line);
      return false;
    }));
  }
  return failure ? items.filter(item => item.entry && !finished.has(item.line)).length : 0;
}

function scheduleRecovery(env, attempt = 0) {
  const spool = spoolFile(env);
  if (!spool || retryTimers.has(spool)) return;
  const timer = setTimeout(() => {
    retryTimers.delete(spool);
    try {
      const remaining = drain(env, Date.now(), 250);
      if (remaining > 0) scheduleRecovery(env, attempt + 1);
    } catch { scheduleRecovery(env, attempt + 1); }
  }, retryDelayMs(attempt));
  timer.unref?.();
  retryTimers.set(spool, timer);
}

/** At daemon start: count anything a previous process could not write. */
export function recoverPending(env = process.env, clock = Date.now()) {
  try {
    if (pendingTurns(env) > 0 && drain(env, clock, 250) > 0) scheduleRecovery(env);
  } catch { scheduleRecovery(env); }
}

export function recordTurn(agent, turn, measurement, env = process.env, now = Date.now()) {
  if (!measurement || !turn || !agent.id) return;
  const { provider, tokens, session, result, last, fresh } = measurement;
  const work = /^wa-[a-z2-7]{26}$/.test(agent.provider);
  if (!work && agent.provider !== provider) return;
  if (!["claude", "codex", "gemini"].includes(provider) || !valid(tokens)) return;
  if (provider === "gemini" && !work) return;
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
  let waiting = 0;
  try { waiting = pendingTurns(env); } catch { waiting = 1; }
  try {
    // Older entries first. While one is stuck, a new turn queues behind it
    // after one short attempt instead of blocking the daemon for the full wait.
    if (waiting > 0 && drain(env, Math.max(now, Date.now()), 100) > 0) throw new Error("older usage is still pending");
    commit(path, entry, writeWaitMs, now);
    return;
  } catch (error) {
    // Keep the measurement. If even that fails the caller logs it.
    // A torn last line (full disk, crash) must not swallow this entry: start it on a fresh line.
    let torn = false;
    try { torn = !readFileSync(spool, "utf8").endsWith("\n") && statSync(spool).size > 0; } catch { /* no spool yet */ }
    appendFileSync(spool, (torn ? "\n" : "") + JSON.stringify(entry) + "\n", { mode: 0o600 });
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
