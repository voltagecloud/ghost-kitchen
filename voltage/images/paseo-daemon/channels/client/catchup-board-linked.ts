// Authenticated per-thread Order Up `linkedRuns` consumer and verified Engineering web drill-down
// helpers for Ghost Kitchen's top-level Catch-up Board.
//
// Trust boundary:
// - Never calls any RPC unless the daemon exports `contracts.linkedRuns` (standalone/default builds
//   use `useNoLinkedRuns`, returning `linkedBindings: undefined` with zero RPCs).
// - Reuses `linkedGoals` (`./linked-goals.tsx`) and a single shared eligibility/uniqueness evaluator
//   for BOTH projection and pre-dispatch re-authorization (viewer, epoch, generation, freshness,
//   unambiguous canPost, non-viewer decision isolation, and route/runId uniqueness).
// - Never assumes cross-plugin `openScreen` (Paseo 0.21/0.22 `openScreen` is same-plugin only);
//   Engineering deep links reject loopback hosts, credentials, query/fragment, and reserved API/Fleet
//   paths, falling back to the standalone `order up` plugin in the Paseo sidebar.

import * as paseoClient from "@getpaseo/plugin/client";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import type { ActivitySnapshot } from "../shared/contracts";
import {
  isLoopbackHost,
  isVisibleBoardThread,
  normalizedThreadKey,
  sanitizeExternalUrl,
} from "../shared/catchup-board.mjs";
import { freshness } from "../shared/thread-status.mjs";
import { routeOf } from "../shared/thread-view.mjs";
import { PROVIDER } from "../shared/threads.mjs";
import { useNowSecs } from "./clock";
import { linkedGoals, type GoalRead } from "./linked-goals";

const MAX_WATCHED_ROUTES = 64;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const RESERVED_ROOT_SEGMENTS = new Set(["api", "fleet", "events", "fragments", "assets"]);

export type EngineeringDestination = {
  readonly id: "pass" | "builder" | "health" | "evals" | "providers";
  readonly label: string;
  readonly url: string;
};

export type BoardRunOpener = {
  readonly checking: boolean;
  readonly open: () => void;
};

export type VerifiedBoardBinding = {
  readonly viewer: string;
  readonly epoch: string;
  readonly channel: string;
  readonly root: string;
  readonly runId: string;
  readonly state: "pending" | "running" | "waiting" | "succeeded" | "failed" | "cancelled";
  /** True when a non-viewer waiting decision is neutrally projected as `running` (never implies active work/stall). */
  readonly maskedWait?: boolean;
  readonly step?: string | null;
  readonly blocker?: string | null;
  readonly outcome?: string | null;
  readonly updatedAt?: string | null;
  readonly prUrl?: string | null;
  /** Affirmative open & unmerged PR evidence preserved even when non-viewer `review` grants are stripped. */
  readonly prOpenUnmerged?: boolean;
  readonly review?: GoalRead["bindings"][number]["review"];
};

export type BoardLinkedResult = {
  readonly linkedBindings: readonly VerifiedBoardBinding[] | null | undefined;
  readonly runOpeners: ReadonlyMap<string, BoardRunOpener>;
  readonly runOpenError: string | null;
};

export type LinkedReadInput = {
  parentId: string;
  channel: string;
  root: string;
  generation: number;
};

export type SharedReadStream = {
  watch(input: LinkedReadInput, listener: () => void): () => void;
  peek(input: LinkedReadInput): GoalRead | null;
  /** Latest raw authorization response returned by `fetchRead` for this route (`undefined` before an open reread). */
  peekLatest?: (input: LinkedReadInput) => GoalRead | null | undefined;
  /** Reset cached authorization response before starting a new non-in-flight open attempt. */
  clearLatest?: (input: LinkedReadInput) => void;
  revoke(channel: string): void;
  onOpenError?: (listener: (error: { channel: string; generation: number } | null) => void) => () => void;
};

export type HostAgentGroup = {
  readonly key: string;
  readonly items: ReadonlyArray<{ readonly id: string }>;
};

export type UseBoardLinkedRuns = {
  (hostId: string): BoardLinkedResult;
  revoke?: (channel: string) => void;
};

const EMPTY_OPENERS: ReadonlyMap<string, BoardRunOpener> = new Map();
const EMPTY_RESULT: BoardLinkedResult = Object.freeze({
  linkedBindings: null,
  runOpeners: EMPTY_OPENERS,
  runOpenError: null,
});

const NO_FEED: BoardLinkedResult = Object.freeze({ ...EMPTY_RESULT, linkedBindings: undefined });

/** Default GK-only fallback: zero RPCs, zero subscriptions. */
export const useNoLinkedRuns: UseBoardLinkedRuns = () => NO_FEED;

function hasReservedRootSegment(pathname: string): boolean {
  const segments = pathname
    .split("/")
    .filter(Boolean)
    .map((segment) => segment.toLowerCase());
  return segments.some((segment) => RESERVED_ROOT_SEGMENTS.has(segment));
}

/**
 * Normalizes an external Order Up web root URL:
 * - preserves legitimate deployment path prefixes (e.g. `/ops/`)
 * - rejects loopback hosts (which would target the viewing device's loopback interface)
 * - rejects reserved API/Fleet/internal path segments (`/api`, `/fleet`, `/events`, `/fragments`, `/assets`)
 * - excludes credentials, query strings, and fragments.
 */
export function normalizeOrderUpWebRoot(webUrl: string | null | undefined): string | null {
  const safe = sanitizeExternalUrl(webUrl);
  if (!safe) return null;
  try {
    const base = new URL(safe);
    if (
      (base.protocol !== "https:" && base.protocol !== "http:") ||
      base.username ||
      base.password ||
      isLoopbackHost(base.hostname) ||
      hasReservedRootSegment(base.pathname)
    ) {
      return null;
    }
    return `${base.origin}${base.pathname.replace(/\/+$/, "")}/`;
  } catch {
    return null;
  }
}

/**
 * Strips credentials, query strings, and fragments from an external http/https URL so neither
 * opened nor copied fallback links leak query tokens or fragments.
 */
export function sanitizeLinkForDisplay(raw: string | null | undefined): string | null {
  const safe = sanitizeExternalUrl(raw);
  if (!safe) return null;
  try {
    const parsed = new URL(safe);
    if (
      (parsed.protocol !== "https:" && parsed.protocol !== "http:") ||
      parsed.username ||
      parsed.password ||
      isLoopbackHost(parsed.hostname)
    ) {
      return null;
    }
    return `${parsed.origin}${parsed.pathname}`;
  } catch {
    return null;
  }
}

/**
 * Derives verified Order Up Engineering HTML web destinations (`Pass`, `Builder`, `Health`, `Evals`,
 * `Providers`) from a normalized external root URL. Never links loopback hosts, API routes, or a
 * nonexistent `/fleet` HTML page. Returns `[]` when absent or rejected.
 */
export function buildEngineeringDestinations(webUrl: string | null | undefined): EngineeringDestination[] {
  const normalizedBase = normalizeOrderUpWebRoot(webUrl);
  if (!normalizedBase) return [];
  const base = new URL(normalizedBase);
  const routes: ReadonlyArray<{ id: EngineeringDestination["id"]; label: string; path: string }> = [
    { id: "pass", label: "Pass", path: "" },
    { id: "builder", label: "Builder", path: "builder/" },
    { id: "health", label: "Health", path: "health" },
    { id: "evals", label: "Evals", path: "evals" },
    { id: "providers", label: "Providers", path: "providers" },
  ];
  const out: EngineeringDestination[] = [];
  for (const route of routes) {
    try {
      const target = new URL(route.path, normalizedBase);
      if (
        target.origin !== base.origin ||
        target.protocol !== base.protocol ||
        target.username ||
        target.password ||
        target.search ||
        target.hash
      ) {
        continue;
      }
      out.push({ id: route.id, label: route.label, url: target.toString() });
    } catch {
      continue;
    }
  }
  return out;
}

export type AgentRouteSnapshot = {
  provider?: string;
  status?: string;
  archivedAt?: string | null;
  background?: boolean;
  metadata?: unknown;
};

/**
 * Live `buzz-threads` parent-session grouping key matching `channels/shared/status.mjs`:
 * excludes closed, archived, and background sessions so closed sessions never suppress a live
 * replacement as ambiguous or trigger unnecessary reads.
 */
export function threadParentGroupKey(agent: AgentRouteSnapshot): string | null {
  if (
    agent.provider !== PROVIDER ||
    agent.status === "closed" ||
    agent.archivedAt ||
    agent.background
  ) {
    return null;
  }
  const route = routeOf(agent.metadata);
  if (!route) return null;
  return JSON.stringify([route.channel.toLowerCase(), route.root.toLowerCase()]);
}

/**
 * Maps grouped live `buzz-threads` sessions to strictly unique `(channel, root) -> parentId` pairs.
 * Any route with 2+ live sessions is dropped fail-closed as ambiguous.
 */
export function selectUniqueThreadParents(
  groups: ReadonlyArray<HostAgentGroup>,
): Map<string, string> {
  const parents = new Map<string, string>();
  const ambiguous = new Set<string>();
  for (const group of groups) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(group.key);
    } catch {
      continue;
    }
    if (!Array.isArray(parsed) || parsed.length !== 2) continue;
    const [channel, root] = parsed;
    if (typeof channel !== "string" || typeof root !== "string") continue;
    const tKey = normalizedThreadKey(channel, root);
    if (!tKey) continue;
    if (group.items.length !== 1 || typeof group.items[0]?.id !== "string" || !group.items[0].id) {
      ambiguous.add(tKey);
      parents.delete(tKey);
      continue;
    }
    if (ambiguous.has(tKey) || parents.has(tKey)) {
      ambiguous.add(tKey);
      parents.delete(tKey);
      continue;
    }
    parents.set(tKey, group.items[0].id);
  }
  return parents;
}

type EvaluatedLinkEntry = {
  readonly tKey: string;
  readonly input: LinkedReadInput;
  readonly channel: string;
  readonly generation: number;
  readonly binding: VerifiedBoardBinding;
  readonly goal: ReturnType<typeof linkedGoals>[number];
};

/**
 * Single shared eligibility & uniqueness evaluator used by BOTH board projection and pre-dispatch
 * `stillAllowed()` revalidation so projection and click-time dispatch enforce identical rules.
 */
function evaluateVerifiedBoardLinks({
  activity,
  reads,
  nowSecs,
  currentGeneration,
}: {
  activity: ActivitySnapshot | null;
  reads: ReadonlyArray<LinkedReadInput & { read: GoalRead | null }>;
  nowSecs: number;
  currentGeneration: (channel: string) => number;
}): Map<string, EvaluatedLinkEntry> {
  const unique = new Map<string, EvaluatedLinkEntry>();
  if (
    !activity ||
    activity.status !== "live" ||
    !activity.viewer ||
    !activity.marker?.epoch ||
    freshness(activity, nowSecs).stale
  ) {
    return unique;
  }

  // Reject channels with conflicting `canPost` entries in the activity snapshot.
  const channelPerms = new Map<string, boolean>();
  const conflicted = new Set<string>();
  for (const ch of activity.channels ?? []) {
    if (typeof ch?.channel !== "string") continue;
    const id = ch.channel.toLowerCase();
    const canPost = ch.canPost === true;
    if (channelPerms.has(id) && channelPerms.get(id) !== canPost) {
      conflicted.add(id);
    } else {
      channelPerms.set(id, canPost);
    }
  }

  const candidates: Array<EvaluatedLinkEntry & { runKey: string }> = [];
  const routeCounts = new Map<string, number>();
  const runCounts = new Map<string, number>();

  for (const entry of reads) {
    const { parentId, channel, root, generation, read } = entry;
    const chId = channel.toLowerCase();
    if (conflicted.has(chId) || channelPerms.get(chId) !== true) continue;
    if (currentGeneration(channel) !== generation) continue;
    if (!read || read.generation !== generation) continue;

    const goals = linkedGoals(parentId, { channel, root }, activity, read, nowSecs);
    if (goals.length === 0) continue;

    const bindingsByChild = new Map(read.bindings.map((b) => [b.childId, b]));
    const tKey = normalizedThreadKey(channel, root);

    for (const goal of goals) {
      const rawBinding = bindingsByChild.get(goal.childId);
      if (!rawBinding?.runId || !UUID_RE.test(rawBinding.runId)) continue;
      const runKey = rawBinding.runId.toLowerCase();
      routeCounts.set(tKey, (routeCounts.get(tKey) ?? 0) + 1);
      runCounts.set(runKey, (runCounts.get(runKey) ?? 0) + 1);

      // Isolate non-viewer waiting decisions: never page THIS viewer or leak another user's question.
      const isViewerDecision = goal.state === "waiting" && goal.mine;
      const isMaskedWait = goal.state === "waiting" && !isViewerDecision;
      const projectedState: VerifiedBoardBinding["state"] = isMaskedWait ? "running" : goal.state;
      const blocker = isViewerDecision
        ? (goal.question ?? goal.blocker ?? null)
        : goal.state === "waiting"
          ? null
          : (goal.blocker ?? null);

      const prUrl = sanitizeLinkForDisplay(rawBinding.prUrl);
      const prOpenUnmerged =
        projectedState === "succeeded" &&
        prUrl !== null &&
        rawBinding.review?.state === "open" &&
        rawBinding.review?.merged === false;

      candidates.push({
        tKey,
        runKey,
        input: { parentId, channel, root, generation },
        channel,
        generation,
        binding: {
          viewer: read.viewer,
          epoch: read.epoch,
          channel: read.channel,
          root: read.root,
          runId: rawBinding.runId,
          state: projectedState,
          ...(isMaskedWait ? { maskedWait: true } : {}),
          step: isMaskedWait ? null : goal.step,
          blocker,
          outcome: isMaskedWait ? null : goal.outcome,
          updatedAt: goal.updatedAt,
          prUrl,
          prOpenUnmerged,
          review: isMaskedWait ? null : rawBinding.review?.assignee === read.viewer ? rawBinding.review : null,
        },
        goal,
      });
    }
  }

  for (const item of candidates) {
    if (routeCounts.get(item.tKey) !== 1 || runCounts.get(item.runKey) !== 1) continue;
    unique.set(item.tKey, item);
  }
  return unique;
}

/**
 * Projects verified `GoalRead` snapshots into Catch-up Board `VerifiedBoardBinding[]` and
 * re-authorized `runOpeners`. Enforces identical viewer/epoch/channel-write authority, non-viewer
 * decision isolation, and board-level route/runId uniqueness both at projection and immediately
 * before dispatch via `readCurrentReads`.
 */
export function projectVerifiedBoardLinks({
  activity,
  reads,
  nowSecs,
  getActivity,
  isStillMounted,
  currentGeneration,
  readCurrentReads = () => reads,
  readLatestAuthForTarget,
  onBeforeOpen,
  nowSecsFn = () => Math.floor(Date.now() / 1000),
}: {
  activity: ActivitySnapshot | null;
  reads: ReadonlyArray<LinkedReadInput & { read: GoalRead | null }>;
  nowSecs: number;
  getActivity: () => ActivitySnapshot | null;
  isStillMounted: () => boolean;
  currentGeneration: (channel: string) => number;
  readCurrentReads?: () => ReadonlyArray<LinkedReadInput & { read: GoalRead | null }>;
  readLatestAuthForTarget?: (target: LinkedReadInput) => GoalRead | null | undefined;
  onBeforeOpen?: (input: LinkedReadInput) => void;
  nowSecsFn?: () => number;
}): {
  linkedBindings: VerifiedBoardBinding[];
  runOpeners: Map<string, BoardRunOpener>;
} {
  const uniqueEntries = evaluateVerifiedBoardLinks({
    activity,
    reads,
    nowSecs,
    currentGeneration,
  });

  const linkedBindings: VerifiedBoardBinding[] = [];
  const runOpeners = new Map<string, BoardRunOpener>();
  if (!activity || uniqueEntries.size === 0) {
    return { linkedBindings, runOpeners };
  }

  for (const entry of uniqueEntries.values()) {
    linkedBindings.push(entry.binding);
    if (!entry.goal.open) continue;

    const expectedViewer = activity.viewer;
    const expectedEpoch = activity.marker?.epoch;
    const expectedRunId = entry.binding.runId.toLowerCase();
    const { tKey, input, channel, generation, goal } = entry;
    const clickedTargetKey = targetKeyOf(input);

    const matchesExpected = (evaluated: Map<string, EvaluatedLinkEntry>, requireOpener: boolean) => {
      const currentEntry = evaluated.get(tKey);
      return Boolean(
        currentEntry &&
          currentEntry.generation === generation &&
          currentEntry.binding.runId.toLowerCase() === expectedRunId &&
          (!requireOpener || currentEntry.goal.open),
      );
    };

    const stillAllowed = () => {
      if (!isStillMounted() || currentGeneration(channel) !== generation) return false;
      const live = getActivity();
      if (!live || live.viewer !== expectedViewer || live.marker?.epoch !== expectedEpoch) return false;
      const now = nowSecsFn();
      // Revalidate board-level route & runId uniqueness against BOTH:
      // 1. the current published board reads (`readCurrentReads`), AND
      // 2. the clicked route's current open-attempt authorization response (`readLatestAuthForTarget`),
      //    combined with live published reads for every other route (never another route's stale auth cache).
      const currentReads = readCurrentReads();
      const recheckedCurrent = evaluateVerifiedBoardLinks({
        activity: live,
        reads: currentReads,
        nowSecs: now,
        currentGeneration,
      });
      if (!matchesExpected(recheckedCurrent, true)) return false;
      if (readLatestAuthForTarget) {
        const clickedAuth = readLatestAuthForTarget(input);
        if (clickedAuth !== undefined) {
          const recheckedFetched = evaluateVerifiedBoardLinks({
            activity: live,
            reads: currentReads.map((item) =>
              targetKeyOf(item) === clickedTargetKey ? { ...item, read: clickedAuth } : item,
            ),
            nowSecs: now,
            currentGeneration,
          });
          if (!matchesExpected(recheckedFetched, false)) return false;
        }
      }
      return true;
    };

    runOpeners.set(tKey, {
      checking: Boolean(goal.checking),
      open: () => {
        onBeforeOpen?.(input);
        goal.open?.(stillAllowed);
      },
    });
  }

  return { linkedBindings, runOpeners };
}

type UseAgentsFn = (options: {
  hosts: string[];
  where: (agent: AgentRouteSnapshot) => boolean;
  groupBy: (agent: AgentRouteSnapshot) => string;
}) => readonly HostAgentGroup[];

const hostUseAgents: UseAgentsFn | null =
  typeof (paseoClient as unknown as { useAgents?: unknown }).useAgents === "function"
    ? (paseoClient as unknown as { useAgents: UseAgentsFn }).useAgents
    : null;

const isVisibleThread = isVisibleBoardThread as (thread: unknown, channel?: unknown) => boolean;
const EMPTY_AGENT_GROUPS: ReadonlyArray<HostAgentGroup> = [];

function useDefaultHostAgentGroups(hostId: string): ReadonlyArray<HostAgentGroup> {
  if (!hostUseAgents) return EMPTY_AGENT_GROUPS;
  return hostUseAgents({
    hosts: [hostId],
    where: (agent) => threadParentGroupKey(agent) !== null,
    groupBy: (agent) => threadParentGroupKey(agent) ?? "",
  });
}

function targetKeyOf(target: LinkedReadInput): string {
  return JSON.stringify([target.parentId, target.channel, target.root, target.generation]);
}

/**
 * Board-level hook subscribing incrementally to `sharedReads` for visible writable threads that
 * have a unique live `buzz-threads` parent session, with shared channel revocation (`revoke`).
 */
export function createBoardLinkedRunsHook({
  useActivity,
  getActivity,
  readStream,
  useHostAgents = useDefaultHostAgentGroups,
  nowSecsFn = () => Math.floor(Date.now() / 1000),
}: {
  useActivity: () => ActivitySnapshot | null;
  getActivity: () => ActivitySnapshot | null;
  readStream: SharedReadStream;
  useHostAgents?: (hostId: string) => ReadonlyArray<HostAgentGroup>;
  nowSecsFn?: () => number;
}): UseBoardLinkedRuns {
  const generations = new Map<string, number>();
  let genVersion = 0;
  const genListeners = new Set<() => void>();
  const subscribeGen = (listener: () => void) => {
    genListeners.add(listener);
    return () => {
      genListeners.delete(listener);
    };
  };
  const getGenVersion = () => genVersion;
  const currentGeneration = (channel: string) => generations.get(channel.toLowerCase()) ?? 0;

  function useBoardLinkedRuns(hostId: string): BoardLinkedResult {
    const activity = useActivity();
    const nowSecs = useNowSecs();
    const agentGroups = useHostAgents(hostId);
    const generationTick = useSyncExternalStore(subscribeGen, getGenVersion, getGenVersion);
    const [streamTick, setStreamTick] = useState(0);
    const [runOpenError, setRunOpenError] = useState<string | null>(null);
    const bump = useCallback(() => setStreamTick((n) => n + 1), []);
    const mountedRef = useRef(false);
    const activeWatchesRef = useRef<Map<string, () => void>>(new Map());
    const latestTargetsRef = useRef<LinkedReadInput[]>([]);

    useLayoutEffect(() => {
      mountedRef.current = true;
      return () => {
        mountedRef.current = false;
      };
    }, []);

    useEffect(() => {
      if (!readStream.onOpenError) return;
      return readStream.onOpenError((failed) => {
        if (!mountedRef.current) return;
        if (failed === null) {
          setRunOpenError(null);
          return;
        }
        // Fence delayed run-opening errors by current generation so a revoked channel never surfaces an error.
        if (currentGeneration(failed.channel) !== failed.generation) return;
        setRunOpenError("Could not open linked run. Try again from Paseo.");
      });
    }, [readStream]);

    // Clear any prior open error on revocation/generation changes so revoked channels leave no error state.
    useEffect(() => {
      setRunOpenError(null);
    }, [generationTick]);

    const parentsByRoute = useMemo(() => selectUniqueThreadParents(agentGroups), [agentGroups]);

    const targets = useMemo<LinkedReadInput[]>(() => {
      if (
        !activity ||
        activity.linkedRunSource === false ||
        activity.status !== "live" ||
        !activity.viewer ||
        !activity.marker?.epoch
      ) {
        return [];
      }
      const list: LinkedReadInput[] = [];
      const seen = new Set<string>();
      for (const ch of activity.channels ?? []) {
        if (ch.canPost !== true) continue;
        for (const thread of [...(ch.threads ?? []), ...(ch.older ?? [])]) {
          if (!isVisibleThread(thread, ch)) continue;
          const tKey = normalizedThreadKey(ch.channel, thread.root);
          if (seen.has(tKey)) continue;
          const parentId = parentsByRoute.get(tKey);
          if (!parentId) continue;
          seen.add(tKey);
          list.push({
            parentId,
            channel: ch.channel,
            root: thread.root,
            generation: currentGeneration(ch.channel),
          });
          if (list.length >= MAX_WATCHED_ROUTES) return list;
        }
      }
      return list;
    }, [activity, parentsByRoute, generationTick]);

    latestTargetsRef.current = targets;

    const targetsKey = useMemo(() => targets.map(targetKeyOf).join("|"), [targets]);

    // Reconcile route subscriptions incrementally so unrelated thread changes do not tear down
    // active streams or interrupt in-flight run re-authorization.
    useEffect(() => {
      const watches = activeWatchesRef.current;
      const desired = new Map<string, LinkedReadInput>(targets.map((target) => [targetKeyOf(target), target]));
      for (const [key, stop] of watches.entries()) {
        if (!desired.has(key)) {
          watches.delete(key);
          stop();
        }
      }
      for (const [key, target] of desired.entries()) {
        if (!watches.has(key)) {
          watches.set(key, readStream.watch(target, bump));
        }
      }
    }, [targetsKey, readStream, bump]);

    useEffect(() => {
      return () => {
        const watches = activeWatchesRef.current;
        for (const stop of watches.values()) stop();
        watches.clear();
      };
    }, [readStream]);

    return useMemo(() => {
      if (activity?.linkedRunSource === false) {
        return NO_FEED;
      }
      if (targets.length === 0) {
        return runOpenError ? { linkedBindings: null, runOpeners: EMPTY_OPENERS, runOpenError } : EMPTY_RESULT;
      }
      const readCurrentReads = () =>
        latestTargetsRef.current.map((target) => ({
          ...target,
          read: readStream.peek(target),
        }));
      const projected = projectVerifiedBoardLinks({
        activity,
        reads: readCurrentReads(),
        nowSecs,
        getActivity,
        isStillMounted: () => mountedRef.current,
        currentGeneration,
        readCurrentReads,
        readLatestAuthForTarget: readStream.peekLatest ? (target) => readStream.peekLatest?.(target) : undefined,
        onBeforeOpen: readStream.clearLatest ? (target) => readStream.clearLatest?.(target) : undefined,
        nowSecsFn,
      });
      return {
        linkedBindings: projected.linkedBindings,
        runOpeners: projected.runOpeners,
        runOpenError,
      };
    }, [activity, targetsKey, streamTick, nowSecs, readStream, runOpenError]);
  }

  useBoardLinkedRuns.revoke = (channel: string) => {
    const id = channel.toLowerCase();
    generations.set(id, (generations.get(id) ?? 0) + 1);
    genVersion += 1;
    readStream.revoke(channel);
    for (const listener of genListeners) listener();
  };

  return useBoardLinkedRuns;
}
