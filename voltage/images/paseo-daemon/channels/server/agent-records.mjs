import { readdir, stat } from "node:fs/promises";
import { MAX_READ_BYTES, listRecordDirectory, recordSource } from "./record-source.mjs";
import path from "node:path";
import { MAX_RECORDS } from "./bridge-capacity.mjs";
import { sessionIdOf } from "../shared/threads.mjs";

export class HistoryLimitExceeded extends Error {}

/**
 * What the daemon's agent records in `agentsDir` say, archived ones
 * included: `sessions` holds `provider\0sessionId` keys, `providers` every
 * provider with a record, `total` all record files, and `live` each provider's non-archived record
 * count. `paseo agent ls --json` does not show session ids, so this reads the
 * records directly: the same records the daemon checks before an import.
 */
export async function agentRecords(agentsDir, list = readdir, signal, restoreIds) {
  const sessions = new Set();
  const providers = new Set();
  const live = new Map();
  const files = [];
  const add = file => {
    if (files.length >= MAX_RECORDS) throw new HistoryLimitExceeded(`Paseo history exceeds the automatic scan budget of ${MAX_RECORDS} records`);
    files.push(file);
  };
  let entries = [];
  try { entries = await listRecordDirectory(list, agentsDir, signal); }
  catch (error) {
    signal?.throwIfAborted();
    if (error.code === "ENOENT") return { sessions, providers, live, total: 0 };
    throw new Error("cannot enumerate Paseo agent records");
  }
  for (const entry of entries) {
    signal?.throwIfAborted();
    const full = path.join(agentsDir, entry.name);
    if (entry.isSymbolicLink()) throw new Error("unexpected Paseo agent record link");
    if (entry.isFile() && entry.name.endsWith(".json")) add(full);
    else if (entry.isDirectory()) {
      const nested = await listRecordDirectory(list, full, signal).catch(() => {
        throw new Error("cannot enumerate nested Paseo agent records");
      });
      for (const file of nested) {
        if (file.isDirectory() || file.isSymbolicLink()) throw new Error("unknown Paseo agent record layout");
        if (file.isFile() && file.name.endsWith(".json")) add(path.join(full, file.name));
      }
    }
  }
  for (const file of files) {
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
      // Only the current pass's own imports may leave a listed provider fresh.
      const handles = [sessionIdOf(record.persistence), record.persistence?.nativeHandle];
      const restoreId = restoreIds?.get(provider);
      if (!restoreId || record.labels?.["buzz.restore"] !== restoreId) providers.add(provider);
      if (!record.archivedAt) live.set(provider, (live.get(provider) ?? 0) + 1);
      for (const handle of handles) {
        if (typeof handle === "string") sessions.add(`${provider}\0${handle}`);
      }
    } catch {
      // A missing or partial record can conceal a duplicate or a new provider.
      signal?.throwIfAborted();
      throw new Error("incomplete Paseo history; retry after all records are readable");
    }
  }
  signal?.throwIfAborted();
  return { sessions, providers, live, total: files.length };
}
