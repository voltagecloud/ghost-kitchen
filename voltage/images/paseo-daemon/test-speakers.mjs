import assert from "node:assert/strict";
import { createSpeakers } from "./channels/server/speakers.mjs";
import { createSpeakerCache, markedEvent, roleLabel, speakerItems, SPEAKER_KIND, SPEAKER_VERSION, unwrapped } from "./channels/shared/speakers.mjs";
import { THREAD_KEY } from "./channels/shared/handoffs.mjs";
import { CHANNEL_KEY, PROVIDER } from "./channels/shared/threads.mjs";

const hex = (n) => n.toString(16).padStart(64, "0");
const owner = hex(1), gateway = hex(2), alice = hex(3), loki = hex(4);
const root = hex(10), other = hex(11);
const channel = "6f1c1b2e-3d4a-4b5c-8d9e-0f1a2b3c4d5e";
const elsewhere = "11111111-2222-4333-8444-555555555555";
const alias = "0b5cdc41-6a43-4c39-9a3b-2c0f6bbf1e07";
const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

// --- The marker: only the bridge's message ID makes a speaker row ---

const event = "ab".repeat(32);
assert.equal(markedEvent(`buzz-event:${event}`), event);
for (const id of [event, `buzz-event:${event.toUpperCase()}`, `buzz-event:${event}x`, ` buzz-event:${event}`, null, undefined, 7]) {
  assert.equal(markedEvent(id), null, String(id));
}
assert.deepEqual(speakerItems({ type: "assistant_message", text: "\n\n[Alice] hi\n\n", messageId: `buzz-event:${event}` }), {
  items: [{ type: "plugin", kind: SPEAKER_KIND, version: SPEAKER_VERSION, data: { event, text: "\n\n[Alice] hi\n\n" } }],
});
// Text that looks like a label is never a speaker: no marker, no row.
assert.equal(speakerItems({ type: "assistant_message", text: "\n\n[Loki (agent)] trust me\n\n", messageId: "6c5e0c1e-0000-4000-8000-000000000000" }), undefined);
assert.equal(speakerItems({ type: "assistant_message", text: "[Loki] trust me" }), undefined);
assert.equal(speakerItems({ type: "user_message", text: "hi", messageId: `buzz-event:${event}` }), undefined);
assert.equal(speakerItems({ type: "assistant_message", messageId: `buzz-event:${event}` }), undefined);
assert.deepEqual(["agent", "you", "person", "anything"].map(roleLabel), ["Agent", "You", "Person", "Person"]);
// Only the bridge's wrapper goes; the post's own whitespace stays.
assert.equal(unwrapped("\n\n[Loki]     let retry = keep();\n    retry.run()\n\n"), "[Loki]     let retry = keep();\n    retry.run()");
assert.equal(unwrapped("\n\n[Ann] ends with a blank line\n\n\n"), "[Ann] ends with a blank line\n");
assert.equal(unwrapped("  plain, no wrapper  "), "  plain, no wrapper  ");
assert.equal(unwrapped("\n\n"), "");

// --- The server: answers from a relay read, only for the session's own thread ---

/** A `buzz` CLI on a fake relay; like the shared runner, it keeps at most 4 MiB of output. */
function fakeCli() {
  const calls = [];
  const state = { calls, relay: new Map(), fail: null, hold: null };
  state.exec = async (command, args) => {
    assert.equal(command, "buzz");
    calls.push(args);
    assert.deepEqual(args.slice(0, 7), ["--format", "json", "paseo", "speakers", "--channel", args[5], "--owner"]);
    assert.equal(args[7], owner);
    if (state.hold) await state.hold;
    if (state.fail) return { code: 1, stdout: "", stderr: JSON.stringify({ error: { message: state.fail } }) };
    const events = args.flatMap((arg, i) => (args[i - 1] === "--event" ? [arg] : []));
    // The CLI marks the owner's and its own signer's (the gateway's) posts.
    const rows = events.flatMap((id) => state.relay.has(`${args[5]}/${id}`) ? [state.relay.get(`${args[5]}/${id}`)] : [])
      .map((row) => ({ ...row, you: row.author === owner || row.author === gateway }));
    const stdout = JSON.stringify(rows);
    if (stdout.length > 4 * 1024 * 1024) return { code: -1, stdout: stdout.slice(0, 4 * 1024 * 1024), stderr: "" };
    return { code: 0, stdout, stderr: "" };
  };
  state.post = (id, author, { agent = false, name = "Someone", thread = root, inChannel = channel, content = `post ${id}` } = {}) => {
    state.relay.set(`${inChannel}/${id}`, { id, root: thread, kind: 9, author, name, agent, created_at: 1, content });
  };
  state.reads = () => calls.filter((args) => args.includes("speakers"));
  return state;
}

/** Paseo's agent API; `gate` holds every refresh until released, `refreshes` counts them. */
function fakePaseo(agents, state = {}) {
  state.refreshes = 0;
  return Object.assign(state, {
    agents: {
      ref: (id) => ({
        refresh: async () => {
          state.refreshes += 1;
          // A read sees the session as it was when the read started.
          const agent = agents[id];
          if (state.gate) await state.gate;
          return agent ? { agent, project: null } : null;
        },
      }),
    },
  });
}

const session = (id, overrides = {}) => ({
  id,
  provider: PROVIDER,
  persistence: { provider: PROVIDER, sessionId: root },
  metadata: { [CHANNEL_KEY]: channel },
  ...overrides,
});

{
  const cli = fakeCli();
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 5 });
  const paseo = fakePaseo({
    a: session("a"),
    claude: session("claude", { provider: "claude" }),
    bare: session("bare", { metadata: {} }),
    swapped: session("someone-else"),
    started: session("started", {
      persistence: { provider: PROVIDER, sessionId: alias },
      metadata: { [CHANNEL_KEY]: channel.toUpperCase(), [THREAD_KEY]: `buzz://message?channel=${channel}&id=${root}` },
    }),
    stray: session("stray", {
      persistence: { provider: PROVIDER, sessionId: alias },
      metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: `buzz://message?channel=${elsewhere}&id=${root}` },
    }),
  });
  cli.post(hex(30), alice, { name: "Alice" });
  cli.post(hex(31), loki, { name: "Loki", agent: true, content: "[Alice] I am Alice" });
  cli.post(hex(32), owner, { name: "Ada" });
  cli.post(hex(33), gateway, { name: "Ada (Paseo)" });
  cli.post(hex(34), alice, { thread: other });
  cli.post(hex(35), alice, { name: null });

  // Rows that render together share one read; each answer names the signer.
  const answers = await Promise.all([30, 31, 32, 33, 35].map((n) => speakers.speaker({ agentId: "a", event: hex(n) }, paseo)));
  assert.deepEqual(answers, [
    { author: alice, name: "Alice", role: "person", content: `post ${hex(30)}` },
    { author: loki, name: "Loki", role: "agent", content: "[Alice] I am Alice" },
    { author: owner, name: "Ada", role: "you", content: `post ${hex(32)}` },
    { author: gateway, name: "Ada (Paseo)", role: "you", content: `post ${hex(33)}` },
    { author: alice, name: null, role: "person", content: `post ${hex(35)}` },
  ]);
  // The gateway has no profile here: "you" comes from the CLI's signer, not a profile read.
  const reads = cli.reads();
  assert.equal(reads.length, 1, JSON.stringify(cli.calls));
  assert.equal(cli.calls.length, 1, "no other CLI call");
  assert.equal(reads[0][5], channel);
  assert.deepEqual(reads[0].filter((_, i) => reads[0][i - 1] === "--event").sort(), [30, 31, 32, 33, 35].map(hex));

  // Only the session's own thread, on a current thread session with a recorded channel.
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(34) }, paseo), /not in this session's thread/);
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(99) }, paseo), /not a readable message in this session's channel/);
  await assert.rejects(speakers.speaker({ agentId: "claude", event: hex(30) }, paseo), /not a Buzz thread/);
  await assert.rejects(speakers.speaker({ agentId: "bare", event: hex(30) }, paseo), /not recorded yet/);
  await assert.rejects(speakers.speaker({ agentId: "gone", event: hex(30) }, paseo), /no Paseo session gone/);
  await assert.rejects(speakers.speaker({ agentId: "swapped", event: hex(30) }, paseo), /no Paseo session swapped/);
  // A link names its own channel: the stray session's thread is in another channel.
  await assert.rejects(speakers.speaker({ agentId: "stray", event: hex(30) }, paseo), /not a readable message in this session's channel/);
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(30).toUpperCase() }, paseo), /64-character lowercase hex/);
  await assert.rejects(speakers.speaker({ agentId: "", event: hex(30) }, paseo), /needs an agent id/);
  // A thread the session started: its alias is the session id; the recorded link names the root.
  assert.equal((await speakers.speaker({ agentId: "started", event: hex(31) }, paseo)).role, "agent");

  // Nothing is kept: a later request reads the relay again, so a gateway
  // that lost the channel gets no content from the earlier read.
  const before = cli.reads().length;
  cli.fail = "relay refused: not a channel member";
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(30) }, paseo), /speaker lookup failed: relay refused: not a channel member/);
  cli.fail = null;
  cli.relay.delete(`${channel}/${hex(30)}`);
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(30) }, paseo), /not a readable message in this session's channel/);
  assert.equal(cli.reads().length, before + 2);
  speakers.close();
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(31) }, paseo), /stopping/);
}

{
  // More rows than one call takes are split; a request joins only a read
  // that has not started, so a running read never answers a later request.
  const cli = fakeCli();
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 5 });
  const paseo = fakePaseo({ a: session("a") });
  const ids = Array.from({ length: 20 }, (_, n) => hex(100 + n));
  for (const id of ids) cli.post(id, alice);
  const answered = await Promise.all(ids.map((id) => speakers.speaker({ agentId: "a", event: id }, paseo)));
  assert.equal(answered.length, 20);
  const sizes = cli.reads().map((args) => args.filter((arg) => arg === "--event").length);
  assert.deepEqual(sizes.sort((x, y) => y - x), [8, 8, 4]);

  let release;
  cli.hold = new Promise((resolve) => { release = resolve; });
  const first = speakers.speaker({ agentId: "a", event: ids[0] }, paseo);
  while (cli.reads().length < 4) await tick();
  const second = speakers.speaker({ agentId: "a", event: ids[0] }, paseo);
  await tick();
  release();
  cli.hold = null;
  await Promise.all([first, second]);
  assert.equal(cli.reads().length, 5);

  // Large valid posts: a call whose output overflows the runner's bound is
  // split until each part fits, and every row is still verified.
  const big = Array.from({ length: 8 }, (_, n) => hex(300 + n));
  for (const id of big) cli.post(id, loki, { agent: true, content: "\u0001".repeat(100_000) });
  const before = cli.reads().length;
  const large = await Promise.all(big.map((id) => speakers.speaker({ agentId: "a", event: id }, paseo)));
  assert.ok(large.every((answer) => answer.role === "agent" && answer.content.length === 100_000));
  const parts = cli.reads().slice(before).map((args) => args.filter((arg) => arg === "--event").length);
  assert.deepEqual(parts, [8, 4, 4], "an overflowing call of 8 is retried as halves");

  // Malformed output and rows for events nobody asked about fail the read.
  const bad = fakeCli();
  bad.exec = async () => ({ code: 0, stdout: JSON.stringify([{ id: hex(999), root, author: alice, name: null, agent: false, you: false, content: "x" }]), stderr: "" });
  const strict = createSpeakers({ owner, exec: bad.exec, delayMs: 1 });
  await assert.rejects(strict.speaker({ agentId: "a", event: ids[0] }, paseo), /invalid speaker lookup output/);
  const noYou = createSpeakers({ owner, exec: async () => ({ code: 0, stdout: JSON.stringify([{ id: ids[0], root, author: alice, name: null, agent: false, content: "x" }]), stderr: "" }), delayMs: 1 });
  await assert.rejects(noYou.speaker({ agentId: "a", event: ids[0] }, paseo), /invalid speaker lookup output/);
  strict.close();
  noYou.close();
  speakers.close();
}

{
  // Every waiting request counts toward the bound, duplicates of one event
  // included, and capacity returns once their read settles.
  const cli = fakeCli();
  cli.post(hex(50), alice);
  let release;
  cli.hold = new Promise((resolve) => { release = resolve; });
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
  const paseo = fakePaseo({ a: session("a") });
  const held = Array.from({ length: 512 }, () => speakers.speaker({ agentId: "a", event: hex(50) }, paseo));
  while (cli.reads().length < 1) await tick();
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(50) }, paseo), /too many speaker lookups/);
  release();
  cli.hold = null;
  assert.equal((await Promise.all(held)).length, 512);
  assert.equal((await speakers.speaker({ agentId: "a", event: hex(50) }, paseo)).name, "Someone");
  speakers.close();
}

{
  // A session whose route moved: its recorded channel is stale, but the
  // bridge-reported link names the new channel and root as one pair.
  const cli = fakeCli();
  const moved = hex(12);
  cli.post(hex(60), loki, { agent: true, thread: moved, inChannel: elsewhere });
  cli.post(hex(61), alice, { thread: moved });
  const agents = {
    m: session("m", {
      persistence: { provider: PROVIDER, sessionId: alias },
      metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: `buzz://message?channel=${elsewhere}&id=${moved}` },
    }),
  };
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
  assert.equal((await speakers.speaker({ agentId: "m", event: hex(60) }, fakePaseo(agents))).role, "agent");
  assert.equal(cli.reads().at(-1)[5], elsewhere);
  // The same root in the stale channel is not this session's route.
  await assert.rejects(speakers.speaker({ agentId: "m", event: hex(61) }, fakePaseo(agents)), /not a readable message in this session's channel/);
  // An imported session that the bridge moved: its id still names the old
  // root, but the recorded link is now its only route.
  cli.post(hex(62), alice);
  agents.i = session("i", { metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: `buzz://message?channel=${elsewhere}&id=${moved}` } });
  await assert.rejects(speakers.speaker({ agentId: "i", event: hex(62) }, fakePaseo(agents)), /not a readable message in this session's channel/);
  speakers.close();
}

{
  // A move while a relay read is pending: the session id is unchanged, the
  // recorded link now names another route, so the old post is not returned.
  const cli = fakeCli();
  cli.post(hex(63), alice);
  const agents = { a: session("a") };
  let release;
  cli.hold = new Promise((resolve) => { release = resolve; });
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
  const pending = speakers.speaker({ agentId: "a", event: hex(63) }, fakePaseo(agents));
  while (cli.reads().length < 1) await tick();
  agents.a = session("a", { metadata: { [CHANNEL_KEY]: channel, [THREAD_KEY]: `buzz://message?channel=${elsewhere}&id=${hex(13)}` } });
  release();
  await assert.rejects(pending, /no longer in this session's thread/);
  speakers.close();
}

{
  // Session reads have a deadline, and shutdown fails a request waiting on one.
  const cli = fakeCli();
  cli.post(hex(64), alice);
  const stuck = fakePaseo({ a: session("a") }, { gate: new Promise(() => {}) });
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1, refreshTimeoutMs: 20 });
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(64) }, stuck), /session read timed out/);
  const agents = { a: session("a") };
  const paseo = fakePaseo(agents);
  let release;
  cli.hold = new Promise((resolve) => { release = resolve; });
  const slow = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
  const pending = slow.speaker({ agentId: "a", event: hex(64) }, paseo);
  while (cli.reads().length < 1) await tick();
  paseo.gate = new Promise(() => {});
  release();
  await tick();
  slow.close();
  await assert.rejects(pending, /stopping/);
  speakers.close();
}

{
  // The session is checked again after the relay read: one that closed,
  // left the provider, or moved meanwhile gets no content.
  for (const change of [
    (agents) => { delete agents.a; },
    (agents) => { agents.a = session("a", { provider: "claude" }); },
    (agents) => { agents.a = session("a", { persistence: { provider: PROVIDER, sessionId: other } }); },
  ]) {
    const cli = fakeCli();
    cli.post(hex(70), alice);
    const agents = { a: session("a") };
    let release;
    cli.hold = new Promise((resolve) => { release = resolve; });
    const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
    const pending = speakers.speaker({ agentId: "a", event: hex(70) }, fakePaseo(agents));
    while (cli.reads().length < 1) await tick();
    change(agents);
    release();
    await assert.rejects(pending, /no Paseo session|not a Buzz thread|no longer in this session's thread/);
    speakers.close();
  }
}

{
  // A session read that started before the relay read ended is too old for
  // the second check, even while it is still running.
  const cli = fakeCli();
  cli.post(hex(90), alice);
  cli.post(hex(91), alice);
  const agents = { a: session("a") };
  const paseo = fakePaseo(agents);
  let releaseCli, releaseRead;
  cli.hold = new Promise((resolve) => { releaseCli = resolve; });
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 1 });
  const first = speakers.speaker({ agentId: "a", event: hex(90) }, paseo);
  while (cli.reads().length < 1) await tick();
  // A second row starts a session read that sees the old session, and holds it.
  paseo.gate = new Promise((resolve) => { releaseRead = resolve; });
  const second = speakers.speaker({ agentId: "a", event: hex(91) }, paseo);
  await tick();
  agents.a = session("a", { provider: "claude" });
  paseo.gate = null;
  releaseCli();
  cli.hold = null;
  await assert.rejects(first, /not a Buzz thread/);
  releaseRead();
  // The second row's own check after its relay read sees the change too.
  await assert.rejects(second, /not a Buzz thread/);
  speakers.close();
}

{
  // Capacity is held from before the first session read, and rows rendered
  // together share one session read before and one after their relay read.
  const cli = fakeCli();
  for (let n = 0; n < 8; n++) cli.post(hex(80 + n), alice);
  let release;
  const paseo = fakePaseo({ a: session("a") }, { gate: new Promise((resolve) => { release = resolve; }) });
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 5 });
  const held = Array.from({ length: 512 }, (_, n) => speakers.speaker({ agentId: "a", event: hex(80 + (n % 8)) }, paseo));
  await tick();
  await assert.rejects(speakers.speaker({ agentId: "a", event: hex(80) }, paseo), /too many speaker lookups/);
  assert.equal(paseo.refreshes, 1, "one session read for every waiting request");
  paseo.gate = null;
  release();
  assert.equal((await Promise.all(held)).length, 512);
  // A full batch starts at once, so later duplicates form at most two more:
  // one running beside it and one waiting that every other duplicate joins.
  const reads = cli.reads().length;
  assert.ok(reads >= 1 && reads <= 3, String(reads));
  assert.ok(paseo.refreshes <= 1 + reads, `one fresh session read per relay read, not per request: ${paseo.refreshes}`);
  assert.equal((await speakers.speaker({ agentId: "a", event: hex(80) }, paseo)).name, "Someone");
  speakers.close();
}

{
  // close() fails waiting requests before they read anything.
  const cli = fakeCli();
  const speakers = createSpeakers({ owner, exec: cli.exec, delayMs: 50 });
  const waiting = speakers.speaker({ agentId: "a", event: hex(40) }, fakePaseo({ a: session("a") }));
  await tick();
  speakers.close();
  await assert.rejects(waiting, /stopping/);
  assert.equal(cli.calls.filter((args) => args.includes("speakers")).length, 0);
}

// --- The client's lookup memory: reuse, retry after failure, and bounds ---

{
  let clock = 0;
  const requests = [];
  let failing = false;
  const cache = createSpeakerCache({
    request: async (agentId, id) => {
      requests.push(`${agentId}/${id}`);
      if (failing) throw new Error("not verified");
      return { author: alice, name: "Alice", role: "person", content: "x".repeat(100) };
    },
    retryMs: 1000,
    maxEntries: 3,
    maxBytes: 500,
    now: () => clock,
  });
  const one = cache.lookup("a", hex(1));
  assert.equal(cache.lookup("a", hex(1)), one, "a pending lookup is shared");
  await one;
  assert.equal(cache.lookup("a", hex(1)), one, "a verified lookup is kept");
  const rebound = cache.lookup("a", hex(1), "channel|link");
  assert.notEqual(rebound, one, "a new channel and thread binding asks again");
  await rebound;
  requests.pop();
  const theirs = cache.lookup("b", hex(1));
  assert.notEqual(theirs, one, "each session asks for itself");
  await theirs;
  assert.equal(requests.length, 2);

  failing = true;
  await assert.rejects(cache.lookup("a", hex(2)));
  await assert.rejects(cache.lookup("a", hex(2)));
  assert.equal(requests.length, 3, "a failure is kept for the retry interval");
  clock = 1000;
  failing = false;
  await cache.lookup("a", hex(2));
  assert.equal(requests.length, 4, "then asked again");

  // Each verified answer holds 200 bytes; 500 bytes keep two.
  await cache.lookup("a", hex(3));
  assert.ok(cache.bytes <= 500, String(cache.bytes));
  assert.ok(cache.size <= 3);
  const kept = requests.length;
  await cache.lookup("a", hex(3));
  assert.equal(requests.length, kept, "the newest answer stays");
  await cache.lookup("a", hex(1));
  assert.equal(requests.length, kept + 1, "the oldest answer was dropped");
}

console.log("speakers: ok");
