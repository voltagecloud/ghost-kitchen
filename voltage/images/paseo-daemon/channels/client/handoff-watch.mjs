import { summarizeHandoff } from "../shared/handoffs.mjs";

export const MAX_LIVE_CARDS = 16;
export const REFRESH_DELAY_MS = 1200;
const PAGE = 40;
const OLDER_PAGES = 2;

export const UNAVAILABLE = "This delegated session is unavailable.";
export const REFRESH_FAILED = "Could not refresh the delegated session.";
export const PAUSED = "Live updates paused.";

/** Live subscriptions held by mounted cards, shared by every card. */
const liveSlots = { used: 0, max: MAX_LIVE_CARDS };

/**
 * Keep one handoff card current: read the child's latest timeline rows after
 * each change, once per epoch also the older rows a long turn pushed out, and
 * report `{ progress, epoch, error }` through `onState`. A failed read keeps
 * what was verified for the current epoch and is retried by the next change.
 * `options.seed`, a state this watch reported for the same child and parent,
 * carries that progress into a manual refresh. Returns the cleanup, which
 * releases every subscription.
 */
export function watchHandoff(paseo, childId, parentId, onState, options = {}) {
  const slots = options.slots ?? liveSlots;
  const delayMs = options.delayMs ?? REFRESH_DELAY_MS;
  const child = paseo.agents.ref(childId);
  let released = false;
  let reading = false;
  let dirty = false;
  let timer;
  let progress = options.seed?.progress ?? null;
  let epoch = progress ? options.seed.epoch : undefined;
  let backfilled;
  let connected = false;

  const publish = (error) => {
    if (!released) onState({ progress, epoch, error });
  };
  const live = () => (connected ? null : PAUSED);
  const schedule = () => {
    if (released) return;
    if (reading) {
      dirty = true;
    } else if (timer === undefined) {
      timer = setTimeout(() => { timer = undefined; void read(); }, delayMs);
    }
  };
  const read = async () => {
    if (released) return;
    reading = true;
    try {
      const page = await child.timeline.refetch({ direction: "tail", limit: PAGE });
      if (released) return;
      if (page.error) {
        publish(REFRESH_FAILED);
        return;
      }
      if (!page.agent || page.agent.labels?.["paseo.parent-agent-id"] !== parentId) {
        progress = null;
        publish(UNAVAILABLE);
        return;
      }
      if (epoch !== page.epoch) {
        progress = null;
        backfilled = undefined;
      }
      epoch = page.epoch;
      progress = summarizeHandoff(page.agent, page.entries, progress);
      publish(live());
      // Read a bounded window of older rows once per epoch, and again while
      // no thread link is known: a long turn or a burst of rows can push the
      // link or an earlier pull request out of the tail.
      if (page.hasOlder && (backfilled !== epoch || !progress.thread)) {
        let cursor = page.startCursor;
        const olderRows = [];
        for (let n = 0; n < OLDER_PAGES && cursor; n++) {
          const older = await child.timeline.refetch({ direction: "before", cursor, limit: PAGE });
          if (released) return;
          if (older.error) throw new Error(older.error);
          // The timeline was replaced while reading; the next read starts over.
          if (older.epoch !== epoch || older.reset) return;
          olderRows.unshift(...older.entries);
          cursor = older.hasOlder ? older.startCursor : null;
        }
        backfilled = epoch;
        progress = summarizeHandoff(page.agent, [...olderRows, ...page.entries], progress);
        publish(live());
      }
    } catch {
      publish(REFRESH_FAILED);
    } finally {
      reading = false;
      if (dirty) {
        dirty = false;
        schedule();
      }
    }
  };

  // Bound live subscriptions on timelines with many historical delegations.
  // A card over the cap, or whose subscription failed, shows a snapshot and
  // refreshes on demand; a failed subscription frees its slot.
  let subscribed = slots.used < slots.max;
  let offAgent;
  let offTimeline;
  const unsubscribe = () => {
    if (!subscribed) return;
    subscribed = false;
    connected = false;
    slots.used -= 1;
    offAgent?.();
    offTimeline?.();
  };
  if (subscribed) {
    slots.used += 1;
    connected = true;
    offAgent = child.subscribe(schedule);
    offTimeline = child.timeline.subscribe(({ event }) => {
      if (event.type === "error") {
        unsubscribe();
        publish(PAUSED);
      } else {
        schedule();
      }
    });
  }
  if (offTimeline?.ready) {
    void offTimeline.ready.then(schedule, () => { unsubscribe(); schedule(); });
  } else {
    schedule();
  }
  return () => {
    released = true;
    clearTimeout(timer);
    unsubscribe();
  };
}
