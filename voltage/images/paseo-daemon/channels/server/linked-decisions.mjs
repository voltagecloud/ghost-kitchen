// One push per (run, decision, recipient) for linked OrderUp decisions.
//
// The daemon owner is the only recipient: the linked read returns a decision
// only when its assignee is the owner. Each pass re-reads every route the
// grant names through the same authorized read the cards use, so a revoked
// grant, a lost posting role or a stale activity feed sends nothing. A key is
// remembered once Paseo accepts it and is never sent again, through
// reconnects, restarts and transient read failures. Paseo cannot withdraw a
// sent notification; resolution clears the open entry, which ends the card
// highlight and lets the delegated watcher push its own alerts again.
import { createHash, randomBytes } from "node:crypto";
import { mkdir, readFile, rename, unlink, writeFile } from "node:fs/promises";
import { dirname } from "node:path";

export const INTERVAL_MS = 60_000;
const MAX_SENT = 512;
const MAX_ROUTES = 64;

const parseKeyRunId = (key) => {
  if (typeof key !== "string") return null;
  try {
    const parsed = JSON.parse(key);
    return Array.isArray(parsed) && typeof parsed[0] === "string" ? parsed[0] : null;
  } catch {
    return null;
  }
};

const parse = (source) => {
  try {
    const state = JSON.parse(source);
    const sent = Array.isArray(state?.sent) ? state.sent.filter((k) => typeof k === "string").slice(-MAX_SENT) : [];
    const open = Array.isArray(state?.open) ? state.open.filter((e) => parseKeyRunId(e?.key) !== null &&
      typeof e.childId === "string" && typeof e.route === "string" && sent.includes(e.key)) : [];
    return { sent, open };
  } catch { return { sent: [], open: [] }; }
};

/**
 * `read(route, paseo, signal)` is createLinkedRuns' handler. `granted()` is
 * its grantedDecisions: the owner's decisions the grant names, by route and key. `prepare()` refreshes the activity feed the read
 * requires when no app keeps it live.
 */
export function createLinkedDecisions({ owner, read, granted, notifications, stateFile, prepare = async () => {},
  readState = (path) => readFile(path, "utf8"),
  sourceAvailable = read.sourceAvailable ?? (() => true), log = () => {}, intervalMs = INTERVAL_MS }) {
  let state = null, loadPromise = null, paseo = null, timer = null, running = null, closed = false, unsaved = false;
  const abort = new AbortController();
  const load = () => {
    if (state) return Promise.resolve(state);
    if (!loadPromise) {
      loadPromise = new Promise((resolve) => resolve(readState(stateFile)))
        .catch((error) => {
          if (error?.code === "ENOENT") return "{}";
          throw error;
        })
        .then((raw) => {
          state = parse(raw);
          return state;
        })
        .catch((error) => {
          loadPromise = null;
          throw error;
        });
    }
    return loadPromise;
  };
  // Saved open entries suppress delegated-watch pushes from startup, before the first pass.
  void load().catch((error) => log(`linked decisions: initial state load failed: ${error?.message ?? error}`));
  const save = async () => {
    await mkdir(dirname(stateFile), { recursive: true, mode: 0o700 });
    const tmp = `${stateFile}.${randomBytes(6).toString("hex")}.tmp`;
    try {
      await writeFile(tmp, JSON.stringify(state), { mode: 0o600 });
      await rename(tmp, stateFile);
    } catch (error) {
      await unlink(tmp).catch(() => {});
      throw error;
    }
  };

  const send = async ({ key, parentId, channel, root, runId, decisionId, goal }) => {
    if (typeof notifications?.send !== "function") return false;
    try {
      // No question text: it is private and the push can show on a lock screen.
      const result = await notifications.send({
        // Paseo keys are at most 128 characters; the hash names the same (run, decision, recipient).
        title: "Your decision", body: goal, key: "buzz-decision:" + createHash("sha256").update(key).digest("hex"),
        open: { type: "agent", agentId: parentId },
        data: { kind: "buzz-decision", parentId, channel, root, runId, decisionId },
      });
      // "suppressed" means the viewer is already looking at the thread.
      return ["sent", "deduplicated", "suppressed"].includes(result?.status);
    } catch (error) {
      log(`linked decisions: notification failed: ${error?.message ?? error}`);
      return false;
    }
  };

  const pass = async () => {
    if (!paseo || closed) return;
    await load();
    const named = await granted();
    const stillNamed = new Set(named.map((d) => d.key));
    const listed = [...new Set([...named.map((d) => d.route), ...state.open.map((e) => e.route)])].slice(0, MAX_ROUTES);
    let changed = unsaved;
    if (listed.length) await prepare();
    const sending = new Set();
    const visit = async (route) => {
      let parentId, channel, root;
      try { [parentId, channel, root] = JSON.parse(route); } catch { return; }
      const result = await read({ parentId, channel, root, generation: 0 }, paseo, abort.signal).catch(() => null);
      if (closed) return;
      const current = new Map();
      for (const b of result?.bindings ?? []) {
        const s = result.snapshots.find((x) => x.handoffId === b.handoffId);
        if (!b.decisionId || s?.decision?.id !== b.decisionId || s.decision.assignee !== owner) continue;
        const key = JSON.stringify([b.runId, b.decisionId, owner]);
        current.set(key, { key, route, childId: b.childId, parentId, channel, root, runId: b.runId,
          decisionId: b.decisionId, goal: s.goal });
      }
      // A confirmed row for the run without this decision (resolution, a newer attempt)
      // ends the open entry. A failed read or a dropped row keeps it while the grant still
      // names the decision, so a timeout cannot release a held delegated-watch push; revocation, which
      // removes the grant, ends it.
      const confirmed = new Set((result?.bindings ?? []).map((b) => b.runId));
      const kept = state.open.filter((e) => {
        if (e.route !== route) return true;
        const runId = parseKeyRunId(e.key);
        return runId !== null && (confirmed.has(runId) ? current.has(e.key) : stillNamed.has(e.key));
      });
      if (kept.length !== state.open.length) { state.open = kept; changed = true; }
      for (const entry of current.values()) {
        if (state.sent.includes(entry.key)) {
          // Still current after a failed or denied read: suppress the delegated-watch push again, never resend.
          if (!state.open.some((e) => e.key === entry.key)) {
            state.open.push({ key: entry.key, route, childId: entry.childId });
            changed = true;
          }
          continue;
        }
        // A grant may move the same decision between routes during this pass.
        if (closed || sending.has(entry.key)) continue;
        sending.add(entry.key);
        if (!await send(entry)) continue;
        state.sent = [...state.sent, entry.key].slice(-MAX_SENT);
        state.open.push({ key: entry.key, route, childId: entry.childId });
        changed = true;
      }
    };
    // Bound concurrent CLI checks while letting ready routes deliver immediately.
    const routes = listed.values();
    const worker = async () => {
      for (const route of routes) {
        if (closed) break;
        await visit(route);
      }
    };
    await Promise.all(Array.from({ length: Math.min(4, listed.length) }, worker));
    if (!changed) return;
    // A failed save keeps the sent keys in memory and retries on the next pass.
    unsaved = true;
    await save();
    unsaved = false;
  };

  const tick = () => {
    if (!timer || closed) return;
    if (!sourceAvailable()) {
      clearInterval(timer);
      timer = null;
      return;
    }
    running ??= pass().catch((error) => log(`linked decisions: ${error?.message ?? error}`)).finally(() => { running = null; });
    return running;
  };

  return {
    /** A handler attachment can activate a newly mounted source without polling for it. */
    attach(api) {
      paseo = api;
      if (timer || closed || !sourceAvailable()) return;
      timer = setInterval(tick, intervalMs);
      timer.unref?.();
      void tick();
    },
    tick,
    /** An open, already pushed decision for this child: the delegated watch skips its own question push. */
    covers: (childId) => !!state?.open.some((e) => e.childId === childId) && sourceAvailable(),
    async close() {
      closed = true;
      clearInterval(timer);
      abort.abort();
      await running;
    },
  };
}
