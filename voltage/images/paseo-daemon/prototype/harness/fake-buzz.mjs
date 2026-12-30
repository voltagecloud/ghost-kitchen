#!/usr/bin/env node
// A fake `buzz` CLI for the screenshot harness. It never contacts a relay.
//
// - `buzz acp-bridge ...` speaks ACP on stdio as a stand-in for the thread
//   bridge: on session/new or session/load with `_meta.buzz.threadItems`
//   it sends the items of fixtures/thread-items.json as `_buzz/thread_item`
//   extension notifications, and otherwise sends a synthetic plain text replay on load.
// - Every read the buzz-channels plugin server makes is answered from
//   fixtures/activity.json: the fake turns the snapshot into the signed-event
//   reads (`messages get`, `paseo speakers`, `paseo workspace activity`, ...)
//   from which server/activity.mjs computes the same snapshot.
// - Any other call is logged to $HARNESS_LOG as "unknown" and answers `[]`.
//
// Environment: HARNESS_FIXTURES (fixture directory), HARNESS_LOG (call log).
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const fixtures = process.env.HARNESS_FIXTURES || path.join(here, "fixtures");
const logFile = process.env.HARNESS_LOG || null;
const args = process.argv.slice(2);
const log = (kind, extra = "") => {
  if (logFile) appendFileSync(logFile, `${new Date().toISOString()} ${kind} buzz${extra ? ` ${extra}` : ""}\n`);
};
const nowSecs = () => Math.floor(Date.now() / 1000);
/** A negative fixture time is seconds before now. */
const abs = (at) => (Number.isInteger(at) && at <= 0 ? nowSecs() + at : at);
const readJson = (name) => JSON.parse(readFileSync(path.join(fixtures, name), "utf8"));
const out = (value) => { process.stdout.write(typeof value === "string" ? value : JSON.stringify(value)); process.exit(0); };
const fail = (message, code = 1) => { process.stderr.write(JSON.stringify({ error: "user_error", message }) + "\n"); process.exit(code); };
const flag = (name) => { const i = args.indexOf(name); return i >= 0 ? args[i + 1] : undefined; };
const flags = (name) => args.flatMap((arg, i) => (arg === name ? [args[i + 1]] : []));
const has = (...words) => words.every((word) => args.includes(word));

// ---------------------------------------------------------------- ACP bridge

function bridge() {
  log("acp");
  const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  const owner = flag("--owner") ?? "0".repeat(64);
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  let route = null;
  let structured = false;
  const sendItems = async (sessionId) => {
    let items = [];
    // `byRoot` holds the items of other threads; a loaded session's id is its thread root.
    try { const all = readJson("thread-items.json"); items = all.byRoot?.[sessionId] ?? all.items ?? []; } catch (error) { log("acp-error", String(error)); }
    for (const raw of items) {
      const { delayMs, ...item } = raw;
      if (delayMs) await sleep(delayMs);
      route ??= { channel: item.channel, root: item.root };
      send({ method: "_buzz/thread_item", params: { sessionId, item: { ...item, at: abs(item.at) } } });
    }
  };
  readline.createInterface({ input: process.stdin }).on("line", async (line) => {
    let message;
    try { message = JSON.parse(line); } catch { return; }
    const { id, method, params } = message;
    // Never record request data. session/load may carry MCP authorization.
    log("acp-request");
    if (id === undefined) return; // session/cancel and other notifications.
    const wants = params?._meta?.buzz?.threadItems === true;
    switch (method) {
      case "initialize":
        return send({ id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true }, authMethods: [] } });
      case "session/new": {
        const sessionId = randomUUID();
        send({ id, result: { sessionId } });
        if (wants) { await sleep(200); await sendItems(sessionId); }
        return;
      }
      case "session/load":
        // As the bridge does: replay the thread, then answer.
        log(wants ? "structured-load" : "plain-load");
        if (params.sessionId === "buzz-inbox") return send({ id, result: {} });
        structured = wants;
        if (wants) await sendItems(params.sessionId);
        else send({ method: "session/update", params: { sessionId: params.sessionId, update: {
          sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Synthetic plain thread replay" },
        } } });
        return send({ id, result: {} });
      case "session/prompt": {
        if (params.sessionId === "buzz-inbox") {
          if (!params.prompt[0].text.startsWith("/sync ")) throw new Error("expected local inbox sync");
          log("inbox-sync");
          send({ method: "session/update", params: { sessionId: params.sessionId, update: {
            sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Synthetic inbox notification" },
          } } });
          return send({ id, result: { stopReason: "end_turn" } });
        }
        if (params.sessionId === firstRoute().root) log("root-prompt");
        log("acp-prompt");
        if (structured && process.env.HARNESS_LIVE_REPLY === "1") {
          const speaker = readJson("thread-items.json").items[0];
          if (params.sessionId !== speaker.root) throw new Error("wrong prompt destination");
          send({ method: "_buzz/thread_item", params: { sessionId: params.sessionId,
            item: { ...speaker, id: "f".repeat(64), body: "Synthetic live reply", at: nowSecs() } } });
        }
        return send({ id, result: { stopReason: "end_turn" } });
      }
      case "session/set_model":
      case "session/set_mode":
      case "session/set_config_option":
      case "session/close":
        return send({ id, result: {} });
      default:
        log("acp-unknown");
        return send({ id, error: { code: -32601, message: `fake bridge: unsupported ${method}` } });
    }
  });
}

function firstRoute() {
  try {
    const [item] = readJson("thread-items.json").items;
    return { channel: item.channel, root: item.root };
  } catch { return { channel: "11111111-1111-4111-8111-111111111111", root: "0".repeat(64) }; }
}

// ---------------------------------------------------------------- CLI reads

/** A deterministic 64-hex event id. */
const eventId = (...parts) => createHash("sha256").update(parts.join("/")).digest("hex");
const KIND_CHAT = 9;
const STATES = new Set(["working", "waiting", "blocked", "needs-you", "stopped"]);

/**
 * The world the snapshot implies: per channel its events, the speaker answer
 * of each attested event, which owners are public, and every name.
 */
function world() {
  const snapshot = readJson("activity.json");
  const names = new Map();
  const name = (person) => { if (person?.pubkey && person.name) names.set(person.pubkey, person.name); };
  const channels = [];
  const speakers = new Map();
  const publicity = new Map(); // `${channel}/${owner}` -> boolean
  const members = new Map(); // channel -> Map(pubkey -> role)
  for (const channel of snapshot.channels ?? []) {
    const C = channel.channel;
    const roster = new Map([[snapshot.viewer, "member"]]);
    const events = [];
    // Harness extension: `quiet` threads are older than the 7-day read (`ageSecs`), so only `messages thread` returns them.
    for (const thread of [...(channel.threads ?? []), ...(channel.older ?? []), ...(channel.quiet ?? [])]) {
      const root = thread.root;
      const starter = thread.starter ?? thread.participants?.[0];
      const base = nowSecs() - (thread.ageSecs ?? 3600);
      const reply = (pubkey, at, content, extra = []) => ({
        id: eventId(C, root, "reply", pubkey, content), pubkey, kind: KIND_CHAT, created_at: at, content,
        tags: [["h", C], ["e", root, "", "reply"], ...extra], sig: "0".repeat(128),
      });
      events.push({ id: root, pubkey: starter.pubkey, kind: KIND_CHAT, created_at: base, content: thread.rootPreview || "Thread",
        tags: [["h", C], ["paseo-workspace", channel.slug ?? channel.directory]], sig: "0".repeat(128) });
      name(starter); roster.set(starter.pubkey, "member");
      (thread.participants ?? []).forEach((person, index) => {
        name(person); roster.set(person.pubkey, "member");
        if (person.pubkey !== starter.pubkey) events.push(reply(person.pubkey, base + 60 * (index + 1), thread.lastPreview || "Looking."));
      });
      for (const agent of thread.agents ?? []) {
        name(agent); name(agent.owner); roster.set(agent.pubkey, "bot");
        if (agent.owner) roster.set(agent.owner.pubkey, roster.get(agent.owner.pubkey) ?? "member");
        const owner = agent.owner?.pubkey ?? null;
        const verified = owner !== null && !(agent.state === "unknown" && agent.reason === "unverified agent");
        const auth = ["auth", owner ?? "f".repeat(64), "", "0".repeat(128)];
        const at = abs(agent.at ?? -60);
        let event;
        if (STATES.has(agent.state) || (agent.state === "unknown" && !verified) || agent.state === "private") {
          // A progress summary: state and text exactly as the snapshot says.
          const state = STATES.has(agent.state) ? agent.state : "working";
          const text = agent.text || "Working";
          event = reply(agent.pubkey, at, text, [["buzz-progress", "1", state, ""], auth]);
          event.tags = [["h", C], ["e", root, "", "reply"], ["buzz-progress", "1", state, ""], auth];
        } else {
          // Unknown, no fresh progress: an attested plain message and no summary.
          event = reply(agent.pubkey, at, agent.text || "On it.", [auth]);
        }
        events.push(event);
        speakers.set(event.id, { id: event.id, agent: verified, owner: verified ? owner : null });
        if (owner) {
          const key = `${C}/${owner}`;
          publicity.set(key, (publicity.get(key) ?? true) && agent.state !== "private");
        }
      }
      // The viewer's own Pause all / Resume (`thread-control`), once the relay
      // "has" it: HARNESS_CONTROL_LAG_SECS after it was sent, so the footer's
      // pending state shows until a later snapshot carries it.
      const control = viewerControl(root);
      if (control) thread.paused = control.action === "stop" ? { pubkey: snapshot.viewer, name: nameOfViewer(snapshot) } : null;
      if (thread.paused?.pubkey) {
        name(thread.paused); roster.set(thread.paused.pubkey, "member");
        events.push({ id: eventId(C, root, "stop"), pubkey: thread.paused.pubkey, kind: KIND_CHAT, created_at: thread.ageSecs ? base + 600 : nowSecs() - 30, content: "Paused all agents",
          tags: [["h", C], ["e", root, "", "reply"], ["buzz-thread-control", "1", "stop"]], sig: "0".repeat(128) });
      }
    }
    // Harness extension: `roles` on a channel overrides member roles, e.g. a guest.
    for (const [pubkey, role] of Object.entries(channel.roles ?? {})) roster.set(pubkey, role);
    members.set(C, roster);
    channels.push({ ...channel, events });
  }
  return { snapshot, names, channels, speakers, publicity, members };
}

const statePath = () => (process.env.HARNESS_STATE ? path.join(process.env.HARNESS_STATE, "controls.json") : null);
function viewerControl(root) {
  try {
    const controls = JSON.parse(readFileSync(statePath(), "utf8")).filter((c) => c.root === root);
    const lag = Number(process.env.HARNESS_CONTROL_LAG_SECS ?? 20);
    const seen = controls.filter((c) => nowSecs() - c.at >= lag);
    return seen.at(-1) ?? null;
  } catch { return null; }
}
function nameOfViewer(snapshot) {
  for (const channel of snapshot.channels ?? []) for (const thread of channel.threads ?? []) {
    for (const person of thread.participants ?? []) if (person.pubkey === snapshot.viewer) return person.name;
  }
  return "You";
}

function reads() {
  const w = world();
  const viewer = w.snapshot.viewer;
  const gateway = w.snapshot.gateway ?? "e".repeat(64);
  const channelOf = (id) => w.channels.find((channel) => channel.channel.toLowerCase() === String(id ?? "").toLowerCase());
  const profile = (pubkey) => ({ pubkey, display_name: w.names.get(pubkey) ?? null, name: w.names.get(pubkey) ?? null });

  // `buzz paseo workspace list --owner X [--with-shared]`
  if (has("paseo", "workspace", "list")) {
    log("ok");
    const workspaces = w.channels.map((c) => ({ directory: c.directory, channel: c.channel, name: c.name, slug: c.slug ?? c.directory }));
    const owned = workspaces.filter(c => !c.directory.startsWith("@"));
    const shared = workspaces.filter(c => c.directory.startsWith("@"));
    return out(args.includes("--with-shared") ? { workspaces: owned, shared } : owned);
  }
  // `buzz paseo workspace activity --channel C --owner O...`
  if (has("paseo", "workspace", "activity")) {
    log("ok");
    const C = flag("--channel");
    return out({ channel: C, owners: flags("--owner").map((owner) => ({ owner, public: w.publicity.get(`${C}/${owner}`) ?? false })) });
  }
  // `buzz --format json paseo speakers --channel C --owner X --event id...`
  if (has("paseo", "speakers")) {
    log("ok");
    const channel = channelOf(flag("--channel"));
    return out(flags("--event").map((id) => {
      if (w.speakers.has(id)) return w.speakers.get(id);
      const event = channel?.events.find((candidate) => candidate.id === id);
      return event ? { id, agent: false, owner: null, author: event.pubkey, content: event.content } : null;
    }).filter(Boolean));
  }
  // `buzz --format json paseo channel-members show [--owner=X]`
  if (has("paseo", "channel-members", "show")) {
    log("ok");
    const identities = new Map();
    const channels = w.channels.map((c) => ({
      channel_id: c.channel, name: c.name,
      members: [...w.members.get(c.channel)].map(([pubkey, role]) => {
        identities.set(pubkey, { pubkey, name: w.names.get(pubkey) ?? null, community: true,
          class: pubkey === viewer ? "self" : role === "bot" ? "agent" : "person" });
        return { pubkey, role };
      }),
    }));
    return out({ community_known: true, channels, identities: [...identities.values()] });
  }
  // `buzz --format json|compact users get [--pubkey P...]`
  if (has("users", "get")) {
    log("ok");
    const keys = flags("--pubkey");
    return out(keys.length === 0 ? [{ pubkey: gateway, display_name: "Paseo gateway" }] : keys.map(profile));
  }
  // `buzz --format json messages get --channel C --since S --limit N [--before B]`
  if (has("messages", "get")) {
    log("ok");
    const channel = channelOf(flag("--channel"));
    const since = Number(flag("--since") ?? 0), before = flag("--before") === undefined ? Infinity : Number(flag("--before"));
    return out((channel?.events ?? []).filter((e) => e.created_at >= since && e.created_at <= before).sort((a, b) => b.created_at - a.created_at));
  }
  // `buzz --format json messages thread --channel C --event ROOT [--limit N]`
  if (has("messages", "thread")) {
    log("ok");
    const channel = channelOf(flag("--channel"));
    const root = flag("--event");
    const events = (channel?.events ?? []).filter((e) => e.id === root || e.tags.some((t) => t[0] === "e" && t[1] === root));
    return out(events.sort((a, b) => a.created_at - b.created_at));
  }
  // Match the CLI parser. Only the named channel option is valid.
  if (has("channels", "members")) {
    log("ok");
    const id = flag("--channel");
    if (!id) return fail("expected --channel <UUID>");
    const roster = w.members.get(channelOf(id)?.channel) ?? new Map();
    if (process.env.HARNESS_STATE && existsSync(path.join(process.env.HARNESS_STATE, "viewer-guest"))) roster.set(viewer, "guest");
    return out([...roster].map(([pubkey, role]) => ({ pubkey, role })));
  }
  // The delegated-work watch: no worker turn is known.
  if (has("agents", "turn")) { log("ok"); return out({ status: "pending" }); }
  // `buzz paseo delegation --owner=X`: no grant, so the create form stays a request.
  if (has("paseo", "delegation")) { log("ok"); return out({}); }
  // The inbox needs `buzz paseo inbox --watch`; report it unsupported.
  // `buzz paseo inbox --owner X --watch`: the mentions of inbox.json, then stay connected.
  if (has("paseo", "inbox") && args.includes("--help")) {
    log("ok");
    return out("Usage: buzz paseo inbox [--owner <hex>] [--watch]\n\nCommands:\n  read  Mark a thread read\n");
  }
  if (has("paseo", "inbox", "read")) { log("ok"); return out({ ok: true }); }
  if (has("paseo", "inbox")) {
    let items = [];
    try { items = readJson("inbox.json").items ?? []; } catch { /* No mentions. */ }
    log("ok", `(inbox: ${items.length})`);
    process.stdout.write(JSON.stringify({ type: "status", status: "connected", message: "" }) + "\n");
    for (const item of items) {
      const at = abs(item.latest_event_time);
      process.stdout.write(JSON.stringify({ type: "thread", ...item, latest_event_time: at,
        ...(item.owner_mention ? { owner_mention: { ...item.owner_mention, event_time: abs(item.owner_mention.event_time) } } : {}) }) + "\n");
    }
    setInterval(() => {}, 1 << 30);
    return;
  }
  // `buzz --format json paseo linked-read --owner=O --channel=C --request=R`: the relay's joint
  // posting decision. A `linked-revoked` file in HARNESS_STATE stands in for a withdrawn grant.
  if (has("paseo", "linked-read")) {
    const value = (name) => args.find((arg) => arg.startsWith(name + "="))?.slice(name.length + 1);
    if (process.env.HARNESS_STATE && existsSync(path.join(process.env.HARNESS_STATE, "linked-revoked"))) {
      log("ok", "(linked-read denied)");
      return fail("linked read unavailable", 3);
    }
    log("ok", "(linked-read)");
    return out({ owner: value("--owner"), channel: value("--channel"), request: value("--request"), gateway, allowed: true });
  }
  if (has("paseo", "thread-control")) {
    const root = flag("--root"), action = flag("--action");
    let controls = [];
    try { controls = JSON.parse(readFileSync(statePath(), "utf8")); } catch { /* First. */ }
    controls.push({ root, action, at: nowSecs() });
    writeFileSync(statePath(), JSON.stringify(controls));
    log("ok", `(${action})`);
    return out({ accepted: true, action });
  }
  log("unknown");
  return out("[]");
}

if (args[0] === "acp-bridge") bridge();
else reads();
