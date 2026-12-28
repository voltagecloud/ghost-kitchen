import { createHash } from "node:crypto";
import { setImmediate } from "node:timers/promises";

const fingerprint = ({ entries, pageInfo, sync }) => createHash("sha256")
  .update(JSON.stringify([entries, pageInfo, sync?.generation, sync?.headSeq])).digest("hex");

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

// Paseo exposes opaque cursors. Keep only page boundaries and the caller's
// reduction. Revalidate the page fingerprint before resuming within a page.
export function pageSearch() {
  const paused = new Map();
  return async function* pages(paseo, key, read, limit, initial) {
    const saved = paused.get(key);
    paused.delete(key);
    const scan = saved?.paseo === paseo && saved.until > Date.now() ? saved :
      { paseo, state: initial, recent: [], count: 0, interval: 1 };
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
    if (scan.count) {
      await verify(undefined, scan.head);
      if (scan.previous) await verify(scan.previous, scan.boundary);
    }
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
      if (!hasMore && scan.count) await verify(undefined, scan.head);
      const suspend = message => {
        scan.partial = signature;
        pause(message);
      };
      yield { entries: page.entries, state: scan.state, last: !hasMore, suspend };
      delete scan.partial;
      if (!hasMore) return;
      scan.count += page.entries.length;
      scan.previous = scan.cursor;
      scan.boundary = signature;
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
