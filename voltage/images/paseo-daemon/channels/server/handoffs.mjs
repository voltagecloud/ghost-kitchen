import { readFile } from "node:fs/promises";
import path from "node:path";
import { PROVIDER, sessionIdOf } from "../shared/threads.mjs";
import {
  BLOCKER_KEY, HANDOFF_KIND, HANDOFF_VERSION, PULLS_KEY, THREAD_KEY,
  threadLink, latestThread, mergePulls, openMessage, reportedBlocker, reportedPulls, storedPulls, storedThread,
} from "../shared/handoffs.mjs";

/** Child agent metadata key that holds the timeline position the links were recorded through. */
const RECORDED_KEY = "buzz-channels.recorded";
/** Rows per read of the child's timeline. */
const PAGE = 50;
/** Most reads back to the recorded position after one turn. */
const PAGES = 8;
// Older sessions may predate confirmation metadata.
const HISTORY_PAGES = 32;
/** Waits between reads for the link of a session's first thread, within the 30-second hook budget. */
const FIRST_LINK_DELAYS_MS = [500, 1000, 2000, 4000, 8000, 8000];

async function readProviders() {
  const config = JSON.parse(await readFile(path.join(process.env.PASEO_HOME, "config.json"), "utf8"));
  return config.agents?.providers ?? {};
}

/** How long a read of the providers serves: every turn of every agent asks for them. */
const PROVIDERS_MS = 10_000;

/** `read`, reused for [`PROVIDERS_MS`]; a failed read is not reused. */
export function reusedProviders(read = readProviders, now = Date.now) {
  let kept = null;
  return () => {
    if (kept === null || now() - kept.at >= PROVIDERS_MS) {
      const entry = { at: now(), value: read() };
      entry.value.catch(() => { if (kept === entry) kept = null; });
      kept = entry;
    }
    return kept.value;
  };
}

/** The configured Buzz bridge provider of `agent`, or undefined. */
export async function bridgeProvider(agent, providers) {
  const entries = await providers();
  const provider = Object.hasOwn(entries, agent.provider) ? entries[agent.provider] : undefined;
  const command = provider?.command;
  return provider?.extends === "acp" && Array.isArray(command) &&
    command[0] === "buzz" && command[1] === "acp-bridge" ? provider : undefined;
}

/** Bound non-cancellable Paseo reads and discard results after shutdown or timeout. */
export function readBudget(signal) {
  const deadline = Date.now() + 10_000;
  const alive = () => { if (signal.aborted) throw new Error("the Buzz threads plugin is stopping"); };
  const timeout = new Error("Worker search incomplete. Try again.");
  let expired = false;
  const check = () => {
    alive();
    if (expired || Date.now() >= deadline) throw timeout;
  };
  const read = async (run) => {
    check();
    let timer, abort;
    const stopped = new Promise((_, reject) => {
      timer = setTimeout(() => { expired = true; reject(timeout); }, deadline - Date.now());
      abort = () => reject(new Error("the Buzz threads plugin is stopping"));
      signal.addEventListener("abort", abort, { once: true });
    });
    try {
      const value = await Promise.race([run(), stopped]);
      check();
      return value;
    } finally {
      clearTimeout(timer);
      signal.removeEventListener("abort", abort);
    }
  };
  return { check, read };
}

// Serialize import repair with the turn hooks that publish a newer route.
const records = new Map();
export const enqueueBinding = (id, write) => {
  const previous = records.get(id) ?? Promise.resolve();
  const record = previous.then(write);
  const settled = record.catch(() => {});
  records.set(id, settled);
  void settled.then(() => { if (records.get(id) === settled) records.delete(id); });
  return record;
};

const CONFIRMED_KEY = "buzz-channels.confirmed-turn";
export const IMPORT_KEY = "buzz-channels.import-position";

// Stock Paseo leaves lastUserMessageAt null when importing provider
// history. A local submission sets it, and a restart preserves it. Only an
// untouched exact-root import can recover a missing replay boundary.
export function replayRoot(agent) {
  const root = sessionIdOf(agent?.persistence);
  return agent?.provider === PROVIDER && agent.persistence?.provider === PROVIDER &&
    !agent.archivedAt && !agent.activeTurn && agent.status !== "running" &&
    agent.lastUserMessageAt === null && /^[0-9a-f]{64}$/.test(root) ? root : null;
}

/** Resolve a live bridge before navigation. /fresh can leave the list and
 * recorded metadata one turn behind until the running turn completes. */
export function liveBinding(paseo, id, options = {}) {
  return readBinding(paseo.agents.ref(id).timeline, id, undefined, undefined, options);
}

class UnconfirmedBinding extends Error {}

function signedRoute(item) {
  if (item?.type !== "tool_call" || item.status !== "completed" ||
      item.metadata?.title !== "Buzz prompt signed") return null;
  const match = /^buzz-thread:signed:([0-9a-f-]{36}):([0-9a-f]{64}):[0-9a-f]{64}$/.exec(item.callId);
  if (!match) throw new UnconfirmedBinding("Worker binding unavailable. Try again.");
  return `buzz://message?channel=${match[1]}&id=${match[2]}`;
}

async function readBinding(timeline, id, completedTurn, captured, options = {}) {
  const { read = (run) => run(), observed, ordinaryRoot } = options;
  const fetch = (request) => read(() => timeline.refetch(request));
  const { abandoned } = options;
  const tail = captured ?? await fetch({ direction: "tail", limit: PAGE });
  const current = tail.agent;
  const unavailable = () => { throw new UnconfirmedBinding("Worker binding unavailable. Try again."); };
  if (tail.error) throw new Error("Worker history unavailable. Try again.");
  if (current?.id !== id || current.archivedAt) unavailable();
  const active = current.activeTurn?.turnId;
  if (completedTurn && active) unavailable();
  const turn = active ?? completedTurn;
  const imported = current.metadata?.[IMPORT_KEY];
  const recorded = current.metadata?.[THREAD_KEY];
  const exact = sessionIdOf(current.persistence);
  const boundary = current.provider === PROVIDER && current.persistence?.provider === PROVIDER &&
    tail.epoch && imported?.epoch === tail.epoch && Number.isInteger(imported.seq) &&
    imported.seq <= tail.endCursor?.seq && imported.link === recorded && storedThread(current)?.endsWith(`&id=${exact}`)
    ? imported.seq : undefined;
  const replay = replayRoot(current);
  // A busy turn or subsequent peer updates can bury the link. A new
  // submission invalidates this proof even if its /fresh failed silently.
  const proof = current.metadata?.[CONFIRMED_KEY];
  const prior = proof?.epoch && proof.epoch === tail.epoch && proof.link === storedThread(current);
  const confirmed = prior && proof.promptAt && proof.promptAt === current.lastUserMessageAt &&
    (active ? active === proof.turnId : current.status !== "running");
  const maxPages = active || confirmed ? PAGES : HISTORY_PAGES;
  let signedTurn, receipt, needsLink = false;
  let page = tail, signed, activeSigned = false, threadReply = false;
  for (let n = captured?.pages ?? 1; ; n++) {
    if (page.error) throw new Error("Worker history unavailable. Try again.");
    if (page.reset || page.epoch !== tail.epoch) unavailable();
    if (!page.entries.length && (page !== tail || page.hasOlder || page.endCursor?.seq > 0)) {
      throw new Error("Worker history unavailable. Try again.");
    }
    // A historical post can literally start with /fresh. Never interpret
    // replayed messages as commands, including when the first write failed.
    const entries = boundary === undefined ? page.entries : page.entries.filter((row) => !(row.seqEnd <= boundary));
    const reachedReplay = entries.length !== page.entries.length || (boundary !== undefined && boundary === tail.endCursor?.seq);
    if (page === tail && replay && (!imported || boundary !== undefined) && (!recorded || storedThread(current)?.endsWith(`&id=${replay}`)) &&
        !entries.some((row) => row.turnId || threadLink(row.item))) {
      if (entries.length && (!tail.epoch || !Number.isInteger(tail.endCursor?.seq))) unavailable();
      return { current, recorded, position: !imported && entries.length ? { epoch: tail.epoch, seq: tail.endCursor.seq } : null };
    }
    // A signed prompt identifies the active root before submission. It
    // can corroborate a previous link, never prove delivery on its own.
    for (const { turnId, item } of [...entries].reverse()) {
      if (threadLink(item)) break;
      // A failed switch can end without a new link. Never resurrect the
      // preceding route, including on an idle session or plain-text retry.
      if ((turnId || item?.clientMessageId) && item?.type === "user_message" && /^\s*\/fresh(?:\s|$)/.test(item.text)) {
        if (!signed || !turnId || turnId !== signedTurn) unavailable();
        needsLink = true;
      }
      // Most thread replies do not emit signed markers. A local reply
      // after a confirmed link stays on it unless a switch intervenes.
      if (turn && turnId === turn && current.provider === PROVIDER &&
          item?.type === "user_message" && typeof item.text === "string" && item.text.trim()) threadReply = true;
      const url = signedRoute(item);
      if (!url) continue;
      observed?.(url);
      // A crash can leave an idle worker with no link row. The manager's
      // receipt proves delivery of that signed prompt, even after restart.
      // Never look past a newer signature, link or unresolved switch.
      if (!signed && !active && current.status !== "running" && current.provider !== PROVIDER &&
          abandoned?.(id, url, item.callId.split(":").at(-1))) {
        receipt = url;
        break;
      }
      if (signed && signed !== url) unavailable();
      signed = url;
      signedTurn = turnId;
      activeSigned ||= !!turn && turnId === turn;
    }
    let pending;
    const link = receipt ?? latestThread(entries);
    if (link) {
      observed?.(link);
      if (signed && signed !== link) unavailable();
      if (active && !activeSigned && !threadReply && latestThread(entries.filter((row) => row.turnId === active)) !== link) unavailable();
    } else if ((confirmed || (activeSigned && signed === recorded && prior) ||
        (threadReply && (prior || boundary !== undefined))) && (n === maxPages || !page.hasOlder || reachedReplay)) {
      // A same-turn signature can corroborate an independently confirmed
      // root, even if the link itself is outside the bounded scan.
      if (signed && signed !== recorded) unavailable();
      if (needsLink && !prior && boundary === undefined) unavailable();
    } else if (!page.hasOlder || reachedReplay) {
      // A child card can follow its first pending submission after a
      // roster check. A signed prompt alone never binds a relay root.
      if (needsLink) unavailable();
      // Pre-upgrade imports can have no link row. Ordinary joins can
      // reuse an exact handle once the full local history has ruled out
      // a switch. Never use the handle to override contrary evidence.
      const exactJoin = ordinaryRoot && ordinaryRoot === exact && current.provider === PROVIDER &&
        current.persistence?.provider === PROVIDER && !page.hasOlder;
      if (activeSigned && active && !recorded && current.provider !== PROVIDER && !page.hasOlder) {
        pending = signed;
      } else if (signed || (active && !exactJoin && recorded !== undefined && !(threadReply && reachedReplay))) unavailable();
    } else {
      if (!page.startCursor || !tail.epoch || n >= maxPages) unavailable();
      page = await fetch({ direction: "before", cursor: page.startCursor, limit: PAGE });
      continue;
    }
    const verifiedTurn = Boolean(turn && (activeSigned || threadReply ||
      (link && latestThread(entries.filter((row) => row.turnId === turn)) === link)));
    if (!completedTurn && page === tail) return { current, recorded: link ?? recorded, verifiedTurn, epoch: tail.epoch, pending };
    // A new turn may have started while the older pages were loading.
    const confirm = await fetch({ direction: "tail", limit: PAGE });
    for (const row of confirm.entries ?? []) {
      const route = threadLink(row.item) ?? signedRoute(row.item);
      if (route) observed?.(route);
    }
    if (confirm.error) throw new Error("Worker history unavailable. Try again.");
    if (confirm.reset || confirm.epoch !== tail.epoch ||
        (pending && (!tail.endCursor || confirm.endCursor?.seq !== tail.endCursor.seq)) ||
        (confirm.endCursor?.seq > tail.endCursor?.seq &&
          (!confirm.entries.length || confirm.entries[0].seqStart > tail.endCursor.seq + 1)) ||
        confirm.agent?.id !== id || confirm.agent.archivedAt ||
        confirm.agent.activeTurn?.turnId !== active ||
        confirm.agent.lastUserMessageAt !== current.lastUserMessageAt ||
        confirm.agent.metadata?.[THREAD_KEY] !== recorded ||
        (confirm.endCursor?.seq ?? -1) < (tail.endCursor?.seq ?? -1) ||
        confirm.entries.some(({ seqEnd, item }) => seqEnd > tail.endCursor?.seq &&
          (item?.type === "user_message" || item?.metadata?.title === "Buzz prompt signed")) ||
        (latestThread(confirm.entries) ?? link) !== link) unavailable();
    return { current: confirm.agent, recorded: link ?? recorded, verifiedTurn, epoch: tail.epoch, pending };
  }
}

/**
 * Record on `child` the newest thread link and pull requests in the rows its
 * timeline gained since the last record, up to [`PAGES`] reads back, and the
 * blocker its latest turn reported, in one write with the new position.
 */
async function recordLinks(child, id, turnId, signal, retry = true, budget = readBudget(signal)) {
  if (signal.aborted) return;
  const read = async (options) => {
    const page = await budget.read(() => child.timeline.refetch(options));
    if (!page.error && !page.entries.length && (options.direction === "before" || page.hasOlder || page.endCursor?.seq > 0)) {
      throw new Error("Worker history incomplete. Try again.");
    }
    if (page.error) throw new Error(`could not read delegated agent ${id}: ${page.error}`);
    return page;
  };
  const tail = await read({ direction: "tail", limit: PAGE });
  if (!tail.endCursor) return;
  const recorded = tail.agent?.metadata ?? {};
  const mark = recorded[RECORDED_KEY];
  const since = mark?.epoch === tail.epoch && Number.isInteger(mark.seq) ? mark.seq : -1;
  const rows = [...tail.entries];
  let page = tail, pages = 1;
  for (let n = 1; n < PAGES && page.hasOlder && page.startCursor && (rows[0]?.seqStart ?? 0) > since; n++) {
    page = await read({ direction: "before", cursor: page.startCursor, limit: PAGE });
    // The timeline was replaced while reading; the next turn records again.
    if (signal.aborted || page.epoch !== tail.epoch || page.reset) return;
    pages++;
    rows.unshift(...page.entries);
  }
  // A message the running turn may still extend is read again next time.
  const open = openMessage(rows, tail.agent);
  const through = open ? open.seqStart - 1 : tail.endCursor.seq;
  const fresh = rows.filter((entry) => entry !== open && !(entry.seqEnd <= since));
  const thread = latestThread(fresh);
  const pulls = mergePulls(reportedPulls(fresh), storedPulls({ metadata: recorded }));
  const blocker = reportedBlocker(tail.entries, tail.agent);
  const patch = { [RECORDED_KEY]: { epoch: tail.epoch, seq: Math.max(since, through) } };
  // A short reply can end before the first probe. Verify the completed
  // turn's own prompt or link, ignoring any later submission.
  if (turnId && tail.epoch && tail.agent?.lastUserMessageAt && !tail.agent.activeTurn &&
      rows.findLast((entry) => entry.turnId)?.turnId === turnId) {
    // Reuse this snapshot. Peer rows can arrive while the older page is
    // being read, without changing the submission we need to verify.
    const captured = { ...tail, entries: rows, pages, startCursor: page.startCursor, hasOlder: page.hasOlder };
    let live;
    try {
      live = await readBinding(child.timeline, id, turnId, captured, budget);
    } catch (error) {
      if (!(error instanceof UnconfirmedBinding)) {
        if (!retry || signal.aborted) throw error;
        return recordLinks(child, id, turnId, signal, false, budget);
      }
    }
    if (!live && thread) return; // A stale read must not publish its route.
    const link = thread ?? storedThread(tail.agent);
    if (link && live?.verifiedTurn && live.recorded === link && live.epoch === tail.epoch &&
        live.current.lastUserMessageAt === tail.agent.lastUserMessageAt) {
      patch[CONFIRMED_KEY] = { epoch: tail.epoch, turnId, promptAt: tail.agent.lastUserMessageAt, link };
    }
  }
  if (thread && recorded[THREAD_KEY] !== thread) patch[THREAD_KEY] = thread;
  if (pulls.length > 0 && JSON.stringify(pulls) !== JSON.stringify(recorded[PULLS_KEY])) patch[PULLS_KEY] = pulls;
  // `null` removes the key once a later turn no longer reports a blocker.
  if ((recorded[BLOCKER_KEY] ?? null) !== blocker) patch[BLOCKER_KEY] = blocker;
  if (signal.aborted) return;
  try {
    await child.setMetadata(patch);
  } catch (error) {
    // An idle worker may never have another turn. Recompute once so a
    // newer submission or timeline replacement cannot inherit this patch.
    if (!turnId || tail.agent?.activeTurn || signal.aborted || !retry) throw error;
    await recordLinks(child, id, turnId, signal, false, budget);
  }
}

/**
 * Record the active turn’s thread as soon as the bridge
 * reports it, instead of after the first turn, which can run for hours. Reads
 * the tail with backoff until the hook's `signal` aborts; the turn's end
 * records the link in any case.
 */
async function recordFirstLink(child, signal, enqueue, turnId, previous, verify, delays = FIRST_LINK_DELAYS_MS) {
  for (const delay of delays) {
    // A signal that aborted during the last read fires no event for the next wait.
    if (signal.aborted) return;
    await new Promise((resolve) => {
      const done = () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", done);
        resolve();
      };
      const timer = setTimeout(done, delay);
      signal.addEventListener("abort", done, { once: true });
    });
    if (signal.aborted) return;
    const page = await readBudget(signal).read(() => child.timeline.refetch({ direction: "tail", limit: PAGE }));
    if (page.error) return;
    if (page.reset || page.agent?.activeTurn?.turnId !== turnId) continue;
    let thread = latestThread(page.entries.filter((entry) => entry.turnId === turnId));
    // An ordinary follow-up may have a signed prompt but no new link.
    // Reuse the same route validation as an interactive open.
    if (!thread && previous) {
      const live = await verify().catch(() => null);
      if (live?.verifiedTurn && live.current.activeTurn?.turnId === turnId &&
          live.current.lastUserMessageAt === page.agent.lastUserMessageAt) thread = live.recorded;
    }
    if (!thread) continue;
    // A record that landed meanwhile, from the turn's end, is at least as new.
    // Once the hook has ended, the turn's end records the link instead.
    await enqueue(async () => {
      if (signal.aborted) return;
      const current = await readBudget(signal).read(() => child.timeline.refetch({ direction: "tail", limit: 1 }));
      if (current.error || signal.aborted || current.reset || current.epoch !== page.epoch ||
          current.agent?.activeTurn?.turnId !== turnId ||
          current.agent.lastUserMessageAt !== page.agent.lastUserMessageAt ||
          storedThread(current.agent) !== previous) return;
      const patch = { [THREAD_KEY]: thread };
      if (page.epoch && current.agent.lastUserMessageAt) {
        patch[CONFIRMED_KEY] = { epoch: page.epoch, turnId, promptAt: current.agent.lastUserMessageAt, link: thread };
      }
      await child.setMetadata(patch);
    });
    return;
  }
}

/**
 * The daemon creates one durable card on the parent of a new delegated Buzz
 * bridge agent. After each turn of every Buzz bridge agent, it records the
 * newest confirmed thread link, the newest pull request links the agent
 * reported, and the blocker its turn reported. A session with no thread
 * recorded gets its first link while that turn still runs.
 */
export function registerHandoffs(server, providers = reusedProviders(), firstLinkDelays = FIRST_LINK_DELAYS_MS) {
  const lifetime = new AbortController();
  const stopCreate = server.addHook("agent.create.after", async ({ agent }, { paseo }) => {
    if (!agent.parentAgentId) return;
    const provider = await bridgeProvider(agent, providers);
    if (!provider) return;
    const parent = paseo.agents.ref(agent.parentAgentId);
    // A delegated child on another host can carry a parent ID that is not local.
    const { agent: snapshot } = await parent.refresh() ?? {};
    if (lifetime.signal.aborted || snapshot?.id !== agent.parentAgentId || typeof parent.timeline.append !== "function") return;
    await parent.timeline.append({
      type: "plugin",
      id: `buzz-handoff:${agent.id}`,
      kind: HANDOFF_KIND,
      version: HANDOFF_VERSION,
      data: {
        childId: agent.id,
        label: (typeof provider.label === "string" && provider.label.trim() ? provider.label.trim() : agent.provider).slice(0, 120),
        title: (agent.title ?? "").slice(0, 200),
      },
    });
  });
  // The card finds these links here once long turns have pushed them out of
  // the timeline rows it reads. Each record reads the rows added since the
  // last one, so a failed or skipped record is caught up by the next turn.
  const stopTurn = server.addHook("agent.turn.after", async ({ agent, turnId }, { paseo }) => {
    if (agent.provider !== PROVIDER && !await bridgeProvider(agent, providers)) return;
    try {
      await enqueueBinding(agent.id, () => recordLinks(paseo.agents.ref(agent.id), agent.id, turnId, lifetime.signal));
    } catch (error) {
      if (!lifetime.signal.aborted) throw error;
    }
  });
  const stopStart = server.addHook("agent.turn.before", async ({ agent, turnId }, { paseo, signal }) => {
    if (!turnId || (agent.provider !== PROVIDER && !await bridgeProvider(agent, providers))) return;
    const active = AbortSignal.any([signal, lifetime.signal]);
    try {
      await recordFirstLink(paseo.agents.ref(agent.id), active, (write) => enqueueBinding(agent.id, write),
        turnId, storedThread(agent), () => liveBinding(paseo, agent.id, readBudget(active)), firstLinkDelays);
    } catch (error) {
      if (!active.aborted) throw error;
    }
  });
  return () => {
    lifetime.abort();
    stopCreate();
    stopTurn();
    stopStart();
  };
}

/** The worker key of an owned, single-agent bridge provider, or null; a `--threads` bridge names no agent. */
export function workerKey(provider, owner) {
  const command = provider?.command ?? [];
  const at = command.indexOf("--agent"), by = command.indexOf("--owner");
  const agent = at > 0 ? command[at + 1] : null;
  return /^[0-9a-f]{64}$/.test(agent ?? "") && by > 0 && command[by + 1] === owner ? agent : null;
}
