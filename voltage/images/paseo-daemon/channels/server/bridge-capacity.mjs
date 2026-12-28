import { createHash } from "node:crypto";

// Only enable process accounting on a cold start with the matching CLI on
// every provider path. Older bridges have no lease and cannot be counted.
export const managedAdmission = process.env.BUZZ_BRIDGE_ADMISSION === "1";
const configuredMaxBridges = Number.parseInt(process.env.BUZZ_MAX_BRIDGES ?? "", 10);
export const MAX_BRIDGES = Number.isInteger(configuredMaxBridges) && configuredMaxBridges > 0
  ? configuredMaxBridges
  : 10000;

// Race only reads. The losing continuation has no journal or dispatch access.
export async function boundedRead(read, timeoutMs = 10_000, stop) {
  const controller = new AbortController();
  const abort = () => controller.abort(new DOMException("automatic import read stopped or timed out", "TimeoutError"));
  stop?.throwIfAborted();
  if (timeoutMs <= 0) throw new DOMException("automatic import deadline expired", "TimeoutError");
  const deadline = Date.now() + timeoutMs;
  const timer = setTimeout(abort, timeoutMs);
  stop?.addEventListener("abort", abort, { once: true });
  try {
    const cancelled = new Promise((_, reject) => controller.signal.addEventListener("abort",
      () => reject(controller.signal.reason), { once: true }));
    const result = await Promise.race([read(controller.signal), cancelled]);
    if (Date.now() >= deadline) abort();
    controller.signal.throwIfAborted();
    return result;
  } finally {
    clearTimeout(timer);
    stop?.removeEventListener("abort", abort);
  }
}

/** Advisory only. Every new bridge must still acquire its own kernel lease. */
export async function bridgeCapacity(exec, signal) {
  const result = await exec("buzz", ["bridge-capacity"], 5000, signal);
  if (result.code !== 0) throw new Error("bridge capacity unavailable");
  const snapshot = JSON.parse(result.stdout);
  if (!Number.isInteger(snapshot?.limit) || snapshot.limit < 1 || !Number.isInteger(snapshot.free)
    || snapshot.free < 0 || snapshot.free > snapshot.limit
    || typeof snapshot.contention !== "string" || !/^[a-f0-9-]{36}$/.test(snapshot.contention)) {
    throw new Error("invalid bridge capacity");
  }
  return snapshot;
}

// The writer lock dies with its process. A CLI timeout or process death
// doesn't cancel daemon work, so commit reservations in a separate database
// before dispatch. Never age them out based on elapsed time.
export const reservationId = (key) => createHash("sha256").update(key).digest("hex");

// The daemon answered that its import failed, so it cannot commit later. A lost
// connection or a timeout says nothing about that, and keeps the reservation.
function daemonRejected(result) {
  if (result.code !== 1) return false;
  try {
    const { code, message } = JSON.parse(result.stderr).error;
    return code === "AGENT_IMPORT_FAILED" && !/daemon client|connection|transport|time(d )?out|no response/i.test(message);
  } catch { return false; }
}

export async function withImportLock(paseoHome, work) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(`${paseoHome}/buzz-import-lock.sqlite`);
  let journal;
  try {
    db.exec("BEGIN IMMEDIATE");
    journal = new DatabaseSync(`${paseoHome}/buzz-import-pending.sqlite`);
    journal.exec("CREATE TABLE IF NOT EXISTS pending (id TEXT PRIMARY KEY)");
    const remove = journal.prepare("DELETE FROM pending WHERE id = ?");
    const others = journal.prepare("SELECT count(*) AS n FROM pending WHERE id != ?");
    return await work({
      /** Slots held by attempts for other sessions; a retry reuses its own. */
      others: (key) => others.get(reservationId(key)).n,
      /** The `reservationId` of every unresolved attempt. */
      pending: () => new Set(journal.prepare("SELECT id FROM pending").all().map(row => row.id)),
      reconcile(sessions) {
        const pending = new Set(journal.prepare("SELECT id FROM pending").all().map(row => row.id));
        for (const session of sessions) {
          if (!pending.size) break;
          const id = reservationId(session);
          if (pending.delete(id)) remove.run(id);
        }
        return pending.size;
      },
      async dispatch(provider, sessionId, launch, { json = false } = {}) {
        const id = reservationId(`${provider}\0${sessionId}`);
        const { changes } = journal.prepare("INSERT OR IGNORE INTO pending VALUES (?)").run(id);
        // A failed spawn must never cancel a previous uncertain attempt.
        const result = await launch();
        let confirmed = result.code === 0;
        if (confirmed && json) {
          try {
            const id = JSON.parse(result.stdout)?.agentId;
            confirmed = typeof id === "string" && !!id;
          } catch { confirmed = false; }
        }
        if (confirmed || (changes && (result.notStarted || daemonRejected(result)))) remove.run(id);
        return result;
      },
    });
  } finally {
    try { journal?.close(); } finally { db.close(); }
  }
}
