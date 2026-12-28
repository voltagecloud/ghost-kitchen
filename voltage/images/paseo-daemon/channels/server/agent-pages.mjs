import { createHash } from "node:crypto";
import { setImmediate } from "node:timers/promises";

const fingerprint = ({ entries, pageInfo, sync }) => createHash("sha256")
  .update(JSON.stringify([entries, pageInfo, sync?.generation, sync?.headSeq])).digest("hex");

// An order-independent sum of what decides whether a session exists. Routine
// activity (status, usage, updatedAt) and reordering leave it unchanged.
const identity = entries => entries.reduce((sum, { agent }) => BigInt.asUintN(256, sum + BigInt(`0x${createHash("sha256")
  .update(JSON.stringify([agent.id, agent.provider, agent.persistence, agent.archivedAt, agent.metadata,
    agent.labels, agent.background, agent.cwd, agent.lastUserMessageAt, agent.activeTurn?.turnId]))
  .digest("hex")}`)), 0n);

const changed = () => new Error("Paseo history changed. Try again.");
const pending = new WeakMap();

// The host cannot abort a list RPC. Charge timed-out reads until they settle.
async function list(paseo, page) {
  const count = pending.get(paseo) ?? 0;
  if (count >= 8) throw new Error("Paseo agent reads still pending. Try again.");
  pending.set(paseo, count + 1);
  try {
    return await paseo.agents.list({ filter: { includeArchived: true, includeBackground: true }, page });
  } finally {
    pending.set(paseo, pending.get(paseo) - 1);
  }
}

// Paseo exposes opaque cursors and no snapshot, so keep only a cursor, a digest
// and the caller's reduction. A search that waited for a retry may have missed a
// change anywhere behind its cursor: `confirm` re-reads the whole list in one
// uninterrupted walk before the caller trusts that something is absent.
export function pageSearch() {
  const paused = new Map();
  return async function* pages(paseo, key, read, limit, initial) {
    const saved = paused.get(key);
    paused.delete(key);
    const resumed = saved?.paseo === paseo && saved.until > Date.now();
    const scan = resumed ? saved : { paseo, state: initial, recent: [], count: 0, sum: 0n, interval: 1 };
    const fetch = async cursor => {
      const page = await read(() => list(paseo, { limit, ...(cursor ? { cursor } : {}) }));
      const info = page?.pageInfo;
      if (!Array.isArray(page?.entries) || page.entries.length > limit ||
          page.entries.some(row => !row?.agent?.id || !(row.agent.persistence?.provider ?? row.agent.provider)) || typeof info?.hasMore !== "boolean" ||
          ((info.hasMore || cursor) && !page.entries.length) || page.error || page.reset || info.invalidated || info.incomplete ||
          page.sync?.mode === "changes" || page.sync?.reason === "cursor_expired") {
        throw new Error("incomplete Paseo agent page");
      }
      return page;
    };
    const verify = async (cursor, expected) => {
      if (fingerprint(await fetch(cursor)) !== expected) throw changed();
    };
    const pause = (message = `Searched ${scan.count} Paseo sessions. Retry to continue.`) => {
      if (paused.size >= 32) paused.delete(paused.keys().next().value);
      paused.set(key, { ...scan, until: Date.now() + 300_000 });
      throw Object.assign(new Error(message), { name: "SearchPaused" });
    };
    for (let n = 0; n < 64; n++) {
      if (n && n % 8 === 0) await setImmediate();
      let page;
      try { page = await fetch(scan.cursor); }
      catch (error) {
        if (scan.count && (error.name === "TimeoutError" || error.message?.includes("Worker search incomplete"))) pause();
        throw error;
      }
      const { hasMore, nextCursor, snapshotId, totalCount, total = totalCount } = page.pageInfo;
      if (page.pageInfo.prevCursor && page.pageInfo.prevCursor !== scan.cursor) throw changed();
      const stamp = JSON.stringify([snapshotId, total, page.sync?.generation, page.sync?.headSeq]);
      const signature = fingerprint(page);
      if (scan.partial && scan.partial !== signature) throw changed();
      if (!scan.count) Object.assign(scan, { head: signature, stamp });
      const end = scan.count + page.entries.length;
      if (stamp !== scan.stamp || (total != null && (!Number.isSafeInteger(total) ||
          (hasMore ? total <= end : total !== end)))) throw changed();
      // Brent's cycle detector backs the short recent-cursor window.
      if (hasMore && (typeof nextCursor !== "string" || !nextCursor || nextCursor.length > 4096 ||
          scan.recent.includes(nextCursor) || nextCursor === scan.anchor)) {
        throw new Error("the Paseo agent list did not advance");
      }
      const sum = BigInt.asUintN(256, scan.sum + identity(page.entries));
      // One uninterrupted search only needs its first page checked again.
      const confirm = async () => {
        if (!resumed) {
          if (scan.count) await verify(undefined, scan.head);
          return;
        }
        let cursor, seen = 0, total = 0n;
        try {
          for (let pageNumber = 1; ; pageNumber++) {
            if (pageNumber % 8 === 0) await setImmediate();
            const current = await fetch(cursor);
            const info = current.pageInfo;
            seen += current.entries.length;
            total = BigInt.asUintN(256, total + identity(current.entries));
            // Every later page is non-empty, so this also ends a cursor cycle.
            if (seen > end) throw changed();
            if (!info.hasMore) break;
            if (typeof info.nextCursor !== "string" || !info.nextCursor) throw changed();
            cursor = info.nextCursor;
          }
        } catch (error) {
          if (error.name === "TimeoutError" || error.message?.includes("Worker search incomplete")) {
            pause(`Searched ${end} Paseo sessions but could not confirm them in time. Retry to continue.`);
          }
          throw error;
        }
        if (seen !== end || total !== sum) throw changed();
      };
      const suspend = message => {
        scan.partial = signature;
        pause(message);
      };
      yield { entries: page.entries, state: scan.state, last: !hasMore, suspend, confirm };
      delete scan.partial;
      if (!hasMore) return;
      scan.count = end;
      scan.sum = sum;
      scan.cursor = nextCursor;
      scan.recent.push(nextCursor);
      if (scan.recent.length > 64) scan.recent.shift();
      if (!scan.distance || ++scan.distance >= scan.interval) {
        scan.anchor = nextCursor;
        scan.interval *= 2;
        scan.distance = 1;
      }
    }
    pause();
  };
}
