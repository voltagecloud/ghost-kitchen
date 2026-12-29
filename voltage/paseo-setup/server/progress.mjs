// Progress summaries and thread controls in public workspaces: the reader
// rule the Paseo panels apply (voltage/paseo-public-workspaces.md, Decision 2
// and Decision 5). It mirrors `buzz_sdk::progress` (`parse`, `status`,
// `read_thread`), so the panels show what the harness and the CLI show.
//
// This module only parses and decides. Signatures and NIP-OA attestations are
// verified by the buzz CLI (`buzz paseo speakers`), and whether an owner is
// public in a channel by `buzz paseo workspace activity`, which applies
// `buzz_sdk::workspace_activity::is_public_owner`. The caller passes their
// answers in, and a missing answer never makes a row look live.
//
// voltage/paseo-setup/server/progress.mjs is a byte-for-byte copy for the
// thread agents panel: the two plugins ship as separate directories.
// test-progress.mjs fails when the copies differ.

/** Tag of a progress summary: `["buzz-progress", "1", <state>, <work item or "">]`. */
export const PROGRESS_TAG = "buzz-progress";
/** Tag of a thread stop or resume: `["buzz-thread-control", "1", "stop" | "resume"]`. */
export const CONTROL_TAG = "buzz-thread-control";
/**
 * Tags whose events are not people's messages. Readers leave them out of
 * message budgets, counts and previews before any limit applies.
 */
export const TAGGED = Object.freeze([PROGRESS_TAG, CONTROL_TAG, "buzz-approval", "buzz-board"]);
const TAGGED_SET = new Set(TAGGED);
export const VERSION = "1";
/** A `working` summary older than this shows as Unknown (decision D5). */
export const FRESH_SECS = 600;
/** Clock skew tolerated for a summary dated in the future. */
export const FUTURE_SKEW_SECS = 60;
export const MAX_TEXT_CHARS = 280;
const MAX_WORK_ITEM_CHARS = 128;
/** The states a summary reports, in wire order. */
export const STATES = Object.freeze(["working", "waiting", "blocked", "needs-you", "stopped"]);
/** Why a row shows Unknown or private, as the panels show it. */
export const REASONS = Object.freeze({
  stale: "no fresh progress",
  unverified: "unverified agent",
  private: "owner keeps activity private",
});

const HEX64 = /^[0-9a-f]{64}$/i;
const CANONICAL_UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
// Rust `char::is_control`: the Cc category.
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/u;

const tagsOf = (event) => (Array.isArray(event?.tags) ? event.tags.filter(Array.isArray) : []);
const named = (event, name) => tagsOf(event).filter((tag) => tag[0] === name);

/** Whether `event` carries any tag of [`TAGGED`], valid or not. */
export function isTagged(event) {
  return tagsOf(event).some((tag) => TAGGED_SET.has(tag[0]));
}

/** `buzz_sdk::progress::validate_text`: the content rules of a summary. */
export function validText(text) {
  if (typeof text !== "string" || text.trim() === "") return false;
  if (Array.from(text).length > MAX_TEXT_CHARS) return false;
  if (text.includes("@")) return false;
  if (text.replace(/[A-Z]/g, (c) => c.toLowerCase()).includes("nostr:")) return false;
  return !text.includes("```") && !text.includes("~~~");
}

const validWorkItem = (item) => Array.from(item).length <= MAX_WORK_ITEM_CHARS && !/\s/u.test(item) && !CONTROL_CHARS.test(item);

/**
 * The thread root of a direct reply: the id of the event's only `e` tag when it is
 * marked `reply` (Ghost Kitchen's direct reply) or `root` (NIP-10), lowercase; otherwise null.
 */
export function markedRoot(event) {
  const roots = named(event, "e");
  if (roots.length !== 1 || (roots[0][3] !== "reply" && roots[0][3] !== "root")) return null;
  return typeof roots[0][1] === "string" && HEX64.test(roots[0][1]) ? roots[0][1].toLowerCase() : null;
}

/** Exactly one `h` tag with a canonical channel id, else null. */
function channelOf(event) {
  const tags = named(event, "h");
  return tags.length === 1 && typeof tags[0][1] === "string" && CANONICAL_UUID.test(tags[0][1]) ? tags[0][1] : null;
}

/**
 * Parse a summary by `buzz_sdk::progress::parse`, without the signature and
 * attestation checks that the CLI makes. Returns
 * - `{ type: "none" }` without a progress tag;
 * - `{ type: "malformed" }` when a format rule fails (readers ignore it);
 * - `{ type: "unattested", agent, channel, root }` without exactly one `auth` tag;
 * - `{ type: "summary", summary }` otherwise. The summary still counts only
 *   after the CLI verifies its attestation.
 */
export function parseSummary(event) {
  const progress = named(event, PROGRESS_TAG);
  if (progress.length === 0) return { type: "none" };
  const malformed = { type: "malformed" };
  const [tag] = progress;
  if (progress.length !== 1 || tag.length !== 4 || tag.some((value) => typeof value !== "string")) return malformed;
  if (tag[1] !== VERSION || !STATES.includes(tag[2])) return malformed;
  if (tag[3] !== "" && !validWorkItem(tag[3])) return malformed;
  if (event.kind !== 9) return malformed;
  const channel = channelOf(event);
  const root = markedRoot(event);
  if (channel === null || root === null || !validText(event.content)) return malformed;
  if (typeof event.id !== "string" || !HEX64.test(event.id) || typeof event.pubkey !== "string" || !HEX64.test(event.pubkey)) return malformed;
  const agent = event.pubkey.toLowerCase();
  if (named(event, "auth").length !== 1) return { type: "unattested", agent, channel, root };
  return {
    type: "summary",
    summary: {
      id: event.id.toLowerCase(), agent, channel, root, state: tag[2], workItem: tag[3] || null,
      text: event.content, at: Number(event.created_at) || 0,
    },
  };
}

/** `buzz_sdk::progress::status`: `working` counts only while fresh; other states show as reported. */
export function summaryStatus(summary, now) {
  const fresh = summary.at <= now + FUTURE_SKEW_SECS && Math.max(0, now - summary.at) <= FRESH_SECS;
  return summary.state === "working" && !fresh ? { state: "unknown", reason: REASONS.stale } : { state: summary.state, reason: "" };
}

/** A thread stop or resume: `{ action, root, pubkey, at, id }`, or null for anything else. */
export function parseControl(event) {
  const tags = named(event, CONTROL_TAG);
  if (tags.length !== 1) return null;
  const [tag] = tags;
  if (tag.length !== 3 || tag[1] !== VERSION || (tag[2] !== "stop" && tag[2] !== "resume")) return null;
  const root = markedRoot(event);
  if (event?.kind !== 9 || root === null || typeof event.id !== "string" || typeof event.pubkey !== "string") return null;
  return { action: tag[2], root, pubkey: event.pubkey.toLowerCase(), at: Number(event.created_at) || 0, id: event.id.toLowerCase() };
}

/** Each person can resume a thread at most once in this many seconds. */
export const RESUME_INTERVAL_SECS = 60;

/** The order controls decide in (> 0: `a` after `b`): newer, then stop over resume, then the lower id. */
const decidesOver = (a, b) => (a.at - b.at) || ((a.action === "stop") - (b.action === "stop")) || (a.id < b.id ? 1 : a.id > b.id ? -1 : 0);

/**
 * The pause state from a thread's controls, `buzz_sdk::thread_control::paused_by`:
 * a stop always takes effect, and a stop and a resume with the same
 * `created_at` resolve to stop. After the newest stop, the first resume that
 * counts resumes the thread. A resume does not count when the same person
 * (`pubkey`, the human a control counts as) sent another resume less than
 * [`RESUME_INTERVAL_SECS`] before it, or when the read has not every control
 * from that interval: `completeFrom` is the second from which it has them
 * all. Returns the stop, or null when the thread is not paused. Both rules
 * run `crates/buzz-sdk/src/thread_control_vectors.json`.
 */
export function pauseOf(controls, completeFrom = 0) {
  let stop = null;
  for (const control of controls) if (control.action === "stop" && (stop === null || decidesOver(control, stop) > 0)) stop = control;
  if (stop === null) return null;
  const counts = (resume) => {
    const earliest = Math.max(0, resume.at - (RESUME_INTERVAL_SECS - 1));
    return completeFrom <= earliest && !controls.some((other) => other.action === "resume" && other.id !== resume.id
      && other.pubkey === resume.pubkey && other.at >= earliest && decidesOver(resume, other) > 0);
  };
  return controls.some((control) => control.action === "resume" && decidesOver(control, stop) > 0 && counts(control)) ? null : stop;
}

/** Whether a thread is a meeting: agents of two or more owners participate. */
export function isMeeting(agents) {
  return new Set(agents.map((agent) => agent.owner?.pubkey ?? agent.owner).filter(Boolean)).size >= 2;
}

/**
 * Per thread root, per agent key, the evidence a reader verifies: the
 * newest well-formed summary, the newest message with one `auth` tag, and
 * whether a summary without an attestation was posted. `rootOf` gives a
 * people's message's thread (NIP-10); a summary's thread is its root tag.
 */
export function agentEvidence(events, channel, rootOf) {
  const threads = new Map();
  const entry = (root, agent) => {
    let agents = threads.get(root);
    if (!agents) threads.set(root, agents = new Map());
    let found = agents.get(agent);
    if (!found) agents.set(agent, found = { summary: null, message: null, unattested: false });
    return found;
  };
  const newer = (a, b) => b === null || a.at > b.at || (a.at === b.at && a.id > b.id);
  const wanted = channel.toLowerCase();
  for (const event of events) {
    if (!event || typeof event.id !== "string" || !HEX64.test(event.id) || typeof event.pubkey !== "string" || !HEX64.test(event.pubkey)) continue;
    const parsed = parseSummary(event);
    if (parsed.type === "summary") {
      if (parsed.summary.channel !== wanted) continue;
      const found = entry(parsed.summary.root, parsed.summary.agent);
      if (newer(parsed.summary, found.summary)) found.summary = parsed.summary;
    } else if (parsed.type === "unattested") {
      if (parsed.channel === wanted) entry(parsed.root, parsed.agent).unattested = true;
    } else if (parsed.type === "none" && !isTagged(event) && named(event, "auth").length === 1) {
      const message = { id: event.id.toLowerCase(), at: Number(event.created_at) || 0 };
      const found = entry(rootOf(event), event.pubkey.toLowerCase());
      if (newer(message, found.message)) found.message = message;
    }
  }
  return threads;
}

/** The event a reader verifies for one agent's evidence: its newest summary, else its newest attested message. */
export const evidenceEvent = (found) => found.summary?.id ?? found.message?.id ?? null;

/**
 * The agents of one thread by the reader rule, from `agentEvidence`.
 * `checked(id)` is the CLI's answer for an event: `{ agent, owner }`, or
 * undefined while unknown. `isPublic(owner)` must be false unless a read
 * said public. A key whose summary fails verification shows Unknown:
 * unverified agent; a key whose plain message fails is a person, not an
 * agent; a key not checked yet is left out until it is.
 */
export function threadAgents(agents, { checked, isPublic, now }) {
  const rows = [];
  for (const [pubkey, found] of agents ?? []) {
    const id = evidenceEvent(found);
    const answer = id === null ? undefined : checked(id);
    if (id !== null && answer === undefined) continue;
    const owner = answer?.agent && typeof answer.owner === "string" ? answer.owner : null;
    if (owner === null) {
      if (found.summary || found.unattested) rows.push({ pubkey, owner: null, state: "unknown", reason: REASONS.unverified, source: null, at: null, text: "" });
      continue;
    }
    const sharing = isPublic(owner);
    if (sharing !== true && sharing !== false) {
      rows.push({ pubkey, owner, state: "unknown", reason: "sharing unavailable", source: null, at: null, text: "" });
    } else if (!sharing) {
      rows.push({ pubkey, owner, state: "private", reason: REASONS.private, source: null, at: null, text: "" });
    } else if (!found.summary) {
      rows.push({ pubkey, owner, state: "unknown", reason: REASONS.stale, source: null, at: null, text: "" });
    } else {
      const { state, reason } = summaryStatus(found.summary, now);
      rows.push({ pubkey, owner, state, reason, source: "summary", at: found.summary.at, summaryId: found.summary.id, text: found.summary.text });
    }
  }
  return rows.sort((a, b) => (a.owner ?? "~").localeCompare(b.owner ?? "~") || a.pubkey.localeCompare(b.pubkey));
}

/**
 * Parse `buzz paseo workspace activity` output for `channel`: the owners it
 * reports public. An owner counts only with one explicit boolean. Missing or malformed
 * answers leave sharing unknown and suppress progress.
 */
export function publicOwners(output, channel, owners) {
  const result = new Map();
  if (!output || typeof output !== "object" || typeof output.channel !== "string"
    || output.channel.toLowerCase() !== channel.toLowerCase() || !Array.isArray(output.owners)) return result;
  for (const owner of owners) {
    const entries = output.owners.filter((entry) => entry?.owner === owner);
    if (entries.length === 1 && typeof entries[0].public === "boolean") result.set(owner, entries[0].public);
  }
  return result;
}

/**
 * `buzz paseo speakers` rows as `{ agent, owner }` answers by event id. A
 * malformed row is left out (unknown), never read as an agent.
 */
export function speakerAnswers(rows) {
  const answers = new Map();
  if (!Array.isArray(rows)) return answers;
  for (const row of rows) {
    if (!row || typeof row.id !== "string" || !HEX64.test(row.id) || typeof row.agent !== "boolean") continue;
    const owner = row.agent && typeof row.owner === "string" && HEX64.test(row.owner) ? row.owner.toLowerCase() : null;
    answers.set(row.id.toLowerCase(), { agent: owner !== null, owner });
  }
  return answers;
}

/**
 * Who passes the human test of Decision 5 in `channel`, from `buzz paseo
 * channel-members show` output, as a map from each signing key that counts
 * to the human it counts as: `{ pubkey, name }`.
 *
 * Step 1 resolves the signer: a gateway whose delegation the CLI reports
 * `live` (exactly one owner delegates it now) counts as that `owner`; a
 * gateway that is not live counts as nobody. Any other key stays itself.
 * The CLI classes a delegated key as a gateway on every daemon, the reading
 * key included, so `self` is never a gateway and every daemon resolves a
 * signer alike. Steps 2 and 3 then apply to the resolved key: classed as a
 * person (or the reading key itself), on the relay-signed NIP-43 community
 * member list, and on the channel's relay-signed roster in a role other
 * than `bot`. A gateway signer must also be on the roster, not as `bot`.
 * The CLI classes any key whose profile carries an owner attestation, or
 * that an owner lists as its agent, as an agent; an agent is never human.
 * Malformed output, an unknown community list or roster, a duplicated key,
 * or a channel the output does not list gives no humans: a failed read
 * never makes a control count.
 */
export function humanMembers(output, channel) {
  const humans = new Map();
  if (!output || typeof output !== "object" || output.community_known !== true
    || !Array.isArray(output.channels) || !Array.isArray(output.identities)) return humans;
  const views = output.channels.filter((view) => typeof view?.channel_id === "string" && view.channel_id.toLowerCase() === channel.toLowerCase());
  if (views.length !== 1 || !Array.isArray(views[0].members)) return humans;
  const roles = new Map(), classes = new Map(), twice = new Set();
  const add = (map, key, value) => {
    if (typeof key !== "string" || !HEX64.test(key)) return;
    const lower = key.toLowerCase();
    if (map.has(lower)) twice.add(lower);
    map.set(lower, value);
  };
  for (const member of views[0].members) add(roles, member?.pubkey, member?.role);
  for (const identity of output.identities) add(classes, identity?.pubkey, identity);
  const listed = (key) => !twice.has(key) && typeof roles.get(key) === "string" && roles.get(key) !== "bot";
  // A gateway counts as its owner only when its own profile names that owner
  // (`bound`) and the owner delegates it live. A key that only other keys'
  // delegation heads name is not bound, so it is judged as itself: nobody can
  // take a person's stops away by naming their key (#412 review B1).
  const isGateway = (identity) => identity?.class === "gateway" || identity?.class === "own_gateway";
  const human = (key) => {
    const identity = classes.get(key);
    const asPerson = identity?.class === "person" || identity?.class === "self" || (isGateway(identity) && identity.bound !== true);
    return listed(key) && asPerson && identity.community === true;
  };
  for (const [key, identity] of classes) {
    let principal = key;
    if (isGateway(identity) && identity.bound === true) {
      if (!listed(key) || identity.live !== true || typeof identity.owner !== "string" || !HEX64.test(identity.owner)) continue;
      principal = identity.owner.toLowerCase();
    }
    if (!human(principal)) continue;
    const name = classes.get(principal).name;
    humans.set(key, { pubkey: principal, name: typeof name === "string" && name !== "" ? name : null });
  }
  return humans;
}

/**
 * The pause state of a thread from its `controls` and the `humans` of
 * `humanMembers`: only controls whose signer counts, each as the human it
 * counts as, so a live gateway's stop is its owner's and its resumes share
 * the owner's limit. `completeFrom` is as `pauseOf` takes it. Returns the
 * deciding stop with `pubkey` and `name` (null when unknown) of that human
 * and its `signer`, or null when not paused.
 */
export function humanPause(controls, humans, completeFrom = 0) {
  const counted = controls.filter((control) => humans.has(control.pubkey))
    .map((control) => ({ ...control, signer: control.pubkey, ...humans.get(control.pubkey) }));
  return pauseOf(counted, completeFrom);
}

/**
 * An agent's state now, the one rule every view applies at render time: a
 * `working` summary counts only while it is fresh at `nowSecs`
 * (`summaryStatus`), so a snapshot that stopped refreshing never keeps
 * showing working. In a `paused` thread a working agent shows `paused`.
 * A missing `nowSecs` is never fresh.
 */
export function effectiveState(agent, nowSecs, paused = false) {
  if (agent.state !== "working") return { state: agent.state, reason: agent.reason ?? "" };
  const status = agent.source === "summary" ? summaryStatus(agent, nowSecs) : { state: "unknown", reason: REASONS.stale };
  return status.state === "working" && paused ? { state: "paused", reason: "" } : status;
}

/** The state of an agent in words at `nowSecs`, for roster lines and screen readers. */
export function stateWords(agent, nowSecs, paused = false) {
  const { state, reason } = effectiveState(agent, nowSecs, paused);
  switch (state) {
    case "needs-you": return "waiting on a decision";
    case "stopped": return "idle";
    case "unknown": return `unknown: ${reason || REASONS.stale}`;
    default: return state;
  }
}

/**
 * The roster line of a thread as text at `nowSecs`, one group per owner,
 * for example `Avery: Atlas private · Sam: Scout working, Probe idle`.
 * Agents whose owner is not verified group under `Unverified`.
 */
export function rosterGroups(agents, nowSecs, paused = false) {
  const groups = new Map();
  for (const agent of agents ?? []) {
    const key = agent.owner?.pubkey ?? "";
    if (!groups.has(key)) groups.set(key, { owner: agent.owner ?? null, agents: [] });
    groups.get(key).agents.push(agent);
  }
  return [...groups.values()].map((group) => ({
    ...group,
    text: `${group.owner?.name ?? "Unverified"}: ${group.agents.map((agent) => `${agent.name} ${stateWords(agent, nowSecs, paused)}`).join(", ")}`,
  }));
}
export const rosterLine = (agents, nowSecs, paused = false) => rosterGroups(agents, nowSecs, paused).map((group) => group.text).join(" · ");
