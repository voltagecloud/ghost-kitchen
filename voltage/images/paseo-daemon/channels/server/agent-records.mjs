import { opendir, readdir, stat } from "node:fs/promises";
import { MAX_READ_BYTES, listRecordDirectory, recordSource } from "./record-source.mjs";
import path from "node:path";
import { sessionIdOf } from "../shared/threads.mjs";

// Stream stock flat and one-level layouts. A concurrent add/remove can
// invalidate a negative answer, even when every individual file parsed.
async function* files(dir, list, signal, nested = false) {
  let entries, before;
  try {
    if (list === readdir) {
      before = await stat(dir);
      entries = await opendir(dir);
    } else entries = await listRecordDirectory(list, dir, signal);
  } catch (error) {
    signal?.throwIfAborted();
    if (!nested && !before && error.code === "ENOENT") return;
    throw new Error(nested ? "cannot enumerate nested Paseo agent records" : "cannot enumerate Paseo agent records");
  }
  for await (const entry of entries) {
    signal?.throwIfAborted();
    const full = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) throw new Error("unexpected Paseo agent record link");
    if (entry.isFile() && entry.name.endsWith(".json")) yield full;
    if (entry.isDirectory()) {
      if (nested) throw new Error("unknown Paseo agent record layout");
      yield* files(full, list, signal, true);
    }
  }
  if (before) {
    const after = await stat(dir);
    if (before.ino !== after.ino || before.ctimeMs !== after.ctimeMs) throw new Error("Paseo history changed. Try again.");
  }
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
export async function agentRecords(agentsDir, list = readdir, signal, restoreIds, select) {
  const sessions = new Set();
  const providers = new Set();
  const live = new Map();
  let total = 0;
  for await (const file of files(agentsDir, list, signal)) {
    total++;
    signal?.throwIfAborted();
    try {
      const { size } = await stat(file);
      signal?.throwIfAborted();
      if (size > MAX_READ_BYTES) throw new Error("oversized record");
      const source = await recordSource(file, signal);
      signal?.throwIfAborted();
      if (source === null) throw new Error("oversized record");
      const record = JSON.parse(source);
      const provider = record?.persistence?.provider ?? record?.provider;
      if (typeof provider !== "string" || !provider) throw new Error("missing provider");
      const interested = !select || select.providers.has(provider);
      if (!interested && !select.pending) continue;
      // Only the current pass's own imports may leave a listed provider fresh.
      const handles = [sessionIdOf(record.persistence), record.persistence?.nativeHandle];
      const restoreId = restoreIds?.get(provider);
      if (interested && (!restoreId || record.labels?.["buzz.restore"] !== restoreId)) providers.add(provider);
      if (!record.archivedAt && interested) live.set(provider, (live.get(provider) ?? 0) + 1);
      for (const handle of handles) {
        if (typeof handle !== "string") continue;
        const key = `${provider}\0${handle}`;
        if (!select || select.sessions.has(key) || select.pending?.(key)) sessions.add(key);
      }
    } catch {
      // A missing or partial record can conceal a duplicate or a new provider.
      signal?.throwIfAborted();
      throw new Error("incomplete Paseo history; retry after all records are readable");
    }
  }
  signal?.throwIfAborted();
  return { sessions, providers, live, total };
}
