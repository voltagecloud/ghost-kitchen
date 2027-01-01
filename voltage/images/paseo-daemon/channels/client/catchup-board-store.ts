// Shared viewer-scoped catch-up state store across `BoardSidebar` and `CatchupBoardScreen`.
// Serializes per-key check/reopen RPCs, fences background polls against concurrent mutations,
// and guards overlapping thread navigation so stale responses never overwrite newer intent.

import type { PluginClientContext, PluginScreenProps } from "@getpaseo/plugin/client";
import {
  catchupCheck,
  catchupState,
  catchupUncheck,
  threadOpen,
  type CatchupStateSnapshot,
} from "../shared/contracts";
import {
  cleanReceiptText,
  hasBlockingBlock,
  acknowledgementKey,
  keepsSeenResult,
  type buildGhostKitchenCatchupBoard,
} from "../shared/catchup-board.mjs";

const MAX_LOAD_ERROR_LEN = 160;

function formatSafeLoadError(cause: unknown): string {
  if (cause instanceof Error) {
    const safe = cleanReceiptText(cause.message, MAX_LOAD_ERROR_LEN);
    if (safe) return safe;
  }
  return "Could not load catch-up state.";
}

export type BoardCard = ReturnType<typeof buildGhostKitchenCatchupBoard>["cards"][number];

type PendingMutation =
  | { opId: number; kind: "check"; checkedAtMs: number; watermarkId: string | null }
  | { opId: number; kind: "uncheck" };

export type BoardStoreSnapshot = {
  confirmed: CatchupStateSnapshot | null;
  effective: CatchupStateSnapshot | null;
  loaded: boolean;
  busyKeys: ReadonlySet<string>;
  error: string | null;
  loadError: string | null;
};

function computeEffective(
  confirmed: CatchupStateSnapshot | null,
  pending: ReadonlyMap<string, PendingMutation>,
): CatchupStateSnapshot | null {
  if (!confirmed && pending.size === 0) return null;
  const checked: Record<string, number> = { ...(confirmed?.checked ?? {}) };
  const watermarks: Record<string, string> = { ...(confirmed?.watermarks ?? {}) };
  let updatedAt = confirmed?.updatedAt ?? 0;
  for (const [threadKey, op] of pending.entries()) {
    const key = op.kind === "check" ? acknowledgementKey(threadKey, op.watermarkId) : threadKey;
    if (op.kind === "check") {
      const keep = keepsSeenResult(key, checked[key] ?? 0, watermarks[key], op.checkedAtMs, op.watermarkId);
      checked[key] = Math.max(checked[key] ?? 0, op.checkedAtMs);
      if (!keep) {
        if (op.watermarkId) watermarks[key] = op.watermarkId;
        else delete watermarks[key];
      }
      updatedAt = Math.max(updatedAt, op.checkedAtMs);
    } else {
      delete checked[key];
      delete watermarks[key];
    }
  }
  return {
    checked,
    watermarks,
    updatedAt,
    orderUp: confirmed?.orderUp ?? null,
  };
}

export function createBoardClientStore(client: PluginClientContext) {
  let confirmed: CatchupStateSnapshot | null = null;
  let loaded = false;
  let error: string | null = null;
  let loadError: string | null = null;
  let refreshSeq = 0;
  let outageGen = 0;
  let actionErrorGen = 0;
  let mutationGen = 0;
  let nextOpId = 0;
  let openSeq = 0;
  let disposed = false;
  let pollTimer: ReturnType<typeof setInterval> | null = null;

  const pending = new Map<string, PendingMutation>();
  const latestOpByKey = new Map<string, number>();
  const keyChains = new Map<string, Promise<void>>();
  const busyOpCounts = new Map<string, number>();
  const listeners = new Set<() => void>();

  let snapshot: BoardStoreSnapshot = {
    confirmed: null,
    effective: null,
    loaded: false,
    busyKeys: new Set<string>(),
    error: null,
    loadError: null,
  };

  function rebuild() {
    const busyKeys = new Set<string>();
    for (const [key, count] of busyOpCounts.entries()) {
      if (count > 0) busyKeys.add(key);
    }
    snapshot = {
      confirmed,
      effective: computeEffective(confirmed, pending),
      loaded,
      busyKeys,
      error,
      loadError,
    };
    for (const listener of listeners) listener();
  }

  function addBusy(key: string) {
    busyOpCounts.set(key, (busyOpCounts.get(key) ?? 0) + 1);
  }

  function removeBusy(key: string) {
    const next = (busyOpCounts.get(key) ?? 0) - 1;
    if (next <= 0) busyOpCounts.delete(key);
    else busyOpCounts.set(key, next);
  }

  function enqueueKeyMutation(key: string, task: () => Promise<void>): Promise<void> {
    const previous = keyChains.get(key);
    const run = previous ? previous.catch(() => undefined).then(task) : task();
    const tracked = run.catch(() => undefined).finally(() => {
      if (keyChains.get(key) === tracked) {
        keyChains.delete(key);
      }
    });
    keyChains.set(key, tracked);
    return run;
  }

  function setActionError(message: string) {
    actionErrorGen += 1;
    error = message;
  }

  async function refresh() {
    if (disposed) return;
    const mySeq = ++refreshSeq;
    const myMutGen = mutationGen;
    const myErrorGen = actionErrorGen;
    try {
      const next = await client.rpc(catchupState, {});
      if (disposed) return;
      // Fence: discard stale poll responses if a newer refresh or any mutation ran while in flight.
      // If an initial read or recovery read (`loadError !== null`) was superseded by a concurrent
      // mutation, immediately retry so persisted state loads and `loadError` clears cleanly.
      if (mySeq !== refreshSeq || myMutGen !== mutationGen) {
        if ((!loaded || loadError !== null) && mySeq === refreshSeq && !disposed) {
          void refresh();
        }
        return;
      }
      confirmed = {
        checked: { ...(next.checked ?? {}) },
        watermarks: { ...(next.watermarks ?? {}) },
        updatedAt: next.updatedAt,
        orderUp: next.orderUp ?? null,
      };
      loaded = true;
      loadError = null;
      // Clear older transient action errors once a newer healthy refresh succeeds, without letting
      // an older in-flight read erase a newer action error that occurred while it was pending.
      if (actionErrorGen === myErrorGen) {
        error = null;
      }
      rebuild();
    } catch (cause) {
      if (disposed) return;
      if (mySeq !== refreshSeq) return;
      outageGen += 1;
      loadError = formatSafeLoadError(cause);
      rebuild();
    }
  }

  function ensurePolling() {
    if (disposed || pollTimer !== null || listeners.size === 0) return;
    void refresh();
    pollTimer = setInterval(() => {
      void refresh();
    }, 15_000);
  }

  function stopPollingIfIdle() {
    if (listeners.size === 0 && pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function subscribe(listener: () => void) {
    listeners.add(listener);
    ensurePolling();
    return () => {
      listeners.delete(listener);
      stopPollingIfIdle();
    };
  }

  function check(
    card: Pick<BoardCard, "key" | "channel" | "root" | "activityMs" | "watermarkId"> & {
      blocks?: BoardCard["blocks"];
    },
    watermark?: { activityMs: number; watermarkId: string | null },
  ): Promise<void> {
    if (loadError !== null) return Promise.resolve();
    if (hasBlockingBlock(card.blocks)) return Promise.resolve();
    const activityMs = watermark ? watermark.activityMs : card.activityMs;
    const watermarkId = watermark ? watermark.watermarkId : card.watermarkId;
    if (!activityMs || activityMs <= 0) return Promise.resolve();
    const opId = ++nextOpId;
    const startOutageGen = outageGen;
    mutationGen += 1;
    latestOpByKey.set(card.key, opId);
    pending.set(card.key, {
      opId,
      kind: "check",
      checkedAtMs: activityMs,
      watermarkId: watermarkId ?? null,
    });
    addBusy(card.key);
    error = null;
    rebuild();

    return enqueueKeyMutation(card.key, async () => {
      try {
        if (disposed || latestOpByKey.get(card.key) !== opId) return;
        if (loadError !== null || outageGen !== startOutageGen) {
          if (pending.get(card.key)?.opId === opId) {
            pending.delete(card.key);
          }
          return;
        }
        const res = await client.rpc(catchupCheck, {
          channel: card.channel,
          root: card.root,
          checkedAtMs: activityMs,
          watermarkId: watermarkId ?? null,
        });
        if (disposed) return;
        mutationGen += 1;
        const base = confirmed ?? { checked: {}, watermarks: {}, updatedAt: 0, orderUp: null };
        const nextChecked = { ...base.checked, [res.key]: res.checkedAtMs };
        const nextWatermarks = { ...base.watermarks };
        if (res.watermarkId) nextWatermarks[res.key] = res.watermarkId;
        else delete nextWatermarks[res.key];
        confirmed = {
          ...base,
          checked: nextChecked,
          watermarks: nextWatermarks,
          updatedAt: Math.max(base.updatedAt, res.checkedAtMs),
        };
        if (latestOpByKey.get(card.key) === opId && pending.get(card.key)?.opId === opId) {
          pending.delete(card.key);
        }
        rebuild();
      } catch (cause) {
        if (disposed) return;
        if (latestOpByKey.get(card.key) === opId) {
          if (pending.get(card.key)?.opId === opId) {
            pending.delete(card.key);
          }
          setActionError(cause instanceof Error ? cause.message : "Could not save checkmark.");
          rebuild();
        }
      } finally {
        if (!disposed) {
          removeBusy(card.key);
          rebuild();
        }
      }
    });
  }

  function uncheck(card: Pick<BoardCard, "key" | "channel" | "root">): Promise<void> {
    if (loadError !== null) return Promise.resolve();
    const opId = ++nextOpId;
    const startOutageGen = outageGen;
    mutationGen += 1;
    latestOpByKey.set(card.key, opId);
    pending.set(card.key, { opId, kind: "uncheck" });
    addBusy(card.key);
    error = null;
    rebuild();

    return enqueueKeyMutation(card.key, async () => {
      try {
        if (disposed || latestOpByKey.get(card.key) !== opId) return;
        if (loadError !== null || outageGen !== startOutageGen) {
          if (pending.get(card.key)?.opId === opId) {
            pending.delete(card.key);
          }
          return;
        }
        const res = await client.rpc(catchupUncheck, {
          channel: card.channel,
          root: card.root,
        });
        if (disposed) return;
        mutationGen += 1;
        const base = confirmed ?? { checked: {}, watermarks: {}, updatedAt: 0, orderUp: null };
        const nextChecked = { ...base.checked };
        const nextWatermarks = { ...base.watermarks };
        delete nextChecked[res.key];
        delete nextWatermarks[res.key];
        confirmed = {
          ...base,
          checked: nextChecked,
          watermarks: nextWatermarks,
        };
        if (latestOpByKey.get(card.key) === opId && pending.get(card.key)?.opId === opId) {
          pending.delete(card.key);
        }
        rebuild();
      } catch (cause) {
        if (disposed) return;
        if (latestOpByKey.get(card.key) === opId) {
          if (pending.get(card.key)?.opId === opId) {
            pending.delete(card.key);
          }
          setActionError(cause instanceof Error ? cause.message : "Could not reopen item.");
          rebuild();
        }
      } finally {
        if (!disposed) {
          removeBusy(card.key);
          rebuild();
        }
      }
    });
  }

  async function openThread(
    card: BoardCard,
    navigation: PluginScreenProps["navigation"],
  ) {
    if (!card.channel || !card.root) return;
    if (!navigation) {
      setActionError("This Paseo client cannot open sessions; update the app.");
      rebuild();
      return;
    }
    // Capture displayed watermark, outage generation, and key op generation before opening, and
    // acknowledge ONLY after both `thread.open` and `navigation.openAgent` succeed without being
    // superseded or crossing a state-load failure/Retry boundary.
    const myOpenSeq = ++openSeq;
    const startOpId = latestOpByKey.get(card.key) ?? 0;
    const startOutageGen = outageGen;
    const stateLoadUnavailable = loadError !== null;
    const capturedWatermark =
      !stateLoadUnavailable &&
      (card.canCheck || card.newResult) &&
      !hasBlockingBlock(card.blocks) &&
      card.activityMs > 0
        ? card.newResult ?? { activityMs: card.activityMs, watermarkId: card.watermarkId }
        : null;
    addBusy(card.key);
    error = null;
    rebuild();
    let opened = false;
    try {
      const { agentId } = await client.rpc(threadOpen, {
        channel: card.channel,
        root: card.root,
      });
      if (disposed || myOpenSeq !== openSeq) return;
      await Promise.resolve(navigation.openAgent({ agentId }));
      if (disposed || myOpenSeq !== openSeq) return;
      opened = true;
    } catch (cause) {
      if (disposed || myOpenSeq !== openSeq) return;
      setActionError(cause instanceof Error ? cause.message : "Could not open thread.");
      rebuild();
      return;
    } finally {
      if (!disposed) {
        removeBusy(card.key);
        rebuild();
      }
    }
    if (
      opened &&
      capturedWatermark &&
      loadError === null &&
      outageGen === startOutageGen &&
      !disposed &&
      myOpenSeq === openSeq &&
      (latestOpByKey.get(card.key) ?? 0) === startOpId
    ) {
      void check(card, capturedWatermark);
    }
  }

  function dispose() {
    disposed = true;
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
    listeners.clear();
  }

  return {
    subscribe,
    getSnapshot: () => snapshot,
    refresh,
    check,
    uncheck,
    openThread,
    dispose,
  };
}
