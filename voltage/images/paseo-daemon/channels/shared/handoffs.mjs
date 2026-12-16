export const HANDOFF_KIND = "buzz-handoff";
export const HANDOFF_VERSION = 1;
/** Child agent metadata key that keeps the newest confirmed Buzz thread link. */
export const THREAD_KEY = "buzz-channels.thread";
/** Child agent metadata key that keeps the newest pull request links the child reported. */
export const PULLS_KEY = "buzz-channels.pulls";
/** Most pull request links a card shows and the daemon records. */
export const MAX_PULLS = 3;
/** Child agent metadata key that keeps the blocker the latest finished turn reported, or null. */
export const BLOCKER_KEY = "buzz-channels.blocker";
/**
 * Child agent metadata key that holds what the daemon's delegated watch
 * (server/delegated-watch.mjs) last observed and nobody resolved yet:
 * `{kind, state, text, link, at}` with `kind` `question`, `lost` or `ended`,
 * or null.
 */
export const WAITING_KEY = "buzz-channels.waiting";

const threadPattern = /^buzz:\/\/message\?channel=[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}&id=([0-9a-f]{64})$/;
// The bridge names its links `buzz-thread:<root>`, and the link that ends a turn
// `buzz-thread:<root>:<prompt>`. It drops every agent tool call under this prefix.
const threadCallPattern = /^buzz-thread:([0-9a-f]{64})(?::[0-9a-f]{64})?$/;
const pullPattern = /https:\/\/github\.com\/[a-zA-Z0-9_.-]+\/[a-zA-Z0-9_.-]+\/pull\/[1-9][0-9]*(?=$|[\s)\]>,.#/?])/g;
const pullUrl = /^https:\/\/github\.com\/[a-zA-Z0-9_.-]+\/[a-zA-Z0-9_.-]+\/pull\/[1-9][0-9]*$/;
const MAX_TEXT = 4000;
const BLOCKED = /^(?:\*\*)?blocked(?:\*\*)?\s*:/i;
const singleLine = (text) => text.trim().split("\n", 1)[0].slice(0, 240);

/** The thread link of a bridge-reported timeline item, or null. */
export function threadLink(item) {
  if (item?.type !== "tool_call" || item.metadata?.title !== "Buzz thread" ||
      item.status !== "completed" || item.detail?.type !== "unknown") return null;
  const url = item.detail.output?.url;
  const link = typeof url === "string" ? threadPattern.exec(url) : null;
  const call = typeof item.callId === "string" ? threadCallPattern.exec(item.callId) : null;
  return link && call && call[1] === link[1] ? url : null;
}

/** The newest bridge-reported thread link in timeline `entries` (oldest first), or null. */
export function latestThread(entries) {
  for (let index = entries.length - 1; index >= 0; index--) {
    const url = threadLink(entries[index].item);
    if (url) return url;
  }
  return null;
}

/** The thread link the daemon recorded on the child agent, or null. */
export function storedThread(agent) {
  const url = agent?.metadata?.[THREAD_KEY];
  return typeof url === "string" && threadPattern.test(url) ? url : null;
}

/** Pull request links the child reported in timeline `entries` (oldest first), newest message first. */
export function reportedPulls(entries, agent) {
  const pulls = new Set();
  const open = openMessage(entries, agent);
  for (let index = entries.length - 1; index >= 0 && pulls.size < MAX_PULLS; index--) {
    const entry = entries[index];
    const { item } = entry;
    if (item.type !== "assistant_message" || typeof item.text !== "string") continue;
    const text = item.text.slice(0, MAX_TEXT);
    for (const match of text.matchAll(pullPattern)) {
      const end = match.index + match[0].length;
      // A link cut at the read limit, or at the end of a message still being
      // written, may be the start of another pull request's number.
      const cut = end === MAX_TEXT && item.text.length > MAX_TEXT && !/[\s)\]>,.#/?]/.test(item.text[MAX_TEXT]);
      if (!cut && !(entry === open && end === text.length) && pulls.size < MAX_PULLS) pulls.add(match[0]);
    }
  }
  return [...pulls];
}

/** The newest row of `entries` when it is an assistant message the running turn may still extend. */
export function openMessage(entries, agent) {
  const last = entries.at(-1);
  return agent?.activeTurn && last?.item.type === "assistant_message" &&
    (!last.turnId || last.turnId === agent.activeTurn.turnId) ? last : null;
}

/** The pull request links the daemon recorded on the child agent. */
export function storedPulls(agent) {
  const pulls = agent?.metadata?.[PULLS_KEY];
  return Array.isArray(pulls)
    ? pulls.filter((url) => typeof url === "string" && pullUrl.test(url)).slice(0, MAX_PULLS)
    : [];
}

/** Links from `lists`, in order and without repeats, up to [`MAX_PULLS`]. */
export function mergePulls(...lists) {
  return [...new Set(lists.flat())].slice(0, MAX_PULLS);
}

/** The turn `entries` (oldest first) belong to last: the running turn, else the newest one read. */
function latestTurnId(entries, agent) {
  if (agent?.activeTurn?.turnId) return agent.activeTurn.turnId;
  for (let index = entries.length - 1; index >= 0; index--) if (entries[index].turnId) return entries[index].turnId;
  return undefined;
}

/**
 * The newest message of the latest turn in `entries` (oldest first) when it
 * reports a blocker, as `Blocked: …` or `**Blocked**: …`; otherwise null.
 */
export function reportedBlocker(entries, agent) {
  const latestTurn = latestTurnId(entries, agent);
  for (let index = entries.length - 1; index >= 0; index--) {
    const { item, turnId } = entries[index];
    if ((latestTurn && turnId !== latestTurn) || item.type !== "assistant_message" || typeof item.text !== "string") continue;
    const summary = singleLine(item.text.slice(0, MAX_TEXT));
    if (summary) return BLOCKED.test(summary) ? summary : null;
  }
  return null;
}

/** Card status and detail prefix of each kind the delegated watch records. */
const WATCHED = { question: ["Waiting on an answer", "Asks: "], lost: ["Lost contact", ""], ended: ["Ended", ""] };

/** What the daemon's delegated watch recorded on the child agent, or null. */
export function storedWaiting(agent) {
  const waiting = agent?.metadata?.[WAITING_KEY];
  // Records before `kind` were questions.
  const kind = waiting?.kind ?? "question";
  return waiting && Object.hasOwn(WATCHED, kind) && typeof waiting.text === "string"
    ? { status: WATCHED[kind][0], detail: `${WATCHED[kind][1]}${singleLine(waiting.text)}` }
    : null;
}

// A signed prompt precedes submission. Only reserved markers emitted by the
// bridge for that prompt establish pickup and a successful remote turn.
function workerStatus(rows, latestTurn, running) {
  if (!latestTurn) return null;
  const current = rows.filter(({ turnId }) => turnId === latestTurn);
  const signed = current.find(({ item }) => item.type === "tool_call" && item.status === "completed" &&
    item.metadata?.title === "Buzz prompt signed" && /^buzz-thread:signed:[0-9a-f-]{36}:[0-9a-f]{64}:[0-9a-f]{64}$/.test(item.callId));
  // The opening marker can leave the bounded timeline. The closing thread
  // link also includes the prompt ID, even if the bridge ended in an error.
  const closing = current.find(({ item }) => threadLink(item) && item.callId.split(":").length === 3);
  const prompt = (signed ?? closing)?.item.callId.split(":").at(-1);
  if (!prompt) return null;
  const marker = (phase) => current.findIndex(({ item }) => item.type === "tool_call" &&
    item.status === "completed" && item.callId === `buzz-thread:${phase}:${prompt}`);
  if (marker("completed") >= 0) return "Turn completed";
  if (!running) return "Unconfirmed";
  const pickup = marker("started");
  if (pickup < 0) return "Awaiting pickup";
  // Newest first. A thread link or a transport envelope is not a work step.
  const working = current.slice(0, pickup).some(({ item }) => item.type === "tool_call" &&
    !String(item.callId).startsWith("buzz-thread:") && item.name !== "agent_message" && item.metadata?.title !== "agent_message");
  return working ? "Running" : "Picked up";
}

/** Derive the visible card from authenticated Paseo state and the child's timeline. */
export function summarizeHandoff(agent, entries, previous = null) {
  const activity = [];
  const blocker = reportedBlocker(entries, agent);
  let step = null;
  const rows = entries.slice().reverse();
  const latestTurn = latestTurnId(entries, agent);
  for (const { item, timestamp, turnId } of rows) {
    const current = !latestTurn || turnId === latestTurn;
    if (threadLink(item)) continue;
    if (item.type === "tool_call" && String(item.callId).startsWith("buzz-thread:signed:")) continue;
    if (item.type === "assistant_message" && typeof item.text === "string") {
      const summary = singleLine(item.text.slice(0, MAX_TEXT));
      if (summary && activity.length < 6) activity.push({ text: summary, timestamp });
      if (current && summary) step ??= summary;
    } else if (item.type === "tool_call") {
      const text = singleLine(item.metadata?.title || item.name);
      if (text === "agent_message") continue;
      if (text && activity.length < 6) activity.push({ text, timestamp });
      if (current && text) step ??= text;
    } else if (item.type === "error") {
      const text = singleLine(item.message);
      if (text && activity.length < 6) activity.push({ text, timestamp });
      if (current && text) step ??= text;
    }
  }

  const pending = agent.pendingPermissions?.length || agent.attentionReason === "permission";
  const finished = agent.attentionReason === "finished" ||
    rows.some((entry) => entry.turnId === latestTurn && entry.turnMetrics?.length);
  const waiting = storedWaiting(agent);
  // A shared-channel post can end with a link without asking a worker to run.
  const threads = agent.provider === "buzz-threads" || agent.provider?.startsWith("buzz-threads/");
  const worker = threads ? null : workerStatus(rows, latestTurn, agent.status === "running");
  // The watch's evidence-based state names a failed or silent turn better than `error` or `running`.
  const status = agent.archivedAt || agent.status === "closed" ? "Closed"
    : pending ? "Blocked"
    : waiting ? waiting.status
    : agent.status === "error" || agent.attentionReason === "error" || blocker ? "Blocked"
    : worker ? worker
    : agent.status === "running" ? "Running"
    : agent.status === "initializing" || !agent.lastUserMessageAt ? "Starting"
    : finished ? "Finished" : "Idle";
  const detail = status === "Blocked"
    ? pending ? "Waiting for approval"
      : blocker ?? (singleLine(agent.lastError ?? "") || step || "Agent needs attention")
    : waiting && status === waiting.status ? waiting.detail
    : step;
  // A link in the rows read is the newest: a `/fresh` turn moves the session
  // to a new thread before the daemon records it at the end of that turn. A
  // record that changed since the last read is newer than any link read
  // before it, including one this card missed.
  const stored = storedThread(agent);
  const recorded = stored && previous && stored !== previous.stored ? stored : null;
  // Likewise, a changed record of pull requests goes ahead of those read before.
  const storedList = storedPulls(agent);
  const recordedList = previous && storedList.join() !== (previous.storedPulls ?? []).join() ? storedList : [];
  return {
    archived: Boolean(agent.archivedAt),
    status, detail, updatedAt: agent.updatedAt ?? activity[0]?.timestamp,
    title: typeof agent.title === "string" ? agent.title.slice(0, 200) : null,
    thread: latestThread(entries) ?? recorded ?? previous?.thread ?? stored,
    stored,
    // Links in the rows read, then a changed record, then those read before,
    // then the record of links that long turns pushed out of every read.
    pulls: mergePulls(reportedPulls(entries, agent), recordedList, previous?.pulls ?? [], storedList),
    storedPulls: storedList,
    activity,
  };
}
