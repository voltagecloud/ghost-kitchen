// The gateway CLI owns mention selection and durable relay read markers.
import { spawn } from "node:child_process";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { run } from "./activity.mjs";
import { agentRecords } from "./agent-records.mjs";
import { boundedRead, bridgeCapacity, managedAdmission, withImportLock } from "./bridge-capacity.mjs";
import { importId, PROVIDER } from "../shared/threads.mjs";

const HEX = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
export const MAX_ITEMS = 100;
const MAX_LINE = 64 * 1024;

/** Validate the CLI's discriminated JSON-lines contract before storing it. */
export function inboxLine(value) {
  if (value?.type === "status" && ["connected", "degraded"].includes(value.status)
    && typeof value.message === "string" && value.message.length <= 2048) return value;
  if (value?.type === "remove" && UUID.test(value.channel) && HEX.test(value.root_id)) return value;
  if (value?.type !== "thread" || !UUID.test(value.channel) || !HEX.test(value.root_id)
    || !HEX.test(value.latest_event_id) || !HEX.test(value.mentioning_author) || !HEX.test(value.mentioned_key)
    || !Number.isSafeInteger(value.latest_event_time) || value.latest_event_time < 0
    || typeof value.preview !== "string" || value.preview.length > 8192 || typeof value.unread !== "boolean") {
    throw new Error("invalid inbox CLI output");
  }
  const mention = value.owner_mention;
  if (mention !== undefined && (!HEX.test(mention?.event_id) || !HEX.test(mention?.author)
    || !Number.isSafeInteger(mention.event_time) || mention.event_time < 0 || mention.event_time > value.latest_event_time
    || typeof mention.preview !== "string" || mention.preview.length > 8192 || typeof mention.unread !== "boolean")) {
    throw new Error("invalid inbox owner mention");
  }
  return value;
}

/** Find the labelled inbox through the public CLI, including after plugin restart. */
async function findInbox(exec, signal) {
  const listed = await exec("paseo", ["agent", "ls", "--json", "--global", "--label", "buzz.inbox=1"], 30_000, signal);
  if (listed.code !== 0) throw new Error("inbox session listing failed");
  const sessions = JSON.parse(listed.stdout);
  if (!Array.isArray(sessions) || sessions.length > 1) throw new Error("invalid inbox session listing");
  if (!sessions.length) return null;
  if (!UUID.test(sessions[0].id) || !(sessions[0].provider === "buzz-threads" || sessions[0].provider?.startsWith("buzz-threads/"))) throw new Error("invalid inbox session record");
  return sessions[0].id;
}

/**
 * Import the fixed native session. Paseo deduplicates imports by provider/session.
 * Returns false if the send is skipped.
 */
export function createInboxPush({ admission = managedAdmission, paseoHome = process.env.PASEO_HOME, exec = run, home = process.env.HOME, delays = [1000, 5000, 30_000], signal, isCurrent = (_item) => true } = {}) {
  let session = null;
  return async (item) => {
    if (!isCurrent(item)) return false;
    if (!session) {
      let result;
      for (let attempt = 0; attempt <= delays.length; attempt++) {
        signal?.throwIfAborted();
        if (!isCurrent(item)) return false;
        try {
          const found = await findInbox(exec, signal);
          if (found) { session = found; break; }
          const dispatch = () => exec("paseo", ["import", "--json", "--provider", "buzz-threads", "--label", "buzz.inbox=1",
            "--cwd", path.join(home, "buzz"), "--", importId("buzz-inbox")], 30_000, signal);
          const capacity = admission ? await bridgeCapacity(exec, signal) : null;
          if (capacity) {
            if (!capacity.free) throw new InboxDeferred("no free bridge");
            result = await withImportLock(paseoHome, async claims => {
              const key = `${PROVIDER}\0buzz-inbox`;
              const records = await boundedRead(stop => agentRecords(path.join(paseoHome, "agents"), undefined, stop, undefined, {
                providers: new Set([PROVIDER]), sessions: new Set([key]), pending: claims.pending,
              }), 10_000, signal);
              signal?.throwIfAborted();
              if (!isCurrent(item) || claims.reconcile(records.sessions) >= capacity.free || claims.pending(key)) {
                throw new InboxDeferred("inbox import deferred");
              }
              return claims.dispatch(PROVIDER, "buzz-inbox", dispatch, {
                json: true, contention: capacity.contention, exec, signal,
              });
            });
          } else result = await dispatch();
          if (result.code === 0) break;
          // Another importer may have won while our command was in flight.
          session = await findInbox(exec, signal);
          if (session) break;
          if (capacity) {
            const after = await bridgeCapacity(exec, signal);
            if (!after.free || after.contention !== capacity.contention) throw new InboxDeferred("bridge contention");
          }
        } catch (error) {
          if (error instanceof InboxDeferred) throw error;
          if (error?.errcode === 5) throw new InboxDeferred("import lock busy");
          // Other readiness failures share the bounded backoff below.
        }
        if (attempt === delays.length) throw new Error("inbox session import failed");
        await delay(delays[attempt], undefined, { signal });
      }
      if (!session) {
        let imported;
        try { imported = JSON.parse(result.stdout); } catch { throw new Error("invalid inbox session import output"); }
        if (typeof imported.agentId !== "string" || !UUID.test(imported.agentId)) throw new Error("invalid inbox session id");
        session = imported.agentId;
      }
    }
    if (!isCurrent(item)) return false;
    const summary = `${item.mentioning_author.slice(0, 8)} mentioned ${item.mentioned_key.slice(0, 8)} in ${item.channel}: ${item.preview.slice(0, 500)}`;
    // Wait for the local turn to finish: serial sends never interrupt each other.
    const sent = await exec("paseo", ["agent", "send", "--json", session, "--prompt", `/sync ${summary}`], 30_000, signal);
    if (sent.code !== 0) throw new Error("inbox notification turn failed");
  };
}

class InboxDeferred extends Error {}
class InboxPushUnconfirmed extends Error {}

function createNativeInboxPush(notifications, signal, timeoutMs, onCapacity) {
  let pending = 0;
  // Paseo cannot cancel a request. Pause delivery when three requests are still outstanding.
  const isFull = () => pending >= 3;
  const push = async (item) => {
    signal.throwIfAborted();
    const timer = new AbortController();
    const send = async () => {
      pending++;
      try {
        return await notifications.send({
          title: "Buzz mention",
          body: item.preview.trim() || "You have an unread Buzz mention.",
          key: item.latest_event_id,
          open: { type: "screen", screenId: "inbox" },
        });
      } finally {
        const wasFull = isFull();
        pending--;
        if (wasFull) queueMicrotask(onCapacity);
      }
    };
    try {
      const deadline = delay(timeoutMs, undefined, { signal: AbortSignal.any([signal, timer.signal]) }).then(() => {
        throw new InboxPushUnconfirmed("inbox notification timed out");
      });
      const result = await Promise.race([send(), deadline]);
      if (result.status === "rate_limited") throw new Error("inbox notification rate limited");
    } finally {
      timer.abort();
    }
  };
  return { push, isFull };
}

/** Always-on, bounded JSONL watcher. Subscribers only receive snapshots. */
export function createInbox({ owner, exec = run, spawnWatch = spawn, notify = undefined, notifications = undefined,
  nativeTimeoutMs = 30_000, admissionRetryMs = 30_000, delays = [1000, 5000, 30_000, 60_000], stableMs = 60_000, now = Date.now,
  windowSecs = 86400, log = (_message = "") => {} }) {
  const pushAbort = new AbortController();
  let activePush = null;
  const isUnread = (key, item) => {
    const current = items.get(key);
    return current?.latest_event_id === item.latest_event_id && current.unread && fresh(item);
  };
  const isCurrent = (item) => activePush?.item === item && !activePush.invalidated && isUnread(activePush.key, item);
  const native = notify == null && typeof notifications?.send === "function"
    ? createNativeInboxPush(notifications, pushAbort.signal, nativeTimeoutMs, () => drain())
    : null;
  const push = notify ?? native?.push ?? createInboxPush({ exec, signal: pushAbort.signal, isCurrent });
  const items = new Map(), listeners = new Set(), notified = new Map(), queue = new Map(), reads = new Map();
  let snapshot = { status: "stale", error: "not yet connected", supported: null, items: [] };
  let child = null, timer = null, health = null, expiry = null, closed = false, failures = 0, draining = null;
  let feedError = snapshot.error, pushError = null, pushDisabled = false, pushFailures = 0, baseline = true;
  const freshAt = (time) => time >= Math.floor(now() / 1000) - windowSecs;
  const fresh = (item) => freshAt(item.latest_event_time);
  const attention = (item) => item.owner_mention?.unread && freshAt(item.owner_mention.event_time) ? 1 : 0;
  let connected = () => {}, degraded = () => {};
  const publish = () => {
    if (closed) return;
    clearTimeout(expiry); expiry = null;
    for (const [key, item] of items) if (!fresh(item)) items.delete(key);
    if (activePush && !items.has(activePush.key)) activePush.invalidated = true;
    for (const [key, item] of queue) if (!fresh(item)) queue.delete(key);
    for (const [id, time] of notified) if (time < Math.floor(now() / 1000) - windowSecs) notified.delete(id);
    const rows = [...items.values()]
      .sort((a, b) => b.latest_event_time - a.latest_event_time).slice(0, MAX_ITEMS)
      .map((item) => item.owner_mention && !freshAt(item.owner_mention.event_time) ? { ...item, owner_mention: undefined } : item);
    snapshot = { ...snapshot, status: feedError ? "stale" : "live", error: feedError ?? pushError, items: rows };
    let earliest = Infinity;
    for (const item of rows) earliest = Math.min(earliest, item.latest_event_time, item.owner_mention?.event_time ?? Infinity);
    for (const item of queue.values()) earliest = Math.min(earliest, item.latest_event_time);
    for (const time of notified.values()) earliest = Math.min(earliest, time);
    if (Number.isFinite(earliest)) {
      const expires = (earliest + windowSecs + 1) * 1000;
      expiry = setTimeout(publish, Math.max(1, expires - now()));
    }
    for (const listener of listeners) { try { listener(snapshot); } catch { log("inbox subscriber failed"); } }
  };
  const canDrain = () => !closed && !pushDisabled && queue.size > 0 && !native?.isFull();
  const drain = () => {
    if (draining || !canDrain()) return;
    draining = (async () => {
      while (canDrain()) {
        const [key, item] = queue.entries().next().value;
        queue.delete(key);
        const event = item.latest_event_id;
        if (!isUnread(key, item) || notified.has(event)) continue;
        // Mark before the first attempt; stream replays cannot enqueue this send again.
        notified.set(event, item.latest_event_time);
        activePush = { key, item, invalidated: false, removed: false };
        let sent = null, unconfirmed = false;
        for (let attempt = 0; !closed && attempt <= delays.length;) {
          if (!isCurrent(item)) { sent = false; break; }
          try { sent = (await push(item)) !== false; break; }
          catch (error) {
            // A timed-out host call may still deliver. Never retry it while its outcome is unknown.
            unconfirmed = error instanceof InboxPushUnconfirmed;
            if (closed || !isCurrent(item) || unconfirmed) break;
            // Hold this unread item during admission pressure without spending a send attempt.
            const deferred = error instanceof InboxDeferred;
            if (deferred || attempt < delays.length) {
              try { await delay(deferred ? admissionRetryMs : delays[attempt], undefined, { signal: pushAbort.signal }); }
              catch { break; }
            }
            if (!deferred) attempt++;
          }
        }
        const current = isCurrent(item);
        const removed = activePush.removed;
        activePush = null;
        if (closed) break;
        // A returned event can be attempted again after a definite failure of its old send.
        if (removed && !sent && !unconfirmed) notified.delete(event);
        if (!current || sent === false) continue;
        if (sent === true) { pushFailures = 0; pushError = null; }
        else {
          pushFailures++;
          pushDisabled = pushFailures >= 3;
          pushError = pushDisabled
            ? "Phone notifications stopped after three consecutive item failures; unread items remain in the inbox. Restart the daemon to retry."
            : unconfirmed ? "Phone notification could not be confirmed; the item remains unread in the inbox."
              : "Phone notification failed after retries; the item remains unread in the inbox.";
          log(pushError);
        }
        publish();
      }
    })().finally(() => { draining = null; drain(); });
  };
  const accept = (raw) => {
    const item = inboxLine(raw);
    if (item.type === "status") {
      feedError = item.status === "connected" ? null : item.message || "inbox stream degraded";
      if (item.status === "connected") { baseline = false; connected(); } else degraded();
      publish(); return;
    }
    const key = `${item.channel}:${item.root_id}`;
    if (item.type === "remove") {
      if (activePush?.key === key) {
        activePush.invalidated = true;
        activePush.removed = true;
      }
      queue.delete(key);
      if (items.delete(key)) publish();
      return;
    }
    const previous = items.get(key);
    if (previous && (previous.latest_event_time > item.latest_event_time
      || (previous.latest_event_time === item.latest_event_time && previous.latest_event_id > item.latest_event_id))) return;
    if (activePush?.key === key && (!item.unread || item.latest_event_id !== activePush.item.latest_event_id)) {
      activePush.invalidated = true;
    }
    items.set(key, item);
    if (items.size > MAX_ITEMS) {
      const [oldest] = [...items].sort(([, a], [, b]) => attention(a) - attention(b)
        || a.latest_event_time - b.latest_event_time || a.latest_event_id.localeCompare(b.latest_event_id))[0];
      items.delete(oldest);
    }
    if (baseline) notified.set(item.latest_event_id, item.latest_event_time);
    // Queue a reappearing event on receipt. The drain checks dedupe after the old send settles.
    const returned = activePush?.key === key && activePush.removed && activePush.item.latest_event_id === item.latest_event_id;
    if (!baseline && fresh(item) && item.unread && (returned || !notified.has(item.latest_event_id))) {
      queue.set(key, item);
      // Retain only pending threads in the bounded inbox snapshot.
      for (const pendingKey of queue.keys()) if (!items.has(pendingKey)) queue.delete(pendingKey);
    } else if (!item.unread || queue.get(key)?.latest_event_id !== item.latest_event_id) {
      queue.delete(key);
    }
    publish(); drain();
  };
  const kill = (process) => { if (process?.pid) { try { globalThis.process.kill(-process.pid, "SIGKILL"); } catch { /* Already gone. */ } } };
  const start = () => {
    if (closed) return;
    let buffer = "", failed = false, settled = false;
    let process;
    try { process = spawnWatch("buzz", ["paseo", "inbox", "--owner", owner, "--watch"],
      { detached: true, stdio: ["ignore", "pipe", "pipe"] });
    } catch {
      feedError = "Inbox watcher could not start; restart the daemon"; publish(); return;
    }
    child = process;
    const finish = () => {
      if (settled) return;
      settled = true; kill(process); degraded(); child = null;
      if (closed) return;
      feedError = failures >= delays.length ? "Inbox watcher stopped after repeated failures; restart the daemon" : "Inbox watcher disconnected; retrying";
      publish();
      if (failures < delays.length) timer = setTimeout(start, delays[failures++]);
    };
    connected = () => { if (!health) health = setTimeout(() => { failures = 0; health = null; }, stableMs); };
    degraded = () => { clearTimeout(health); health = null; };
    process.stdout.setEncoding("utf8"); process.stderr.resume();
    process.stdout.on("data", (chunk) => {
      if (closed || settled || failed) return;
      buffer += chunk;
      try {
        for (let at = buffer.indexOf("\n"); at >= 0; at = buffer.indexOf("\n")) {
          if (Buffer.byteLength(buffer.slice(0, at)) > MAX_LINE) throw new Error("inbox line too long");
          const line = buffer.slice(0, at); buffer = buffer.slice(at + 1);
          if (line.trim()) accept(JSON.parse(line));
        }
        if (Buffer.byteLength(buffer) > MAX_LINE) throw new Error("inbox line too long");
      } catch { failed = true; finish(); }
    });
    process.on("error", finish); process.on("close", finish);
  };
  // An image may precede the separate CLI dependency. Keep activity usable.
  const startup = (async () => {
    try {
      const help = await exec("buzz", ["paseo", "inbox", "--help"], 30_000, pushAbort.signal);
      if (closed) return;
      const readHelp = help.code === 0 ? await exec("buzz", ["paseo", "inbox", "read", "--help"], 30_000, pushAbort.signal) : null;
      if (closed) return;
      snapshot.supported = help.code === 0 && help.stdout.includes("--watch") && help.stdout.includes("read") && readHelp?.code === 0;
      if (!snapshot.supported) {
        feedError = "Buzz inbox is unavailable; update the daemon and restart"; publish(); return;
      }
      start();
    } catch {
      if (!closed) { snapshot.supported = false; feedError = "Buzz inbox is unavailable; restart the daemon"; publish(); }
    }
  })();
  return {
    current: () => snapshot,
    subscribe(listener) { listeners.add(listener); listener(snapshot); return () => listeners.delete(listener); },
    markRead(root) {
      if (closed) return Promise.reject(new Error("Inbox is closed"));
      if (snapshot.supported === false) return Promise.reject(new Error("Buzz inbox is unavailable; update the daemon and restart"));
      if (!HEX.test(root)) return Promise.reject(new Error("invalid inbox thread id"));
      if (reads.has(root)) return reads.get(root);
      if (reads.size >= 8) return Promise.reject(new Error("Inbox actions are busy; try again"));
      const operation = (async () => {
        const result = await exec("buzz", ["paseo", "inbox", "read", root, "--owner", owner], 30_000, pushAbort.signal);
        if (result.code !== 0) throw new Error("Could not mark the thread read; try again");
        // Relay confirmation owns the state, avoiding a stale-write race.
        return { ok: true };
      })().finally(() => reads.delete(root));
      reads.set(root, operation);
      return operation;
    },
    async close() { closed = true; pushAbort.abort(); clearTimeout(timer); clearTimeout(health); clearTimeout(expiry); kill(child); listeners.clear(); await Promise.allSettled([startup, draining, ...reads.values()]); },
  };
}
