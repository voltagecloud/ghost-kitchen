// Bounded, secret-free continuation context and durable handoff state for
// Personal Assistant subscription switches. Keeps chat identity, history and
// tool policy intact without replaying in-flight turns or carrying credentials.
import { createHash, randomUUID } from "node:crypto";
import { lstat, mkdir, readFile, rename, unlink, writeFile } from "node:fs/promises";
import path from "node:path";
import { run, threadRoot } from "./channels/server/activity.mjs";
import { scrub, utf8Prefix } from "./channels/server/scrub.mjs";

export const HANDOFF_VERSION = 1;
export const HANDOFF_DIR = "buzz-assistant-handoffs";
export const MAX_HANDOFF_BYTES = 32 * 1024;
export const MAX_CONTEXT_BYTES = 12 * 1024;
const MAX_GOAL_BYTES = 1200;
const MAX_OPEN_WORK_BYTES = 4000;
const MAX_REFERENCES = 24;
const MAX_REFERENCE_BYTES = 240;
const MAX_APPROVALS = 8;
const MAX_APPROVAL_BYTES = 240;
const MAX_MISSING_ITEMS = 12;
const MAX_TIMELINE_PAGES = 6;
const TIMELINE_PAGE_SIZE = 50;
const MAX_RELAY_MESSAGES = 30;
const RELAY_TIMEOUT_MS = 10_000;
const HEX64 = /^[a-f0-9]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const DEFAULT_CREDENTIALS_DIR = "/etc/paseo-buzz/credentials";

const wrappedSessions = new WeakMap();

const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const digest = (value) => createHash("sha256").update(value).digest("hex");
export const handoffBinding = (owner, provider) => digest(`${owner}/${provider}`);

function normalizeWhitespace(value, singleLine = false) {
  if (typeof value !== "string") return "";
  const cleaned = value.replace(/[\p{Cf}\p{Cs}]/gu, "").replace(/\r\n?/g, "\n");
  if (singleLine) return cleaned.replace(/[\p{Cc}\s]+/gu, " ").trim();
  return cleaned.replace(/[^\S\n\t]+/g, " ").replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/g, "").replace(/\n{3,}/g, "\n\n").trim();
}

function collectPrivatePaths(env = process.env) {
  const paths = new Set([DEFAULT_CREDENTIALS_DIR]);
  for (const key of ["PASEO_HOME", "PASEO_CREDENTIALS_DIR", "BUZZ_PASEO_WORK_ACCOUNTS_FILE"]) {
    const value = env?.[key];
    if (typeof value === "string" && value.length > 1) paths.add(path.resolve(value));
  }
  return [...paths].sort((a, b) => b.length - a.length);
}

/**
 * Scrub credentials and private daemon paths from untrusted text.
 * Any matched secret omits the entire field (matching buzz-recorder).
 */
export function sanitizeField(value, { env = process.env, extraSecrets = [], privatePaths = collectPrivatePaths(env), singleLine = false } = {}) {
  const normalized = normalizeWhitespace(value, singleLine);
  if (!normalized) return { text: "", redacted: false };
  const secrets = extraSecrets.filter((secret) => typeof secret === "string" && secret.length >= 6);
  const urlCred = /[a-z][a-z0-9+.-]*:\/\/[^/\s:@]+:[^/\s@]+@/i;
  const authHeader = /\b(?:proxy-)?authorization["']?\s*:/i;
  if (authHeader.test(normalized) || secrets.some((secret) => normalized.includes(secret)) || urlCred.test(normalized)) {
    return { text: "[field omitted: possible credential]", redacted: true };
  }
  const scrubbed = scrub(normalized, env);
  if (scrubbed !== normalized) {
    return { text: scrubbed, redacted: true };
  }
  let sanitized = scrubbed;
  for (const privatePath of privatePaths) {
    if (sanitized.includes(privatePath)) {
      sanitized = sanitized.split(privatePath).join("[private-path]");
    }
  }
  return { text: sanitized, redacted: false };
}

function truncateUtf8(value, budget) {
  if (Buffer.byteLength(value, "utf8") <= budget) return { text: value, truncated: false };
  if (budget <= 3) return { text: utf8Prefix(value, Math.max(0, budget)), truncated: true };
  return { text: `${utf8Prefix(value, budget - 3).trimEnd()}...`, truncated: true };
}

function pendingEntriesOf(pending) {
  if (!pending) return [];
  if (pending instanceof Map) return [...pending.values()];
  if (Array.isArray(pending)) return pending;
  if (record(pending)) return Object.values(pending);
  return [];
}

/**
 * Extract safe, scrubbed context-only summaries of pending permissions before
 * clearing them from an expiring native session.
 */
export function snapshotPendingPermissions(agent, options = {}) {
  const entries = pendingEntriesOf(agent?.pendingPermissions);
  const approvals = [];
  let truncated = false;
  let redacted = false;
  for (const entry of entries) {
    if (approvals.length >= MAX_APPROVALS) {
      truncated = true;
      break;
    }
    const label = [entry?.toolName ?? entry?.tool ?? entry?.name, entry?.title, entry?.kind]
      .filter((part) => typeof part === "string" && part.trim()).join(" · ");
    const detail = [entry?.description, entry?.reason, entry?.message]
      .filter((part) => typeof part === "string" && part.trim()).join(" ");
    const raw = [label, detail].filter(Boolean).join(": ") || "Pending approval request";
    const clean = sanitizeField(raw, { ...options, singleLine: true });
    if (clean.redacted) redacted = true;
    const bounded = truncateUtf8(clean.text || "Pending approval request", MAX_APPROVAL_BYTES);
    if (bounded.truncated) truncated = true;
    approvals.push({ summary: bounded.text, contextOnly: true, approved: false });
  }
  return { approvals, truncated, redacted };
}

/**
 * Invalidate stale pending permissions on an agent whose native session is
 * being replaced so old approvals can never execute on the replacement session.
 */
export function clearPendingPermissions(manager, agent) {
  if (!agent || typeof agent !== "object") return;
  agent.bufferedPermissionResolutions?.clear();
  const entries = pendingEntriesOf(agent.pendingPermissions);
  for (const entry of entries) {
    try { entry?.cancel?.(); } catch { /* Best-effort cancellation of stale approval handles. */ }
  }
  if (typeof manager?.clearPendingPermissions === "function") {
    try { manager.clearPendingPermissions(agent.id); } catch { /* Best-effort manager notification. */ }
  }
  if (agent.pendingPermissions instanceof Map) {
    agent.pendingPermissions.clear();
  } else if (Array.isArray(agent.pendingPermissions)) {
    agent.pendingPermissions.length = 0;
  } else if (record(agent.pendingPermissions)) {
    agent.pendingPermissions = [];
  }
  if (agent.attentionReason === "permission") {
    agent.attentionReason = null;
    if ("requiresAttention" in agent) agent.requiresAttention = false;
  }
}

function normalizeTimelineEntry(entry) {
  const item = entry?.item ?? entry;
  if (!item || typeof item !== "object") return null;
  if (item.type === "user_message" && typeof item.text === "string") {
    return { type: "user_message", text: item.text, turnId: entry?.turnId };
  }
  if (item.type === "assistant_message" && typeof item.text === "string") {
    return { type: "assistant_message", text: item.text, turnId: entry?.turnId };
  }
  if (item.type === "tool_call") {
    const url = typeof item.rawOutput?.url === "string" ? item.rawOutput.url
      : typeof item.metadata?.url === "string" ? item.metadata.url : undefined;
    const title = typeof item.title === "string" ? item.title
      : typeof item.metadata?.title === "string" ? item.metadata.title : undefined;
    return { type: "tool_call", status: item.status, title, url, turnId: entry?.turnId };
  }
  return null;
}

/**
 * Read bounded chat history from the local Paseo timeline. Retains only
 * user/assistant text and lightweight tool-call link metadata (never raw tool
 * outputs or internal reasoning).
 */
export async function readLocalTimeline(manager, agent) {
  const entries = [];
  if (typeof manager?.fetchTimeline !== "function") {
    const raw = Array.isArray(agent?.timeline) ? agent.timeline : agent?.history;
    if (!Array.isArray(raw)) return { entries, truncated: false, unavailable: true };
    const max = MAX_TIMELINE_PAGES * TIMELINE_PAGE_SIZE;
    return { entries: raw.slice(-max).map(normalizeTimelineEntry).filter(Boolean),
      truncated: raw.length > max, unavailable: false };
  }
  let cursor;
  for (let page = 0; page < MAX_TIMELINE_PAGES; page++) {
    let data;
    try {
      data = await manager.fetchTimeline(agent.id, {
        direction: cursor ? "before" : "tail", cursor,
        limit: TIMELINE_PAGE_SIZE, wholeTurns: false,
      });
    } catch { break; }
    if (!Array.isArray(data?.rows) || data.error || data.staleCursor || data.gap || data.reset ||
        (cursor && (cursor.epoch !== data.epoch || cursor.retirementCount !== data.retirementCount))) break;
    entries.unshift(...data.rows.slice(-TIMELINE_PAGE_SIZE).map(normalizeTimelineEntry).filter(Boolean));
    if (data.rows.length > TIMELINE_PAGE_SIZE) break;
    if (!data.hasOlder) return { entries, truncated: false, unavailable: false };
    if (!data.epoch || !Number.isSafeInteger(data.startSeq) || (cursor && cursor.seq <= data.startSeq)) break;
    cursor = { epoch: data.epoch, seq: data.startSeq, retirementCount: data.retirementCount };
  }
  return { entries, truncated: true, unavailable: entries.length === 0 };
}

export class HandoffJournalError extends Error {
  constructor(message, options) {
    super(message, options);
    this.name = "HandoffJournalError";
  }
}

const MISSING_FILE = Symbol("missing-file");

async function readBoundedJson(file, maxBytes, { strict = false, missing = null } = {}) {
  let info;
  try { info = await lstat(file); } catch (error) {
    if (error?.code === "ENOENT") return missing;
    if (strict) throw new HandoffJournalError("Could not inspect continuation handoff journal.", { cause: error });
    throw error;
  }
  if (!info.isFile()) {
    if (strict) throw new HandoffJournalError("Continuation handoff journal is not a regular file.");
    return null;
  }
  if (info.size > maxBytes) {
    if (strict) throw new HandoffJournalError("Continuation handoff journal exceeds byte limit.");
    return null;
  }
  let text;
  try {
    text = await readFile(file, "utf8");
  } catch (error) {
    if (error?.code === "ENOENT") return missing;
    if (strict) throw new HandoffJournalError("Could not read continuation handoff journal.", { cause: error });
    throw error;
  }
  if (Buffer.byteLength(text, "utf8") > maxBytes) {
    if (strict) throw new HandoffJournalError("Continuation handoff journal exceeds byte limit.");
    return null;
  }
  try {
    return JSON.parse(text);
  } catch (error) {
    if (strict && error instanceof SyntaxError) {
      throw new HandoffJournalError("Continuation handoff journal is malformed.", { cause: error });
    }
    throw error;
  }
}

// Shared roots survive unsharing. Only the recorder can supply a transcript.
// Ordinary replies must go through the shared-chat speaker checks.
export async function readRecordedThreadCoords(paseoHome, agentId, env = process.env) {
  const channel = env?.BUZZ_PASEO_RECORD_CHANNEL;
  if (!paseoHome || typeof agentId !== "string" || !agentId || !UUID.test(channel)) return [];
  const session = digest(agentId);
  try {
    const file = path.join(paseoHome, "buzz-recording", session + ".state.json");
    const state = await readBoundedJson(file, 64 * 1024);
    if (HEX64.test(state?.root)) return [{ source: "recording", channel, root: state.root, session }];
  } catch { /* Optional relay reference metadata. */ }
  return [];
}

/**
 * Read bounded chat messages from an existing recorded relay thread when local
 * timeline history is unavailable. Read-only; never posts or mutates state.
 */
export async function readRelayThreadFallback(coords, execute = run) {
  if (coords?.source !== "recording" || !HEX64.test(coords.session)) return null;
  try {
    const profile = await execute("buzz", ["--format", "compact", "users", "get"], RELAY_TIMEOUT_MS);
    if (profile?.code !== 0) return null;
    const users = JSON.parse(profile.stdout);
    const signer = Array.isArray(users) && users[0]?.pubkey;
    if (!HEX64.test(signer)) return null;
    const result = await execute("buzz", [
      "--format", "json", "messages", "thread",
      "--channel", coords.channel, "--event", coords.root,
    ], RELAY_TIMEOUT_MS);
    if (result?.code !== 0 || typeof result.stdout !== "string") return null;
    const events = JSON.parse(result.stdout);
    if (!Array.isArray(events)) return null;
    let truncated = events.length > MAX_RELAY_MESSAGES;
    const slice = truncated ? events.slice(-MAX_RELAY_MESSAGES) : events;
    const entries = [];
    for (const event of slice) {
      if (typeof event?.content !== "string" || !event.content.trim()) continue;
      if (event.kind !== 9 || event.pubkey !== signer || !HEX64.test(event.id) ||
          threadRoot(event) !== coords.root || !Array.isArray(event.tags)) continue;
      const tags = event.tags.filter(Array.isArray);
      if (!tags.some(([name, channel]) => name === "h" && channel === coords.channel)) continue;
      const stamps = tags.filter(tag => tag[0] === "paseo");
      const roles = tags.filter(tag => tag[0] === "t" && ["paseo:developer", "paseo:assistant"].includes(tag[1]));
      if (stamps.length !== 1 || roles.length !== 1) continue;
      const [, session, entry, part, parts, sequence] = stamps[0];
      // Never reconstruct a partial message across a page boundary.
      if (session !== coords.session || !HEX64.test(entry) || !/^[1-9]\d*$/.test(sequence)) continue;
      if (part !== "1" || parts !== "1") { truncated = true; continue; }
      const type = roles[0][1] === "paseo:assistant" ? "assistant_message" : "user_message";
      entries.push({ type, text: event.content });
    }
    return { entries, truncated };
  } catch {
    return null;
  }
}

function extractReferences(entries, agent, coords, sanitize) {
  const refs = [];
  const seen = new Set();
  let truncated = false;
  let redacted = false;
  const add = (candidate) => {
    if (!candidate) return;
    const clean = sanitize(candidate, true);
    if (clean.redacted) {
      redacted = true;
      return;
    }
    if (!clean.text || clean.text.includes("[private-path]")) return;
    const bounded = truncateUtf8(clean.text, MAX_REFERENCE_BYTES);
    if (seen.has(bounded.text)) return;
    if (refs.length >= MAX_REFERENCES) {
      truncated = true;
      return;
    }
    seen.add(bounded.text);
    refs.push(bounded.text);
  };
  for (const coord of coords) {
    add(`buzz://message?channel=${coord.channel}&id=${coord.root}`);
  }
  const cwd = agent?.config?.cwd ?? agent?.cwd;
  if (typeof cwd === "string" && cwd.trim()) {
    const base = path.basename(cwd.replace(/\/+$/, ""));
    if (base && base !== "." && base !== ".." && !base.startsWith(".")) {
      add(`workspace:${base}`);
    }
  }
  const patterns = [
    /\bbuzz:\/\/message\?channel=[0-9a-f-]{36}&id=[0-9a-f]{64}(?:&thread=[0-9a-f]{64})?/gi,
    /https:\/\/github\.com\/[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+\/(?:pull|issues)\/\d+/g,
    /\b[A-Z]{2,8}-\d{1,6}\b/g,
  ];
  for (const entry of entries) {
    const texts = [];
    if (typeof entry.text === "string") texts.push(entry.text);
    if (typeof entry.url === "string") texts.push(entry.url);
    for (const source of texts) {
      if (sanitize(source).redacted) { redacted = true; continue; }
      for (const pattern of patterns) {
        for (const match of source.matchAll(pattern)) add(match[0]);
      }
    }
  }
  return { references: refs, truncated, redacted };
}

/**
 * Build bounded, scrubbed structured continuation context covering goal,
 * open work, references, pending approvals (context only) and explicit missing
 * context.
 */
export async function buildContinuationContext({
  agent,
  manager = null,
  env = process.env,
  paseoHome = env?.PASEO_HOME,
  extraSecrets = [],
  readHistory = null,
  readRelayThread = null,
  exec = run,
  pendingApprovalsSnapshot = null,
  previousHandoff = null,
} = {}) {
  const privatePaths = collectPrivatePaths(env);
  const sanitize = (value, singleLine = false) => sanitizeField(value, { env, extraSecrets, privatePaths, singleLine });
  const missingContext = [];
  const addMissing = (reason) => {
    if (!reason || missingContext.includes(reason) || missingContext.length >= MAX_MISSING_ITEMS) return;
    missingContext.push(reason);
  };

  let history;
  try {
    history = readHistory ? await readHistory(agent, manager) : await readLocalTimeline(manager, agent);
  } catch {
    history = { entries: [], truncated: false, unavailable: true };
  }
  if (!history || !Array.isArray(history.entries)) {
    history = { entries: [], truncated: false, unavailable: true };
  }
  const coords = await readRecordedThreadCoords(paseoHome, agent?.id, env);
  let entries = history.entries;
  let historyTruncated = Boolean(history.truncated);

  if ((history.unavailable || entries.length === 0) && coords.length > 0) {
    const relayRead = readRelayThread
      ? await readRelayThread(coords[0], agent)
      : await readRelayThreadFallback(coords[0], exec);
    if (relayRead && Array.isArray(relayRead.entries) && relayRead.entries.length > 0) {
      entries = relayRead.entries;
      historyTruncated = historyTruncated || Boolean(relayRead.truncated);
      addMissing("Local timeline was unavailable; recovered bounded messages from the recorded relay thread.");
    } else if (history.unavailable) {
      addMissing("Local timeline was unavailable and no readable relay transcript was recovered.");
    }
  } else if (history.unavailable) {
    addMissing("Local timeline history was unavailable for this chat.");
  }

  let anyRedacted = false;
  let anyTruncated = historyTruncated;
  const chatMessages = entries.filter((entry) => entry.type === "user_message" || entry.type === "assistant_message");

  // Goal: title + opening user message(s).
  const titleClean = sanitize(agent?.title ?? agent?.config?.title ?? "", true);
  if (titleClean.redacted) anyRedacted = true;
  const firstUser = chatMessages.find((entry) => entry.type === "user_message");
  const firstUserClean = sanitize(firstUser?.text ?? "", false);
  if (firstUserClean.redacted) anyRedacted = true;
  const goalParts = [];
  if (titleClean.text) goalParts.push(`Title: ${titleClean.text}`);
  if (firstUserClean.text) goalParts.push(firstUserClean.text);
  let goalText = goalParts.join("\n");
  if (!goalText && typeof previousHandoff?.context?.goal === "string") {
    const priorGoal = sanitize(previousHandoff.context.goal, false);
    if (priorGoal.redacted) anyRedacted = true;
    goalText = priorGoal.text;
  }
  if (!goalText) {
    goalText = "(Original goal unavailable from local history)";
    addMissing("Original goal message was not present in available history.");
  } else {
    const boundedGoal = truncateUtf8(goalText, MAX_GOAL_BYTES);
    goalText = boundedGoal.text;
    if (boundedGoal.truncated) anyTruncated = true;
  }

  // Open work: newest turns fitting within MAX_OPEN_WORK_BYTES, oldest-to-newest.
  const recentLines = [];
  let openBytes = 0;
  let omittedMessages = 0;
  for (let i = chatMessages.length - 1; i >= 0; i--) {
    const entry = chatMessages[i];
    const clean = sanitize(entry.text, false);
    if (clean.redacted) anyRedacted = true;
    if (!clean.text) continue;
    const speaker = entry.type === "user_message" ? "User" : "Assistant";
    const lineBudget = Math.min(1200, MAX_OPEN_WORK_BYTES - openBytes);
    if (lineBudget < 80) {
      omittedMessages += i + 1;
      break;
    }
    const line = `${speaker}: ${truncateUtf8(clean.text, lineBudget - 12).text}`;
    const lineBytes = Buffer.byteLength(line, "utf8") + 1;
    if (openBytes + lineBytes > MAX_OPEN_WORK_BYTES && recentLines.length > 0) {
      omittedMessages += i + 1;
      break;
    }
    recentLines.unshift(line);
    openBytes += lineBytes;
  }
  if (omittedMessages > 0) anyTruncated = true;

  const lastMessage = chatMessages.at(-1);
  const previousInterrupted = Boolean(
    agent?.lastError || agent?.status === "error" || (lastMessage && lastMessage.type === "user_message"),
  );
  let openWork = recentLines.join("\n");
  if (!openWork && typeof previousHandoff?.context?.openWork === "string") {
    const priorOpen = sanitize(previousHandoff.context.openWork, false);
    if (priorOpen.redacted) anyRedacted = true;
    openWork = truncateUtf8(priorOpen.text, MAX_OPEN_WORK_BYTES).text;
  }
  if (!openWork) {
    openWork = "(No recent turn text available)";
  }
  if (previousInterrupted) {
    const note = "Previous turn stopped or failed before completing; check current state before repeating any external write.";
    openWork = truncateUtf8(`${openWork}\nNote: ${note}`, MAX_OPEN_WORK_BYTES).text;
    addMissing("The previous turn ended before completing; any tool side effects from that turn are unconfirmed.");
  }

  // References.
  const extractedRefs = extractReferences(entries, agent, coords, sanitize);
  if (extractedRefs.redacted) anyRedacted = true;
  if (extractedRefs.truncated) anyTruncated = true;

  // Stale pending approvals (context only).
  const approvalsInfo = pendingApprovalsSnapshot ?? snapshotPendingPermissions(agent, { env, extraSecrets, privatePaths });
  if (approvalsInfo.redacted) anyRedacted = true;
  if (approvalsInfo.truncated) anyTruncated = true;

  // Always disclose non-transferred native session state.
  addMissing("Tool call outputs and internal reasoning from the previous native session were not transferred.");
  addMissing("Native provider session state started fresh on the replacement subscription.");
  if (anyTruncated) addMissing("Earlier turns, references, or approval summaries were truncated to fit the continuation budget.");
  if (anyRedacted) addMissing("One or more fields were omitted because they matched credential patterns.");
  if (Array.isArray(previousHandoff?.context?.missingContext)) {
    for (const item of previousHandoff.context.missingContext) {
      if (typeof item === "string" && item.trim()) addMissing(item.trim());
    }
  }

  return {
    version: HANDOFF_VERSION,
    goal: goalText,
    openWork,
    references: extractedRefs.references,
    pendingApprovals: approvalsInfo.approvals,
    missingContext,
  };
}

/** Format structured continuation context into a strictly byte-bounded block. */
export function formatContinuationContext(context, deliveryUncertain = false) {
  const sections = [
    "[Personal Assistant Subscription Continuation]",
    "This conversation is continuing in a fresh native session after the previous subscription reached a confirmed usage limit.",
    "",
    ...(deliveryUncertain ? [
      "Previous submission outcome is uncertain. Check current state before acting. Never replay writes or reuse previous approvals.",
      "",
    ] : []),
    "Goal:",
    context?.goal || "(Unavailable)",
    "",
    "Open Work:",
    context?.openWork || "(None recorded)",
    "",
    "References:",
    ...(context?.references?.length ? context.references.map((ref) => `- ${ref}`) : ["- (None)"]),
    "",
    "Pending Approvals (Context Only — NOT Approved):",
    ...(context?.pendingApprovals?.length
      ? context.pendingApprovals.map((item) => `- [NOT APPROVED — previous session] ${item.summary}`)
      : ["- (None)"]),
    "",
  ];
  const missing = context?.missingContext?.map(item => "- " + item).join("\n") || "- (None)";
  const footer = [
    "Missing Context:",
    truncateUtf8(missing, 2048).text,
    "",
    "Continuation Rules:",
    "- Continue the same conversation while preserving the user's goal, workspace, identity and tool policy.",
    "- Do not duplicate writes or replay interrupted side effects without verifying current state first.",
    "- Pending approvals listed above are context only from the previous session and are NOT granted; ask the user again if still needed.",
    "[/Personal Assistant Subscription Continuation]",
  ].join("\n");
  const body = sections.join("\n");
  const budget = MAX_CONTEXT_BYTES - Buffer.byteLength(footer) - 1;
  if (Buffer.byteLength(body) <= budget) return body + "\n" + footer;
  const marker = "\n[Context truncated to continuation byte budget]";
  return utf8Prefix(body, budget - Buffer.byteLength(marker)).trimEnd() + marker + "\n" + footer;
}

export function handoffFilePath(paseoHome, owner, agentId) {
  if (!paseoHome || typeof owner !== "string" || !HEX64.test(owner) || typeof agentId !== "string" || !agentId) {
    return null;
  }
  return path.join(paseoHome, HANDOFF_DIR, `${digest(`${owner}\0${agentId}`)}.json`);
}

function isValidHandoffEntry(entry, owner, agentId, allowPrevious = true) {
  if (!record(entry)) return false;
  if (entry.version !== HANDOFF_VERSION || entry.owner !== owner || entry.agentId !== agentId) return false;
  if (entry.stage !== "preparing" && entry.stage !== "switched") return false;
  if (typeof entry.handoffId !== "string" || !entry.handoffId) return false;
  if (typeof entry.toProvider !== "string" || !entry.toProvider) return false;
  if (typeof entry.toPin !== "string" || !entry.toPin) return false;
  if (entry.stage === "switched" && entry.toPin !== handoffBinding(owner, entry.toProvider)) return false;
  if (typeof entry.contextDelivered !== "boolean") return false;
  if (entry.deliveryUncertain !== undefined && typeof entry.deliveryUncertain !== "boolean") return false;
  if (!entry.contextDelivered && !record(entry.context)) return false;
  if (entry.previous !== undefined) {
    if (!allowPrevious || !isValidHandoffEntry(entry.previous, owner, agentId, false)) return false;
  }
  return true;
}

/** Read durable handoff state for `(owner, agentId)`, null only when absent, or throw fail-closed on unreadable/invalid journals. */
export async function readHandoff(paseoHome, owner, agentId) {
  const file = handoffFilePath(paseoHome, owner, agentId);
  if (!file) return null;
  const parsed = await readBoundedJson(file, MAX_HANDOFF_BYTES, { strict: true, missing: MISSING_FILE });
  if (parsed === MISSING_FILE) return null;
  if (!isValidHandoffEntry(parsed, owner, agentId, true)) {
    throw new HandoffJournalError("Continuation handoff journal has invalid structure.");
  }
  return parsed;
}

// AgentStorage is the commit point. A second switch journals both candidates
// until the persisted binding tells us which one survived. Collapse the pair
// before binding delivery callbacks or attempting another switch.
export async function recoverHandoff(home, owner, agentId, provider, pin) {
  const journal = await readHandoff(home, owner, agentId);
  if (!journal) return null;
  const matches = item => item?.stage === "switched" && item.owner === owner && item.agentId === agentId &&
    item.toProvider === provider && item.toPin === pin && !item.contextDelivered && item.context;
  const selected = [journal, journal.previous].find(matches);
  if (!selected) {
    await clearHandoff(home, owner, agentId);
    return null;
  }
  if (!journal.previous) return selected;
  const { previous, ...active } = selected;
  await writeHandoff(home, active);
  return active;
}

/** Atomically persist durable handoff state (temp file + rename, mode 0600). */
export async function writeHandoff(paseoHome, state) {
  const file = handoffFilePath(paseoHome, state?.owner, state?.agentId);
  if (!file) return;
  const text = JSON.stringify({ ...state, version: HANDOFF_VERSION });
  if (Buffer.byteLength(text, "utf8") > MAX_HANDOFF_BYTES) {
    throw new Error("Continuation handoff state exceeds byte limit.");
  }
  await mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const temp = `${file}.${randomUUID()}.tmp`;
  await writeFile(temp, text, { mode: 0o600 });
  try {
    await rename(temp, file);
  } catch (error) {
    await unlink(temp).catch(() => {});
    throw error;
  }
}

/** Remove durable handoff state when completed or discarded. */
export async function clearHandoff(paseoHome, owner, agentId) {
  const file = handoffFilePath(paseoHome, owner, agentId);
  if (!file) return;
  try { await unlink(file); } catch (error) {
    if (error?.code !== "ENOENT") throw error;
  }
}

/** Prepend continuation context to a string or block-array prompt without mutating caller inputs. */
export function prependContinuationPrompt(prompt, formattedContext) {
  if (!formattedContext) return prompt;
  if (typeof prompt === "string") return `${formattedContext}\n\n${prompt}`;
  if (Array.isArray(prompt)) return [{ type: "text", text: formattedContext }, ...prompt];
  return prompt;
}

export function refreshSubmissionCheck(session, checkCanceled) {
  const binding = wrappedSessions.get(session);
  if (binding) binding.checkCanceled = checkCanceled;
}

/** Attach context to the first explicit turn. Never journal or retry the prompt. */
export function wrapSessionWithContext(session, handoff, recordDelivery, checkCanceled) {
  if (!session || typeof session !== "object" || wrappedSessions.has(session)) return session;

  // Claim before the first await. Some native methods delegate to another
  // wrapped method on the same session.
  const binding = { checkCanceled };
  let pending = true;
  let uncertain = Boolean(handoff.deliveryUncertain);
  async function rollbackPreDispatch(priorUncertain, markedUncertain) {
    pending = true;
    uncertain = priorUncertain;
    if (markedUncertain && !priorUncertain) {
      await recordDelivery("cancel", priorUncertain);
    }
  }
  async function begin(prompt, check) {
    check?.();
    pending = false;
    const priorUncertain = uncertain;
    let markedUncertain = false;
    try {
      const context = formatContinuationContext(handoff.context, priorUncertain);
      const next = prependContinuationPrompt(prompt, context);
      if (recordDelivery) {
        await recordDelivery(false);
        markedUncertain = true;
      }
      uncertain = true;
      check?.();
      return { next, priorUncertain, markedUncertain };
    } catch (error) {
      await rollbackPreDispatch(priorUncertain, markedUncertain);
      throw error;
    }
  }

  for (const method of ["startTurn", "run", "sendPrompt"]) {
    if (typeof session[method] !== "function") continue;
    const original = session[method];
    session[method] = async function wrappedTurn(prompt, ...rest) {
      if (!pending) return original.call(this, prompt, ...rest);
      const check = binding.checkCanceled;
      const { next, priorUncertain, markedUncertain } = await begin(prompt, check);
      let submitted = false;
      let result;
      try {
        check?.();
        submitted = true;
        result = await original.call(this, next, ...rest);
      } catch (error) {
        if (!submitted) {
          await rollbackPreDispatch(priorUncertain, markedUncertain);
        } else {
          pending = Boolean(recordDelivery);
        }
        throw error;
      }
      await recordDelivery?.(true);
      return result;
    };
  }
  if (typeof session.stream === "function") {
    const original = session.stream;
    session.stream = async function* wrappedStream(prompt, ...rest) {
      if (!pending) return yield* await original.call(this, prompt, ...rest);
      const check = binding.checkCanceled;
      let begun = null;
      let submitted = false;
      let completed = false;
      try {
        begun = await begin(prompt, check);
        check?.();
        submitted = true;
        const result = yield* await original.call(this, begun.next, ...rest);
        completed = true;
        await recordDelivery?.(true);
        return result;
      } finally {
        // Includes consumer cancellation via iterator.return().
        if (!completed) {
          if (!submitted && begun) {
            await rollbackPreDispatch(begun.priorUncertain, begun.markedUncertain);
          } else if (submitted) {
            pending = Boolean(recordDelivery);
          }
        }
      }
    };
  }
  wrappedSessions.set(session, binding);
  return session;
}

// Use AgentManager's normal timeline subscription, including delivery metadata.
// Keep A live until persistence succeeds. B must not emit into A's pending run
// during setup or after a rollback.
export function stageSessionSubscription(manager, agent, session) {
  if (!manager && !agent.unsubscribeSession) return null;
  if (typeof manager?.subscribeToSession !== "function") {
    throw new Error("Cannot attach the replacement session to the agent manager.");
  }
  const staged = {
    id: agent.id,
    unsubscribeSession: null,
    session: {
      subscribe(listener, options) {
        return session.subscribe((...args) => {
          if (agent.session === session) return listener(...args);
        }, options);
      },
    },
  };
  try {
    manager.subscribeToSession(staged);
  } catch (error) {
    staged.unsubscribeSession?.();
    throw error;
  }
  if (typeof staged.unsubscribeSession !== "function") {
    throw new Error("Missing replacement session unsubscribe handle.");
  }
  return staged.unsubscribeSession;
}
