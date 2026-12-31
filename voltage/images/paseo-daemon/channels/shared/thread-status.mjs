// The compact "In this thread" footer of a `buzz-threads` session: what a
// member sees below the conversation, collapsed to two short lines and a
// waiting question, and expanded to the full roster and pause controls.
//
// This module only decides text and state from data the plugin already has:
// the activity snapshot's thread (`threadSummary` in contracts.ts), the
// viewer's Buzz mentions (`inboxItems`), and channel roles (`channel.members`).
// It invents nothing: an agent's state is the panels' rule (`effectiveState`
// in progress.mjs), a pause is the snapshot's `thread.paused`, and a question
// is a fresh `needs-you` summary or an unread mention of the viewer.
//
// Colors only mark people. Every line here is text that a screen reader can
// read on its own.

import { REASONS, effectiveState, stateWords } from "./progress.mjs";
import { questionChoices } from "./question-choices.mjs";
import { age } from "./thread-view.mjs";

/** The snapshot refreshes every 60 s; older than this, the footer says it may be out of date. */
export const STALE_AFTER_SECS = 180;
/** A member's Resume counts at most once a minute (Decision 5, Rate limits). */
export const RESUME_COOLDOWN_SECS = 60;
const MAX_QUESTION_CHARS = 280;

/** Order of states in the activity line: what needs a person first, quiet last. */
const PRIORITY = ["needs-you", "blocked", "paused", "working", "waiting", "unknown", "private", "stopped"];

const plain = (value, max) => {
  const text = String(value ?? "").replace(/\s+/g, " ").trim();
  const chars = Array.from(text);
  return chars.length > max ? `${chars.slice(0, max - 1).join("").trimEnd()}…` : text;
};

const nameOf = (person, viewer) => (person && viewer && person.pubkey === viewer ? "you" : person?.name ?? "Unverified");

/**
 * Who is in the thread, grouped by person, with each agent's state at
 * `nowSecs`. People come in the snapshot's participant order, then owners of
 * agents who have not posted. `roles` maps a pubkey to its channel role;
 * `guest` people are marked so the footer can say they read only.
 */
export function attendance(thread, { viewer = null, nowSecs, roles = new Map() } = {}) {
  if (!thread) return [];
  const paused = Boolean(thread.paused);
  const agentKeys = new Set((thread.agents ?? []).map((agent) => agent.pubkey));
  const people = new Map();
  const add = (person) => {
    const key = person?.pubkey ?? "";
    if (!people.has(key)) {
      people.set(key, {
        pubkey: person?.pubkey ?? null, name: person?.name ?? "Unverified", you: Boolean(viewer && person?.pubkey === viewer),
        guest: roles.get(person?.pubkey) === "guest", agents: [],
      });
    }
    return people.get(key);
  };
  for (const person of thread.participants ?? []) if (!agentKeys.has(person.pubkey)) add(person);
  for (const agent of thread.agents ?? []) {
    const { state, reason } = effectiveState(agent, nowSecs, paused);
    add(agent.owner).agents.push({
      pubkey: agent.pubkey, name: agent.name, state, reason, words: stateWords(agent, nowSecs, paused),
      source: agent.source, at: agent.at, text: agent.text,
    });
  }
  // The viewer first, then people who brought agents, the most urgent agent
  // first (who waits on a decision before who works), then other members,
  // guests and unverified owners last; otherwise in participant order.
  const rank = (person) => (person.you ? 0 : person.pubkey === null ? 4 : person.guest ? 3 : person.agents.length ? 1 : 2);
  const urgency = (person) => Math.min(PRIORITY.length, ...person.agents.map((agent) => PRIORITY.indexOf(agent.state)).filter((index) => index >= 0));
  return [...people.values()].sort((a, b) => rank(a) - rank(b) || urgency(a) - urgency(b));
}

/**
 * One line of who is here: `You + Tyr · Graham + Loki, Scout · Priya (guest)`.
 * `max` people are named; the rest are counted, so the line stays one line.
 */
export function attendanceLine(people, max = 3) {
  const named = people.slice(0, max).map((person) => {
    const who = person.you ? "You" : person.name;
    const label = person.guest ? `${who} (guest)` : who;
    return person.agents.length ? `${label} + ${person.agents.map((agent) => agent.name).join(", ")}` : label;
  });
  const rest = people.length - named.length;
  return rest > 0 ? `${named.join(" · ")} · ${rest} more` : named.join(" · ");
}

/**
 * One line of what the agents are doing, most urgent first:
 * `Tyr waiting on you · Loki working · Scout private`. Agents in the same
 * quiet state are counted (`3 idle`) so the line stays short.
 */
export function activityLine(people, { viewer = null, max = 3 } = {}) {
  const agents = people.flatMap((person) => person.agents.map((agent) => ({ ...agent, owner: person })));
  if (agents.length === 0) return "No agents yet";
  agents.sort((a, b) => PRIORITY.indexOf(a.state) - PRIORITY.indexOf(b.state));
  const parts = [];
  const quiet = new Map();
  for (const agent of agents) {
    if (agent.state === "needs-you") {
      parts.push(`${agent.name} waiting on ${nameOf(agent.owner, viewer)}`);
    } else if (parts.length < max && !["stopped", "private", "unknown"].includes(agent.state)) {
      parts.push(`${agent.name} ${agent.words}`);
    } else {
      const word = agent.state === "stopped" ? "idle" : agent.state === "unknown" ? "unknown" : agent.state === "private" ? "private" : agent.words;
      quiet.set(word, (quiet.get(word) ?? 0) + 1);
    }
  }
  for (const [word, count] of quiet) parts.push(count === 1 && parts.length < max ? `1 ${word}` : `${count} ${word}`);
  return parts.join(" · ");
}

/**
 * The open questions in the thread, the ones the viewer owes first:
 *
 * - an agent whose fresh state is `needs-you` asks its NIP-OA owner (the
 *   summary text is the question; Decision 2);
 * - an unread Buzz mention of the viewer in this thread asks the viewer.
 *
 * `focus` is the event id the viewer tapped in Buzz mentions; that question
 * sorts first and is marked, so opening the thread lands on it. Other
 * owners' questions are shown but never say "you".
 */
export function questions(thread, people, { viewer = null, inbox = [], inboxLive = false, focus = null, channel = null } = {}) {
  if (!thread) return [];
  const list = [];
  for (const person of people) {
    for (const agent of person.agents) {
      if (agent.state !== "needs-you") continue;
      list.push({
        id: `needs:${agent.pubkey}`, eventId: null, source: "needs-you",
        asker: { pubkey: agent.pubkey, name: agent.name, agent: true, owner: person.pubkey },
        owes: { pubkey: person.pubkey, name: person.you ? "You" : person.name, you: person.you },
        choices: questionChoices(agent.text),
        text: plain(agent.text, MAX_QUESTION_CHARS) || "Waiting on a decision", at: agent.at ?? 0,
      });
    }
  }
  const nameByKey = new Map();
  for (const person of people) {
    if (person.pubkey) nameByKey.set(person.pubkey, person.you ? "You" : person.name);
    for (const agent of person.agents) nameByKey.set(agent.pubkey, agent.name);
  }
  for (const item of inbox) {
    if (item.root_id !== thread.root || (channel && item.channel !== channel)) continue;
    const mention = item.owner_mention;
    if (!mention) continue;
    if (!mention.unread && mention.event_id !== focus) continue;
    // An agent that already asks through its summary is one question, not two.
    if (list.some((question) => question.asker.pubkey === mention.author && question.owes.you)) {
      const existing = list.find((question) => question.asker.pubkey === mention.author);
      existing.eventId = mention.event_id;
      continue;
    }
    list.push({
      id: `mention:${mention.event_id}`, eventId: mention.event_id, source: "mention",
      asker: { pubkey: mention.author, name: nameByKey.get(mention.author) ?? `${mention.author.slice(0, 8)}…`, agent: false, owner: null },
      owes: { pubkey: viewer, name: "You", you: true },
      choices: inboxLive ? questionChoices(mention.preview) : [],
      text: plain(mention.preview, MAX_QUESTION_CHARS), at: mention.event_time,
    });
  }
  const rank = (question) => (focus && question.eventId === focus ? 0 : question.owes.you ? 1 : 2);
  return list.sort((a, b) => rank(a) - rank(b) || b.at - a.at)
    .map((question) => ({ ...question, focused: Boolean(focus && question.eventId === focus) }));
}

/** `Tyr asks you` or `Loki is waiting on Graham`: who asks and who owes the answer, in words. */
export function questionLead(question) {
  if (question.owes.you) return `${question.asker.name} asks you`;
  return `${question.asker.name} is waiting on ${question.owes.name}`;
}

/**
 * Whether the snapshot is fresh enough to trust for states and the pause:
 * `{ stale, line }`. A stale footer still shows what it last knew, and says
 * how old that is, instead of pretending to be live.
 */
export function freshness(snapshot, nowSecs) {
  const refreshed = typeof snapshot?.refreshedAt === "number" ? Math.floor(snapshot.refreshedAt / 1000) : null;
  if (!snapshot || refreshed === null) return { stale: true, line: "Waiting for the first update" };
  const old = nowSecs - refreshed > STALE_AFTER_SECS;
  if (snapshot.status === "stale" || old) {
    return { stale: true, line: `Not updating: last update ${age(refreshed, nowSecs)}${snapshot.error ? ` (${plain(snapshot.error, 80)})` : ""}` };
  }
  return { stale: false, line: `Updated ${age(refreshed, nowSecs)}` };
}

/** How long a sent Pause or Resume may stay pending before it reads as not confirmed. */
export const VERIFY_MS = 60_000;

/** Only daemon reads begun after acceptance in the same feed can verify.
 * The local monotonic clock alone controls the warning deadline. */
export function verifyControl(control, observations, nowMs) {
  if (!control || control.phase !== "sent") return control?.phase ?? "idle";
  const after = observations.filter(({ marker }) => marker && control.marker &&
    marker.epoch === control.marker.epoch && marker.sequence > control.marker.sequence);
  if (after.some(({ paused }) => paused === (control.action === "stop"))) return "verified";
  if (nowMs - control.sentAt < VERIFY_MS) return "pending";
  const failed = observations.some((observation) => observation.failed === true);
  return (failed || after.length > 0) && after.every(({ paused }) => paused === null) ? "unavailable" : "unconfirmed";
}

/**
 * The pause control in the roster popover, from the thread's pause and the
 * viewer's own control. Returns the one primary button label (or null), a
 * short status, its tone, and whether a confirmation is open.
 *
 * - `paused` comes only from a read of the thread; a sent control is
 *   **pending** until a later read agrees, and ends as verified,
 *   unconfirmed or unavailable (`verifyControl`). It is never shown as done
 *   before a read shows it.
 * - A guest cannot post, so cannot pause or resume; the popover says who can.
 * - Resume is counted once a minute per member: after the viewer's resume,
 *   the button waits out the rest of that minute.
 */
export function pauseControl({ paused, control = null, phase = "idle", reason = "", canPost = true, lastResumeAt = null, nowSecs }) {
  const by = paused ? (paused.you ? "you" : paused.name) : null;
  if (canPost === false) {
    return { button: null, status: paused ? `Paused by ${by}. Guests can't pause or resume; a member can.` : "Guests can't pause or resume; a member can.", tone: "muted" };
  }
  const noun = control?.action === "stop" ? "Pause" : "Resume";
  if (phase === "confirm") return { button: null, confirm: true, status: "Pause every agent in this thread?", tone: "normal" };
  if (phase === "sending") return { button: null, status: control.action === "stop" ? "Sending the pause…" : "Sending the resume…", tone: "muted" };
  if (phase === "pending") return { button: null, pending: control.action, status: `${noun} sent. Checking the thread…`, tone: "muted" };
  if (phase === "unavailable") {
    return {
      button: null, tone: "warning",
      status: `${noun} sent, but this thread's state can't be read here${reason ? ` (${reason})` : ""}. Check the thread before you rely on it.`,
    };
  }
  // A Resume within the minute would not count, whatever happened to the last one.
  const left = paused && lastResumeAt !== null ? RESUME_COOLDOWN_SECS - (nowSecs - lastResumeAt) : 0;
  if (left > 0) return { button: "Resume", disabled: true, status: `Paused by ${by}. You can resume again in ${left} s.`, tone: "muted" };
  if (phase === "unconfirmed") {
    return {
      button: paused ? "Resume" : "Pause all", tone: "warning",
      status: control.action === "stop" ? "The thread does not show the pause. Agents may still be running; try again." : "The thread still shows the pause; try again.",
    };
  }
  const failed = phase === "failed" ? control?.message ?? "The control failed; try again." : null;
  if (paused) return { button: "Resume", status: failed ?? `Paused by ${by}`, tone: failed ? "warning" : "normal" };
  return { button: "Pause all", status: failed ?? "", tone: failed ? "warning" : "normal" };
}

/**
 * The composer pill's one-glance status: `{ label, icon, title }`. Paseo
 * cuts a pill label after about 14 characters, so the label is a short
 * word or count and `title`, the accessible label and tooltip, says the
 * whole thing. Most urgent first: the viewer's own control in flight or not
 * confirmed, an unreadable thread, stale data, a pause, questions the
 * viewer owes, others' questions, live work, then the head count.
 */
export function pillStatus(model, { phase = "idle", control = null } = {}) {
  const status = (label, icon, detail = label) => ({ label, icon, title: `In this thread: ${detail}` });
  const noun = control?.action === "stop" ? "Pause" : "Resume";
  if (phase === "sending" || phase === "pending") {
    return status(control.action === "stop" ? "Pausing…" : "Resuming…", "Loader", `${noun} sent, checking the thread`);
  }
  if (phase === "unconfirmed" || phase === "unavailable" || phase === "failed") return status("Not confirmed", "TriangleAlert", `${noun} not confirmed`);
  if (model.source === "unavailable") return status("Unavailable", "CircleHelp", "this thread's state can't be read here");
  if (model.source === "loading") return status("Loading…", "Loader", "reading the thread");
  if (model.fresh.stale && model.source === "snapshot") return status("Not updating", "TriangleAlert", model.fresh.line);
  if (model.paused) return status("Paused", "CirclePause", `paused by ${model.paused.you ? "you" : model.paused.name}`);
  const owed = model.questions.filter((question) => question.owes.you);
  if (owed.length) return status(`${owed.length} for you`, "MessageCircleQuestion", owed.map(questionLead).join("; "));
  if (model.questions.length) return status(`${model.questions.length} waiting`, "Hourglass", model.questions.map(questionLead).join("; "));
  const working = model.people.flatMap((person) => person.agents).filter((agent) => agent.state === "working").length;
  if (working) return status(`${working} working`, "Users", `${working} ${working === 1 ? "agent" : "agents"} working; ${model.counts}`);
  const people = model.people.filter((person) => person.pubkey !== null).length;
  return status(`${people} ${people === 1 ? "person" : "people"}`, "Users", model.counts);
}

/** What Pause and Resume do, as the expanded footer explains them (Decision 5, While paused). */
export const PAUSE_HELP = Object.freeze({
  pause: "Pausing cancels running turns. Results agents send back are held. New requests are refused with a notice.",
  resume: "Resume restarts only agents whose session is still running; they get held results first. Requests refused during the pause are not replayed; send them again. An agent whose session ended needs its owner to mention it.",
});

/** What the viewer may see of each agent's work, in words (Decision 9, What a member sees). */
export function visibility(agent, person) {
  if (agent.state === "private" || agent.reason === REASONS.private) {
    return person.you ? "Your agent shares no progress summaries." : `${person.name} keeps activity private. Only replies are shared.`;
  }
  if (agent.state === "unknown" || agent.source !== "summary") return "Progress sharing is unknown.";
  return person.you ? "Your agent shares progress summaries with teammates." : `${person.name} shares progress summaries. Tool calls stay private.`;
}

/** An agent row for the expanded roster: `Loki · working · summary 2m ago`. */
export function agentLine(agent, nowSecs) {
  const parts = [agent.name, agent.words];
  if (agent.source === "summary" && agent.at && agent.state !== "unknown") parts.push(`summary ${age(agent.at, nowSecs)}`);
  if (agent.state === "unknown" && !agent.words.includes(":")) parts.push(agent.reason || REASONS.stale);
  return parts.join(" · ");
}

/**
 * The whole status model of one thread for one render: what the pill and
 * its roster popover show. `source` says where `thread` came from: the
 * activity `snapshot`, a `thread` read of its own, `loading`, or
 * `unavailable` with its `reason`.
 */
export function statusModel(thread, { snapshot = null, source = "snapshot", readAt = null, reason = "", viewer = null, nowSecs, inbox = [], inboxLive = false, focus = null, roles = new Map(), canPost, channel = null } = {}) {
  const people = attendance(thread, { viewer, nowSecs, roles });
  // A thread read on its own (`thread.state`) is as fresh as that read.
  const fresh = source === "thread" ? { stale: false, line: `Read on its own ${age(Math.floor(readAt / 1000), nowSecs)} to check the full thread history` }
    : source === "unavailable" ? { stale: true, line: `This thread's state can't be read here: ${reason || "unknown reason"}` }
      : source === "loading" ? { stale: true, line: "Checking the full thread history…" }
        : freshness(snapshot, nowSecs);
  const asks = questions(thread, people, { viewer, inbox, inboxLive, focus, channel });
  const agentCount = people.reduce((sum, person) => sum + person.agents.length, 0);
  const humanCount = people.filter((person) => person.pubkey !== null).length;
  const pausedBy = thread?.paused ? { ...thread.paused, you: Boolean(viewer && thread.paused.pubkey === viewer) } : null;
  return {
    source, people, questions: asks, fresh,
    counts: `${humanCount} ${humanCount === 1 ? "person" : "people"} · ${agentCount} ${agentCount === 1 ? "agent" : "agents"}`,
    attendance: attendanceLine(people),
    activity: thread ? activityLine(people, { viewer }) : source === "unavailable" ? "State unavailable" : "Loading…",
    meeting: thread?.meeting === true,
    paused: pausedBy,
    canPost: canPost !== false,
    owed: asks.filter((question) => question.owes.you).length,
  };
}
