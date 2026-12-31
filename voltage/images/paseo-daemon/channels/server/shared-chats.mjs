// Share a personal assistant chat with its workspace channel.
//
// A chat is private until its owner shares it. From then on the owner's
// messages and the assistant's answers are posted to one channel thread, and
// replies by people on the allow list become prompts in the chat. Tool calls,
// reasoning and everything said before sharing stay private.
//
// Posts use the CLI's transcript path: literal text that mentions no one, with
// a signed `paseo` tag. A tagged post is never read back as a reply, so two
// shared chats cannot answer each other through their transcripts.
import { createHash } from "node:crypto";
import { open, readFile, rename } from "node:fs/promises";
import path from "node:path";
import { run, threadRoot } from "./activity.mjs";
import { isTagged } from "../shared/progress.mjs";
import { createReplyStream } from "./reply-stream.mjs";
import { isNativeAssistant, scrub, utf8Prefix } from "./scrub.mjs";
import { SHARE_KEY, VISIT_KEY } from "../shared/share-new.mjs";

const VERSION = 1;
const LEGACY_VERSION = 2;
/** How often to read while the reply stream is down or work is left over. */
export const INTERVAL_MS = 15_000;
/** How often to read while the stream is live, in case it missed something. */
export const SAFETY_MS = 5 * 60_000;
/** A reply can reach the stream before channel reads return it. */
export const RETRY_MS = [500, 1000, 2000, 4000, 8000];
/** Reads start this long before the last one, for late or skewed events. */
export const OVERLAP_SECS = 120;
/** Teammate prompts in a row, per hour, before the chat waits for its owner. */
export const MAX_UNATTENDED = 30;
/** Hard safety bounds for state size and automated prompt hash tables. */
export const MAX_STATE_BYTES = 4 * 1024 * 1024;
export const MAX_AUTOMATED_PER_AGENT = 4096;
export const MAX_AUTOMATED_AGENTS = 1024;
export const MAX_AUTOMATED_TOTAL = 16_384;
const HOUR_SECS = 60 * 60;
const MAX_CHATS = 64;
const UNSTARTED_SECS = 24 * 60 * 60;
const MAX_SEEN = 1024;
const MAX_INJECTED = 256;
const MAX_TURN_ORIGINS = 128;
const MAX_ATTEMPTS = 5;
const PART_BYTES = 6000;
const PROMPT_BYTES = 16_000;
const PAGE = 100;
const MAX_PAGES = 20;
const MESSAGE_LIMIT = 200;
const SPEAKER_BATCH = 8;
const TIMEOUT_MS = 30_000;
/** Paseo gives up on an `agent.open.before` hook after 30 seconds. */
export const BORN_MS = 20_000;
const HEX64 = /^[0-9a-f]{64}$/;
const HEX64_CI = /^[0-9a-f]{64}$/i;
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const ORDER_UP_WAKE_PREFIX = "order-up-wake:";
const RESERVED_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const V1_TOP_KEYS = new Set(["version", "chats", "automated"]);
const V2_TOP_KEYS = new Set(["version", "chats", "swarms"]);
const SWARM_WAKEUP_HEADER = /^\[Buzz swarm\] .+ \([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\) — (completed|finished with failures|cancelled) \((\d+) worker(s?)\)\.$/i;
const SWARM_WAKEUP_WORKER = /^- \[[^\]]+\] [^:\n]+: .+$/;
const SWARM_WAKEUP_ACTION_COMPLETED = "Action: Synthesize the completed worker results above and report back to the developer.";
const SWARM_WAKEUP_ACTION_FAILED = "Action: Review the worker outcomes above, report the partial results and failures to the developer, or follow up on failed workers.";

const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const nonNegInt = (value) => Number.isSafeInteger(value) && value >= 0;
const safeKey = (key) => typeof key === "string" && key.length > 0 && !RESERVED_KEYS.has(key);
const hasReservedKey = (obj) => Object.keys(obj).some((key) => RESERVED_KEYS.has(key));
const digest = (value) => createHash("sha256").update(value).digest("hex");
const automatedKey = (agentId) => agentId.toLowerCase();
const isOrderUpWake = (item) => [item?.messageId, item?.clientMessageId]
  .some((id) => typeof id === "string" && id.startsWith(ORDER_UP_WAKE_PREFIX) && id.length > ORDER_UP_WAKE_PREFIX.length);
const tagged = (event) => isTagged(event)
  || (Array.isArray(event.tags) && event.tags.some((tag) => Array.isArray(tag) && (tag[0] === "paseo" || tag[0] === "auth")));

/** Recognize a full `formatSwarmWakeup` fan-in notice without matching single-line human lookalikes. */
export function isLegacySwarmWakeup(text) {
  if (typeof text !== "string" || !text.startsWith("[Buzz swarm] ")) return false;
  const lines = text.split("\n");
  if (lines.length < 2) return false;
  const header = SWARM_WAKEUP_HEADER.exec(lines[0]);
  if (!header) return false;
  const status = header[1];
  const count = Number(header[2]);
  const plural = header[3];
  if (!Number.isSafeInteger(count) || (count === 1 ? plural !== "" : plural !== "s")) return false;
  const expectedFooter = status === "finished with failures"
    ? SWARM_WAKEUP_ACTION_FAILED
    : SWARM_WAKEUP_ACTION_COMPLETED;
  if (lines[lines.length - 1] !== expectedFooter) return false;
  const workerLines = lines.slice(1, -1);
  return workerLines.length === count && workerLines.every((line) => SWARM_WAKEUP_WORKER.test(line));
}

const isVerifiedOutboxItem = (item, turnOrigins) => {
  if (!record(item)) return false;
  if (item.origin !== "human" || !safeKey(item.turnId)) return false;
  if (item.role === "assistant") {
    return record(turnOrigins) && Object.hasOwn(turnOrigins, item.turnId) && turnOrigins[item.turnId] === "human";
  }
  return item.role === "developer";
};

const trimTurnOrigins = (turnOrigins, outbox = []) => {
  const keys = Object.keys(turnOrigins);
  if (keys.length <= MAX_TURN_ORIGINS) return turnOrigins;
  const pinned = new Set(
    outbox.map((item) => item?.turnId).filter((id) => typeof id === "string" && Object.hasOwn(turnOrigins, id)),
  );
  const recentBudget = Math.max(0, MAX_TURN_ORIGINS - pinned.size);
  const unpinned = keys.filter((key) => !pinned.has(key));
  const keptUnpinned = recentBudget > 0 ? new Set(unpinned.slice(-recentBudget)) : new Set();
  const result = {};
  for (const key of keys) {
    if (pinned.has(key) || keptUnpinned.has(key)) result[key] = turnOrigins[key];
  }
  return result;
};

const validateOutboxItem = (item, version) => {
  if (!record(item) || hasReservedKey(item)) throw new Error("invalid shared chat state");
  if (typeof item.content !== "string") throw new Error("invalid shared chat state");
  if (item.role !== "developer" && item.role !== "assistant") throw new Error("invalid shared chat state");
  if (typeof item.entry !== "string" || !HEX64.test(item.entry)) throw new Error("invalid shared chat state");
  if (!Number.isSafeInteger(item.part) || item.part < 1) throw new Error("invalid shared chat state");
  if (!Number.isSafeInteger(item.parts) || item.parts < item.part) throw new Error("invalid shared chat state");
  if (version === LEGACY_VERSION && (Object.hasOwn(item, "origin") || Object.hasOwn(item, "turnId"))) {
    throw new Error("invalid shared chat state");
  }
  if (item.origin !== undefined && item.origin !== "human" && item.origin !== "automated") {
    throw new Error("invalid shared chat state");
  }
  if (item.turnId !== undefined && !safeKey(item.turnId)) {
    throw new Error("invalid shared chat state");
  }
  let metadata;
  if (item.metadata !== undefined) {
    if (!record(item.metadata) || hasReservedKey(item.metadata)) throw new Error("invalid shared chat state");
    const m = item.metadata;
    if (typeof m.session !== "string" || !HEX64.test(m.session)
      || typeof m.entry !== "string" || !HEX64.test(m.entry) || m.entry !== item.entry
      || m.role !== item.role
      || !Number.isSafeInteger(m.part) || m.part !== item.part
      || !Number.isSafeInteger(m.parts) || m.parts !== item.parts
      || !Number.isSafeInteger(m.sequence) || m.sequence < 1
      || !nonNegInt(m.created_at)
      || (m.root !== undefined && (typeof m.root !== "string" || !HEX64.test(m.root)))) {
      throw new Error("invalid shared chat state");
    }
    metadata = {
      session: m.session, entry: m.entry, role: m.role, part: m.part, parts: m.parts,
      sequence: m.sequence, created_at: m.created_at,
      ...(m.root !== undefined ? { root: m.root } : {}),
    };
  }
  return {
    content: item.content, role: item.role, entry: item.entry, part: item.part, parts: item.parts,
    ...(metadata ? { metadata } : {}),
    ...(item.origin !== undefined ? { origin: item.origin } : {}),
    ...(item.turnId !== undefined ? { turnId: item.turnId } : {}),
  };
};

const validateInboxItem = (item) => {
  if (!record(item) || hasReservedKey(item)) throw new Error("invalid shared chat state");
  if (typeof item.id !== "string" || !HEX64.test(item.id)
    || typeof item.name !== "string" || !item.name.trim()
    || typeof item.content !== "string"
    || !nonNegInt(item.attempts)
    || !nonNegInt(item.retryAt)) {
    throw new Error("invalid shared chat state");
  }
  return { id: item.id, name: item.name, content: item.content, attempts: item.attempts, retryAt: item.retryAt };
};

const parseHashMap = (raw) => {
  if (!record(raw) || hasReservedKey(raw)) throw new Error("invalid shared chat state");
  const sets = new Map();
  let totalUnique = 0;
  for (const [id, hashes] of Object.entries(raw)) {
    if (!safeKey(id) || id !== id.trim() || !Array.isArray(hashes)) throw new Error("invalid shared chat state");
    const key = automatedKey(id);
    if (!safeKey(key)) throw new Error("invalid shared chat state");
    let bucket = sets.get(key);
    if (!bucket) {
      if (sets.size >= MAX_AUTOMATED_AGENTS) throw new Error("shared chat state exceeds agent key limit");
      bucket = new Set();
      sets.set(key, bucket);
    }
    for (const hash of hashes) {
      if (typeof hash !== "string" || !HEX64_CI.test(hash)) throw new Error("invalid shared chat state");
      const normalized = hash.toLowerCase();
      if (!bucket.has(normalized)) {
        if (bucket.size >= MAX_AUTOMATED_PER_AGENT || totalUnique >= MAX_AUTOMATED_TOTAL) {
          throw new Error("shared chat state exceeds hash limit");
        }
        bucket.add(normalized);
        totalUnique += 1;
      }
    }
  }
  const automated = {};
  for (const [key, bucket] of sets) automated[key] = [...bucket];
  return automated;
};

const parseChat = (chat, version) => {
  if (!record(chat) || hasReservedKey(chat)) throw new Error("invalid shared chat state");
  if (typeof chat.channel !== "string" || !UUID.test(chat.channel)
    || !(chat.root === null || (typeof chat.root === "string" && HEX64.test(chat.root)))
    || !["lastSeq", "sequence", "createdAt", "cursor"].every((key) => nonNegInt(chat[key]))
    || typeof chat.shared !== "boolean") {
    throw new Error("invalid shared chat state");
  }
  if (chat.since !== undefined && !nonNegInt(chat.since)) throw new Error("invalid shared chat state");
  if (chat.held !== undefined && typeof chat.held !== "boolean") throw new Error("invalid shared chat state");
  if (chat.others !== undefined && !nonNegInt(chat.others)) throw new Error("invalid shared chat state");
  if (chat.failed !== undefined && !nonNegInt(chat.failed)) throw new Error("invalid shared chat state");
  if (chat.epoch !== undefined && (typeof chat.epoch !== "string" || !chat.epoch)) throw new Error("invalid shared chat state");
  if (chat.privateTurn !== undefined && (typeof chat.privateTurn !== "string" || !chat.privateTurn)) throw new Error("invalid shared chat state");
  if (chat.born !== undefined && (typeof chat.born !== "string" || !chat.born)) throw new Error("invalid shared chat state");

  const seen = {};
  if (chat.seen !== undefined) {
    if (!record(chat.seen) || hasReservedKey(chat.seen)) throw new Error("invalid shared chat state");
    for (const [eventId, at] of Object.entries(chat.seen)) {
      if (!safeKey(eventId) || !HEX64.test(eventId) || !nonNegInt(at)) throw new Error("invalid shared chat state");
      seen[eventId] = at;
    }
  }

  let injected = [];
  if (chat.injected !== undefined) {
    if (!Array.isArray(chat.injected) || !chat.injected.every((hash) => typeof hash === "string" && HEX64.test(hash))) {
      throw new Error("invalid shared chat state");
    }
    injected = [...chat.injected];
  }

  let turns = [];
  if (chat.turns !== undefined) {
    if (!Array.isArray(chat.turns) || !chat.turns.every((at) => nonNegInt(at))) {
      throw new Error("invalid shared chat state");
    }
    turns = [...chat.turns];
  }

  let inbox = [];
  if (chat.inbox !== undefined) {
    if (!Array.isArray(chat.inbox)) throw new Error("invalid shared chat state");
    inbox = chat.inbox.map(validateInboxItem);
  }

  let turnOrigins = {};
  if (version === LEGACY_VERSION) {
    if (Object.hasOwn(chat, "turnOrigins")) throw new Error("invalid shared chat state");
  } else if (chat.turnOrigins !== undefined) {
    if (!record(chat.turnOrigins) || hasReservedKey(chat.turnOrigins)) throw new Error("invalid shared chat state");
    for (const [turnId, origin] of Object.entries(chat.turnOrigins)) {
      if (!safeKey(turnId) || (origin !== "human" && origin !== "automated")) {
        throw new Error("invalid shared chat state");
      }
      turnOrigins[turnId] = origin;
    }
  }

  let outbox = [];
  if (chat.outbox !== undefined) {
    if (!Array.isArray(chat.outbox)) throw new Error("invalid shared chat state");
    const validated = chat.outbox.map((item) => validateOutboxItem(item, version));
    if (version === VERSION) {
      outbox = validated.filter((item) => isVerifiedOutboxItem(item, turnOrigins));
    }
  }

  turnOrigins = trimTurnOrigins(turnOrigins, outbox);

  return {
    channel: chat.channel,
    root: chat.root,
    sequence: chat.sequence,
    createdAt: chat.createdAt,
    shared: chat.shared,
    lastSeq: chat.lastSeq,
    cursor: chat.cursor,
    ...(chat.since !== undefined ? { since: chat.since } : {}),
    ...(chat.epoch !== undefined ? { epoch: chat.epoch } : {}),
    ...(chat.privateTurn !== undefined ? { privateTurn: chat.privateTurn } : {}),
    ...(chat.born !== undefined ? { born: chat.born } : {}),
    ...(chat.held !== undefined ? { held: chat.held } : {}),
    ...(chat.others !== undefined ? { others: chat.others } : {}),
    ...(chat.failed !== undefined ? { failed: chat.failed } : {}),
    seen,
    injected,
    turns,
    outbox,
    inbox,
    turnOrigins,
  };
};

/**
 * The allow list: `[{"name": "...", "keys": ["<hex>", ...]}]`, with each
 * person's own key and their Paseo gateway's key. Any malformed part admits no one.
 */
export function parsePeople(text) {
  const people = new Map();
  if (!text) return people;
  const rows = JSON.parse(text);
  if (!Array.isArray(rows) || rows.length > 64) throw new Error("the shared chat allow list must be an array of at most 64 people");
  for (const row of rows) {
    const name = typeof row?.name === "string" ? row.name.trim() : "";
    if (!/^[\p{L}\p{N} ._'-]{1,64}$/u.test(name) || !Array.isArray(row.keys) || row.keys.length === 0) throw new Error("invalid person in the shared chat allow list");
    for (const key of row.keys) {
      if (typeof key !== "string" || !HEX64.test(key) || people.has(key)) throw new Error("invalid or repeated key in the shared chat allow list");
      people.set(key, name);
    }
  }
  return people;
}

/** The prompt that carries one teammate reply into the chat. */
export function replyPrompt(name, content) {
  const cut = utf8Prefix(content, PROMPT_BYTES);
  return `[Shared chat] ${name} replied in this chat's channel thread. The owner lets them answer, correct and direct you here, within the access you already have. Your answer is posted to the thread. Anything that needs the owner's approval still needs the owner.\n\n${name}: ${cut}${cut.length < content.length ? "\n\n[Message shortened. Read the full thread with buzz_read.]" : ""}`;
}

/** The valid chats of a saved state. An unreadable file throws: guessing could post private text. */
export function parseState(text) {
  if (typeof text !== "string") throw new Error("invalid shared chat state");
  if (Buffer.byteLength(text, "utf8") > MAX_STATE_BYTES) throw new Error("shared chat state exceeds size limit");
  const parsed = JSON.parse(text);
  if (!record(parsed) || hasReservedKey(parsed)) throw new Error("unsupported shared chat state");
  if (parsed.version !== VERSION && parsed.version !== LEGACY_VERSION) throw new Error("unsupported shared chat state");
  const allowedTop = parsed.version === VERSION ? V1_TOP_KEYS : V2_TOP_KEYS;
  for (const key of Object.keys(parsed)) {
    if (!allowedTop.has(key)) throw new Error("invalid shared chat state");
  }
  if (!Object.hasOwn(parsed, "chats") || !record(parsed.chats) || hasReservedKey(parsed.chats)) {
    throw new Error("unsupported shared chat state");
  }
  if (parsed.version === LEGACY_VERSION && !Object.hasOwn(parsed, "swarms")) {
    throw new Error("invalid shared chat state");
  }
  const chatEntries = Object.entries(parsed.chats);
  if (chatEntries.length > MAX_CHATS) throw new Error("shared chat state exceeds chat limit");
  const chats = {};
  for (const [id, chat] of chatEntries) {
    if (!safeKey(id) || id !== id.trim()) throw new Error("invalid shared chat state");
    chats[id] = parseChat(chat, parsed.version);
  }
  let automated = {};
  if (parsed.version === LEGACY_VERSION) {
    automated = parseHashMap(parsed.swarms);
  } else if (Object.hasOwn(parsed, "automated")) {
    automated = parseHashMap(parsed.automated);
  }
  return { chats, automated };
}

export function createSharedChats({
  owner, people = new Map(), bound, home = process.env.HOME,
  stateFile = path.join(process.env.PASEO_HOME ?? ".", "buzz-shared-chats.json"),
  exec = run, now = Date.now, intervalMs = INTERVAL_MS, safetyMs = SAFETY_MS, retryMs = RETRY_MS, bornMs = BORN_MS, spawnStream = undefined, log = () => {},
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
}) {
  const stop = new AbortController();
  let paseo = null, state = null, loading = null, timer = null, running = null, again = false, unfinished = false, closed = false;
  // Announced replies that no read has settled yet, with the tries so far.
  const announced = new Map();
  let queue = Promise.resolve();
  const secs = () => Math.floor(now() / 1000);
  // One operation at a time: a post, a delivery and a switch never interleave.
  const serialize = (work) => { const result = queue.then(work); queue = result.catch(() => {}); return result; };

  const ensure = async () => {
    if (state) return state;
    loading ??= readFile(stateFile, "utf8").then(parseState, (error) => {
      if (error?.code === "ENOENT") return { chats: {}, automated: {} };
      throw error;
    }).then((loaded) => (state = loaded)).finally(() => { loading = null; });
    return loading;
  };
  const save = async () => {
    const serialized = `${JSON.stringify({ version: VERSION, chats: state.chats, automated: state.automated })}\n`;
    if (Buffer.byteLength(serialized, "utf8") > MAX_STATE_BYTES) {
      throw new Error("shared chat state exceeds size limit");
    }
    const file = await open(`${stateFile}.tmp`, "w", 0o600);
    try { await file.writeFile(serialized); await file.sync(); } finally { await file.close(); }
    await rename(`${stateFile}.tmp`, stateFile);
  };
  const cli = async (command, args, input) => {
    const got = await exec(command, args, TIMEOUT_MS, stop.signal, input);
    if (got.code !== 0) throw new Error(`${command} ${args.find((arg) => !arg.startsWith("-") && arg !== "json")} failed`);
    return JSON.parse(got.stdout);
  };

  /**
   * Timeline entries after `after`, oldest first, with the epoch and the newest
   * sequence. `whole` is false when the read may start before `after`: a new
   * epoch renumbers the history, and a long turn can exceed the page bound.
   */
  const timeline = async (agentId, after, epoch) => {
    const source = paseo.agents.ref(agentId).timeline;
    let cursor, entries = [], seen = null;
    for (let page = 0; page < MAX_PAGES; page++) {
      const data = await source.refetch({ direction: cursor ? "before" : "tail", cursor, limit: PAGE, projection: "projected", timeout: 5000 });
      if (data.error || data.staleCursor || data.gap || typeof data.epoch !== "string" || (seen && seen !== data.epoch)) throw new Error("chat history unavailable");
      seen = data.epoch;
      entries = [...data.entries, ...entries];
      const same = epoch === undefined || epoch === seen;
      const reached = same && data.entries.some((entry) => entry.seqEnd <= after);
      if (!data.hasOlder || !same || after === Infinity || reached || page === MAX_PAGES - 1) {
        return { epoch: seen, last: Math.max(0, ...entries.map((entry) => entry.seqEnd)), whole: same && (reached || !data.hasOlder),
          allEntries: entries, entries: same ? entries.filter((entry) => entry.seqEnd > after) : entries };
      }
      cursor = data.startCursor;
      if (!cursor) throw new Error("chat history unavailable");
    }
  };

  const workspaceOf = async (agent) => {
    if (!home || typeof agent?.cwd !== "string" || path.dirname(agent.cwd) !== path.join(home, "workspaces")) return null;
    const directory = path.basename(agent.cwd);
    const matches = (await bound()).filter((entry) => entry.directory === directory && entry.can_post !== false);
    return matches.length === 1 ? matches[0] : null;
  };

  /** Make room for one more chat: a private one gives up its slot, oldest first. */
  const reserve = () => {
    if (Object.keys(state.chats).length < MAX_CHATS) return;
    // So does a chat born shared that posted nothing for a day: its creation likely failed.
    const unused = (chat) => !chat.shared || (chat.born && !chat.root && !chat.outbox.length && secs() - chat.since > UNSTARTED_SECS);
    const idle = Object.entries(state.chats).filter(([, chat]) => unused(chat)).sort(([, a], [, b]) => a.cursor - b.cursor)[0];
    if (!idle) throw new Error(`At most ${MAX_CHATS} chats can be shared at once.`);
    delete state.chats[idle[0]];
  };

  /**
   * Turn sharing on for a chat that is being created with Shared chosen on the
   * New workspace screen. It runs before the provider opens, so a throw stops
   * the creation and the first prompt is never sent.
   */
  const born = (request) => {
    const choice = request.metadata?.[SHARE_KEY];
    if (!record(choice)) return;
    let expired = false, deadline;
    const late = new Promise((_, reject) => { deadline = setTimeout(() => { expired = true; reject(new Error("timed out")); }, bornMs); });
    return Promise.race([start(request, choice, () => expired), late]).finally(() => clearTimeout(deadline)).catch((error) => {
      log(`shared chat not started: ${error?.message ?? error}`);
      throw new Error("Sharing could not be turned on, so your message was not sent. Try again, or choose Private.");
    });
  };

  const start = async ({ agentId, workspaceId, provider, cwd, background }, choice, expired) => {
    // Paseo also opens an existing chat as a "create", with the metadata it was
    // born with: on a provider switch, or with no session to resume. Its history
    // is never shared, so only a chat the host does not know yet goes on.
    if (await paseo.agents.ref(agentId).refresh()) return;
    // A choice from an earlier visit of the screen is not a choice.
    const stored = workspaceId ? (await paseo.workspaces.ref(workspaceId).refresh())?.metadata : null;
    if (!workspaceId || stored?.[VISIT_KEY] !== choice.visit) return;
    // The screen can still say Shared, so starting it private would mislead.
    if (provider !== choice.provider) throw new Error("the choice was made for another provider");
    await serialize(async () => {
      if (expired()) return;
      if (!safeKey(agentId)) throw new Error("invalid agent id");
      await ensure();
      if (Object.hasOwn(state.chats, agentId)) return;
      const workspace = !background && isNativeAssistant(provider) ? await workspaceOf({ cwd }) : null;
      if (workspace?.channel.toLowerCase() !== choice.channel) {
        throw new Error("This chat cannot be shared with the chosen workspace.");
      }
      if (expired()) return;
      // An earlier try in this workspace that never posted was replaced by this one.
      for (const [id, chat] of Object.entries(state.chats)) if (chat.born === workspaceId && !chat.root && !chat.outbox.length) delete state.chats[id];
      reserve();
      // Nothing is in the chat yet, so all of it is shared: there is no epoch to skip.
      state.chats[agentId] = {
        channel: choice.channel, root: null, sequence: 0, createdAt: 0, shared: true, lastSeq: 0, cursor: secs(), since: secs(),
        seen: {}, injected: [], turns: [], outbox: [], inbox: [], turnOrigins: {}, born: workspaceId,
      };
      try { await save(); } catch (error) { delete state.chats[agentId]; throw error; }
      // The deadline passed while saving: this chat is not created.
      if (expired()) { delete state.chats[agentId]; await save(); }
    });
  };

  const view = (chat) => ({
    shared: chat?.shared === true, channel: chat?.channel ?? null, root: chat?.root ?? null,
    waiting: chat?.inbox.length ?? 0, others: chat?.others ?? 0, held: chat?.held === true,
    people: [...new Set(people.values())],
  });

  /** Send every queued part. Each keeps its identity, so a retry posts the same event. */
  const flush = async (agentId, chat) => {
    while (chat.shared && chat.outbox.length > 0) {
      const item = chat.outbox[0];
      if (!isVerifiedOutboxItem(item, chat.turnOrigins)) {
        log("withheld unverified shared chat outbox item");
        const removed = chat.outbox.shift();
        try { await save(); } catch (error) { chat.outbox.unshift(removed); throw error; }
        continue;
      }
      if (!item.metadata) {
        // Clients sort by whole seconds, and the CLI refuses a future one.
        const at = Math.max(secs(), chat.createdAt + 1);
        if (at > secs()) await sleep(at * 1000 - now());
        if (at > secs()) throw new Error("clock is behind the last post");
        item.metadata = { session: digest(agentId), entry: item.entry, role: item.role, part: item.part, parts: item.parts,
          sequence: chat.sequence + 1, created_at: at, ...(chat.root ? { root: chat.root } : {}) };
        await save();
      }
      const sent = await cli("buzz", ["messages", "send", "--channel", chat.channel, "--content", "-", "--paseo-transcript", JSON.stringify(item.metadata)], item.content);
      if (sent?.accepted !== true || !HEX64.test(sent.event_id)) throw new Error("the relay did not accept a shared message");
      chat.root ??= sent.event_id;
      chat.createdAt = item.metadata.created_at;
      chat.sequence = item.metadata.sequence;
      chat.outbox.shift();
      await save();
    }
  };

  const setTurnOrigin = (chat, id, origin) => {
    if (!safeKey(id)) return;
    chat.turnOrigins ??= {};
    if (Object.hasOwn(chat.turnOrigins, id) && chat.turnOrigins[id] === "automated") return;
    if (origin === "automated" || !Object.hasOwn(chat.turnOrigins, id)) chat.turnOrigins[id] = origin;
    chat.turnOrigins = trimTurnOrigins(chat.turnOrigins, chat.outbox);
  };

  /** Queue the finished turn's messages and post them. */
  const publish = async (agentId, turnId) => {
    const chat = Object.hasOwn(state.chats, agentId) ? state.chats[agentId] : undefined;
    if (!chat?.shared) return;
    const read = await timeline(agentId, chat.lastSeq, chat.epoch);
    const ceiling = Math.max(0, ...read.entries.filter((entry) => entry.turnId === turnId).map((entry) => entry.seqEnd));
    const key = automatedKey(agentId);
    const automatedHashes = Object.hasOwn(state.automated, key) ? state.automated[key] : [];
    const isAutomated = (item) => isOrderUpWake(item)
      || (typeof item?.text === "string" && (automatedHashes.includes(digest(item.text)) || isLegacySwarmWakeup(item.text)));
    for (const entry of read.allEntries) {
      if (entry.item?.type !== "user_message" || typeof entry.turnId !== "string" || !entry.turnId) continue;
      if (isAutomated(entry.item)) setTurnOrigin(chat, entry.turnId, "automated");
    }
    for (const entry of read.entries) {
      if (!read.whole && entry.turnId !== turnId) continue;
      if (entry.seqEnd > ceiling || entry.item?.type !== "user_message") continue;
      if (chat.privateTurn && entry.turnId === chat.privateTurn) continue;
      if (typeof entry.turnId !== "string" || !entry.turnId) continue;
      setTurnOrigin(chat, entry.turnId, isAutomated(entry.item) ? "automated" : "human");
    }
    for (const entry of read.entries) {
      const { type, text } = entry.item ?? {};
      // Without a trusted position, only the turn that just ended is known to
      // be newer than the moment the owner shared the chat.
      if (!read.whole && entry.turnId !== turnId) continue;
      if (entry.seqEnd > ceiling || !["user_message", "assistant_message"].includes(type) || typeof text !== "string" || !text.trim()) continue;
      if (!safeKey(entry.turnId)) continue;
      // The turn that ran when the owner shared the chat answers a private prompt.
      if (chat.privateTurn && entry.turnId === chat.privateTurn) continue;
      if (type === "user_message") {
        if (isAutomated(entry.item) || chat.injected.includes(digest(text))) continue;
        chat.turns = [];
        chat.held = false;
      } else if (!record(chat.turnOrigins) || !Object.hasOwn(chat.turnOrigins, entry.turnId) || chat.turnOrigins[entry.turnId] !== "human") {
        continue;
      }
      const role = type === "user_message" ? "developer" : "assistant";
      let rest = role === "assistant" ? `Assistant: ${scrub(text)}` : scrub(text);
      const parts = [];
      while (rest) { const part = utf8Prefix(rest, PART_BYTES); parts.push(part); rest = rest.slice(part.length); }
      const id = digest(`${agentId}\0${read.epoch}\0${entry.seqStart}\0${role}`);
      parts.forEach((content, index) => chat.outbox.push({
        content, role, entry: id, part: index + 1, parts: parts.length,
        origin: "human", turnId: entry.turnId,
      }));
    }
    chat.lastSeq = read.epoch === chat.epoch ? Math.max(chat.lastSeq, ceiling) : ceiling || read.last;
    chat.epoch = read.epoch;
    if (turnId === chat.privateTurn) delete chat.privateTurn;
    await save();
    // The first post creates the thread to follow. A failed post, or replies
    // that waited for the owner, continue now instead of at the next read.
    try { await flush(agentId, chat); } finally { follow(); resume(chat); }
  };

  /** Put accepted replies into the chat, oldest first. */
  const deliver = async (agentId, chat) => {
    while (chat.shared && chat.inbox.length > 0) {
      const at = secs();
      chat.turns = chat.turns.filter((turn) => at - turn < HOUR_SECS);
      if (chat.held || chat.turns.length >= MAX_UNATTENDED) {
        if (!chat.held) { chat.held = true; await save(); }
        return;
      }
      const item = chat.inbox[0];
      if (item.retryAt > at) return;
      const text = replyPrompt(item.name, item.content), hash = digest(text);
      // An earlier attempt may have arrived although its result was lost.
      const arrived = item.attempts > 0 && (await timeline(agentId, chat.lastSeq, chat.epoch)).entries
        .some((entry) => entry.item?.type === "user_message" && entry.item.text === text);
      if (!arrived) {
        item.attempts += 1;
        item.retryAt = at + 30 * item.attempts;
        if (!chat.injected.includes(hash)) chat.injected = [...chat.injected, hash].slice(-MAX_INJECTED);
        await save();
        try {
          await cli("paseo", ["agent", "send", agentId, "--behavior", "queue", "--no-wait", "--json", "--prompt", text]);
        } catch (error) {
          if (item.attempts < MAX_ATTEMPTS) throw error;
          log(`a shared chat reply was not delivered after ${MAX_ATTEMPTS} attempts`);
          chat.failed = (chat.failed ?? 0) + 1;
        }
      }
      chat.turns.push(at);
      chat.inbox.shift();
      await save();
    }
  };

  /** Read one channel once for all of its shared chats. */
  const receive = async (channel, chats) => {
    const started = secs();
    const since = Math.max(0, Math.min(...chats.map((chat) => chat.cursor)) - OVERLAP_SECS);
    const events = [];
    const ids = new Set();
    let before = null;
    for (let page = 0; ; page++) {
      if (page === MAX_PAGES) throw new Error("too many channel messages in one read");
      const got = await cli("buzz", ["--format", "json", "messages", "get", "--channel", channel, "--since", String(since), "--limit", String(MESSAGE_LIMIT),
        ...(before === null ? [] : ["--before", String(before)])]);
      if (!Array.isArray(got)) throw new Error("invalid channel read");
      const fresh = got.filter((event) => HEX64.test(event?.id) && !ids.has(event.id));
      for (const event of fresh) { ids.add(event.id); events.push(event); }
      if (got.length < MESSAGE_LIMIT) break;
      if (fresh.length === 0) throw new Error("the channel read did not advance");
      before = Math.min(...got.map((event) => Number(event.created_at) || 0));
    }
    const byRoot = new Map(chats.filter((chat) => chat.root).map((chat) => [chat.root, chat]));
    const candidates = events.filter((event) => event.kind === 9 && !tagged(event) && threadRoot(event) !== event.id).flatMap((event) => {
      const chat = byRoot.get(threadRoot(event));
      return chat && !Object.hasOwn(chat.seen, event.id) && event.created_at >= (chat.since ?? 0) ? [{ event, chat }] : [];
    }).sort((a, b) => a.event.created_at - b.event.created_at || a.event.id.localeCompare(b.event.id));
    // The rest was handled before, or never directs a chat.
    const open = new Set(candidates.map(({ event }) => event.id));
    for (const id of ids) if (!open.has(id)) announced.delete(id);
    for (let index = 0; index < candidates.length; index += SPEAKER_BATCH) {
      const batch = candidates.slice(index, index + SPEAKER_BATCH);
      // The CLI checks each signature and the current channel access.
      const rows = await cli("buzz", ["--format", "json", "paseo", "speakers", "--channel", channel, "--owner", owner, ...batch.flatMap(({ event }) => ["--event", event.id])]);
      if (!Array.isArray(rows)) throw new Error("invalid speaker read");
      for (const { event, chat } of batch) {
        const row = rows.find((entry) => entry?.id === event.id);
        // Not readable yet: the overlap reads it again.
        if (!row) continue;
        chat.seen[event.id] = event.created_at;
        announced.delete(event.id);
        if (row.root !== chat.root || typeof row.content !== "string" || !row.content.trim()) continue;
        const name = row.author === owner ? "The owner" : people.get(row.author);
        // This daemon's own gateway also posts for the assistant, so it never directs it.
        if (name && row.agent === false && (row.author === owner || row.you !== true)) {
          chat.inbox.push({ id: event.id, name, content: row.content, attempts: 0, retryAt: 0 });
        } else if (row.you !== true) chat.others = (chat.others ?? 0) + 1;
      }
    }
    for (const chat of chats) {
      chat.cursor = Math.max(chat.cursor, started);
      const kept = Object.entries(chat.seen).filter(([, at]) => at >= started - 2 * OVERLAP_SECS - HOUR_SECS).sort(([, a], [, b]) => b - a).slice(0, MAX_SEEN);
      chat.seen = Object.fromEntries(kept);
    }
    await save();
  };

  const stream = createReplyStream({
    log, ...(spawnStream ? { spawnStream } : {}),
    onConnected: () => { void tick(); },
    onDown: () => { void tick(); },
    onReply: (id) => { if (announced.size < MAX_SEEN) announced.set(id, 0); void tick(); },
  });
  const resume = (chat) => { if (chat.outbox.length > 0 || chat.inbox.length > 0) void tick(); };
  const follow = () => { if (!closed && paseo && state) stream.follow(Object.values(state.chats).filter((chat) => chat.shared && chat.root)); };

  const pass = () => serialize(async () => {
    unfinished = false;
    if (closed || !paseo) return;
    unfinished = true;
    await ensure();
    follow();
    const active = Object.entries(state.chats).filter(([, chat]) => chat.shared);
    const channels = new Map();
    for (const [, chat] of active) if (chat.root) channels.set(chat.channel, [...(channels.get(chat.channel) ?? []), chat]);
    let failed = false;
    const attempt = async (what, work) => { try { await work(); } catch (error) { failed = true; if (!closed) log(`${what}: ${error?.message ?? error}`); } };
    const asked = [...announced.keys()];
    for (const [channel, chats] of channels) await attempt("shared chat read failed", () => receive(channel, chats));
    for (const [agentId, chat] of active) {
      await attempt("shared chat post failed", () => flush(agentId, chat));
      await attempt("shared chat reply failed", () => deliver(agentId, chat));
    }
    follow();
    for (const id of asked) {
      if (!announced.has(id)) continue;
      const tries = announced.get(id) + 1;
      if (tries > retryMs.length) announced.delete(id);
      else announced.set(id, tries);
    }
    unfinished = failed || active.some(([, chat]) => chat.shared && (chat.outbox.length > 0 || (chat.inbox.length > 0 && !chat.held)));
  });
  const wait = () => {
    if (again) return 0;
    const usual = stream.live() && !unfinished ? safetyMs : intervalMs;
    return Math.min(usual, ...[...announced.values()].map((tries) => (tries > 0 ? retryMs[tries - 1] : 0)));
  };
  const tick = () => {
    if (closed) return Promise.resolve();
    // News during a pass may be too late for its reads: run once more after it.
    if (running) { again = true; return running; }
    clearTimeout(timer);
    again = false;
    running = pass().catch((error) => log(`shared chats paused: ${error?.message ?? error}`)).finally(() => {
      running = null;
      if (!closed) { timer = setTimeout(tick, wait()); timer.unref?.(); }
    });
    return running;
  };

  const attach = (api) => { if (closed || paseo || !api) return; paseo = api; void tick(); };

  const describe = async (agentId) => {
    const { agent } = await paseo.agents.ref(agentId).refresh() ?? {};
    const workspace = agent && isNativeAssistant(agent.provider) && !agent.background ? await workspaceOf(agent) : null;
    const chat = Object.hasOwn(state.chats, agentId) ? state.chats[agentId] : undefined;
    return { available: workspace !== null, workspace: workspace?.name ?? null, ...view(chat) };
  };

  return {
    attach, tick,
    /** `{available, shared, ...}`: `available` is false for a chat that has no channel to share with. */
    state: (agentId, api) => { attach(api); return serialize(async () => {
      await ensure();
      return describe(agentId);
    }); },
    /** Share a chat from now on, or make it private again. */
    set: (agentId, shared, api) => { attach(api); return serialize(async () => {
      if (!safeKey(agentId)) throw new Error("invalid agent id");
      await ensure();
      const existing = Object.hasOwn(state.chats, agentId) ? state.chats[agentId] : undefined;
      if (!shared) {
        if (existing) { Object.assign(existing, { shared: false, outbox: [], inbox: [], held: false }); await save(); follow(); }
        return describe(agentId);
      }
      if (existing?.shared) {
        if (existing.held) { existing.held = false; existing.turns = []; await save(); resume(existing); }
        return describe(agentId);
      }
      const { agent } = await paseo.agents.ref(agentId).refresh() ?? {};
      if (!agent || agent.archivedAt || agent.background || !isNativeAssistant(agent.provider)) throw new Error("Only an open personal assistant chat can be shared.");
      const workspace = await workspaceOf(agent);
      if (!workspace) throw new Error("This chat is not in a workspace you can post to.");
      const channel = workspace.channel.toLowerCase();
      if (!existing) reserve();
      // Everything up to here, and the answer being written now, stays private.
      const { epoch, last } = await timeline(agentId, Infinity);
      const same = existing?.channel === channel ? existing : null;
      state.chats[agentId] = {
        channel, root: same?.root ?? null, sequence: same?.sequence ?? 0, createdAt: same?.createdAt ?? 0,
        shared: true, epoch, lastSeq: last, cursor: secs(), since: secs(), seen: {}, injected: same?.injected ?? [],
        turns: [], outbox: [], inbox: [], turnOrigins: {}, ...(agent.activeTurn?.turnId ? { privateTurn: agent.activeTurn.turnId } : {}),
      };
      await save();
      follow();
      return describe(agentId);
    }); },
    /** Durably record the digest of an automated prompt (e.g. swarm summary) before delivery. */
    recordAutomatedPrompt: (agentId, text) => serialize(async () => {
      if (typeof agentId !== "string" || !agentId.length || agentId !== agentId.trim() || typeof text !== "string" || !text.length) {
        throw new Error("invalid automated prompt provenance");
      }
      const key = automatedKey(agentId);
      if (!safeKey(agentId) || !safeKey(key)) {
        throw new Error("invalid automated prompt provenance");
      }
      await ensure();
      const hash = digest(text);
      const existing = Object.hasOwn(state.automated, key) ? state.automated[key] : [];
      if (existing.includes(hash)) return;
      if (!Object.hasOwn(state.automated, key) && Object.keys(state.automated).length >= MAX_AUTOMATED_AGENTS) {
        throw new Error("shared chat state exceeds agent key limit");
      }
      if (existing.length >= MAX_AUTOMATED_PER_AGENT) {
        throw new Error("shared chat state exceeds hash limit");
      }
      let totalUnique = 0;
      for (const hashes of Object.values(state.automated)) totalUnique += hashes.length;
      if (totalUnique >= MAX_AUTOMATED_TOTAL) {
        throw new Error("shared chat state exceeds hash limit");
      }
      const previous = Object.hasOwn(state.automated, key) ? state.automated[key] : undefined;
      state.automated[key] = [...existing, hash];
      try {
        await save();
      } catch (error) {
        if (previous === undefined) delete state.automated[key];
        else state.automated[key] = previous;
        throw error;
      }
    }),
    /** Whether a chat of `provider` in this project can start out shared, and with whom. */
    offer: ({ projectId, provider }, api) => { attach(api); return serialize(async () => {
      let workspace = null;
      if (isNativeAssistant(provider)) {
        const { projects } = await paseo.projects.list();
        const project = projects.find((entry) => entry.projectId === projectId);
        workspace = project ? await workspaceOf({ cwd: project.projectRootPath }) : null;
      }
      return { available: workspace !== null, workspace: workspace?.name ?? null,
        channel: workspace?.channel.toLowerCase() ?? null, people: [...new Set(people.values())] };
    }); },
    register(server) {
      const stops = [
        server.addHook("agent.turn.after", ({ agent, turnId }, context) => {
          attach(context.paseo);
          if (!turnId || !isNativeAssistant(agent.provider)) return;
          return serialize(async () => { await ensure(); await publish(agent.id, turnId); })
            .catch((error) => log(`shared chat post failed: ${error?.message ?? error}`));
        }),
        server.addHook("agent.archive.after", ({ agent }) => serialize(async () => {
          await ensure();
          const key = automatedKey(agent.id);
          if (Object.hasOwn(state.chats, agent.id) || Object.hasOwn(state.automated, key)) {
            delete state.chats[agent.id];
            delete state.automated[key];
            await save();
            follow();
          }
        }).catch(() => log("shared chat archive not saved"))),
        // A restarted daemon has no API until a session opens.
        server.addHook("agent.open.before", async ({ request }, context) => {
          attach(context.paseo);
          if (request.reason === "create") await born(request);
          return request;
        }),
      ];
      return () => { for (const end of stops) end(); };
    },
    async close() { closed = true; clearTimeout(timer); stream.close(); stop.abort(); await Promise.race([queue, sleep(2000)]); },
  };
}
