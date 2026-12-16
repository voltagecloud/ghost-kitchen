// Before Paseo starts, adapt only buzz-threads handles to the selected
// provider. Stock 0.19.1 decodes plugin handles before calling the plugin.
// Keep the agent id, metadata, archive state and timeline intact in both directions.
import { lstat, readdir, readFile, rename, writeFile, mkdtemp, rm } from "node:fs/promises";
import path from "node:path";
import { fork } from "node:child_process";
import { PROVIDER, importId, sessionIdOf } from "../shared/threads.mjs";

// Allow a 1 MiB restore candidate to grow when the plugin adds its
// handle and stock Paseo rewrites the record with indentation on save.
const MAX_COMPACT_BYTES = 2 * 1024 * 1024;

export function adaptThreadRecord(record, plugin) {
  const handle = record?.persistence;
  if (record?.provider !== PROVIDER || handle?.provider !== PROVIDER) return false;
  const sessionId = sessionIdOf(handle);
  if (typeof sessionId !== "string" || !sessionId || sessionId.startsWith("plugin:")) return false;
  const encoded = importId(sessionId, true);
  if (handle.sessionId !== (plugin ? sessionId : encoded)) return false;
  const next = plugin ? encoded : sessionId;
  const metadata = { ...handle.metadata };
  if (plugin) {
    metadata.pluginProviderPersistence = { version: 1, data: { sessionId } };
    delete handle.nativeHandle;
    delete metadata.provider;
  } else {
    delete metadata.pluginProviderPersistence;
    handle.nativeHandle = sessionId;
    metadata.provider = "acp";
  }
  if (record.runtimeInfo?.sessionId === handle.sessionId) record.runtimeInfo.sessionId = next;
  handle.metadata = metadata;
  handle.sessionId = next;
  return true;
}

async function replace(home, file, content) {
  const tmp = await mkdtemp(path.join(home, ".thread-"));
  try {
    const staged = path.join(tmp, "record");
    await writeFile(staged, content, { mode: 0o600 });
    await rename(staged, file);
  } finally {
    await rm(tmp, { recursive: true, force: true });
  }
}

// A ReadStream cannot finish destruction while its OS read is outstanding.
// Reuse one serial reader. Retire the whole IPC channel on timeout so no
// late reply can be mistaken for the next record or keep startup alive.
const readers = new Set();
function createReader() {
  let child;
  function close() {
    if (!child) return;
    const reader = child;
    child = undefined;
    if (reader.exitCode === null && reader.signalCode === null) {
      reader.kill("SIGKILL");
    }
    reader.channel?.unref();
    reader.unref();
  }

  async function read(file, timeout) {
    const deadline = Date.now() + timeout;
    if (!child) {
      // Allow a healthy sibling while one killed reader is still exiting.
      if (readers.size >= 2) return;
      child = fork(new URL("./thread-record-reader.mjs", import.meta.url), [], {
        env: {}, execArgv: [], stdio: "ignore", serialization: "advanced",
      });
      const started = child;
      readers.add(started);
      started.once("close", () => readers.delete(started));
    }
    const reader = child;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(expire, Math.max(0, deadline - Date.now()));
      function cleanup() {
        clearTimeout(timer);
        reader.off("message", reply);
        reader.off("exit", failed);
        reader.off("error", failed);
      }
      function expire() {
        cleanup();
        close();
        resolve({ unreadable: true });
      }
      function reply(result) {
        if (Date.now() >= deadline) return expire();
        cleanup();
        resolve(result);
      }
      function failed() {
        cleanup();
        reject(new Error("Thread record reader failed"));
      }
      reader.once("message", reply);
      reader.once("exit", failed);
      reader.once("error", failed);
      reader.send(file);
    });
  }
  return { read, close };
}

async function convert(home, file, plugin, { source, unreadable }) {
  if (unreadable) {
    console.warn("Skipped unreadable Paseo agent record during thread conversion");
    return false;
  }
  if (source === null) {
    console.warn("Skipped oversized Paseo agent record during thread conversion");
    return false;
  }
  let record;
  try {
    record = JSON.parse(source);
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    // Paseo skips invalid records individually. Preserve the original
    // for recovery and retry on the next boot without logging its data.
    console.warn("Skipped malformed Paseo agent record during thread conversion");
    return false;
  }
  if (!adaptThreadRecord(record, plugin)) return true;
  // A converted handle must still be eligible for the reverse switch.
  const serialized = JSON.stringify(record);
  if (Buffer.byteLength(serialized) > MAX_COMPACT_BYTES) {
    throw new Error("Thread conversion would exceed the record limit. Reduce the record size before switching providers.");
  }
  await replace(home, file, serialized);
  return true;
}

// The work list survives restarts. Only accept paths in the stock layout,
// including when reloading a checkpoint from a restored home.
async function regular(file, directory) {
  try {
    const info = await lstat(file);
    return directory ? info.isDirectory() : info.isFile();
  } catch (error) {
    if (error.code === "ENOENT") return false;
    throw error;
  }
}

function location(agents, relative, directory) {
  const parts = relative.split("/");
  if (parts.length > (directory ? 1 : 2) || parts.some(p => !p || p === "." || p === "..")
      || (!directory && !relative.endsWith(".json"))) throw new Error("Invalid thread conversion checkpoint");
  return path.join(agents, relative);
}

// The daemon is stopped until all directories have been visited. Checkpoint
// one directory at a time so resuming never needs to rediscover the tree.
export async function adaptThreadRecords(home, plugin, { batch = 2000, readMs = 5000 } = {}) {
  const marker = path.join(home, ".buzz-thread-conversion-v1");
  const agents = path.join(home, "agents");
  let state;
  try { state = JSON.parse(await readFile(marker, "utf8")); }
  catch (error) { if (error.code !== "ENOENT" && !(error instanceof SyntaxError)) throw error; }
  const save = () => replace(home, marker, JSON.stringify(state));
  if (state?.plugin !== plugin) {
    // Invalidate the previous completion before changing any handles.
    state = { plugin, dirs: [""], files: [], retry: [] };
    await save();
  }
  if (state.done && !state.retry.length) return;
  if (state.done) {
    state.files = state.retry;
    state.retry = [];
  }
  const until = Date.now() + 30_000;
  const reader = createReader();
  let count = 0;
  try {
    while (state.dirs.length || state.files.length) {
      if (count >= batch || Date.now() >= until) {
        if (!state.done) throw new Error("Thread conversion paused; restart to continue");
        break;
      }
      if (!state.files.length) {
        const name = state.dirs.at(-1);
        const dir = name ? location(agents, name, true) : agents;
        const entries = await regular(agents, true) && await regular(dir, true)
          ? await readdir(dir, { withFileTypes: true }) : [];
        state.dirs.pop();
        for (const entry of entries) {
          if (!name && entry.isDirectory()) state.dirs.push(entry.name);
          if (entry.isFile() && entry.name.endsWith(".json")) state.files.push(path.join(name, entry.name));
        }
        state.files.sort().reverse();
        await save();
        continue;
      }
      const name = state.files.at(-1);
      const file = location(agents, name, false);
      if (await regular(agents, true) && await regular(path.dirname(file), true) && await regular(file, false)) {
        const result = await reader.read(file, Math.max(1, Math.min(readMs, until - Date.now())));
        if (!result) {
          if (!state.done) throw new Error("Thread readers still exiting; restart to continue");
          break;
        }
        if (!await convert(home, file, plugin, result)) state.retry.push(name);
      }
      state.files.pop();
      if (++count % 100 === 0 && !state.done) await save();
    }
  } catch (error) {
    if (!state.done) await save();
    throw error;
  } finally {
    reader.close();
  }
  // A completed conversion can defer retries on either time or reader
  // capacity. Leave unattempted files first in the next pass's pop order.
  if (state.files.length) {
    state.retry = state.retry.reverse().concat(state.files);
    state.files = [];
  }
  state.done = true;
  await save();
}
