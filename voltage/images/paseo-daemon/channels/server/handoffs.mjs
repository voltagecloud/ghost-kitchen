import { readFile } from "node:fs/promises";
import path from "node:path";
import {
  BLOCKER_KEY, HANDOFF_KIND, HANDOFF_VERSION, PULLS_KEY, THREAD_KEY,
  latestThread, mergePulls, openMessage, reportedBlocker, reportedPulls, storedPulls, storedThread,
} from "../shared/handoffs.mjs";

/** Child agent metadata key that holds the timeline position the links were recorded through. */
const RECORDED_KEY = "buzz-channels.recorded";
/** Rows per read of the child's timeline. */
const PAGE = 50;
/** Most reads back to the recorded position after one turn. */
const PAGES = 8;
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

/**
 * Record on `child` the newest thread link and pull requests in the rows its
 * timeline gained since the last record, up to [`PAGES`] reads back, and the
 * blocker its latest turn reported, in one write with the new position.
 */
async function recordLinks(child, id) {
  const read = async (options) => {
    const page = await child.timeline.refetch(options);
    if (page.error) throw new Error(`could not read delegated agent ${id}: ${page.error}`);
    return page;
  };
  const tail = await read({ direction: "tail", limit: PAGE });
  if (!tail.endCursor) return;
  const recorded = tail.agent?.metadata ?? {};
  const mark = recorded[RECORDED_KEY];
  const since = mark?.epoch === tail.epoch && Number.isInteger(mark.seq) ? mark.seq : -1;
  const rows = [...tail.entries];
  let page = tail;
  for (let n = 1; n < PAGES && page.hasOlder && page.startCursor && (rows[0]?.seqStart ?? 0) > since; n++) {
    page = await read({ direction: "before", cursor: page.startCursor, limit: PAGE });
    // The timeline was replaced while reading; the next turn records again.
    if (page.epoch !== tail.epoch || page.reset) return;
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
  if (thread && recorded[THREAD_KEY] !== thread) patch[THREAD_KEY] = thread;
  if (pulls.length > 0 && JSON.stringify(pulls) !== JSON.stringify(recorded[PULLS_KEY])) patch[PULLS_KEY] = pulls;
  // `null` removes the key once a later turn no longer reports a blocker.
  if ((recorded[BLOCKER_KEY] ?? null) !== blocker) patch[BLOCKER_KEY] = blocker;
  await child.setMetadata(patch);
}

/**
 * Record the thread of a session that has none recorded as soon as the bridge
 * reports it, instead of after the first turn, which can run for hours. Reads
 * the tail with backoff until the hook's `signal` aborts; the turn's end
 * records the link in any case.
 */
async function recordFirstLink(child, signal, enqueue, delays = FIRST_LINK_DELAYS_MS) {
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
    const page = await child.timeline.refetch({ direction: "tail", limit: PAGE });
    if (page.error) return;
    const thread = latestThread(page.entries);
    if (!thread) continue;
    // A record that landed meanwhile, from the turn's end, is at least as new.
    // Once the hook has ended, the turn's end records the link instead.
    await enqueue(async () => {
      if (signal.aborted) return;
      const current = await child.timeline.refetch({ direction: "tail", limit: 1 });
      if (!current.error && !signal.aborted && !storedThread(current.agent)) await child.setMetadata({ [THREAD_KEY]: thread });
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
  const stopCreate = server.addHook("agent.create.after", async ({ agent }, { paseo }) => {
    if (!agent.parentAgentId) return;
    const provider = await bridgeProvider(agent, providers);
    if (!provider) return;
    const parent = paseo.agents.ref(agent.parentAgentId);
    // A delegated child on another host can carry a parent ID that is not local.
    const { agent: snapshot } = await parent.refresh() ?? {};
    if (snapshot?.id !== agent.parentAgentId || typeof parent.timeline.append !== "function") return;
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
  // Records of one child run one at a time and re-read its metadata.
  const records = new Map();
  const enqueue = (id, write) => {
    const previous = records.get(id) ?? Promise.resolve();
    const record = previous.then(write);
    const settled = record.catch(() => {});
    records.set(id, settled);
    void settled.then(() => { if (records.get(id) === settled) records.delete(id); });
    return record;
  };
  const stopTurn = server.addHook("agent.turn.after", async ({ agent }, { paseo }) => {
    if (!await bridgeProvider(agent, providers)) return;
    return enqueue(agent.id, () => recordLinks(paseo.agents.ref(agent.id), agent.id));
  });
  const stopStart = server.addHook("agent.turn.before", async ({ agent }, { paseo, signal }) => {
    if (storedThread(agent) || !await bridgeProvider(agent, providers)) return;
    await recordFirstLink(paseo.agents.ref(agent.id), signal, (write) => enqueue(agent.id, write), firstLinkDelays);
  });
  return () => {
    stopCreate();
    stopTurn();
    stopStart();
  };
}
