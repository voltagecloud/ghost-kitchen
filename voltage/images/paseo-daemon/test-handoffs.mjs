import assert from "node:assert/strict";
import { PAUSED, REFRESH_FAILED, UNAVAILABLE, watchHandoff } from "./channels/client/handoff-watch.mjs";
import { liveBinding, registerHandoffs, reusedProviders } from "./channels/server/handoffs.mjs";
import { BLOCKER_KEY, PULLS_KEY, THREAD_KEY, reportedBlocker, summarizeHandoff } from "./channels/shared/handoffs.mjs";

const before = "2026-12-01T00:00:00Z";
const now = "2026-12-01T00:00:01Z";
const channel = "12345678-1234-1234-1234-123456789abc";
const root = "ab".repeat(32);
const prompt = "cd".repeat(32);
const url = `buzz://message?channel=${channel}&id=${root}`;
const otherRoot = "ef".repeat(32);
const otherUrl = `buzz://message?channel=${channel}&id=${otherRoot}`;
const link = (callId, href = url, turnId = "old") => ({ timestamp: before, turnId, item: {
  type: "tool_call", callId, status: "completed", name: "other",
  metadata: { title: "Buzz thread" }, detail: { type: "unknown", output: { url: href } },
} });
const thread = link(`buzz-thread:${root}`);
const note = (text, turnId = "live") => ({ timestamp: now, turnId, item: { type: "assistant_message", text } });
const tool = (n, turnId = "live") => ({ timestamp: now, turnId, item: {
  type: "tool_call", callId: `call-${n}`, status: "completed", name: "read", metadata: { title: `Read ${n}` },
  detail: { type: "unknown", output: null },
} });

// --- A scripted child agent ---------------------------------------------------

const tick = () => new Promise((resolve) => setTimeout(resolve, 15));
/** A child agent whose timeline the test scripts; every read is recorded. */
function fakeChild({ rows, agent: snapshot, epoch = "e1" }) {
  const state = {
    rows, agent: snapshot, epoch, reads: [], failTail: null, failBefore: null, writes: [], nextEpochs: [],
    failWrites: 0, log: [], beforeGate: null,
    agentListeners: new Set(), timelineListeners: new Set(), readyFails: false, released: 0,
  };
  // Row `n` of the timeline has sequence number `n`.
  const page = (entries, start, extra = {}) => ({
    error: null, agent: state.agent, epoch: state.epoch, reset: false,
    entries: entries.map((entry, n) => ({ seqStart: start + n, seqEnd: start + n, ...entry })),
    hasOlder: start > 0, startCursor: start > 0 ? { seq: start } : null,
    endCursor: entries.length > 0 ? { epoch: state.epoch, seq: start + entries.length - 1 } : null, ...extra,
  });
  const child = {
    setMetadata: async (patch) => {
      state.log.push("write");
      if (state.failWrites > 0) {
        state.failWrites -= 1;
        throw new Error("metadata unavailable");
      }
      state.writes.push(patch);
      state.agent = { ...state.agent, metadata: { ...state.agent.metadata, ...patch } };
    },
    subscribe(listener) {
      state.agentListeners.add(listener);
      return () => { state.agentListeners.delete(listener); state.released += 1; };
    },
    timeline: {
      async refetch(options) {
        state.reads.push(options.direction);
        state.log.push(options.direction);
        if (options.direction === "before" && state.beforeGate) await state.beforeGate;
        if (options.direction === "tail") {
          if (state.failTail) return { ...page([], 0), error: state.failTail };
          const start = Math.max(0, state.rows.length - options.limit);
          return page(state.rows.slice(start), start);
        }
        if (state.failBefore) return { ...page([], 0), error: state.failBefore };
        const end = options.cursor.seq;
        const start = Math.max(0, end - options.limit);
        return { ...page(state.rows.slice(start, end), start), epoch: state.nextEpochs.shift() ?? state.epoch };
      },
      subscribe(listener) {
        state.timelineListeners.add(listener);
        const off = () => { state.timelineListeners.delete(listener); state.released += 1; };
        off.ready = state.readyFails ? Promise.reject(new Error("no subscription")) : Promise.resolve();
        return off;
      },
    },
  };
  const paseo = { agents: { ref: (id) => { assert.equal(id, "child"); return child; } } };
  const emit = (event) => { for (const listener of state.timelineListeners) listener({ agentId: "child", event }); };
  return { state, paseo, emit };
}
const childAgent = (extra = {}) => ({
  id: "child", status: "running", updatedAt: now, lastUserMessageAt: now, activeTurn: { turnId: "live" },
  labels: { "paseo.parent-agent-id": "parent" }, metadata: {}, ...extra,
});
const watch = (fake, slots = { used: 0, max: 16 }, seed = undefined) => {
  const states = [];
  const stopWatch = watchHandoff(fake.paseo, "child", "parent", (state) => states.push(state), { slots, delayMs: 1, seed });
  return { states, stop: stopWatch, slots, last: () => states.at(-1) };
};
const manyTools = (count) => Array.from({ length: count }, (_, n) => tool(n));

// --- The daemon hooks ---------------------------------------------------------

const hooks = {};
let stopped = 0;
const stop = registerHandoffs({
  addHook(name, handler) {
    hooks[name] = handler;
    return () => { stopped += 1; };
  },
}, async () => ({
  brokkr: { extends: "acp", label: "Brokkr", command: ["buzz", "acp-bridge", "--agent", "fixture"] },
  codex: { label: "ChatGPT" },
}), [1, 1, 1]);
assert.deepEqual(Object.keys(hooks).sort(), ["agent.create.after", "agent.turn.after", "agent.turn.before"]);

const appended = [];
const agent = { id: "child", parentAgentId: "parent", provider: "brokkr", title: "Fix builds", metadata: {} };
const parentContext = { paseo: { agents: {
  ref(id) {
    assert.equal(id, "parent");
    return { refresh: async () => ({ agent: { id } }), timeline: { append: async (item) => appended.push(item) } };
  },
} } };
const onCreate = hooks["agent.create.after"];
await onCreate({ agent: { ...agent, parentAgentId: null } }, parentContext);
await onCreate({ agent: { ...agent, provider: "codex" } }, parentContext);
await onCreate({ agent }, { paseo: { agents: { ref: () => ({ refresh: async () => null }) } } });
assert.deepEqual(appended, []);
await onCreate({ agent }, parentContext);
assert.deepEqual(appended, [{
  type: "plugin", id: "buzz-handoff:child", kind: "buzz-handoff", version: 1,
  data: { childId: "child", label: "Brokkr", title: "Fix builds" },
}]);

// After each turn the daemon records the child's newest bridge link; a forged
// or absent link records nothing, and a failed read is reported.
const onTurn = hooks["agent.turn.after"];
const turnEnd = link(`buzz-thread:${root}:${prompt}`, url, "live");
const pr = (n, turnId = "live") => note(`Opened https://github.com/o/r/pull/${n}.`, turnId);
const pullUrl = (n) => `https://github.com/o/r/pull/${n}`;
const RECORDED = "buzz-channels.recorded";
const mark = (seq, epoch = "e1") => ({ [RECORDED]: { epoch, seq } });
/** Run the turn hook against a scripted child; returns the child's fake. */
const endTurn = async (rows, { metadata = {}, provider = "brokkr", parentAgentId = "parent", fake } = {}) => {
  const child = fake ?? fakeChild({ rows, agent: childAgent({ metadata }) });
  await onTurn({ agent: { ...agent, provider, parentAgentId, metadata: {} }, turnId: "live" }, { paseo: child.paseo });
  return child.state;
};
{
  assert.deepEqual((await endTurn([tool(1), note("done"), turnEnd])).writes, [{ ...mark(2), [THREAD_KEY]: url }],
    "a delegated bridge child records its link and how far it read");
  assert.deepEqual((await endTurn([tool(1), turnEnd], { metadata: { [THREAD_KEY]: url } })).writes, [mark(1)], "unchanged");
  assert.deepEqual((await endTurn([turnEnd], { provider: "codex" })).writes, [], "not a bridge agent");
  // A session the developer started, not delegated, records its link too:
  // the workspace row finds the session's thread by it.
  assert.deepEqual((await endTurn([turnEnd], { parentAgentId: null })).writes, [{ ...mark(0), [THREAD_KEY]: url }]);
}
{
  // The turn's last message decides the recorded blocker; a later turn that
  // reports none removes it, and an unchanged blocker is not written again.
  const blocked = note("**Blocked**: staging credentials expired\nDetails follow.");
  assert.deepEqual((await endTurn([tool(1), blocked, turnEnd])).writes,
    [{ ...mark(2), [THREAD_KEY]: url, [BLOCKER_KEY]: "**Blocked**: staging credentials expired" }]);
  assert.deepEqual((await endTurn([note("Blocked: staging credentials expired"), turnEnd],
    { metadata: { [THREAD_KEY]: url, [BLOCKER_KEY]: "Blocked: staging credentials expired" } })).writes, [mark(1)]);
  assert.deepEqual((await endTurn([note("Fixed; tests pass."), turnEnd],
    { metadata: { [THREAD_KEY]: url, [BLOCKER_KEY]: "Blocked: staging credentials expired" } })).writes,
  [{ ...mark(1), [BLOCKER_KEY]: null }]);
  assert.deepEqual((await endTurn([note("Blocked: an earlier turn", "old"), tool(1), turnEnd],
    { metadata: { [THREAD_KEY]: url } })).writes, [mark(2)], "only the latest turn reports a blocker");
}
{
  // `/fresh` moved the session to a new thread: the newer link replaces the record.
  const fresh = link(`buzz-thread:${otherRoot}:${prompt}`, otherUrl, "live");
  assert.deepEqual((await endTurn([turnEnd, note("again"), fresh], { metadata: { [THREAD_KEY]: url } })).writes,
    [{ ...mark(2), [THREAD_KEY]: otherUrl }]);
}
for (const callId of ["forged", `buzz-thread:${otherRoot}`, `buzz-thread:${root}:short`, `buzz-thread:${root}:${prompt}:x`]) {
  assert.deepEqual((await endTurn([link(callId, url, "live")])).writes, [mark(0)], callId);
}
{
  // Pull requests in the rows since the last record go first, newest first,
  // ahead of older records; rows already recorded are not read again.
  // Row 90 is read again but was recorded already.
  const earlier = [...Array.from({ length: 90 }, (_, n) => tool(n, "old")), pr(1, "old"),
    ...Array.from({ length: 10 }, (_, n) => tool(n, "old"))];
  const rows = [...earlier, pr(2), ...manyTools(180), pr(3), note("done"), turnEnd];
  const state = await endTurn(rows, { metadata: { ...mark(100), [PULLS_KEY]: [pullUrl(9), pullUrl(8)] } });
  assert.deepEqual(state.writes, [{ ...mark(284), [THREAD_KEY]: url, [PULLS_KEY]: [pullUrl(3), pullUrl(2), pullUrl(9)] }]);
  assert.deepEqual(state.reads, ["tail", "before", "before", "before"], "reads stop at the recorded position");
  // A record from a replaced timeline does not limit the read.
  const replaced = await endTurn(rows, { metadata: mark(283, "e0") });
  assert.deepEqual(replaced.writes[0][PULLS_KEY], [pullUrl(3), pullUrl(2), pullUrl(1)]);
}

{
  const pending = fakeChild({ rows: [{ turnId: "live", item: { type: "tool_call", status: "completed",
    metadata: { title: "Buzz prompt signed" }, callId: `buzz-thread:signed:${channel}:${root}:${prompt}` } },
    ...manyTools(60)], agent: childAgent({ provider: "builder" }) });
  const pendingTimeline = pending.paseo.agents.ref("child").timeline;
  const fetch = pendingTimeline.refetch;
  pendingTimeline.refetch = async (options) => {
    const page = await fetch(options);
    if (options.direction === "before") pending.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "live"));
    return page;
  };
  await assert.rejects(liveBinding(pending.paseo, "child"), /unavailable/);
  const idle = childAgent({ activeTurn: null, status: "idle" });
  const old = fakeChild({ rows: [thread, ...manyTools(600)], agent: idle });
  assert.equal((await liveBinding(old.paseo, "child")).recorded, url);
  const timeline = old.paseo.agents.ref("child").timeline;
  const read = timeline.refetch;
  timeline.refetch = async (options) => options.direction === "before"
    ? { ...await read(options), entries: [], hasOlder: false } : read(options);
  await assert.rejects(liveBinding(old.paseo, "child"), /unavailable/);
  await assert.rejects(endTurn(null, { fake: old }), /incomplete/);
  assert.equal(old.state.writes.length, 0);
  for (const persistent of [false, true]) {
    const failed = fakeChild({ rows: [turnEnd], agent: idle });
    const timeline = failed.paseo.agents.ref("child").timeline;
    const read = timeline.refetch;
    let count = 0;
    timeline.refetch = (options) => {
      count++;
      if (count === 2 || (persistent && count === 4)) throw new Error("confirmation failed");
      return read(options);
    };
    const result = endTurn(null, { fake: failed });
    if (persistent) await assert.rejects(result, /confirmation failed/);
    else assert.equal((await result).agent.metadata[THREAD_KEY], url);
  }
  const quick = fakeChild({ rows: [turnEnd], agent: idle });
  quick.state.failWrites = 1;
  await endTurn(null, { fake: quick });
  assert.equal(quick.state.agent.metadata[THREAD_KEY], url);
}

{
  // A failed write is caught up by the next turn: its pull request is still
  // in the rows since the last record.
  const fake = fakeChild({ rows: [pr(1), note("done"), turnEnd], agent: childAgent({ metadata: {} }) });
  fake.state.failWrites = 1;
  await assert.rejects(endTurn(null, { fake }), /metadata unavailable/);
  fake.state.rows.push(note("next", "next"), link(`buzz-thread:${root}:${prompt}`, url, "next"));
  await endTurn(null, { fake });
  assert.deepEqual(fake.state.writes, [{ ...mark(4), [THREAD_KEY]: url, [PULLS_KEY]: [pullUrl(1)] }]);
}
{
  // A message the running turn may still extend is not recorded, and the
  // position stops before it, so the next record reads it whole.
  const streaming = note(`Opened ${pullUrl(70)}`);
  const fake = fakeChild({ rows: [tool(1), turnEnd, streaming], agent: childAgent({ metadata: {} }) });
  await endTurn(null, { fake });
  assert.deepEqual(fake.state.writes, [{ ...mark(1), [THREAD_KEY]: url }]);
  fake.state.rows[2] = note(`Opened ${pullUrl(7013)}`);
  fake.state.rows.push(link(`buzz-thread:${root}:${prompt}`, url, "live"));
  await endTurn(null, { fake });
  assert.deepEqual(fake.state.writes.at(-1), { ...mark(3), [PULLS_KEY]: [pullUrl(7013)] });
}
{
  // A row that changed after the recorded position is read again even when
  // it started before it; a malformed position reads the bounded window.
  const grown = { ...pr(5), seqStart: 1, seqEnd: 4 };
  assert.deepEqual((await endTurn([tool(1), grown, tool(2), tool(3), turnEnd], { metadata: mark(3) })).writes,
    [{ ...mark(4), [THREAD_KEY]: url, [PULLS_KEY]: [pullUrl(5)] }]);
  assert.deepEqual((await endTurn([pr(1), tool(1), turnEnd], { metadata: { [RECORDED]: { epoch: "e1", seq: "2" } } })).writes,
    [{ ...mark(2), [THREAD_KEY]: url, [PULLS_KEY]: [pullUrl(1)] }]);
}
{
  // Records of one child run one at a time: a slow record finishes before
  // the next one reads, which then sees its position and links.
  const fake = fakeChild({ rows: [pr(1), ...manyTools(60), turnEnd], agent: childAgent({ metadata: {} }) });
  let release;
  fake.state.beforeGate = new Promise((resolve) => { release = resolve; });
  const slow = endTurn(null, { fake });
  await tick();
  fake.state.rows.push(pr(2, "next"), link(`buzz-thread:${otherRoot}:${prompt}`, otherUrl, "next"));
  const next = endTurn(null, { fake });
  await tick();
  assert.deepEqual(fake.state.log, ["tail", "before"], "the next record waits");
  fake.state.beforeGate = null;
  release();
  await Promise.all([slow, next]);
  assert.deepEqual(fake.state.log, ["tail", "before", "write", "tail", "write"]);
  assert.deepEqual(fake.state.writes.at(-1), { ...mark(63), [THREAD_KEY]: otherUrl, [PULLS_KEY]: [pullUrl(2), pullUrl(1)] });
}
{
  // Reads stay bounded after a very long turn, and a replaced timeline records nothing.
  assert.equal((await endTurn([pr(1), ...manyTools(1000), turnEnd])).reads.length, 8);
  const fake = fakeChild({ rows: [pr(1), ...manyTools(80), turnEnd], agent: childAgent({ metadata: {} }) });
  fake.state.nextEpochs = ["e2"];
  assert.deepEqual((await endTurn(null, { fake })).writes, []);
}
{
  const fake = fakeChild({ rows: [], agent: childAgent() });
  fake.state.failTail = "unavailable";
  await assert.rejects(endTurn(null, { fake }), /could not read delegated agent child/);
  assert.deepEqual(fake.state.writes, []);
}
{
  // A session with no recorded thread gets the link the bridge reports while
  // its first turn still runs; reads back off and stop when the hook's signal
  // aborts. A provider that is not a bridge reads nothing.
  const onStart = hooks["agent.turn.before"];
  const start = async (fake, { metadata = {}, provider = "brokkr", signal = new AbortController().signal } = {}) => {
    await onStart({ agent: { ...agent, provider, parentAgentId: null, metadata }, turnId: "live" }, { paseo: fake.paseo, signal });
    return fake.state;
  };
  const rows = () => [tool(1), link(`buzz-thread:${root}`, url, "live"), tool(2)];
  const confirmed = { [THREAD_KEY]: url, "buzz-channels.confirmed-turn": {
    epoch: "e1", turnId: "live", promptAt: now, link: url,
  } };
  for (const provider of ["builder", "buzz-threads"]) {
    const literal = fakeChild({
      agent: childAgent({ provider, metadata: { ...confirmed,
        "buzz-channels.confirmed-turn": { epoch: "e1", turnId: "old", promptAt: before, link: url } } }),
      rows: [thread, ...manyTools(550),
        { turnId: "live", item: { type: "user_message", text: "/fresh ideas" } },
        { turnId: "live", item: { type: "tool_call", metadata: { title: "Buzz prompt signed" },
          status: "completed", callId: `buzz-thread:signed:${channel}:${root}:${prompt}` } }],
    });
    const resolve = () => liveBinding(literal.paseo, "child");
    assert.equal((await resolve()).recorded, url);
    const marker = literal.state.rows.pop();
    await assert.rejects(resolve(), /unavailable/);
    literal.state.rows.push({ ...marker, item: { ...marker.item, callId: marker.item.callId.replace(root, otherRoot) } });
    await assert.rejects(resolve(), /unavailable/);
    literal.state.rows.pop();
    literal.state.rows.push(marker);
    delete literal.state.agent.metadata["buzz-channels.confirmed-turn"];
    await assert.rejects(resolve(), /unavailable/);
    literal.state.rows.push(link(`buzz-thread:${root}`, url, "live"));
    assert.equal((await resolve()).recorded, url, "relay confirmation repairs a pre-upgrade chat");
  }
  const old = { [THREAD_KEY]: otherUrl };
  const moved = fakeChild({ rows: rows(), agent: childAgent({ metadata: old }) });
  await start(moved, { metadata: old });
  assert.deepEqual(moved.state.writes, [confirmed]);
  moved.state.rows.push(...manyTools(550));
  const binding = () => liveBinding(moved.paseo, "child");
  assert.equal((await binding()).recorded, url, "a confirmed running turn outlives the bounded window");
  moved.state.agent.activeTurn = null;
  moved.state.agent.status = "idle";
  assert.equal((await binding()).recorded, url, "peer activity after the turn does not invalidate the link");
  moved.state.agent.activeTurn = { turnId: "switch" };
  moved.state.agent.lastUserMessageAt = "2026-12-01T00:00:03Z";
  moved.state.rows.push({ turnId: "switch", item: { type: "user_message", text: "/fresh" } }, ...manyTools(550));
  await assert.rejects(binding(), /unavailable/);
  moved.state.agent.activeTurn = null;
  await assert.rejects(binding(), /unavailable/, "a failed switch cannot restore the old proof");
  assert.deepEqual((await start(fakeChild({ rows: rows(), agent: childAgent() }), { provider: "codex" })).reads, []);
  for (const provider of ["brokkr", "buzz-threads"]) {
    const follow = fakeChild({ rows: [thread, { turnId: "live", item: { type: "user_message", text: "continue" } }],
      agent: childAgent({ provider, metadata: { [THREAD_KEY]: url } }) });
    if (provider === "brokkr") follow.state.rows.push({ turnId: "live", item: {
      type: "tool_call", metadata: { title: "Buzz prompt signed" }, status: "completed",
      callId: `buzz-thread:signed:${channel}:${root}:${prompt}`,
    } });
    await start(follow, { provider, metadata: follow.state.agent.metadata });
    follow.state.rows.push(...manyTools(600));
    assert.equal((await liveBinding(follow.paseo, "child")).recorded, url);
    follow.state.agent.activeTurn = null;
    follow.state.agent.status = "idle";
    await endTurn(null, { fake: follow, provider });
    assert.equal((await liveBinding(follow.paseo, "child")).recorded, url);
  }
  // No-mention replies can finish before the first delayed probe fires.
  for (const text of ["quick reply", "/fresh unresolved", "imported"]) {
    const quick = fakeChild({ rows: [thread, { turnId: "live", item: { type: "user_message", text } }],
      agent: childAgent({ provider: "buzz-threads", status: "idle", activeTurn: null,
        metadata: { [THREAD_KEY]: url } }) });
    if (text === "imported") {
      quick.state.rows[0] = { item: { type: "user_message", text: "/fresh from history" } };
      quick.state.agent.persistence = { provider: "buzz-threads", sessionId: root };
      quick.state.agent.metadata["buzz-channels.import-position"] = { seq: 0, epoch: "e1", link: url };
    }
    await endTurn(null, { fake: quick, provider: "buzz-threads" });
    quick.state.rows.push(...manyTools(550));
    const reopen = () => liveBinding(quick.paseo, "child");
    if (text.startsWith("/fresh")) await assert.rejects(reopen(), /unavailable/);
    else assert.equal((await reopen()).recorded, url);
  }
  // The recorder already covered row 64. Only route verification needs
  // the older page, so the append happens during that check.
  for (const change of ["peer", "turn", "epoch", "route", "burst"]) {
    const quick = fakeChild({ rows: [thread, ...manyTools(65),
      { turnId: "live", item: { type: "user_message", text: "reply" } }],
      agent: childAgent({ provider: "buzz-threads", status: "idle", activeTurn: null,
        metadata: { ...mark(64), [THREAD_KEY]: url } }) });
    const timeline = quick.paseo.agents.ref("child").timeline;
    const read = timeline.refetch;
    let appended = false;
    timeline.refetch = async (options) => {
      const page = await read(options);
      if (!appended && options.direction === "before") {
        appended = true;
        quick.state.rows.push({ item: { type: "assistant_message", text: "peer" } });
        if (change === "turn") quick.state.agent = { ...quick.state.agent, lastUserMessageAt: "later" };
        if (change === "epoch") quick.state.epoch = "new";
        if (change === "burst") quick.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "later"), ...manyTools(80));
        if (change === "route") quick.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "later"));
      }
      return page;
    };
    await endTurn(null, { fake: quick, provider: "buzz-threads" });
    assert.ok(appended);
    quick.state.rows.push(...manyTools(550));
    if (change === "peer") assert.equal((await liveBinding(quick.paseo, "child")).recorded, url);
    else assert.equal(quick.state.agent.metadata["buzz-channels.confirmed-turn"], undefined, change);
  }
  const found = await start(fakeChild({ rows: rows(), agent: childAgent() }));
  assert.deepEqual(found.writes, [confirmed]);
  assert.deepEqual(found.reads, ["tail", "tail"], "one read finds the link, one checks for a newer record");
  // The relay accepts the root after the first read: the next read finds it.
  const late = fakeChild({ rows: [tool(1)], agent: childAgent() });
  const { timeline } = late.paseo.agents.ref("child");
  const read = timeline.refetch;
  timeline.refetch = async (options) => {
    const page = await read(options);
    if (late.state.reads.length === 1) late.state.rows.push(link(`buzz-thread:${root}`, url, "live"));
    return page;
  };
  const lateState = await start(late);
  assert.deepEqual([lateState.reads, lateState.writes], [["tail", "tail", "tail"], [confirmed]]);
  const none = await start(fakeChild({ rows: [tool(1), link("forged", url, "live")], agent: childAgent() }));
  assert.deepEqual([none.reads.length, none.writes], [3, []], "three backed-off reads, no forged link");
  const stopping = new AbortController();
  stopping.abort();
  assert.deepEqual((await start(fakeChild({ rows: rows(), agent: childAgent() }), { signal: stopping.signal })).reads, []);
  // The hook ends while a read is pending: nothing is written after it.
  for (const abortAt of [1, 2]) {
    const ending = new AbortController();
    const cut = fakeChild({ rows: rows(), agent: childAgent() });
    const cutTimeline = cut.paseo.agents.ref("child").timeline;
    const cutRead = cutTimeline.refetch;
    cutTimeline.refetch = async (options) => {
      const page = await cutRead(options);
      if (cut.state.reads.length === abortAt) ending.abort();
      return page;
    };
    const ended = await start(cut, { signal: ending.signal });
    assert.deepEqual([ended.reads.length, ended.writes], [abortAt, []], `aborted during read ${abortAt}`);
  }
  // The hook ends during a read that finds no link: it returns without
  // waiting out the next backoff.
  {
    const slowHooks = {};
    const stopSlow = registerHandoffs({ addHook(name, handler) { slowHooks[name] = handler; return () => {}; } },
      async () => ({ brokkr: { extends: "acp", label: "Brokkr", command: ["buzz", "acp-bridge", "--agent", "fixture"] } }), [1, 60_000]);
    const ending = new AbortController();
    const quiet = fakeChild({ rows: [tool(1)], agent: childAgent() });
    const quietTimeline = quiet.paseo.agents.ref("child").timeline;
    const quietRead = quietTimeline.refetch;
    quietTimeline.refetch = async (options) => { const page = await quietRead(options); ending.abort(); return page; };
    const began = Date.now();
    await slowHooks["agent.turn.before"]({ agent: { ...agent, provider: "brokkr", parentAgentId: null, metadata: {} }, turnId: "live" },
      { paseo: quiet.paseo, signal: ending.signal });
    assert.ok(Date.now() - began < 5_000, "no wait after the hook ended");
    assert.deepEqual([quiet.state.reads.length, quiet.state.writes], [1, []]);
    stopSlow();
  }
  // The turn's end recorded a thread first: the early link does not replace it.
  const raced = fakeChild({ rows: rows(), agent: childAgent({ metadata: { [THREAD_KEY]: otherUrl } }) });
  assert.deepEqual((await start(raced)).writes, []);
}
{
  // Every turn of every agent asks for the providers: a read serves for ten
  // seconds, and a failed read is not reused.
  let reads = 0, time = 0, fail = true;
  const providers = reusedProviders(async () => { reads += 1; if (fail) throw new Error("config unreadable"); return {}; }, () => time);
  await assert.rejects(providers(), /config unreadable/);
  fail = false;
  await providers();
  await providers();
  assert.equal(reads, 2);
  time = 10_000;
  await providers();
  assert.equal(reads, 3);
}
// The blocker rule reads only the newest message of the newest turn.
assert.equal(reportedBlocker([note("Blocked: x", "old"), note("done", "live")], {}), null);
assert.equal(reportedBlocker([note("done", "old"), note("blocked:   y\nmore", "live")], {}), "blocked:   y");
assert.equal(reportedBlocker([note("Blocked: x", "live"), note("   ", "live")], {}), "Blocked: x", "an empty message is skipped");
assert.equal(reportedBlocker([note("Blocked: x", "old")], { activeTurn: { turnId: "live" } }), null, "the running turn has no message yet");
{
  const pending = fakeChild({ rows: [turnEnd], agent: childAgent() });
  let release;
  const timeline = pending.paseo.agents.ref("child").timeline;
  const read = timeline.refetch;
  timeline.refetch = (options) => new Promise((resolve) => { release = () => resolve(read(options)); });
  const first = endTurn(null, { fake: pending, provider: "buzz-threads" });
  const second = endTurn(null, { fake: pending, provider: "buzz-threads" });
  await tick();
  stop();
  release();
  await Promise.all([first, second]);
  assert.deepEqual(pending.state.reads, ["tail"], "queued recorder stopped before reading");
  assert.deepEqual(pending.state.writes, [], "paused recorder stopped before writing");
}
assert.equal(stopped, 3, "cleanup removes every hook");

// --- The card summary ---------------------------------------------------------

const active = { updatedAt: now, status: "running", activeTurn: { turnId: "live" }, lastUserMessageAt: now };
{
  const marker = (callId, title) => ({ ...tool(1), item: { ...tool(1).item, callId, metadata: { title } } });
  const signed = marker(`buzz-thread:signed:${channel}:${root}:${prompt}`, "Buzz prompt signed");
  const pickup = marker(`buzz-thread:started:${prompt}`, "Worker picked up prompt");
  const completed = marker(`buzz-thread:completed:${prompt}`, "Worker turn completed");
  const callback = { ...active, status: "idle", attentionReason: "finished" };
  const sent = [tool(0, "old"), signed, link(`buzz-thread:${root}`, url, "live")];
  assert.equal(summarizeHandoff(active, sent).status, "Awaiting pickup");
  assert.equal(summarizeHandoff(active, [...sent, marker(`buzz-thread:started:${root}`, "Worker picked up prompt")]).status, "Awaiting pickup");
  assert.equal(summarizeHandoff(active, [...sent, pickup]).status, "Picked up");
  assert.equal(summarizeHandoff(active, [...sent, pickup, tool(2)]).status, "Running");
  assert.equal(summarizeHandoff(callback, [...sent, note("I did not start: refused")]).status, "Unconfirmed");
  assert.equal(summarizeHandoff(callback, [...sent, pickup, completed]).status, "Turn completed");
  const end = link(`buzz-thread:${root}:${prompt}`, url, "live");
  assert.equal(summarizeHandoff(callback, [tool(96), completed, end]).status, "Turn completed");
  assert.equal(summarizeHandoff(callback, [tool(96), end]).status, "Unconfirmed");
  for (const provider of ["buzz-threads", "buzz-threads/buzz"]) {
    assert.equal(summarizeHandoff({ ...callback, provider }, [end]).status, "Finished");
  }
  assert.equal(summarizeHandoff(callback, [...sent, pickup, completed, note("Blocked: waiting for approval")]).status, "Blocked");
}
assert.equal(summarizeHandoff({ status: "idle", updatedAt: before }, []).status, "Starting");
const running = summarizeHandoff(active, [thread, note("Blocked: old policy", "old"),
  note("Running tests. https://github.com/voltagecloud/ghost-kitchen/pull/260"), {
    timestamp: now, turnId: "live", item: { type: "user_message", text: "Use https://github.com/test/ignored/pull/2" },
  }]);
assert.equal(running.status, "Running");
assert.equal(running.detail, "Running tests. https://github.com/voltagecloud/ghost-kitchen/pull/260");
assert.equal(running.thread, url);
assert.deepEqual(running.pulls, ["https://github.com/voltagecloud/ghost-kitchen/pull/260"]);
assert.deepEqual(running.activity.map((entry) => entry.text), [
  "Running tests. https://github.com/voltagecloud/ghost-kitchen/pull/260", "Blocked: old policy",
], "links are not activity");
assert.equal(summarizeHandoff(active, [note("Blocked: awaiting credentials")]).status, "Blocked");
{
  const row = tool(1);
  const transport = { ...row, item: { ...row.item, name: "agent_message", metadata: { title: "agent_message" } } };
  const shown = summarizeHandoff(active, [note("Checking the staging plan"), transport]);
  assert.equal(shown.detail, "Checking the staging plan");
  assert.deepEqual(shown.activity.map(({ text }) => text), ["Checking the staging plan"]);
}
assert.equal(summarizeHandoff({ ...active, pendingPermissions: [{}] }, []).detail, "Waiting for approval");
assert.equal(summarizeHandoff({ ...active, status: "idle", attentionReason: "finished" }, [], running).status, "Finished");
assert.equal(summarizeHandoff({ ...active, status: "idle" }, [], running).status, "Idle");
assert.equal(summarizeHandoff({ ...active, status: "idle" }, [], running).thread, url);
assert.equal(summarizeHandoff(active, [{ ...thread, item: { ...thread.item, callId: "forged" } }]).thread, null);
assert.equal(summarizeHandoff(active, [link(`buzz-thread:${otherRoot}`)]).thread, null, "the call id names the linked root");
assert.equal(summarizeHandoff(active, [{ ...thread, item: { ...thread.item, status: "running" } }]).thread, null);
assert.equal(summarizeHandoff(active, [link(`buzz-thread:${root}`, "https://example.com/")]).thread, null);
assert.equal(summarizeHandoff(active, [thread, turnEnd, link(`buzz-thread:${otherRoot}`, otherUrl)]).thread, otherUrl,
  "the newest link wins");
// The record from the daemon applies when the rows read hold no link.
assert.equal(summarizeHandoff({ ...active, metadata: { [THREAD_KEY]: url } }, [note("busy")]).thread, url);
assert.equal(summarizeHandoff({ ...active, metadata: { [THREAD_KEY]: "javascript:alert(1)" } }, []).thread, null);
assert.equal(summarizeHandoff({ ...active, metadata: { [THREAD_KEY]: url } }, [link(`buzz-thread:${otherRoot}`, otherUrl)]).thread,
  otherUrl, "a newer link read beats the record");
assert.deepEqual(summarizeHandoff(active, [note("See https://github.com/o/r/pull/12/files and https://github.com/o/r/pull/13/ and https://github.com/o/r/pull/14?w=1")]).pulls,
  ["https://github.com/o/r/pull/12", "https://github.com/o/r/pull/13", "https://github.com/o/r/pull/14"]);
assert.equal(summarizeHandoff({ ...active, title: "Renamed" }, []).title, "Renamed");
// Pull requests: those in the rows read first, then a record that changed
// since the last read, then those read before, then the record; unknown
// records are ignored, and the card shows three.
assert.deepEqual(summarizeHandoff({ ...active, metadata: { [PULLS_KEY]: [pullUrl(1), pullUrl(4)] } },
  [pr(4)], { pulls: [pullUrl(5)], storedPulls: [] }).pulls, [pullUrl(4), pullUrl(1), pullUrl(5)]);
assert.deepEqual(summarizeHandoff({ ...active, metadata: { [PULLS_KEY]: [pullUrl(1)] } },
  [], { pulls: [pullUrl(5), pullUrl(6), pullUrl(7)], storedPulls: [pullUrl(1)] }).pulls,
[pullUrl(5), pullUrl(6), pullUrl(7)], "an unchanged record stays behind what the card read");
assert.deepEqual(summarizeHandoff({ ...active, metadata: { [PULLS_KEY]: [
  "https://evil.example/pull/1", pullUrl(1), `${pullUrl(2)}/files`, 7, pullUrl(3), pullUrl(4), pullUrl(5),
] } }, []).pulls, [pullUrl(1), pullUrl(3), pullUrl(4)]);
assert.deepEqual(summarizeHandoff({ ...active, metadata: { [PULLS_KEY]: "not a list" } }, []).pulls, []);
assert.deepEqual(summarizeHandoff(active, [pr(1), pr(2), pr(3), pr(4)]).pulls, [pullUrl(4), pullUrl(3), pullUrl(2)]);
{
  // While the running turn may still extend its newest message, a link at
  // the end of that message is not shown: `pull/70` may become `pull/7013`.
  const streaming = note(`Opened ${pullUrl(70)}`);
  assert.deepEqual(summarizeHandoff(active, [streaming]).pulls, []);
  assert.deepEqual(summarizeHandoff(active, [note(`Opened ${pullUrl(70)} and more`)]).pulls, [pullUrl(70)]);
  assert.deepEqual(summarizeHandoff(active, [streaming, tool(1)]).pulls, [pullUrl(70)], "a later row closes it");
  assert.deepEqual(summarizeHandoff({ ...active, activeTurn: null, status: "idle" }, [streaming]).pulls, [pullUrl(70)]);
  assert.deepEqual(summarizeHandoff(active, [{ ...streaming, turnId: "old" }]).pulls, [pullUrl(70)], "another turn's message is done");
}
{
  // A pull request number cut at the 4000-character read limit is not shown.
  const at = (text) => note(`${"x".repeat(4000 - text.length)}${text}`);
  assert.deepEqual(summarizeHandoff(active, [at(`${pullUrl(12)}`), tool(1)]).pulls, [pullUrl(12)]);
  const cut = at(`${pullUrl(12)}`);
  cut.item.text += "34 more";
  assert.deepEqual(summarizeHandoff(active, [cut, tool(1)]).pulls, []);
  const word = at(`${pullUrl(12)}`);
  word.item.text += "abc";
  assert.deepEqual(summarizeHandoff(active, [word, tool(1)]).pulls, [], "any continuation but a terminator is a cut");
  const ended = at(`${pullUrl(12)}`);
  ended.item.text += ". done";
  assert.deepEqual(summarizeHandoff(active, [ended, tool(1)]).pulls, [pullUrl(12)]);
}

// --- The card's watch: the same code the timeline renderer runs -----------------


{
  const fake = fakeChild({ rows: [thread, ...manyTools(60)], agent: childAgent({ metadata: { [THREAD_KEY]: url } }) });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, url);
  fake.state.agent.activeTurn = { turnId: "fresh" };
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, url);
  fake.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "fresh"), ...manyTools(150));
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, otherUrl, "a new turn backfills past stale metadata");
  card.stop();
}
{
  // A confirmation can arrive after both the turn and its idle refresh.
  const fake = fakeChild({ rows: [thread, ...manyTools(60)],
    agent: childAgent({ activeTurn: null, status: "idle", metadata: { [THREAD_KEY]: url } }) });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, url);
  fake.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "late"), ...manyTools(150));
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, otherUrl, "idle card recovers the missed link");
  fake.state.reads = [];
  fake.state.rows.push(note("more"));
  fake.emit({ type: "timeline" });
  await tick();
  assert.deepEqual(fake.state.reads, ["tail"], "overlapping updates need no backfill");
  assert.equal(card.last().progress.thread, otherUrl);
  card.stop();
}
{
  // Cold mount after a long turn: the root link and the reported pull
  // request are 500 rows back, beyond the 400 rows a card reads. The
  // daemon's record keeps them.
  const fake = fakeChild({ rows: [thread, pr(12), ...manyTools(500)],
    agent: childAgent({ metadata: { [THREAD_KEY]: url, [PULLS_KEY]: [pullUrl(12)] } }) });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, url);
  assert.deepEqual(card.last().progress.pulls, [pullUrl(12)]);
  assert.equal(card.last().error, null);
  assert.equal(fake.state.reads.length, 10, "the older window is bounded");
  card.stop();
  // Without the record the card shows no link rather than a guess, and a
  // remount reads again from scratch.
  fake.state.agent = childAgent();
  fake.state.reads = [];
  const remount = watch(fake);
  await tick();
  assert.equal(remount.last().progress.thread, null);
  assert.equal(fake.state.reads.length, 10);
  // A turn that ends adds its link to the tail, which the next change reads.
  fake.state.rows.push(note("done"), turnEnd);
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(remount.last().progress.thread, url);
  remount.stop();
  assert.equal(fake.state.agentListeners.size + fake.state.timelineListeners.size, 0, "remounts leave no subscription");
}
{
  // A transient failure keeps what this epoch verified and says so; the next
  // change recovers.
  const fake = fakeChild({ rows: [thread, note("Opened https://github.com/o/r/pull/7.")], agent: childAgent() });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, url);
  fake.state.failTail = "daemon busy";
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().error, REFRESH_FAILED);
  assert.equal(card.last().progress.thread, url);
  assert.deepEqual(card.last().progress.pulls, ["https://github.com/o/r/pull/7"]);
  fake.state.failTail = null;
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().error, null);
  // A replaced timeline (new epoch) drops what the old one verified.
  fake.state.epoch = "e2";
  fake.state.rows = [note("starting over")];
  fake.emit({ type: "replacement" });
  await tick();
  assert.equal(card.last().progress.thread, null);
  assert.deepEqual(card.last().progress.pulls, []);
  // A child that no longer names this parent shows nothing it reported.
  fake.state.agent = childAgent({ labels: { "paseo.parent-agent-id": "someone-else" } });
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress, null);
  assert.equal(card.last().error, UNAVAILABLE);
  card.stop();
}
{
  // After `/fresh`, a card that missed the new thread's rows follows the
  // daemon's changed record instead of the link it read before. A link it
  // reads stays ahead of a record that has not changed since.
  const fake = fakeChild({ rows: [thread], agent: childAgent({ metadata: { [THREAD_KEY]: url } }) });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, url);
  fake.state.rows = [thread, link(`buzz-thread:${otherRoot}`, otherUrl, "live"), ...manyTools(150)];
  fake.state.agent = childAgent({ metadata: { [THREAD_KEY]: otherUrl } });
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, otherUrl, "the changed record wins over the cached link");
  card.stop();
  const live = fakeChild({ rows: [thread], agent: childAgent({ metadata: { [THREAD_KEY]: url } }) });
  const seen = watch(live);
  await tick();
  live.state.rows.push(link(`buzz-thread:${otherRoot}`, otherUrl, "live"));
  live.emit({ type: "timeline" });
  await tick();
  assert.equal(seen.last().progress.thread, otherUrl);
  live.state.rows.push(...manyTools(150));
  live.emit({ type: "timeline" });
  await tick();
  assert.equal(seen.last().progress.thread, otherUrl, "an unchanged record does not override a newer link read");
  seen.stop();
}
{
  // A card that shows three pull requests still shows a newer one it missed
  // once the daemon records it, also after Refresh status.
  const fake = fakeChild({ rows: [pr(1), pr(2), pr(3)], agent: childAgent() });
  const card = watch(fake);
  await tick();
  assert.deepEqual(card.last().progress.pulls, [pullUrl(3), pullUrl(2), pullUrl(1)]);
  fake.state.rows.push(pr(4), ...manyTools(150));
  fake.state.agent = childAgent({ metadata: { [PULLS_KEY]: [pullUrl(4), pullUrl(3), pullUrl(2)] } });
  fake.emit({ type: "timeline" });
  await tick();
  assert.deepEqual(card.last().progress.pulls, [pullUrl(4), pullUrl(3), pullUrl(2)]);
  card.stop();
  const refreshed = watch(fake, undefined, card.last());
  await tick();
  assert.deepEqual(refreshed.last().progress.pulls, [pullUrl(4), pullUrl(3), pullUrl(2)]);
  refreshed.stop();
  // The same after a refresh whose seed predates the record.
  const stale = fakeChild({ rows: [pr(1), pr(2), pr(3)], agent: childAgent() });
  const first = watch(stale);
  await tick();
  first.stop();
  stale.state.rows.push(pr(4), ...manyTools(150));
  stale.state.agent = childAgent({ metadata: { [PULLS_KEY]: [pullUrl(4)] } });
  const second = watch(stale, undefined, first.last());
  await tick();
  assert.deepEqual(second.last().progress.pulls, [pullUrl(4), pullUrl(3), pullUrl(2)]);
  second.stop();
}
{
  // Refresh status during an outage starts a new watch that keeps the
  // verified progress while its own read fails; a replaced timeline still
  // resets it.
  const fake = fakeChild({ rows: [thread, note("Opened https://github.com/o/r/pull/7.")], agent: childAgent() });
  const card = watch(fake);
  await tick();
  const verified = card.last();
  assert.equal(verified.epoch, "e1");
  fake.state.failTail = "daemon busy";
  fake.emit({ type: "timeline" });
  await tick();
  card.stop();
  const refreshed = watch(fake, undefined, card.last());
  await tick();
  assert.equal(refreshed.last().error, REFRESH_FAILED);
  assert.equal(refreshed.last().progress.thread, url);
  assert.deepEqual(refreshed.last().progress.pulls, ["https://github.com/o/r/pull/7"]);
  refreshed.stop();
  fake.state.failTail = null;
  fake.state.epoch = "e2";
  fake.state.rows = [note("starting over")];
  const replaced = watch(fake, undefined, verified);
  await tick();
  assert.equal(replaced.last().progress.thread, null);
  assert.deepEqual(replaced.last().progress.pulls, []);
  replaced.stop();
}
{
  // A failed read of older rows is retried by the next change, not skipped.
  const fake = fakeChild({ rows: [{ ...thread, turnId: "live" }, ...manyTools(60)], agent: childAgent() });
  fake.state.failBefore = "older rows unavailable";
  const card = watch(fake);
  await tick();
  assert.equal(card.last().error, REFRESH_FAILED);
  assert.equal(card.last().progress.thread, null);
  fake.state.failBefore = null;
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, url);
  assert.equal(card.last().error, null);
  // Once the window is read for this epoch, later changes read only the tail.
  fake.state.reads = [];
  fake.emit({ type: "timeline" });
  await tick();
  assert.deepEqual(fake.state.reads, ["tail"]);
  card.stop();
}
{
  // Live status: a restored subscription reads again; a failed one pauses
  // the card and frees its live slot for another card.
  const fake = fakeChild({ rows: [note("hi")], agent: childAgent() });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().error, null);
  fake.state.rows.push(note("after reconnect"));
  fake.emit({ type: "subscription_restored" });
  await tick();
  assert.equal(card.last().progress.detail, "after reconnect");
  assert.equal(card.last().error, null);
  fake.emit({ type: "error", error: "lost" });
  assert.equal(card.last().error, PAUSED);
  assert.equal(card.slots.used, 0);
  assert.equal(fake.state.agentListeners.size + fake.state.timelineListeners.size, 0);
  card.stop();
  assert.equal(card.slots.used, 0, "the slot is freed once");
  const failed = fakeChild({ rows: [note("hi")], agent: childAgent() });
  failed.state.readyFails = true;
  const paused = watch(failed);
  await tick();
  assert.equal(paused.last().error, PAUSED, "a subscription that never started reads once and says it is paused");
  assert.equal(paused.last().progress.detail, "hi");
  assert.equal(paused.slots.used, 0);
  paused.stop();
  assert.equal(paused.slots.used, 0);
}
{
  // A burst of rows can push the first link past the tail between two reads;
  // with no link known yet, the card reads the older window again.
  const fake = fakeChild({ rows: manyTools(50), agent: childAgent() });
  const card = watch(fake);
  await tick();
  assert.equal(card.last().progress.thread, null);
  fake.state.rows.push(thread, ...manyTools(60));
  fake.emit({ type: "timeline" });
  await tick();
  assert.equal(card.last().progress.thread, url);
  card.stop();
}
{
  // Cards over the live cap show a snapshot without subscribing; releasing
  // a live card frees its slot for the next mount.
  const slots = { used: 0, max: 1 };
  const first = fakeChild({ rows: [thread], agent: childAgent() });
  const second = fakeChild({ rows: [note("capped snapshot")], agent: childAgent() });
  const live = watch(first, slots);
  const capped = watch(second, slots);
  await tick();
  assert.equal(slots.used, 1);
  assert.equal(second.state.timelineListeners.size + second.state.agentListeners.size, 0);
  assert.equal(capped.last().progress.detail, "capped snapshot");
  assert.equal(capped.last().error, PAUSED);
  capped.stop();
  assert.equal(slots.used, 1, "a capped card holds no slot");
  live.stop();
  assert.equal(slots.used, 0);
  const next = watch(second, slots);
  await tick();
  assert.equal(slots.used, 1);
  assert.equal(next.last().error, null);
  next.stop();
}
{
  // An unmount during a read publishes nothing afterwards and keeps no timer.
  const fake = fakeChild({ rows: [thread], agent: childAgent() });
  let finishRead;
  const refetch = fake.paseo.agents.ref("child").timeline.refetch;
  fake.paseo.agents.ref("child").timeline.refetch = (options) =>
    new Promise((resolve) => { finishRead = () => resolve(refetch(options)); });
  const card = watch(fake);
  await tick();
  card.stop();
  finishRead();
  await tick();
  assert.deepEqual(card.states, []);
  assert.equal(card.slots.used, 0);
  assert.equal(fake.state.released, 2);
}
console.log("test-handoffs: ok");
