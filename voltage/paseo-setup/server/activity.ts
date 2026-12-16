import { spawn } from "node:child_process";
import { threadActivity } from "../shared/activity";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { MARKER_TTL_MS, createModel, inThread } from "./activity-model.mjs";
import { agentEvidence, evidenceEvent, humanMembers, humanPause, parseControl, publicOwners, speakerAnswers, threadAgents } from "./progress.mjs";

const LINK = /^buzz:\/\/message\?channel=([0-9a-f-]{36})&id=([0-9a-f]{64})$/;
const HEX = /^[0-9a-f]{64}$/;
// Bounded finite helper; errors are propagated to the subscription.
function read(args: string[], signal: AbortSignal): Promise<unknown> {
  if (signal.aborted) return Promise.reject(new Error("Activity discovery stopped"));
  return new Promise((resolve, reject) => {
    const child = spawn("buzz", ["--format", "json", ...args], { stdio: ["ignore", "pipe", "ignore"] });
    let output = "", failed = false;
    const kill = () => { failed = true; child.kill("SIGKILL"); };
    const timer = setTimeout(kill, 15000);
    signal.addEventListener("abort", kill, { once: true });
    if (signal.aborted) kill();
    child.stdout.on("data", chunk => { output += chunk; if (output.length > 512 * 1024) kill(); });
    // Errors do not release the concurrency slot until the child has closed.
    child.on("error", () => { failed = true; });
    child.on("close", code => {
      clearTimeout(timer); signal.removeEventListener("abort", kill);
      if (failed || code !== 0) reject(new Error("Ghost Kitchen activity discovery failed"));
      else { try { resolve(JSON.parse(output)); } catch { reject(new Error("Invalid activity discovery response")); } }
    });
  });
}

type Answer = { agent: boolean; owner: string | null };
type Event = { id: string; kind: number; pubkey: string; created_at?: number; content?: string; tags: string[][] };
type Profile = { pubkey: string; bot?: boolean; name?: string; display_name?: string };
/** Events per `buzz paseo speakers` call (as the channels plugin), and answers kept. */
const SPEAKER_BATCH = 8, MAX_CHECKED = 2048, OWNER_BATCH = 16, PUBLIC_TTL_MS = MARKER_TTL_MS;
// Speaker answers by event id: a signed event's attestation does not change.
const checked = new Map<string, Answer>();
// Per channel and owner, whether `buzz paseo workspace activity` said public, and when.
const publicity = new Map<string, { public: boolean; at: number }>();

/**
 * Progress summaries of a thread by the reader rule (voltage/paseo-public-workspaces.md,
 * Decision 2): the CLI verifies each agent's NIP-OA attestation and its
 * owner's public marker; a failed check leaves the agent unknown or private,
 * never live. Returns the agents' rows and who paused the thread.
 */
export async function threadProgress(events: Event[], profiles: Profile[], channel: string, root: string, signal: AbortSignal,
  reader: (args: string[], signal: AbortSignal) => Promise<unknown> = read, now = Date.now, completeFrom = 0) {
  const evidence = agentEvidence(events, channel, (event: Event) => (inThread(event, channel, root) ? root : "")).get(root) ?? new Map();
  const wanted = [...evidence.values()].map(evidenceEvent).filter((id): id is string => typeof id === "string" && !checked.has(id));
  for (let index = 0; index < wanted.length && index < 64; index += SPEAKER_BATCH) {
    const batch = wanted.slice(index, index + SPEAKER_BATCH);
    try {
      const answers = speakerAnswers(await reader(["paseo", "speakers", "--channel", channel, ...batch.flatMap(id => ["--event", id])], signal));
      for (const [id, answer] of answers) {
        if (!batch.includes(id)) continue;
        if (checked.size >= MAX_CHECKED) checked.delete(checked.keys().next().value as string);
        checked.set(id, answer);
      }
    } catch { /* Unchecked agents stay out until a later discovery checks them. */ }
  }
  const answerOf = (id: string) => checked.get(id);
  const owners = [...new Set([...evidence.values()].map(found => answerOf(evidenceEvent(found) ?? "")).filter(a => a?.agent).map(a => a!.owner as string))];
  const key = (owner: string) => `${channel}/${owner}`;
  const due = owners.filter(owner => { const known = publicity.get(key(owner)); return !known || now() - known.at >= PUBLIC_TTL_MS; });
  for (let index = 0; index < due.length; index += OWNER_BATCH) {
    const batch = due.slice(index, index + OWNER_BATCH);
    let output: unknown = null;
    try { output = await reader(["paseo", "workspace", "activity", "--channel", channel, ...batch.flatMap(o => ["--owner", o])], signal); }
    catch { output = null; }
    // A failed read keeps no answer: the owner's expired one counts as
    // private below, and the next discovery reads again.
    if (output === null) continue;
    const answers = publicOwners(output, channel, batch);
    for (const owner of batch) publicity.set(key(owner), { public: answers.get(owner) === true, at: now() });
    while (publicity.size > 1024) publicity.delete(publicity.keys().next().value as string);
  }
  const isPublic = (owner: string) => { const known = publicity.get(key(owner)); return known?.public === true && now() - known.at < PUBLIC_TTL_MS; };
  const nameOf = (pubkey: string) => { const p = profiles.find(entry => entry.pubkey === pubkey); return p?.display_name || p?.name || pubkey.slice(0, 12); };
  const agents = threadAgents(evidence, { checked: answerOf, isPublic, now: Math.floor(now() / 1000) })
    .map((row: { pubkey: string }) => ({ ...row, name: nameOf(row.pubkey) }));
  const agentKeys = new Set(agents.filter((row: { owner: string | null }) => row.owner !== null).map((row: { pubkey: string }) => row.pubkey));
  const controls = events.filter(event => event.tags.some(t => t[0] === "h" && t[1] === channel) && !event.tags.some(t => t[0] === "auth"))
    .map(parseControl).filter((control): control is NonNullable<ReturnType<typeof parseControl>> => control !== null && control.root === root && !agentKeys.has(control.pubkey));
  // The human test of Decision 5 (`human_principal`), as `humanMembers`
  // applies it to `buzz paseo channel-members show`: a live gateway counts
  // as its owner; the resolved key is a direct NIP-43 member on the channel
  // roster, not in the bot role, whose profile is not an agent's. The CLI
  // classes a gateway alike on every daemon, the hosted one included, so
  // every member sees the same pause. A failed read fails closed: no
  // control counts, so the thread does not show paused.
  let humans: ReturnType<typeof humanMembers> = new Map();
  if (controls.length > 0) {
    try { humans = humanMembers(await reader(["paseo", "channel-members", "show"], signal), channel); }
    catch { humans = new Map(); }
  }
  const stop = humanPause(controls, humans, completeFrom);
  return { agents, pause: stop ? { name: stop.name ?? nameOf(stop.pubkey) } : null };
}

/** Replies one thread read returns at most. */
const THREAD_LIMIT = 200;

/**
 * The second from which a thread read of [`THREAD_LIMIT`] replies has every
 * event: all of them (0) when it returned fewer, else after the oldest second
 * read, which may hold more. The controls' resume limit needs it (`pauseOf`).
 */
export function completeFrom(events: Event[], root: string) {
  const replies = events.filter(event => event.id !== root);
  if (replies.length < THREAD_LIMIT) return 0;
  return Math.min(...replies.map(event => Number(event.created_at) || 0)) + 1;
}

export function registerActivity(server: PluginServerContext, { intervalMs = 1000, discoveryTicks = 30 } = {}) {
  let active = 0;
  server.handle(threadActivity, async ({ agentId, threadLink }, { paseo, signal, push }) => {
    if (active >= 8) throw new Error("Too many activity panels open; close one and retry.");
    active++;
    try {
      // The timeline response includes the authoritative session metadata. Input
      // never accepts a caller-supplied channel/root that could retarget this tab.
      const tail = await paseo.agents.ref(agentId).timeline.refetch({ direction: "tail", limit: 1 });
      const link = tail.agent?.metadata?.["buzz-channels.thread"];
      const scope = typeof link === "string" ? LINK.exec(link) : null;
      if (link !== threadLink) throw new Error("Thread changed; waiting for the current session link.");
      if (!scope) throw new Error("This session has no confirmed Ghost Kitchen thread yet. Retry after its first thread link appears.");
      const [, channel, root] = scope;
      const model = createModel({ channel, root });
      let child: ReturnType<typeof spawn> | undefined;
      let buffer = "", stopped = false, attempts = 0;
      let discovery: Promise<void> | undefined;
      let childClosed: Promise<void> = Promise.resolve();
      const lifetime = new AbortController();
      const stop = () => { stopped = true; lifetime.abort(); child?.kill("SIGKILL"); };
      signal.addEventListener("abort", stop, { once: true });
      if (signal.aborted) stop();
      // Keep agent identities visible even when their telemetry is unreadable.
      const discover = async () => {
        const events = await read(["messages", "thread", "--channel", channel, "--event", root, "--limit", String(THREAD_LIMIT)], lifetime.signal) as Event[];
        // Summaries and controls name the thread by their root tag; they count as participants too.
        const marked = events.filter(event => !inThread(event, channel, root) && event.tags.some(t => t[0] === "e" && t[1] === root && t[3] === "root"));
        const keys = [...new Set([...events.filter(event => inThread(event, channel, root)), ...marked].flatMap(e => [e.pubkey, ...e.tags.filter(t => t[0] === "p").map(t => t[1])]).filter(k => HEX.test(k)))].slice(0, 100);
        if (!keys.length) { model.roster([]); model.progress([], null); return; }
        const profiles = await read(["users", "get", ...keys.flatMap(k => ["--pubkey", k])], lifetime.signal) as Profile[];
        model.roster(profiles.filter(p => p.bot === true && keys.includes(p.pubkey)).map(p => ({ pubkey: p.pubkey, name: p.display_name || p.name || p.pubkey.slice(0, 12) })));
        const progress = await threadProgress(events, profiles.filter(p => keys.includes(p.pubkey)), channel, root, lifetime.signal, read, Date.now, completeFrom(events, root));
        model.progress(progress.agents, progress.pause);
      };
      const refresh = () => {
        if (discovery || stopped) return;
        discovery = discover().catch(() => { if (!stopped) model.discoveryFailed(); }).finally(() => { discovery = undefined; });
      };
      const start = () => {
        if (stopped) return;
        model.reconnect(); buffer = "";
        child = spawn("buzz", ["agents", "observe", "--channel", channel], { stdio: ["ignore", "pipe", "ignore"] });
        childClosed = new Promise(resolve => child!.once("close", () => resolve()));
        child.stdout!.on("data", chunk => {
          buffer += chunk;
          if (buffer.length > 512 * 1024) { child?.kill("SIGKILL"); return; }
          let end;
          while ((end = buffer.indexOf("\n")) >= 0) {
            const line = buffer.slice(0, end); buffer = buffer.slice(end + 1);
            try { model.accept(JSON.parse(line)); } catch { child?.kill("SIGKILL"); }
          }
        });
        child.on("error", () => model.lost());
        child.on("close", () => { model.lost(); child = undefined; });
      };
      try {
        start(); refresh();
        let tick = 0;
        while (!stopped) {
          await push(model.snapshot());
          await new Promise<void>(resolve => { const done = () => { clearTimeout(timer); signal.removeEventListener("abort", done); resolve(); }; const timer = setTimeout(done, intervalMs); signal.addEventListener("abort", done, { once: true }); if (signal.aborted) done(); });
          if (stopped) break;
          tick++;
          if (!child && tick % 5 === 0 && attempts++ < 6) start();
          if (tick % discoveryTicks === 0) refresh();
        }
      } finally { stop(); await Promise.all([childClosed, discovery]); signal.removeEventListener("abort", stop); }
    } finally { active--; }
  });
}
