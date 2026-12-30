// The channel panel snapshot with progress summaries and thread controls
// (voltage/paseo-public-workspaces.md, "Reads with summaries" and
// "Finding threads"): the paged read, the reader rule through the CLI, and
// the pause state. The fake relay answers `messages get` like the relay:
// newest first, `--before` inclusive, at most `--limit` events.
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { after, test } from "node:test";
import { HISTORY_SECS, MAX_PAGES, WINDOW_SECS, createActivity, readChannel } from "./channels/server/activity.mjs";
import { createLinkedRuns } from "./channels/server/linked-runs.mjs";
import { createCatchupStore } from "./channels/server/catchup.mjs";
import { buildGhostKitchenCatchupBoard } from "./channels/shared/catchup-board.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const owner = hex(1), avery = hex(2), sam = hex(3), atlas = hex(4), scout = hex(5), probe = hex(6), stranger = hex(7);
const nowSecs = 30 * 86400;
const names = { [owner]: "Taylor", [avery]: "Avery", [sam]: "Sam", [atlas]: "Atlas", [scout]: "Scout", [probe]: "Probe", [stranger]: "Mallory" };
const bots = new Set([atlas, scout, probe]);
const home = await mkdtemp(path.join(tmpdir(), "channel-agents-"));
after(() => rm(home, { recursive: true, force: true }));

let ids = 1000;
const nextId = () => hex(ids++);
const message = (pubkey, at, content, rootId = null, extra = []) => ({
  id: nextId(), pubkey, kind: 9, created_at: at, content,
  tags: [["h", channel], ...(rootId ? [["e", rootId, "", "root"], ["e", rootId, "", "reply"]] : []), ...extra],
});
const auth = ["auth", hex(900), "", "f".repeat(128)];
const summary = (agent, at, rootId, state = "working", text = "Bisecting") => ({
  id: nextId(), pubkey: agent, kind: 9, created_at: at, content: text,
  tags: [["h", channel], ["e", rootId, "", "reply"], auth, ["buzz-progress", "1", state, ""]],
});
const control = (pubkey, at, rootId, action, extra = []) => ({
  id: nextId(), pubkey, kind: 9, created_at: at, content: `/${action}`,
  tags: [["h", channel], ["e", rootId, "", "reply"], ["buzz-thread-control", "1", action], ...extra],
});

/**
 * `buzz paseo channel-members show` output: `people` are persons on the
 * community list, `agents` are classed as agents; all are channel members
 * in `roles` (default `member`).
 */
const memberOutput = ({ people = [owner, avery, sam], agents = [atlas, scout, probe], roles = {} } = {}) => ({
  owner, acting_as: "owner", permissions: [], community_known: true, warnings: [],
  channels: [{ channel_id: channel, name: "payments", type: "stream", private: true, archived: false, role: "owner",
    members: [...people, ...agents].map((pubkey) => ({ pubkey, role: roles[pubkey] ?? "member" })), shared_agents: null }],
  identities: [
    ...people.map((pubkey) => ({ pubkey, class: "person", name: names[pubkey], community: true })),
    ...agents.map((pubkey) => ({ pubkey, class: "agent", owner: avery, name: names[pubkey], community: true })),
  ],
});

/**
 * A fake buzz CLI over `events`. `speakers` maps event id to its row;
 * `activity(owners)` answers the marker read; `members()` answers the
 * channel member read (null: the read fails).
 */
function relay(events, { speakers = new Map(), activity = (list) => ({ channel, owners: list.map((key) => ({ owner: key, public: false })) }),
  members = () => memberOutput() } = {}) {
  const calls = [];
  const exec = async (command, args) => {
    const line = args.join(" ");
    calls.push(line);
    const value = (flag) => args[args.indexOf(flag) + 1];
    if (line === "paseo workspace list --owner " + owner + " --with-shared") {
      return { code: 0, stdout: JSON.stringify({ workspaces: [{ directory: "payments", channel, name: "payments" }], shared: [] }) };
    }
    if (line.startsWith("paseo workspace activity")) {
      const answer = activity(args.filter((_, i) => args[i - 1] === "--owner"));
      return answer === null ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify(answer) };
    }
    if (line.startsWith("--format json paseo speakers")) {
      const rows = args.filter((_, i) => args[i - 1] === "--event").filter((id) => speakers.has(id)).map((id) => ({ id, ...speakers.get(id) }));
      return { code: 0, stdout: JSON.stringify(rows) };
    }
    if (line === "--format json paseo channel-members show") {
      const answer = members();
      return answer === null ? { code: 2, stdout: "" } : { code: 0, stdout: JSON.stringify(answer) };
    }
    if (line === "--format compact users get") return { code: 0, stdout: "[]" };
    if (line.startsWith("--format json users get")) {
      const key = value("--pubkey");
      return { code: 0, stdout: JSON.stringify([{ pubkey: key, display_name: names[key], ...(bots.has(key) ? { bot: true } : {}) }]) };
    }
    if (line.startsWith("--format json messages get")) {
      const since = Number(value("--since")), limit = Number(value("--limit"));
      const before = args.includes("--before") ? Number(value("--before")) : Number.POSITIVE_INFINITY;
      const page = events.filter((event) => event.created_at >= since && event.created_at <= before)
        .sort((a, b) => b.created_at - a.created_at || a.id.localeCompare(b.id)).slice(0, limit);
      return { code: 0, stdout: JSON.stringify(page) };
    }
    throw new Error(`unexpected ${line}`);
  };
  return { exec, calls };
}

test("snapshot filter before limit: 600 summaries do not push out a person's thread or change its count or preview", async () => {
  // Person B (Sam) started a thread 6 hours ago; Avery's thread gets 600 summaries from 4 agents in the last 3 hours.
  const samRoot = message(sam, nowSecs - 6 * 3600, "Login fails on staging");
  const samReply = message(avery, nowSecs - 5 * 3600, "Same here", samRoot.id);
  const averyRoot = message(avery, nowSecs - 4 * 3600, "Release checklist");
  const summaries = Array.from({ length: 600 }, (_, n) => summary([atlas, scout, probe, hex(8)][n % 4], nowSecs - 10 - n * 15, averyRoot.id));
  const { exec, calls } = relay([samRoot, samReply, averyRoot, ...summaries]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [payments] = feed.current().channels;
  const byRoot = Object.fromEntries(payments.threads.map((thread) => [thread.root, thread]));
  assert.ok(byRoot[samRoot.id], "Sam's thread is listed");
  assert.deepEqual([byRoot[samRoot.id].messages, byRoot[samRoot.id].lastPreview, byRoot[samRoot.id].lastAuthor], [2, "Same here", "Avery"]);
  assert.deepEqual([byRoot[averyRoot.id].messages, byRoot[averyRoot.id].lastPreview], [1, "Release checklist"], "summaries change no count or preview");
  assert.equal(payments.threads.length, 2, "a summary is not a thread of its own");
  assert.equal(payments.truncated, false);
  const reads = calls.filter((call) => call.startsWith("--format json messages get"));
  assert.equal(reads.length, 4, "three pages of summaries, then the page with people's messages");
  assert.ok(reads[1].endsWith(`--before ${summaries[199].created_at}`), "the next page starts at the oldest second read");
  await feed.close();
});

test("page bound: a read stopped before the window is covered says older threads are not loaded", async () => {
  const samRoot = message(sam, nowSecs - 20 * 3600, "Old question");
  const averyRoot = message(avery, nowSecs - 60, "Busy thread");
  const summaries = Array.from({ length: MAX_PAGES * 200 + 50 }, (_, n) => summary(atlas, nowSecs - 1 - Math.floor(n / 2), averyRoot.id));
  const { exec, calls } = relay([samRoot, averyRoot, ...summaries]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [payments] = feed.current().channels;
  assert.equal(payments.truncated, true);
  assert.equal(calls.filter((call) => call.startsWith("--format json messages get")).length, MAX_PAGES);
  await feed.close();
});

test("page bound: ten pages that reach past the 24-hour window are a complete read, not truncated", async () => {
  // 2,000 summaries: the first page bound ends the read, but the oldest page is already older than the window.
  const samRoot = message(sam, nowSecs - 20 * 3600, "Old question");
  const summaries = Array.from({ length: MAX_PAGES * 200 + 50 }, (_, n) => summary(atlas, nowSecs - 1 - n * 60, samRoot.id));
  const { exec, calls } = relay([samRoot, ...summaries]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [payments] = feed.current().channels;
  assert.equal(calls.filter((call) => call.startsWith("--format json messages get")).length, MAX_PAGES, "the page bound stopped the read");
  assert.ok(summaries[MAX_PAGES * 200 - 1].created_at < nowSecs - WINDOW_SECS, "the pages read reach past the window");
  assert.equal(payments.truncated, false, "Older threads not loaded stays hidden");
  await feed.close();
});

test("page cursor: a page boundary inside a second reads each event once, and a full second ends the read", async () => {
  const at = nowSecs - 100;
  const people = message(sam, nowSecs - 3600, "Still here");
  const rootId = hex(77);
  // 198 newer summaries, then 5 in one second across the page boundary.
  const events = [
    ...Array.from({ length: 198 }, (_, n) => summary(atlas, at + 1 + n, rootId)),
    ...Array.from({ length: 5 }, () => summary(atlas, at, rootId)),
    people,
  ];
  const { exec } = relay(events);
  const read = await readChannel(exec, channel, 0, nowSecs - WINDOW_SECS);
  assert.equal(read.events.length, events.length);
  assert.equal(new Set(read.events.map((event) => event.id)).size, events.length, "each event once");
  assert.equal(read.truncated, false);
  assert.equal(read.completeFrom, 0, "a read the relay ran out of is complete from its start");
  // A second that holds more events than a page: the read stops there with the truncation state.
  const full = Array.from({ length: 250 }, () => summary(atlas, at, rootId));
  const stuck = await readChannel(relay([...full, people]).exec, channel, 0, nowSecs - WINDOW_SECS);
  assert.equal(stuck.truncated, true);
  assert.ok(!stuck.events.includes(people));
  // The resume limit only trusts seconds after the oldest one read.
  assert.equal(stuck.completeFrom, at + 1);
});

test("thread agents: the reader rule through the CLI, pause by a person, meeting", async () => {
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  const r = rootEvent.id;
  const atlasSays = summary(atlas, nowSecs - 60, r, "working");
  const scoutSays = summary(scout, nowSecs - 60, r, "working");
  const probeOld = summary(probe, nowSecs - 700, r, "working");
  const mallorySays = summary(stranger, nowSecs - 30, r, "working");
  const events = [
    rootEvent, message(atlas, nowSecs - 50, "On it", r, [auth]), atlasSays, scoutSays, probeOld, mallorySays,
    // A person's stop and resume in one second: stop wins.
    control(sam, nowSecs - 40, r, "stop"), control(sam, nowSecs - 40, r, "resume"),
    // An agent's resume, newer, is ignored: it carries an auth tag, and the key is an attested agent.
    control(atlas, nowSecs - 20, r, "resume", [auth]), control(scout, nowSecs - 20, r, "resume"),
  ];
  const speakers = new Map([
    [atlasSays.id, { agent: true, owner: avery }], [scoutSays.id, { agent: true, owner: sam }],
    [probeOld.id, { agent: true, owner: sam }], [mallorySays.id, { agent: false }],
  ]);
  let publicOwners = [avery], fail = false;
  const { exec, calls } = relay(events, {
    speakers,
    activity: (list) => (fail ? null : { channel, owners: list.map((key) => ({ owner: key, public: publicOwners.includes(key) })) }),
  });
  let clock = nowSecs * 1000;
  const feed = createActivity({ owner, exec, now: () => clock, home });
  await feed.refresh();
  const thread = () => feed.current().channels[0].threads.find((entry) => entry.root === r);
  const states = () => Object.fromEntries(thread().agents.map((agent) => [agent.name, [agent.state, agent.owner?.name ?? null, agent.source]]));
  assert.deepEqual(states(), {
    Atlas: ["working", "Avery", "summary"],
    Scout: ["private", "Sam", null],
    Probe: ["private", "Sam", null],
    Mallory: ["unknown", null, null],
  });
  assert.equal(thread().meeting, true);
  assert.deepEqual(thread().paused, { pubkey: sam, name: "Sam" });
  // The marker read is cached for 60 s.
  publicOwners = [avery, sam];
  clock += 30_000;
  await feed.refresh();
  assert.equal(states().Scout[0], "private");
  assert.equal(calls.filter((call) => call.startsWith("paseo workspace activity")).length, 1);
  clock += 31_000;
  await feed.refresh();
  assert.deepEqual([states().Scout[0], states().Probe], ["working", ["unknown", "Sam", "summary"]], "a stale summary shows Unknown");
  assert.equal(thread().agents.find((agent) => agent.name === "Probe").reason, "no fresh progress");
  // An expired marker suppresses summaries without claiming confirmed privacy.
  fail = true;
  clock += 61_000;
  await feed.refresh();
  assert.deepEqual([states().Atlas[0], states().Scout[0]], ["unknown", "unknown"]);
  assert.ok(thread().agents.every((agent) => agent.source === null && !agent.text));
  await feed.close();
});

test("an unchecked agent is not shown until the CLI answers, and a failed check is retried", async () => {
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  const says = summary(atlas, nowSecs - 60, rootEvent.id);
  let down = true;
  const base = relay([rootEvent, says], { speakers: new Map([[says.id, { agent: true, owner: avery }]]),
    activity: (list) => ({ channel, owners: list.map((key) => ({ owner: key, public: true })) }) });
  const exec = async (command, args) => (down && args.includes("speakers") ? { code: 2, stdout: "" } : base.exec(command, args));
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [payments] = feed.current().channels;
  assert.deepEqual([payments.threads[0].agents, payments.agentsPending], [[], 1]);
  down = false;
  await feed.refresh();
  assert.deepEqual(feed.current().channels[0].threads[0].agents.map((agent) => agent.state), ["working"]);
  assert.equal(feed.current().channels[0].agentsPending, 0);
  await feed.close();
});

test("human test for controls: an agent's /stop without auth, a bot flag or the bot role does not pause; a member's does", async () => {
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  const r = rootEvent.id;
  // Probe posts without its auth tag, its profile has no `bot` flag, and its channel role is `member`:
  // only its profile attestation (the CLI's `agent` class) tells it is not human.
  bots.delete(probe);
  after(() => bots.add(probe));
  const agentStop = control(probe, nowSecs - 30, r, "stop");
  let members = memberOutput({ agents: [atlas, scout, probe] });
  const { exec, calls } = relay([rootEvent, agentStop], { members: () => members });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const thread = () => feed.current().channels[0].threads.find((entry) => entry.root === r);
  assert.equal(thread().paused, null, "an agent cannot pause the thread");
  // A key on the community list and the roster that is classed a person, but holds the bot role, is not human either.
  members = memberOutput({ people: [owner, avery, sam, probe], agents: [atlas, scout], roles: { [probe]: "bot" } });
  await feed.refresh();
  assert.equal(thread().paused, null, "the bot role is not human");
  // Without the bot role, a direct community member that is not an agent is human.
  members = memberOutput({ people: [owner, avery, sam, probe], agents: [atlas, scout] });
  await feed.refresh();
  assert.deepEqual(thread().paused, { pubkey: probe, name: "Probe" });
  // Not on the community member list: not human.
  members = { ...memberOutput({ people: [owner, avery, sam, probe], agents: [atlas, scout] }) };
  members.identities = members.identities.map((entry) => (entry.pubkey === probe ? { ...entry, community: undefined } : entry));
  await feed.refresh();
  assert.equal(thread().paused, null, "a key off the community list is not human");
  // A failed member read fails closed.
  members = null;
  await feed.refresh();
  assert.equal(thread().paused, null, "a failed member read shows no pause");
  assert.equal(calls.filter((call) => call.includes("channel-members show")).length, 5, "one member read per refresh");
  await feed.close();
});

test("a person's stop pauses the thread", async () => {
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  const { exec } = relay([rootEvent, control(sam, nowSecs - 30, rootEvent.id, "stop")]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  assert.deepEqual(feed.current().channels[0].threads[0].paused, { pubkey: sam, name: "Sam" });
  await feed.close();
});

test("Pause all agents from the daemon: a bound gateway's stop shows Paused by its owner, and only while the gateway is live", async () => {
  // `buzz paseo thread-control` signs with the daemon's gateway key; the thread view shows `thread.paused`.
  const gateway = hex(9);
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  let live = true, bound = true;
  const members = () => {
    const output = memberOutput();
    output.channels[0].members.push({ pubkey: gateway, role: "member" });
    output.identities.push({ pubkey: gateway, class: "own_gateway", owner, live, bound, name: "Taylor (Paseo)", community: true });
    return output;
  };
  const { exec } = relay([rootEvent, control(gateway, nowSecs - 30, rootEvent.id, "stop")], { members });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  assert.deepEqual(feed.current().channels[0].threads[0].paused, { pubkey: owner, name: "Taylor" });
  live = false;
  await feed.refresh();
  assert.equal(feed.current().channels[0].threads[0].paused, null, "a bound gateway that is not live stops nothing");
  // Without its profile's half of the binding, the key is judged as itself, never as the owner.
  bound = false;
  await feed.refresh();
  assert.deepEqual(feed.current().channels[0].threads[0].paused, { pubkey: gateway, name: "Taylor (Paseo)" }, "an unbound gateway is not its owner");
  await feed.close();
});

/** `relay` plus `messages thread`: the root and its replies, oldest first, at most `--limit`; `fail` makes the read fail. */
function threadRelay(events, options = {}, { fail = () => false } = {}) {
  const base = relay(events, options);
  const exec = async (command, args) => {
    if (args.join(" ").startsWith("--format json messages thread")) {
      base.calls.push(args.join(" "));
      if (fail()) return { code: 2, stdout: "" };
      const root = args[args.indexOf("--event") + 1], limit = Number(args[args.indexOf("--limit") + 1]);
      const thread = events.filter((event) => event.id === root || event.tags.some((tag) => tag[0] === "e" && tag[1] === root))
        .sort((a, b) => a.created_at - b.created_at).slice(0, limit);
      return { code: 0, stdout: JSON.stringify(thread) };
    }
    return base.exec(command, args);
  };
  return { exec, calls: base.calls };
}

test("thread.state: a thread quiet for more than 7 days is read on its own, with its pause", async () => {
  const quietRoot = message(avery, nowSecs - 9 * 86400, "Old migration plan");
  const events = [quietRoot, message(sam, nowSecs - 9 * 86400 + 60, "Looks fine", quietRoot.id), control(sam, nowSecs - 9 * 86400 + 120, quietRoot.id, "stop")];
  let failing = false;
  const { exec, calls } = threadRelay(events, {}, { fail: () => failing });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  assert.equal(feed.current().channels[0].threads.length + (feed.current().channels[0].older ?? []).length, 0, "the snapshot does not hold it");
  const state = await feed.threadState({ channel, root: quietRoot.id });
  assert.equal(state.available, true);
  assert.equal(state.readAt, nowSecs * 1000);
  assert.deepEqual(state.thread.paused, { pubkey: sam, name: "Sam" });
  assert.deepEqual(state.thread.participants.map((person) => person.name), ["Avery", "Sam"]);
  assert.ok(calls.includes(`--format json messages thread --channel ${channel} --event ${quietRoot.id} --limit 500`));
  // A failed read is unavailable with its reason, never a guessed state.
  failing = true;
  const { marker, ...failure } = await feed.threadState({ channel, root: quietRoot.id });
  assert.ok(marker.sequence > state.marker.sequence);
  assert.deepEqual(failure, { available: false, readAt: nowSecs * 1000, reason: "Buzz could not read this thread" });
  await feed.close();
});

test("thread.state: a thread longer than one read is unavailable, because an older control could be missing", async () => {
  const rootEvent = message(avery, nowSecs - 10 * 86400, "Long thread");
  const replies = Array.from({ length: 499 }, (_, n) => message(sam, nowSecs - 10 * 86400 + n + 1, `reply ${n}`, rootEvent.id));
  const { exec } = threadRelay([rootEvent, ...replies]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  const state = await feed.threadState({ channel, root: rootEvent.id });
  assert.deepEqual([state.available, state.reason], [false, "the thread has more than 499 messages"]);
  await feed.close();
});

test("refreshSoon after a control reads again after a refresh that was already running", async () => {
  const rootEvent = message(avery, nowSecs - 3600, "Payments review");
  const { exec, calls } = relay([rootEvent]);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  const running = feed.refresh();
  const soon = feed.refreshSoon();
  await Promise.all([running, soon]);
  assert.equal(calls.filter((call) => call.startsWith("paseo workspace list")).length, 2, "a second read starts after the running one");
  await feed.close();
});

test("a recent reply does not erase an old pause, and membership failures cannot prove Resume", async () => {
  const root = message(avery, nowSecs - 10 * 86400, "Old decision");
  const events = [root, control(sam, root.created_at + 60, root.id, "stop"), message(avery, nowSecs - 1, "Update", root.id)];
  let members = memberOutput();
  const { exec } = threadRelay(events, { members: () => members });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  const first = feed.refresh();
  const accepted = feed.mark();
  const next = feed.refreshSoon();
  await first;
  assert.ok(feed.current().marker.sequence < accepted.sequence);
  await next;
  assert.ok(feed.current().marker.sequence > accepted.sequence);
  assert.equal(feed.current().channels[0].threads[0].pauseKnown, false);
  const route = { channel, root: root.id };
  const pending = feed.threadState(route);
  const marker = feed.mark();
  const joined = feed.threadState(route);
  assert.ok((await joined).marker.sequence < marker.sequence);
  assert.equal((await pending).thread.paused.pubkey, sam);
  const partial = memberOutput();
  partial.identities = partial.identities.filter((row) => row.pubkey !== sam);
  for (members of [null, {}, partial, { ...memberOutput(), community_known: false }]) {
    assert.equal((await feed.threadState(route)).available, false);
  }
  await feed.close();
});

test("guest reads a paused thread even when posting channels omit it", async () => {
  const root = message(avery, nowSecs - 3600, "Guest review");
  const view = memberOutput({ roles: { [owner]: "guest" } });
  const base = threadRelay([root, control(sam, nowSecs - 10, root.id, "stop")], { members: () => ({ ...view, channels: [] }) });
  const exec = (cmd, args) => args.join(" ") === "--format json channels members --channel " + channel
    ? { code: 0, stdout: JSON.stringify(view.channels[0].members) } : base.exec(cmd, args);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [current] = feed.current().channels;
  assert.equal(current.canPost, false);
  assert.equal(current.threads[0].pauseKnown, true);
  assert.equal((await feed.threadState({ channel, root: root.id })).thread.paused.pubkey, sam);
  await feed.close();
});

test("a bound gateway without its principal cannot establish an unpaused state", async () => {
  const root = message(avery, nowSecs - 3600, "Review");
  const gateway = hex(9);
  const view = memberOutput();
  view.channels[0].members.push({ pubkey: gateway, role: "member" });
  view.identities = view.identities.filter((row) => row.pubkey !== owner);
  view.identities.push({ pubkey: gateway, class: "gateway", owner, bound: true, live: true });
  const { exec } = threadRelay([root, control(gateway, nowSecs - 1, root.id, "stop")], { members: () => view });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  assert.equal(feed.current().channels[0].threads[0].pauseKnown, false);
  assert.equal((await feed.threadState({ channel, root: root.id })).available, false);
  await feed.close();
});

test("a Resume near the history cutoff needs a complete cooldown interval", async () => {
  const cutoff = nowSecs - HISTORY_SECS;
  const root = message(avery, cutoff + 5, "Old thread");
  const events = [root, control(sam, cutoff + 10, root.id, "stop"), control(sam, cutoff + 20, root.id, "resume")];
  const { exec } = threadRelay(events);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [thread] = feed.current().channels[0].older;
  assert.equal(thread.pauseKnown, false);
  assert.equal(thread.paused, null);
  const direct = await feed.threadState({ channel, root: root.id });
  assert.equal(direct.available, true);
  assert.equal(direct.thread.paused, null);
  await feed.close();
});

test("each viewer role check reads the signed roster independently, even above the profile limit", async () => {
  const old = Promise.withResolvers();
  let calls = 0;
  const result = (role) => ({ code: 0, stdout: JSON.stringify([
    ...Array.from({ length: 1000 }, (_, i) => ({ pubkey: hex(10000 + i), role: "member" })),
    { pubkey: owner, role },
  ]) });
  const exec = async (_, args) => {
    assert.deepEqual(args, ["--format", "json", "channels", "members", "--channel", channel]);
    return ++calls === 1 ? old.promise : result("guest");
  };
  const feed = createActivity({ owner, exec, home });
  const first = feed.viewerRole(channel);
  assert.equal(await feed.viewerRole(channel), "guest");
  old.resolve(result("member"));
  assert.equal(await first, "member");
  assert.equal(calls, 2);
  await feed.close();
});

test("a later Stop supersedes an uncertain Resume and 59 seconds cover the next Resume", async () => {
  const cutoff = nowSecs - HISTORY_SECS;
  for (const [resumeAt, paused] of [[20, true], [59, false]]) {
    const root = message(avery, cutoff + 5, "Decision");
    const events = [root, control(sam, cutoff + 30, root.id, "stop"), control(sam, cutoff + resumeAt, root.id, "resume")];
    const { exec } = threadRelay(events);
    const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
    await feed.refresh();
    const [thread] = feed.current().channels[0].older;
    assert.equal(thread.pauseKnown, true);
    assert.equal(Boolean(thread.paused), paused);
    await feed.close();
  }
});

test("a visible Resume by the same principal disqualifies a second Resume near the cutoff", async () => {
  const cutoff = nowSecs - HISTORY_SECS;
  const root = message(avery, cutoff + 5, "Decision");
  const gateway = hex(9);
  const view = memberOutput();
  view.channels[0].members.push({ pubkey: gateway, role: "member" });
  view.identities.push({ pubkey: gateway, class: "gateway", owner: sam, bound: true, live: true });
  const events = [root, control(gateway, cutoff + 7, root.id, "resume"),
    control(avery, cutoff + 10, root.id, "stop"), control(sam, cutoff + 20, root.id, "resume")];
  const { exec } = threadRelay(events, { members: () => view });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  await feed.refresh();
  const [thread] = feed.current().channels[0].older;
  assert.equal(thread.pauseKnown, true);
  assert.equal(thread.paused.pubkey, avery);
  await feed.close();
});

test("the viewer's question survives 16 agents sorted before its asker", async (t) => {
  const { statusModel } = await import("./channels/shared/thread-status.mjs");
  const root = message(owner, nowSecs - 100, "Review");
  const events = Array.from({ length: 17 }, (_, i) => summary(hex(100 + i), nowSecs - 30, root.id, i === 16 ? "needs-you" : "working"));
  const { exec } = relay([root, ...events], {
    speakers: new Map(events.map((event) => [event.id, { agent: true, owner }])),
    activity: () => ({ channel, owners: [{ owner, public: true }] }),
  });
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  t.after(() => feed.close());
  await feed.refresh();
  const snapshot = feed.current();
  const model = statusModel(snapshot.channels[0].threads[0], { snapshot, viewer: owner, nowSecs });
  assert.equal(model.owed, 1);
  assert.equal(model.questions[0].asker.pubkey, hex(116));
});

for (const late of [false, true]) test(`an incomplete sharing read supersedes overlapping public evidence (late: ${late})`, async (t) => {
  const root = message(owner, nowSecs - 100, "Review");
  const ask = summary(atlas, nowSecs - 30, root.id, "needs-you");
  const base = threadRelay([root, ask], { speakers: new Map([[ask.id, { agent: true, owner }]]) });
  const requests = [Promise.withResolvers(), Promise.withResolvers()];
  const started = [Promise.withResolvers(), Promise.withResolvers()];
  let index = 0;
  const exec = (command, args) => {
    if (!args.join(" ").startsWith("paseo workspace activity")) return base.exec(command, args);
    started[index].resolve();
    return requests[index++].promise;
  };
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  t.after(() => feed.close());
  const refresh = feed.refresh();
  await started[0].promise;
  const direct = feed.threadState({ channel, root: root.id });
  await started[1].promise;
  const answer = (i, owners) => requests[i].resolve({ code: 0, stdout: JSON.stringify({ channel, owners }) });
  const earlier = () => answer(0, [{ owner, public: true }]);
  if (!late) { earlier(); await refresh; }
  answer(1, []);
  const state = await direct;
  if (late) { earlier(); await refresh; }
  for (const thread of [state.thread, feed.current().channels[0].threads[0]]) {
    assert.equal(thread.agents[0].state, "unknown");
    assert.equal(thread.agents[0].text, "");
  }
});

// The Board over a roster longer than the 16-row preview. Rows sort by owner
// then key, so the other person's owner key sorts first and the last agent of
// each roster below is the clipped one.
const other = hex(0);
const crowd = Array.from({ length: 16 }, (_, n) => hex(100 + n));
const last = hex(200);

/** One thread through the real projection; `agents` are `{ pubkey, owner, state, text, at }`. */
async function boardOver(agents, { starter = sam, addReplies, shared = () => true, unchecked = [], unverified = [],
  rootAt = nowSecs - 3600 } = {}) {
  const root = message(starter, rootAt, "Release checklist");
  const events = [root], speakers = new Map();
  const post = ({ pubkey, owner: by, state = "stopped", text = `Summary ${pubkey.slice(-3)}`, at = nowSecs - 600 }) => {
    const event = summary(pubkey, at, root.id, state, text);
    events.push(event);
    if (!unchecked.includes(pubkey)) {
      speakers.set(event.id, unverified.includes(pubkey) ? { agent: false } : { agent: true, owner: by });
    }
    return event;
  };
  for (const agent of agents) post(agent);
  addReplies?.(root, events, speakers);
  const fake = relay(events, { speakers,
    activity: (list) => ({ channel, owners: list.map((key) => ({ owner: key, public: shared(key) })) }) });
  // The Board acts only where the viewer's role can post.
  const exec = async (command, args) => args.join(" ") === `--format json channels members --channel ${channel}`
    ? { code: 0, stdout: JSON.stringify([{ pubkey: owner, role: "member" }]) } : fake.exec(command, args);
  const feed = createActivity({ owner, exec, now: () => nowSecs * 1000, home });
  const stateFile = path.join(await mkdtemp(path.join(home, "board-")), "state.json");
  const store = createCatchupStore({ owner, currentActivity: () => feed.current(), stateFile, env: {}, now: () => nowSecs * 1000 });
  const read = async () => {
    await feed.refresh();
    const thread = feed.current().channels[0].threads.find((entry) => entry.root === root.id);
    return { thread, card: await board(feed.current()) };
  };
  const board = async (activity, atSecs = nowSecs) => buildGhostKitchenCatchupBoard({
    activity, inbox: { status: "live", items: [] }, catchupState: await store.state(),
    nowMs: atSecs * 1000, localDayStartMs: (nowSecs - 7200) * 1000,
  }).cards.find((card) => card.root === root.id);
  return { ...await read(), read, board, post, store, feed };
}

const stoppedCrowd = () => crowd.map((pubkey) => ({ pubkey, owner: other }));

test("Board: the viewer's agent past the preview keeps another person's thread visible", async () => {
  const without = await boardOver(stoppedCrowd());
  assert.equal(without.card.teamActivity, true, "exactly 16 agents: collapses as before");
  assert.equal(without.thread.agents.length, 16);
  assert.equal(without.thread.agentFacts.viewerOwnsAgent, false);
  const { thread, card } = await boardOver([...stoppedCrowd(), { pubkey: last, owner }]);
  assert.equal(thread.agents.length, 16);
  assert.ok(!thread.agents.some((agent) => agent.pubkey === last), "the preview limit is unchanged");
  assert.equal(thread.agentFacts.viewerOwnsAgent, true);
  assert.equal(card.teamActivity, false);
});

test("Board: a working agent past the preview holds New result, then supplies it", async () => {
  const agents = [...crowd.map((pubkey) => ({ pubkey, owner: other })), { pubkey: last, owner, state: "working", text: "Still testing" }];
  const run = await boardOver(agents, { starter: owner });
  assert.ok(!run.thread.agents.some((agent) => agent.pubkey === last));
  assert.equal(run.card.newResult, null);
  assert.equal(run.card.bucket, "in_progress");
  assert.equal(run.card.receipt, "Still testing");

  const done = run.post({ pubkey: last, owner, text: "All tests pass", at: nowSecs - 60 });
  const { thread, card } = await run.read();
  assert.ok(!thread.agents.some((agent) => agent.pubkey === last));
  assert.deepEqual(card.newResult, { activityMs: (nowSecs - 60) * 1000, watermarkId: `result:summary:${done.id}` });
  assert.equal(card.receipt, "All tests pass");
  // Opening it is recorded at the clipped summary's time, so it does not come back.
  await run.store.check({ channel, root: thread.root, checkedAtMs: card.newResult.activityMs, watermarkId: card.newResult.watermarkId });
  assert.equal((await run.read()).card.newResult, null);
});

test("Board: a retained root can lose an attested reply in the same second", async () => {
  const { thread, card } = await boardOver(stoppedCrowd(), {
    starter: owner,
    addReplies(root, events, speakers) {
      const reply = message(last, root.created_at, "Starting", root.id, [auth]);
      speakers.set(reply.id, { agent: true, owner });
      events.push(reply);
      for (let n = 1; n <= 199; n++) events.push(message(sam, root.created_at + n, "Update", root.id));
    },
  });
  assert.equal(thread.agents.length, 16);
  assert.equal(card.newResult, null);
  assert.equal(thread.agentFacts.complete, false);
  assert.equal(card.teamActivity, false);
});

test("Board: same-second receipt, actor and watermark follow the greatest summary ID", async () => {
  const { thread, card } = await boardOver([...stoppedCrowd(), { pubkey: last, owner, text: "Final report" }], { starter: owner });
  assert.ok(!thread.agents.some((agent) => agent.pubkey === last));
  assert.equal(thread.agentFacts.latest.pubkey, last);
  assert.equal(card.receipt, "Final report");
  assert.equal(card.actor.pubkey, last);
  assert.deepEqual(card.newResult, {
    activityMs: (nowSecs - 600) * 1000,
    watermarkId: `result:summary:${thread.agentFacts.latest.summaryId}`,
  });
});

test("Board: exactly 16 agents still report a New result", async () => {
  const { card } = await boardOver(stoppedCrowd(), { starter: owner });
  assert.ok(card.newResult);
});

test("Board: the viewer's blocked agent past the preview needs them", async () => {
  const { card } = await boardOver([...stoppedCrowd(), { pubkey: last, owner, state: "blocked", text: "No access" }]);
  assert.equal(card.bucket, "needs_you");
  assert.match(card.statusLine, /Blocked$/);
  assert.equal(card.receipt, "No access");
});

test("Board: preview coverage keeps redundant active and blocked rows out of the snapshot", async () => {
  for (const state of ["working", "waiting", "blocked"]) {
    const agents = crowd.map((pubkey) => ({ pubkey, owner }));
    const { thread, card } = await boardOver([
      { ...agents[0], state, at: state === "working" ? nowSecs - 60 : nowSecs - 600, text: "Visible update" }, ...agents.slice(1),
      { pubkey: last, owner, state, at: state === "working" ? nowSecs - 600 : nowSecs - 60, text: "Redundant update" },
    ], { starter: owner });
    assert.equal(card.bucket, state === "blocked" ? "needs_you" : "in_progress");
    assert.equal(card.receipt, "Visible update");
    assert.equal(thread.agentFacts.active, null);
    assert.equal(thread.agentFacts.viewerBlocked, null);
    assert.ok(!JSON.stringify(thread).includes("Redundant update"));
  }
});

// Only the first preview row and the seventeenth agent have active summaries.
const mixedRoster = (visible, clipped, by = owner) => [
  { pubkey: crowd[0], owner, state: visible, at: nowSecs - 600, text: "Visible update" },
  ...crowd.slice(1).map((pubkey) => ({ pubkey, owner })),
  { pubkey: last, owner: by, state: clipped, at: nowSecs - 60, text: "Clipped update" },
];

test("Board: clipped waiting survives visible work expiring on the same snapshot", async () => {
  const run = await boardOver(mixedRoster("working", "waiting"), { starter: owner });
  const snapshot = run.feed.current();
  assert.equal(run.thread.agents.length, 16);
  assert.ok(!run.thread.agents.some((agent) => agent.pubkey === last));
  // boardOver rendered this snapshot at 600s. Advance only the Board clock.
  assert.equal(run.card.bucket, "in_progress");
  assert.equal(run.card.receipt, "Visible update");
  const later = await run.board(snapshot, nowSecs + 1);
  assert.equal(later.bucket, "in_progress");
  assert.equal(later.receipt, "Clipped update");
  assert.equal(later.newResult, null);
});

test("Board: clipped waiting survives a human pause of visible work", async () => {
  const { thread, card } = await boardOver(mixedRoster("working", "waiting"), {
    starter: owner,
    addReplies(root, events) { events.push(control(sam, nowSecs - 30, root.id, "stop")); },
  });
  assert.equal(thread.paused?.pubkey, sam);
  assert.ok(!thread.agents.some((agent) => agent.pubkey === last));
  assert.equal(card.bucket, "in_progress");
  assert.equal(card.receipt, "Clipped update");
});

test("Board: visible waiting already covers clipped work", async () => {
  const { thread, card } = await boardOver(mixedRoster("waiting", "working"), { starter: owner });
  assert.equal(thread.agentFacts.active, null);
  assert.ok(!JSON.stringify(thread).includes("Clipped update"));
  assert.equal(card.bucket, "in_progress");
  assert.equal(card.receipt, "Visible update");
});

for (const kind of ["private", "unchecked"]) test(`Board: ${kind} clipped waiting cannot take over expired work`, async () => {
  const run = await boardOver(mixedRoster("working", "waiting", avery), {
    starter: owner,
    shared: (key) => kind !== "private" || key !== avery,
    unchecked: kind === "unchecked" ? [last] : [],
  });
  assert.equal(run.thread.agentFacts.active, null);
  if (kind === "unchecked") assert.equal(run.thread.agentFacts.complete, false);
  const later = await run.board(run.feed.current(), nowSecs + 1);
  assert.notEqual(later.bucket, "in_progress");
  assert.equal(later.newResult, null);
  const sent = JSON.stringify([run.thread, run.card, later]);
  assert.ok(!sent.includes(last) && !sent.includes("Clipped update"));
});

test("Board: a private agent past the preview blocks New result and adds nothing about itself", async () => {
  const { thread, card } = await boardOver([...stoppedCrowd(), { pubkey: last, owner: avery, state: "working", text: "Secret plan" }],
    { starter: owner, shared: (key) => key !== avery });
  assert.equal(card.newResult, null);
  assert.equal(thread.agentFacts.active, null);
  assert.equal(thread.agentFacts.latest, null);
  const sent = JSON.stringify(thread);
  assert.ok(!sent.includes(last) && !sent.includes("Secret plan"));
});

test("Board: a missing or incomplete roster shows no New result and collapses nothing", async () => {
  const mine = await boardOver(stoppedCrowd(), { starter: owner });
  const team = await boardOver(stoppedCrowd());
  for (const run of [mine, team]) {
    // An older daemon's snapshot has the preview alone.
    const old = structuredClone(run.feed.current());
    for (const thread of old.channels[0].threads) delete thread.agentFacts;
    const card = await run.board(old);
    assert.equal(card.newResult, null);
    assert.equal(card.teamActivity, false);
  }
  const pending = await boardOver([...stoppedCrowd(), { pubkey: last, owner: other }], { starter: owner, unchecked: [last] });
  assert.equal(pending.thread.agentFacts.complete, false);
  assert.equal(pending.card.newResult, null);
  // Incomplete on its own holds both, whatever the channel's pending count says.
  for (const run of [mine, team]) {
    const partial = structuredClone(run.feed.current());
    partial.channels[0].threads[0].agentFacts.complete = false;
    const card = await run.board(partial);
    assert.equal(card.newResult, null);
    assert.equal(card.teamActivity, false);
  }
});

// The local day starts two hours ago; these times are yesterday, inside the 24-hour window.
const yesterday = nowSecs - 20_000;
/** Sixteen preview agents of another owner that last posted yesterday, so not every agent stopped. */
const quietPreview = (first = "working") => crowd.map((pubkey, n) =>
  ({ pubkey, owner: other, state: n === 0 ? first : "working", at: yesterday }));

for (const [name, first] of [["expired summaries", "working"], ["another owner's blocked agent", "blocked"]]) {
  test(`Board: only agent 17 posted today, over ${name}`, async () => {
    const { thread, card } = await boardOver([...quietPreview(first), { pubkey: last, owner, at: nowSecs - 600 }],
      { rootAt: yesterday });
    assert.ok(!thread.agents.some((agent) => agent.pubkey === last));
    assert.equal(thread.agentFacts.allStopped, false);
    assert.equal(thread.agentFacts.lastSummaryAt, nowSecs - 600);
    assert.equal(card?.bucket, "done_today");
    assert.equal(card.activityMs, (nowSecs - 600) * 1000);
  });
}

test("Board: agent 17 adds no card or time when private, unverified or old", async () => {
  for (const [agent, options] of [
    [{ owner: avery, at: nowSecs - 600 }, { shared: (key) => key !== avery }],
    [{ owner, at: nowSecs - 600 }, { unverified: [last] }],
    [{ owner, at: yesterday }, {}],
  ]) {
    const { thread, card } = await boardOver([...quietPreview(), { pubkey: last, text: "Secret plan", ...agent }],
      { rootAt: yesterday, ...options });
    assert.equal(card, undefined);
    assert.equal(thread.agentFacts.lastSummaryAt, yesterday);
    const sent = JSON.stringify(thread);
    assert.ok(!sent.includes("Secret plan"));
    // An unverified row sorts into the preview, with no time or text; the others stay past it.
    if (options.unverified) {
      assert.deepEqual(thread.agents.filter((row) => row.pubkey === last).map(({ state, at, text }) => ({ state, at, text })),
        [{ state: "unknown", at: null, text: "" }]);
    } else {
      assert.ok(!sent.includes(last));
    }
  }
});

test("Board: a waiting agent 17 holds In progress after the preview's working summary expires", async () => {
  const [first, ...rest] = stoppedCrowd();
  const run = await boardOver([
    { ...first, state: "working", at: nowSecs - 598, text: "Visible update" }, ...rest,
    { pubkey: last, owner, state: "waiting", at: nowSecs - 900, text: "Waiting for CI" },
  ]);
  assert.equal(run.card.bucket, "in_progress");
  assert.equal(run.card.receipt, "Visible update");
  const later = await run.board(run.feed.current(), nowSecs + 5);
  assert.equal(later.bucket, "in_progress");
  assert.equal(later.receipt, "Waiting for CI");
});

test("Board: a newer working agent 17 shows the latest update and holds In progress after visible work expires", async () => {
  const [first, ...rest] = stoppedCrowd();
  const roster = [
    { ...first, state: "working", at: nowSecs - 598, text: "Visible update" }, ...rest,
    { pubkey: last, owner, state: "working", at: nowSecs - 60, text: "Newer working update" },
  ];
  const run = await boardOver(roster);
  const snapshot = run.feed.current();
  assert.equal(run.thread.agents.length, 16);
  assert.ok(!run.thread.agents.some((agent) => agent.pubkey === last));
  assert.equal(run.thread.agentFacts.active?.pubkey, last);
  assert.equal(run.card.bucket, "in_progress");
  assert.equal(run.card.receipt, "Newer working update");
  assert.equal(run.card.actor.pubkey, last);
  const later = await run.board(snapshot, nowSecs + 5);
  assert.equal(later.bucket, "in_progress");
  assert.equal(later.receipt, "Newer working update");
  assert.equal(later.actor.pubkey, last);
  const expired = await run.board(snapshot, nowSecs + 541);
  assert.notEqual(expired.bucket, "in_progress");

  const paused = await boardOver(roster, {
    addReplies(root, events) { events.push(control(sam, nowSecs - 30, root.id, "stop")); },
  });
  assert.equal(paused.thread.paused?.pubkey, sam);
  assert.notEqual(paused.card.bucket, "in_progress");
});

test("Board: an already-visible newest working agent keeps older clipped working rows out of the snapshot", async () => {
  const [first, second, ...rest] = stoppedCrowd();
  const run = await boardOver([
    { ...first, state: "working", at: nowSecs - 598, text: "Older visible update" },
    { ...second, state: "working", at: nowSecs - 60, text: "Newest visible update" },
    ...rest,
    { pubkey: last, owner, state: "working", at: nowSecs - 120, text: "Older clipped update" },
  ]);
  assert.equal(run.thread.agents.length, 16);
  assert.equal(run.thread.agentFacts.active, null);
  assert.ok(!JSON.stringify(run.thread).includes("Older clipped update"));
  assert.equal(run.card.bucket, "in_progress");
  assert.equal(run.card.receipt, "Newest visible update");
  assert.equal(run.card.actor.pubkey, second.pubkey);
  const later = await run.board(run.feed.current(), nowSecs + 5);
  assert.equal(later.bucket, "in_progress");
  assert.equal(later.receipt, "Newest visible update");
});

for (const kind of ["private", "unchecked", "unverified"]) {
  test(`Board: ${kind} newer working agent 17 cannot replace or extend expiring visible work`, async () => {
    const [first, ...rest] = stoppedCrowd();
    const run = await boardOver([
      { ...first, state: "working", at: nowSecs - 598, text: "Visible update" }, ...rest,
      { pubkey: last, owner: kind === "private" ? avery : owner, state: "working", at: nowSecs - 60, text: "Hidden working update" },
    ], {
      shared: (key) => kind !== "private" || key !== avery,
      unchecked: kind === "unchecked" ? [last] : [],
      unverified: kind === "unverified" ? [last] : [],
    });
    assert.equal(run.thread.agentFacts.active, null);
    if (kind === "unchecked") assert.equal(run.thread.agentFacts.complete, false);
    assert.equal(run.card.bucket, "in_progress");
    assert.equal(run.card.receipt, "Visible update");
    const later = await run.board(run.feed.current(), nowSecs + 5);
    assert.notEqual(later.bucket, "in_progress");
    const sent = JSON.stringify([run.thread, run.card, later]);
    assert.ok(!sent.includes("Hidden working update"));
    if (kind === "unverified") {
      assert.deepEqual(run.thread.agents.filter((row) => row.pubkey === last).map(({ state, at, text }) => ({ state, at, text })),
        [{ state: "unknown", at: null, text: "" }]);
    } else {
      assert.ok(!sent.includes(last));
    }
  });
}

test("Board and linked feed: only the viewer's PR decisions reach Ready to check, and a failed feed hides it", async () => {
  // The linked read checks freshness against the wall clock, so this fixture does too.
  const now = Math.floor(Date.now() / 1000);
  const review = (action, assignee = owner) => ({ state: "open", merged: false, assignee, action,
    head: "f".repeat(40), requestId: "request-1" });
  const pull = (n) => `https://github.com/example/demo/pull/${n}`;
  const items = {
    review: { stage: "pr_open", prUrl: pull(1), review: review("review") },
    merge: { stage: "pr_open", prUrl: pull(2), review: review("merge") },
    theirReview: { stage: "pr_open", prUrl: pull(3), review: review("review", other) },
    decision: { stage: "needs_you", decision: { id: "mine-1", assignee: owner, question: "Ship it?" } },
  };
  const names = Object.keys(items);
  const roots = names.map((name) => message(sam, now - 600, `Thread ${name}`));
  const links = names.map((name, n) => ({ parentId: name, childId: `child-${n}`, channel, root: roots[n].id,
    handoffId: hex(700 + n), runId: `22222222-2222-4222-8222-22222222222${n}`, attempt: 1, revision: 1,
    updated: new Date((now - 300) * 1000).toISOString(), goal: `Goal ${name}`, open: false, ...items[name] }));
  const fake = relay(roots);
  const exec = async (command, args) => args.join(" ") === `--format json channels members --channel ${channel}`
    ? { code: 0, stdout: JSON.stringify([{ pubkey: owner, role: "member" }]) } : fake.exec(command, args);
  const feed = createActivity({ owner, exec, now: () => now * 1000, home });
  await feed.refresh();
  const grant = { version: 1, viewer: owner, expiresAt: Date.now() + 60_000, links };

  const board = async (source) => {
    const linked = createLinkedRuns({
      owner, feed, read: source, env: { ORDER_UP_SERVER_API: "http://127.0.0.1:8741" },
      cli: async (args) => ({ code: 0, stdout: JSON.stringify({ allowed: true, owner, channel,
        request: args.at(-1).slice("--request=".length) }) }),
      speakers: { freshScope: async (parentId) => ({ channel, root: roots[names.indexOf(parentId)].id }) },
      request: async (url) => {
        const link = links.find((row) => url.endsWith(row.runId));
        return Response.json({ run: { id: link.runId, stage: link.stage, attempt: 1, updated: link.updated } });
      },
    });
    const reads = await Promise.all(links.map(({ parentId, root }) => linked({ parentId, channel, root, generation: 0 })));
    // One binding per route with its snapshot, as the app joins them. The app's
    // own isolation of another viewer's wait is in test-catchup-board-client.mjs.
    const linkedBindings = reads.flatMap((read) => read ? read.bindings.map((binding, n) =>
      ({ ...read.snapshots[n], ...binding, viewer: read.viewer, epoch: read.epoch })) : []);
    const model = buildGhostKitchenCatchupBoard({ activity: feed.current(), inbox: { status: "live", items: [] },
      linkedBindings, catchupState: { checked: {} }, nowMs: now * 1000, localDayStartMs: (now - 7200) * 1000 });
    const titled = (cards) => cards.map((card) => names[roots.findIndex((root) => root.id === card.root)]).sort();
    return { reads, model, titled };
  };

  const { model, titled } = await board(async () => JSON.stringify(grant));
  assert.equal(model.buckets.indexOf("ready_to_check") + 1, model.buckets.indexOf("done_today"));
  assert.deepEqual(titled(model.byBucket.ready_to_check), ["merge", "review"]);
  assert.deepEqual(titled(model.byBucket.needs_you), ["decision"]);
  assert.deepEqual(titled(model.byBucket.done_today), ["theirReview"]);

  for (const [name, source] of [
    ["missing", async () => { throw Object.assign(new Error("no grant file"), { code: "ENOENT" }); }],
    ["expired", async () => JSON.stringify({ ...grant, expiresAt: Date.now() - 1 })],
    ["unreadable", async () => "{"],
    ["another viewer's", async () => JSON.stringify({ ...grant, viewer: other })],
  ]) {
    const failed = await board(source);
    assert.ok(failed.reads.every((read) => read === null), name);
    assert.ok(!failed.model.buckets.includes("ready_to_check"), name);
    assert.deepEqual(failed.titled(failed.model.cards), [...names].sort(), name);
  }
});
