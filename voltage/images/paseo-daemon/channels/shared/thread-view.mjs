// The thread view of a `buzz-threads` session (voltage/paseo-public-workspaces.md,
// Decision 9): what the plugin's provider transformer, its timeline renderers
// and its footer strip share.
//
// The bridge (`crates/buzz-cli/src/commands/acp_bridge/thread_items.rs`)
// sends one `_buzz/thread_item` ACP extension notification per verified post
// when the session opened with `_meta.buzz.threadItems = true`. The server
// transformer adds that flag and maps each item to a native timeline item:
// person bubbles, Markdown agent replies, compact progress, Private and
// control rows, and the viewer's own agents' native tool rows. A host
// without this plugin never sets the flag, so the bridge keeps its
// `[Name] text` chunks.
//
// Colors only mark people: every row also says the name and the role in text.

import { personColor } from "./colors.mjs";
import { REASONS, effectiveState, rosterGroups, stateWords } from "./progress.mjs";
import { THREAD_KEY } from "./handoffs.mjs";
import { CHANNEL_KEY } from "./threads.mjs";

export const PLUGIN_ID = "buzz-channels";
export const ITEM_METHOD = "_buzz/thread_item";
export const ITEM_VERSION = 1;
export const KINDS = Object.freeze({
  person: "buzz-person-message",
  agent: "buzz-agent-reply",
  progress: "buzz-progress",
  private: "buzz-private-activity",
  control: "buzz-control",
  tools: "buzz-tool-burst",
});
export const KIND_VERSION = 1;
/** The text of a Private placeholder row (Decision 9). */
export const PRIVATE_TEXT = "Private: activity is not shared in this channel.";

const HEX64 = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const ROLES = new Set(["you", "person", "agent"]);
const TYPES = new Set(["message", "progress", "private", "control", "tool"]);
const PROGRESS_STATES = new Set(["working", "waiting", "blocked", "needs-you", "stopped", "private", "unknown"]);
const MAX_BODY = 256 * 1024;
const MAX_NAME = 128;
const MAX_JSON = 16 * 1024;

const text = (value, max) => (typeof value === "string" ? value.slice(0, max) : "");
const key = (value) => (typeof value === "string" && HEX64.test(value) ? value : null);

/** Bounded JSON of a tool input or output: oversized values are replaced by a note. */
function boundedJson(value) {
  if (value === undefined) return null;
  try {
    return JSON.stringify(value).length <= MAX_JSON ? value : { note: "Too large to show here." };
  } catch {
    return null;
  }
}

/**
 * Validate one bridge item. Returns the item with only known fields, or null
 * for anything malformed: a wrong version, type or role, an id that is not
 * hex, a route that is not a channel and root.
 */
export function parseItem(raw) {
  if (!raw || typeof raw !== "object" || raw.v !== ITEM_VERSION || !TYPES.has(raw.type)) return null;
  if (typeof raw.channel !== "string" || !UUID.test(raw.channel) || !key(raw.root) || !key(raw.author)) return null;
  if (!ROLES.has(raw.role) || typeof raw.id !== "string" || raw.id.length > 256 || !Number.isInteger(raw.at)) return null;
  const item = {
    type: raw.type, id: raw.id, channel: raw.channel, root: raw.root, at: raw.at,
    role: raw.role, author: raw.author, name: text(raw.name, MAX_NAME) || `${raw.author.slice(0, 8)}…`,
    owner: key(raw.owner), ownerName: text(raw.ownerName, MAX_NAME) || null,
    colorKey: key(raw.colorKey) ?? raw.author,
  };
  switch (raw.type) {
    case "message":
      return typeof raw.body === "string" ? { ...item, body: raw.body.slice(0, MAX_BODY) } : null;
    case "progress":
      return PROGRESS_STATES.has(raw.state) ? { ...item, state: raw.state, reason: text(raw.reason, 128), text: text(raw.text, 560) } : null;
    case "private":
      return { ...item, reason: text(raw.reason, 128) || REASONS.private };
    case "control":
      return raw.action === "stop" || raw.action === "resume" ? { ...item, action: raw.action } : null;
    case "tool":
      if (typeof raw.callId !== "string" || !raw.callId || raw.callId.length > 256) return null;
      return {
        ...item, burst: raw.burst === true, callId: raw.callId, title: text(raw.title, 200) || "Tool call",
        kind: typeof raw.kind === "string" ? raw.kind.slice(0, 32) : null,
        status: ["pending", "in_progress", "completed", "failed"].includes(raw.status) ? raw.status : "pending",
        input: boundedJson(raw.input), output: boundedJson(raw.output),
      };
    default:
      return null;
  }
}

const plugin = (kind, item, id = item.id) => ({
  type: "timeline",
  item: { type: "plugin", id, pluginId: PLUGIN_ID, kind, version: KIND_VERSION, data: item },
});

/** Native tool status of an ACP tool call status. */
const toolStatus = (status) => (status === "completed" ? "completed" : status === "failed" ? "failed" : "running");

/**
 * The timeline updates (`AcpVendorUpdate`) for one parsed item. An agent's
 * first tool call of a run gets a plugin row with its name chip in the
 * owner's color; the call itself stays a native, collapsible tool row
 * (`metadata.buzz` names who ran it).
 */
export function itemUpdates(item) {
  switch (item.type) {
    case "message":
      return [plugin(item.role === "agent" ? KINDS.agent : KINDS.person, item)];
    case "progress":
      return [plugin(KINDS.progress, item)];
    case "private":
      return [plugin(KINDS.private, item)];
    case "control":
      return [plugin(KINDS.control, item)];
    case "tool": {
      const status = toolStatus(item.status);
      const tool = {
        type: "timeline",
        item: {
          type: "tool_call", id: item.id, callId: item.callId, name: item.title,
          detail: { type: "unknown", input: item.input, output: item.output },
          status, error: status === "failed" ? { message: "The tool call failed." } : null,
          metadata: { buzz: { agent: item.author, name: item.name, owner: item.owner, channel: item.channel, root: item.root } },
        },
      };
      return item.burst ? [plugin(KINDS.tools, item, `burst:${item.id}`), tool] : [tool];
    }
    default:
      return [];
  }
}

/**
 * The `buzz-threads` provider transformer: asks the bridge for structured
 * items when a session opens or loads, and maps each item notification to
 * timeline updates. Other notifications pass to other transformers.
 */
export function threadItemsTransformer({ log = () => {} } = {}) {
  return {
    sessionOpen() {
      return { metadata: { buzz: { threadItems: true } } };
    },
    notification({ method, params }) {
      if (method !== ITEM_METHOD) return null;
      const item = parseItem(params?.item);
      if (!item) {
        log("dropped a malformed thread item");
        return null;
      }
      return itemUpdates(item);
    },
  };
}

const LINK = /^buzz:\/\/message\?channel=([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})&id=([0-9a-f]{64})$/;

/**
 * The session's recorded route: the channel and root of its thread link
 * (`buzz-channels.thread`), and the recorded channel when there is one. Null
 * until the link is recorded, or when the two disagree.
 */
export function routeOf(metadata) {
  const link = LINK.exec(typeof metadata?.[THREAD_KEY] === "string" ? metadata[THREAD_KEY] : "");
  if (!link) return null;
  const channel = metadata?.[CHANNEL_KEY];
  if (channel !== undefined && channel !== link[1]) return null;
  return { channel: link[1], root: link[2] };
}

/**
 * The renderer route check: an item shows only in the session whose
 * recorded channel and root are the item's. Anything else renders nothing.
 */
export function onRoute(item, route) {
  return Boolean(route && item && item.channel === route.channel && item.root === route.root);
}

/**
 * Markdown that cannot inject raw HTML or script links: outside code, `<`
 * is escaped so no HTML tag or autolink forms, and a link or image whose
 * destination is not http, https or mailto points nowhere. Code blocks and
 * code spans stay as written.
 */
export function safeMarkdown(body) {
  const lines = String(body ?? "").split("\n");
  let fence = null;
  return lines.map((line) => {
    const marker = /^ {0,3}(`{3,}|~{3,})/.exec(line);
    if (fence) {
      if (marker && marker[1][0] === fence[0] && marker[1].length >= fence.length) fence = null;
      return line;
    }
    if (marker) {
      fence = marker[1];
      return line;
    }
    // Neutralize CommonMark reference-style link definitions (`[id]: javascript:...`)
    // whose target scheme is not http, https, mailto, or fragment, without touching
    // ordinary prose lines such as `[warn]: disk full on the build node`.
    const refDef = /^(\s{0,3}\[[^\]]+\]:[ \t]*)(<[^<>]*>|\S+)([ \t]*(?:"[^"]*"|'[^']*'|\([^()]*\))?[ \t]*)$/.exec(line);
    if (refDef) {
      const target = refDef[2].replace(/[\x00-\x20]/g, "").replace(/^<|>$/g, "");
      if (!/^(https?:|mailto:|#)/i.test(target)) {
        return `${refDef[1]}#${refDef[3]}`;
      }
    }
    // Split into code spans (kept) and text (escaped).
    return line.split(/(`+[^`]*`+)/).map((part, index) => {
      if (index % 2 === 1) return part;
      return part
        .replace(/</g, "\\<")
        .replace(/\]\(\s*([^)]*?)(?=\s+["'(]|\)|$)/g, (match, url) => {
          const clean = url.replace(/[\x00-\x20]/g, "").replace(/^(?:\\?<)+/, "").replace(/>+$/, "");
          return /^(https?:|mailto:|#)/i.test(clean) ? match : "](#";
        });
    }).join("");
  }).join("\n");
}

/** The person's shade and a 10% tint of it for a bubble (Decision 9). */
export function bubbleColors(colorKey, colors) {
  const shade = personColor(colorKey, colors, colors?.border ?? colors?.foregroundMuted);
  return { border: shade, fill: /^#[0-9a-f]{6}$/i.test(shade ?? "") ? `${shade}1a` : undefined, name: shade };
}

/** "You", "Person" or "Agent": the role in words, never the color alone. */
export const roleWord = (role) => (role === "you" ? "You" : role === "agent" ? "Agent" : "Person");

/** Whose agent: "Your agent", "Sam's agent", or "Unverified agent". */
export function ownerLine(item) {
  if (item.owner === null) return "Unverified agent";
  return item.ownerName === "You" ? "Your agent" : `${item.ownerName ?? "Someone"}'s agent`;
}

/** Age in words, from seconds. */
export function age(at, now) {
  const delta = Math.max(0, Math.floor(now) - at);
  if (delta < 60) return "just now";
  if (delta < 3600) return `${Math.floor(delta / 60)}m ago`;
  if (delta < 86400) return `${Math.floor(delta / 3600)}h ago`;
  return `${Math.floor(delta / 86400)}d ago`;
}

/**
 * A compact progress row in words, for example
 * `Loki · summary · working · Reproduced the flaky test · 2m ago`. A
 * `working` summary older than ten minutes reads Unknown: no fresh progress.
 */
export function progressLine(item, now) {
  if (item.state === "private" || item.state === "unknown") {
    return `${item.name} · ${item.state === "private" ? "private" : "unknown"} · ${item.reason || REASONS.stale}`;
  }
  // The panels' rule (`effectiveState`): working counts only while fresh at `now`.
  const summary = { state: item.state, source: "summary", at: item.at };
  const stale = effectiveState(summary, now).state === "unknown";
  return [item.name, "summary", stateWords(summary, now), stale ? null : item.text, age(item.at, now)].filter(Boolean).join(" · ");
}

/** A control row in words: `Avery paused all agents`. */
export function controlLine(item) {
  const who = item.role === "you" ? "You" : item.name;
  return item.action === "stop" ? `${who} paused all agents` : `${who} resumed the agents`;
}

/** The CLI call that publishes a stop or resume as the daemon's gateway. */
export function controlArgs({ channel, root, action }) {
  if (typeof channel !== "string" || !UUID.test(channel) || !key(root) || (action !== "stop" && action !== "resume")) {
    throw new Error("invalid thread control");
  }
  return ["--format", "json", "paseo", "thread-control", "--channel", channel, "--root", root, "--action", action];
}

/**
 * The roster of a thread for the footer strip, from the activity snapshot:
 * each person in their color with their agents and each agent's state in
 * words, plus the Meeting and Paused chips. Agents whose owner is not
 * verified group under Unverified.
 *
 * States are decided at `nowSecs`, the render time, by the panels' rule
 * (`rosterGroups`, `stateWords` and `effectiveState` in progress.mjs): a
 * `working` summary counts only while fresh, so a snapshot that stopped
 * refreshing never keeps showing working, and in a paused thread a working
 * agent shows `paused`. A missing `nowSecs` is never fresh. `paused` is the
 * snapshot's `thread.paused`, the human that `humanPause` found (a live
 * gateway's stop is its owner's); the roster never infers it.
 *
 * Other features add actions to it through two optional callbacks, both
 * asked only when there is a `viewer` (the pubkey the strip renders for):
 *
 * - `agentAction(agent, viewer)` returns `{ label, rpc, args }` or null: the
 *   one primary action of that agent's row.
 * - `addAction(thread, viewer)` returns `{ label, rpc }` or null: the "Add
 *   people or agents" entry.
 *
 * `rpc` is a `defineRpc` contract. An accepted action carries the `viewer`
 * it was returned for; the strip shows it only to that viewer. A callback
 * that throws or returns anything else adds nothing. Without callbacks the
 * roster is exactly what it was before them.
 */
export function roster(thread, { nowSecs, viewer = null, agentAction, addAction } = {}) {
  if (!thread) return null;
  const asking = typeof viewer === "string" && viewer !== "";
  const ask = (callback, ...input) => {
    if (!asking || typeof callback !== "function") return null;
    try {
      return callback(...input, viewer);
    } catch {
      return null;
    }
  };
  const paused = Boolean(thread.paused);
  const owners = new Map();
  for (const group of rosterGroups(thread.agents ?? [], nowSecs, paused)) {
    const agents = group.agents.map((agent) => {
      const entry = { pubkey: agent.pubkey, name: agent.name, words: stateWords(agent, nowSecs, paused), state: effectiveState(agent, nowSecs, paused).state };
      const action = rosterAction(ask(agentAction, agent), true);
      return action ? { ...entry, action: { ...action, viewer } } : entry;
    });
    owners.set(group.owner?.pubkey ?? "", { person: group.owner, agents, text: group.text });
  }
  const people = [];
  const seen = new Set();
  for (const person of thread.participants ?? []) {
    if (seen.has(person.pubkey) || (thread.agents ?? []).some((agent) => agent.pubkey === person.pubkey)) continue;
    seen.add(person.pubkey);
    const group = owners.get(person.pubkey);
    people.push({ pubkey: person.pubkey, name: person.name, agents: group?.agents ?? [], text: group?.text ?? person.name });
    owners.delete(person.pubkey);
  }
  for (const [ownerKey, group] of owners) {
    const person = group.person ?? { pubkey: ownerKey || null, name: "Unverified" };
    people.push({ pubkey: person.pubkey, name: person.name, agents: group.agents, text: group.text });
  }
  const list = { people, meeting: thread.meeting === true, paused: thread.paused ?? null };
  const add = rosterAction(ask(addAction, thread), false);
  if (add) list.add = { ...add, viewer };
  return list;
}

const MAX_LABEL = 64;

/**
 * A callback's action with only known fields, or null: a label of 1 to 64
 * characters, an RPC contract with a name, and for an agent action, plain
 * object `args` (default `{}`).
 */
function rosterAction(value, withArgs) {
  if (!value || typeof value !== "object") return null;
  const label = typeof value.label === "string" ? value.label.trim() : "";
  if (!label || label.length > MAX_LABEL) return null;
  if (!value.rpc || typeof value.rpc !== "object" || typeof value.rpc.name !== "string" || !value.rpc.name) return null;
  if (!withArgs) return { label, rpc: value.rpc };
  const args = value.args ?? {};
  if (typeof args !== "object" || Array.isArray(args)) return null;
  return { label, rpc: value.rpc, args };
}
