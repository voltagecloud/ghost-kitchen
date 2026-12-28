import { opendir, readdir, stat } from "node:fs/promises";
import { MAX_READ_BYTES, listRecordDirectory, recordSource } from "./record-source.mjs";
import path from "node:path";
import { sessionIdOf } from "../shared/threads.mjs";

const isRecordEntry = entry => entry.isDirectory() || entry.name.endsWith(".json");

// Stream stock flat and one-level layouts. A concurrent add/remove can
// invalidate a negative answer, even when every individual file parsed. Only
// names are compared: a record atomically rewritten in place is not a change.
async function* files(dir, list, signal, nested = false) {
  let entries, names;
  try {
    if (list === readdir) {
      entries = await opendir(dir);
      names = new Set();
    } else entries = await listRecordDirectory(list, dir, signal);
  } catch (error) {
    signal?.throwIfAborted();
    if (!nested && !names && error.code === "ENOENT") return;
    throw new Error(nested ? "cannot enumerate nested Paseo agent records" : "cannot enumerate Paseo agent records");
  }
  for await (const entry of entries) {
    signal?.throwIfAborted();
    const full = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) throw new Error("unexpected Paseo agent record link");
    if (names && isRecordEntry(entry)) names.add(entry.name);
    if (entry.isFile() && entry.name.endsWith(".json")) yield full;
    if (entry.isDirectory()) {
      if (nested) throw new Error("unknown Paseo agent record layout");
      yield* files(full, list, signal, true);
    }
  }
  if (names) {
    const after = (await readdir(dir, { withFileTypes: true })).filter(isRecordEntry);
    signal?.throwIfAborted();
    if (after.length !== names.size || !after.every(entry => names.has(entry.name))) {
      throw new Error("Paseo history changed. Try again.");
    }
  }
}

// Parsed records by directory and file, kept across calls. A scan cut off by its
// deadline therefore resumes: the next one only stats what it already parsed.
const censuses = new Map();
const CONCURRENCY = 16;
// Stats and reads cannot all be cancelled. Don't let retries pile up behind them.
const MAX_PENDING_RECORDS = 4 * CONCURRENCY;
let pendingRecords = 0;
// A rewrite within the filesystem's timestamp granularity can keep its stamp.
const SETTLED_MS = 50;
const io = { stat: file => stat(file, { bigint: true }), source: recordSource };

async function recordFacts(file, cache, signal, { stat, source }) {
  const info = await stat(file);
  signal?.throwIfAborted();
  const stamp = `${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`;
  const cached = cache.get(file);
  if (cached?.stamp === stamp) return cached;
  cache.delete(file);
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
  if (Date.now() - Number(info.ctimeMs) >= SETTLED_MS) cache.set(file, facts);
  return facts;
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
  const seen = new Set();
  const cache = censuses.get(agentsDir) ?? new Map();
  censuses.set(agentsDir, cache);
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
  const drain = async () => {
    signal?.throwIfAborted();
    if (pendingRecords + batch.length > MAX_PENDING_RECORDS) throw new Error("Paseo record reads still pending");
    const results = await Promise.allSettled(batch.map(async file => {
      pendingRecords++;
      try { return await recordFacts(file, cache, signal, reader); }
      finally { pendingRecords--; }
    }));
    batch = [];
    signal?.throwIfAborted();
    // A missing or partial record can conceal a duplicate or a new provider.
    if (results.some(result => result.status === "rejected")) {
      throw new Error("incomplete Paseo history; retry after all records are readable");
    }
    for (const result of results) add(result.value);
  };
  for await (const file of files(agentsDir, list, signal)) {
    total++;
    seen.add(file);
    batch.push(file);
    if (batch.length === CONCURRENCY) await drain();
  }
  await drain();
  for (const file of cache.keys()) if (!seen.has(file)) cache.delete(file);
  return { sessions, providers, live, total };
}
