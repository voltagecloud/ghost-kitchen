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
/** @typedef {"driving" | "waiting_external" | "needs_owner" | "done" | "parked"} ThreadDriveState */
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
 *   maskedWait?: boolean;
 *   goal?: string | null;
 *   step?: string | null;
 *   prUrl?: string | null;
 *   prOpenUnmerged?: boolean;
 *   review?: { state: string; merged: boolean; assignee: string; action: "review" | "merge"; head: string; requestId: string } | null;
 *   updatedAt?: string | null;
 *   blocker?: string | null;
 *   outcome?: string | null;
 * }} VerifiedLinkedBinding
 */
/** @typedef {"thread" | "issue" | "pr" | "review" | "email" | "slack" | "check" | "event"} CatchupSourceKind */
/** @typedef {"danger" | "warning" | "accent" | "success" | "muted"} CatchupBlockTone */
/** @typedef {"retry" | "queue" | "publish" | "decide" | "open" | "approve_pass"} CatchupCardAction */
/**
 * @typedef {{
 *   kind: CatchupSourceKind;
 *   label: string;
 *   author?: string | null;
 *   timestamp?: string | null;
 *   excerpt: string;
 *   url?: string | null;
 * }} CatchupSourceContext
 */
/**
 * @typedef {{
 *   id: string;
 *   revision: number;
 *   updatedAtMs?: number | null;
 * }} CatchupBlockBase
 */
/**
 * @typedef {{
 *   label: string;
 *   value: string;
 *   tone?: CatchupBlockTone;
 * }} CatchupShowRow
 */
/**
 * @typedef {CatchupBlockBase & {
 *   type: "show";
 *   variant: "diff" | "metric" | "schedule" | "evidence" | "note";
 *   title?: string | null;
 *   rows: readonly CatchupShowRow[];
 * }} CatchupShowBlock
 */
/**
 * @typedef {CatchupBlockBase & {
 *   type: "ask";
 *   prompt: string;
 *   actionLabel: string;
 *   actionKind: CatchupCardAction;
 *   tone?: "primary" | "warning" | "subtle";
 * }} CatchupAskBlock
 */
/**
 * @typedef {CatchupBlockBase & {
 *   type: "unstick";
 *   kind: "permission" | "credential" | "decision" | "access";
 *   prompt: string;
 *   actionLabel: string;
 *   url?: string | null;
 * }} CatchupUnstickBlock
 */
/** @typedef {CatchupShowBlock | CatchupAskBlock | CatchupUnstickBlock} CatchupBlock */
/** @typedef {"fresh" | "warming" | "overdue" | "stalled" | "quiet"} CatchupAgingTier */
/**
 * @typedef {{
 *   workMs: number | null;
 *   waitMs: number | null;
 *   activeMs: number | null;
 *   silenceMs: number | null;
 *   agingTier: CatchupAgingTier;
 *   label: string | null;
 *   waitRatio: number | null;
 *   isStalled: boolean;
 * }} CatchupCardTiming
 */
/**
 * @typedef {{
 *   key: string;
 *   bucket: CatchupBucket;
 *   driveState: ThreadDriveState;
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
 *   displayActivityMs?: number;
 *   workStartedAtMs: number | null;
 *   waitingSinceMs: number | null;
 *   completedAtMs?: number | null;
 *   hasWorkEvidence?: boolean;
 *   hasCompletionEvidence?: boolean;
 *   isStopped?: boolean;
 *   watermarkId: string | null;
 *   ageText: string | null;
 *   unseen: boolean;
 *   canCheck: boolean;
 *   checkedAtMs: number | null;
 *   newResult?: { activityMs: number; watermarkId: string } | null;
 *   teamActivity?: boolean;
 *   channel: string;
 *   root: string;
 *   openable: boolean;
 *   routeToInbox: boolean;
 *   prUrl: string | null;
 *   artifactUrl: string | null;
 *   orderUpRunId: string | null;
 *   orderUpState: string | null;
 *   sourceOfTruth?: CatchupSourceContext | null;
 *   blocks?: readonly CatchupBlock[] | null;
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
 *   driveCounts: Record<ThreadDriveState, number>;
 *   buckets: readonly CatchupBucket[];
 *   catchupCount: number;
 *   attentionCount: number;
 *   nowMs: number;
 *   stoppedCount: number;
 *   waitingCount: number;
 *   oldestWaiting: { title: string; waitMs: number; bucket: "needs_you" | "ready_to_check" } | null;
 *   oldestNeedsYouWaitMs: number | null;
 *   oldestReadyWaitMs: number | null;
 *   stalledActiveCount: number;
 *   hasPersonaActors: boolean;
 *   feedHealth: CatchupFeedHealth;
 *   orderUpReachable: boolean;
 *   orderUpWebUrl: string | null;
 *   orderUpSummary: {
 *     needsYouCount: number;
 *     hostAlias: string | null;
 *     fleetEnabled: boolean;
 *     expediter?: {
 *       mode: "shadow" | "active" | "off";
 *       corrupt: boolean;
 *       driveCounts: { driving: number; waitingExternal: number; needsOwner: number; done: number; parked: number } | null;
 *       pendingProposalsCount: number;
 *     } | null;
 *   } | null;
 * }} CatchupBoardModel
 */

/** @type {readonly CatchupBucket[]} */
export const CATCHUP_BUCKETS = [
  "needs_you",
  "in_progress",
  "ready_to_check",
  "done_today",
];

/** @type {readonly ThreadDriveState[]} */
export const THREAD_DRIVE_STATES = Object.freeze([
  "driving",
  "waiting_external",
  "needs_owner",
  "done",
  "parked",
]);

export const EXPEDITER_SCOPE_LINE =
  "Keeps active work moving · Status & follow-ups only — start new work in a workspace thread";

/**
 * Projects a Ghost Kitchen board thread into the unified `ThreadDriveState`
 * contract shared with Order Up's `Order Up Expediter`:
 * - `needs_owner`: blocked on owner decision, unread owner mention, failed/waiting run, or pending review/merge
 * - `parked`: explicitly paused (and not blocked on owner)
 * - `driving`: actively worked by an agent or running/pending Order Up run
 * - `waiting_external`: agent waiting on external input or open unmerged PR awaiting external checks/review
 * - `done`: completed or routine update today
 * @returns {ThreadDriveState}
 */
export function deriveThreadDriveState({
  isNeedsYou = false,
  hasBlocking = false,
  ready = false,
  paused = false,
  hasWorkingAgent = false,
  hasWaitingAgent = false,
  linkedState = null,
  hasOpenUnmergedPr = false,
} = {}) {
  if (isNeedsYou || hasBlocking || ready) return "needs_owner";
  if (paused) return "parked";
  if (hasWorkingAgent || linkedState === "running" || linkedState === "pending") return "driving";
  if (hasWaitingAgent || hasOpenUnmergedPr) return "waiting_external";
  return "done";
}

export const MAX_RECEIPT_LEN = 220;
export const MAX_WATERMARK_LEN = 160;
const MAX_THREAD_WATERMARK_LEN = 96;
export const MAX_SOURCE_EXCERPT_LEN = 240;
export const MAX_BLOCK_TEXT_LEN = 160;
export const MAX_BLOCK_ID_LEN = 64;
export const MAX_BLOCKS_PER_CARD = 4;
export const MAX_SHOW_ROWS_PER_BLOCK = 4;
export const MAX_WATERMARK_SEGMENT_LEN = 96;
export const CATCHUP_SOURCE_KINDS = Object.freeze([
  "thread",
  "issue",
  "pr",
  "review",
  "email",
  "slack",
  "check",
  "event",
]);
export const CATCHUP_BLOCK_TONES = Object.freeze([
  "danger",
  "warning",
  "accent",
  "success",
  "muted",
]);
const CATCHUP_SOURCE_KIND_SET = new Set(CATCHUP_SOURCE_KINDS);
const CATCHUP_BLOCK_TONE_SET = new Set(CATCHUP_BLOCK_TONES);
const CATCHUP_SHOW_VARIANT_SET = new Set(["diff", "metric", "schedule", "evidence", "note"]);
const CATCHUP_ACTION_KIND_SET = new Set([
  "retry",
  "queue",
  "publish",
  "decide",
  "open",
  "approve_pass",
]);
const CATCHUP_ASK_TONE_SET = new Set(["primary", "warning", "subtle"]);
const CATCHUP_UNSTICK_KIND_SET = new Set(["permission", "credential", "decision", "access"]);
const BLOCK_ID_RE = /^[a-zA-Z0-9._:-]{1,64}$/;
const HEX64 = /^[0-9a-f]{64}$/i;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
/** Synchronous SHA-256 hex digest reusing shared `colors.mjs` (Node + browser/React Native). */
function sha256Hex(text) {
  const digest = sha256(new TextEncoder().encode(text));
  return Array.from(digest, (b) => b.toString(16).padStart(2, "0")).join("");
}

// Results have an independent viewer-scoped slot so a missing binding cannot
// overwrite a review acknowledgement. Only completed summaries
// advance it, never inbox reads or feed refresh timestamps.
export function acknowledgementKey(key, watermark) {
  return /^result:(?:(?:reply|summary):[a-f0-9]{32}|summary:[a-f0-9]{64})$/.test(watermark ?? "") ? resultKey(key) : key;
}

export function resultKey(key) {
  return key.replace(/^v1:/, "s1:");
}

const FULL_RESULT_TOKEN = /^result:summary:[a-f0-9]{64}$/;

/**
 * Whether a saved seen result outlasts an acknowledgement: it only moves
 * forward by (timestamp, summary ID), the progress.mjs order, so a late open
 * from another client cannot bring its marker back.
 */
export function keepsSeenResult(key, seenMs, seenToken, ms, token) {
  if (!key.startsWith("s1:")) return false;
  if (ms !== seenMs) return ms < seenMs;
  return FULL_RESULT_TOKEN.test(seenToken ?? "") && !(FULL_RESULT_TOKEN.test(token ?? "") && token > seenToken);
}

/**
 * The preview agents, plus the rows `agentFacts` picked from past the preview,
 * so a clipped agent still counts for buckets, receipts and watermarks.
 */
function boardAgents(thread) {
  const agents = Array.isArray(thread?.agents) ? thread.agents : [];
  const facts = thread?.agentFacts;
  const seen = new Set(agents.map((agent) => agent.pubkey));
  const clipped = [facts?.latest, facts?.viewerBlocked, facts?.active]
    .filter((agent) => agent && !seen.has(agent.pubkey) && seen.add(agent.pubkey));
  return clipped.length > 0 ? [...agents, ...clipped] : agents;
}

function latestResult(thread, agents) {
  const facts = thread.agentFacts;
  // Without the whole roster, a clipped agent may still be at work.
  if (facts?.complete !== true || facts.allStopped !== true ||
      agents.all.length !== agents.stopped.length ||
      isOrderUpWorkerText(thread.lastPreview) ||
      isOrderUpWorkerText(newestReplyOf(thread)?.preview)) return null;
  const latest = facts.latest;
  if (!latest?.text?.trim() || isOrderUpWorkerText(latest.text)) return null;
  // A row may have no revision. Its timestamp remains a lower bound.
  const revision = latest.summaryId ?? sha256Hex(JSON.stringify([latest.at, latest.pubkey])).slice(0, 32);
  return { ms: latest.at * 1000, token: `result:summary:${revision}` };
}

/**
 * Trustworthy agent-derived completion evidence for `done_today`:
 * requires a complete, non-pending roster where every agent (including any clipped
 * `agentFacts.latest`) is a verified stopped summary with a valid positive timestamp.
 * Returns `{ completedAtMs }` or `null` when partial, stale/unknown, private/unverified,
 * pending, or inconsistent.
 */
function verifiedAgentCompletion(thread, agentInfo, channel) {
  if (channel?.agentsPending) return null;
  const facts = thread?.agentFacts;
  if (facts?.complete !== true || facts?.allStopped !== true) return null;
  if (facts.viewerBlocked || facts.active) return null;
  if (agentInfo.all.length === 0 || agentInfo.stopped.length !== agentInfo.all.length) return null;

  const latest = facts.latest;
  if (!latest || latest.source !== "summary" || latest.state !== "stopped") return null;
  const latestAtMs = (Number(latest.at) || 0) * 1000;
  if (!Number.isFinite(latestAtMs) || latestAtMs <= 0) return null;

  let maxStoppedAtMs = 0;
  for (const entry of agentInfo.stopped) {
    const ag = entry?.agent;
    if (!ag || ag.source !== "summary" || ag.state !== "stopped") return null;
    const atMs = (Number(ag.at) || 0) * 1000;
    if (!Number.isFinite(atMs) || atMs <= 0) return null;
    if (atMs > maxStoppedAtMs) maxStoppedAtMs = atMs;
  }

  if (maxStoppedAtMs !== latestAtMs) return null;
  return { completedAtMs: latestAtMs };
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
    emptyText: "No PRs awaiting your review or merge decision.",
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
    emptyText: "No results or updates today.",
    tone: "success",
  },
};

// Strip C0/C1 controls (except \t, \n, \r needed for line parsing) and Unicode format/bidi overrides (`\p{Cf}`),
// matching `plainText` in `channels/shared/status.mjs`.
const CONTROL_CHARS = /(?![\t\n\r])[\p{Cc}\p{Cf}]/gu;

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

export function isLoopbackHost(hostname) {
  if (typeof hostname !== "string" || !hostname) return false;
  const lower = hostname.toLowerCase().replace(/^\[|\]$/g, "").replace(/\.+$/, "");
  return (
    lower === "localhost" ||
    lower.endsWith(".localhost") ||
    lower === "::1" ||
    lower === "0:0:0:0:0:0:0:1" ||
    lower === "0.0.0.0" ||
    lower === "::" ||
    /^127\.(?:\d{1,3}\.){2}\d{1,3}$/.test(lower) ||
    /^::ffff:127\.(?:\d{1,3}\.){2}\d{1,3}$/.test(lower) ||
    /^::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}$/.test(lower) ||
    /^::ffff:0(?:\.0){3}$/.test(lower) ||
    /^::ffff:0:0$/.test(lower)
  );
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

function sanitizeNonLoopbackExternalUrl(raw) {
  const safe = sanitizeExternalUrl(raw);
  if (!safe) return null;
  try {
    const parsed = new URL(safe);
    if (isLoopbackHost(parsed.hostname)) return null;
    return parsed.toString();
  } catch {
    return null;
  }
}

/**
 * Redacts common secret tokens, quoted/unquoted/JSON key-value credentials,
 * host filesystem paths (including assignment-prefixed paths), control/bidi
 * characters, and long raw hex hashes from catch-up text.
 */
export function scrubCatchupText(raw) {
  if (typeof raw !== "string") return "";
  return raw
    .replace(CONTROL_CHARS, " ")
    .replace(/\bBearer\s+[A-Za-z0-9._~+/=-]{8,}/gi, "Bearer [redacted]")
    .replace(
      /\b(?:gh[pousr]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{16,}|sk-(?:ant-)?[A-Za-z0-9_-]{16,}|nsec1[0-9a-z]{20,}|xox[baprs]-[A-Za-z0-9-]{10,})(?![A-Za-z0-9_-])/g,
      "[redacted]",
    )
    .replace(
      /(^|[\s{,(;])((?:--?)?["']?(?:password|passwd|secret|token|api[_-]?key|access[_-]?token|refresh[_-]?token|private[_-]?key)["']?\s*[:=]\s*)(?:"[^"\r\n]*(?:"|(?=\r?\n|$))|'[^'\r\n]*(?:'|(?=\r?\n|$))|`[^`\r\n]*(?:`|(?=\r?\n|$))|[^\s,;'"`}\])]+)/gi,
      "$1$2[redacted]",
    )
    .replace(
      /(^|[\s(`"'=:,])(?:\/(?:Users|home|var|tmp|etc|opt|srv|root|private|nix)\/[^\s)`"',;]+|[A-Za-z]:\\[^\s)`"',;]+)/g,
      "$1[path]",
    )
    .replace(/\b[0-9a-f]{20,}\b/gi, (hash) => `${hash.slice(0, 8)}…`);
}

function cleanShortString(raw, maxLen) {
  if (typeof raw !== "string") return null;
  const cleaned = scrubCatchupText(raw).replace(/\s+/g, " ").trim();
  if (!cleaned) return null;
  if (cleaned.length <= maxLen) return cleaned;
  return `${cleaned.slice(0, Math.max(1, maxLen - 1)).trimEnd()}…`;
}

function cleanBlockId(raw) {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_BLOCK_ID_LEN || !BLOCK_ID_RE.test(trimmed)) return null;
  return trimmed;
}

function cleanBlockRevision(raw) {
  const n = typeof raw === "number" ? Math.floor(raw) : 1;
  return Number.isFinite(n) && n >= 1 ? n : 1;
}

function cleanOptionalMs(raw) {
  if (typeof raw !== "number" || !Number.isFinite(raw) || raw < 0) return null;
  return Math.floor(raw);
}

/**
 * Sanitizes an additive plain-data `CatchupSourceContext` payload (strictly JSON-serializable,
 * credential-free http/https URL, scrubbed & bounded excerpt). Returns `null` when invalid/empty.
 * @param {any} raw
 * @returns {CatchupSourceContext | null}
 */
export function sanitizeCatchupSourceContext(raw) {
  if (!raw || typeof raw !== "object") return null;
  const kind = CATCHUP_SOURCE_KIND_SET.has(raw.kind) ? raw.kind : null;
  if (!kind) return null;
  const label = cleanShortString(raw.label, 64);
  const excerpt = cleanReceiptText(raw.excerpt, MAX_SOURCE_EXCERPT_LEN);
  if (!label || !excerpt) return null;
  const author =
    typeof raw.author === "string" && HEX64.test(raw.author.trim())
      ? null
      : cleanShortString(raw.author, 64);
  const timestamp = cleanShortString(raw.timestamp, 32);
  const url = sanitizeNonLoopbackExternalUrl(raw.url);
  return { kind, label, author, timestamp, excerpt, url };
}

/**
 * Sanitizes an additive plain-data `CatchupBlock[]` list:
 * - Caps to `MAX_BLOCKS_PER_CARD` (4), deduplicates `id`, normalizes `revision >= 1`.
 * - Enforces strictly at most one `ask` block per card.
 * - Caps `show` rows to `MAX_SHOW_ROWS_PER_BLOCK` (4) and scrubs every string/URL.
 * @param {any} raw
 * @returns {CatchupBlock[]}
 */
export function sanitizeCatchupBlocks(raw) {
  if (!Array.isArray(raw) || raw.length === 0) return [];
  /** @type {CatchupBlock[]} */
  const out = [];
  const seenIds = new Set();
  let askSeen = false;

  for (const item of raw) {
    if (out.length >= MAX_BLOCKS_PER_CARD) break;
    if (!item || typeof item !== "object") continue;
    const id = cleanBlockId(item.id);
    if (!id || seenIds.has(id)) continue;
    const revision = cleanBlockRevision(item.revision);
    const updatedAtMs = cleanOptionalMs(item.updatedAtMs);

    if (item.type === "show") {
      if (!CATCHUP_SHOW_VARIANT_SET.has(item.variant) || !Array.isArray(item.rows)) continue;
      /** @type {CatchupShowRow[]} */
      const rows = [];
      for (const r of item.rows) {
        if (rows.length >= MAX_SHOW_ROWS_PER_BLOCK) break;
        if (!r || typeof r !== "object") continue;
        const label = cleanShortString(r.label, 48);
        const value = cleanShortString(r.value, 100);
        if (!label || !value) continue;
        const tone = CATCHUP_BLOCK_TONE_SET.has(r.tone) ? r.tone : undefined;
        rows.push(tone ? { label, value, tone } : { label, value });
      }
      if (rows.length === 0) continue;
      const title = cleanShortString(item.title, 64);
      seenIds.add(id);
      out.push({ id, revision, updatedAtMs, type: "show", variant: item.variant, title, rows });
    } else if (item.type === "ask") {
      if (askSeen) continue;
      if (!CATCHUP_ACTION_KIND_SET.has(item.actionKind)) continue;
      const prompt = cleanReceiptText(item.prompt, MAX_BLOCK_TEXT_LEN);
      const actionLabel = cleanShortString(item.actionLabel, 32);
      if (!prompt || !actionLabel) continue;
      const tone = CATCHUP_ASK_TONE_SET.has(item.tone) ? item.tone : undefined;
      askSeen = true;
      seenIds.add(id);
      out.push({
        id,
        revision,
        updatedAtMs,
        type: "ask",
        prompt,
        actionLabel,
        actionKind: item.actionKind,
        ...(tone ? { tone } : {}),
      });
    } else if (item.type === "unstick") {
      if (!CATCHUP_UNSTICK_KIND_SET.has(item.kind)) continue;
      const prompt = cleanReceiptText(item.prompt, MAX_BLOCK_TEXT_LEN);
      const actionLabel = cleanShortString(item.actionLabel, 32);
      if (!prompt || !actionLabel) continue;
      const url = sanitizeNonLoopbackExternalUrl(item.url);
      seenIds.add(id);
      out.push({
        id,
        revision,
        updatedAtMs,
        type: "unstick",
        kind: item.kind,
        prompt,
        actionLabel,
        url,
      });
    }
  }
  return out;
}

/**
 * True when any `ask` or `unstick` block is present on the card.
 * Cards with blocking blocks must stay non-dismissable (`canCheck: false`).
 * @param {readonly CatchupBlock[] | null | undefined} blocks
 */
export function hasBlockingBlock(blocks) {
  if (!Array.isArray(blocks) || blocks.length === 0) return false;
  return blocks.some((b) => b && (b.type === "ask" || b.type === "unstick"));
}

/**
 * Builds a bounded deterministic watermark segment (`id@rev,...`, <= `maxLen` chars)
 * from sanitized blocks so same-second block updates resurface cleanly.
 * @param {readonly CatchupBlock[] | null | undefined} blocks
 * @param {number} [maxLen]
 * @returns {string | null}
 */
export function blockWatermarkSegment(blocks, maxLen = MAX_WATERMARK_SEGMENT_LEN) {
  if (!Array.isArray(blocks) || blocks.length === 0) return null;
  const parts = [];
  let total = 0;
  for (const b of blocks) {
    if (!b || typeof b !== "object") continue;
    const id = cleanBlockId(b.id);
    if (!id) continue;
    const piece = `${id}@${cleanBlockRevision(b.revision)}`;
    const sep = parts.length > 0 ? 1 : 0;
    if (total + sep + piece.length > maxLen) break;
    parts.push(piece);
    total += sep + piece.length;
  }
  return parts.length > 0 ? parts.join(",") : null;
}

/**
 * Resolves the concrete navigation handler for an `ask` block in Ghost Kitchen.
 * Only `decide` and `open` map to existing in-plugin thread/inbox navigation;
 * unsupported mutation actions (`approve_pass`, `retry`, `publish`, `queue`)
 * return `null` so no mislabeled button falls back to opening a thread.
 * @param {CatchupAskBlock} block
 * @param {{ canOpenThread: boolean; canOpenInbox: boolean; canOpenUrl: boolean }} caps
 * @returns {"open_thread" | "open_inbox" | null}
 */
export function resolveAskBlockActionTarget(block, caps) {
  if (!block || block.type !== "ask") return null;
  if (block.actionKind === "decide" || block.actionKind === "open") {
    if (caps.canOpenThread) return "open_thread";
    if (caps.canOpenInbox) return "open_inbox";
  }
  return null;
}

/**
 * Resolves the concrete handler for an `unstick` block: prefers a sanitized external
 * URL when `canOpenUrl` is available, otherwise falls back to existing in-plugin
 * thread or Mentions navigation.
 * @param {CatchupUnstickBlock} block
 * @param {{ canOpenThread: boolean; canOpenInbox: boolean; canOpenUrl: boolean }} caps
 * @returns {"open_url" | "open_thread" | "open_inbox" | null}
 */
export function resolveUnstickBlockActionTarget(block, caps) {
  if (!block || block.type !== "unstick") return null;
  if (block.url && caps.canOpenUrl) return "open_url";
  if (caps.canOpenThread) return "open_thread";
  if (caps.canOpenInbox) return "open_inbox";
  return null;
}

/**
 * Computes which Row-5 navigation buttons are already rendered by sanitized `blocks`
 * so the card never displays duplicate "Open thread" or "Open Mentions" buttons.
 * @param {readonly CatchupBlock[]} blocks
 * @param {{ canOpenThread: boolean; canOpenInbox: boolean; canOpenUrl: boolean }} caps
 * @returns {{ handlesOpenThread: boolean; handlesOpenInbox: boolean }}
 */
export function resolveBlockActionOwnership(blocks, caps) {
  let handlesOpenThread = false;
  let handlesOpenInbox = false;
  for (const block of blocks ?? []) {
    if (!block || typeof block !== "object") continue;
    const target =
      block.type === "ask"
        ? resolveAskBlockActionTarget(block, caps)
        : block.type === "unstick"
          ? resolveUnstickBlockActionTarget(block, caps)
          : null;
    if (target === "open_thread") handlesOpenThread = true;
    else if (target === "open_inbox") handlesOpenInbox = true;
  }
  return { handlesOpenThread, handlesOpenInbox };
}

export function cleanReceiptText(raw, maxLen = MAX_RECEIPT_LEN) {
  if (typeof raw !== "string") return null;
  const withoutControls = scrubCatchupText(raw).trim();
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

export const CATCHUP_AGING_THRESHOLDS = Object.freeze({
  needsYouWarmingMs: 30 * 60_000,
  needsYouOverdueMs: 4 * 60 * 60_000,
  readyWarmingMs: 2 * 60 * 60_000,
  readyOverdueMs: 24 * 60 * 60_000,
  inProgressStalledMs: 20 * 60_000,
});

/** @param {number} ms */
export function formatDurationCompact(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return "<1m";
  const mins = Math.floor(ms / 60_000);
  if (mins < 1) return "<1m";
  if (mins < 60) return `${mins}m`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

function validPositiveMs(ts) {
  return typeof ts === "number" && Number.isFinite(ts) && ts > 0 ? ts : null;
}

/**
 * Pure Toyota Value-Stream (Process Time vs. Wait Time) and Andon aging derivation.
 * Keeps normal work quiet, makes waiting waste legible in one phrase, and flags
 * silent in-progress work (Jidoka) without adding extra rows or charts.
 * @param {Pick<CatchupCard, "bucket" | "activityMs" | "displayActivityMs" | "workStartedAtMs" | "waitingSinceMs" | "completedAtMs" | "hasWorkEvidence" | "hasCompletionEvidence" | "checkedAtMs" | "ageText" | "orderUpState" | "statusLine">} card
 * @param {number} nowMs
 * @returns {CatchupCardTiming}
 */
export function deriveCardTiming(card, nowMs) {
  const safeNow = Number.isFinite(nowMs) && nowMs > 0 ? nowMs : 0;
  const activity = validPositiveMs(card?.activityMs);
  const displayActivity = validPositiveMs(card?.displayActivityMs) ?? activity;
  const workStart = validPositiveMs(card?.workStartedAtMs);
  // Explicit `waitingSinceMs: null` (e.g. a review binding without `updatedAt`) intentionally
  // declines to infer review wait duration from incidental thread activity.
  const waitStart =
    card?.waitingSinceMs === null
      ? null
      : (validPositiveMs(card?.waitingSinceMs) ?? displayActivity);
  const checkedAt = validPositiveMs(card?.checkedAtMs);

  if (card?.bucket === "needs_you" || card?.bucket === "ready_to_check") {
    const waitMs = waitStart !== null && safeNow >= waitStart ? safeNow - waitStart : null;
    const workMs =
      workStart !== null && waitStart !== null && waitStart > workStart
        ? waitStart - workStart
        : null;

    /** @type {CatchupAgingTier} */
    let agingTier = "fresh";
    if (waitMs !== null) {
      if (card.bucket === "needs_you") {
        if (waitMs >= CATCHUP_AGING_THRESHOLDS.needsYouOverdueMs) agingTier = "overdue";
        else if (waitMs >= CATCHUP_AGING_THRESHOLDS.needsYouWarmingMs) agingTier = "warming";
      } else {
        if (waitMs >= CATCHUP_AGING_THRESHOLDS.readyOverdueMs) agingTier = "overdue";
        else if (waitMs >= CATCHUP_AGING_THRESHOLDS.readyWarmingMs) agingTier = "warming";
      }
    }

    const waitText =
      waitMs === null
        ? null
        : waitMs < 60_000
          ? "waiting now"
          : `waiting ${formatDurationCompact(waitMs)}`;
    let label;
    if (workMs !== null && workMs >= 60_000 && waitText) {
      label = `${formatDurationCompact(workMs)} work · ${waitText}`;
    } else if (waitText) {
      label = waitText;
    } else {
      label = card.ageText ?? null;
    }

    const waitRatio =
      workMs !== null && workMs > 0 && waitMs !== null && waitMs > workMs
        ? waitMs / (workMs + waitMs)
        : null;

    return {
      workMs,
      waitMs,
      activeMs: null,
      silenceMs: null,
      agingTier,
      label,
      waitRatio,
      isStalled: false,
    };
  }

  if (card?.bucket === "in_progress") {
    const isQueuedOnly =
      workStart === null &&
      card.hasWorkEvidence !== true &&
      (card.orderUpState === "pending" || /\b(?:waiting|pending|queued)\b/i.test(card.statusLine ?? ""));
    // Require actual evidence of active work (explicit `hasWorkEvidence: true` or explicit
    // `workStartedAtMs`) before asserting `running ...` or flagging Jidoka stalls. Masked
    // non-viewer waits projected neutrally as `running` set `hasWorkEvidence: false` and render
    // neutral elapsed time without leaking decision state.
    const hasActiveWork =
      !isQueuedOnly &&
      (card.hasWorkEvidence === true || (card.hasWorkEvidence === undefined && workStart !== null));
    const activeMs =
      hasActiveWork && workStart !== null && safeNow >= workStart ? safeNow - workStart : null;
    const silenceMs =
      displayActivity !== null && safeNow >= displayActivity ? safeNow - displayActivity : null;
    const isStalled =
      hasActiveWork &&
      silenceMs !== null &&
      silenceMs >= CATCHUP_AGING_THRESHOLDS.inProgressStalledMs;
    /** @type {CatchupAgingTier} */
    const agingTier = isStalled ? "stalled" : "quiet";

    let label = null;
    if (isQueuedOnly) {
      label =
        silenceMs !== null
          ? silenceMs < 60_000
            ? "queued now"
            : `queued ${formatDurationCompact(silenceMs)}`
          : card.ageText ?? null;
    } else if (isStalled && silenceMs !== null) {
      label =
        activeMs !== null && activeMs > silenceMs + 60_000
          ? `running ${formatDurationCompact(activeMs)} · quiet ${formatDurationCompact(silenceMs)}`
          : `quiet ${formatDurationCompact(silenceMs)}`;
    } else if (activeMs !== null) {
      label = `running ${formatDurationCompact(activeMs)}`;
    } else {
      label =
        card.ageText ??
        (displayActivity !== null && safeNow >= displayActivity
          ? formatAgeMs(displayActivity, safeNow)
          : null);
    }

    return {
      workMs: null,
      waitMs: null,
      activeMs,
      silenceMs,
      agingTier,
      label,
      waitRatio: null,
      isStalled,
    };
  }

  // `done_today` stays calm and quiet. Ghost Kitchen persists `checkedAtMs` as the observed
  // activity watermark (not a separate wall-clock ack), so omit synthetic wait subtraction here.
  // Require both actual completion evidence AND a trustworthy completion timestamp (`completedAtMs`,
  // separate from latest thread/reply activity) for completion wording ("done ...") and work-duration
  // labels; parked/paused threads, ordinary updates, check/ack timestamps alone, and ambiguous
  // completion timestamps fall back to neutral activity age only.
  const hasCompleted = card?.hasCompletionEvidence === true;
  const completedAt = hasCompleted ? validPositiveMs(card?.completedAtMs) : null;
  if (!hasCompleted || completedAt === null) {
    const label =
      displayActivity !== null && safeNow >= displayActivity
        ? formatAgeMs(displayActivity, safeNow)
        : (card?.ageText ?? null);
    return {
      workMs: null,
      waitMs: null,
      activeMs: null,
      silenceMs: null,
      agingTier: "quiet",
      label,
      waitRatio: null,
      isStalled: false,
    };
  }

  const workMs =
    workStart !== null && completedAt > workStart ? completedAt - workStart : null;
  const completedAge = safeNow >= completedAt ? formatAgeMs(completedAt, safeNow) : null;
  const updatedAge =
    displayActivity !== null && displayActivity > completedAt && safeNow >= displayActivity
      ? formatAgeMs(displayActivity, safeNow)
      : null;
  const laterUpdateSuffix =
    updatedAge && updatedAge !== completedAge ? ` · updated ${updatedAge}` : "";

  let label = null;
  if (workMs !== null && workMs >= 60_000) {
    label = `done · ${formatDurationCompact(workMs)} work${laterUpdateSuffix}`;
  } else if (safeNow >= completedAt) {
    const age = safeNow - completedAt;
    const baseDone = age < 60_000 ? "done now" : `done ${formatDurationCompact(age)} ago`;
    label = `${baseDone}${laterUpdateSuffix}`;
  } else {
    label =
      displayActivity !== null && safeNow >= displayActivity
        ? formatAgeMs(displayActivity, safeNow)
        : (card?.ageText ?? null);
  }

  return {
    workMs,
    waitMs: null,
    activeMs: null,
    silenceMs: null,
    agingTier: "quiet",
    label,
    waitRatio: null,
    isStalled: false,
  };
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
  return match ? `PR #${match[1]}` : "PR";
}

// Only the authorized per-thread binding can grant a review. Message and run
// timestamps are deliberately excluded from the persisted review identity.
function pendingReview(linked, url, viewer) {
  const review = linked?.review;
  if (linked?.state !== "succeeded" || review?.state !== "open" || review.merged !== false ||
      review.assignee !== viewer || (review.action !== "review" && review.action !== "merge") ||
      typeof review.head !== "string" || !review.head.trim() ||
      typeof review.requestId !== "string" || !review.requestId.trim() || !url) return null;
  const pr = new URL(url);
  const match = /^\/[^/]+\/[^/]+\/pull\/([1-9]\d*)\/?$/.exec(pr.pathname);
  if (pr.origin !== "https://github.com" || !match) return null;
  const identity = [pr.pathname.replace(/\/$/, ""), review.action, review.head, review.requestId];
  return {
    label: (review.action === "merge" ? "Decide on merge" : "Review") + " PR #" + match[1],
    watermark: "review:" + sha256Hex(JSON.stringify(identity)).slice(0, 32),
  };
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
export function observeThreadWatermark(thread, mention = null, linked = null, blocks = null) {
  const reply = newestReplyOf(thread);
  const lastAtSecs = Number(thread?.lastAt) || 0;
  const replyAtSecs = reply ? reply.at : 0;
  const ownerMentionAtSecs = Number(mention?.owner_mention?.event_time) || 0;
  const latestMentionAtSecs = Number(mention?.latest_event_time) || 0;
  const mentionAtSecs = Math.max(ownerMentionAtSecs, latestMentionAtSecs);
  const linkedMs = linked ? parseIsoMs(linked.updatedAt) : 0;

  // The newest summary may belong to an agent no row here carries.
  let latestAgentAtSecs = Number(thread?.agentFacts?.lastSummaryAt) || 0;
  for (const agent of boardAgents(thread)) {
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

  const agentsAtMax = boardAgents(thread)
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
  const blockSeg = blockWatermarkSegment(blocks);
  if (blockSeg) {
    parts.push(`b:${blockSeg}`);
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
  const linkedToken = linked?.runId
    ? `u:${sha256Hex(`${String(linked.runId).toLowerCase()}|${String(linked.state || "")}|${linkedMs}`).slice(0, 16)}:${linkedMs}`
    : null;
  const watermarkId = threadToken
    ? linkedToken
      ? `${threadToken}|${linkedToken}`
      : threadToken
    : null;
  return { activityMs, displayActivityMs, watermarkId };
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

  active.sort((a, b) => {
    const rank = (entry) => (entry.resolved.state === "working" ? 0 : 1);
    const byState = rank(a) - rank(b);
    if (byState !== 0) return byState;
    const byAt = (Number(b.agent.at) || 0) - (Number(a.agent.at) || 0);
    if (byAt !== 0) return byAt;
    const aId = typeof a.agent.summaryId === "string" ? a.agent.summaryId : "";
    const bId = typeof b.agent.summaryId === "string" ? b.agent.summaryId : "";
    return bId > aId ? 1 : bId < aId ? -1 : 0;
  });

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

  const linkedText = linked?.maskedWait ? null : cleanReceiptText(linked?.outcome);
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
  candidates.sort((a, b) => {
    const order = b.atMs - a.atMs || b.rank - a.rank;
    if (order || !a.agentEntry || !b.agentEntry) return order;
    // Match rosterFacts so opening the receipt acknowledges the displayed revision.
    const left = a.agentEntry.agent.summaryId ?? "";
    const right = b.agentEntry.agent.summaryId ?? "";
    return left === right ? 0 : left > right ? -1 : 1;
  });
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
  if (
    !activity ||
    activity.status !== "live" ||
    typeof activity.viewer !== "string" ||
    !HEX64.test(activity.viewer)
  ) {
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
      // Centrally normalize masked non-viewer waiting bindings without mutating caller input,
      // stripping all decision-bearing fields before any board consumer (receipts, Ask blocks,
      // evidence rows, review projection, timing) can read them.
      const normalized =
        binding.maskedWait === true
          ? {
              ...binding,
              state: binding.state === "waiting" ? "running" : binding.state,
              step: null,
              outcome: null,
              blocker: null,
              prOpenUnmerged: false,
              review: null,
            }
          : binding;
      result.set(rKey, normalized);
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

function cleanAuthorizedDisplayName(raw) {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || HEX64.test(trimmed)) return null;
  return cleanShortString(trimmed, 48);
}

function resolveAuthorizedAuthorName(raw, thread, viewer, { allowDisplayName = false } = {}) {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (HEX64.test(trimmed)) {
    const norm = trimmed.toLowerCase();
    if (viewer && norm === viewer) return "You";
    if (thread?.starter?.pubkey?.toLowerCase() === norm) {
      return cleanAuthorizedDisplayName(thread.starter.name);
    }
    for (const p of thread?.participants ?? []) {
      if (p?.pubkey?.toLowerCase() === norm) {
        return cleanAuthorizedDisplayName(p.name);
      }
    }
    for (const a of thread?.agents ?? []) {
      if (a?.pubkey?.toLowerCase() === norm) {
        return cleanAuthorizedDisplayName(a.name);
      }
    }
    return null;
  }
  return allowDisplayName ? cleanAuthorizedDisplayName(trimmed) : null;
}

/**
 * Builds an event-matched inline `sourceOfTruth` excerpt strictly from a single
 * viewer-authorized observed event (never pairing one event's excerpt with another
 * event's author or timestamp, and never leaking raw 64-hex pubkeys).
 */
function buildThreadSourceOfTruth({ thread, channelLabel, liveMention, viewer, nowMs }) {
  if (typeof viewer !== "string" || !HEX64.test(viewer)) return null;
  const ownerMention = liveMention?.owner_mention;
  if (ownerMention?.unread && typeof ownerMention.preview === "string" && ownerMention.preview.trim()) {
    const atMs = (Number(ownerMention.event_time) || 0) * 1000;
    return sanitizeCatchupSourceContext({
      kind: "thread",
      label: `${channelLabel} mention`,
      author: resolveAuthorizedAuthorName(ownerMention.author, thread, viewer, {
        allowDisplayName: false,
      }),
      timestamp: formatAgeMs(atMs, nowMs),
      excerpt: ownerMention.preview,
      url: null,
    });
  }

  const reply = newestReplyOf(thread);
  if (reply && typeof reply.preview === "string" && reply.preview.trim()) {
    const author =
      cleanAuthorizedDisplayName(reply.author?.name) ??
      resolveAuthorizedAuthorName(reply.author?.pubkey, thread, viewer, {
        allowDisplayName: false,
      });
    return sanitizeCatchupSourceContext({
      kind: "thread",
      label: `${channelLabel} reply`,
      author,
      timestamp: formatAgeMs((reply.at || 0) * 1000, nowMs),
      excerpt: reply.preview,
      url: null,
    });
  }

  if (typeof thread?.lastPreview === "string" && thread.lastPreview.trim() && Number(thread.lastAt) > 0) {
    const lastMs = Number(thread.lastAt) * 1000;
    return sanitizeCatchupSourceContext({
      kind: "thread",
      label: `${channelLabel} thread`,
      author: resolveAuthorizedAuthorName(thread.lastAuthor, thread, viewer, {
        allowDisplayName: true,
      }),
      timestamp: formatAgeMs(lastMs, nowMs),
      excerpt: thread.lastPreview,
      url: null,
    });
  }

  if (typeof thread?.rootPreview === "string" && thread.rootPreview.trim() && thread.starter) {
    const author =
      cleanAuthorizedDisplayName(thread.starter.name) ??
      resolveAuthorizedAuthorName(thread.starter.pubkey, thread, viewer, {
        allowDisplayName: false,
      });
    const startedMs = (Number(thread.startedAt) || 0) * 1000;
    return sanitizeCatchupSourceContext({
      kind: "thread",
      label: `${channelLabel} thread`,
      author,
      timestamp: formatAgeMs(startedMs, nowMs),
      excerpt: thread.rootPreview,
      url: null,
    });
  }

  return null;
}

/**
 * Builds typed `show` / `ask` / `unstick` blocks for an authorized `needs_you` thread card
 * strictly from current viewer-authorized thread/inbox fields and optional already-verified
 * `VerifiedLinkedBinding` projections (zero new RPCs, zero external connectors/grants).
 */
function buildThreadNeedsYouBlocks({
  thread,
  channelLabel,
  agentInfo,
  liveMention,
  linked,
  linkedPrTag,
  nowSecs,
  paused,
  viewer,
  activityMs,
}) {
  if (typeof viewer !== "string" || !HEX64.test(viewer)) return null;
  /** @type {CatchupBlock[]} */
  const rawBlocks = [];
  /** @type {CatchupShowRow[]} */
  const showRows = [];

  const leadNeedsYou = agentInfo.needsYou[0]?.agent ?? null;
  const leadBlocked = agentInfo.blocked[0]?.agent ?? null;
  const leadAgent = leadNeedsYou ?? leadBlocked;
  if (leadAgent) {
    const agentName = plainText(leadAgent.name || "", 48);
    if (agentName) {
      showRows.push({
        label: "Agent",
        value: agentName,
        tone: leadBlocked ? "danger" : "warning",
      });
    }
    const stateLabel = stateWords(leadAgent, nowSecs, paused);
    if (stateLabel) {
      showRows.push({
        label: "State",
        value: stateLabel,
        tone: leadBlocked ? "danger" : "warning",
      });
    }
  }
  if (paused) {
    const pausedByYou = Boolean(
      viewer &&
        typeof thread?.paused?.pubkey === "string" &&
        thread.paused.pubkey.toLowerCase() === viewer,
    );
    const pauser = pausedByYou ? "you" : plainText(thread?.paused?.name || "owner", 24) || "owner";
    showRows.push({ label: "Thread", value: `Paused by ${pauser}`, tone: "warning" });
  }
  if (linked) {
    showRows.push({
      label: "Run",
      value: linkedPrTag ? `${linked.state} · ${linkedPrTag}` : linked.state,
      tone: linked.state === "failed" ? "danger" : "warning",
    });
    if (linked.step && !linked.maskedWait) {
      showRows.push({ label: "Step", value: linked.step });
    }
  }
  if (showRows.length === 0 && liveMention?.owner_mention?.unread) {
    showRows.push({ label: "Channel", value: channelLabel, tone: "warning" });
  }

  if (showRows.length > 0) {
    rawBlocks.push({
      id: "evidence",
      revision: 1,
      updatedAtMs: activityMs || null,
      type: "show",
      variant: "evidence",
      title: null,
      rows: showRows,
    });
  }

  if (leadBlocked) {
    const atMs = (Number(leadBlocked.at) || 0) * 1000 || activityMs || null;
    rawBlocks.push({
      id: "unstick-blocked",
      revision: 1,
      updatedAtMs: atMs,
      type: "unstick",
      kind: "decision",
      prompt:
        cleanReceiptText(leadBlocked.text, MAX_BLOCK_TEXT_LEN) ||
        cleanReceiptText(leadBlocked.reason, MAX_BLOCK_TEXT_LEN) ||
        "Agent is blocked and needs your decision in this thread.",
      actionLabel: "Open thread",
      url: null,
    });
  } else if (linked?.state === "failed") {
    const atMs = parseIsoMs(linked.updatedAt) || activityMs || null;
    rawBlocks.push({
      id: "unstick-linked-fail",
      revision: 1,
      updatedAtMs: atMs,
      type: "unstick",
      kind: "decision",
      prompt:
        cleanReceiptText(linked.blocker, MAX_BLOCK_TEXT_LEN) ||
        "Linked run failed; open the thread to review.",
      actionLabel: "Open thread",
      url: null,
    });
  } else if (paused) {
    rawBlocks.push({
      id: "unstick-paused",
      revision: 1,
      updatedAtMs: activityMs || null,
      type: "unstick",
      kind: "access",
      prompt: "Thread agents are paused; open the thread to review or resume.",
      actionLabel: "Open thread",
      url: null,
    });
  } else {
    const prompt =
      cleanReceiptText(leadNeedsYou?.text, MAX_BLOCK_TEXT_LEN) ||
      cleanReceiptText(linked?.blocker, MAX_BLOCK_TEXT_LEN) ||
      (liveMention?.owner_mention?.unread
        ? "You were mentioned in this thread; open to respond."
        : "Your response is needed before work can continue.");
    const atMs =
      (Number(leadNeedsYou?.at) || 0) * 1000 ||
      (Number(liveMention?.owner_mention?.event_time) || 0) * 1000 ||
      parseIsoMs(linked?.updatedAt) ||
      activityMs ||
      null;
    rawBlocks.push({
      id: "ask-respond",
      revision: 1,
      updatedAtMs: atMs,
      type: "ask",
      prompt,
      actionLabel: "Open thread",
      actionKind: "decide",
      tone: "primary",
    });
  }

  const sanitized = sanitizeCatchupBlocks(rawBlocks);
  return sanitized.length > 0 ? sanitized : null;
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
  linkedBindings,
  orderUp = null,
  catchupState = {},
  nowMs = Date.now(),
  localDayStartMs,
} = {}) {
  const dayStartMs = localDayStartMs ?? startOfLocalDayMs(nowMs);
  const nowSecs = Math.floor(nowMs / 1000);
  const feedHealth = resolveFeedHealth(activity, nowSecs);
  const viewer =
    typeof activity?.viewer === "string" && HEX64.test(activity.viewer)
      ? activity.viewer.toLowerCase()
      : null;
  const hasVerifiedViewer = viewer !== null;
  // Per `contracts.ts:92-96`, null/absent/malformed viewer routes nothing to the inbox
  // and never infers viewer identity or write authority from `canPost`.
  const inboxLive = hasVerifiedViewer && inbox?.status === "live" && !inbox?.error;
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
  const channelPerms = new Map();
  const conflictedChannels = new Set();

  for (const ch of activity?.channels ?? []) {
    if (typeof ch?.channel !== "string" || !UUID_RE.test(ch.channel)) continue;
    const chId = ch.channel.toLowerCase();
    const perm = typeof ch.canPost === "boolean" ? ch.canPost : null;
    if (channelPerms.has(chId) && channelPerms.get(chId) !== perm) {
      conflictedChannels.add(chId);
    } else {
      channelPerms.set(chId, perm);
    }
  }

  for (const ch of activity?.channels ?? []) {
    if (typeof ch?.channel !== "string" || !UUID_RE.test(ch.channel)) continue;
    const chId = ch.channel.toLowerCase();
    const channelLabel = ch.name ? `#${plainText(ch.name, 48)}` : "Shared channel";
    const chConflicted = conflictedChannels.has(chId);
    const chWritable =
      feedHealth === "live" && hasVerifiedViewer && !chConflicted && channelPerms.get(chId) === true;
    const chGuest =
      feedHealth === "live" && hasVerifiedViewer && !chConflicted && channelPerms.get(chId) === false;
    if (feedHealth === "live" && hasVerifiedViewer && !authorizedChannelsById.has(chId)) {
      authorizedChannelsById.set(chId, {
        channel: ch.channel,
        label: channelLabel,
        writable: chWritable,
        guest: chGuest,
      });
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
      const liveMention = inboxLive ? mention : null;
      const unreadOwnerMention = Boolean(liveMention?.owner_mention?.unread);
      const paused = Boolean(thread.paused);
      const agentInfo = classifyThreadAgents(boardAgents(thread), viewer, nowSecs, paused);
      let actor = buildPersonaActor(agentInfo.primary);

      // Only attach strictly verified per-thread run bindings (never text-regex or host-wide runs).
      const linked = verifiedBindings.get(tKey) ?? null;
      const linkedPrUrl = linked ? sanitizeExternalUrl(linked.prUrl ?? null) : null;
      const linkedPrTag = prShortLabel(linkedPrUrl);

      const baseWm = observeThreadWatermark(thread, liveMention, linked);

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

      // On missing/malformed viewer, guest, conflicted, or unhealthy channels — and on needs_you
      // cards with unknown canPost — suppress preview-derived titles and receipts so unverified
      // text never leaks onto the card. Non-needs_you cards with a verified viewer on live,
      // non-conflicted, non-guest channels preserve Phase A/B parity when `canPost` is omitted.
      const allowPreviewText = isNeedsYou
        ? chWritable
        : feedHealth === "live" && hasVerifiedViewer && !chConflicted && !chGuest;
      const title = allowPreviewText
        ? cleanReceiptText(thread.rootPreview || liveMention?.preview || thread.lastPreview || "", 110) ||
          "Channel thread"
        : `${channelLabel} thread`;

      /** @type {CatchupSourceContext | null} */
      let sourceOfTruth = null;
      /** @type {readonly CatchupBlock[] | null} */
      let blocks = null;
      if (isNeedsYou) {
        if (chWritable) {
          sourceOfTruth = buildThreadSourceOfTruth({
            thread,
            channelLabel,
            liveMention,
            viewer,
            nowMs,
          });
          blocks = buildThreadNeedsYouBlocks({
            thread,
            channelLabel,
            agentInfo,
            liveMention,
            linked,
            linkedPrTag,
            nowSecs,
            paused,
            viewer,
            activityMs: baseWm.activityMs,
          });
        } else if (chGuest) {
          // Guest (read-only) channels suppress thread excerpts and ask actions; show only a
          // static access unstick block so unauthorized content never leaks into the card.
          const guestBlocks = sanitizeCatchupBlocks([
            {
              id: "unstick-access",
              revision: 1,
              updatedAtMs: baseWm.activityMs || null,
              type: "unstick",
              kind: "access",
              prompt: "Read-only access in this channel; open the thread to view.",
              actionLabel: "Open thread",
              url: null,
            },
          ]);
          blocks = guestBlocks.length > 0 ? guestBlocks : null;
        }
      }

      const {
        activityMs: threadActivityMs,
        displayActivityMs,
        watermarkId,
      } = blocks && blocks.length > 0
        ? observeThreadWatermark(thread, liveMention, linked, blocks)
        : baseWm;
      const hasBlocking = hasBlockingBlock(blocks);
      const isActive =
        !isNeedsYou &&
        !hasBlocking &&
        (agentInfo.active.length > 0 || linked?.state === "running" || linked?.state === "pending");

      const review = chWritable && !paused && !isNeedsYou && !hasBlocking && !isActive
        ? pendingReview(linked, linkedPrUrl, viewer)
        : null;

      // Legacy timestamps and run IDs cannot prove a matching head and request.
      const checked = review && checkedAtMs !== null && checkedWatermarkId === review.watermark;

      const ready = review && !checked;
      if (!ready && !isNeedsYou && !hasBlocking && !isActive && displayActivityMs < dayStartMs && !liveMention?.unread) {
        continue;
      }

      /** @type {CatchupBucket} */
      let bucket;
      let priority;
      let statusLine;
      /** @type {"danger" | "warning" | "accent" | "success" | "muted"} */
      let statusTone;
      let receipt;
      /** @type {CatchupReceiptSource | null} */
      let receiptSource = null;

      let agentCompletion = null;
      let linkedSucceeded = false;

      if (isNeedsYou) {
        bucket = "needs_you";
        priority = agentInfo.needsYou.length > 0 ? 0 : unreadOwnerMention ? 1 : 2;
        statusTone = agentInfo.blocked.length > 0 || linked?.state === "failed" ? "danger" : "warning";
        if (agentInfo.needsYou.length > 0) {
          const lead = agentInfo.needsYou[0].agent;
          statusLine = `${plainText(lead.name, 32)} · ${stateWords(lead, nowSecs, paused)}`;
          receipt = chWritable
            ? cleanReceiptText(lead.text || liveMention?.owner_mention?.preview || thread.lastPreview)
            : null;
          receiptSource = receipt ? (lead.text ? "summary" : "excerpt") : null;
        } else if (unreadOwnerMention) {
          statusLine = "Mentioned you";
          receipt = chWritable
            ? cleanReceiptText(liveMention?.owner_mention?.preview || liveMention?.preview || thread.lastPreview)
            : null;
          receiptSource = receipt ? "excerpt" : null;
        } else if (agentInfo.blocked.length > 0) {
          const lead = agentInfo.blocked[0].agent;
          statusLine = `${plainText(lead.name, 32)} · Blocked`;
          receipt = chWritable
            ? cleanReceiptText(lead.text || lead.reason || thread.lastPreview)
            : null;
          receiptSource = receipt ? (lead.text ? "summary" : "status") : null;
        } else {
          statusLine = linked?.state === "failed" ? "Linked run failed" : "Linked run needs decision";
          receipt = chWritable
            ? cleanReceiptText(linked?.blocker || linked?.step || thread.lastPreview)
            : null;
          receiptSource = receipt ? "status" : null;
        }
      } else if (isActive) {
        bucket = "in_progress";
        priority = 5;
        statusTone = "accent";
        const lead = agentInfo.active[0]?.agent ?? null;
        const base = lead ? stateWords(lead, nowSecs, paused) : `Run · ${linked?.state ?? "running"}`;
        statusLine = linkedPrTag ? `${base} · ${linkedPrTag}` : base;
        const newestReply = newestReplyOf(thread);
        const linkedStep = linked?.maskedWait ? null : linked?.step;
        receipt = allowPreviewText
          ? cleanReceiptText(lead?.text || linkedStep || newestReply?.preview || thread.lastPreview)
          : null;
        receiptSource = receipt ? (lead?.text ? "summary" : linkedStep ? "status" : "excerpt") : null;
      } else {
        bucket = ready ? "ready_to_check" : "done_today";
        priority = ready ? 8 : 20;
        statusTone = ready ? "warning" : "muted";
        if (bucket === "done_today" && !paused) {
          agentCompletion = verifiedAgentCompletion(thread, agentInfo, ch);
          linkedSucceeded = linked?.state === "succeeded";
        }
        const pausedByYou = Boolean(
          paused &&
            viewer &&
            typeof thread.paused?.pubkey === "string" &&
            thread.paused.pubkey.toLowerCase() === viewer,
        );
        const baseStatus = paused
          ? `Paused by ${plainText(pausedByYou ? "you" : thread.paused?.name || "owner", 24)}`
          : agentCompletion || linkedSucceeded
            ? "Finished"
            : liveMention?.unread
              ? "Unread reply"
              : "Updated today";
        if (ready) statusLine = review.label;
        else if (checked) statusLine = `Checked · ${linkedPrTag}`;
        else statusLine = linkedPrTag ? `${baseStatus} · ${linkedPrTag}` : baseStatus;
        if (allowPreviewText) {
          const picked = pickNewestReceipt(thread, agentInfo, liveMention, linked);
          receipt = picked.receipt;
          receiptSource = picked.receiptSource;
          if (picked.winningAgentEntry) actor = buildPersonaActor(picked.winningAgentEntry);
        } else {
          receipt = null;
          receiptSource = null;
        }
      }

      const starter = thread.starter?.pubkey?.toLowerCase();
      const knownDone = bucket === "done_today" && chWritable && HEX64.test(starter ?? "");
      const teamActivity = knownDone && starter !== viewer && thread.viewerMentioned === false && inboxLive && inbox.supported !== false &&
        !mention?.owner_mention && mention?.mentioned_key !== viewer && !linked &&
        !ch.agentsPending && thread.agentFacts?.complete === true && thread.agentFacts.viewerOwnsAgent === false;
      // Only the standalone hook omits bindings. A configured feed can lose
      // a route during refresh, including when other routes are still live.
      const noPr = linkedBindings === undefined ||
        (linked?.state === "succeeded" && !linked.prUrl && !linked.review);
      const result = noPr && knownDone && starter === viewer && !ch.agentsPending && !paused && catchupState && checkKey
        ? latestResult(thread, agentInfo) : null;
      const seenKey = result && resultKey(checkKey);
      const seenAt = seenKey ? checkedMap[seenKey] ?? 0 : 0;
      const seenToken = seenKey && watermarkMap[seenKey];
      // Match progress.mjs ordering only when both revisions are known.
      const revised = result && result.ms === seenAt && /^result:summary:[a-f0-9]{64}$/.test(seenToken) &&
        result.token.length === seenToken.length && result.token > seenToken;
      const previousReview = !linked && checkedWatermarkId?.startsWith("review:") ? checkedAtMs : null;
      const newResult = Boolean(result && result.ms >= dayStartMs && result.ms <= nowMs &&
        result.ms > (previousReview ?? 0) &&
        (result.ms > seenAt || revised));

      const hasWorkingAgent = agentInfo.active.some((e) => e.resolved.state === "working");
      const hasWaitingAgent = agentInfo.active.some((e) => e.resolved.state === "waiting");
      const hasOpenUnmergedPr = Boolean(
        linked?.state === "succeeded" &&
          linkedPrUrl &&
          !checked &&
          (linked?.review !== undefined && linked?.review !== null
            ? linked.review.state === "open" && linked.review.merged === false
            : linked?.prOpenUnmerged === true),
      );
      const driveState = deriveThreadDriveState({
        isNeedsYou,
        hasBlocking,
        ready: Boolean(ready),
        paused,
        hasWorkingAgent,
        hasWaitingAgent,
        linkedState: linked?.state ?? null,
        hasOpenUnmergedPr,
      });

      // Derive `waitingSinceMs` for `needs_you` from the earliest unresolved mention/decision/blocker
      // timestamp (latest activity only fallback), and for `ready_to_check` strictly from `linked.updatedAt`
      // without inferring review wait from incidental thread activity, while keeping `activityMs`/`watermarkId`
      // strictly tracking latest thread/review state.
      let waitingSinceMs = null;
      if (bucket === "needs_you") {
        const waitTriggers = [];
        if (unreadOwnerMention) {
          const mentionAtMs = (Number(liveMention?.owner_mention?.event_time) || 0) * 1000;
          if (mentionAtMs > 0) waitTriggers.push(mentionAtMs);
        }
        for (const entry of agentInfo.needsYou) {
          const atMs = (Number(entry?.agent?.at) || 0) * 1000;
          if (atMs > 0) waitTriggers.push(atMs);
        }
        for (const entry of agentInfo.blocked) {
          const atMs = (Number(entry?.agent?.at) || 0) * 1000;
          if (atMs > 0) waitTriggers.push(atMs);
        }
        if (linkedNeedsDecision) {
          const linkedAtMs = parseIsoMs(linked?.updatedAt);
          if (linkedAtMs > 0) waitTriggers.push(linkedAtMs);
        }
        waitingSinceMs =
          waitTriggers.length > 0
            ? Math.min(...waitTriggers)
            : displayActivityMs > 0
              ? displayActivityMs
              : null;
      } else if (bucket === "ready_to_check") {
        const linkedAtMs = parseIsoMs(linked?.updatedAt);
        waitingSinceMs = linkedAtMs > 0 ? linkedAtMs : null;
      }

      // A human thread root (`thread.startedAt`) is NOT evidence of agent/run work duration,
      // and a masked non-viewer wait projected neutrally as `running` (or a waiting agent alone)
      // cannot imply active work or Jidoka stalls. Require actual active work evidence before
      // stalling; omit fabricated work start times so cards show neutral elapsed time instead.
      const hasWorkEvidence =
        bucket === "in_progress" &&
        (hasWorkingAgent || (linked?.state === "running" && linked?.maskedWait !== true));
      const hasCompletionEvidence = Boolean(
        bucket === "done_today" && !paused && (agentCompletion || linkedSucceeded),
      );
      // Derive `completedAtMs` strictly from verified completion sources:
      // - complete, consistent, non-pending all-stopped agent roster (`agentCompletion`)
      // - independently verified succeeded linked run (`linked.updatedAt`)
      // Never infer completion timestamps from partial/stale agents, later human replies,
      // mentions, or check watermarks; leave `null` when a required timestamp is missing/ambiguous.
      let completedAtMs = null;
      if (hasCompletionEvidence) {
        const linkedCompletedAtMs = linkedSucceeded ? parseIsoMs(linked?.updatedAt) || null : null;
        if (agentCompletion && linkedSucceeded) {
          completedAtMs =
            linkedCompletedAtMs !== null
              ? Math.max(agentCompletion.completedAtMs, linkedCompletedAtMs)
              : null;
        } else if (agentCompletion) {
          completedAtMs = agentCompletion.completedAtMs;
        } else if (linkedSucceeded) {
          completedAtMs = linkedCompletedAtMs;
        }
      }
      const isStopped =
        bucket === "needs_you" &&
        (agentInfo.needsYou.length > 0 || agentInfo.blocked.length > 0 || linkedNeedsDecision);
      const workStartedAtMs = null;

      cards.push({
        key: checkKey ?? `thread:${tKey}`,
        newResult: newResult ? { activityMs: result.ms, watermarkId: result.token } : null,
        teamActivity,
        bucket,
        driveState,
        priority: newResult ? 19 : teamActivity ? 21 : priority,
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
        displayActivityMs,
        workStartedAtMs,
        waitingSinceMs,
        completedAtMs,
        hasWorkEvidence,
        hasCompletionEvidence,
        isStopped,
        watermarkId: review?.watermark ?? watermarkId,
        ageText: formatAgeMs(displayActivityMs, nowMs),
        unseen: bucket === "needs_you" || bucket === "ready_to_check",
        canCheck: bucket === "ready_to_check" && checkKey !== null && !hasBlocking,
        checkedAtMs: checked ? checkedAtMs : null,
        channel: ch.channel,
        root: thread.root,
        openable: hasVerifiedViewer,
        routeToInbox: false,
        prUrl: linkedPrUrl,
        artifactUrl: null,
        orderUpRunId: linked?.runId ?? null,
        orderUpState: linked?.state ?? null,
        sourceOfTruth,
        blocks,
      });
    }
  }

  // Surface unmatched unread owner mentions whose thread fell past the activity window,
  // strictly scoped to channels present in the live authorized activity snapshot
  // (never resurrecting revoked channels from inbox data).
  if (feedHealth === "live" && inboxLive) {
    for (const item of inbox?.items ?? []) {
      const rootId = item?.root_id ?? item?.root;
      if (!item?.owner_mention?.unread) continue;
      if (typeof item?.channel !== "string" || !UUID_RE.test(item.channel)) continue;
      if (typeof rootId !== "string" || !HEX64.test(rootId)) continue;
      const chInfo = authorizedChannelsById.get(item.channel.toLowerCase());
      if (!chInfo) continue;
      if (isOrderUpWorkerText(item.preview) || isOrderUpWorkerText(item.owner_mention?.preview)) continue;
      const tKey = normalizedThreadKey(item.channel, rootId);
      if (activityRoutes.has(tKey) || seenThreads.has(tKey)) continue;
      seenThreads.add(tKey);

      const mentionAtSecs = Number(item.owner_mention?.event_time || item.latest_event_time || 0) || 0;
      const mentionMs = mentionAtSecs * 1000;
      const title = chInfo.writable
        ? cleanReceiptText(item.preview || item.owner_mention?.preview || "", 110) ||
          `${chInfo.label} mention`
        : `${chInfo.label} mention`;
      const receipt = chInfo.writable
        ? cleanReceiptText(item.owner_mention?.preview || item.preview || "")
        : null;
      const checkKey = viewer ? scopedThreadCheckKey(viewer, chInfo.channel, rootId) : null;

      /** @type {CatchupSourceContext | null} */
      let mentionSource = null;
      /** @type {readonly CatchupBlock[] | null} */
      let mentionBlocks = null;
      if (chInfo.writable) {
        if (typeof item.owner_mention?.preview === "string" && item.owner_mention.preview.trim()) {
          const ownerMentionMs = (Number(item.owner_mention.event_time) || 0) * 1000;
          const author =
            viewer &&
            typeof item.owner_mention.author === "string" &&
            item.owner_mention.author.toLowerCase() === viewer
              ? "You"
              : null;
          mentionSource = sanitizeCatchupSourceContext({
            kind: "thread",
            label: `${chInfo.label} mention`,
            author,
            timestamp: formatAgeMs(ownerMentionMs, nowMs),
            excerpt: item.owner_mention.preview,
            url: null,
          });
        }
        const rawMentionBlocks = sanitizeCatchupBlocks([
          {
            id: "ask-mention",
            revision: 1,
            updatedAtMs: mentionMs || null,
            type: "ask",
            prompt: "You were mentioned in this channel; open Mentions to review and reply.",
            actionLabel: "Open Mentions",
            actionKind: "open",
            tone: "primary",
          },
        ]);
        mentionBlocks = rawMentionBlocks.length > 0 ? rawMentionBlocks : null;
      } else if (chInfo.guest) {
        const guestBlocks = sanitizeCatchupBlocks([
          {
            id: "unstick-access",
            revision: 1,
            updatedAtMs: mentionMs || null,
            type: "unstick",
            kind: "access",
            prompt: "Read-only access in this channel; open Mentions to view.",
            actionLabel: "Open Mentions",
            url: null,
          },
        ]);
        mentionBlocks = guestBlocks.length > 0 ? guestBlocks : null;
      }

      cards.push({
        key: checkKey ?? `mention:${tKey}`,
        bucket: "needs_you",
        driveState: "needs_owner",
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
        displayActivityMs: mentionMs,
        workStartedAtMs: null,
        waitingSinceMs: mentionMs > 0 ? mentionMs : null,
        completedAtMs: null,
        hasWorkEvidence: false,
        hasCompletionEvidence: false,
        isStopped: false,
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
        sourceOfTruth: mentionSource,
        blocks: mentionBlocks,
      });
    }
  }

  const timingByKey = new Map();
  for (const card of cards) {
    timingByKey.set(card.key, deriveCardTiming(card, nowMs));
  }

  cards.sort((a, b) => {
    const bd = CATCHUP_BUCKETS.indexOf(a.bucket) - CATCHUP_BUCKETS.indexOf(b.bucket);
    if (bd !== 0) return bd;
    if (a.bucket === "needs_you" || a.bucket === "ready_to_check") {
      if (a.priority !== b.priority) return a.priority - b.priority;
      // FIFO inside waiting buckets: longest waiting first prevents starvation.
      const aWait = timingByKey.get(a.key)?.waitMs ?? -1;
      const bWait = timingByKey.get(b.key)?.waitMs ?? -1;
      if (bWait !== aWait) return bWait - aWait;
      if (b.activityMs !== a.activityMs) return b.activityMs - a.activityMs;
      return a.title.localeCompare(b.title);
    }
    if (a.bucket === "in_progress") {
      // Jidoka: stalled active cards bubble above smoothly flowing ones.
      const aStalled = timingByKey.get(a.key)?.isStalled ? 0 : 1;
      const bStalled = timingByKey.get(b.key)?.isStalled ? 0 : 1;
      if (aStalled !== bStalled) return aStalled - bStalled;
    }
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

  /** @type {{ title: string; waitMs: number; bucket: "needs_you" | "ready_to_check" } | null} */
  let oldestWaiting = null;
  /** @type {number | null} */
  let oldestNeedsYouWaitMs = null;
  /** @type {number | null} */
  let oldestReadyWaitMs = null;
  for (const card of byBucket.needs_you) {
    const waitMs = timingByKey.get(card.key)?.waitMs ?? null;
    if (waitMs !== null && waitMs >= 0) {
      if (oldestNeedsYouWaitMs === null || waitMs > oldestNeedsYouWaitMs) {
        oldestNeedsYouWaitMs = waitMs;
      }
      if (!oldestWaiting || waitMs > oldestWaiting.waitMs) {
        oldestWaiting = { title: card.title, waitMs, bucket: "needs_you" };
      }
    }
  }
  for (const card of byBucket.ready_to_check) {
    const waitMs = timingByKey.get(card.key)?.waitMs ?? null;
    if (waitMs !== null && waitMs >= 0) {
      if (oldestReadyWaitMs === null || waitMs > oldestReadyWaitMs) {
        oldestReadyWaitMs = waitMs;
      }
      if (!oldestWaiting || waitMs > oldestWaiting.waitMs) {
        oldestWaiting = { title: card.title, waitMs, bucket: "ready_to_check" };
      }
    }
  }
  const stoppedCount = byBucket.needs_you.filter((card) => card.isStopped === true).length;
  const stalledActiveCount = byBucket.in_progress.filter(
    (card) => timingByKey.get(card.key)?.isStalled,
  ).length;

  /** @type {Record<ThreadDriveState, number>} */
  const driveCounts = {
    driving: 0,
    waiting_external: 0,
    needs_owner: 0,
    done: 0,
    parked: 0,
  };
  for (const card of cards) {
    if (Object.hasOwn(driveCounts, card.driveState)) {
      driveCounts[card.driveState] += 1;
    }
  }

  return {
    cards,
    byBucket,
    counts,
    driveCounts,
    buckets: CATCHUP_BUCKETS.filter(id => id !== "ready_to_check" ||
      cards.some(card => card.canCheck || card.checkedAtMs !== null)),
    catchupCount: counts.needs_you + counts.ready_to_check + counts.in_progress,
    attentionCount: counts.needs_you + counts.ready_to_check,
    nowMs,
    stoppedCount,
    waitingCount: counts.needs_you + counts.ready_to_check,
    oldestWaiting,
    oldestNeedsYouWaitMs,
    oldestReadyWaitMs,
    stalledActiveCount,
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
    for (const bucket of CATCHUP_BUCKETS) {
      if (bucket === "done_today") {
        // Prefer lanes with new results to routine updates, then team-only lanes.
        const rank = lane => lane.byBucket.done_today[0]?.priority ?? Infinity;
        if (rank(a) !== rank(b)) return rank(a) - rank(b);
      }
      const diff = b.counts[bucket] - a.counts[bucket];
      if (diff) return diff;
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
  if (counts.in_progress > 0) details.push(`${counts.in_progress} working`);
  if (readyKnown && counts.ready_to_check > 0) details.push(`${counts.ready_to_check} ready`);
  return details.length > 0 ? `Board · ${details.join(" · ")}` : "Board";
}
