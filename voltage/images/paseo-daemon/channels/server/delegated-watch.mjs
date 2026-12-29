// Tell the assistant that delegated a Buzz worker when that worker needs an
// answer or stops answering, when no Paseo completion callback will.
//
// The assistant delegates through `create_agent` with a Buzz bridge provider
// and follows that worker. Paseo calls the parent back only when a prompted turn
// of that child ends. Two things escape that callback, and a failed turn
// reaches it only as an error, with no follow-up:
//
// - A question the worker posts after its turn ended (a later turn, or a turn
//   the bridge ended on its grace or silence timeout). A plain reply mentions
//   no one, so the mentions inbox does not carry it either.
// - A turn that vanishes: the bridge or the daemon restarts mid-turn, so the
//   turn never ends and nothing reports it.
//
// This watcher keeps a durable record per delegated child of an owned
// single-agent bridge: its parent, worker key, thread, and its current turn
// from Paseo's turn hooks. Every minute, from plugin start and without
// waiting for a hook or an app, it reconciles each child with evidence:
// Paseo's view of the child through the `paseo` CLI (status, timeline), the
// relay thread through the gateway's `buzz` CLI (worker posts and the Sandbox
// manager's notices, which the manager signs with the agent key), and turn
// transcripts (`buzz agents turn`). It then queues a notice into the parent
// as a message from the child, which wakes an idle parent and waits for a
// running turn to end:
//
// - Waiting on an answer: the worker's newest post after its last prompt asks
//   something, Paseo's completion callback to the parent did not carry it,
//   and nobody has replied.
// - Lost contact (unconfirmed): a turn failed, a turn vanished, or the
//   manager could not confirm the worker's startup. Followed by Contact
//   restored, Ended (confirmed), or an owner notification after `CONFIRM_SECS`.
// - Ended (confirmed): a manager notice replying to the current prompt says
//   the session ended or the worker did not start.
//
// A canceled or completed turn, a running turn, and a reconnect inside the
// bridge's own window raise nothing. Every notice has a key; the state file
// keeps the handled keys, so replays, reconnects and restarts repeat nothing.
// A notice whose send outcome is unknown is looked up in the parent's
// timeline before it is sent again.
import { open, readFile, rename } from "node:fs/promises";
import path from "node:path";
import { run } from "./activity.mjs";
import { bridgeProvider, reusedProviders, workerKey } from "./handoffs.mjs";
import { WAITING_KEY, threadLink } from "../shared/handoffs.mjs";
import { isTagged, parseSummary } from "../shared/progress.mjs";

export const INTERVAL_MS = 60_000;
/** A question counts once the worker has posted nothing newer for this long. */
export const QUIET_SECS = 60;
/** Lost contact with no recovery or confirmation after this long is pushed to the owner. */
export const CONFIRM_SECS = 20 * 60;
/** An open question the owner was not told about is pushed to them after this long. */
export const ESCALATE_SECS = 15 * 60;
/** Failed delivery ticks, or failed pushes, before giving up on one. */
export const MAX_ATTEMPTS = 5;
/** A send whose outcome is unknown is sent again only after the parent was idle this long. */
export const RESEND_AFTER_SECS = 60;
/** Thread posts this long before a prompt still belong to it (clock skew). */
export const SKEW_SECS = 60;
/**
 * Clock tolerance when matching evidence to a prompt the daemon timed: a
 * transcript that started, or a prompt event dated, at most this long before
 * the turn began still belongs to it. Larger would let an earlier turn's
 * evidence speak for the current one.
 */
export const CORRELATE_SECS = 10;
/** A turn younger than this is not called vanished: Paseo may not show it running yet. */
export const VANISH_SECS = 120;
/** A child with no turn for this long and nothing open is no longer watched. */
export const RETAIN_SECS = 7 * 24 * 60 * 60;
export const MAX_CHILDREN = 64;
/** A child whose last turn ended longer ago is read every [`SLOW_EVERY_SECS`]. */
export const RECENT_SECS = 60 * 60;
export const SLOW_EVERY_SECS = 5 * 60;
const MAX_HANDLED = 128;
const MAX_ORIGINS = 512;
const MAX_OUTBOX = 8;
const THREAD_LIMIT = 200;
const LOG_TAIL = 200;
const CLI_TIMEOUT_MS = 30_000;
const CLOSE_TIMEOUT_MS = 5_000;
const MAX_TEXT = 2000;
const MAX_CARD = 240;
const VERSION = 2;
const HEX64 = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const LINK = /^buzz:\/\/message\?channel=([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})&id=([0-9a-f]{64})$/;
const BLOCKING_STATES = new Set(["waiting", "needs-you", "blocked"]);
const ASKS = /^\W*(?:question|blocked|decision needed|needs? (?:your |an? )?(?:input|decision|approval|answer))\b/i;
/** The manager verified the launch ended before the worker started. */
const ABANDONED = "Sandbox startup failed before the worker started. Check capacity and retry in a new thread.";
const BUSY = "I did not start: Another thread has reserved this worker's Claude subscription. Wait for it to finish or choose another available worker.";
const REASSIGN = "Check for later pickup or reassignment first. If still unclaimed, reassign once to an available worker with the same owner, relay and approved scope or report the blocker.";
const UNCONFIRMED_START = "Agent startup could not be confirmed";
/** Openings of the Sandbox manager's notices (`buzz-sandbox-reaper` `notice_text`). */
const EXHAUSTED = "⚠️ I couldn't process the last request after multiple retries";
const SESSION_ENDED = "This thread's agent session ended";
// The manager can decline a second launch while the current worker answers.
const SETTINGS = "This thread has different agent settings. Continue its existing session or mention me in a new thread.";
const NOTICES = [
  EXHAUSTED,
  SESSION_ENDED, UNCONFIRMED_START, "I did not start:",
  "Shared task refused", "This gateway is not", "This gateway key is not",
  "Start this agent once from desktop", "Automatic remote startup requires", "A temporary authorization lookup failure",
];
export const KINDS = Object.freeze({ question: "Waiting on an answer", lost: "Lost contact (unconfirmed)", ended: "Ended (confirmed)" });

function endAction(text) {
  if (text === BUSY) return REASSIGN;
  if (text.startsWith(EXHAUSTED)) return "Check the thread for partial work before resending.";
  if (!text.startsWith(SESSION_ENDED)) return "Follow the manager's notice before trying again.";
  if (text.startsWith(`${SESSION_ENDED} without a saved checkpoint`)) {
    return "No checkpoint is available. If you want to retry, use /fresh or delegate again in a new thread.";
  }
  if (/me here/i.test(text) && !/cannot be restored/i.test(text)) {
    return "Follow the notice to try restoring the checkpoint in this thread, or delegate again in a new thread.";
  }
  return "Check the notice before retrying, or delegate again in a new thread.";
}

const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const seconds = (ms) => Math.floor(ms / 1000);
const tagsOf = (event) => (Array.isArray(event?.tags) ? event.tags.filter(Array.isArray) : []);
const singleLine = (text, max) => String(text ?? "").replace(/\s+/g, " ").trim().slice(0, max);
/** Whitespace-squashed, lowercase text, uncapped: the bridge matches replies against everything it streamed. */
const normalized = (text) => String(text ?? "").replace(/\s+/g, " ").trim().toLowerCase();

/** The marker that names a notice in the parent's timeline. */
export const marker = (key) => `(buzz-watch ${key})`;

/**
 * Whether `text` asks something: a line, outside code and quotes, that ends
 * with a question mark, or that opens with `Question`, `Blocked`, `Decision
 * needed` or `Needs your input`, `decision`, `approval` or `answer`.
 */
export function asksQuestion(text) {
  if (typeof text !== "string") return false;
  const body = text.replace(/```[\s\S]*?(?:```|$)/g, "").replace(/~~~[\s\S]*?(?:~~~|$)/g, "").replace(/`[^`\n]*`/g, "");
  return body.split("\n").some((raw) => {
    const line = raw.trim();
    if (line.startsWith(">")) return false;
    if (ASKS.test(line)) return true;
    const end = line.replace(/[\s*_)\]]+$/u, "");
    return end.length > 1 && end.endsWith("?") && !/https?:\/\/\S*$/.test(end);
  });
}

/** Whether `event` is a Sandbox manager notice: the session ended or never started. */
export const isNotice = (event) => event?.content === ABANDONED || event?.content === SETTINGS ||
  (typeof event?.content === "string" && NOTICES.some((start) => event.content.startsWith(start)));

// Match the manager's exact channel, root and reply tags. A matching
// prompt alone cannot prove that a saved route belongs to this child.
function matchesPrompt(event, link, prompt) {
  const route = LINK.exec(link ?? "");
  if (!route) return false;
  const tags = tagsOf(event);
  const h = tags.filter(([name]) => name === "h");
  const e = tags.filter(([name]) => name === "e");
  return h.length === 1 && h[0][1] === route[1] && e.length === 2 &&
    e.some(t => t[3] === "root" && t[1] === route[2]) &&
    e.some(t => t[3] === "reply" && t[1] === prompt);
}

// A terminal receipt is handled independently of the child's mutable current turn.
function abandonedLaunch(event, origin) {
  if (event.pubkey !== origin.agent || event.content !== ABANDONED || !matchesPrompt(event, origin.link, origin.prompt)) return null;
  const outcome = tagsOf(event).filter(([name]) => name === "buzz-bind-abandoned");
  if (outcome.length !== 1 || outcome[0].length !== 3 || outcome[0][1] !== "1") return null;
  return HEX64.test(outcome[0][2]) ? outcome[0][2] : null;
}

/** The thread's kind 9 events, oldest first, with the fields this module reads checked. */
function posts(events) {
  return (Array.isArray(events) ? events : [])
    .filter((event) => event?.kind === 9 && typeof event.id === "string" && HEX64.test(event.id) &&
      typeof event.pubkey === "string" && typeof event.content === "string" && Number.isSafeInteger(event.created_at))
    .sort((a, b) => a.created_at - b.created_at || a.id.localeCompare(b.id));
}

/** The event a message replies to (its NIP-10 `reply` marker, else its `root`), or null. */
function replyTarget(event) {
  const marked = (name) => tagsOf(event).filter((tag) => tag[0] === "e" && tag[3] === name).at(-1)?.[1];
  const id = marked("reply") ?? marked("root");
  return typeof id === "string" && HEX64.test(id) ? id : null;
}

/** A manager notice must reply to the watched prompt, even after a restart. */
export function managerNotice(events, { agent, promptId }) {
  if (!promptId) return null;
  const found = posts(events).filter((event) => event.pubkey === agent && event.content !== ABANDONED && isNotice(event) &&
    event.content !== SETTINGS &&
    replyTarget(event) === promptId).at(-1);
  return found ? { id: found.id, at: found.created_at, text: found.content.slice(0, MAX_TEXT),
    confirmed: !found.content.startsWith(UNCONFIRMED_START) } : null;
}

/**
 * The worker's open question in a thread, or null. Only `agent`'s posts dated
 * after `after` count, and none whose text `shown` reports the completion
 * callback already carried to the parent. The worker's newest such post decides: a plain message
 * that asks something or mentions `owner`, or a progress summary in a waiting
 * state (then the worker's newest plain message before it, when it asks, is
 * the question). `answered` is whether anyone else posted after the question.
 */
export function openQuestion(events, { agent, owner, after, shown = () => false }) {
  const list = posts(events);
  const mine = (event) => event.pubkey === agent && event.created_at > after && !isNotice(event);
  const progress = (event) => {
    const parsed = parseSummary(event);
    return parsed.type === "summary" && parsed.summary.agent === agent ? parsed.summary : null;
  };
  let latest = -1;
  for (let index = list.length - 1; index >= 0; index--) {
    // A thread control, approval or board event is not something the worker said.
    if (mine(list[index]) && (!isTagged(list[index]) || progress(list[index]))) { latest = index; break; }
  }
  if (latest < 0) return null;
  const newest = list[latest];
  let at = latest, needsYou = false;
  const summary = progress(newest);
  if (summary) {
    if (!BLOCKING_STATES.has(summary.state)) return null;
    needsYou = summary.state === "needs-you";
    for (let index = latest - 1; index >= 0; index--) {
      if (!mine(list[index]) || isTagged(list[index])) continue;
      if (asksQuestion(list[index].content)) at = index;
      break;
    }
  }
  const question = list[at];
  // The completion callback carried it to the parent, summary or not.
  if (shown(question.content)) return null;
  const mentionsOwner = tagsOf(question).some((tag) => tag[0] === "p" && tag[1] === owner);
  if (!summary && !asksQuestion(question.content) && !mentionsOwner) return null;
  const answered = list.slice(at + 1).some((event) => event.pubkey !== agent && !isTagged(event));
  return {
    id: question.id, at: question.created_at, text: question.content.slice(0, MAX_TEXT),
    needsYou, mentionsOwner, answered, quietSince: newest.created_at,
  };
}

/** The valid part of a saved state; anything malformed is dropped. */
export function parseState(text) {
  const parsed = JSON.parse(text);
  const children = {};
  if (!record(parsed) || parsed.version !== VERSION || !record(parsed.children)) return { children, origins: [], windows: [] };
  const str = (value, max) => (typeof value === "string" ? value.slice(0, max) : undefined);
  const int = (value) => (Number.isSafeInteger(value) ? value : undefined);
  const readOutbox = (entry) => (Array.isArray(entry.outbox) ? entry.outbox : []).filter((item) => record(item) && typeof item.key === "string" &&
    typeof item.text === "string" && ["pending", "attempted"].includes(item.state)).slice(-MAX_OUTBOX)
    .map((item) => ({ key: item.key.slice(0, 200), text: item.text.slice(0, MAX_TEXT * 2), state: item.state,
      ...(item.retired === true && { retired: true }),
      failures: int(item.failures) ?? 0, ...(int(item.attemptedAt) !== undefined && { attemptedAt: item.attemptedAt }) }));
  const origins = (Array.isArray(parsed.origins) ? parsed.origins : []).filter((o) =>
    record(o) && UUID.test(o.child ?? "") && UUID.test(o.parent ?? "") && HEX64.test(o.prompt ?? "") && HEX64.test(o.agent ?? "") &&
    LINK.test(o.link ?? "") && int(o.at) !== undefined && (!o.launch || HEX64.test(o.launch)))
    .slice(-MAX_ORIGINS).map((o) => ({ ...o, outbox: readOutbox(o) }));
  const windows = (Array.isArray(parsed.windows) ? parsed.windows : []).filter((w) =>
    record(w) && UUID.test(w.child ?? "") && UUID.test(w.parent ?? "") && HEX64.test(w.agent ?? "") &&
    int(w.start) !== undefined && int(w.end) > w.start).slice(-MAX_HANDLED);
  for (const [id, entry] of Object.entries(parsed.children)) {
    if (!UUID.test(id) || !record(entry) || !UUID.test(entry.parent ?? "") || !HEX64.test(entry.agent ?? "")) continue;
    const t = entry.turn;
    const turn = record(t) && int(t.startedAt) !== undefined
      ? { startedAt: t.startedAt, ...(int(t.startedAtMs) !== undefined && { startedAtMs: t.startedAtMs }),
        ...(UUID.test(t.origin ?? "") && { origin: t.origin }), ...(HEX64.test(t.agent ?? "") && { agent: t.agent }),
        ...(t.captured === true && { captured: true }),
        ...(typeof t.promptId === "string" && HEX64.test(t.promptId) && { promptId: t.promptId }),
        ...(typeof t.promptLink === "string" && LINK.test(t.promptLink) && { promptLink: t.promptLink }),
        ...(int(t.endedAt) !== undefined && { endedAt: t.endedAt }), ...(int(t.endedAtMs) !== undefined && { endedAtMs: t.endedAtMs }),
        ...(["completed", "failed", "canceled", "vanished"].includes(t.outcome) && { outcome: t.outcome }),
        ...(str(t.error, 500) !== undefined && { error: str(t.error, 500) }) }
      : null;
    if (turn?.promptId && turn.promptLink && HEX64.test(t.launch ?? "") && int(t.confirmedAt) !== undefined) {
      turn.launch = t.launch;
      turn.confirmedAt = t.confirmedAt;
    }
    if (turn?.promptId && turn.promptLink && HEX64.test(t.busyReceipt ?? "")) turn.busyReceipt = t.busyReceipt;
    const pending = t?.pendingClosure;
    if (turn?.promptId && record(pending) && pending.promptId === turn.promptId &&
        typeof pending.id === "string" && HEX64.test(pending.id) && int(pending.at) !== undefined &&
        int(pending.started) !== undefined && typeof pending.text === "string" && pending.text.startsWith(SESSION_ENDED)) {
      turn.pendingClosure = { promptId: turn.promptId, started: pending.started, id: pending.id,
        at: pending.at, text: pending.text.slice(0, MAX_TEXT), confirmed: true };
    }
    const a = entry.alert;
    const alert = record(a) && Object.hasOwn(KINDS, a.kind) && typeof a.key === "string" && int(a.since) !== undefined
      ? { kind: a.kind, key: a.key.slice(0, 200), since: a.since, text: str(a.text, MAX_TEXT) ?? "",
        ...(int(a.at) !== undefined && { at: a.at }), ...(str(a.id, 64) && HEX64.test(a.id) && { id: a.id }),
        ...(LINK.test(a.link ?? "") && { link: a.link }),
        needsYou: a.needsYou === true, undelivered: a.undelivered === true, notify: ["no", "pending", "done", "gave-up"].includes(a.notify) ? a.notify : "no",
        notifyAttempts: int(a.notifyAttempts) ?? 0 }
      : null;
    const outbox = readOutbox(entry);
    children[id.toLowerCase()] = {
      parent: entry.parent.toLowerCase(), agent: entry.agent, label: str(entry.label, 120) ?? "Worker",
      ...(str(entry.task, 200) && { task: str(entry.task, 200) }),
      ...(LINK.test(entry.link ?? "") && { link: entry.link }),
      trackedAt: int(entry.trackedAt) ?? 0, gen: int(entry.gen) ?? 0, turn, alert, outbox,
      handled: (Array.isArray(entry.handled) ? entry.handled : []).filter((key) => typeof key === "string").slice(-MAX_HANDLED),
      ...(record(entry.card) || entry.card === null ? { card: entry.card } : {}),
    };
  }
  return { children, origins, windows };
}

/**
 * Paseo through its CLI, which reaches the daemon from plugin start without a
 * hook or an app. `inspect` returns null for an agent that does not exist.
 */
export function paseoCli(exec = run) {
  const json = async (args, signal, env) => {
    const got = await exec("paseo", args, CLI_TIMEOUT_MS, signal, undefined, env);
    if (got.code !== 0) {
      const error = new Error(`paseo ${args[0]} ${args[1]} failed`);
      error.missing = /not found|no agent/i.test(got.stderr ?? "");
      throw error;
    }
    return JSON.parse(got.stdout);
  };
  return {
    async inspect(id, signal) {
      try {
        const agent = await json(["agent", "inspect", id, "--json"], signal);
        return { id: agent.Id, status: agent.Status, archived: agent.Archived === true || Boolean(agent.ArchivedAt),
          title: typeof agent.Name === "string" ? agent.Name : null };
      } catch (error) {
        if (error.missing) return null;
        throw error;
      }
    },
    /** The newest timeline items, or with `sinceMs` every item Paseo timestamped at or after it. */
    async logs(id, signal, sinceMs) {
      const window = sinceMs === undefined ? ["--tail", String(LOG_TAIL)] : ["--since", new Date(sinceMs).toISOString()];
      const got = await json(["agent", "logs", id, "--json", ...window], signal);
      return Array.isArray(got?.items) ? got.items : [];
    },
    /** Queue `text` into `parent` as a message from `child`: an idle parent starts a turn, a running one finishes first. */
    async send(parent, child, text, signal) {
      const got = await json(["agent", "send", parent, "--behavior", "queue", "--no-wait", "--json", "--prompt", text],
        signal, { PASEO_AGENT_ID: child });
      if (!["queued", "started", "running", "sent", "completed"].includes(got?.status)) throw new Error(`paseo send returned ${got?.status}`);
    },
  };
}

/** Paseo's completion callbacks (agent subscriptions) as tools in the parent's timeline. */
const CALLBACKS = new Set(["agent_finished", "agent_errored", "agent_closed", "agent_needs_permission"]);

/** The child's last message that a callback body quotes (Paseo's `formatFinishNotificationBody`). */
const RESPONSE = /\n<agent-response>\n([\s\S]*)\n<\/agent-response>$/;

/**
 * What Paseo's completion callbacks about `child` told the parent, from the
 * parent's timeline items: each body names the child first and quotes its
 * last message of the turn, which alone is matched (not the title). The
 * child's own timeline is no evidence: after a turn ended, the bridge still
 * forwards the worker's thread replies into it, outside any turn, and no
 * callback carries those.
 */
const callbackTexts = (items, child) => items
  .filter((item) => item?.type === "tool_call" && CALLBACKS.has(item.name) && typeof item.detail?.text === "string" &&
    item.detail.text.startsWith(`Agent ${child} `))
  .map((item) => RESPONSE.exec(item.detail.text)?.[1])
  .filter((text) => text !== undefined)
  .map(normalized);

/** Text a timeline item shows. */
const itemText = (item) => [item?.text, item?.agentMessage?.text, item?.detail?.text].filter((value) => typeof value === "string").join("\n");

/** Whether a notice for `key` is in the parent's timeline items. */
const delivered = (items, key) => items.some((item) => itemText(item).includes(marker(key)));

/** The newest thread link the bridge reported in timeline items, or null. */
const latestLink = (items) => {
  for (let index = items.length - 1; index >= 0; index--) {
    const url = threadLink(items[index]);
    if (url) return url;
  }
  return null;
};


/**
 * The watcher. `start()` begins the ticks; `register(server)` adds the hooks
 * that track delegated children and their turns; `attach(paseo)` hands over
 * the plugin API, which the handoff card's metadata needs. `tick()` runs one
 * pass and is exported for tests.
 */
export function createDelegatedWatch({ owner, stateFile = path.join(process.env.PASEO_HOME ?? ".", "buzz-delegated-watch.json"),
  notifications, exec = run, cli = paseoCli(exec), providers = reusedProviders(), now = Date.now,
  intervalMs = INTERVAL_MS, log = () => {}, coveredBy = (_childId) => false }) {
  let api = null, state = null, loading = null, timer = null, running = null, closed = false, started = false;
  let saving = Promise.resolve(), unsaved = false;
  const abort = new AbortController();
  const signal = abort.signal;
  /** When each idle child's thread was last read; a restart reads every child once. */
  const readAt = new Map();
  const nowSecs = () => seconds(now());

  const load = async () => {
    try { return parseState(await readFile(stateFile, "utf8")); }
    catch (error) {
      if (error?.code === "ENOENT") return { children: {}, origins: [], windows: [] };
      // Starting over would deliver notices again. Stop until the file is readable or removed.
      throw new Error(`state unreadable (${error?.message ?? error}); not delivering until it is fixed or removed`);
    }
  };
  const ensure = async () => {
    if (state) return state;
    loading ??= load().then((loaded) => (state ??= loaded)).finally(() => { loading = null; });
    return loading;
  };
  const write = async () => {
    const text = `${JSON.stringify({ version: VERSION, ...state })}\n`;
    try {
      const file = await open(`${stateFile}.tmp`, "w", 0o600);
      try { await file.writeFile(text); await file.sync(); } finally { await file.close(); }
      await rename(`${stateFile}.tmp`, stateFile);
      unsaved = false;
      return true;
    } catch (error) {
      log(`delegated watch state not saved: ${error?.message ?? error}`);
      unsaved = true;
      return false;
    }
  };
  /** Saves run one at a time, each writing the whole state as it is then. */
  const save = () => (saving = saving.then(write));

  /** Track a delegated child of an owned single-agent bridge; null for any other agent. */
  const track = async (agent) => {
    if (!UUID.test(agent?.id ?? "") || !UUID.test(agent?.parentAgentId ?? "")) return null;
    const provider = await bridgeProvider(agent, providers);
    const key = provider && workerKey(provider, owner);
    if (!key) return null;
    await ensure();
    const entry = state.children[agent.id] ??= { handled: [], outbox: [], alert: null, turn: null, trackedAt: nowSecs(), gen: 0 };
    const link = agent.metadata?.["buzz-channels.thread"];
    // A queued question or lost-contact notice belongs to the old delegation.
    // Launch origins survive independently and never follow this reassignment.
    if (entry.parent && entry.parent !== agent.parentAgentId) {
      entry.outbox = [];
      entry.alert = null;
    }
    // Update in place: a running tick holds this entry.
    Object.assign(entry, { parent: agent.parentAgentId, agent: key,
      label: singleLine(provider.label || agent.provider || "Worker", 120),
      ...(agent.title && { task: singleLine(agent.title, 200) }),
      ...(LINK.test(link ?? "") && { link }) });
    prune();
    return entry;
  };

  /** Bound the tracked children: drop stale ones, then the oldest with nothing open. */
  const prune = () => {
    const evict = (id) => {
      preserveWindow(id, state.children[id]);
      delete state.children[id];
    };
    const quiet = (entry) => !entry.turn?.launch && !entry.alert && entry.outbox.length === 0 && !entry.card;
    const last = (entry) => entry.turn?.endedAt ?? entry.turn?.startedAt ?? entry.trackedAt;
    const cutoff = nowSecs() - RETAIN_SECS;
    for (const [id, entry] of Object.entries(state.children)) if (quiet(entry) && last(entry) < cutoff) evict(id);
    const idle = Object.entries(state.children).filter(([, entry]) => quiet(entry)).sort(([, a], [, b]) => last(a) - last(b));
    while (Object.keys(state.children).length > MAX_CHILDREN && idle.length) evict(idle.shift()[0]);
  };

  /** Mark `key` handled and queue its notice for the parent. */
  const enqueue = (entry, key, text) => {
    if (entry.handled.includes(key)) return false;
    entry.handled = [...entry.handled, key].slice(-MAX_HANDLED);
    entry.outbox = [...entry.outbox, { key, text, state: "pending", failures: 0 }].slice(-MAX_OUTBOX);
    return true;
  };

  /**
   * Withdraw the notices of a resolved alert (`key`), or of every alert: a
   * pending one is dropped; one whose send may have reached Paseo is kept
   * only to be looked up, never sent again.
   */
  const retire = (entry, key) => {
    entry.outbox = entry.outbox.filter((item) => (key && item.key !== key) || item.state === "attempted")
      .map((item) => ((key && item.key !== key) ? item : { ...item, retired: true }));
  };

  // A failed turn and a manager timeout have different keys. Both belong
  // to this turn (turnStarted retires the previous generation).
  const retireLost = (entry) => {
    for (const { key } of entry.outbox) {
      if (key.startsWith("turn:") || key.startsWith("startup:")) retire(entry, key);
    }
    if (entry.alert?.kind === "lost") entry.alert = null;
  };

  const notice = (entry, { state: title, evidence, action, key }) => [
    `[Buzz worker] ${entry.label}: ${title}`,
    `Task: ${entry.task ?? "untitled"}`,
    key.startsWith("abandoned:") ? "Thread: Use Original worker chat. If missing, call show_worker_chat with the launch from the abandoned marker and title Original worker chat."
      : entry.link ? "Thread: Open worker chat on the handoff card in Paseo." : "Thread: unknown",
    `Observed: ${evidence}`,
    `Action: ${action}`,
    marker(key),
  ].join("\n");

  /** Open an alert and queue its notice (none when `text` is null); an alert of the same key only updates. */
  const raise = (entry, alert, text) => {
    if (entry.alert?.key === alert.key) {
      // Refresh the link on an unsent failure without resetting its escalation.
      const queued = entry.outbox.find((item) => item.key === alert.key);
      if (queued && alert.kind === "lost") queued.text = text;
      return;
    }
    if (text === null) {
      if (entry.handled.includes(alert.key)) return;
      entry.handled = [...entry.handled, alert.key].slice(-MAX_HANDLED);
    } else if (!enqueue(entry, alert.key, text)) return;
    entry.alert = { notify: "no", notifyAttempts: 0, needsYou: false, ...alert, since: nowSecs() };
  };

  /**
   * A retry can post and crash again. Only a completed transcript for this
   * prompt restores contact, including completion before a silence timeout.
   */
  const lost = (entry, key, evidence) => raise(entry, { kind: "lost", key, text: evidence }, notice(entry, {
    state: KINDS.lost, key, evidence,
    action: "Do not restart it yet: the worker may still be running. A follow-up reports when contact returns or the end is confirmed; read the thread if it is urgent.",
  }));

  /** End a lost-contact alert with a Contact restored notice. */
  const restore = (entry, evidence) => {
    const key = `restored:${entry.alert.key}`;
    // Paseo already reported a failed prompt even if the first poll sees recovery.
    const told = !entry.outbox.some((item) => item.key === entry.alert.key && item.state === "pending");
    retireLost(entry);
    if (told || entry.turn?.outcome === "failed") enqueue(entry, key, notice(entry, { state: "Contact restored", key, evidence, action: "None needed. Read the thread for its result." }));
  };

  const push = async (entry, childId, parentAvailable) => {
    if (typeof notifications?.send !== "function") return "done";
    const alert = entry.alert;
    // An open linked decision for this child already pushed one actionable alert. No signal
    // ties a thread question to that decision, so hold the question instead of dropping it:
    // after the decision resolves, a question still open gets its one push, an answered one none.
    if (alert.kind === "question" && coveredBy(childId)) return "deferred";
    try {
      const result = await notifications.send({
        title: `${entry.label}: ${KINDS[alert.kind]}`,
        body: singleLine(alert.text, 300),
        key: `buzz-watch:${alert.key}`,
        open: { type: "agent", agentId: parentAvailable ? entry.parent : childId },
        data: { kind: "buzz-agent", agentId: parentAvailable ? entry.parent : childId },
      });
      return result?.status === "rate_limited" ? "retry" : "done";
    } catch (error) {
      log(`delegated watch: notification failed: ${error?.message ?? error}`);
      return "retry";
    }
  };

  /**
   * Send each queued notice once; an unknown outcome is looked up before a
   * resend, and a retired one is only looked up. `live()` is checked before
   * every send.
   */
  const deliver = async (entry, childId, live) => {
    if (entry.outbox.length === 0) return true;
    const parent = await cli.inspect(entry.parent, signal);
    // A confirmed origin has no fallback escalation. Keep its one notice
    // pinned to the original parent through outages and restarts.
    if (entry.launch && parent?.archived) return false;
    if (!parent && entry.launch) delete entry.chatPending;
    // A deleted parent can never take them; the owner is told instead.
    if (!parent) { entry.outbox = []; if (entry.alert) entry.alert.undelivered = true; return false; }
    if (parent.archived) return false;
    const attempted = entry.outbox.filter((item) => item.state === "attempted").map((item) => item.attemptedAt ?? 0);
    // Every item since the oldest attempt, however long the parent's timeline has grown since.
    let items = null;
    const since = attempted.length ? (Math.min(...attempted) - SKEW_SECS) * 1000 : null;
    for (const item of [...entry.outbox]) {
      try {
        if (item.state === "attempted") {
          items ??= await cli.logs(entry.parent, signal, since);
          const done = delivered(items, item.key);
          // Queued behind a running turn, it is not in the timeline yet.
          const waiting = !done && (parent.status === "running" || nowSecs() - (item.attemptedAt ?? 0) < RESEND_AFTER_SECS);
          if (done || (item.retired && !waiting)) { entry.outbox = entry.outbox.filter((other) => other !== item); continue; }
          if (waiting) continue;
        }
        const before = { state: item.state, attemptedAt: item.attemptedAt };
        item.state = "attempted";
        item.attemptedAt = nowSecs();
        // Record the attempt first: after a crash, the timeline lookup above
        // decides. An unrecorded notice could be sent twice, so none is sent.
        if (!await save()) { Object.assign(item, before); throw new Error("state not saved"); }
        if (!live()) return true;
        await cli.send(entry.parent, childId, item.text, signal);
        entry.outbox = entry.outbox.filter((other) => other !== item);
      } catch (error) {
        item.failures += 1;
        log(`delegated watch: notice not delivered: ${error?.message ?? error}`);
        if (entry.launch) return false;
        if (item.failures >= MAX_ATTEMPTS) {
          entry.outbox = entry.outbox.filter((other) => other !== item);
          if (entry.alert?.key === item.key) entry.alert.undelivered = true;
          return false;
        }
      }
    }
    return true;
  };

  /** Keep the handoff card in step with the alert; needs the plugin API. */
  const showCard = async (childId, entry, live = () => !closed, clear = false) => {
    if (!api || !live()) return;
    const receipt = clear ? null : abandoned(entry);
    const desired = receipt
      ? { kind: "ended", state: KINDS.ended, text: ABANDONED, link: receipt.link, at: receipt.confirmedAt }
      : entry.alert
      ? { kind: entry.alert.kind, state: KINDS[entry.alert.kind], text: singleLine(entry.alert.text, MAX_CARD),
        link: entry.alert.link ?? entry.link ?? null, at: entry.alert.at ?? entry.alert.since }
      : null;
    if (JSON.stringify(entry.card ?? null) === JSON.stringify(desired)) return;
    try {
      await api.agents.ref(childId).setMetadata({ [WAITING_KEY]: desired });
      entry.card = desired;
    } catch (error) { log(`delegated watch: card not updated: ${error?.message ?? error}`); }
  };

  // The signed marker precedes submission. A final thread link can also identify
  // the prompt on older bridges. Both use IDs reserved against worker updates.
  const resolvePrompt = async (turn, childId, draft) => {
    if (turn.promptId && turn.promptLink) {
      draft.link = turn.promptLink;
      return;
    }
    // An error gives the ID only. Retry until the timeline also proves the root.
    const errorId = turn.promptId ?? /Buzz prompt ([a-f0-9]{64})(?=$|[\s.,")])/.exec(turn.error ?? "")?.[1];
    turn.promptId = errorId;
    // Without a start hook, logs() reads only the bounded tail. Never scan it
    // for an arbitrary prompt when the bridge did not identify this request.
    if (turn.startedAtMs === undefined && !errorId) return;
    const items = await cli.logs(childId, signal, turn.startedAtMs).catch(() => []);
    const candidates = new Map();
    const signed = new Set();
    for (const item of items) {
      if (item?.type !== "tool_call" || item.status !== "completed" || typeof item.callId !== "string") continue;
      const parts = item.callId.split(":");
      let link = threadLink(item), id = parts[2];
      if (parts.length === 5 && parts[0] === "buzz-thread" && parts[1] === "signed" &&
          item.metadata?.title === "Buzz prompt signed") {
        link = `buzz://message?channel=${parts[2]}&id=${parts[3]}`;
        id = parts[4];
        signed.add(`${link}:${id}`);
      }
      if (LINK.test(link ?? "") && HEX64.test(id ?? "") && (!errorId || errorId === id)) {
        candidates.set(`${link}:${id}`, { link, id });
      }
    }
    if (candidates.size === 1) {
      const [{ link, id }] = candidates.values();
      // /fresh can switch roots before the turn-end hook refreshes metadata.
      draft.link = link;
      turn.promptLink = link;
      turn.promptId = id;
      if (turn.origin && state.children[childId]?.gen === draft.gen && signed.has(`${link}:${id}`)) {
        turn.captured = remember(childId, turn.origin, turn.agent ?? draft.agent, link, id);
      }
    }
  };

  // Keep the sender, destination and delivery history independent of the
  // mutable child record, including after the child is archived or removed.
  const remember = (child, parent, agent, link, prompt) => {
    if (state.origins.some((o) => o.prompt === prompt && o.agent === agent)) return true;
    if (state.origins.length >= MAX_ORIGINS) {
      // Empty can mean awaiting confirmation or already delivered. Keep
      // both attribution and deduplication through the full receipt window.
      const cutoff = nowSecs() - RETAIN_SECS;
      // Prefer keeping undelivered buttons, but once their receipt window
      // expires they cannot displace attribution for a new launch.
      const expired = o => !o.outbox.length && (o.confirmedAt ?? o.at) < cutoff;
      let free = state.origins.findIndex(o => !o.chatPending && expired(o));
      if (free === -1) free = state.origins.findIndex(expired);
      if (free === -1) {
        log("delegated watch: origin capacity exhausted, retaining queued deliveries");
        return false;
      }
      state.origins.splice(free, 1);
    }
    state.origins.push({ child, parent, agent, link, prompt, at: nowSecs(), outbox: [] });
    return true;
  };

  // A crash can leave the previous turn without an end hook. Freeze its
  // timeline interval before installing a retry, even before the first tick.
  const preserveWindow = (child, entry) => {
    const t = entry.turn;
    if (!t?.origin || t.captured || !Number.isSafeInteger(t.startedAtMs)) return;
    const end = t.endedAtMs ?? now();
    if (end <= t.startedAtMs) return;
    state.windows.push({ child, parent: t.origin, agent: t.agent ?? entry.agent, start: t.startedAtMs, end });
    state.windows = state.windows.slice(-MAX_HANDLED);
  };

  const recoverWindows = async () => {
    for (const w of state.windows.slice(0, 4)) {
      try {
        const before = await cli.logs(w.child, signal, w.start);
        const after = await cli.logs(w.child, signal, w.end);
        // Subtract exact marker IDs. An append between the two reads cannot
        // shorten the earlier window or attribute the retry to this parent.
        const later = new Set(after.map((item) => item?.callId));
        const markers = before.filter((item) => !later.has(item?.callId) &&
          item?.type === "tool_call" && item.status === "completed" && item.metadata?.title === "Buzz prompt signed" &&
          item.callId?.startsWith("buzz-thread:signed:"));
        if (markers.length === 1) {
          const [, , channel, root, prompt, extra] = markers[0].callId.split(":");
          const link = `buzz://message?channel=${channel}&id=${root}`;
          if (extra === undefined && LINK.test(link) && HEX64.test(prompt) && !remember(w.child, w.parent, w.agent, link, prompt)) continue;
        }
        state.windows = state.windows.filter((item) => item !== w);
      } catch { state.windows = [...state.windows.filter((item) => item !== w), w]; }
    }
  };

  // A parent can retry from another child. Keep one durable send per parent
  // and launch, including the attempted-send lookup after a daemon restart.
  const reconcileOrigins = (events, link) => {
    const all = state.origins;
    const outcomes = posts(events).filter((event) => event.content === ABANDONED);
    for (const origin of all) {
      if (origin.link !== link || origin.launch) continue;
      origin.checked = nowSecs();
      const launch = outcomes.map((event) => abandonedLaunch(event, origin)).find(Boolean);
      if (!launch) continue;
      const known = all.some((o) => o.parent === origin.parent && o.launch === launch);
      origin.launch = launch;
      origin.confirmedAt = nowSecs();
      if (known) continue;
      const key = `abandoned:${launch}`;
      const text = notice({ label: "Sandbox" }, { key, state: KINDS.ended,
        evidence: "Startup failed. The manager abandoned this launch before the worker started.",
        action: `Check available capacity before any retry in a new thread. ${REASSIGN}` });
      origin.outbox.push({ key, text, state: "pending", failures: 0 });
      origin.chatPending = true;
    }
  };

  const readThread = async (channel, root) => {
    const got = await exec("buzz", ["--format", "json", "messages", "thread", "--channel", channel, "--event", root,
      "--limit", String(THREAD_LIMIT)], CLI_TIMEOUT_MS, signal);
    if (got.code !== 0) throw new Error("thread read failed");
    const events = JSON.parse(got.stdout);
    if (!Array.isArray(events)) throw new Error("invalid thread output");
    return events;
  };

  /** The worker's latest turn transcript, or null when there is none. Read errors retry on the next poll. */
  const transcript = async (channel, root, agent, promptId) => {
    if (typeof promptId !== "string" || !HEX64.test(promptId)) return null;
    const got = await exec("buzz", ["--format", "json", "agents", "turn", "--channel", channel, "--thread", root, agent, "--trigger", promptId],
      CLI_TIMEOUT_MS, signal);
    if (got.code !== 0) throw new Error("turn transcript read failed");
    const latest = JSON.parse(got.stdout);
    if (latest?.status !== "completed" || !latest.turn) return null;
    const time = (value) => Date.parse(value ?? "") / 1000 || 0;
    return { started: time(latest.turn.started_at), ended: time(latest.turn.ended_at), triggers: latest.turn.triggering_event_ids, stopReason: latest.turn.stop_reason };
  };

  /**
   * Whether transcript `done` is the turn that answered the prompt the daemon
   * timed at `promptAt`, and that turn answered: it started after the prompt
   * and ended after it, so an earlier turn's transcript never speaks for this
   * one, and its stop reason is `end_turn` (not a refusal or partial result).
   */
  const forPrompt = (done, promptAt, promptId) => Boolean(done &&
    Array.isArray(done.triggers) && done.triggers.includes(promptId) && done.stopReason === "end_turn" &&
    done.started >= promptAt - CORRELATE_SECS && done.ended > promptAt);

  // The origin journal rotates. Keep the current turn's proof with its
  // child until a new turn supersedes it or the child is removed.
  const abandoned = (entry) => {
    const turn = entry.turn;
    if (!turn?.promptId || turn.promptLink !== entry.link) return null;
    if (turn.launch) return { link: turn.promptLink, confirmedAt: turn.confirmedAt };
    const receipt = state.origins.find(o => o.launch && o.prompt === turn.promptId &&
      o.agent === entry.agent && o.link === entry.link);
    if (receipt) {
      turn.launch = receipt.launch;
      turn.confirmedAt = receipt.confirmedAt;
    }
    return receipt;
  };

  /**
   * Enrolled worker pubkeys currently authorized in config.json for `owner`,
   * or `null` when provider config cannot be read (so a transient read error
   * does not drop active watches, while explicit removal stops delivery).
   */
  const enrolledWorkers = async () => {
    try {
      const entries = await providers();
      if (!entries || typeof entries !== "object") return null;
      const keys = new Set();
      for (const provider of Object.values(entries)) {
        const command = provider?.command;
        if (provider?.extends === "acp" && Array.isArray(command) &&
            command[0] === "buzz" && command[1] === "acp-bridge") {
          const key = workerKey(provider, owner);
          if (key) keys.add(key);
        }
      }
      return keys;
    } catch {
      return null;
    }
  };

  /**
   * One child: reconcile a draft of its record with Paseo and the relay,
   * commit it only if no hook changed the record meanwhile, then deliver.
   */
  const check = async (childId, entry, enrolled) => {
    // Hooks bump `gen`; a pass that sees a newer generation yields to it.
    const gen = entry.gen ?? 0;
    const live = () => !closed && state.children[childId] === entry && (entry.gen ?? 0) === gen;
    if (enrolled && !enrolled.has(entry.agent)) {
      retire(entry);
      entry.alert = null;
      await showCard(childId, entry, live, true);
      if (!live()) return;
      if (!entry.card) { preserveWindow(childId, entry); delete state.children[childId]; }
      return;
    }
    const child = await cli.inspect(childId, signal);
    if (!live()) return;
    if (!child) { preserveWindow(childId, entry); delete state.children[childId]; return; }
    if (child.archived) {
      retire(entry);
      entry.alert = null;
      await showCard(childId, entry, live, true);
      // A new turn can start while the archive clear is in flight.
      if (!live()) return;
      if (!entry.card) { preserveWindow(childId, entry); delete state.children[childId]; }
      return;
    }
    const draft = structuredClone(entry);
    if (child.title) draft.task = singleLine(child.title, 200);
    const at = nowSecs();
    const runningTurn = child.status === "running";
    const turn = draft.turn;
    const recent = !turn?.endedAt || at - turn.endedAt <= RECENT_SECS || draft.alert || draft.outbox.length;
    const due = recent || at - (readAt.get(childId) ?? -Infinity) >= SLOW_EVERY_SECS;

    // A turn the hooks saw start but not end, on an idle child, vanished,
    // unless its transcript shows it completed after the prompt.
    const vanished = turn && turn.endedAt === undefined && !runningTurn && at - turn.startedAt >= VANISH_SECS;
    if (vanished || (turn?.endedAt !== undefined && due)) await resolvePrompt(turn, childId, draft);
    if (!live()) return;
    if (vanished || turn?.outcome === "failed" || turn?.outcome === "vanished") {
      // After /fresh neither child metadata nor an unscoped link proves the
      // current root. Keep the failure visible without routing to the old one.
      draft.link = turn.promptLink;
    } else if (!draft.link) {
      draft.link = latestLink(await cli.logs(childId, signal).catch(() => []));
    }
    if (!live()) return;
    const [, channel, root] = LINK.exec(draft.link ?? "") ?? [];
    if (vanished) {
      const done = channel ? await transcript(channel, root, draft.agent, turn.promptId).catch(() => null) : null;
      if (!live()) return;
      turn.endedAt = at;
      turn.outcome = forPrompt(done, turn.startedAt, turn.promptId) ? "completed" : "vanished";
    }
    const turnKey = turn ? `turn:${turn.startedAt}` : null;
    if (turn?.outcome === "failed") lost(draft, turnKey, `Its turn failed: ${singleLine(turn.error || "no reason given", 400)}`);
    if (turn?.outcome === "vanished") lost(draft, turnKey, "Its turn ended without a result or a completion callback (the bridge or the daemon restarted while it ran).");

    // The relay part may fail on its own; evidence from Paseo above is still delivered.
    if (channel && ((!runningTurn && due) || draft.alert?.kind === "lost")) {
      let events;
      try {
        events = await readThread(channel, root);
        if (!live()) return;
        reconcileOrigins(events, draft.link);
      } catch (error) {
        log(`delegated watch: thread unavailable: ${error?.message ?? error}`);
        // A vanished turn has its own signed prompt and start time. Retry
        // that independent lookup even while thread reads are unavailable.
        if (!vanished && live() && !turn?.pendingClosure && turn?.outcome === "vanished" && draft.alert?.kind === "lost") {
          const done = await transcript(channel, root, draft.agent, turn.promptId).catch(() => null);
          if (forPrompt(done, turn.startedAt, turn.promptId)) {
            turn.outcome = "completed";
            restore(draft, "Its turn transcript shows the turn completed.");
          }
        }
      }
      if (events) readAt.set(childId, at);
      if (!abandoned(draft) && (events || turn?.pendingClosure)) {
        await reconcileThread(draft, { childId, events, channel, root, at, runningTurn, live }).catch((error) => {
          log(`delegated watch: thread not reconciled: ${error?.message ?? error}`);
        });
      }
    }
    if (!live()) return;
    Object.assign(entry, draft);
    return { entry, childId, live, at };
  };

  const deliverChild = async ({ entry, childId, live, at }) => {
    if (!live()) return;
    const reached = await deliver(entry, childId, live).catch((error) => {
      log(`delegated watch: ${error?.message ?? error}`);
      return true;
    });
    const alert = entry.alert;
    if (alert && alert.notify !== "done" && alert.notify !== "gave-up" && live()) {
      const age = at - alert.since;
      const urgent = alert.needsYou || !reached || alert.undelivered || (alert.kind === "lost" && age >= CONFIRM_SECS) ||
        (alert.kind === "question" && age >= ESCALATE_SECS);
      if (urgent) {
        const outcome = await push(entry, childId, reached);
        // A deferred push is neither sent nor failed: it is rechecked on the next pass.
        if (outcome !== "deferred") {
          alert.notifyAttempts += outcome === "done" ? 0 : 1;
          alert.notify = outcome === "done" ? "done" : alert.notifyAttempts >= MAX_ATTEMPTS ? "gave-up" : "pending";
        }
      }
    }
    await showCard(childId, entry, live);
  };

  /** Apply the thread's evidence to `draft`: manager notices, recovery, and the worker's question. */
  const reconcileThread = async (draft, { childId, events, channel, root, at, runningTurn, live }) => {
    const turn = draft.turn;
    const promptAt = turn?.startedAt ?? draft.trackedAt;
    const after = promptAt - SKEW_SECS;
    const link = (id) => `buzz://message?channel=${channel}&id=${id}`;
    // Whether the parent was already told `text` by this turn's completion callback. Paseo
    // timestamps timeline items in milliseconds, as the turn hooks timed the turn, but a
    // callback names no turn: one about an earlier turn can land late, queued behind a busy
    // parent. So all three must hold, or the parent is told (at worst twice):
    // - this turn's own output in the child's timeline, between its start and its end, shows
    //   `text` (the bridge forwards later thread posts there too, after the end);
    // - no earlier output of the child shows it, watched or not, so no earlier callback can
    //   quote it;
    // - a callback about the child since the turn's start quotes it.
    // A turn missing either time (a vanished turn, or one saved before they were kept), a
    // parent that is gone, or a read that fails or outgrows the output cap proves nothing.
    const shown = async (text) => {
      const needle = normalized(text);
      const startMs = turn?.startedAtMs, endMs = turn?.endedAtMs;
      if (needle === "" || startMs === undefined || endMs === undefined) return false;
      const has = (items) => items.some((item) => item?.type === "assistant_message" && normalized(item.text).includes(needle));
      try {
        if (!callbackTexts(await cli.logs(draft.parent, signal, startMs), childId).some((seen) => seen.includes(needle))) return false;
        // Each later read can only be longer: items appended between reads shrink the window
        // and grow the history, which can only withhold the proof.
        if (!live()) return false;
        const sinceStart = await cli.logs(childId, signal, startMs);
        if (!live()) return false;
        const sinceEnd = await cli.logs(childId, signal, endMs);
        if (!live()) return false;
        const all = await cli.logs(childId, signal, 0);
        const turnItems = sinceStart.slice(0, Math.max(0, sinceStart.length - sinceEnd.length));
        const earlier = all.slice(0, Math.max(0, all.length - sinceStart.length));
        return has(turnItems) && !has(earlier);
      } catch (error) {
        if (!error?.missing) log(`delegated watch: completion evidence not read, treated as not carried: ${error?.message ?? error}`);
        return false;
      }
    };
    const promptId = turn?.promptId;
    // Without a start hook the recorded time is the failure, possibly long after completion.
    // An exact trigger still identifies the turn when the prompt has left the thread window.
    const started = turn?.pendingClosure?.started ?? (promptId && turn?.startedAtMs === undefined
      ? posts(events).find((event) => event.id === promptId)?.created_at ?? 0
      : promptAt);
    const note = turn?.pendingClosure ?? managerNotice(events, { agent: draft.agent, promptId });
    // A busy refusal has no launch tag. Keep its evidence on this turn
    // only, without scheduling another notice or retrying the assignment.
    if (note?.text === BUSY && events.some(event => event.id === note.id && event.pubkey === draft.agent &&
        event.kind === 9 && event.content === BUSY && matchesPrompt(event, turn.promptLink, promptId))) {
      turn.busyReceipt = note.id;
    }
    if (note && !note.confirmed) {
      lost(draft, `startup:${note.id}`, `The Sandbox manager could not confirm the worker started: "${singleLine(note.text, 300)}"`);
    } else if (note && !draft.handled.includes(`ended:${note.id}`)) {
      const key = `ended:${note.id}`;
      // The bridge also completes a turn on a refusal. Require the
      // worker's successful transcript for this exact prompt before
      // treating a later session end as informational.
      let done = null;
      if (turn.outcome !== "canceled" && note.text.startsWith(SESSION_ENDED)) {
        // A failed lookup leaves this exact closure on the turn for retry,
        // even if the daemon restarts and the thread is then unavailable.
        turn.pendingClosure ??= { ...note, promptId, started };
        done = await transcript(channel, root, draft.agent, promptId);
        if (!live()) return;
      }
      delete turn.pendingClosure;
      if (forPrompt(done, started, promptId) && Math.floor(done.ended) <= note.at) {
        // This one notice also resolves a bridge timeout. Keep questions open.
        retireLost(draft);
        enqueue(draft, key, notice(draft, {
          state: "Completed (session closed)", key,
          evidence: "The worker completed this prompt before the session closed.",
          action: "None needed.",
        }));
      } else {
        const exhausted = note.text.startsWith(EXHAUSTED);
        const evidence = exhausted ? "Worker failed. Automatic retries exhausted." : note.text;
        retireLost(draft);
        if (draft.alert) retire(draft, draft.alert.key);
        draft.alert = null;
        // The bridge ends the prompt on a session-ended notice and shows it in that turn's
        // completion: then the card and escalation record it, but the parent is not told twice.
        const told = turn?.outcome === "completed" && await shown(note.text);
        raise(draft, { kind: "ended", key, text: evidence, id: note.id, at: note.at, link: link(note.id) }, told ? null : notice(draft, {
          state: KINDS.ended, key,
          evidence: exhausted ? evidence : `The Sandbox manager posted: "${singleLine(note.text, 400)}"`,
          action: endAction(note.text),
        }));
        return;
      }
    }
    if (draft.alert?.kind === "lost" && promptId) {
      if (forPrompt(await transcript(channel, root, draft.agent, promptId), started, promptId)) {
        restore(draft, "Its turn transcript shows the turn completed.");
      }
    }
    if (!events || !live() || runningTurn || draft.alert?.kind === "ended" || draft.alert?.kind === "lost") return;
    let question = openQuestion(events, { agent: draft.agent, owner, after });
    // A question already raised was not carried; only a new one is checked against the callback.
    if (question && draft.alert?.id !== question.id && !draft.handled.includes(`question:${question.id}`) &&
      await shown(question.text)) question = null;
    const current = question && !question.answered ? question : null;
    if (draft.alert?.kind === "question" && current?.id !== draft.alert.id) {
      // Answered or moved on: a notice not sent yet is withdrawn.
      retire(draft, draft.alert.key);
      draft.alert = null;
    }
    if (current && draft.alert?.id === current.id && current.needsYou) draft.alert.needsYou = true;
    if (current && !draft.alert && !draft.handled.includes(`question:${current.id}`) && at - current.quietSince >= QUIET_SECS) {
      const key = `question:${current.id}`;
      raise(draft, { kind: "question", key, text: current.text, id: current.id, at: current.at, link: link(current.id), needsYou: current.needsYou,
        // The mentions inbox already pushes a mention of the owner.
        notify: current.mentionsOwner ? "done" : "no" }, notice(draft, {
        state: KINDS.question, key,
        evidence: `It asked after its last turn ended, so no completion callback reported it:\n${current.text.split("\n").map((line) => `> ${line}`).join("\n")}`,
        action: "Answer the worker with send_agent_prompt, or ask the developer when the decision is theirs.",
      }));
    }
  };

  // A stalled optional action must not hold up the next notice pass.
  const buttons = new Map();
  let detached = false;
  const appendButton = async (origin) => {
    try {
      if (!await cli.inspect(origin.parent, signal)) {
        delete origin.chatPending;
        return;
      }
      if (closed || signal.aborted) return;
      const [, channel, root] = LINK.exec(origin.link);
      // Paseo cannot cancel an append. Hold its slot until it settles,
      // even when the next retry interval has already elapsed.
      await api.agents.ref(origin.parent).timeline.append({
        type: "plugin", kind: "buzz-worker-chat", version: 1,
        id: `worker-chat:${origin.launch}`,
        data: { channel, root, title: "Original worker chat" },
      });
      delete origin.chatPending;
      delete origin.chatRetryAt;
      delete origin.chatFailures;
    } catch {
      origin.chatFailures = Math.min((origin.chatFailures ?? 0) + 1, 5);
      origin.chatRetryAt = nowSecs() + RESEND_AFTER_SECS * 2 ** (origin.chatFailures - 1);
      log("delegated watch: could not save worker chat action, retrying");
    } finally {
      if (!detached) await save();
    }
  };
  const scheduleButtons = () => {
    if (!api || closed) return;
    for (const origin of state.origins) {
      if (buttons.size >= 4) break;
      if (!origin.chatPending || !origin.launch || origin.chatRetryAt > nowSecs() || buttons.has(origin)) continue;
      buttons.set(origin, appendButton(origin).finally(() => buttons.delete(origin)));
    }
  };

  const tick = async () => {
    if (closed) return;
    if (running) return running;
    running = (async () => {
      try {
        await ensure();
        if (unsaved && !await save()) return;
        prune();
        await recoverWindows();
        const enrolled = await enrolledWorkers();
        const checked = [];
        for (const [id, entry] of Object.entries(state.children)) {
          if (closed) return;
          try {
            const result = await check(id, entry, enrolled);
            if (result) checked.push(result);
          }
          catch (error) { log(`delegated watch: ${error?.message ?? error}`); }
        }
        // Read one older root per tick, even after /fresh or deletion.
        const prior = state.origins.filter((o) => !o.launch && o.at >= nowSecs() - RETAIN_SECS &&
          nowSecs() - (o.checked ?? -Infinity) >= SLOW_EVERY_SECS)
          .sort((a, b) => (a.checked ?? 0) - (b.checked ?? 0))[0];
        if (prior) {
          const [, channel, root] = LINK.exec(prior.link);
          prior.checked = nowSecs();
          try { reconcileOrigins(await readThread(channel, root), prior.link); }
          catch { /* Keep the origin until a later read succeeds. */ }
        }
        // Another child or the background read can confirm a prompt even
        // when its own thread read failed. Resolve all warnings before sends.
        for (const entry of Object.values(state.children)) {
          if (abandoned(entry)) retireLost(entry);
        }
        if (!await save()) return;
        for (const result of checked) {
          try { await deliverChild(result); }
          catch (error) { log(`delegated watch: ${error?.message ?? error}`); }
        }
        // Deliver every notice before waiting for optional timeline actions.
        for (const origin of state.origins) {
          if (!origin.outbox.length || origin.retryAt > nowSecs()) continue;
          try {
            if (await deliver(origin, origin.child, () => !closed)) continue;
          } catch { log("delegated watch: parent unavailable, keeping startup notice queued"); }
          // Keep the normal resend interval for the first five attempts,
          // then double up to 16 minutes. Never skip the timeline check.
          origin.retries = Math.min((origin.retries ?? 0) + 1, MAX_ATTEMPTS + 3);
          origin.retryAt = nowSecs() + RESEND_AFTER_SECS * 2 ** Math.max(0, origin.retries - MAX_ATTEMPTS + 1);
        }
        scheduleButtons();
        for (const id of readAt.keys()) if (!state.children[id]) readAt.delete(id);
        await save();
      } catch (error) {
        log(`delegated watch: ${error?.message ?? error}`);
      }
    })().finally(() => { running = null; });
    return running;
  };

  /** Hooks bump the record's generation, so a tick in flight discards its draft. */
  const turnStarted = async (agent) => {
    const entry = await track(agent);
    if (!entry) return;
    // A new prompt to the worker answers its question or acts on its alert.
    entry.gen = (entry.gen ?? 0) + 1;
    retire(entry);
    entry.alert = null;
    preserveWindow(agent.id, entry);
    entry.turn = { origin: entry.parent, agent: entry.agent, startedAt: nowSecs(), startedAtMs: now() };
    await save();
    await showCard(agent.id, entry);
  };
  const turnEnded = async (agent, outcome) => {
    const entry = await track(agent);
    if (!entry) return;
    const kind = ["completed", "failed", "canceled"].includes(outcome?.kind) ? outcome.kind : "completed";
    entry.gen = (entry.gen ?? 0) + 1;
    const open = entry.turn?.endedAt === undefined ? entry.turn : null;
    if (!open || (kind === "failed" && entry.alert?.kind === "question")) {
      // A missed start can leave an old question queued even if the previous
      // end hook was lost too. A failure supersedes that question.
      retire(entry);
      entry.alert = null;
    }
    entry.turn = { origin: open?.origin, agent: open?.agent, startedAt: open?.startedAt ?? nowSecs(),
      ...(open?.startedAtMs !== undefined && { startedAtMs: open.startedAtMs }), endedAt: nowSecs(), endedAtMs: now(), outcome: kind,
      ...(kind === "failed" && { error: singleLine(outcome.error?.message, 500) }) };
    // Capture the signed marker before a retry can replace the current turn.
    const draft = structuredClone(entry);
    await save();
    if (draft.turn.origin) await resolvePrompt(draft.turn, agent.id, draft);
    if (draft.turn.captured) {
      if (entry.turn.startedAtMs === draft.turn.startedAtMs) entry.turn.captured = true;
      await save();
    }
  };
  const forget = async (agent) => {
    await ensure();
    const entry = state.children[agent?.id];
    if (!entry) return;
    entry.gen = (entry.gen ?? 0) + 1;
    retire(entry);
    entry.alert = null;
    await save();
  };

  const guard = (work) => async (...args) => {
    try { await work(...args); } catch (error) { log(`delegated watch: ${error?.message ?? error}`); }
  };

  return {
    tick, turnStarted, turnEnded,
    // A receipt corroborates only the exact signed prompt in the original child.
    async startupReceiptLookup() {
      const { children, origins } = await ensure();
      return (child, link, prompt) => {
        const turn = children[child]?.turn;
        if ((turn?.launch || turn?.busyReceipt) && turn.promptLink === link && (prompt === undefined || turn.promptId === prompt)) return true;
        return origins.some(o => o.launch && o.confirmedAt && o.child === child && o.link === link &&
          (prompt === undefined || o.prompt === prompt));
      };
    },
    /** Resolve a delayed notice in its original parent, even after child reassignment. */
    async launchRoute(parent, launch) {
      const { origins } = await ensure();
      const origin = origins.find((o) => o.parent === parent && o.launch === launch && o.confirmedAt);
      const match = LINK.exec(origin?.link ?? "");
      return match ? { channel: match[1], root: match[2] } : null;
    },
    /** Begin the ticks, independent of any hook or app. */
    start() {
      if (started || closed) return;
      started = true;
      const loop = async () => {
        await tick();
        if (!closed) timer = setTimeout(loop, intervalMs);
      };
      timer = setTimeout(loop, 0);
    },
    attach(paseo) { if (!api && paseo?.agents) api = paseo; },
    /** Add the hooks; returns their removal. */
    register(server) {
      const hook = (name, work) => server.addHook(name, async (payload, context) => {
        if (context?.paseo) api ??= context.paseo;
        await guard(work)(payload);
      });
      const stops = [
        hook("agent.create.after", async ({ agent }) => { if (await track(agent)) await save(); }),
        hook("agent.turn.before", async ({ agent }) => turnStarted(agent)),
        hook("agent.turn.after", async ({ agent, outcome }) => turnEnded(agent, outcome)),
        // Archiving a worker is intentional. Closing is not: Paseo closes a
        // session whose prompt failed, which is exactly what this reports.
        hook("agent.archive.after", async ({ agent }) => forget(agent)),
      ];
      return () => { for (const stop of stops) stop(); };
    },
    /** Stop: abort reads, start no further side effect, and wait a bounded time. */
    async close() {
      closed = true;
      clearTimeout(timer);
      abort.abort();
      const bounded = (promise) => Promise.race([promise, new Promise((resolve) => setTimeout(resolve, CLOSE_TIMEOUT_MS).unref?.())]);
      await bounded(running);
      await bounded(Promise.allSettled(buttons.values()));
      detached = true;
      await bounded(saving);
    },
  };
}
