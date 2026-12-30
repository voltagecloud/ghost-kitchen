// Swarm fan-in watcher: wakes the Paseo Personal Assistant session that
// started or expanded a routing-layer swarm (`buzz_write` `swarm_create` /
// `swarm_add`) when the swarm reaches a terminal state (`completed`,
// `partial_failed`, or `cancelled`), fulfilling `assistant.md` ("end your turn
// to wait for the fan-in summary instead of polling swarm_status").
import { open, readFile, rename, unlink } from "node:fs/promises";
import path from "node:path";
import { run } from "./activity.mjs";
import { paseoCli } from "./delegated-watch.mjs";

export const INTERVAL_MS = 30_000;
export const MAX_SWARMS = 64;
export const MAX_ATTEMPTS = 5;
export const RESEND_AFTER_SECS = 2 * 60;
export const RETAIN_SECS = 7 * 24 * 60 * 60;
const CLI_TIMEOUT_MS = 30_000;
const CLOSE_TIMEOUT_MS = 5_000;
const VERSION = 1;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const TERMINAL_STATES = new Set(["completed", "partial_failed", "cancelled"]);

const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const singleLine = (text, max) => String(text ?? "").replace(/\s+/g, " ").trim().slice(0, max);

/** Parse a swarm detail JSON object from `buzz swarm status/run/add` stdout. */
export function parseSwarmJson(text) {
  if (typeof text !== "string" || !text.trim()) return null;
  let parsed;
  try { parsed = JSON.parse(text.trim()); } catch { return null; }
  if (!record(parsed)) return null;
  const detail = record(parsed.swarm) ? parsed.swarm : parsed;
  if (typeof detail.swarm_id !== "string" || !UUID.test(detail.swarm_id)) return null;
  return detail;
}

/**
 * Extract `(swarmId, title, workerCount)` candidates from a Paseo agent's
 * timeline `tool_call` items produced by `buzz_write` `swarm_create`/`swarm_add`.
 */
export function extractSwarmsFromTimeline(items) {
  if (!Array.isArray(items)) return [];
  const found = [];
  const seen = new Set();
  for (const item of items) {
    if (item?.type !== "tool_call" || item.status !== "completed") continue;
    const name = typeof item.name === "string" ? item.name : "";
    if (!/(^|__)buzz_write$/.test(name)) continue;
    const op = item.input?.operation ?? item.args?.operation ?? item.arguments?.operation;
    if (op !== undefined && op !== "swarm_create" && op !== "swarm_add") continue;
    const rawOutputs = [
      typeof item.output === "string" ? item.output : null,
      typeof item.result === "string" ? item.result : null,
      typeof item.detail?.text === "string" ? item.detail.text : null,
      typeof item.detail?.output === "string" ? item.detail.output : null,
    ];
    for (const raw of rawOutputs) {
      const parsed = parseSwarmJson(raw);
      if (!parsed) continue;
      if (!Array.isArray(parsed.workers) && op !== "swarm_create" && op !== "swarm_add") continue;
      const id = parsed.swarm_id.toLowerCase();
      if (seen.has(id)) continue;
      seen.add(id);
      found.push({
        swarmId: id,
        title: singleLine(parsed.title, 160) || "Swarm",
        workerCount: Array.isArray(parsed.workers) ? parsed.workers.length : 0,
      });
      break;
    }
  }
  return found;
}

/** Format a concise, structured fan-in wakeup prompt for the parent PA thread. */
export function formatSwarmWakeup(detail) {
  const state = typeof detail.state === "string" ? detail.state : "completed";
  const statusLabel = state === "completed"
    ? "completed"
    : state === "partial_failed"
      ? "finished with failures"
      : state === "cancelled"
        ? "cancelled"
        : state;
  const title = singleLine(detail.title, 160) || "Swarm";
  const workers = Array.isArray(detail.workers) ? detail.workers : [];
  const lines = [
    `[Buzz swarm] ${title} (${detail.swarm_id}) — ${statusLabel} (${workers.length} worker${workers.length === 1 ? "" : "s"}).`,
  ];
  for (const worker of workers) {
    if (!record(worker)) continue;
    const roster = singleLine(worker.roster_name, 48) || "worker";
    const wState = singleLine(worker.state, 24) || "unknown";
    const excerpt = singleLine(worker.summary_excerpt, 240);
    const err = singleLine(worker.last_error_code, 80);
    const summary = excerpt || (err ? `error: ${err}` : "see worker thread");
    const link = typeof worker.link === "string" && worker.link.startsWith("buzz://") ? ` (${worker.link})` : "";
    lines.push(`- [${roster}] ${wState}: ${summary}${link}`);
  }
  lines.push(
    state === "partial_failed"
      ? "Action: Review the worker outcomes above, report the partial results and failures to the developer, or follow up on failed workers."
      : "Action: Synthesize the completed worker results above and report back to the developer.",
  );
  return lines.join("\n");
}

/** The valid part of a saved state; anything malformed is dropped. */
export function parseState(text) {
  const parsed = JSON.parse(text);
  const swarms = {};
  if (!record(parsed) || parsed.version !== VERSION || !record(parsed.swarms)) return { swarms };
  const int = (v) => (Number.isSafeInteger(v) ? v : undefined);
  for (const [key, entry] of Object.entries(parsed.swarms)) {
    if (!UUID.test(key) || !record(entry) || typeof entry.parent !== "string" || !UUID.test(entry.parent)) continue;
    swarms[key.toLowerCase()] = {
      swarmId: key.toLowerCase(),
      parent: entry.parent.toLowerCase(),
      title: singleLine(entry.title, 160) || "Swarm",
      workerCount: int(entry.workerCount) ?? 0,
      createdAt: int(entry.createdAt) ?? 0,
      updatedAt: int(entry.updatedAt) ?? 0,
      ...(typeof entry.lastNotifiedWave === "string" ? { lastNotifiedWave: entry.lastNotifiedWave.slice(0, 128) } : {}),
      ...(typeof entry.pendingWave === "string" ? { pendingWave: entry.pendingWave.slice(0, 128) } : {}),
      ...(typeof entry.pendingText === "string" ? { pendingText: entry.pendingText.slice(0, 8192) } : {}),
      ...(typeof entry.terminalState === "string" ? { terminalState: entry.terminalState.slice(0, 32) } : {}),
      ...(int(entry.terminalAt) !== undefined ? { terminalAt: entry.terminalAt } : {}),
      attempts: int(entry.attempts) ?? 0,
      ...(int(entry.retryAt) !== undefined ? { retryAt: entry.retryAt } : {}),
    };
  }
  return { swarms };
}

/**
 * Default Paseo sender for swarm fan-in wakeups (does not spoof a child
 * `PASEO_AGENT_ID`, queuing a clean message into the parent PA thread).
 */
export function swarmPaseoCli(exec = run) {
  const base = paseoCli(exec);
  return {
    inspect: base.inspect,
    logs: base.logs,
    async sendParent(parent, text, signal) {
      const got = await exec("paseo", ["agent", "send", parent, "--behavior", "queue", "--no-wait", "--json", "--prompt", text],
        CLI_TIMEOUT_MS, signal);
      if (got.code !== 0) {
        const error = new Error(`paseo agent send failed: ${singleLine(got.stderr, 240)}`);
        error.missing = /not found|no agent/i.test(got.stderr ?? "");
        throw error;
      }
      const parsed = JSON.parse(got.stdout);
      if (!["queued", "started", "running", "sent", "completed"].includes(parsed?.status)) {
        throw new Error(`paseo send returned ${parsed?.status}`);
      }
    },
  };
}

export function createSwarmWatch({
  owner,
  stateFile = path.join(process.env.PASEO_HOME ?? ".", "buzz-swarm-watch.json"),
  queueFile = path.join(process.env.PASEO_HOME ?? ".", "buzz-swarm-watch-queue.jsonl"),
  exec = run,
  cli = swarmPaseoCli(exec),
  notifications = null,
  beforeSend = null,
  intervalMs = INTERVAL_MS,
  now = Date.now,
  log = () => {},
} = {}) {
  const abort = new AbortController();
  const signal = abort.signal;
  const nowSecs = () => Math.floor(now() / 1000);
  let state = null;
  let loading = null;
  let saving = Promise.resolve();
  let running = null;
  let timer = null;
  let started = false;
  let closed = false;
  let dirty = false;

  const load = async () => {
    try { return parseState(await readFile(stateFile, "utf8")); }
    catch (error) {
      if (error?.code === "ENOENT") return { swarms: {} };
      log(`swarm watch: state unreadable (${error?.message ?? error}); starting empty`);
      return { swarms: {} };
    }
  };
  const ensure = async () => {
    if (state) return state;
    loading ??= load().then((loaded) => (state ??= loaded)).finally(() => { loading = null; });
    return loading;
  };
  const save = () => {
    if (!state) return saving;
    const text = `${JSON.stringify({ version: VERSION, swarms: state.swarms })}\n`;
    saving = saving.then(async () => {
      const tmp = `${stateFile}.tmp`;
      const fh = await open(tmp, "w", 0o600);
      try { await fh.writeFile(text); await fh.sync(); } finally { await fh.close(); }
      await rename(tmp, stateFile);
      dirty = false;
    }).catch((error) => { log(`swarm watch: save failed (${error?.message ?? error})`); });
    return saving;
  };

  const track = (swarmId, parent, title, workerCount = 0) => {
    if (!UUID.test(swarmId ?? "") || !UUID.test(parent ?? "")) return false;
    const id = swarmId.toLowerCase();
    const p = parent.toLowerCase();
    const t = nowSecs();
    const existing = state.swarms[id];
    if (existing) {
      existing.parent = p;
      if (title) existing.title = singleLine(title, 160) || existing.title;
      if (Number.isSafeInteger(workerCount) && workerCount > existing.workerCount) {
        existing.workerCount = workerCount;
        // Expanded via swarm_add: reopen terminal tracking for the new wave.
        delete existing.terminalState;
        delete existing.terminalAt;
        delete existing.pendingWave;
        delete existing.pendingText;
        existing.attempts = 0;
        delete existing.retryAt;
      }
      existing.updatedAt = t;
      dirty = true;
      return true;
    }
    const keys = Object.keys(state.swarms);
    if (keys.length >= MAX_SWARMS) {
      const oldest = keys
        .map((k) => state.swarms[k])
        .sort((a, b) => (a.terminalAt ? 0 : 1) - (b.terminalAt ? 0 : 1) || a.updatedAt - b.updatedAt)[0];
      if (oldest) delete state.swarms[oldest.swarmId];
    }
    state.swarms[id] = {
      swarmId: id,
      parent: p,
      title: singleLine(title, 160) || "Swarm",
      workerCount: Number.isSafeInteger(workerCount) ? workerCount : 0,
      createdAt: t,
      updatedAt: t,
      attempts: 0,
    };
    dirty = true;
    return true;
  };

  const drainQueue = async () => {
    if (!queueFile) return;
    let raw;
    try { raw = await readFile(queueFile, "utf8"); }
    catch (error) {
      if (error?.code === "ENOENT") return;
      log(`swarm watch: queue read failed (${error?.message ?? error})`);
      return;
    }
    // Truncate/unlink first via rename to avoid losing concurrent appends.
    const processing = `${queueFile}.draining.${process.pid}.${now()}`;
    try { await rename(queueFile, processing); }
    catch (error) {
      if (error?.code === "ENOENT") return;
      return;
    }
    try {
      raw = await readFile(processing, "utf8");
      for (const line of raw.split("\n")) {
        const trimmed = line.trim();
        if (!trimmed) continue;
        try {
          const item = JSON.parse(trimmed);
          if (record(item)) {
            track(item.swarm_id ?? item.swarmId, item.parent, item.title, item.worker_count ?? item.workerCount ?? 0);
          }
        } catch { /* drop malformed line */ }
      }
    } finally {
      await unlink(processing).catch(() => {});
    }
  };

  const inspectTurn = async (agent) => {
    if (!agent?.id || !UUID.test(agent.id)) return;
    await ensure();
    await drainQueue();
    const items = await cli.logs(agent.id, signal).catch(() => []);
    for (const found of extractSwarmsFromTimeline(items)) {
      track(found.swarmId, agent.id, found.title, found.workerCount);
    }
    if (dirty) await save();
  };

  const forgetParent = async (agent) => {
    if (!agent?.id || !UUID.test(agent.id)) return;
    await ensure();
    const p = agent.id.toLowerCase();
    for (const [id, entry] of Object.entries(state.swarms)) {
      if (entry.parent === p) {
        delete state.swarms[id];
        dirty = true;
      }
    }
    if (dirty) await save();
  };

  const queryStatus = async (swarmId) => {
    const args = ["--format", "json", "swarm", "status", "--swarm-id", swarmId];
    const got = await exec("buzz", args, CLI_TIMEOUT_MS, signal);
    if (got.code !== 0) {
      const error = new Error(`buzz swarm status failed: ${singleLine(got.stderr, 240)}`);
      error.notFound = /not found/i.test(got.stderr ?? "");
      throw error;
    }
    return parseSwarmJson(got.stdout);
  };

  const deliverPending = async (entry, at) => {
    if (!entry.pendingWave || !entry.pendingText) return;
    if (entry.retryAt !== undefined && at < entry.retryAt) return;
    if (entry.attempts >= MAX_ATTEMPTS) return;
    const parentInfo = await cli.inspect(entry.parent, signal).catch(() => undefined);
    if (parentInfo === null || parentInfo?.archived) {
      delete state.swarms[entry.swarmId];
      dirty = true;
      return;
    }
    try {
      if (typeof beforeSend === "function") {
        await beforeSend({
          parent: entry.parent,
          text: entry.pendingText,
          swarmId: entry.swarmId,
          wave: entry.pendingWave,
        });
      }
      await cli.sendParent(entry.parent, entry.pendingText, signal);
      entry.lastNotifiedWave = entry.pendingWave;
      delete entry.pendingWave;
      delete entry.pendingText;
      delete entry.retryAt;
      entry.attempts = 0;
      entry.updatedAt = at;
      dirty = true;
      if (notifications?.send) {
        await Promise.resolve(notifications.send({
          title: `Swarm ${entry.terminalState === "partial_failed" ? "finished with failures" : "completed"}`,
          body: entry.title,
        })).catch(() => {});
      }
    } catch (error) {
      if (error?.missing) {
        delete state.swarms[entry.swarmId];
        dirty = true;
        return;
      }
      entry.attempts += 1;
      entry.retryAt = at + RESEND_AFTER_SECS;
      entry.updatedAt = at;
      dirty = true;
      log(`swarm watch: failed to wake parent ${entry.parent} for ${entry.swarmId} (attempt ${entry.attempts}): ${error?.message ?? error}`);
    }
  };

  const tick = () => {
    if (closed) return Promise.resolve();
    running ??= (async () => {
      try {
        await ensure();
        await drainQueue();
        const at = nowSecs();
        for (const entry of Object.values(state.swarms)) {
          if (closed) break;
          // Prune old completed/notified entries.
          if (entry.terminalAt && !entry.pendingWave && at - entry.terminalAt >= RETAIN_SECS) {
            delete state.swarms[entry.swarmId];
            dirty = true;
            continue;
          }
          // Retry any undelivered wakeup first.
          if (entry.pendingWave) {
            await deliverPending(entry, at);
            continue;
          }
          // Skip polling already-notified terminal swarms unless swarm_add reopens them.
          if (entry.terminalAt && entry.lastNotifiedWave) continue;
          let detail;
          try {
            detail = await queryStatus(entry.swarmId);
          } catch (error) {
            if (error?.notFound) {
              delete state.swarms[entry.swarmId];
              dirty = true;
            } else {
              log(`swarm watch: status check failed for ${entry.swarmId}: ${error?.message ?? error}`);
            }
            continue;
          }
          if (!detail) continue;
          const workers = Array.isArray(detail.workers) ? detail.workers : [];
          entry.title = singleLine(detail.title, 160) || entry.title;
          entry.workerCount = workers.length;
          entry.updatedAt = at;
          if (!TERMINAL_STATES.has(detail.state)) {
            dirty = true;
            continue;
          }
          const waveKey = `${detail.state}:${workers.length}:${detail.parent_summary_event_id ?? detail.updated_at ?? 0}`;
          entry.terminalState = detail.state;
          entry.terminalAt = at;
          if (entry.lastNotifiedWave === waveKey) {
            dirty = true;
            continue;
          }
          entry.pendingWave = waveKey;
          entry.pendingText = formatSwarmWakeup(detail);
          entry.attempts = 0;
          delete entry.retryAt;
          dirty = true;
          await deliverPending(entry, at);
        }
        if (dirty) await save();
      } catch (error) {
        log(`swarm watch: ${error?.message ?? error}`);
      }
    })().finally(() => { running = null; });
    return running;
  };

  const guard = (work) => async (...args) => {
    try { await work(...args); } catch (error) { log(`swarm watch: ${error?.message ?? error}`); }
  };

  return {
    tick,
    inspectTurn,
    forgetParent,
    async trackSwarm({ swarmId, parent, title, workerCount }) {
      await ensure();
      const ok = track(swarmId, parent, title, workerCount);
      if (dirty) await save();
      return ok;
    },
    start() {
      if (started || closed) return;
      started = true;
      const loop = async () => {
        await tick();
        if (!closed) timer = setTimeout(loop, intervalMs);
      };
      timer = setTimeout(loop, 0);
    },
    register(server) {
      const hook = (name, work) => server.addHook(name, async (payload) => {
        await guard(work)(payload);
      });
      const stops = [
        hook("agent.turn.after", async ({ agent }) => inspectTurn(agent)),
        hook("agent.archive.after", async ({ agent }) => forgetParent(agent)),
      ];
      return () => { for (const stop of stops) stop(); };
    },
    async close() {
      closed = true;
      clearTimeout(timer);
      abort.abort();
      const bounded = (promise) => Promise.race([promise, new Promise((resolve) => setTimeout(resolve, CLOSE_TIMEOUT_MS).unref?.())]);
      await bounded(running);
      await bounded(saving);
    },
    owner,
  };
}
