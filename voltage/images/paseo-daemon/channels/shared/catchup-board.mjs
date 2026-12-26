// Pure Catch-up & Swim-lane Board view model for Ghost Kitchen (`buzz-channels`).
// Reuses ONLY the single authorized `activity` + `inbox` stream and strictly server-verified
// per-thread linked run bindings (never host-wide run lists or text-regex matching).
// Matches `tee8z/order-up#265` CatchupCard schema semantics for cross-host UX parity.

import { sha256 } from "./colors.mjs";
import { effectiveState, FUTURE_SKEW_SECS, stateWords } from "./progress.mjs";
import { plainText, RECENT_SECS } from "./status.mjs";
import { freshness } from "./thread-status.mjs";
import { isOrderUpWorkerText } from "./threads.mjs";

/** @typedef {"needs_you" | "ready_to_check" | "in_progress" | "done_today"} CatchupBucket */
/** @typedef {"priority" | "container" | "actor"} CatchupGroupBy */
/** @typedef {"llm" | "summary" | "excerpt" | "status"} CatchupReceiptSource */
/** @typedef {"loading" | "error" | "stale" | "live"} CatchupFeedHealth */
/**
 * @typedef {{
 *   name: string;
 *   role: string | null;
 *   badge: string | null;
 *   avatarUrl?: string | null;
 *   pubkey?: string | null;
 *   ownerPubkey?: string | null;
 *   kind: "persona" | "station" | "runtime";
 * }} CatchupActor
 */
/**
 * @typedef {{
 *   viewer: string;
 *   epoch: string;
 *   channel: string;
 *   root: string;
 *   runId: string;
 *   state: "pending" | "running" | "waiting" | "succeeded" | "failed" | "cancelled";
 *   goal?: string | null;
 *   step?: string | null;
 *   prUrl?: string | null;
 *   updatedAt?: string | null;
 *   blocker?: string | null;
 *   outcome?: string | null;
 * }} VerifiedLinkedBinding
 */
/**
 * @typedef {{
 *   key: string;
 *   bucket: CatchupBucket;
 *   priority: number;
 *   containerKey: string;
 *   containerLabel: string;
 *   actor: CatchupActor | null;
 *   title: string;
 *   subtitle: string | null;
 *   context: string | null;
 *   statusLine: string;
 *   statusTone: "danger" | "warning" | "accent" | "success" | "muted";
 *   receipt: string | null;
 *   receiptSource: CatchupReceiptSource | null;
 *   activityMs: number;
 *   watermarkId: string | null;
 *   ageText: string | null;
 *   unseen: boolean;
 *   canCheck: boolean;
 *   checkedAtMs: number | null;
 *   channel: string;
 *   root: string;
 *   openable: boolean;
 *   routeToInbox: boolean;
 *   prUrl: string | null;
 *   artifactUrl: string | null;
 *   orderUpRunId: string | null;
 *   orderUpState: string | null;
 * }} CatchupCard
 */
/**
 * @typedef {{
 *   key: string;
 *   label: string;
 *   kind: CatchupGroupBy;
 *   cards: CatchupCard[];
 *   byBucket: Record<CatchupBucket, CatchupCard[]>;
 *   counts: Record<CatchupBucket, number>;
 * }} CatchupLane
 */
/**
 * @typedef {{
 *   cards: CatchupCard[];
 *   byBucket: Record<CatchupBucket, CatchupCard[]>;
 *   counts: Record<CatchupBucket, number>;
 *   catchupCount: number;
 *   attentionCount: number;
 *   hasPersonaActors: boolean;
 *   feedHealth: CatchupFeedHealth;
 *   orderUpReachable: boolean;
 *   orderUpWebUrl: string | null;
 *   orderUpSummary: { needsYouCount: number; hostAlias: string | null; fleetEnabled: boolean } | null;
 * }} CatchupBoardModel
 */

/** @type {readonly CatchupBucket[]} */
export const CATCHUP_BUCKETS = [
  "needs_you",
  "ready_to_check",
  "in_progress",
  "done_today",
];

export const MAX_RECEIPT_LEN = 220;
export const MAX_WATERMARK_LEN = 160;
const MAX_THREAD_WATERMARK_LEN = 96;
const HEX64 = /^[0-9a-f]{64}$/i;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const LINKED_WATERMARK_SUFFIX_RE = /^(.*?)\|u:([0-9a-f]{16}:(\d+))$/;

/** Synchronous SHA-256 hex digest reusing shared `colors.mjs` (Node + browser/React Native). */
function sha256Hex(text) {
  const digest = sha256(new TextEncoder().encode(text));
  return Array.from(digest, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** Splits a persisted or current watermark into independent thread and linked-run parts. */
function splitWatermark(wm) {
  if (typeof wm !== "string" || !wm) return { threadPart: null, linkedPart: null, linkedMs: 0 };
  const match = LINKED_WATERMARK_SUFFIX_RE.exec(wm);
  if (match) {
    return { threadPart: match[1], linkedPart: match[2], linkedMs: Number(match[3]) || 0 };
  }
  return { threadPart: wm, linkedPart: null, linkedMs: 0 };
}

/** @type {Record<CatchupBucket, { label: string; shortLabel: string; emptyText: string; tone: "danger" | "warning" | "accent" | "success" }>} */
export const BUCKET_META = {
  needs_you: {
    label: "Needs you",
    shortLabel: "Needs you",
    emptyText: "Nothing blocked on you.",
    tone: "danger",
  },
  ready_to_check: {
    label: "Ready to check",
    shortLabel: "Check",
    emptyText: "All finished work checked.",
    tone: "warning",
  },
  in_progress: {
    label: "In progress",
    shortLabel: "Active",
    emptyText: "Nothing running right now.",
    tone: "accent",
  },
  done_today: {
    label: "Done today",
    shortLabel: "Done",
    emptyText: "Nothing wrapped up yet today.",
    tone: "success",
  },
};

// Strip C0/C1 controls (except \t, \n, \r needed for line parsing) and Unicode format/bidi overrides (`\p{Cf}`),
// matching `plainText` in `channels/shared/status.mjs`.
const CONTROL_CHARS = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\p{Cf}]/gu;

/** Normalized case-insensitive thread route key (`channel:root`). */
export function normalizedThreadKey(channel, root) {
  if (typeof channel !== "string" || typeof root !== "string") return "";
  return `${channel.toLowerCase()}:${root.toLowerCase()}`;
}

/** Scopes check keys strictly by (viewer, channel, root) to isolate state across viewers/workspaces. */
export function scopedThreadCheckKey(viewer, channel, root) {
  if (
    typeof viewer !== "string" ||
    !HEX64.test(viewer) ||
    typeof channel !== "string" ||
    !UUID_RE.test(channel) ||
    typeof root !== "string" ||
    !HEX64.test(root)
  ) {
    return null;
  }
  return `v1:${viewer.toLowerCase()}:${channel.toLowerCase()}:${root.toLowerCase()}`;
}

/**
 * Shared thread visibility contract matching `channels/client/discovery.tsx`:
 * excludes unopenable threads, unresolved older-than-window roots (`workspaceKnown === false`),
 * internal Order Up worker roots, and workspace-mismatched roots.
 */
export function isVisibleBoardThread(thread, channel = null) {
  if (!thread || typeof thread !== "object") return false;
  if (typeof thread.root !== "string" || !HEX64.test(thread.root)) return false;
  if (thread.openable === false) return false;
  if (thread.workspaceKnown === false) return false;
  if (isOrderUpWorkerText(thread.rootPreview)) return false;
  if (channel?.slug && thread.workspace && thread.workspace !== channel.slug) return false;
  return true;
}

export function sanitizeExternalUrl(raw) {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    if (
      (parsed.protocol !== "https:" && parsed.protocol !== "http:") ||
      parsed.username ||
      parsed.password
    ) {
      return null;
    }
    return parsed.toString();
  } catch {
    return null;
  }
}

export function cleanReceiptText(raw, maxLen = MAX_RECEIPT_LEN) {
  if (typeof raw !== "string") return null;
  const withoutControls = raw.replace(CONTROL_CHARS, " ").trim();
  if (!withoutControls) return null;

  const withoutFences = withoutControls.replace(/```[\s\S]*?```/g, " [code] ");
  const withoutLinks = withoutFences
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/(?:https?|buzz):\/\/[^\s<>]+/g, "");

  const lines = withoutLinks
    .split(/\r?\n/)
    .map((line) =>
      line
        .replace(/^\s{0,3}#{1,6}\s+/, "")
        .replace(/^\s*>\s?/, "")
        .replace(/^\s*[-*+]\s+/, "")
        .replace(/^\s*\d+\.\s+/, "")
        .replace(/[*_`~]/g, "")
        .replace(/\b[0-9a-f]{20,}\b/gi, (hash) => `${hash.slice(0, 8)}…`)
        .replace(/\s+/g, " ")
        .trim(),
    )
    .filter((line) => line.length > 0 && !/^[-=|:\s]+$/.test(line));

  if (lines.length === 0) return null;

  const joined = lines.slice(0, 3).join(" · ").replace(/\s+/g, " ").trim();
  if (!joined) return null;
  if (joined.length <= maxLen) return joined;

  const slice = joined.slice(0, Math.max(1, maxLen - 1));
  const lastSpace = slice.lastIndexOf(" ");
  const clipped = lastSpace > Math.floor(maxLen * 0.55) ? slice.slice(0, lastSpace) : slice;
  return `${clipped.trimEnd()}…`;
}

export function startOfLocalDayMs(nowMs) {
  const date = new Date(nowMs);
  return new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
}

function formatAgeMs(tsMs, nowMs) {
  if (!tsMs || !Number.isFinite(tsMs) || tsMs <= 0) return null;
  const mins = Math.max(0, Math.round((nowMs - tsMs) / 60_000));
  if (mins < 1) return "now";
  if (mins < 60) return `${mins}m ago`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

function parseIsoMs(raw) {
  if (!raw || typeof raw !== "string") return 0;
  const parsed = Date.parse(raw);
  return Number.isFinite(parsed) ? parsed : 0;
}

function prShortLabel(url) {
  if (!url) return null;
  const match = /\/pull\/(\d+)/.exec(url);
  return match ? `PR #${match[1]}` : "PR open";
}

function newestReplyOf(thread) {
  if (!Array.isArray(thread?.recentReplies) || thread.recentReplies.length === 0) return null;
  let best = null;
  for (const reply of thread.recentReplies) {
    if (!reply || typeof reply !== "object") continue;
    const at = Number(reply.at) || 0;
    const id = typeof reply.id === "string" ? reply.id : "";
    if (!best) {
      best = { ...reply, at, id };
      continue;
    }
    if (at > best.at || (at === best.at && id.localeCompare(best.id) > 0)) {
      best = { ...reply, at, id };
    }
  }
  return best;
}

/**
 * Computes a deterministic watermark `(activityMs, watermarkId)` from stable event identities
 * at the watermark second — independent of rolling window message counts so older history
 * expiring past the 24h cutoff never spuriously resurfaces a checked thread, while a distinct
 * reply arriving within the same creation second always changes `watermarkId`.
 */
export function observeThreadWatermark(thread, mention = null, linked = null) {
  const reply = newestReplyOf(thread);
  const lastAtSecs = Number(thread?.lastAt) || 0;
  const replyAtSecs = reply ? reply.at : 0;
  const ownerMentionAtSecs = Number(mention?.owner_mention?.event_time) || 0;
  const latestMentionAtSecs = Number(mention?.latest_event_time) || 0;
  const mentionAtSecs = Math.max(ownerMentionAtSecs, latestMentionAtSecs);
  const linkedMs = linked ? parseIsoMs(linked.updatedAt) : 0;

  let latestAgentAtSecs = 0;
  for (const agent of thread?.agents ?? []) {
    const at = Number(agent?.at) || 0;
    if (at > latestAgentAtSecs) latestAgentAtSecs = at;
  }

  const threadOnlyMs = Math.max(
    lastAtSecs * 1000,
    replyAtSecs * 1000,
    latestAgentAtSecs * 1000,
  );
  // Keep `activityMs` bounded by thread/mention activity observable by the daemon's check store so
  // completed client-projected linked runs remain checkable without weakening server clock bounds;
  // fold linked run `(runId, state, updatedAt)` into `watermarkId` for check persistence & resurface.
  const activityMs = Math.max(threadOnlyMs, mentionAtSecs * 1000);
  const displayActivityMs = Math.max(activityMs, linkedMs);
  const maxAtSecs = Math.floor(activityMs / 1000);

  const parts = [];
  if (maxAtSecs > 0) parts.push(`t:${maxAtSecs}`);

  // Prefer the untruncated server-computed `lastAtRevision` (covers ALL event IDs observed at
  // `lastAt` before `MAX_RECENT_REPLIES = 3` truncation, independent of older rolling history).
  if (typeof thread?.lastAtRevision === "string" && thread.lastAtRevision.length > 0 && lastAtSecs === maxAtSecs) {
    parts.push(`rev:${thread.lastAtRevision.toLowerCase().slice(0, 64)}`);
  } else {
    // Fallback when `lastAtRevision` is absent (older daemon or synthetic fixture): combine all
    // sorted reply IDs at `maxAtSecs` without truncating to only maxId.
    const repliesAtMax = Array.isArray(thread?.recentReplies)
      ? [...new Set(
          thread.recentReplies
            .filter((r) => r && typeof r.id === "string" && r.id.length > 0 && (Number(r.at) || 0) === maxAtSecs)
            .map((r) => r.id.toLowerCase()),
        )].sort()
      : [];
    if (repliesAtMax.length === 1) {
      parts.push(`r:${repliesAtMax[0]}`);
    } else if (repliesAtMax.length > 1) {
      parts.push(`r:${repliesAtMax.map((id) => id.slice(-16)).join(",")}`);
    } else if (reply?.id && replyAtSecs === maxAtSecs) {
      parts.push(`r:${reply.id.toLowerCase()}`);
    }
  }

  const agentsAtMax = (thread?.agents ?? [])
    .filter((a) => (Number(a?.at) || 0) === maxAtSecs && maxAtSecs > 0)
    .map((a) => `${String(a?.pubkey || "").toLowerCase().slice(-12)}:${String(a?.state || "")}`)
    .sort();
  if (agentsAtMax.length > 0) {
    parts.push(`a:${agentsAtMax.join(",")}`);
  }

  if (thread?.paused) {
    const pauseKey =
      typeof thread.paused.pubkey === "string" && thread.paused.pubkey
        ? thread.paused.pubkey.toLowerCase().slice(-16)
        : "1";
    parts.push(`p:${pauseKey}`);
  }
  if (mentionAtSecs * 1000 > threadOnlyMs) {
    const mentionIds = [];
    if (
      latestMentionAtSecs === maxAtSecs &&
      typeof mention?.latest_event_id === "string" &&
      mention.latest_event_id
    ) {
      mentionIds.push(mention.latest_event_id.toLowerCase());
    }
    if (
      ownerMentionAtSecs === maxAtSecs &&
      typeof mention?.owner_mention?.event_id === "string" &&
      mention.owner_mention.event_id
    ) {
      const ownerId = mention.owner_mention.event_id.toLowerCase();
      if (!mentionIds.includes(ownerId)) mentionIds.push(ownerId);
    }
    const mentionToken =
      mentionIds.length > 0
        ? mentionIds
            .sort()
            .map((id) => id.slice(-16))
            .join(",")
        : String(mentionAtSecs);
    parts.push(`i:${mentionToken}`);
  }
  if (parts.length <= 1 && typeof thread?.root === "string" && thread.root) {
    parts.push(`root:${thread.root.toLowerCase()}`);
  }

  // Keep thread identity and optional linked-run identity strictly bounded and independent so
  // large same-second agent rosters never truncate off `u:` and transient linked-read outages
  // never appear as new thread activity.
  const rawThread = parts.join("|");
  const threadToken = !rawThread
    ? null
    : rawThread.length <= MAX_THREAD_WATERMARK_LEN
      ? rawThread
      : `t:${maxAtSecs}|h:${sha256Hex(rawThread).slice(0, 32)}`;
  // Preserve lossless compatibility with Phase A persisted thread watermarks (97..160 chars) so
  // upgrading to compact hashed thread tokens never resurfaces unchanged checked threads.
  const legacyThreadPart =
    rawThread.length > MAX_THREAD_WATERMARK_LEN && rawThread.length <= MAX_WATERMARK_LEN
      ? rawThread
      : null;
  const linkedToken = linked?.runId
    ? `u:${sha256Hex(`${String(linked.runId).toLowerCase()}|${String(linked.state || "")}|${linkedMs}`).slice(0, 16)}:${linkedMs}`
    : null;
  const watermarkId = threadToken
    ? linkedToken
      ? `${threadToken}|${linkedToken}`
      : threadToken
    : null;
  return { activityMs, displayActivityMs, watermarkId, legacyThreadPart };
}

function isFreshAgentNeedsYou(agent, viewer, nowSecs, paused) {
  if (!viewer || !agent?.owner?.pubkey) return false;
  if (agent.owner.pubkey.toLowerCase() !== viewer) return false;
  if (agent.source !== "summary" || agent.at === null || agent.at === undefined) return false;
  const resolved = effectiveState(agent, nowSecs, paused);
  return (
    resolved.state === "needs-you" &&
    agent.at <= nowSecs + FUTURE_SKEW_SECS &&
    nowSecs - agent.at <= RECENT_SECS
  );
}

function classifyThreadAgents(agents, viewer, nowSecs, paused) {
  const list = Array.isArray(agents) ? agents : [];
  const needsYou = [];
  const blocked = [];
  const active = [];
  const pausedList = [];
  const stopped = [];
  const other = [];

  for (const agent of list) {
    const resolved = effectiveState(agent, nowSecs, paused);
    const isMine = Boolean(viewer && agent.owner?.pubkey?.toLowerCase() === viewer);
    if (isFreshAgentNeedsYou(agent, viewer, nowSecs, paused)) {
      needsYou.push({ agent, resolved, isMine });
    } else if (resolved.state === "blocked" && isMine) {
      blocked.push({ agent, resolved, isMine });
    } else if (resolved.state === "working" || resolved.state === "waiting") {
      active.push({ agent, resolved, isMine });
    } else if (resolved.state === "paused") {
      pausedList.push({ agent, resolved, isMine });
    } else if (resolved.state === "stopped") {
      stopped.push({ agent, resolved, isMine });
    } else {
      other.push({ agent, resolved, isMine });
    }
  }

  const all = [...needsYou, ...blocked, ...active, ...pausedList, ...stopped, ...other];
  const pickPrimary = () =>
    needsYou[0] ?? blocked[0] ?? active[0] ?? pausedList[0] ?? stopped[0] ?? other[0] ?? null;

  return { needsYou, blocked, active, paused: pausedList, stopped, all, primary: pickPrimary() };
}

function buildPersonaActor(entry) {
  if (!entry?.agent) return null;
  const name = plainText(entry.agent.name || "", 48) || `${String(entry.agent.pubkey || "").slice(0, 8)}…`;
  const ownerName = entry.agent.owner?.name ? plainText(entry.agent.owner.name, 32) : null;
  return {
    name,
    role: ownerName && !entry.isMine ? `${ownerName}'s agent` : null,
    badge: null,
    avatarUrl: null,
    pubkey: entry.agent.pubkey ?? null,
    ownerPubkey: entry.agent.owner?.pubkey ?? null,
    kind: "persona",
  };
}

/**
 * Selects the newest applicable receipt evidence by timestamp across ALL agents, newest-first
 * `recentReplies`, `lastPreview`, linked outcomes, and mentions so newer corrections from a
 * second agent or newer reply are never shadowed by an older summary.
 */
function pickNewestReceipt(thread, agentInfo, mention, linked) {
  const reply = newestReplyOf(thread);
  const candidates = [];

  const replyText = cleanReceiptText(reply?.preview);
  if (replyText) {
    candidates.push({ atMs: (reply.at || 0) * 1000, rank: 1, text: replyText, source: "excerpt", agentEntry: null });
  }

  const lastText = cleanReceiptText(thread?.lastPreview);
  if (lastText) {
    candidates.push({ atMs: (Number(thread?.lastAt) || 0) * 1000, rank: 0, text: lastText, source: "excerpt", agentEntry: null });
  }

  for (const entry of agentInfo.all ?? []) {
    const agentText = cleanReceiptText(entry?.agent?.text);
    if (!agentText) continue;
    candidates.push({
      atMs: (Number(entry.agent.at) || 0) * 1000,
      rank: 2,
      text: agentText,
      source: "summary",
      agentEntry: entry,
    });
  }

  const linkedText = cleanReceiptText(linked?.outcome);
  if (linkedText) {
    candidates.push({ atMs: parseIsoMs(linked?.updatedAt), rank: 2, text: linkedText, source: "summary", agentEntry: null });
  }

  const ownerMentionText = cleanReceiptText(mention?.owner_mention?.preview);
  if (ownerMentionText) {
    const mAt = Number(mention?.owner_mention?.event_time) || 0;
    candidates.push({ atMs: mAt * 1000, rank: 1, text: ownerMentionText, source: "excerpt", agentEntry: null });
  }
  const latestMentionText = cleanReceiptText(mention?.preview);
  if (latestMentionText) {
    const mAt = Number(mention?.latest_event_time) || 0;
    candidates.push({ atMs: mAt * 1000, rank: 1, text: latestMentionText, source: "excerpt", agentEntry: null });
  }

  if (candidates.length === 0) return { receipt: null, receiptSource: null, winningAgentEntry: null };
  candidates.sort((a, b) => b.atMs - a.atMs || b.rank - a.rank);
  return {
    receipt: candidates[0].text,
    receiptSource: candidates[0].source,
    winningAgentEntry: candidates[0].agentEntry,
  };
}

/**
 * Verifies server-bound linked run projections against the live authorized activity snapshot.
 * Drops any binding that is stale, cross-viewer, from a read-only/guest/conflicted channel,
 * missing from visible threads, malformed, or ambiguous (duplicate normalized route or runId).
 * @param {readonly VerifiedLinkedBinding[] | null | undefined} linkedBindings
 * @param {any} activity
 * @param {number} nowSecs
 * @returns {Map<string, VerifiedLinkedBinding>}
 */
export function indexVerifiedLinkedBindings(linkedBindings, activity, nowSecs) {
  const result = new Map();
  if (!Array.isArray(linkedBindings) || linkedBindings.length === 0) return result;
  if (!activity || activity.status !== "live" || !activity.viewer || !HEX64.test(activity.viewer)) {
    return result;
  }
  if (!activity.marker?.epoch || freshness(activity, nowSecs).stale) {
    return result;
  }

  const viewer = activity.viewer.toLowerCase();
  const epoch = activity.marker.epoch;
  const channelPerms = new Map();
  const conflictedChannels = new Set();
  for (const ch of activity.channels ?? []) {
    if (typeof ch?.channel !== "string") continue;
    const chId = ch.channel.toLowerCase();
    const canPost = ch.canPost === true;
    if (channelPerms.has(chId) && channelPerms.get(chId) !== canPost) {
      conflictedChannels.add(chId);
    } else {
      channelPerms.set(chId, canPost);
    }
  }

  const writableChannels = new Set();
  const visibleThreads = new Set();
  for (const ch of activity.channels ?? []) {
    if (typeof ch?.channel !== "string") continue;
    const chId = ch.channel.toLowerCase();
    if (conflictedChannels.has(chId) || channelPerms.get(chId) !== true) continue;
    writableChannels.add(chId);
    for (const thread of [...(ch.threads ?? []), ...(ch.older ?? [])]) {
      if (isVisibleBoardThread(thread, ch)) {
        visibleThreads.add(normalizedThreadKey(ch.channel, thread.root));
      }
    }
  }

  // Count occurrences across normalized route and runId so ambiguous links are dropped completely.
  const routeCounts = new Map();
  const runCounts = new Map();
  const eligible = [];
  for (const b of linkedBindings) {
    if (!b || typeof b !== "object") continue;
    if (
      typeof b.viewer !== "string" ||
      b.viewer.toLowerCase() !== viewer ||
      b.epoch !== epoch ||
      typeof b.channel !== "string" ||
      !UUID_RE.test(b.channel) ||
      !writableChannels.has(b.channel.toLowerCase()) ||
      typeof b.root !== "string" ||
      !HEX64.test(b.root) ||
      typeof b.runId !== "string" ||
      !UUID_RE.test(b.runId)
    ) {
      continue;
    }
    const rKey = normalizedThreadKey(b.channel, b.root);
    const runKey = b.runId.toLowerCase();
    routeCounts.set(rKey, (routeCounts.get(rKey) ?? 0) + 1);
    runCounts.set(runKey, (runCounts.get(runKey) ?? 0) + 1);
    eligible.push({ rKey, runKey, binding: b, visible: visibleThreads.has(rKey) });
  }

  for (const { rKey, runKey, binding, visible } of eligible) {
    if (visible && routeCounts.get(rKey) === 1 && runCounts.get(runKey) === 1) {
      result.set(rKey, binding);
    }
  }
  return result;
}

/**
 * Classifies activity snapshot freshness/health so empty views never falsely claim "All caught up".
 * @param {any} activity
 * @param {number} nowSecs
 * @returns {CatchupFeedHealth}
 */
export function resolveFeedHealth(activity, nowSecs) {
  if (!activity) return "loading";
  if (activity.status === "error" || Boolean(activity.error)) return "error";
  if (activity.status !== "live") return "stale";
  if (freshness(activity, nowSecs).stale) return "stale";
  return "live";
}

/**
 * Builds the unified 4-bucket Catch-up Board model for Ghost Kitchen from the single
 * authorized `activity` + `inbox` stream and optional server-verified `linkedBindings`.
 * Never reads or folds host-wide Order Up run lists.
 * @param {{
 *   activity?: any;
 *   inbox?: any;
 *   linkedBindings?: readonly VerifiedLinkedBinding[] | null;
 *   orderUp?: { reachable?: boolean; webUrl?: string | null; summary?: { needsYouCount: number; hostAlias: string | null; fleetEnabled: boolean } | null } | null;
 *   catchupState?: { checked?: Record<string, number>; watermarks?: Record<string, string> } | null;
 *   nowMs?: number;
 *   localDayStartMs?: number;
 * }} [input]
 * @returns {CatchupBoardModel}
 */
export function buildGhostKitchenCatchupBoard({
  activity = null,
  inbox = null,
  linkedBindings = null,
  orderUp = null,
  catchupState = null,
  nowMs = Date.now(),
  localDayStartMs,
} = {}) {
  const dayStartMs = localDayStartMs ?? startOfLocalDayMs(nowMs);
  const nowSecs = Math.floor(nowMs / 1000);
  const feedHealth = resolveFeedHealth(activity, nowSecs);
  const viewer = activity?.viewer && HEX64.test(activity.viewer) ? activity.viewer.toLowerCase() : null;
  const checkedMap = catchupState?.checked ?? {};
  const watermarkMap = catchupState?.watermarks ?? {};

  const verifiedBindings = indexVerifiedLinkedBindings(linkedBindings, activity, nowSecs);

  // Index inbox mention items by normalized `channel:root`.
  const inboxByKey = new Map();
  for (const item of inbox?.items ?? []) {
    const rootId = item?.root_id ?? item?.root;
    if (typeof item?.channel !== "string" || typeof rootId !== "string") continue;
    const key = normalizedThreadKey(item.channel, rootId);
    if (!inboxByKey.has(key)) inboxByKey.set(key, item);
  }

  /** @type {CatchupCard[]} */
  const cards = [];
  const seenThreads = new Set();
  const activityRoutes = new Set();
  const authorizedChannelsById = new Map();

  for (const ch of activity?.channels ?? []) {
    if (typeof ch?.channel !== "string" || !UUID_RE.test(ch.channel)) continue;
    const chId = ch.channel.toLowerCase();
    const channelLabel = ch.name ? `#${plainText(ch.name, 48)}` : "Shared channel";
    if (feedHealth === "live" && !authorizedChannelsById.has(chId)) {
      authorizedChannelsById.set(chId, { channel: ch.channel, label: channelLabel });
    }
    const containerKey = `channel:${chId}`;
    const combinedThreads = [...(ch.threads ?? []), ...(ch.older ?? [])];

    for (const thread of combinedThreads) {
      if (typeof thread?.root === "string" && HEX64.test(thread.root)) {
        // Record every route present in activity BEFORE visibility filtering so excluded
        // internal worker/unresolved/unopenable roots never leak through the inbox fallback.
        activityRoutes.add(normalizedThreadKey(ch.channel, thread.root));
      }
      if (!isVisibleBoardThread(thread, ch)) continue;
      const tKey = normalizedThreadKey(ch.channel, thread.root);
      if (seenThreads.has(tKey)) continue;
      seenThreads.add(tKey);

      const mention = inboxByKey.get(tKey) ?? null;
      const unreadOwnerMention = Boolean(mention?.owner_mention?.unread);
      const paused = Boolean(thread.paused);
      const agentInfo = classifyThreadAgents(thread.agents, viewer, nowSecs, paused);
      let actor = buildPersonaActor(agentInfo.primary);

      const title =
        cleanReceiptText(thread.rootPreview || mention?.preview || thread.lastPreview || "", 110) ||
        "Channel thread";

      // Only attach strictly verified per-thread run bindings (never text-regex or host-wide runs).
      const linked = verifiedBindings.get(tKey) ?? null;
      const linkedPrUrl = linked ? sanitizeExternalUrl(linked.prUrl ?? null) : null;
      const linkedPrTag = prShortLabel(linkedPrUrl);

      const {
        activityMs: threadActivityMs,
        displayActivityMs,
        watermarkId,
        legacyThreadPart,
      } = observeThreadWatermark(thread, mention, linked);

      // Viewer-scoped check key isolates checked state per viewer, channel, and thread.
      const checkKey = viewer ? scopedThreadCheckKey(viewer, ch.channel, thread.root) : null;
      const checkedAtMs =
        checkKey && typeof checkedMap[checkKey] === "number" ? checkedMap[checkKey] : null;
      const checkedWatermarkId =
        checkKey && typeof watermarkMap[checkKey] === "string" ? watermarkMap[checkKey] : null;

      // Preserve unread owner mentions and active decisions — never dismissed by checkedAt.
      const linkedNeedsDecision = linked?.state === "waiting" || linked?.state === "failed";
      const isNeedsYou =
        agentInfo.needsYou.length > 0 ||
        agentInfo.blocked.length > 0 ||
        unreadOwnerMention ||
        linkedNeedsDecision;
      const isActive =
        !isNeedsYou &&
        (agentInfo.active.length > 0 || linked?.state === "running" || linked?.state === "pending");

      if (!isNeedsYou && !isActive && displayActivityMs < dayStartMs && !mention?.unread) {
        continue;
      }

      // Compare thread-only watermarks and linked-run watermarks independently so:
      // 1. Any same-second thread change resurfaces even if linked reads are unavailable.
      // 2. A temporary linked-read outage (`currentWm.linkedPart === null`) never resurrects a
      //    previously checked card, and restoring the same linked revision keeps it checked.
      // 3. A genuinely newer linked-run revision or post-check completion resurfaces cleanly.
      const checkedWm = splitWatermark(checkedWatermarkId);
      const currentWm = splitWatermark(watermarkId);
      const threadPartMatches =
        checkedWm.threadPart === currentWm.threadPart ||
        (legacyThreadPart !== null && checkedWm.threadPart === legacyThreadPart);
      const sameSecondThreadChanged =
        checkedAtMs !== null &&
        threadActivityMs === checkedAtMs &&
        checkedWm.threadPart !== null &&
        currentWm.threadPart !== null &&
        !threadPartMatches;
      const linkedActivityChanged =
        checkedAtMs !== null &&
        currentWm.linkedPart !== null &&
        (checkedWm.linkedPart !== null
          ? checkedWm.linkedPart !== currentWm.linkedPart
          : currentWm.linkedMs > checkedAtMs);
      const legacyLinkedUpdate =
        checkedAtMs !== null &&
        checkedWatermarkId === null &&
        displayActivityMs > checkedAtMs;

      const checked =
        !isNeedsYou &&
        !isActive &&
        !unreadOwnerMention &&
        checkedAtMs !== null &&
        threadActivityMs <= checkedAtMs &&
        !sameSecondThreadChanged &&
        !linkedActivityChanged &&
        !legacyLinkedUpdate;

      /** @type {CatchupBucket} */
      let bucket;
      let priority;
      let statusLine;
      /** @type {"danger" | "warning" | "accent" | "success" | "muted"} */
      let statusTone;
      let receipt;
      /** @type {CatchupReceiptSource | null} */
      let receiptSource = null;

      if (isNeedsYou) {
        bucket = "needs_you";
        priority = agentInfo.needsYou.length > 0 ? 0 : unreadOwnerMention ? 1 : 2;
        statusTone = agentInfo.blocked.length > 0 || linked?.state === "failed" ? "danger" : "warning";
        if (agentInfo.needsYou.length > 0) {
          const lead = agentInfo.needsYou[0].agent;
          statusLine = `${plainText(lead.name, 32)} · ${stateWords(lead, nowSecs, paused)}`;
          receipt = cleanReceiptText(lead.text || mention?.owner_mention?.preview || thread.lastPreview);
          receiptSource = lead.text ? "summary" : "excerpt";
        } else if (unreadOwnerMention) {
          statusLine = "Mentioned you";
          receipt = cleanReceiptText(mention.owner_mention.preview || mention.preview || thread.lastPreview);
          receiptSource = "excerpt";
        } else if (agentInfo.blocked.length > 0) {
          const lead = agentInfo.blocked[0].agent;
          statusLine = `${plainText(lead.name, 32)} · Blocked`;
          receipt = cleanReceiptText(lead.text || lead.reason || thread.lastPreview);
          receiptSource = lead.text ? "summary" : "status";
        } else {
          statusLine = linked?.state === "failed" ? "Linked run failed" : "Linked run needs decision";
          receipt = cleanReceiptText(linked?.blocker || linked?.step || thread.lastPreview);
          receiptSource = "status";
        }
      } else if (isActive) {
        bucket = "in_progress";
        priority = 5;
        statusTone = "accent";
        const lead = agentInfo.active[0]?.agent ?? null;
        const base = lead ? stateWords(lead, nowSecs, paused) : `Run · ${linked?.state ?? "running"}`;
        statusLine = linkedPrTag ? `${base} · ${linkedPrTag}` : base;
        const newestReply = newestReplyOf(thread);
        receipt = cleanReceiptText(lead?.text || linked?.step || newestReply?.preview || thread.lastPreview);
        receiptSource = lead?.text ? "summary" : linked?.step ? "status" : "excerpt";
      } else if (checked) {
        bucket = "done_today";
        priority = 20;
        statusTone = "success";
        statusLine = linkedPrTag ? `Checked · ${linkedPrTag}` : "Checked";
        const picked = pickNewestReceipt(thread, agentInfo, mention, linked);
        receipt = picked.receipt;
        receiptSource = picked.receiptSource;
        if (picked.winningAgentEntry) actor = buildPersonaActor(picked.winningAgentEntry);
      } else {
        bucket = "ready_to_check";
        priority = paused ? 9 : agentInfo.stopped.length > 0 ? 8 : 12;
        statusTone = "warning";
        const pausedByYou = Boolean(
          paused &&
            viewer &&
            typeof thread.paused?.pubkey === "string" &&
            thread.paused.pubkey.toLowerCase() === viewer,
        );
        const baseStatus = paused
          ? `Paused by ${plainText(pausedByYou ? "you" : thread.paused?.name || "owner", 24)}`
          : agentInfo.stopped.length > 0
            ? "Finished · Unseen"
            : mention?.unread
              ? "Unread reply"
              : "Updated today";
        statusLine = linkedPrTag ? `${baseStatus} · ${linkedPrTag}` : baseStatus;
        const picked = pickNewestReceipt(thread, agentInfo, mention, linked);
        receipt = picked.receipt;
        receiptSource = picked.receiptSource;
        if (picked.winningAgentEntry) actor = buildPersonaActor(picked.winningAgentEntry);
      }

      cards.push({
        key: checkKey ?? `thread:${tKey}`,
        bucket,
        priority,
        containerKey,
        containerLabel: channelLabel,
        actor,
        title,
        subtitle: null,
        context: linkedPrTag,
        statusLine,
        statusTone,
        receipt,
        receiptSource: receipt ? receiptSource : null,
        activityMs: threadActivityMs,
        watermarkId,
        ageText: formatAgeMs(displayActivityMs, nowMs),
        unseen: bucket === "needs_you" || bucket === "ready_to_check",
        canCheck: bucket === "ready_to_check" && checkKey !== null,
        checkedAtMs,
        channel: ch.channel,
        root: thread.root,
        openable: true,
        routeToInbox: false,
        prUrl: linkedPrUrl,
        artifactUrl: null,
        orderUpRunId: linked?.runId ?? null,
        orderUpState: linked?.state ?? null,
      });
    }
  }

  // Surface unmatched unread owner mentions whose thread fell past the activity window,
  // strictly scoped to channels present in the live authorized activity snapshot
  // (never resurrecting revoked channels from inbox data).
  if (feedHealth === "live" && inbox?.status === "live") {
    for (const item of inbox?.items ?? []) {
      const rootId = item?.root_id ?? item?.root;
      if (!item?.owner_mention?.unread) continue;
      if (typeof item?.channel !== "string" || !UUID_RE.test(item.channel)) continue;
      if (typeof rootId !== "string" || !HEX64.test(rootId)) continue;
      const chInfo = authorizedChannelsById.get(item.channel.toLowerCase());
      if (!chInfo) continue;
      if (isOrderUpWorkerText(item.preview)) continue;
      const tKey = normalizedThreadKey(item.channel, rootId);
      if (activityRoutes.has(tKey) || seenThreads.has(tKey)) continue;
      seenThreads.add(tKey);

      const mentionAtSecs = Number(item.owner_mention?.event_time || item.latest_event_time || 0) || 0;
      const mentionMs = mentionAtSecs * 1000;
      const title =
        cleanReceiptText(item.preview || item.owner_mention?.preview || "", 110) ||
        `${chInfo.label} mention`;
      const receipt = cleanReceiptText(item.owner_mention?.preview || item.preview || "");
      const checkKey = viewer ? scopedThreadCheckKey(viewer, chInfo.channel, rootId) : null;

      cards.push({
        key: checkKey ?? `mention:${tKey}`,
        bucket: "needs_you",
        priority: 1,
        containerKey: `channel:${chInfo.channel.toLowerCase()}`,
        containerLabel: chInfo.label,
        actor: null,
        title,
        subtitle: null,
        context: null,
        statusLine: "Mentioned you · Open Mentions",
        statusTone: "warning",
        receipt,
        receiptSource: receipt ? "excerpt" : null,
        activityMs: mentionMs,
        watermarkId: null,
        ageText: formatAgeMs(mentionMs, nowMs),
        unseen: true,
        canCheck: false,
        checkedAtMs: null,
        channel: chInfo.channel,
        root: rootId,
        openable: false,
        routeToInbox: true,
        prUrl: null,
        artifactUrl: null,
        orderUpRunId: null,
        orderUpState: null,
      });
    }
  }

  cards.sort((a, b) => {
    const bd = CATCHUP_BUCKETS.indexOf(a.bucket) - CATCHUP_BUCKETS.indexOf(b.bucket);
    if (bd !== 0) return bd;
    if (a.priority !== b.priority) return a.priority - b.priority;
    if (b.activityMs !== a.activityMs) return b.activityMs - a.activityMs;
    return a.title.localeCompare(b.title);
  });

  /** @type {Record<CatchupBucket, CatchupCard[]>} */
  const byBucket = {
    needs_you: [],
    ready_to_check: [],
    in_progress: [],
    done_today: [],
  };
  for (const card of cards) byBucket[card.bucket].push(card);

  const counts = {
    needs_you: byBucket.needs_you.length,
    ready_to_check: byBucket.ready_to_check.length,
    in_progress: byBucket.in_progress.length,
    done_today: byBucket.done_today.length,
  };

  return {
    cards,
    byBucket,
    counts,
    catchupCount: counts.needs_you + counts.ready_to_check + counts.in_progress,
    attentionCount: counts.needs_you + counts.ready_to_check,
    hasPersonaActors: cards.some((c) => c.actor?.kind === "persona"),
    feedHealth,
    orderUpReachable: Boolean(orderUp?.reachable),
    orderUpWebUrl: sanitizeExternalUrl(orderUp?.webUrl ?? null),
    orderUpSummary: orderUp?.summary ?? null,
  };
}

/**
 * @param {readonly CatchupCard[]} cards
 * @param {CatchupGroupBy} groupBy
 * @returns {CatchupLane[]}
 */
export function groupCatchupCards(cards, groupBy) {
  if (groupBy === "priority") {
    /** @type {Record<CatchupBucket, CatchupCard[]>} */
    const byBucket = { needs_you: [], ready_to_check: [], in_progress: [], done_today: [] };
    for (const card of cards) byBucket[card.bucket].push(card);
    return [
      {
        key: "all",
        label: "All work",
        kind: "priority",
        cards: [...cards],
        byBucket,
        counts: {
          needs_you: byBucket.needs_you.length,
          ready_to_check: byBucket.ready_to_check.length,
          in_progress: byBucket.in_progress.length,
          done_today: byBucket.done_today.length,
        },
      },
    ];
  }

  const map = new Map();
  for (const card of cards) {
    let key;
    let label;
    if (groupBy === "actor") {
      if (card.actor?.pubkey && HEX64.test(card.actor.pubkey)) {
        key = `actor:pk:${card.actor.pubkey.toLowerCase()}`;
      } else {
        key = `actor:name:${(card.actor?.name ?? "Unassigned").toLowerCase()}`;
      }
      label = card.actor
        ? [card.actor.name, card.actor.role].filter(Boolean).join(" · ")
        : "Unassigned";
    } else {
      key = card.containerKey;
      label = card.containerLabel;
    }
    const existing = map.get(key);
    if (existing) existing.cards.push(card);
    else map.set(key, { label, cards: [card] });
  }

  /** @type {CatchupLane[]} */
  const lanes = [];
  for (const [key, entry] of map.entries()) {
    /** @type {Record<CatchupBucket, CatchupCard[]>} */
    const byBucket = { needs_you: [], ready_to_check: [], in_progress: [], done_today: [] };
    for (const card of entry.cards) byBucket[card.bucket].push(card);
    lanes.push({
      key,
      label: entry.label,
      kind: groupBy,
      cards: entry.cards,
      byBucket,
      counts: {
        needs_you: byBucket.needs_you.length,
        ready_to_check: byBucket.ready_to_check.length,
        in_progress: byBucket.in_progress.length,
        done_today: byBucket.done_today.length,
      },
    });
  }

  lanes.sort((a, b) => {
    if (b.counts.needs_you !== a.counts.needs_you) return b.counts.needs_you - a.counts.needs_you;
    if (b.counts.ready_to_check !== a.counts.ready_to_check) {
      return b.counts.ready_to_check - a.counts.ready_to_check;
    }
    if (b.counts.in_progress !== a.counts.in_progress) {
      return b.counts.in_progress - a.counts.in_progress;
    }
    return a.label.localeCompare(b.label);
  });

  return lanes;
}

/**
 * @param {Record<CatchupBucket, number>} counts
 * @param {{ readyKnown?: boolean }} [options]
 * @returns {string}
 */
export function boardSidebarLabel(counts, { readyKnown = true } = {}) {
  const details = [];
  if (counts.needs_you > 0) details.push(`${counts.needs_you} needs you`);
  if (readyKnown && counts.ready_to_check > 0) details.push(`${counts.ready_to_check} check`);
  if (details.length === 0 && counts.in_progress > 0) details.push(`${counts.in_progress} active`);
  return details.length > 0 ? `Board · ${details.join(" · ")}` : "Board";
}
