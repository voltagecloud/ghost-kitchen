import { createHash } from "node:crypto";
import { setImmediate } from "node:timers/promises";
import { THREAD_KEY } from "../shared/handoffs.mjs";
import { CHANNEL_KEY, sessionIdOf } from "../shared/threads.mjs";

// What decides whether a session exists and what it is bound to. Turn and
// recency fields (status, usage, updatedAt, active turn, last message) are left
// out, so a running agent cannot invalidate a search.
const facts = ({ agent }) => createHash("sha256").update(JSON.stringify([
  agent.id, agent.provider, agent.persistence?.provider, sessionIdOf(agent.persistence), agent.persistence?.nativeHandle,
  agent.archivedAt, agent.metadata?.[CHANNEL_KEY], agent.metadata?.[THREAD_KEY],
  ["order-up.run", "kitchen.run"].map(label => agent.labels?.[label]), agent.background, agent.cwd,
])).digest("hex");

// Order-independent: Paseo sorts by recency, so routine activity reorders rows.
const identity = entries => entries.reduce((sum, row) => BigInt.asUintN(256, sum + BigInt(`0x${facts(row)}`)), 0n);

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

// A fixed-size Bloom filter of row facts, for a confirmation that spans retries.
const BLOOM_BYTES = 256 * 1024;
const bits = digest => Array.from({ length: 7 }, (_, n) => parseInt(digest.slice(n * 8, n * 8 + 8), 16) % (BLOOM_BYTES * 8));
const remember = (bloom, digest) => { for (const bit of bits(digest)) bloom[bit >> 3] |= 1 << (bit & 7); };
const remembered = (bloom, digest) => bits(digest).every(bit => bloom[bit >> 3] & (1 << (bit & 7)));
const timedOut = error => error.name === "TimeoutError" || error.message?.includes("Worker search incomplete");

// Paseo exposes opaque cursors and no snapshot, so keep only cursors, digests
// and the caller's reduction. A search that waited for a retry may have missed a
// change anywhere behind its cursor: `confirm` walks the whole list again, in
// resumable slices, before the caller trusts that something is absent. Every
// read of either walk must still carry the first read's snapshot and totals.
export function pageSearch() {
  const paused = new Map();
  return async function* pages(paseo, key, read, limit, initial) {
    const saved = paused.get(key);
    paused.delete(key);
    const resumed = saved?.paseo === paseo && saved.until > Date.now();
    const scan = resumed ? saved : { paseo, state: initial, recent: [], count: 0, sum: 0n, seen: new Set(), interval: 1 };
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
    const pause = (message = `Searched ${scan.count} Paseo sessions. Retry to continue.`) => {
      if (paused.size >= 32) paused.delete(paused.keys().next().value);
      // A resumed search confirms with its own walk, so drop the per-row set.
      paused.set(key, { ...scan, seen: undefined, until: Date.now() + 300_000 });
      throw Object.assign(new Error(message), { name: "SearchPaused" });
    };
    // `offset` rows precede this page in its walk.
    const verify = (page, offset, cursor) => {
      const { hasMore, snapshotId, prevCursor, totalCount, total = totalCount } = page.pageInfo;
      const end = offset + page.entries.length;
      // Not sync.headSeq: it advances with activity.
      const stamp = JSON.stringify([snapshotId, total, page.sync?.generation]);
      scan.stamp ??= stamp;
      if ((prevCursor && prevCursor !== cursor) || stamp !== scan.stamp ||
          (total != null && (!Number.isSafeInteger(total) || (hasMore ? total <= end : total !== end)))) throw changed();
      return end;
    };
    // Brent's cycle detector backs the short recent-cursor window.
    const advance = (walk, cursor) => {
      if (typeof cursor !== "string" || !cursor || cursor.length > 4096 ||
          walk.recent.includes(cursor) || cursor === walk.anchor) {
        throw new Error("the Paseo agent list did not advance");
      }
      return () => {
        walk.cursor = cursor;
        walk.recent.push(cursor);
        if (walk.recent.length > 64) walk.recent.shift();
        if (!walk.distance || ++walk.distance >= walk.interval) {
          walk.anchor = cursor;
          walk.interval *= 2;
          walk.distance = 1;
        }
      };
    };
    for (let n = 0; n < 64; n++) {
      if (n && n % 8 === 0) await setImmediate();
      let page;
      try { page = await fetch(scan.cursor); }
      catch (error) {
        if (scan.count && timedOut(error)) pause();
        throw error;
      }
      const { hasMore, nextCursor } = page.pageInfo;
      const signature = identity(page.entries);
      if (scan.partial !== undefined && scan.partial !== signature) throw changed();
      const end = verify(page, scan.count, scan.cursor);
      const commit = hasMore ? advance(scan, nextCursor) : undefined;
      const sum = BigInt.asUintN(256, scan.sum + signature);
      const rows = page.entries.map(facts);
      // Anything new or rebound sorts to the head, so it is read again after
      // each complete walk. A searched row that moved up is not a change.
      const head = async (known, single) => {
        const first = await fetch();
        verify(first, 0);
        if (first.pageInfo.hasMore === single || !first.entries.every(row => known(facts(row)))) throw changed();
      };
      const walk = async () => {
        const check = scan.check ??= { count: 0, sum: 0n, recent: [], interval: 1, bloom: new Uint8Array(BLOOM_BYTES) };
        for (let pages = 0; !check.done; pages++) {
          if (pages === 64) pause(`Confirmed ${check.count} of ${end} Paseo sessions. Retry to continue.`);
          if (pages && pages % 8 === 0) await setImmediate();
          const current = await fetch(check.cursor);
          const next = verify(current, check.count, check.cursor);
          if (next > end) throw changed();
          const more = current.pageInfo.hasMore;
          const step = more ? advance(check, current.pageInfo.nextCursor) : undefined;
          for (const row of current.entries) remember(check.bloom, facts(row));
          check.sum = BigInt.asUintN(256, check.sum + identity(current.entries));
          check.count = next;
          if (more) step();
          else check.done = true;
        }
        if (check.count !== end || check.sum !== sum) throw changed();
        await head(row => remembered(check.bloom, row), !scan.count && !hasMore);
      };
      const confirm = async () => {
        if (!resumed && !scan.count) return;
        try {
          if (resumed) return await walk();
          const current = rows.reduce((seen, row) => seen.add(row), new Set(scan.seen));
          await head(row => current.has(row), false);
        } catch (error) {
          if (timedOut(error)) pause(`Searched ${end} Paseo sessions but could not confirm them in time. Retry to continue.`);
          throw error;
        }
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
      if (!resumed) for (const row of rows) scan.seen.add(row);
      commit();
    }
    pause();
  };
}
