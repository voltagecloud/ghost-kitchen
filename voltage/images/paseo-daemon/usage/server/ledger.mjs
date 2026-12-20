// One writer in the hosted daemon. The plugin only reads aggregate counts.
// Persist event identifiers as digests, never prompts, aliases or credentials.
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

const valid = n => Number.isSafeInteger(n) && n >= 0;
const digest = parts => createHash("sha256").update(JSON.stringify(parts)).digest("hex");
const day = 86400000;

function file(env) {
  if (!/^[a-f0-9]{64}$/.test(env.BUZZ_PASEO_OWNER ?? "") || !env.PASEO_HOME) return null;
  return join(env.PASEO_HOME, "usage-" + digest([env.BUZZ_PASEO_OWNER]) + ".sqlite");
}

export function recordTurn(agent, turn, measurement, env = process.env, now = Date.now()) {
  if (!measurement || !turn || !agent.id) return;
  const { provider, tokens, session, result, last } = measurement;
  const work = /^wa-[a-z2-7]{26}$/.test(agent.provider);
  if (!work && agent.provider !== provider) return;
  if (!["claude", "codex", "gemini"].includes(provider) || !valid(tokens)) return;
  if (provider === "gemini" && !work) return;
  if (provider === "codex" && (!session || !valid(last) || last > tokens)) return;
  const path = file(env);
  if (!path) return;
  const key = digest([provider, result || [agent.id, turn]]);
  const account = work ? agent.provider : "profile-" + env.BUZZ_USAGE_EPOCH;
  const db = new DatabaseSync(path);
  try {
    db.exec(`BEGIN IMMEDIATE;
      CREATE TABLE IF NOT EXISTS turns (id TEXT PRIMARY KEY, at INTEGER, provider TEXT, account TEXT, tokens INTEGER);
      CREATE TABLE IF NOT EXISTS counters (id TEXT PRIMARY KEY, high INTEGER, account TEXT);`);
    db.prepare("DELETE FROM turns WHERE at < ?").run(now - 2 * day);
    if (db.prepare("SELECT 1 FROM turns WHERE id=?").get(key)) return;
    let count = tokens;
    let attributed = account;
    if (provider === "codex") {
      // Codex reports a thread total and the last request (which includes
      // cached input). First observation may resume an older conversation.
      const id = digest([provider, session]);
      const prior = db.prepare("SELECT high, account FROM counters WHERE id=?").get(id);
      if (prior && tokens <= prior.high) return;
      count = prior ? tokens - prior.high : last;
      if (prior && prior.account !== account) attributed = "unknown";
      db.prepare("INSERT OR REPLACE INTO counters VALUES(?,?,?)").run(id, tokens, account);
    }
    db.prepare("INSERT INTO turns VALUES(?,?,?,?,?)").run(key, now, provider, attributed, count);
    db.exec("COMMIT");
  } finally {
    db.close();
  }
}

export function recorded(env, now) {
  const path = file(env);
  if (!path) return [];
  const db = new DatabaseSync(path, { readOnly: true });
  try {
    return db.prepare(`SELECT provider, account, sum(tokens) AS tokens FROM turns
      WHERE at BETWEEN ? AND ? GROUP BY provider, account`).all(now - day, now);
  } finally { db.close(); }
}
