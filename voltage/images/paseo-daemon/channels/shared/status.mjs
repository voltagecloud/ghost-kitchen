// The threads of one Paseo workspace: which threads are the workspace's
// own, the state of each, and the thread its workspace row shows.
//
// Identity is explicit, never inferred from the channel alone. A thread is
// the workspace's own when
// - a live Buzz session of that workspace recorded it as its thread
//   (`buzz-channels.thread`), in the workspace's channel;
// - this is the only workspace at the mapped directory, and the trusted root
//   names that directory's workspace or the channel belongs only to it.
// A root older than the activity window names no workspace until the
// daemon has read it: until then only a session claims the thread.
// A thread a session of another workspace recorded is that workspace's. In a
// channel that several workspaces share, every other thread stays a channel
// thread: no workspace row reports it, and no row links to it.
//
// A card's time is the newest Buzz event of its thread: a reply, the root, or
// a direct mention of the owner. Paseo's own session times are not activity:
// opening, importing, restoring, or reconnecting a session moves them.
import { BLOCKER_KEY, storedThread } from "./handoffs.mjs";
import { channelOf } from "./threads.mjs";

const BLOCKED = /^\s*(?:\*\*)?blocked(?:\*\*)?\s*:(?:\*\*)?\s*/i;
const LINK = /^buzz:\/\/message\?channel=([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})&id=([0-9a-f]{64})$/;
const TITLE = 120;

/**
 * The states of a workspace's thread, from the Paseo session bound to it
 * and the owner's inbox. `rank` orders them by who must act: 0 first.
 */
export const STATES = Object.freeze({
  blocked: { rank: 0, label: "Blocked", tone: "danger", icon: "OctagonAlert" },
  mention: { rank: 1, label: "Needs you", tone: "warning", icon: "AtSign" },
  review: { rank: 2, label: "Ready to review", tone: "warning", icon: "Eye" },
  running: { rank: 3, label: "Running", tone: "info", icon: "LoaderCircle" },
  starting: { rank: 3, label: "Starting", tone: "info", icon: "Clock" },
  idle: { rank: 4, label: "Idle", tone: "muted", icon: "CirclePause" },
  none: { rank: 5, label: "No session", tone: "muted", icon: "MessageSquare" },
});

/** The highest rank a workspace row reports: work that needs someone, then running work. */
export const ROW_RANK = 3;

/**
 * How long a quiet card stays recent, in seconds: the activity window
 * (`WINDOW_SECS` in server/activity.mjs). An older quiet card never reaches
 * the row.
 */
export const RECENT_SECS = 24 * 60 * 60;

/** The words before a card's activity time, by what the newest event was. */
export const ACTIVITY = Object.freeze({
  mention: "Mentioned you",
  reply: "Last reply",
  started: "Started",
  // A summary without event kinds, from an older daemon.
  activity: "Last activity",
});

/** The key of a thread across workspaces and restarts: its channel and root event. */
export const threadKey = (channel, root) => `${channel.toLowerCase()}:${root}`;

/**
 * The state of a Paseo agent snapshot, or null for a closed session. A
 * running turn outranks a blocker an earlier turn reported: the developer
 * has answered it.
 */
export function sessionState(agent) {
  if (agent.status === "closed") return null;
  if (agent.attentionReason === "permission") return { state: "blocked", reason: "Waiting for your approval" };
  if (agent.status === "error" || agent.attentionReason === "error") {
    return { state: "blocked", reason: "The session stopped with an error" };
  }
  if (agent.status === "running") return { state: "running", reason: null };
  if (agent.status === "initializing") return { state: "starting", reason: null };
  const blocker = agent.metadata?.[BLOCKER_KEY];
  // The tag already says "Blocked"; the reason is what the agent said after it.
  if (typeof blocker === "string" && blocker.trim()) return { state: "blocked", reason: plainText(blocker.replace(BLOCKED, ""), 240) || null };
  if (agent.requiresAttention) return { state: "review", reason: "Finished; not reviewed yet" };
  return { state: "idle", reason: null };
}

/**
 * What the board needs of a Paseo agent snapshot: its workspace, the thread
 * it recorded, its state, last activity in seconds, and title. Null for a
 * background helper, a closed or archived session, or one that records no
 * Buzz thread.
 */
export function sessionSummary(agent) {
  const link = LINK.exec(storedThread(agent) ?? "");
  const state = link && !agent.background && !agent.archivedAt ? sessionState(agent) : null;
  if (!state) return null;
  return {
    workspaceId: agent.workspaceId, channel: link[1], root: link[2], ...state,
    // Seconds with the milliseconds kept, so two updates in one second keep their order.
    at: (Date.parse(agent.lastActivityAt) || 0) / 1000,
    title: typeof agent.title === "string" ? plainText(agent.title) : "",
  };
}

/**
 * The newest Buzz event of a card, `{at, kind}` with a kind of [`ACTIVITY`],
 * or null when nothing happened in the window: the newest reply, the root
 * when it is inside the window, and `mentionAt`, the owner's unread mention.
 * A mention wins a tie: it says more than the reply that carries it.
 */
export function activityOf(thread, mentionAt) {
  const events = [];
  if (mentionAt !== undefined) events.push({ at: mentionAt, kind: "mention" });
  if (thread && thread.lastReplyAt === undefined && thread.startedAt === undefined) events.push({ at: thread.lastAt, kind: "activity" });
  if (Number.isFinite(thread?.lastReplyAt)) events.push({ at: thread.lastReplyAt, kind: "reply" });
  if (Number.isFinite(thread?.startedAt)) events.push({ at: thread.startedAt, kind: "started" });
  return events.reduce((newest, event) => (newest === null || event.at > newest.at ? event : newest), null);
}

/** The owner's unread mentions in inbox `items`, as `{channel, root, at}`. */
export function ownerMentions(items) {
  return items.filter((item) => item.owner_mention?.unread)
    .map((item) => ({ channel: item.channel.toLowerCase(), root: item.root_id, at: item.owner_mention.event_time }));
}

/**
 * Most urgent first, then most recent, then by root for a stable order. A
 * session's own time (`sessionAt`) only orders cards whose Buzz activity ties.
 */
const compare = (a, b) => STATES[a.state].rank - STATES[b.state].rank || b.at - a.at
  || (b.sessionAt ?? 0) - (a.sessionAt ?? 0) || (a.root ?? "").localeCompare(b.root ?? "");

/**
 * Text for one line of a card: without links, control or format characters
 * (bidirectional overrides among them), or runs of whitespace, cut at `max`
 * characters. Channel members write it, so it must not render as other text.
 */
export function plainText(text, max = TITLE) {
  const flat = text.replace(/(?:https?|buzz):\/\/\S+/g, "").replace(/[\p{Cc}\p{Cf}]/gu, " ").replace(/\s+/g, " ").trim();
  const characters = Array.from(flat);
  return characters.length > max ? `${characters.slice(0, max - 1).join("").trimEnd()}…` : flat;
}

const bySession = (a, b) => STATES[a.state].rank - STATES[b.state].rank || b.at - a.at || (a.agentId ?? "").localeCompare(b.agentId ?? "");

function card(root, thread, sessions, mention, now) {
  const lead = sessions.slice().sort(bySession)[0] ?? null;
  const signals = mention === undefined ? sessions : [...sessions, { state: "mention", reason: "Mentioned you", at: mention }];
  const top = signals.slice().sort(bySession)[0] ?? { state: "none", reason: null };
  const activity = activityOf(thread, mention);
  return {
    root, thread, state: top.state, reason: top.reason,
    // The newest Buzz event, in seconds, or 0 when none is in the window.
    at: activity?.at ?? 0,
    activity,
    sessionAt: lead?.at ?? null,
    // Work that needs someone or runs stays recent at any age.
    recent: STATES[top.state].rank <= ROW_RANK || (activity !== null && activity.at >= now - RECENT_SECS),
    // The session the card opens: the most urgent one bound to the thread.
    agentId: lead?.agentId ?? null,
    title: lead?.title || plainText(thread?.rootPreview ?? "") || plainText(thread?.lastPreview ?? "") || `Thread ${root.slice(0, 8)}`,
    workspace: thread?.workspace ?? null,
  };
}

/**
 * The threads of workspace `workspaceId`, whose activity summary is
 * `channel`, at `now` in seconds:
 * - `own`: its threads, most urgent first, then newest; a card is `recent`
 *   when it needs someone or runs, or had Buzz activity in [`RECENT_SECS`];
 * - `row`: the thread its workspace row shows: its most urgent card that
 *   needs someone or runs, with how many more do; else its newest recent
 *   quiet card with none more; or null.
 * The channel's other threads are no card of this workspace.
 * `sessions` are the summaries of the host's live Buzz sessions, each with
 * its `agentId` and `workspaceId`; `mentions` are the owner's unread
 * mentions; `shared` is whether another workspace is bound to the channel.
 * Only this workspace's sessions give a card its state.
 */
export function workspaceBoard({ workspaceId, channel, shared, sessions, mentions, directoryWorkspaceIds = [workspaceId], now }) {
  const id = channel.channel.toLowerCase();
  const directoryClaim = directoryWorkspaceIds.length === 1 && directoryWorkspaceIds[0] === workspaceId;
  const peers = new Set(directoryWorkspaceIds);
  // Threads in the window, and those that went quiet (`older`): a thread is in one of them.
  const threads = new Map([...(channel.older ?? []), ...channel.threads].map((thread) => [thread.root, thread]));
  const bound = new Map();
  const elsewhere = new Set();
  const rowOwner = new Map();
  for (const session of sessions) {
    // A thread the session recorded in another channel has no card here.
    if (session.channel !== id) continue;
    if (session.workspaceId !== workspaceId) elsewhere.add(session.root);
    else bound.set(session.root, [...(bound.get(session.root) ?? []), session]);
    if (!peers.has(session.workspaceId)) continue;
    const previous = rowOwner.get(session.root);
    if (!previous || (compare(session, previous) || session.workspaceId.localeCompare(previous.workspaceId)) < 0) {
      rowOwner.set(session.root, session);
    }
  }
  const unread = new Map(mentions.filter((mention) => mention.channel === id).map((mention) => [mention.root, mention.at]));
  if (!Number.isFinite(now)) throw new TypeError("workspaceBoard needs the current time");
  const own = [];
  for (const root of new Set([...threads.keys(), ...bound.keys()])) {
    const thread = threads.get(root) ?? null;
    const sessionsOf = bound.get(root) ?? [];
    const named = thread?.workspace ?? null;
    // A root not read yet may name another workspace; only a session claims it.
    const unknown = thread?.workspaceKnown === false;
    // The workspace a trusted root names wins over another workspace's session.
    const theirs = named === null ? elsewhere.has(root) : named !== channel.slug;
    const mine = sessionsOf.length > 0 || (directoryClaim && !theirs && !unknown && (named !== null || !shared));
    if (mine) own.push(card(root, thread, sessionsOf, unread.get(root), now));
  }
  own.sort(compare);
  // Of the workspaces at one directory, only the one whose session leads a thread reports it on its row.
  const rowCard = (entry) => (rowOwner.get(entry.root)?.workspaceId ?? workspaceId) === workspaceId;
  const active = own.filter((entry) => STATES[entry.state].rank <= ROW_RANK && rowCard(entry));
  const quiet = own.filter((entry) => entry.recent && rowCard(entry)).sort((a, b) => b.at - a.at || compare(a, b))[0];
  const row = active.length > 0 ? { card: active[0], more: active.length - 1 } : quiet ? { card: quiet, more: 0 } : null;
  return { own, row };
}

/**
 * Where the row of workspace `workspaceId` links: its board's row card, by
 * workspace and root, or null when the board names no card. The row shows a
 * link only with a target, and the target is always a card of that board.
 */
export function rowLink(workspaceId, board) {
  const row = board?.row;
  if (!row || !board.own.includes(row.card)) return null;
  return { workspaceId, root: row.card.root, state: row.card.state, title: row.card.title, activity: row.card.activity, more: row.more };
}

/**
 * The board of workspace `workspaceId` at `directory` from the plugin's
 * stores, with its channel summary and whether other workspaces share the
 * channel; null before activity arrives or when no channel is bound to the
 * workspace. `groups` are Paseo agent groups keyed by `sessionSummary` JSON;
 * `now` is the current time in seconds.
 */
export function boardOf({ workspaceId, directory, snapshot, groups, inbox, directoryWorkspaceIds, now }) {
  const channel = channelOf(snapshot, directory);
  if (!channel) return null;
  const sessions = groups.flatMap((group) => {
    const summary = JSON.parse(group.key);
    return group.items.map((ref) => ({ ...summary, agentId: ref.id }));
  });
  const id = channel.channel.toLowerCase();
  const shared = snapshot.channels.filter((entry) => entry.channel.toLowerCase() === id).length > 1;
  const board = workspaceBoard({ workspaceId, channel, shared, sessions, directoryWorkspaceIds, mentions: ownerMentions(inbox?.items ?? []), now });
  return { ...board, channel, shared };
}
