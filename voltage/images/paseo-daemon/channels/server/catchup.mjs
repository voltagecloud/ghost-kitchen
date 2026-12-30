// Viewer-scoped, atomic catch-up check store + bounded, redirect-refusing loopback
// Order Up summary probe for Ghost Kitchen's top-level Catch-up Board (`buzz-channels`).

import { randomUUID } from "node:crypto";
import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import {
  isVisibleBoardThread,
  MAX_WATERMARK_LEN,
  observeThreadWatermark,
  sanitizeExternalUrl,
  acknowledgementKey,
  keepsSeenResult,
  resultKey,
  scopedThreadCheckKey,
} from "../shared/catchup-board.mjs";
import { freshness } from "../shared/thread-status.mjs";

export const MAX_STORE_ENTRIES = 500;
export const RETENTION_MS = 30 * 24 * 60 * 60 * 1000;
export const MAX_KEY_LEN = 180;
export const MAX_RESPONSE_BYTES = 512 * 1024;
const ORDER_UP_TIMEOUT_MS = 1_500;
const HEX64 = /^[0-9a-f]{64}$/i;

export function resolveCatchupStateFile(env = process.env) {
  const explicit = env.BUZZ_CATCHUP_STATE_FILE?.trim();
  if (explicit) return explicit;
  const paseoHome = env.PASEO_HOME?.trim() || path.join(env.HOME?.trim() || homedir(), ".paseo");
  return path.join(paseoHome, "buzz-catchup-state.json");
}

function emptyState(nowMs = Date.now()) {
  return { checked: {}, watermarks: {}, updatedAt: nowMs };
}

export function pruneChecked(checked, nowMs = Date.now(), watermarks = null) {
  const cutoff = nowMs - RETENTION_MS;
  const valid = Object.entries(checked)
    .filter(
      ([key, ts]) =>
        typeof key === "string" &&
        key.length > 0 &&
        key.length <= MAX_KEY_LEN &&
        typeof ts === "number" &&
        Number.isFinite(ts) &&
        ts >= 0,
    )
    .sort((a, b) => b[1] - a[1]);
  // A review revision has no activity TTL. Bound it independently of rolling history.
  const reviews = [];
  const recent = [];
  for (const entry of valid) {
    const [key, ts] = entry;
    if (/^review:[a-f0-9]{32}$/.test(watermarks?.[key] ?? "")) reviews.push(entry);
    else if (ts >= cutoff) recent.push(entry);
  }
  const entries = [...reviews.slice(0, MAX_STORE_ENTRIES), ...recent.slice(0, MAX_STORE_ENTRIES)];
  const prunedChecked = Object.fromEntries(entries);
  if (!watermarks) return prunedChecked;
  const prunedWatermarks = {};
  for (const [key] of entries) {
    const wm = watermarks[key];
    if (typeof wm === "string" && wm.length > 0 && wm.length <= MAX_WATERMARK_LEN) {
      prunedWatermarks[key] = wm;
    }
  }
  return { checked: prunedChecked, watermarks: prunedWatermarks };
}

/**
 * Reads persisted check marks. Returns empty ONLY on ENOENT; throws on I/O or corrupt JSON
 * so callers never silently overwrite existing check marks.
 */
export async function readCatchupStateFile(file) {
  let raw;
  try {
    raw = await readFile(file, "utf8");
  } catch (error) {
    if (error?.code === "ENOENT") return emptyState();
    throw error;
  }
  const parsed = JSON.parse(raw);
  if (
    typeof parsed !== "object" ||
    parsed === null ||
    typeof parsed.checked !== "object" ||
    parsed.checked === null ||
    Array.isArray(parsed.checked)
  ) {
    throw new Error(`Invalid Ghost Kitchen catch-up state file at ${file}`);
  }
  const checked = {};
  for (const [key, value] of Object.entries(parsed.checked)) {
    if (key.length > MAX_KEY_LEN || typeof value !== "number" || !Number.isFinite(value) || value < 0) {
      throw new Error(`Invalid catch-up entry for ${key}`);
    }
    checked[key] = Math.floor(value);
  }
  const watermarks = {};
  if (parsed.watermarks !== undefined) {
    if (typeof parsed.watermarks !== "object" || parsed.watermarks === null || Array.isArray(parsed.watermarks)) {
      throw new Error(`Invalid catch-up watermarks at ${file}`);
    }
    for (const [key, value] of Object.entries(parsed.watermarks)) {
      if (key.length > MAX_KEY_LEN || typeof value !== "string" || value.length > MAX_WATERMARK_LEN) {
        throw new Error(`Invalid catch-up watermark for ${key}`);
      }
      if (value.length > 0 && Object.hasOwn(checked, key)) {
        watermarks[key] = value;
      }
    }
  }
  const updatedAt =
    typeof parsed.updatedAt === "number" && Number.isFinite(parsed.updatedAt) && parsed.updatedAt >= 0
      ? Math.floor(parsed.updatedAt)
      : Date.now();
  return { checked, watermarks, updatedAt };
}

async function writeCatchupStateFile(file, state) {
  await mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const temp = `${file}.${randomUUID()}.tmp`;
  await writeFile(temp, `${JSON.stringify(state)}\n`, { mode: 0o600 });
  await rename(temp, file);
}

const writeChains = new Map();

export function serializeWrite(file, task) {
  const previous = writeChains.get(file) ?? Promise.resolve();
  const next = previous.then(task);
  const tracked = next.then(
    () => undefined,
    () => undefined,
  ).finally(() => {
    if (writeChains.get(file) === tracked) {
      writeChains.delete(file);
    }
  });
  writeChains.set(file, tracked);
  return next;
}

/**
 * Validates a strict loopback-only Order Up API base URL, matching `previews.mjs:20-23`:
 * HTTP only, loopback host only, no credentials/query/hash, root pathname only.
 */
export function resolveLoopbackOrderUpOrigin(env = process.env) {
  const raw = env.ORDER_UP_SERVER_API?.trim();
  if (!raw) return null;
  try {
    const base = new URL(raw);
    if (
      base.protocol !== "http:" ||
      !["127.0.0.1", "localhost", "[::1]", "::1"].includes(base.hostname.toLowerCase()) ||
      base.username ||
      base.password ||
      base.search ||
      base.hash ||
      base.pathname !== "/"
    ) {
      return null;
    }
    return base.origin;
  } catch {
    return null;
  }
}

async function readBoundedJson(url, headers, fetchImpl, timeoutMs, maxBytes = MAX_RESPONSE_BYTES) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const response = await fetchImpl(url, {
      method: "GET",
      headers,
      redirect: "error",
      signal: controller.signal,
    });
    if (!response?.ok) {
      await response?.body?.cancel?.();
      return null;
    }
    if (response.body && typeof response.body[Symbol.asyncIterator] === "function") {
      const chunks = [];
      let total = 0;
      for await (const chunk of response.body) {
        const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
        total += buf.length;
        if (total > maxBytes) {
          await response.body.cancel?.();
          return null;
        }
        chunks.push(buf);
      }
      return JSON.parse(Buffer.concat(chunks).toString("utf8"));
    }
    const text = await response.text();
    if (Buffer.byteLength(text, "utf8") > maxBytes) return null;
    return JSON.parse(text);
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

const EXPEDITER_MODES = new Set(["shadow", "active", "off"]);

function nonNegInt(value) {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

function resolveNonNegIntAlias(obj, camelKey, snakeKey, fallback = undefined) {
  const hasCamel = Object.hasOwn(obj, camelKey) && obj[camelKey] !== undefined;
  const hasSnake = Object.hasOwn(obj, snakeKey) && obj[snakeKey] !== undefined;
  if (!hasCamel && !hasSnake) return { ok: true, value: fallback };
  const camelVal = hasCamel ? nonNegInt(obj[camelKey]) : null;
  const snakeVal = hasSnake ? nonNegInt(obj[snakeKey]) : null;
  if ((hasCamel && camelVal === null) || (hasSnake && snakeVal === null)) return { ok: false };
  if (hasCamel && hasSnake && camelVal !== snakeVal) return { ok: false };
  return { ok: true, value: hasCamel ? camelVal : snakeVal };
}

/**
 * Strictly parses aggregate-only Order Up Expediter summary metrics from
 * `/api/v1/summary`. Never reads host-wide run lists, PR URLs, or untrusted text.
 * Returns `null` when absent or malformed so older Order Up servers remain compatible.
 */
export function parseOrderUpExpediterSummary(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  if (typeof raw.mode !== "string" || !EXPEDITER_MODES.has(raw.mode)) return null;
  if (raw.corrupt !== undefined && typeof raw.corrupt !== "boolean") return null;
  const corrupt = raw.corrupt === true;

  const pending = resolveNonNegIntAlias(raw, "pendingProposalsCount", "pending_proposals_count", 0);
  if (!pending.ok) return null;

  const hasCamelCounts = Object.hasOwn(raw, "driveCounts") && raw.driveCounts !== undefined;
  const hasSnakeCounts = Object.hasOwn(raw, "drive_counts") && raw.drive_counts !== undefined;
  if (hasCamelCounts && hasSnakeCounts) return null;
  const rawCounts = hasCamelCounts ? raw.driveCounts : hasSnakeCounts ? raw.drive_counts : null;

  let driveCounts = null;
  if (rawCounts !== null) {
    if (typeof rawCounts !== "object" || Array.isArray(rawCounts)) return null;
    const driving = nonNegInt(rawCounts.driving);
    const waiting = resolveNonNegIntAlias(rawCounts, "waitingExternal", "waiting_external");
    const needs = resolveNonNegIntAlias(rawCounts, "needsOwner", "needs_owner");
    const done = nonNegInt(rawCounts.done);
    const parked = nonNegInt(rawCounts.parked);
    if (
      driving === null ||
      !waiting.ok ||
      waiting.value === undefined ||
      !needs.ok ||
      needs.value === undefined ||
      done === null ||
      parked === null
    ) {
      return null;
    }
    driveCounts = {
      driving,
      waitingExternal: waiting.value,
      needsOwner: needs.value,
      done,
      parked,
    };
  }

  return {
    mode: raw.mode,
    corrupt,
    driveCounts: corrupt ? null : driveCounts,
    pendingProposalsCount: corrupt ? 0 : pending.value,
  };
}

/**
 * Bounded, redirect-refusing loopback probe of Order Up's `/api/v1/summary` ONLY.
 * Never reads host-wide `/api/v1/workstreams` or run lists.
 * Returns null when `ORDER_UP_SERVER_API` is unset, invalid, or unreachable.
 * Returns `{ reachable: true, webUrl, summary: null }` when `/api/v1/summary` responds
 * with a malformed or missing `needsYouCount` (never fabricating a false zero).
 */
export async function readOrderUpSummary({
  env = process.env,
  fetchImpl = globalThis.fetch,
  timeoutMs = ORDER_UP_TIMEOUT_MS,
  maxBytes = MAX_RESPONSE_BYTES,
} = {}) {
  const origin = resolveLoopbackOrderUpOrigin(env);
  if (!origin || typeof fetchImpl !== "function") return null;

  const headers = { "X-Order-Up-Local": "1", Accept: "application/json" };
  const token = env.ORDER_UP_API_TOKEN?.trim();
  if (token) headers["X-Order-Up-Token"] = token;

  const summary = await readBoundedJson(
    `${origin}/api/v1/summary`,
    headers,
    fetchImpl,
    timeoutMs,
    maxBytes,
  );
  if (!summary || typeof summary !== "object" || Array.isArray(summary)) return null;

  const webUrl = sanitizeExternalUrl(
    env.ORDER_UP_URL?.trim() ||
      (typeof summary.publicUrl === "string" ? summary.publicUrl : null),
  );

  const validNeedsYou =
    typeof summary.needsYouCount === "number" &&
    Number.isSafeInteger(summary.needsYouCount) &&
    summary.needsYouCount >= 0;

  if (!validNeedsYou) {
    return {
      reachable: true,
      webUrl,
      summary: null,
    };
  }

  return {
    reachable: true,
    webUrl,
    summary: {
      needsYouCount: summary.needsYouCount,
      hostAlias: typeof summary.hostAlias === "string" ? summary.hostAlias.slice(0, 32) : null,
      fleetEnabled: summary.fleetEnabled === true,
      expediter: parseOrderUpExpediterSummary(summary.expediter),
    },
  };
}

function findAuthorizedThread(activity, channel, root) {
  if (!activity || !Array.isArray(activity.channels)) return null;
  const wantChannel = channel.toLowerCase();
  const wantRoot = root.toLowerCase();
  for (const ch of activity.channels) {
    if (typeof ch?.channel !== "string" || ch.channel.toLowerCase() !== wantChannel) continue;
    const all = [...(ch.threads ?? []), ...(ch.older ?? [])];
    for (const thread of all) {
      if (
        typeof thread?.root === "string" &&
        thread.root.toLowerCase() === wantRoot &&
        isVisibleBoardThread(thread, ch)
      ) {
        const observed = observeThreadWatermark(thread);
        return { channel: ch, thread, observedMs: observed.activityMs, observedWatermarkId: observed.watermarkId };
      }
    }
  }
  return null;
}

function isAuthorizedLiveSnapshot(snapshot, viewer, nowSecs) {
  return Boolean(
    snapshot &&
      snapshot.status === "live" &&
      typeof snapshot.viewer === "string" &&
      snapshot.viewer.toLowerCase() === viewer &&
      !freshness(snapshot, nowSecs).stale &&
      Array.isArray(snapshot.channels),
  );
}

/**
 * Creates a viewer-scoped catch-up check store bound strictly to the daemon's verified `owner` key
 * and a required live `currentActivity()` provider.
 * - Checks use `v1:<owner>:<channel>:<root>`. Seen results use the same scope with `s1:`.
 * - Reads fail closed on absent/stale/mismatched live feed and return ONLY entries for authorized channels.
 * - Writes verify live viewer + visible thread membership inside the serialized critical section, clamp
 *   `checkedAtMs` to `min(requested, observedActivityMs, nowMs)`, and preserve event `watermarkId` so
 *   distinct same-second replies resurface.
 */
export function createCatchupStore({
  owner,
  currentActivity,
  stateFile = resolveCatchupStateFile(),
  env = process.env,
  fetchImpl = globalThis.fetch,
  now = Date.now,
} = {}) {
  if (typeof currentActivity !== "function") {
    throw new Error("createCatchupStore requires a currentActivity() provider.");
  }
  const viewer = typeof owner === "string" && HEX64.test(owner) ? owner.toLowerCase() : null;
  const viewerPrefix = viewer ? `v1:${viewer}:` : null;

  const resolveKey = (channel, root) => {
    if (!viewer) throw new Error("Daemon owner identity is unavailable.");
    const key = scopedThreadCheckKey(viewer, channel, root);
    if (!key) throw new Error("Invalid channel or thread root.");
    return key;
  };

  const requireAuthorizedTarget = (channel, root, nowSecs) => {
    const snapshot = currentActivity();
    if (!isAuthorizedLiveSnapshot(snapshot, viewer, nowSecs)) {
      throw new Error("Activity snapshot is stale, mismatched, or unavailable.");
    }
    const found = findAuthorizedThread(snapshot, channel, root);
    if (!found) {
      throw new Error("Thread is not in an authorized channel.");
    }
    return found;
  };

  return {
    async state() {
      const nowMs = now();
      const nowSecs = Math.floor(nowMs / 1000);
      const [persisted, orderUp] = await Promise.all([
        readCatchupStateFile(stateFile),
        readOrderUpSummary({ env, fetchImpl }),
      ]);
      const scopedChecked = {};
      const scopedWatermarks = {};
      if (viewerPrefix && viewer) {
        const activity = currentActivity();
        if (!isAuthorizedLiveSnapshot(activity, viewer, nowSecs)) {
          throw new Error("Catch-up activity unavailable.");
        }
        const authorizedChannels = new Set(
          activity.channels.map((c) => String(c.channel || "").toLowerCase()),
        );
        for (const [k, v] of Object.entries(persisted.checked)) {
          if (!k.startsWith(viewerPrefix) && !k.startsWith(resultKey(viewerPrefix))) continue;
          const parts = k.split(":");
          if (parts.length !== 4 || !authorizedChannels.has(parts[2])) continue;
          scopedChecked[k] = v;
          if (typeof persisted.watermarks[k] === "string") {
            scopedWatermarks[k] = persisted.watermarks[k];
          }
        }
      }
      return {
        checked: scopedChecked,
        watermarks: scopedWatermarks,
        updatedAt: persisted.updatedAt,
        orderUp,
      };
    },
    async check({ channel, root, checkedAtMs, watermarkId = null }) {
      const key = acknowledgementKey(resolveKey(channel, root), watermarkId);
      const result = await serializeWrite(stateFile, async () => {
        const nowMs = now();
        const nowSecs = Math.floor(nowMs / 1000);
        const found = requireAuthorizedTarget(channel, root, nowSecs);
        if (found.observedMs <= 0) {
          throw new Error("Thread has no observed activity timestamp.");
        }
        const boundMs = Math.min(nowMs, found.observedMs);
        const requested =
          typeof checkedAtMs === "number" && Number.isFinite(checkedAtMs)
            ? Math.max(0, Math.floor(checkedAtMs))
            : boundMs;
        const target = Math.min(requested, boundMs);

        // Preserve the client's displayed watermarkId when not clamped down from a future timestamp,
        // so a stale tap at `(T, ev1)` when the server is already at `(T, ev2)` resurfaces on refresh.
        // If a future/beyond-observed timestamp had to be clamped, bind to the observed watermark only.
        const cleanClientWm =
          typeof watermarkId === "string" && watermarkId.length > 0 && watermarkId.length <= MAX_WATERMARK_LEN
            ? watermarkId
            : null;
        const effectiveWm =
          target < requested
            ? (target === found.observedMs ? found.observedWatermarkId : null)
            : (cleanClientWm ?? (target === found.observedMs ? found.observedWatermarkId : null));

        const state = await readCatchupStateFile(stateFile);
        const prevTs = state.checked[key] ?? 0;
        const nextTs = Math.max(prevTs, target);
        state.checked[key] = nextTs;
        if (!keepsSeenResult(key, prevTs, state.watermarks[key], target, effectiveWm) && target === nextTs) {
          if (effectiveWm) state.watermarks[key] = effectiveWm;
          else delete state.watermarks[key];
        }
        const pruned = pruneChecked(state.checked, nowMs, state.watermarks);
        await writeCatchupStateFile(stateFile, {
          checked: pruned.checked,
          watermarks: pruned.watermarks,
          updatedAt: nowMs,
        });
        return {
          checkedAtMs: pruned.checked[key] ?? nextTs,
          watermarkId: pruned.watermarks[key] ?? null,
        };
      });
      return { key, checkedAtMs: result.checkedAtMs, watermarkId: result.watermarkId };
    },
    async uncheck({ channel, root }) {
      const key = resolveKey(channel, root);
      await serializeWrite(stateFile, async () => {
        const nowMs = now();
        const nowSecs = Math.floor(nowMs / 1000);
        requireAuthorizedTarget(channel, root, nowSecs);
        const state = await readCatchupStateFile(stateFile);
        delete state.checked[key];
        delete state.watermarks[key];
        const pruned = pruneChecked(state.checked, nowMs, state.watermarks);
        await writeCatchupStateFile(stateFile, {
          checked: pruned.checked,
          watermarks: pruned.watermarks,
          updatedAt: nowMs,
        });
      });
      return { key };
    },
  };
}
