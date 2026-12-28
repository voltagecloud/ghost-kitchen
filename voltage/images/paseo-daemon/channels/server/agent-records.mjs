import { randomUUID } from "node:crypto";
import { watch } from "node:fs";
import { chmod, opendir, readdir, rm, stat } from "node:fs/promises";
import { DatabaseSync } from "node:sqlite";
import { setImmediate } from "node:timers/promises";
import { MAX_READ_BYTES, listRecordDirectory, recordSource } from "./record-source.mjs";
import path from "node:path";
import { sessionIdOf } from "../shared/threads.mjs";

const isRecordEntry = entry => entry.isDirectory() || entry.name.endsWith(".json");

// Stream stock flat and one-level layouts. A concurrent add/remove can
// invalidate a negative answer, even when every individual file parsed. Only
// names are compared: a record atomically rewritten in place is not a change.
// The names are held on disk, and compared by streaming the directory again.
async function* files(dir, list, signal, index, onDirectory, nested = false) {
  let entries;
  const streamed = list === readdir;
  try {
    onDirectory(dir);
    entries = streamed ? await opendir(dir) : await listRecordDirectory(list, dir, signal);
  } catch (error) {
    signal?.throwIfAborted();
    if (!nested && error.code === "ENOENT") return;
    throw new Error(nested ? "cannot enumerate nested Paseo agent records" : "cannot enumerate Paseo agent records");
  }
  let count = 0;
  for await (const entry of entries) {
    signal?.throwIfAborted();
    const full = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) throw new Error("unexpected Paseo agent record link");
    if (streamed && isRecordEntry(entry)) {
      index.listed(full);
      count++;
    }
    if (entry.isFile() && entry.name.endsWith(".json")) yield full;
    if (entry.isDirectory()) {
      if (nested) throw new Error("unknown Paseo agent record layout");
      yield* files(full, list, signal, index, onDirectory, true);
    }
  }
  if (streamed) {
    for await (const entry of await opendir(dir)) {
      signal?.throwIfAborted();
      if (!isRecordEntry(entry)) continue;
      if (!index.wasListed(path.join(dir, entry.name))) throw new Error("Paseo history changed. Try again.");
      count--;
    }
    if (count !== 0) throw new Error("Paseo history changed. Try again.");
  }
}

// Parsed records live on disk beside the record directory, never in memory. A
// census cut off by its deadline resumes as a "round": rows verified earlier in
// it are reused without a stat unless the directory watcher reported them since.
// A completed census ends its round, so the next one stats every file again.
const rounds = new Map();
const ROUND_MS = 10 * 60_000;
const MAX_DIRTY = 4_096;

function endRound(agentsDir) {
  for (const watcher of rounds.get(agentsDir)?.watchers.values() ?? []) watcher.close();
  rounds.delete(agentsDir);
}

function currentRound(agentsDir) {
  const round = rounds.get(agentsDir);
  if (round && round.until > Date.now() && round.dirty.size <= MAX_DIRTY) return round;
  endRound(agentsDir);
  const next = { id: randomUUID(), until: Date.now() + ROUND_MS, seq: 0, dirty: new Map(), watchers: new Map() };
  rounds.set(agentsDir, next);
  return next;
}

/** Watch before reading a directory. Without a watcher its rows are never reused. */
function watchDirectory(agentsDir, round, dir) {
  // A concurrent census may have ended this round; watch nothing for it.
  if (rounds.get(agentsDir) !== round || round.watchers.has(dir)) return;
  const lost = () => { if (rounds.get(agentsDir) === round) endRound(agentsDir); };
  try {
    const watcher = watch(dir, { persistent: false }, (_event, name) => {
      if (!name) return lost();
      round.dirty.set(path.join(dir, String(name)), ++round.seq);
      if (round.dirty.size > MAX_DIRTY) lost();
    });
    watcher.on("error", lost);
    round.watchers.set(dir, watcher);
  } catch { /* Stat this directory's files on every call instead. */ }
}

const SCHEMA = `CREATE TABLE IF NOT EXISTS records (
  file TEXT PRIMARY KEY, stamp TEXT NOT NULL, facts TEXT NOT NULL, round TEXT NOT NULL, seq INTEGER NOT NULL, scan TEXT NOT NULL
)`;

/** The index is only a cache: one that cannot be read is rebuilt. */
async function openIndex(agentsDir) {
  const file = path.join(path.dirname(agentsDir), `.${path.basename(agentsDir)}-census.sqlite`);
  let db;
  for (let attempt = 0; ; attempt++) {
    try {
      db = new DatabaseSync(file);
      db.exec("PRAGMA busy_timeout = 1000; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL");
      db.exec(SCHEMA);
      db.exec("CREATE TEMP TABLE listed (file TEXT PRIMARY KEY)");
      await chmod(file, 0o600);
      break;
    } catch (error) {
      db?.close();
      // SQLITE_CORRUPT and SQLITE_NOTADB; a busy or full disk is not damage.
      if (attempt || ![11, 26].includes(error.errcode)) throw new Error("Paseo record index unavailable");
      await rm(file, { force: true });
    }
  }
  const get = db.prepare("SELECT stamp, facts, round, seq FROM records WHERE file = ?");
  const put = db.prepare("INSERT OR REPLACE INTO records VALUES (?, ?, ?, ?, ?, ?)");
  const mark = db.prepare("UPDATE records SET scan = ? WHERE file = ?");
  const list = db.prepare("INSERT OR IGNORE INTO listed VALUES (?)");
  const has = db.prepare("SELECT 1 FROM listed WHERE file = ?");
  const scan = randomUUID();
  return {
    get: file => get.get(file),
    put: rows => {
      db.exec("BEGIN IMMEDIATE");
      try {
        for (const { file, facts, round, seq } of rows) put.run(file, facts.stamp, JSON.stringify(facts), round, seq, scan);
        db.exec("COMMIT");
      } catch (error) {
        db.exec("ROLLBACK");
        throw error;
      }
    },
    keep: file => mark.run(scan, file),
    listed: file => list.run(file),
    wasListed: file => Boolean(has.get(file)),
    // Deleted records leave rows behind; drop them after a completed census.
    prune: () => db.prepare("DELETE FROM records WHERE scan <> ?").run(scan),
    close: () => db.close(),
  };
}

const CONCURRENCY = 16;
// Stats and reads cannot all be cancelled. Don't let retries pile up behind them.
const MAX_PENDING_RECORDS = 4 * CONCURRENCY;
let pendingRecords = 0;
// A rewrite within the filesystem's timestamp granularity can keep its stamp.
const SETTLED_MS = 50;
const io = { stat: file => stat(file, { bigint: true }), source: recordSource };

async function recordFacts(file, cached, signal, { stat, source }) {
  const info = await stat(file);
  signal?.throwIfAborted();
  const stamp = `${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;
  const settled = Date.now() - Number(info.ctimeMs) >= SETTLED_MS;
  if (cached?.stamp === stamp) return { facts: JSON.parse(cached.facts), settled };
  if (info.size > MAX_READ_BYTES) throw new Error("oversized record");
  const text = await source(file, signal);
  signal?.throwIfAborted();
  if (text === null) throw new Error("oversized record");
  const record = JSON.parse(text);
  const provider = record?.persistence?.provider ?? record?.provider;
  if (typeof provider !== "string" || !provider) throw new Error("missing provider");
  const facts = {
    stamp, provider,
    handles: [sessionIdOf(record.persistence), record.persistence?.nativeHandle].filter(handle => typeof handle === "string"),
    restore: record.labels?.["buzz.restore"],
    archived: Boolean(record.archivedAt),
  };
  return { facts, settled };
}

/**
 * What the daemon's agent records in `agentsDir` say, archived ones
 * included: `sessions` holds `provider\0sessionId` keys, `providers` every
 * provider with a record, `total` all record files, and `live` each provider's non-archived record
 * count. `paseo agent ls --json` does not show session ids, so this reads the
 * records directly: the same records the daemon checks before an import.
 * Automatic callers select only configured providers, queued ids and pending
 * reservations. Every other file still has to be readable.
 */
export async function agentRecords(agentsDir, list = readdir, signal, restoreIds, select, reader = io) {
  const sessions = new Set();
  const providers = new Set();
  const live = new Map();
  let total = 0, batch = [];
  const add = facts => {
    const { provider } = facts;
    const interested = !select || select.providers.has(provider);
    if (!interested && !select.pending) return;
    // Only the current pass's own imports may leave a listed provider fresh.
    const restoreId = restoreIds?.get(provider);
    if (interested && (!restoreId || facts.restore !== restoreId)) providers.add(provider);
    if (!facts.archived && interested) live.set(provider, (live.get(provider) ?? 0) + 1);
    for (const handle of facts.handles) {
      const key = `${provider}\0${handle}`;
      if (!select || select.sessions.has(key) || select.pending?.(key)) sessions.add(key);
    }
  };
  signal?.throwIfAborted();
  try { await stat(agentsDir); }
  catch (error) {
    // Nothing to index. Enumeration below reports any other failure.
    if (error.code === "ENOENT" && list === readdir) return { sessions, providers, live, total };
  }
  const index = await openIndex(agentsDir);
  try {
    const round = currentRound(agentsDir);
    // Deliver watcher events queued while no census was running.
    await setImmediate();
    await setImmediate();
    const drain = async () => {
      signal?.throwIfAborted();
      if (pendingRecords + batch.length > MAX_PENDING_RECORDS) throw new Error("Paseo record reads still pending");
      const results = await Promise.allSettled(batch.map(async ({ file, cached }) => {
        const seq = round.seq;
        pendingRecords++;
        try { return { file, seq, ...await recordFacts(file, cached, signal, reader) }; }
        finally { pendingRecords--; }
      }));
      batch = [];
      // Keep what finished, even when the deadline passed meanwhile.
      index.put(results.filter(result => result.status === "fulfilled" && result.value.settled).map(({ value }) => ({
        file: value.file, facts: value.facts, seq: value.seq,
        round: round.watchers.has(path.dirname(value.file)) ? round.id : "",
      })));
      signal?.throwIfAborted();
      // A missing or partial record can conceal a duplicate or a new provider.
      if (results.some(result => result.status === "rejected")) {
        throw new Error("incomplete Paseo history; retry after all records are readable");
      }
      for (const result of results) add(result.value.facts);
    };
    const onDirectory = dir => watchDirectory(agentsDir, round, dir);
    for await (const file of files(agentsDir, list, signal, index, onDirectory)) {
      total++;
      const cached = index.get(file);
      if (cached?.round === round.id && cached.seq >= (round.dirty.get(file) ?? 0) && rounds.get(agentsDir) === round) {
        index.keep(file);
        add(JSON.parse(cached.facts));
        // Reused rows do not await, so let the deadline and watcher run.
        if (total % 256 === 0) await setImmediate();
        continue;
      }
      batch.push({ file, cached });
      if (batch.length === CONCURRENCY) await drain();
    }
    await drain();
    index.prune();
    if (rounds.get(agentsDir) === round) endRound(agentsDir);
    return { sessions, providers, live, total };
  } finally {
    index.close();
  }
}
