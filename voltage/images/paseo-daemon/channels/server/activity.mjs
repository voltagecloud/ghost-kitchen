// Channel activity for the owner's Paseo workspaces, read with the gateway's buzz CLI.
// The CLI owns signatures, membership and channel policy; this module only groups the
// messages it returns into per-thread summaries.
import { isOrderUpWorkerText } from "../shared/threads.mjs";
import { createHash, randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { realpath } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import {
  agentEvidence, evidenceEvent, humanMembers, humanPause, isMeeting, isTagged, parseControl, publicOwners, speakerAnswers, threadAgents,
} from "../shared/progress.mjs";

export const WINDOW_SECS = 24 * 60 * 60;
/** How far back a read reaches for threads that went quiet: older than the window, newer than this. */
export const HISTORY_SECS = 7 * 24 * 60 * 60;
/** Quiet threads kept per channel, newest first. */
export const MAX_OLDER = 32;
export const REFRESH_MS = 60_000;
const RUN_TIMEOUT_MS = 30_000;
const MAX_OUTPUT = 4 * 1024 * 1024;
const MAX_STDERR = 64 * 1024;
const MAX_WORKSPACES = 32;
/** People's messages read per channel: tagged events (progress, controls, approvals, board) do not count. */
const MESSAGE_LIMIT = 200;
/** Pages of `MESSAGE_LIMIT` events one channel read takes at most. */
export const MAX_PAGES = 10;
/** Events per `buzz paseo speakers` call, as in server/speakers.mjs, and new events checked per channel and refresh. */
const SPEAKER_BATCH = 8;
const MAX_CHECKS = 64;
const MAX_CHECKED = 4096;
/** Owners per `buzz paseo workspace activity` call, and how long an answer is kept. */
const OWNER_BATCH = 16;
export const PUBLIC_TTL_MS = 60_000;
const MAX_PUBLICITY = 1024;
/** How long an event the relay did not return for a speaker check waits before it is asked again. */
const MISSING_RETRY_MS = 5 * 60_000;
const ROSTER_PREVIEW = 16;

/**
 * What the Board needs to know about a thread's whole agent roster, computed
 * before the preview clips it. `rows` are `threadAgents` rows, so a private or
 * unverified one carries no name or summary and is never picked below. The
 * picked rows are the only clipped summaries a snapshot adds: one stands for
 * the Board's In progress card, one for the viewer's blocked agent, and one is
 * the newest result, only once every agent stopped. `complete` is false while
 * an agent is unchecked or the thread may hold events the read did not reach.
 */
function rosterFacts(rows, { viewer, complete }) {
  const mine = (row) => viewer !== null && row.owner === viewer;
  const newest = (list) => list.reduce((best, row) => !best || (row.at ?? 0) > (best.at ?? 0)
    || (row.at === best.at && (row.summaryId ?? "") > (best.summaryId ?? "")) ? row : best, null);
  const allStopped = rows.every((row) => row.source === "summary" && row.state === "stopped");
  // Only a row the viewer may read is a summary: private and unverified rows add no time.
  const lastSummaryAt = rows.reduce((at, row) => row.source === "summary" ? Math.max(at ?? 0, row.at) : at, null);
  const preview = rows.slice(0, ROSTER_PREVIEW);
  const viewerBlocked = (row) => mine(row) && row.state === "blocked";
  // Visible work can expire or pause, so only visible waiting covers clipped waiting.
  // Without waiting, a newer clipped working row outlives visible work and carries the latest update.
  const waiting = rows.filter((row) => row.state === "waiting");
  const active = waiting.length > 0
    ? (preview.some((row) => row.state === "waiting") ? null : newest(waiting))
    : (() => {
      const top = newest(rows.filter((row) => row.state === "working"));
      return top && !preview.some((row) => row.pubkey === top.pubkey) ? top : null;
    })();
  return {
    complete,
    viewerOwnsAgent: rows.some(mine),
    lastSummaryAt,
    allStopped,
    latest: allStopped ? newest(rows) : null,
    viewerBlocked: preview.some(viewerBlocked) ? null : newest(rows.filter(viewerBlocked)),
    active,
  };
}
const MAX_NAMES = 256;
const MAX_PEOPLE = 8;
const MAX_RECENT_REPLIES = 3;
/** Roots older than the window read per channel and refresh, and roots remembered. */
const MAX_ROOT_READS = 8;
const MAX_ROOTS = 512;
const PREVIEW = 140;
const HEX64 = /^[0-9a-f]{64}$/;
/** Thread root tag naming the workspace a bridge session started the thread in (acp_bridge/workspaces.rs). */
const WORKSPACE_TAG = "paseo-workspace";
const EVENT_ID = /^[0-9a-f]{64}$/i;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/**
 * True when an older CLI refused `--with-shared`: exit 1 and a JSON `user_error`
 * on stderr whose message names the unexpected argument. Any other failure is not a fallback.
 */
export function rejectsWithShared(result) {
  if (result?.code !== 1) return false;
  const stderr = String(result.stderr ?? "").trim();
  for (const text of [stderr, ...stderr.split("\n")]) {
    try {
      const parsed = JSON.parse(text);
      if (parsed?.error === "user_error" && typeof parsed.message === "string"
        && parsed.message.includes("unexpected argument '--with-shared' found")) return true;
    } catch { /* Not JSON; try the next line. */ }
  }
  return false;
}

/**
 * Capture bounded output and kill the entire helper process group at exit.
 * `stderr` keeps its first 64 Ki characters: the error a failed command printed.
 * An aborted `signal` stops the command like the timeout. `env` adds
 * variables to the inherited environment.
 */
export function run(command, args, timeoutMs = RUN_TIMEOUT_MS, signal = undefined, input = undefined, env = undefined, launch = spawn) {
  return new Promise((resolve) => {
    if (signal?.aborted) { resolve({ notStarted: true, code: -1, stdout: "", stderr: "" }); return; }
    let child;
    try {
      child = launch(command, args, { detached: true, stdio: [input === undefined ? "ignore" : "pipe", "pipe", "pipe"],
        ...(env ? { env: { ...process.env, ...env } } : {}) });
    } catch { resolve({ notStarted: true, code: -1, stdout: "", stderr: "" }); return; }
    let stdout = "", stderr = "", bytes = 0, failed = false;
    const kill = () => { try { process.kill(-child.pid, "SIGKILL"); } catch { /* Already gone. */ } };
    const stop = () => { failed = true; kill(); };
    const timer = setTimeout(stop, timeoutMs);
    signal?.addEventListener("abort", stop, { once: true });
    const done = () => { clearTimeout(timer); signal?.removeEventListener("abort", stop); };
    child.on("error", () => { done(); resolve({ notStarted: !child.pid, code: -1, stdout: "", stderr: "" }); });
    child.on("close", (code) => { done(); kill(); resolve({ code: failed ? -1 : code, stdout, stderr }); });
    // Resource exhaustion may return a child without pipes and emit error later.
    if (!child.pid) { done(); resolve({ notStarted: true, code: -1, stdout: "", stderr: "" }); return; }
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      bytes += Buffer.byteLength(chunk);
      if (bytes > MAX_OUTPUT) { failed = true; kill(); } else stdout += chunk;
    });
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => { if (stderr.length < MAX_STDERR) stderr += chunk.slice(0, MAX_STDERR - stderr.length); });
    if (input !== undefined) {
      child.stdin.on("error", stop);
      child.stdin.end(input);
    }
  });
}

/**
 * The thread root of a channel message by Buzz's NIP-10 rule
 * (`buzz_core::nip10`): the last marked `e` tag of each type counts, and only
 * a `reply` marker makes a message a reply. A lone `root` marker is top-level.
 */
export function threadRoot(event) {
  let root = null, reply = null;
  for (const tag of Array.isArray(event.tags) ? event.tags : []) {
    if (!Array.isArray(tag) || tag.length < 4 || tag[0] !== "e" || typeof tag[1] !== "string" || !EVENT_ID.test(tag[1])) continue;
    if (tag[3] === "root") root = tag[1];
    else if (tag[3] === "reply") reply = tag[1];
  }
  // Event ids are lowercase; a marker may spell one in uppercase.
  return reply === null ? event.id : (root ?? reply).toLowerCase();
}

/** Whether `event` carries channel `channel` as its `h` tag. */
const inChannel = (event, channel) => Array.isArray(event.tags)
  && event.tags.some((tag) => Array.isArray(tag) && tag[0] === "h" && typeof tag[1] === "string" && tag[1].toLowerCase() === channel.toLowerCase());

const preview = (content) => {
  const flat = String(content ?? "").replace(/\s+/g, " ").trim();
  return flat.length > PREVIEW ? `${flat.slice(0, PREVIEW - 1)}…` : flat;
};

/** `PROJECT_D_MAX_LEN` in buzz-sdk: the longest workspace slug. */
const MAX_SLUG_BYTES = 1024;

/**
 * The workspace slug a thread root names, by the bridge's rule
 * (`slug_of_root` in acp_bridge/workspaces.rs): exactly one non-empty
 * `paseo-workspace` tag, on a root one of the `trusted` keys signed.
 * Otherwise null: other channel members cannot choose a workspace.
 */
export function rootWorkspace(event, trusted) {
  if (!trusted.has(event.pubkey)) return null;
  const values = (Array.isArray(event.tags) ? event.tags : [])
    .filter((tag) => Array.isArray(tag) && tag[0] === WORKSPACE_TAG).map((tag) => tag[1]);
  const [value] = values;
  return values.length === 1 && typeof value === "string" && value !== "" && Buffer.byteLength(value) <= MAX_SLUG_BYTES ? value : null;
}

/**
 * Group one channel's messages into threads, newest activity first. A
 * thread's `workspace` is the workspace its root names, only when one of the
 * `trusted` keys, the owner's or the gateway's, signed that root.
 */
export function summarize(events, nameOf, trusted = new Set()) {
  const person = (pubkey) => ({ pubkey, name: nameOf(pubkey) });
  const threads = new Map();
  for (const event of events) {
    if (!event || typeof event.id !== "string" || !HEX64.test(event.id) || typeof event.pubkey !== "string") continue;
    // Summaries, controls, approvals and board events are not people's
    // messages: they change no count, preview, participant or thread time.
    if (isTagged(event)) continue;
    const root = threadRoot(event);
    const thread = threads.get(root) ?? { root, messages: 0, authors: new Set(), starter: null, rootKind: null, rootPreview: "", workspace: null, replies: [], chat: true, startedAt: null, lastReplyAt: null, lastAt: 0, lastAtIds: new Set(), lastAuthor: null, lastPreview: "" };
    thread.messages += 1;
    thread.authors.add(event.pubkey);
    thread.chat &&= event.kind === 9;
    const at = Number(event.created_at) || 0;
    const snippet = preview(event.content);
    if (event.id === root) {
      thread.starter = event.pubkey; thread.rootKind = event.kind; thread.rootPreview = snippet;
      thread.workspace = rootWorkspace(event, trusted);
      thread.startedAt = at;
    } else thread.lastReplyAt = Math.max(thread.lastReplyAt ?? 0, at);
    if (event.id !== root && snippet && !thread.replies.some((reply) => reply.id === event.id)) {
      thread.replies.push({ id: event.id, at, pubkey: event.pubkey, preview: snippet });
      thread.replies.sort((a, b) => b.at - a.at || b.id.localeCompare(a.id));
      thread.replies.length = Math.min(thread.replies.length, MAX_RECENT_REPLIES);
    }
    if (at > thread.lastAt) {
      thread.lastAt = at;
      thread.lastAtIds = new Set([event.id.toLowerCase()]);
      thread.lastAuthor = event.pubkey;
      thread.lastPreview = snippet;
    } else if (at === thread.lastAt) {
      thread.lastAtIds.add(event.id.toLowerCase());
      thread.lastAuthor = event.pubkey;
      thread.lastPreview = snippet;
    }
    threads.set(root, thread);
  }
  const people = new Set();
  const list = [...threads.values()].sort((a, b) => b.lastAt - a.lastAt).map((thread) => {
    for (const author of thread.authors) people.add(author);
    return {
      root: thread.root,
      messages: thread.messages,
      people: [...thread.authors].slice(0, MAX_PEOPLE).map(nameOf),
      // The root's author, when the root is inside the window.
      starter: thread.starter === null ? null : person(thread.starter),
      participants: [...thread.authors].slice(0, MAX_PEOPLE).map(person),
      // The thread-mode bridge loads kind 9 threads only. An unseen root counts
      // when every message of the thread in the window is kind 9.
      openable: thread.rootKind === null ? thread.chat : thread.rootKind === 9,
      lastAt: thread.lastAt,
      // Stable revision across ALL event IDs observed at `lastAt` before `recentReplies` truncation,
      // independent of older messages expiring out of the rolling 24h window.
      lastAtRevision: thread.lastAtIds.size > 0
        ? createHash("sha256").update([...thread.lastAtIds].sort().join(",")).digest("hex").slice(0, 32)
        : null,
      // When the root was posted, if it is inside the window, and when the newest reply was.
      startedAt: thread.startedAt,
      lastReplyAt: thread.lastReplyAt,
      lastAuthor: thread.lastAuthor === null ? null : nameOf(thread.lastAuthor),
      lastPreview: thread.lastPreview,
      rootPreview: thread.rootPreview,
      workspace: thread.workspace,
      // False while the root, older than the window, is unread: who signed it,
      // and so the workspace it names, is unknown.
      workspaceKnown: thread.starter !== null,
      recentReplies: thread.replies.map(({ id, at, pubkey, preview }) => ({ id, at, author: person(pubkey), preview })),
    };
  });
  return { threads: list, people: [...people].slice(0, MAX_PEOPLE).map(nameOf) };
}

// The retained message cap may split the oldest second even on an exhausted page.
function messageCoverage(messages, completeFrom) {
  return messages.length < MESSAGE_LIMIT ? completeFrom
    : Math.max(completeFrom, Math.min(...messages.map(event => Number(event.created_at))) + 1);
}

/**
 * Split one channel read, newest messages first, into `threads`, the
 * summary of the messages in the window exactly as a read of the window
 * alone gives it, and `older`, up to [`MAX_OLDER`] threads whose newest
 * message is older than the window, newest first. The read reaches back
 * [`HISTORY_SECS`] with the same message limit, and a relay returns the
 * newest messages first, so the window loses nothing to the longer reach.
 */
export function splitWindow(events, since, nameOf, trusted, viewer, completeFrom) {
  const recent = summarize(events.filter((event) => (Number(event?.created_at) || 0) >= since), nameOf, trusted);
  const older = summarize(events, nameOf, trusted).threads.filter((thread) => thread.lastAt < since).slice(0, MAX_OLDER);
  // The inbox drops old mentions and caps rows. Only certify absence
  // when the channel read covers every message since the root.
  if (viewer) {
    const mentioned = new Set();
    const messages = events.filter(event => !isTagged(event));
    for (const event of messages) {
      if (Array.isArray(event.tags) && event.tags.some(tag =>
        Array.isArray(tag) && tag[0] === "p" && typeof tag[1] === "string" && tag[1].toLowerCase() === viewer)) {
        mentioned.add(threadRoot(event));
      }
    }
    const covered = messageCoverage(messages, completeFrom);
    for (const thread of [...recent.threads, ...older]) {
      if (mentioned.has(thread.root)) thread.viewerMentioned = true;
      else if (thread.startedAt != null && thread.startedAt >= covered) thread.viewerMentioned = false;
    }
  }
  return { ...recent, older };
}

/**
 * Read one channel newest first, in pages of [`MESSAGE_LIMIT`] events, so
 * that tagged events (progress summaries, controls, approvals, board events)
 * never use up the budget of people's messages. Each next page asks for
 * events at or before the oldest second read so far (`--before` is
 * inclusive) and drops events already read by id. The read stops when the
 * relay has no more, when [`MESSAGE_LIMIT`] people's messages are read, after
 * [`MAX_PAGES`] pages, or when a page adds nothing: a second that holds more
 * events than a page. Returns the newest [`MESSAGE_LIMIT`] people's messages
 * and every tagged event read, `truncated` when a page bound stopped the
 * read before it covered the window that starts at `since`, and
 * `completeFrom`, the second from which it read every event (the controls'
 * resume limit, `pauseOf`).
 */
export async function readChannel(exec, channel, history, since, label = channel, until = null) {
  const seen = new Map();
  let people = 0, before = until, oldest = Number.POSITIVE_INFINITY, bounded = false, exhausted = false;
  for (let page = 0; ; page++) {
    if (page === MAX_PAGES) { bounded = true; break; }
    const got = await exec("buzz", ["--format", "json", "messages", "get", "--channel", channel,
      "--since", String(history), "--limit", String(MESSAGE_LIMIT), ...(before === null ? [] : ["--before", String(before)])]);
    if (got.code !== 0) throw new Error(`message read failed for ${label}`);
    const events = JSON.parse(got.stdout);
    if (!Array.isArray(events)) throw new Error(`invalid message output for ${label}`);
    let added = 0;
    for (const event of events) {
      if (!event || typeof event.id !== "string" || seen.has(event.id)) continue;
      seen.set(event.id, event);
      added += 1;
      if (!isTagged(event)) people += 1;
      oldest = Math.min(oldest, Number(event.created_at) || 0);
    }
    if (events.length < MESSAGE_LIMIT) { exhausted = true; break; }
    if (people >= MESSAGE_LIMIT) break;
    if (added === 0) { bounded = true; break; }
    before = oldest;
  }
  const all = [...seen.values()];
  const kept = all.filter((event) => !isTagged(event))
    .sort((a, b) => (Number(b.created_at) || 0) - (Number(a.created_at) || 0) || String(a.id).localeCompare(String(b.id)))
    .slice(0, MESSAGE_LIMIT);
  // `--before` is inclusive, so the oldest second read may hold more events.
  const completeFrom = exhausted ? history : oldest + 1;
  return { events: [...kept, ...all.filter(isTagged)], truncated: bounded && oldest >= since, completeFrom };
}

/** Routing decisions must start a new lookup after the action that requested them. */
export async function readWorkspaceList(owner, exec) {
  const args = ["paseo", "workspace", "list", "--owner", owner];
  const result = await exec("buzz", [...args, "--with-shared"]);
  return rejectsWithShared(result) ? exec("buzz", args) : result;
}

/** Only discovery and activity displays may share an owner's outstanding read. */
export function createWorkspaceList(owner, exec) {
  let pending;
  return () => pending ??= readWorkspaceList(owner, exec).finally(() => { pending = undefined; });
}

/**
 * Poll the owner's workspace channels and publish a snapshot to listeners.
 * A failed read keeps the last good channels and marks the snapshot stale.
 * Each channel carries its workspace's absolute `path`, under the resolved
 * home as `paseo-workspaces` registers it, so a client matches a workspace
 * by its whole directory. Every snapshot names its `viewer`, the owner's
 * key, so a client routes to the inbox only what waits on this owner.
 */
/** Events one `thread.state` read asks for; a full page is not a complete thread. */
export const THREAD_READ_LIMIT = 500;

export function createActivity({ owner, exec = run, workspaceList = createWorkspaceList(owner, exec), now = () => Date.now(), refreshMs = REFRESH_MS, log = () => {}, home = homedir() }) {
  const listeners = new Set();
  const names = new Map();
  const viewer = typeof owner === "string" && /^[0-9a-f]{64}$/i.test(owner) ? owner.toLowerCase() : null;
  // The gateway's key, once a read finds its profile.
  let gateway = null;
  const epoch = randomUUID();
  let sequence = 0;
  const mark = () => ({ epoch, sequence: ++sequence });
  let snapshot = { status: "stale", refreshedAt: null, error: "not yet refreshed", viewer, channels: [] };
  let timer = null, inflight = null, closed = false;

  // Per key, its profile name, once a read succeeded.
  const resolveNames = async (pubkeys) => {
    for (const pubkey of pubkeys) {
      if (names.has(pubkey) || !HEX64.test(pubkey)) continue;
      if (names.size >= MAX_NAMES) names.delete(names.keys().next().value);
      const read = await exec("buzz", ["--format", "json", "users", "get", "--pubkey", pubkey]);
      let profile = null;
      if (read.code === 0) {
        try {
          const [user] = JSON.parse(read.stdout);
          const name = user?.display_name || user?.name || null;
          // A profile without a name is kept; a missing profile is read again.
          if (user && typeof user === "object") profile = { name: name ? String(name).slice(0, 64) : null };
        } catch { /* Read again on the next refresh. */ }
      }
      // A failed lookup is presentation-only; the next refresh retries it.
      if (profile) names.set(pubkey, profile);
    }
  };
  const nameOf = (pubkey) => names.get(pubkey)?.name ?? `${pubkey.slice(0, 8)}…`;

  // Speaker answers by event id: whether the CLI verified a NIP-OA
  // attestation on the event, and its owner. A signed event's answer does not
  // change. An event the relay did not return is asked again after a while.
  const checked = new Map();
  const remember = (id, answer) => {
    if (checked.size >= MAX_CHECKED) checked.delete(checked.keys().next().value);
    checked.set(id, answer);
  };
  const answerOf = (id) => {
    const answer = checked.get(id);
    return answer && !answer.missing ? answer : undefined;
  };
  const check = async (channel, ids) => {
    const nowMs = now();
    const wanted = [...new Set(ids)].filter((id) => {
      const answer = checked.get(id);
      return !answer || (answer.missing && nowMs - answer.at >= MISSING_RETRY_MS);
    }).slice(0, MAX_CHECKS);
    for (let index = 0; index < wanted.length; index += SPEAKER_BATCH) {
      const batch = wanted.slice(index, index + SPEAKER_BATCH);
      const got = await exec("buzz", ["--format", "json", "paseo", "speakers", "--channel", channel, "--owner", owner,
        ...batch.flatMap((id) => ["--event", id])]);
      let rows = null;
      if (got.code === 0) {
        try { rows = JSON.parse(got.stdout); } catch { rows = null; }
      }
      // Unchecked events stay unknown, never verified, and are asked again on the next refresh.
      if (!Array.isArray(rows)) { log(`agent check failed for ${channel}`); continue; }
      const answers = speakerAnswers(rows);
      for (const id of batch) remember(id, answers.get(id) ?? { agent: false, owner: null, missing: true, at: nowMs });
    }
  };

  // Per channel and owner, whether `buzz paseo workspace activity` said public, and when.
  const publicity = new Map();
  const loadPublic = async (channel, owners) => {
    const key = (owner) => `${channel}/${owner}`;
    const due = owners.filter((owner) => {
      const known = publicity.get(key(owner));
      return !known || now() - known.at >= PUBLIC_TTL_MS;
    });
    for (let index = 0; index < due.length; index += OWNER_BATCH) {
      const batch = due.slice(index, index + OWNER_BATCH);
      // Both snapshot and direct thread reads can refresh the same owner.
      // Only the latest request may publish an answer, even on failure.
      const pending = { at: -Infinity };
      for (const owner of batch) publicity.set(key(owner), pending);
      while (publicity.size > MAX_PUBLICITY) publicity.delete(publicity.keys().next().value);
      const got = await exec("buzz", ["paseo", "workspace", "activity", "--channel", channel, ...batch.flatMap((o) => ["--owner", o])]);
      let output = null;
      if (got.code === 0) {
        try { output = JSON.parse(got.stdout); } catch { output = null; }
      }
      if (output === null) log(`workspace activity read failed for ${channel}`);
      const answers = publicOwners(output, channel, batch);
      for (const owner of batch) {
        if (publicity.get(key(owner)) !== pending) continue;
        if (answers.has(owner)) publicity.set(key(owner), { public: answers.get(owner), at: now() });
        else publicity.delete(key(owner));
      }
    }
    return (owner) => {
      const known = publicity.get(key(owner));
      return known && now() - known.at < PUBLIC_TTL_MS ? known.public : undefined;
    };
  };

  let members = null;
  /**
   * The signers that pass the human test of Decision 5 (`human_principal`)
   * in `channel`, each mapped to the human it counts as (`humanMembers`):
   * direct NIP-43 members on the channel roster, not in the bot role, whose
   * profile is not an agent's, as `buzz paseo channel-members show` classes
   * them. A live gateway counts as its owner, and the CLI classes a gateway
   * alike on every daemon, the hosted one included, so every member sees
   * the same pause. A failed read fails closed: no control counts, so no
   * thread shows paused. One member read per refresh serves every channel;
   * `read` clears it.
   */
  const readHumans = async (channel) => {
    members ??= (async () => {
      const got = await exec("buzz", ["--format", "json", "paseo", "channel-members", "show"]);
      try { return got.code === 0 ? JSON.parse(got.stdout) : null; } catch { return null; }
    })();
    let output = await members;
    if (output === null) log(`channel member read failed for ${channel}`);
    // channel-members show lists posting channels only. Guests can still
    // read the signed channel roster. Use it only for control attribution.
    if (output?.community_known === true && Array.isArray(output.channels)
      && !output.channels.some((row) => row?.channel_id?.toLowerCase?.() === channel.toLowerCase())) {
      const roster = await readRoster(channel);
      if (roster) output = { ...output, channels: [{ channel_id: channel, members: roster }] };
    }
    const humans = humanMembers(output, channel);
    const roster = Array.isArray(output?.channels) ? output.channels.find((row) => row?.channel_id === channel)?.members : null;
    const identities = new Map();
    for (const row of Array.isArray(output?.identities) ? output.identities : []) {
      if (row?.pubkey) identities.set(row.pubkey, identities.has(row.pubkey) || typeof row.class !== "string" ? null : row);
    }
    const checked = (key) => {
      if (!humans.size || !Array.isArray(roster)) return false;
      if (!roster.some((row) => row?.pubkey === key)) return true;
      const signer = identities.get(key);
      if (!signer) return false;
      if (signer.bound && signer.live) return Boolean(signer.owner && identities.get(signer.owner));
      return true;
    };
    return { humans, checked };
  };

  /**
   * Add to each of `threads` its agents by the reader rule, the pause state
   * from its human controls (read completely from `completeFrom`), and
   * whether it is a meeting. Returns how
   * many agents are not checked yet: they show once the CLI answers.
   */
  const addAgents = async (channel, events, threads, completeFrom) => {
    const covered = messageCoverage(events.filter(event => !isTagged(event)), completeFrom);
    const evidence = agentEvidence(events, channel, threadRoot);
    const wanted = threads.flatMap((thread) => [...(evidence.get(thread.root)?.values() ?? [])].map(evidenceEvent)).filter(Boolean);
    await check(channel, wanted);
    const owners = [...new Set(wanted.map(answerOf).filter((answer) => answer?.agent).map((answer) => answer.owner))];
    const isPublic = await loadPublic(channel, owners);
    const agentKeys = new Set();
    for (const agents of evidence.values()) {
      for (const [pubkey, found] of agents) if (answerOf(evidenceEvent(found) ?? "")?.agent) agentKeys.add(pubkey);
    }
    const controls = new Map();
    for (const event of events) {
      const control = parseControl(event);
      if (!control || !inChannel(event, channel) || agentKeys.has(control.pubkey)
        || event.tags.some((tag) => Array.isArray(tag) && tag[0] === "auth")) continue;
      if (!controls.has(control.root)) controls.set(control.root, []);
      controls.get(control.root).push(control);
    }
    const membership = controls.size > 0 ? await readHumans(channel) : null;
    await resolveNames(new Set([...owners, ...agentKeys]));
    const nowSecs = Math.floor(now() / 1000);
    const person = (pubkey) => ({ pubkey, name: nameOf(pubkey) });
    let pending = 0;
    for (const thread of threads) {
      const agents = evidence.get(thread.root);
      let unchecked = 0;
      for (const found of agents?.values() ?? []) if (evidenceEvent(found) && !answerOf(evidenceEvent(found))) unchecked += 1;
      pending += unchecked;
      const rows = threadAgents(agents, { checked: answerOf, isPublic, now: nowSecs });
      const shown = (row) => ({ ...row, name: nameOf(row.pubkey), owner: row.owner === null ? null : person(row.owner) });
      const facts = rosterFacts(rows, {
        viewer, complete: unchecked === 0 && thread.startedAt != null && thread.startedAt >= covered,
      });
      thread.agentFacts = {
        ...facts,
        latest: facts.latest && shown(facts.latest),
        viewerBlocked: facts.viewerBlocked && shown(facts.viewerBlocked),
        active: facts.active && shown(facts.active),
      };
      thread.agents = rows
        // Keep all verified questions in the bounded event window, even beyond the roster preview.
        .filter((row, index) => index < ROSTER_PREVIEW || row.state === "needs-you")
        .map(shown);
      thread.meeting = isMeeting(thread.agents);
      // A recent reply does not establish how far back controls were read.
      const commands = controls.get(thread.root) ?? [];
      const stop = membership && humanPause(commands, membership.humans, completeFrom);
      // Missing cooldown history matters only if treating the observed
      // events as the entire history would change the decision. This also
      // counts earlier Resumes by the same human via a bound gateway.
      const cooldownCovered = !stop || completeFrom === 0 || Boolean(humanPause(commands, membership.humans, 0));
      thread.pauseKnown = cooldownCovered && thread.startedAt != null && thread.startedAt >= completeFrom
        && commands.every((command) => membership.checked(command.pubkey));
      thread.paused = cooldownCovered && stop ? { pubkey: stop.pubkey, name: stop.name ?? nameOf(stop.pubkey) } : null;
    }
    return pending;
  };

  // Roots older than the window, read once each: who signed them and the workspace they name.
  const roots = new Map();
  // Per channel, the roots whose last read failed, with the order of that
  // failure. Each map keeps only roots its channel still lists unread, so it
  // stays within one channel read and no eviction resets a root's turn.
  const misses = new Map();
  let failures = 0;
  /**
   * Name the workspace of `threads` whose roots are older than the window.
   * Roots never read go first, then the one whose read failed longest ago, so
   * roots that keep failing cannot hold the read budget from the others. A
   * root stays unknown (`workspaceKnown: false`) until a read succeeds.
   */
  const nameOldRoots = async (channel, threads, trusted) => {
    const unread = threads.filter((thread) => thread.starter === null && !roots.has(thread.root));
    const before = misses.get(channel) ?? new Map();
    const failed = new Map(unread.filter((thread) => before.has(thread.root)).map((thread) => [thread.root, before.get(thread.root)]));
    misses.set(channel, failed);
    unread.sort((a, b) => (failed.get(a.root) ?? -1) - (failed.get(b.root) ?? -1));
    for (const thread of unread.slice(0, MAX_ROOT_READS)) {
      const got = await exec("buzz", ["--format", "json", "messages", "thread", "--channel", channel, "--event", thread.root, "--limit", "1"]);
      let event = null;
      if (got.code === 0) {
        try { event = JSON.parse(got.stdout).find((entry) => entry?.id === thread.root) ?? null; } catch { /* Read again on a later refresh. */ }
      }
      if (event && typeof event.pubkey === "string" && threadRoot(event) === thread.root && inChannel(event, channel)) {
        failed.delete(thread.root);
        if (roots.size >= MAX_ROOTS) roots.delete(roots.keys().next().value);
        roots.set(thread.root, {
          pubkey: event.pubkey, workspace: rootWorkspace(event, new Set([event.pubkey])),
          internal: isOrderUpWorkerText(event.content),
        });
      } else {
        failures += 1;
        failed.set(thread.root, failures);
      }
    }
    for (const thread of threads) {
      const known = thread.starter === null ? roots.get(thread.root) : undefined;
      if (!known) continue;
      // A reply-only window has no root preview for discovery to filter.
      if (known.internal) thread.openable = false;
      thread.workspaceKnown = true;
      if (trusted.has(known.pubkey)) thread.workspace = known.workspace;
    }
  };

  /** The keys whose thread roots may name a workspace: the owner's, and the gateway's once known. */
  const trustedKeys = async () => {
    // A failed read, or a gateway that has no profile yet, is read again on the next refresh.
    if (gateway === null) {
      const read = await exec("buzz", ["--format", "compact", "users", "get"]);
      if (read.code === 0) {
        try {
          const [user] = JSON.parse(read.stdout);
          if (typeof user?.pubkey === "string" && HEX64.test(user.pubkey)) gateway = user.pubkey;
        } catch { /* Read again on the next refresh. */ }
      }
    }
    return new Set(gateway ? [owner, gateway] : [owner]);
  };

  /**
   * Whether the owner's role in `channel` may post, from the relay-signed
   * roster `buzz channels members` reads. Unknown (undefined) on any failure,
   * so the relay stays the authority and nothing is hidden by a bad read.
   */
  const readRoster = async (channel) => {
    try {
      const got = await exec("buzz", ["--format", "json", "channels", "members", "--channel", channel]);
      if (got.code !== 0) return undefined;
      const entries = JSON.parse(got.stdout);
      return Array.isArray(entries) ? entries : undefined;
    } catch { return undefined; }
  };

  // Each open starts a new signed roster read. Never join the profile
  // lookup for mentions, which can outlive an open and caps large rosters.
  const viewerRole = async (channel) => {
    const mine = (await readRoster(channel))?.filter((entry) => entry?.pubkey === owner) ?? [];
    return mine.length === 1 && ["owner", "admin", "member", "guest", "bot"].includes(mine[0].role) ? mine[0].role : null;
  };

  const viewerCanPost = async (channel) => {
    const role = await viewerRole(channel);
    return role === null ? undefined : role !== "guest";
  };

  const read = async () => {
    members = null;
    const listed = await workspaceList();
    if (listed.code !== 0) throw new Error("workspace list failed");
    const parsed = JSON.parse(listed.stdout);
    // An older CLI prints the owned list alone.
    const workspaces = Array.isArray(parsed) ? parsed : parsed?.workspaces;
    if (!Array.isArray(workspaces) || workspaces.length > MAX_WORKSPACES) throw new Error("invalid workspace list output");
    // Channels teammates bound to a workspace, which the owner belongs to: the
    // CLI states whether the owner's role there can post, and a guest cannot.
    const sharedList = Array.isArray(parsed?.shared) ? parsed.shared.slice(0, MAX_WORKSPACES) : [];
    const shared = sharedList.filter((entry) => typeof entry?.channel === "string" && UUID.test(entry.channel)
      && typeof entry.directory === "string" && entry.directory && !entry.directory.includes("/")
      && !workspaces.some((ws) => ws?.channel === entry.channel));
    // A channel no workspace lists any more keeps no failed reads, even when a later read fails.
    for (const id of misses.keys()) if (!workspaces.some((ws) => ws?.channel === id) && !shared.some((entry) => entry.channel === id)) misses.delete(id);
    const since = Math.floor(now() / 1000) - WINDOW_SECS;
    const history = Math.floor(now() / 1000) - HISTORY_SECS;
    const root = path.join(await realpath(home), "workspaces");
    const trusted = await trustedKeys();
    const channels = [];
    for (const ws of workspaces) {
      if (typeof ws.directory !== "string" || !ws.directory || typeof ws.channel !== "string" || !UUID.test(ws.channel)) {
        throw new Error("invalid workspace list output");
      }
      const { events, truncated, completeFrom } = await readChannel(exec, ws.channel, history, since, ws.directory);
      await resolveNames(new Set(events.map((event) => event?.pubkey).filter((key) => typeof key === "string")));
      const summary = splitWindow(events, since, nameOf, trusted, viewer, completeFrom);
      // Threads in the window first: they take the root read budget before quiet ones.
      await nameOldRoots(ws.channel, [...summary.threads, ...summary.older], trusted);
      const agentsPending = await addAgents(ws.channel, events, [...summary.threads, ...summary.older], completeFrom);
      const canPost = await viewerCanPost(ws.channel);
      channels.push({
        ...(canPost === undefined ? {} : { canPost }),
        directory: ws.directory, path: path.join(root, ws.directory), channel: ws.channel,
        ...(typeof ws.slug === "string" ? { slug: ws.slug } : {}),
        name: String(ws.name ?? ws.directory), ...summary, truncated, agentsPending,
      });
    }
    for (const entry of shared) {
      const { events, truncated, completeFrom } = await readChannel(exec, entry.channel, history, since, entry.directory);
      await resolveNames(new Set(events.map((event) => event?.pubkey).filter((key) => typeof key === "string")));
      const summary = splitWindow(events, since, nameOf, trusted, viewer, completeFrom);
      await nameOldRoots(entry.channel, [...summary.threads, ...summary.older], trusted);
      const agentsPending = await addAgents(entry.channel, events, [...summary.threads, ...summary.older], completeFrom);
      // The CLI's answer for the shared channel; the roster read only fills a missing one.
      const canPost = typeof entry.can_post === "boolean" ? entry.can_post : await viewerCanPost(entry.channel);
      channels.push({
        ...(canPost === undefined ? {} : { canPost }),
        directory: entry.directory, path: path.join(root, entry.directory), channel: entry.channel,
        name: String(entry.name ?? entry.directory), ...summary, truncated, agentsPending,
      });
    }
    return channels;
  };

  const publish = (next) => {
    snapshot = next;
    for (const listener of listeners) {
      try { listener(snapshot); } catch { log("activity listener failed"); }
    }
  };

  /** One refresh at a time; a tick during a refresh joins it. */
  const refresh = () => {
    if (inflight) return inflight;
    inflight = (async () => {
      try {
        const marker = mark();
        const channels = await read();
        if (!closed) publish({ status: "live", marker, refreshedAt: now(), error: null, viewer, channels });
      } catch (error) {
        log(`activity refresh failed: ${error.message}`);
        if (!closed) publish({ ...snapshot, status: "stale", error: error.message });
      } finally {
        inflight = null;
        clearTimeout(timer); timer = null;
        // Poll only while an app is subscribed; the next subscriber restarts it.
        if (!closed && listeners.size > 0) timer = setTimeout(refresh, refreshMs);
      }
    })();
    return inflight;
  };

  /**
   * The state of one thread the snapshot does not hold, for example one quiet
   * for longer than the 7-day history: its participants, agents by the
   * reader rule, and pause, from a read of that thread alone. Returns
   * `{ available: false, reason }` when the read fails or cannot be
   * complete, never a guessed state. Concurrent reads of one thread share a
   * read.
   */
  const threadReads = new Map();
  const threadState = ({ channel, root }) => {
    const key = `${channel}/${root}`;
    if (threadReads.has(key)) return threadReads.get(key);
    const reading = (async () => {
      const marker = mark();
      const readAt = now();
      const unavailable = (reason) => ({ available: false, marker, readAt, reason });
      const got = await exec("buzz", ["--format", "json", "messages", "thread", "--channel", channel, "--event", root, "--limit", String(THREAD_READ_LIMIT)]);
      if (got.code !== 0) return unavailable("Buzz could not read this thread");
      let events;
      try { events = JSON.parse(got.stdout); } catch { return unavailable("Buzz returned an unreadable thread"); }
      if (!Array.isArray(events) || !events.some((event) => event?.id === root)) return unavailable("the thread's first message is not readable");
      // A control older than the read would be missing, so a full page is not a complete answer.
      if (events.length >= THREAD_READ_LIMIT) return unavailable(`the thread has more than ${THREAD_READ_LIMIT - 1} messages`);
      const inThread = events.filter((event) => inChannel(event, channel) && threadRoot(event) === root);
      await resolveNames(new Set(inThread.map((event) => event?.pubkey).filter((pubkey) => typeof pubkey === "string")));
      const [thread] = summarize(inThread, nameOf, await trustedKeys()).threads;
      if (!thread) return unavailable("the thread has no readable messages");
      members = null;
      await addAgents(channel, inThread, [thread], 0);
      if (!thread.pauseKnown) return unavailable("Buzz could not verify control authors");
      return { available: true, marker, readAt, thread };
    })().finally(() => threadReads.delete(key));
    threadReads.set(key, reading);
    return reading;
  };

  return {
    refresh,
    /**
     * Refresh now, after any refresh already running: that one may have
     * read the relay before a control the caller just published.
     */
    refreshSoon: () => (inflight ?? Promise.resolve()).then(() => refresh()),
    mark,
    viewerRole,
    threadState,
    current: () => snapshot,
    /** Deliver the current snapshot now and every later one until the returned cleanup runs. */
    subscribe(listener) {
      listeners.add(listener);
      listener(snapshot);
      if (!timer && !inflight) refresh();
      return () => listeners.delete(listener);
    },
    close() { closed = true; clearTimeout(timer); listeners.clear(); return inflight ?? Promise.resolve(); },
  };
}
