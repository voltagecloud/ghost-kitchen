// Paseo has no API to find an agent by its provider session. Its own import
// guard looks only for unarchived records and revives an archived one without
// asking which thread it last served. So before an import, the records on disk
// that name this thread's handles are checked here. Nothing is persisted: the
// facts are cached in memory and a file is read again only after it changes.
import { readdir, stat } from "node:fs/promises";
import path from "node:path";
import { boundedRead } from "./bridge-capacity.mjs";
import { listRecordDirectory, recordSource } from "./record-source.mjs";
import { storedThread } from "../shared/handoffs.mjs";
import { sessionIdOf } from "../shared/threads.mjs";

// Below the default listener bound of the shared stop signal.
const READERS = 8;
const PASSES = 3;

const unreadable = (file) => new Error(`could not read Paseo agent record ${path.basename(file)}; retry to open this thread`);

/** The part of a stored record that `paseo.agents` would answer for it. */
function agentOf(record) {
  const { id, provider, cwd, archivedAt, labels, metadata, background, persistence } = record;
  const plugin = persistence?.metadata?.pluginProviderPersistence;
  return {
    id, provider, cwd, archivedAt: archivedAt ?? null, labels: labels ?? {}, metadata: metadata ?? {}, background,
    persistence: persistence && {
      provider: persistence.provider, sessionId: persistence.sessionId, nativeHandle: persistence.nativeHandle,
      ...(plugin && { metadata: { pluginProviderPersistence: plugin } }),
    },
  };
}

/**
 * `find(sessions, thread)` returns the agents whose current handle is one of
 * `sessions`, or whose recorded thread is `thread`. It reads records as they
 * are after the call, and throws when a record that may match cannot be read.
 * A pass outlives a caller's deadline, so a retry continues where it stopped.
 */
export function createSessionRecords(agentsDir, { list = readdir, signal } = {}) {
  const cache = new Map();
  let running = null, queued = null;

  const listFiles = async () => {
    const entries = (dir) => boundedRead(() => listRecordDirectory(list, dir, signal), 10_000, signal);
    let top;
    try { top = await entries(agentsDir); }
    catch (error) {
      if (error.code === "ENOENT") return [];
      throw new Error("cannot list Paseo agent records; retry to open this thread");
    }
    const files = [];
    const add = (dir, entry) => {
      if (entry.isFile() && entry.name.endsWith(".json")) files.push(path.join(dir, entry.name));
    };
    for (const entry of top) {
      if (!entry.isDirectory()) { add(agentsDir, entry); continue; }
      const dir = path.join(agentsDir, entry.name);
      const nested = await entries(dir).catch((error) => {
        if (error.code === "ENOENT") return [];
        throw new Error("cannot list Paseo agent records; retry to open this thread");
      });
      for (const file of nested) add(dir, file);
    }
    return files;
  };

  const load = async (file) => {
    const { ino, size, mtimeMs, ctimeMs } = await stat(file);
    const stamp = `${ino}:${size}:${mtimeMs}:${ctimeMs}`;
    const cached = cache.get(file);
    if (cached?.stamp === stamp) return cached;
    const source = await recordSource(file, signal);
    if (source === null) throw unreadable(file);
    try {
      const entry = { stamp, agent: agentOf(JSON.parse(source)) };
      cache.set(file, entry);
      return entry;
    } catch {
      // Paseo does not load an invalid record. It matters only if it names a handle.
      cache.delete(file);
      return { file, source };
    }
  };

  const scan = async () => {
    for (let attempt = 1; ; attempt++) {
      const files = await listFiles();
      const loaded = [];
      let next = 0, moved = false, failed = null;
      await Promise.all(Array.from({ length: READERS }, async () => {
        while (next < files.length && !failed) {
          const file = files[next++];
          try { loaded.push(await boundedRead(() => load(file), 10_000, signal)); }
          catch (error) {
            if (error?.code === "ENOENT") moved = true;
            else failed = unreadable(file);
          }
        }
      }));
      signal?.throwIfAborted();
      if (failed) throw failed;
      // A record that vanished may have moved to a directory already listed.
      if (moved) {
        if (attempt < PASSES) continue;
        throw new Error("Paseo agent records keep changing; retry to open this thread");
      }
      const present = new Set(files);
      for (const file of cache.keys()) if (!present.has(file)) cache.delete(file);
      return loaded;
    }
  };

  /** A pass that starts after this call; callers waiting for one share it. */
  const fresh = () => {
    if (!running) return (running = scan().finally(() => { running = null; }));
    return (queued ??= running.catch(() => {}).then(() => { queued = null; return fresh(); }));
  };

  return async function find(sessions, thread) {
    const found = [];
    for (const { agent, source, file } of await fresh()) {
      if (!agent) {
        if (sessions.some((id) => source.includes(id))) throw Object.assign(unreadable(file), { thisThread: true });
        continue;
      }
      const handles = [sessionIdOf(agent.persistence), agent.persistence?.nativeHandle];
      if (handles.some((id) => sessions.includes(id)) || storedThread(agent) === thread) found.push(agent);
    }
    return found;
  };
}
